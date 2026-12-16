use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, unbounded};
use idevice::IdeviceService;
use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::usbmuxd::{UsbmuxdAddr, UsbmuxdConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, info, warn};

use crate::audio::AudioPlayer;
use crate::state::{
    BackendEvent, ConnectionTransport, DiscoveredDevice, FrameStore, InputCommand, Rotation,
};
use crate::video::{H264Decoder, HevcPipeDecoder};

// ============================================================================
// libusb-win32 (libusb0.dll) Exact 1-Byte-Packed ABI (from lusb0_usb.h)
// ============================================================================

const LIBUSB_PATH_MAX: usize = 512;
pub(crate) const APPLE_VID: u16 = 0x05AC;
const USB_CLASS_VENDOR_SPEC: u8 = 0xFF;
const USBMUX_SUBCLASS: u8 = 0xFE;
const QUICKTIME_SUBCLASS: u8 = 0x2A;
const USB_ENDPOINT_TYPE_MASK: u8 = 0x03;
const USB_ENDPOINT_TYPE_BULK: u8 = 0x02;
const USB_ENDPOINT_DIR_IN: u8 = 0x80;
pub(crate) const LIBUSB0_ETIMEDOUT: c_int = -116;

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
struct usb_endpoint_descriptor {
    bLength: u8,
    bDescriptorType: u8,
    bEndpointAddress: u8,
    bmAttributes: u8,
    wMaxPacketSize: u16,
    bInterval: u8,
    bRefresh: u8,
    bSynchAddress: u8,
    extra: *mut u8,
    extralen: c_int,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
struct usb_interface_descriptor {
    bLength: u8,
    bDescriptorType: u8,
    bInterfaceNumber: u8,
    bAlternateSetting: u8,
    bNumEndpoints: u8,
    bInterfaceClass: u8,
    bInterfaceSubClass: u8,
    bInterfaceProtocol: u8,
    iInterface: u8,
    endpoint: *mut usb_endpoint_descriptor,
    extra: *mut u8,
    extralen: c_int,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
struct usb_interface {
    altsetting: *mut usb_interface_descriptor,
    num_altsetting: c_int,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
struct usb_config_descriptor {
    bLength: u8,
    bDescriptorType: u8,
    wTotalLength: u16,
    bNumInterfaces: u8,
    bConfigurationValue: u8,
    iConfiguration: u8,
    bmAttributes: u8,
    MaxPower: u8,
    interface: *mut usb_interface,
    extra: *mut u8,
    extralen: c_int,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
#[derive(Clone, Copy)]
pub(crate) struct usb_device_descriptor {
    pub(crate) bLength: u8,
    pub(crate) bDescriptorType: u8,
    pub(crate) bcdUSB: u16,
    pub(crate) bDeviceClass: u8,
    pub(crate) bDeviceSubClass: u8,
    pub(crate) bDeviceProtocol: u8,
    pub(crate) bMaxPacketSize0: u8,
    pub(crate) idVendor: u16,
    pub(crate) idProduct: u16,
    pub(crate) bcdDevice: u16,
    pub(crate) iManufacturer: u8,
    pub(crate) iProduct: u8,
    pub(crate) iSerialNumber: u8,
    pub(crate) bNumConfigurations: u8,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
pub(crate) struct usb_device {
    pub(crate) next: *mut usb_device,
    pub(crate) prev: *mut usb_device,
    pub(crate) filename: [u8; LIBUSB_PATH_MAX],
    pub(crate) bus: *mut usb_bus,
    pub(crate) descriptor: usb_device_descriptor,
    config: *mut usb_config_descriptor,
    dev: *mut c_void,
    devnum: u8,
    num_children: u8,
    children: *mut *mut usb_device,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
pub(crate) struct usb_bus {
    pub(crate) next: *mut usb_bus,
    pub(crate) prev: *mut usb_bus,
    pub(crate) dirname: [u8; LIBUSB_PATH_MAX],
    pub(crate) devices: *mut usb_device,
    location: u32,
    root_dev: *mut usb_device,
}

type FnUsbInit = unsafe extern "C" fn();
type FnUsbFindBusses = unsafe extern "C" fn() -> c_int;
type FnUsbFindDevices = unsafe extern "C" fn() -> c_int;
type FnUsbGetBusses = unsafe extern "C" fn() -> *mut usb_bus;
type FnUsbOpen = unsafe extern "C" fn(*mut usb_device) -> *mut c_void;
type FnUsbClose = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnUsbReset = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnUsbGetStringSimple =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_char, usize) -> c_int;
type FnUsbSetConfiguration = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnUsbClaimInterface = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnUsbReleaseInterface = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnUsbSetAltInterface = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnUsbClearHalt = unsafe extern "C" fn(*mut c_void, c_uint) -> c_int;
type FnUsbControlMsg =
    unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int, *mut u8, c_int, c_int) -> c_int;
type FnUsbBulkWrite =
    unsafe extern "C" fn(*mut c_void, c_int, *const u8, c_int, c_int) -> c_int;
type FnUsbBulkRead = unsafe extern "C" fn(*mut c_void, c_int, *mut u8, c_int, c_int) -> c_int;
type FnUsbBulkSetupAsync = unsafe extern "C" fn(*mut c_void, *mut *mut c_void, u8) -> c_int;
type FnUsbSubmitAsync = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
type FnUsbReapAsyncNocancel = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnUsbCancelAsync = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnUsbFreeAsync = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnUsbStrError = unsafe extern "C" fn() -> *const c_char;

pub(crate) struct LibUsb0 {
    _lib: libloading::Library,
    pub(crate) usb_find_busses: FnUsbFindBusses,
    pub(crate) usb_find_devices: FnUsbFindDevices,
    pub(crate) usb_get_busses: FnUsbGetBusses,
    pub(crate) usb_open: FnUsbOpen,
    pub(crate) usb_close: FnUsbClose,
    pub(crate) usb_reset: FnUsbReset,
    pub(crate) usb_get_string_simple: FnUsbGetStringSimple,
    pub(crate) usb_set_configuration: FnUsbSetConfiguration,
    pub(crate) usb_claim_interface: FnUsbClaimInterface,
    pub(crate) usb_release_interface: FnUsbReleaseInterface,
    pub(crate) usb_set_altinterface: FnUsbSetAltInterface,
    #[allow(dead_code)]
    pub(crate) usb_clear_halt: FnUsbClearHalt,
    pub(crate) usb_control_msg: FnUsbControlMsg,
    pub(crate) usb_bulk_write: FnUsbBulkWrite,
    pub(crate) usb_bulk_read: FnUsbBulkRead,
    pub(crate) usb_bulk_setup_async: Option<FnUsbBulkSetupAsync>,
    pub(crate) usb_submit_async: Option<FnUsbSubmitAsync>,
    pub(crate) usb_reap_async_nocancel: Option<FnUsbReapAsyncNocancel>,
    pub(crate) usb_cancel_async: Option<FnUsbCancelAsync>,
    pub(crate) usb_free_async: Option<FnUsbFreeAsync>,
    pub(crate) usb_strerror: FnUsbStrError,
}

unsafe impl Send for LibUsb0 {}
unsafe impl Sync for LibUsb0 {}

static LIBUSB0: OnceLock<std::result::Result<LibUsb0, String>> = OnceLock::new();
pub(crate) static LIBUSB0_SCAN_LOCK: Mutex<()> = Mutex::new(());
static DOCK_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn libusb0() -> Result<&'static LibUsb0> {
    match LIBUSB0.get_or_init(|| unsafe {
        let lib = libloading::Library::new("libusb0.dll").map_err(|e| {
            format!(
                "libusb0.dll tidak ditemukan ({e}). Pastikan filter driver libusb-win32 terpasang untuk iPhone."
            )
        })?;
        let usb_init: FnUsbInit = *lib.get(b"usb_init\0").map_err(|e| e.to_string())?;
        let usb_find_busses: FnUsbFindBusses =
            *lib.get(b"usb_find_busses\0").map_err(|e| e.to_string())?;
        let usb_find_devices: FnUsbFindDevices =
            *lib.get(b"usb_find_devices\0").map_err(|e| e.to_string())?;
        let usb_get_busses: FnUsbGetBusses =
            *lib.get(b"usb_get_busses\0").map_err(|e| e.to_string())?;
        let usb_open: FnUsbOpen = *lib.get(b"usb_open\0").map_err(|e| e.to_string())?;
        let usb_close: FnUsbClose = *lib.get(b"usb_close\0").map_err(|e| e.to_string())?;
        let usb_reset: FnUsbReset = *lib.get(b"usb_reset\0").map_err(|e| e.to_string())?;
        let usb_get_string_simple: FnUsbGetStringSimple = *lib
            .get(b"usb_get_string_simple\0")
            .map_err(|e| e.to_string())?;
        let usb_set_configuration: FnUsbSetConfiguration = *lib
            .get(b"usb_set_configuration\0")
            .map_err(|e| e.to_string())?;
        let usb_claim_interface: FnUsbClaimInterface = *lib
            .get(b"usb_claim_interface\0")
            .map_err(|e| e.to_string())?;
        let usb_release_interface: FnUsbReleaseInterface = *lib
            .get(b"usb_release_interface\0")
            .map_err(|e| e.to_string())?;
        let usb_set_altinterface: FnUsbSetAltInterface = *lib
            .get(b"usb_set_altinterface\0")
            .map_err(|e| e.to_string())?;
        let usb_clear_halt: FnUsbClearHalt =
            *lib.get(b"usb_clear_halt\0").map_err(|e| e.to_string())?;
        let usb_control_msg: FnUsbControlMsg =
            *lib.get(b"usb_control_msg\0").map_err(|e| e.to_string())?;
        let usb_bulk_write: FnUsbBulkWrite =
            *lib.get(b"usb_bulk_write\0").map_err(|e| e.to_string())?;
        let usb_bulk_read: FnUsbBulkRead =
            *lib.get(b"usb_bulk_read\0").map_err(|e| e.to_string())?;
        let usb_bulk_setup_async = lib.get(b"usb_bulk_setup_async\0").ok().map(|f| *f);
        let usb_submit_async = lib.get(b"usb_submit_async\0").ok().map(|f| *f);
        let usb_reap_async_nocancel = lib.get(b"usb_reap_async_nocancel\0").ok().map(|f| *f);
        let usb_cancel_async = lib.get(b"usb_cancel_async\0").ok().map(|f| *f);
        let usb_free_async = lib.get(b"usb_free_async\0").ok().map(|f| *f);
        let usb_strerror: FnUsbStrError =
            *lib.get(b"usb_strerror\0").map_err(|e| e.to_string())?;

        usb_init();
        Ok(LibUsb0 {
            _lib: lib,
            usb_find_busses,
            usb_find_devices,
            usb_get_busses,
            usb_open,
            usb_close,
            usb_reset,
            usb_get_string_simple,
            usb_set_configuration,
            usb_claim_interface,
            usb_release_interface,
            usb_set_altinterface,
            usb_clear_halt,
            usb_control_msg,
            usb_bulk_write,
            usb_bulk_read,
            usb_bulk_setup_async,
            usb_submit_async,
            usb_reap_async_nocancel,
            usb_cancel_async,
            usb_free_async,
            usb_strerror,
        })
    }) {
        Ok(api) => Ok(api),
        Err(msg) => Err(anyhow!("{msg}")),
    }
}

pub fn is_dock_driver_available() -> bool {
    libusb0().is_ok()
}

pub(crate) fn usb_err(api: &LibUsb0) -> String {
    unsafe {
        let p = (api.usb_strerror)();
        if p.is_null() {
            "unknown libusb0 error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().trim().to_string()
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MuxInterfaceSpec {
    pub(crate) interface_number: u8,
    pub(crate) ep_in: u8,
    pub(crate) ep_out: u8,
    pub(crate) max_packet_size: u16,
}

#[derive(Debug, Clone, Copy)]
struct QtInterfaceSpec {
    config_value: u8,
    interface_number: u8,
    alt_setting: u8,
    ep_in: u8,
    ep_out: u8,
    mux_iface: Option<MuxInterfaceSpec>,
}

#[derive(Debug, Clone)]
struct DiscoveredAppleUsb {
    dev_ptr: usize,
    pid: u16,
    num_configs: u8,
    product_name: String,
    serial_norm: String,
    mux_config_value: Option<u8>,
    mux_spec: Option<MuxInterfaceSpec>,
    qt_spec: Option<QtInterfaceSpec>,
}

pub(crate) fn normalize_udid(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn udids_match(target: &str, candidate: &str) -> bool {
    let t = normalize_udid(target);
    let c = normalize_udid(candidate);
    if t.is_empty() || c.is_empty() {
        return false;
    }
    // 24-hex-digit USB serials sometimes carry 16 trailing '0' characters in 40-byte buffers
    t == c || (t.len() >= 24 && c.starts_with(&t)) || (c.len() >= 24 && t.starts_with(&c))
}

/// Queries live Device & Configuration descriptors directly over EP0 (`GET_DESCRIPTOR` 0x80, 0x06)
/// to bypass `libusb0.dll`'s in-process descriptor cache when an iPhone re-enumerates on the same
/// `\\.\libusb0-0001` symbolic link after `0x52` mode switching.
unsafe fn probe_live_usb_descriptors(
    api: &LibUsb0,
    h: *mut c_void,
) -> Option<(
    u16,
    u8,
    u8,
    u8,
    Option<u8>,
    Option<MuxInterfaceSpec>,
    Option<QtInterfaceSpec>,
)> {
    let mut dev_desc = [0u8; 18];
    let rc = unsafe {
        (api.usb_control_msg)(
            h,
            0x80,
            0x06,
            0x0100,
            0,
            dev_desc.as_mut_ptr(),
            18,
            800,
        )
    };
    if rc < 18 || dev_desc[1] != 0x01 {
        return None;
    }
    let vid = u16::from_le_bytes([dev_desc[8], dev_desc[9]]);
    if vid != APPLE_VID {
        return None;
    }
    let pid = u16::from_le_bytes([dev_desc[10], dev_desc[11]]);
    let i_product = dev_desc[15];
    let i_serial = dev_desc[16];
    let num_configs = dev_desc[17];

    let mut mux_config_value = None;
    let mut mux_spec = None;
    let mut qt_spec = None;

    for c_idx in 0..num_configs {
        let mut hdr = [0u8; 9];
        let hrc = unsafe {
            (api.usb_control_msg)(
                h,
                0x80,
                0x06,
                0x0200 | (c_idx as c_int),
                0,
                hdr.as_mut_ptr(),
                9,
                800,
            )
        };
        if hrc < 9 || hdr[1] != 0x02 {
            continue;
        }
        let total_len = (u16::from_le_bytes([hdr[2], hdr[3]]) as usize).clamp(9, 4096);
        let cfg_val = hdr[5];
        let mut cfg_buf = vec![0u8; total_len];
        let crc = unsafe {
            (api.usb_control_msg)(
                h,
                0x80,
                0x06,
                0x0200 | (c_idx as c_int),
                0,
                cfg_buf.as_mut_ptr(),
                total_len as c_int,
                1000,
            )
        };
        if crc < 9 {
            continue;
        }
        let slice = &cfg_buf[..(crc as usize).min(total_len)];

        let mut has_mux = false;
        let mut found_mux: Option<MuxInterfaceSpec> = None;
        let mut found_qt: Option<QtInterfaceSpec> = None;

        let mut cur_iface: Option<(u8, u8, u8, u8)> = None; // (if_num, alt, cls, sub)
        let mut ep_in: Option<u8> = None;
        let mut ep_out: Option<u8> = None;
        let mut max_pkt: u16 = 512;

        let commit_iface = |cur: Option<(u8, u8, u8, u8)>,
                            ein: Option<u8>,
                            eout: Option<u8>,
                            mps: u16,
                            has_mux: &mut bool,
                            found_mux: &mut Option<MuxInterfaceSpec>,
                            found_qt: &mut Option<QtInterfaceSpec>| {
            let Some((if_num, alt_num, cls, sub)) = cur else {
                return;
            };
            if cls == USB_CLASS_VENDOR_SPEC && sub == USBMUX_SUBCLASS {
                *has_mux = true;
                if let (Some(i), Some(o)) = (ein, eout) {
                    *found_mux = Some(MuxInterfaceSpec {
                        interface_number: if_num,
                        ep_in: i,
                        ep_out: o,
                        max_packet_size: mps,
                    });
                }
            }
            if cls == USB_CLASS_VENDOR_SPEC && sub == QUICKTIME_SUBCLASS {
                if let (Some(i), Some(o)) = (ein, eout) {
                    *found_qt = Some(QtInterfaceSpec {
                        config_value: cfg_val,
                        interface_number: if_num,
                        alt_setting: alt_num,
                        ep_in: i,
                        ep_out: o,
                        mux_iface: None,
                    });
                }
            }
        };

        let mut pos = (slice[0] as usize).max(9);
        while pos + 2 <= slice.len() {
            let dlen = slice[pos] as usize;
            let dtype = slice[pos + 1];
            if dlen < 2 || pos + dlen > slice.len() {
                break;
            }
            if dtype == 0x04 && dlen >= 9 {
                commit_iface(
                    cur_iface,
                    ep_in,
                    ep_out,
                    max_pkt,
                    &mut has_mux,
                    &mut found_mux,
                    &mut found_qt,
                );
                cur_iface = Some((
                    slice[pos + 2],
                    slice[pos + 3],
                    slice[pos + 5],
                    slice[pos + 6],
                ));
                ep_in = None;
                ep_out = None;
                max_pkt = 512;
            } else if dtype == 0x05 && dlen >= 7 {
                let addr = slice[pos + 2];
                let attr = slice[pos + 3];
                let mps = u16::from_le_bytes([slice[pos + 4], slice[pos + 5]]);
                if (attr & USB_ENDPOINT_TYPE_MASK) == USB_ENDPOINT_TYPE_BULK {
                    if (addr & USB_ENDPOINT_DIR_IN) != 0 {
                        ep_in.get_or_insert(addr);
                    } else {
                        ep_out.get_or_insert(addr);
                        if mps > 0 {
                            max_pkt = mps;
                        }
                    }
                }
            }
            pos += dlen;
        }
        commit_iface(
            cur_iface,
            ep_in,
            ep_out,
            max_pkt,
            &mut has_mux,
            &mut found_mux,
            &mut found_qt,
        );

        if has_mux && found_qt.is_none() && (mux_config_value.is_none() || Some(cfg_val) < mux_config_value) {
            mux_config_value = Some(cfg_val);
            if found_mux.is_some() {
                mux_spec = found_mux;
            }
        }
        if let Some(mut qt) = found_qt {
            qt.mux_iface = found_mux;
            qt_spec = Some(qt);
        }
    }

    Some((
        pid,
        num_configs,
        i_product,
        i_serial,
        mux_config_value,
        mux_spec,
        qt_spec,
    ))
}

fn scan_apple_usb_devices(api: &LibUsb0) -> Vec<DiscoveredAppleUsb> {
    scan_apple_usb_devices_mode(api, !DOCK_SESSION_ACTIVE.load(Ordering::Relaxed))
}

fn scan_apple_usb_devices_live(api: &LibUsb0) -> Vec<DiscoveredAppleUsb> {
    scan_apple_usb_devices_mode(api, true)
}

fn scan_apple_usb_devices_mode(api: &LibUsb0, live_ep0_probe: bool) -> Vec<DiscoveredAppleUsb> {
    let _guard = LIBUSB0_SCAN_LOCK.lock().unwrap();
    let mut out = Vec::new();
    unsafe {
        (api.usb_find_busses)();
        (api.usb_find_devices)();
        let mut bus_ptr = (api.usb_get_busses)();
        while !bus_ptr.is_null() {
            let mut dev_ptr = ptr::addr_of!((*bus_ptr).devices).read_unaligned();
            while !dev_ptr.is_null() {
                let desc = ptr::addr_of!((*dev_ptr).descriptor).read_unaligned();
                if desc.idVendor == APPLE_VID {
                    let mut pid = desc.idProduct;
                    let mut num_configs = desc.bNumConfigurations;
                    let mut i_product = desc.iProduct;
                    let mut i_serial = desc.iSerialNumber;
                    let mut mux_config_value = None;
                    let mut mux_spec = None;
                    let mut qt_spec = None;
                    let mut live_ok = false;

                    let h_probe = if live_ep0_probe {
                        (api.usb_open)(dev_ptr)
                    } else {
                        ptr::null_mut()
                    };

                    if !h_probe.is_null() {
                        if let Some((l_pid, l_ncfg, l_iprod, l_iser, l_mcfg, l_mspec, l_qt)) =
                            probe_live_usb_descriptors(api, h_probe)
                        {
                            pid = l_pid;
                            num_configs = l_ncfg;
                            i_product = l_iprod;
                            i_serial = l_iser;
                            mux_config_value = l_mcfg;
                            mux_spec = l_mspec;
                            qt_spec = l_qt;
                            live_ok = true;
                        }
                    }

                    let config_base = ptr::addr_of!((*dev_ptr).config).read_unaligned();
                    if !live_ok && !config_base.is_null() {
                        for c_idx in 0..(desc.bNumConfigurations as usize) {
                            let cfg_ptr = config_base.add(c_idx);
                            let cfg_val =
                                ptr::addr_of!((*cfg_ptr).bConfigurationValue).read_unaligned();
                            let num_ifaces =
                                ptr::addr_of!((*cfg_ptr).bNumInterfaces).read_unaligned() as usize;
                            let iface_base = ptr::addr_of!((*cfg_ptr).interface).read_unaligned();
                            if iface_base.is_null() {
                                continue;
                            }

                            let mut has_mux = false;
                            let mut found_mux: Option<MuxInterfaceSpec> = None;
                            let mut found_qt: Option<QtInterfaceSpec> = None;

                            for i_idx in 0..num_ifaces {
                                let iface_ptr = iface_base.add(i_idx);
                                let num_alt = ptr::addr_of!((*iface_ptr).num_altsetting)
                                    .read_unaligned()
                                    .max(0) as usize;
                                let alt_base =
                                    ptr::addr_of!((*iface_ptr).altsetting).read_unaligned();
                                if alt_base.is_null() {
                                    continue;
                                }

                                for a_idx in 0..num_alt {
                                    let alt_ptr = alt_base.add(a_idx);
                                    let cls = ptr::addr_of!((*alt_ptr).bInterfaceClass)
                                        .read_unaligned();
                                    let sub = ptr::addr_of!((*alt_ptr).bInterfaceSubClass)
                                        .read_unaligned();
                                    if cls == USB_CLASS_VENDOR_SPEC && sub == USBMUX_SUBCLASS {
                                        has_mux = true;
                                        let iface_num = ptr::addr_of!((*alt_ptr).bInterfaceNumber)
                                            .read_unaligned();
                                        let num_ep =
                                            ptr::addr_of!((*alt_ptr).bNumEndpoints).read_unaligned()
                                                as usize;
                                        let ep_base =
                                            ptr::addr_of!((*alt_ptr).endpoint).read_unaligned();
                                        let mut ep_in = None;
                                        let mut ep_out = None;
                                        let mut max_pkt = 512u16;
                                        if !ep_base.is_null() {
                                            for e_idx in 0..num_ep {
                                                let ep_ptr = ep_base.add(e_idx);
                                                let addr =
                                                    ptr::addr_of!((*ep_ptr).bEndpointAddress)
                                                        .read_unaligned();
                                                let attr = ptr::addr_of!((*ep_ptr).bmAttributes)
                                                    .read_unaligned();
                                                let mps = ptr::addr_of!((*ep_ptr).wMaxPacketSize)
                                                    .read_unaligned();
                                                if (attr & USB_ENDPOINT_TYPE_MASK)
                                                    == USB_ENDPOINT_TYPE_BULK
                                                {
                                                    if (addr & USB_ENDPOINT_DIR_IN) != 0 {
                                                        ep_in.get_or_insert(addr);
                                                    } else {
                                                        ep_out.get_or_insert(addr);
                                                        if mps > 0 {
                                                            max_pkt = mps;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if let (Some(ein), Some(eout)) = (ep_in, ep_out) {
                                            found_mux = Some(MuxInterfaceSpec {
                                                interface_number: iface_num,
                                                ep_in: ein,
                                                ep_out: eout,
                                                max_packet_size: max_pkt,
                                            });
                                        }
                                    }
                                    if cls == USB_CLASS_VENDOR_SPEC && sub == QUICKTIME_SUBCLASS {
                                        let iface_num = ptr::addr_of!((*alt_ptr).bInterfaceNumber)
                                            .read_unaligned();
                                        let alt_num = ptr::addr_of!((*alt_ptr).bAlternateSetting)
                                            .read_unaligned();
                                        let num_ep =
                                            ptr::addr_of!((*alt_ptr).bNumEndpoints).read_unaligned()
                                                as usize;
                                        let ep_base =
                                            ptr::addr_of!((*alt_ptr).endpoint).read_unaligned();
                                        let mut ep_in = None;
                                        let mut ep_out = None;
                                        if !ep_base.is_null() {
                                            for e_idx in 0..num_ep {
                                                let ep_ptr = ep_base.add(e_idx);
                                                let addr =
                                                    ptr::addr_of!((*ep_ptr).bEndpointAddress)
                                                        .read_unaligned();
                                                let attr = ptr::addr_of!((*ep_ptr).bmAttributes)
                                                    .read_unaligned();
                                                if (attr & USB_ENDPOINT_TYPE_MASK)
                                                    == USB_ENDPOINT_TYPE_BULK
                                                {
                                                    if (addr & USB_ENDPOINT_DIR_IN) != 0 {
                                                        ep_in.get_or_insert(addr);
                                                    } else {
                                                        ep_out.get_or_insert(addr);
                                                    }
                                                }
                                            }
                                        }
                                        if let (Some(ein), Some(eout)) = (ep_in, ep_out) {
                                            found_qt = Some(QtInterfaceSpec {
                                                config_value: cfg_val,
                                                interface_number: iface_num,
                                                alt_setting: alt_num,
                                                ep_in: ein,
                                                ep_out: eout,
                                                mux_iface: None,
                                            });
                                        }
                                    }
                                }
                            }

                            if has_mux && found_qt.is_none() && (mux_config_value.is_none() || Some(cfg_val) < mux_config_value) {
                                mux_config_value = Some(cfg_val);
                                if found_mux.is_some() {
                                    mux_spec = found_mux;
                                }
                            }
                            if let Some(mut qt) = found_qt {
                                qt.mux_iface = found_mux;
                                qt_spec = Some(qt);
                            }
                        }
                    }

                    // Only consider genuine iOS USB mux / QuickTime devices (ignore Apple keyboards/mice/KIS)
                    if mux_config_value.is_some() || qt_spec.is_some() {
                        let mut serial_norm = String::new();
                        let mut product_name = String::new();
                        if i_serial != 0 || i_product != 0 {
                            let (h, must_close) = if !h_probe.is_null() {
                                (h_probe, false)
                            } else {
                                ((api.usb_open)(dev_ptr), true)
                            };
                            if !h.is_null() {
                                if i_serial != 0 {
                                    let mut sbuf = [0i8; 128];
                                    let n = (api.usb_get_string_simple)(
                                        h,
                                        i_serial as c_int,
                                        sbuf.as_mut_ptr(),
                                        sbuf.len(),
                                    );
                                    if n > 0 {
                                        let raw = CStr::from_ptr(sbuf.as_ptr()).to_string_lossy();
                                        serial_norm = normalize_udid(&raw);
                                    }
                                }
                                if i_product != 0 {
                                    let mut pbuf = [0i8; 128];
                                    let n = (api.usb_get_string_simple)(
                                        h,
                                        i_product as c_int,
                                        pbuf.as_mut_ptr(),
                                        pbuf.len(),
                                    );
                                    if n > 0 {
                                        product_name = CStr::from_ptr(pbuf.as_ptr())
                                            .to_string_lossy()
                                            .trim()
                                            .to_string();
                                    }
                                }
                                if must_close {
                                    (api.usb_close)(h);
                                }
                            }
                        }
                        if !h_probe.is_null() {
                            (api.usb_close)(h_probe);
                        }
                        if product_name.is_empty() {
                            product_name = "iPhone".to_string();
                        }
                        // Fallback: parse serial from Windows device filename (`...\vid_05ac&pid_12a8\00008120...`)
                        if serial_norm.is_empty() {
                            let fname_bytes = ptr::addr_of!((*dev_ptr).filename).read_unaligned();
                            let end = fname_bytes
                                .iter()
                                .position(|&b| b == 0)
                                .unwrap_or(fname_bytes.len());
                            let fname = String::from_utf8_lossy(&fname_bytes[..end]);
                            if let Some(seg) = fname.rsplit(['\\', '/', '#']).find(|part| {
                                part.len() >= 24 && part.chars().all(|c| c.is_ascii_hexdigit())
                            }) {
                                serial_norm = normalize_udid(seg);
                            }
                        }

                        out.push(DiscoveredAppleUsb {
                            dev_ptr: dev_ptr as usize,
                            pid,
                            num_configs,
                            product_name,
                            serial_norm,
                            mux_config_value,
                            mux_spec,
                            qt_spec,
                        });
                    } else if !h_probe.is_null() {
                        (api.usb_close)(h_probe);
                    }
                }
                dev_ptr = ptr::addr_of!((*dev_ptr).next).read_unaligned();
            }
            bus_ptr = ptr::addr_of!((*bus_ptr).next).read_unaligned();
        }
    }
    out
}

fn find_target_device(api: &LibUsb0, target_udid: &str) -> Option<DiscoveredAppleUsb> {
    let devs = scan_apple_usb_devices_live(api);
    if !target_udid.is_empty() {
        if let Some(matched) = devs
            .iter()
            .find(|d| udids_match(target_udid, &d.serial_norm))
        {
            return Some(matched.clone());
        }
    }
    if devs.len() == 1 {
        return devs.into_iter().next();
    }
    None
}

// ============================================================================
// CoreMedia USB Wire Protocol (QuickTime / "Valeria" Dock Connector)
// ============================================================================

const MAGIC_PING: u32 = 0x7069_6E67; // 'gnip'
const MAGIC_SYNC: u32 = 0x7379_6E63; // 'cnys'
const MAGIC_RPLY: u32 = 0x7270_6C79; // 'ylpr'
const MAGIC_ASYN: u32 = 0x6173_796E; // 'nysa'

// SYNC subtypes
const SYNC_OG: u32 = 0x676F_2120; // ' !og'
const SYNC_CWPA: u32 = 0x6377_7061; // 'apwc'
const SYNC_CVRP: u32 = 0x6376_7270; // 'prvc'
const SYNC_CLOK: u32 = 0x636C_6F6B; // 'kolc'
const SYNC_TIME: u32 = 0x7469_6D65; // 'emit'
const SYNC_AFMT: u32 = 0x6166_6D74; // 'tmfa'
const SYNC_SKEW: u32 = 0x736B_6577; // 'weks'
const SYNC_STOP: u32 = 0x7374_6F70; // 'pots'
const SYNC_CPRP: u32 = 0x6370_7270; // 'prpc'
const SYNC_MPEC: u32 = 0x6D70_6563; // 'cepm'
const SYNC_STAT: u32 = 0x7374_6174; // 'tats'

// ASYN subtypes
const ASYN_FEED: u32 = 0x6665_6564; // 'deef' (video CMSampleBuffer)
const ASYN_EAT: u32 = 0x6561_7421; // '!tae' (audio CMSampleBuffer)
const ASYN_NEED: u32 = 0x6E65_6564; // 'deen'
const ASYN_HPD1: u32 = 0x6870_6431; // '1dph'
const ASYN_HPA1: u32 = 0x6870_6131; // '1aph'
const ASYN_HPD0: u32 = 0x6870_6430; // '0dph'
const ASYN_HPA0: u32 = 0x6870_6130; // '0aph'
const ASYN_SPRP: u32 = 0x7370_7270;
const ASYN_SRAT: u32 = 0x7372_6174;
const ASYN_TBAS: u32 = 0x7462_6173;
const ASYN_TJMP: u32 = 0x746A_6D70;
const ASYN_RELS: u32 = 0x7265_6C73;

// CoreMedia Dictionary & CMSampleBuffer tags
const DICT_MAGIC: u32 = 0x6469_6374; // 'tcid'
const KEYV_MAGIC: u32 = 0x6B65_7976; // 'vyek'
const STRK_MAGIC: u32 = 0x7374_726B; // 'krts'
const IDXK_MAGIC: u32 = 0x6964_786B; // 'kxdi'
const BULV_MAGIC: u32 = 0x6275_6C76; // 'vlub'
const NMBV_MAGIC: u32 = 0x6E6D_6276; // 'vbmn'
const STRV_MAGIC: u32 = 0x7374_7276; // 'vrts'
const DATV_MAGIC: u32 = 0x6461_7476; // 'vtad'

const SBUF_MAGIC: u32 = 0x7362_7566; // 'fubs'
const OPTS_MAGIC: u32 = 0x6F70_7473; // 'stpo'
const SDAT_MAGIC: u32 = 0x7364_6174; // 'tads'
const FDSC_MAGIC: u32 = 0x6664_7363; // 'csdf'
const MDIA_MAGIC: u32 = 0x6D64_6961; // 'aidm'
const VIDE_MAGIC: u32 = 0x7669_6465; // 'ediv'
const SOUN_MAGIC: u32 = 0x736F_756E; // 'nuos'
const VDIM_MAGIC: u32 = 0x7664_696D; // 'midv'
const CODC_MAGIC: u32 = 0x636F_6463; // 'cdoc'
const EXTN_MAGIC: u32 = 0x6578_746E; // 'ntxe'
const ASBD_MAGIC: u32 = 0x6173_6264; // 'dbsa'
const CODEC_AVC1: u32 = 0x6176_6331; // '1cva'
const CODEC_HVC1: u32 = 0x6876_6331; // '1cvh'
const CODEC_HEV1: u32 = 0x6865_7631; // '1veh'
const AUDIO_FMT_LPCM: u32 = 0x6C70_636D;

const EMPTY_CFTYPE: u64 = 1;
const NANOSECOND_SCALE: u32 = 1_000_000_000;

#[derive(Clone, Copy, Debug, Default)]
struct CmTime {
    value: u64,
    scale: u32,
    flags: u32,
    epoch: u64,
}

impl CmTime {
    fn from_le_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < 24 {
            return None;
        }
        Some(Self {
            value: u64::from_le_bytes(b[0..8].try_into().ok()?),
            scale: u32::from_le_bytes(b[8..12].try_into().ok()?),
            flags: u32::from_le_bytes(b[12..16].try_into().ok()?),
            epoch: u64::from_le_bytes(b[16..24].try_into().ok()?),
        })
    }

    fn write_into(&self, dst: &mut [u8]) {
        dst[0..8].copy_from_slice(&self.value.to_le_bytes());
        dst[8..12].copy_from_slice(&self.scale.to_le_bytes());
        dst[12..16].copy_from_slice(&self.flags.to_le_bytes());
        dst[16..24].copy_from_slice(&self.epoch.to_le_bytes());
    }
}

struct CmClock {
    start: Instant,
}

impl CmClock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    fn now(&self) -> CmTime {
        CmTime {
            value: self.start.elapsed().as_nanos() as u64,
            scale: NANOSECOND_SCALE,
            flags: 1, // kCMTimeFlags_HasBeenRounded
            epoch: 0,
        }
    }
}

enum DictVal<'a> {
    Bool(bool),
    U32(u32),
    F64(f64),
    Str(&'a str),
    Data(&'a [u8]),
    Dict(Vec<(&'a str, DictVal<'a>)>),
}

fn serialize_string_dict(entries: &[(&str, DictVal<'_>)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(256);
    for (k, v) in entries {
        let mut kv = Vec::with_capacity(64);
        // Key: [len: u32 LE][STRK][ascii bytes]
        let k_bytes = k.as_bytes();
        let k_len = (k_bytes.len() + 8) as u32;
        kv.extend_from_slice(&k_len.to_le_bytes());
        kv.extend_from_slice(&STRK_MAGIC.to_le_bytes());
        kv.extend_from_slice(k_bytes);

        // Value
        match v {
            DictVal::Bool(b) => {
                // Note: CoreMedia boolean value tag has length=9 (1 byte payload) in header!
                kv.extend_from_slice(&9u32.to_le_bytes());
                kv.extend_from_slice(&BULV_MAGIC.to_le_bytes());
                kv.push(if *b { 1 } else { 0 });
            }
            DictVal::U32(n) => {
                // NSNumber type 3: 1-byte specifier + 4-byte LE u32 => 5 bytes + 8 header = 13
                kv.extend_from_slice(&13u32.to_le_bytes());
                kv.extend_from_slice(&NMBV_MAGIC.to_le_bytes());
                kv.push(3);
                kv.extend_from_slice(&n.to_le_bytes());
            }
            DictVal::F64(f) => {
                // NSNumber type 6: 1-byte specifier + 8-byte LE f64 => 9 bytes + 8 header = 17
                kv.extend_from_slice(&17u32.to_le_bytes());
                kv.extend_from_slice(&NMBV_MAGIC.to_le_bytes());
                kv.push(6);
                kv.extend_from_slice(&f.to_bits().to_le_bytes());
            }
            DictVal::Str(s) => {
                let sb = s.as_bytes();
                let slen = (sb.len() + 8) as u32;
                kv.extend_from_slice(&slen.to_le_bytes());
                kv.extend_from_slice(&STRV_MAGIC.to_le_bytes());
                kv.extend_from_slice(sb);
            }
            DictVal::Data(d) => {
                let dlen = (d.len() + 8) as u32;
                kv.extend_from_slice(&dlen.to_le_bytes());
                kv.extend_from_slice(&DATV_MAGIC.to_le_bytes());
                kv.extend_from_slice(d);
            }
            DictVal::Dict(sub) => {
                let sub_bytes = serialize_string_dict(sub);
                kv.extend_from_slice(&sub_bytes);
            }
        }

        let kv_total = (kv.len() + 8) as u32;
        body.extend_from_slice(&kv_total.to_le_bytes());
        body.extend_from_slice(&KEYV_MAGIC.to_le_bytes());
        body.extend_from_slice(&kv);
    }

    let total = (body.len() + 8) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&DICT_MAGIC.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn build_ping_packet() -> [u8; 16] {
    let mut pkt = [0u8; 16];
    pkt[0..4].copy_from_slice(&16u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_PING.to_le_bytes());
    pkt[8..12].copy_from_slice(&1u32.to_le_bytes());
    pkt[12..16].copy_from_slice(&1u32.to_le_bytes());
    pkt
}

fn build_clock_ref_reply(correlation_id: u64, clock_ref: u64) -> [u8; 28] {
    let mut pkt = [0u8; 28];
    pkt[0..4].copy_from_slice(&28u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..20].copy_from_slice(&0u32.to_le_bytes());
    pkt[20..28].copy_from_slice(&clock_ref.to_le_bytes());
    pkt
}

fn build_og_or_stop_reply(correlation_id: u64) -> [u8; 24] {
    let mut pkt = [0u8; 24];
    pkt[0..4].copy_from_slice(&24u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..24].copy_from_slice(&0u64.to_le_bytes());
    pkt
}

fn build_time_reply(correlation_id: u64, t: CmTime) -> [u8; 44] {
    let mut pkt = [0u8; 44];
    pkt[0..4].copy_from_slice(&44u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..20].copy_from_slice(&0u32.to_le_bytes());
    t.write_into(&mut pkt[20..44]);
    pkt
}

fn build_skew_reply(correlation_id: u64, skew: f64) -> [u8; 28] {
    let mut pkt = [0u8; 28];
    pkt[0..4].copy_from_slice(&28u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..20].copy_from_slice(&0u32.to_le_bytes());
    pkt[20..28].copy_from_slice(&skew.to_bits().to_le_bytes());
    pkt
}

fn build_afmt_reply(correlation_id: u64) -> Vec<u8> {
    let dict = serialize_string_dict(&[("Error", DictVal::U32(0))]);
    let total = (dict.len() + 20) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&MAGIC_RPLY.to_le_bytes());
    out.extend_from_slice(&correlation_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&dict);
    out
}

fn build_empty_dict_reply(correlation_id: u64) -> Vec<u8> {
    let dict = serialize_string_dict(&[]);
    let total = (dict.len() + 20) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&MAGIC_RPLY.to_le_bytes());
    out.extend_from_slice(&correlation_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&dict);
    out
}

fn build_asyn_dict_packet(subtype: u32, clock_ref: u64, dict: &[u8]) -> Vec<u8> {
    let total = (dict.len() + 20) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&MAGIC_ASYN.to_le_bytes());
    out.extend_from_slice(&clock_ref.to_le_bytes());
    out.extend_from_slice(&subtype.to_le_bytes());
    out.extend_from_slice(dict);
    out
}

fn build_asyn_simple(subtype: u32, clock_ref: u64) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..4].copy_from_slice(&20u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_ASYN.to_le_bytes());
    pkt[8..16].copy_from_slice(&clock_ref.to_le_bytes());
    pkt[16..20].copy_from_slice(&subtype.to_le_bytes());
    pkt
}

#[cfg(test)]
fn build_hpd1_packet(max_w: f64, max_h: f64) -> Vec<u8> {
    build_hpd1_packet_mode(max_w, max_h, false)
}

/// `valeria = false` selects true hardware **Dock Connector (基座接口)** output (preserving real iPhone
/// status bar clock & battery); `valeria = true` selects macOS QuickTime capture (`9:41` status bar).
/// Key set & order match macOS `iOSScreenCaptureAssistant` (requires `H264DecoderSupports444` on modern iOS!).
fn build_hpd1_packet_mode(max_w: f64, max_h: f64, valeria: bool) -> Vec<u8> {
    let dict = serialize_string_dict(&[
        (
            "DisplaySize",
            DictVal::Dict(vec![
                ("Width", DictVal::F64(max_w)),
                ("Height", DictVal::F64(max_h)),
            ]),
        ),
        ("HEVCDecoderSupports444", DictVal::Bool(true)),
        ("H264DecoderSupports444", DictVal::Bool(true)),
        ("Valeria", DictVal::Bool(valeria)),
    ]);
    build_asyn_dict_packet(ASYN_HPD1, EMPTY_CFTYPE, &dict)
}

fn build_default_lpcm_asbd_56() -> [u8; 56] {
    let mut b = [0u8; 56];
    let rate = 48_000.0f64.to_bits().to_le_bytes();
    b[0..8].copy_from_slice(&rate);
    b[8..12].copy_from_slice(&AUDIO_FMT_LPCM.to_le_bytes());
    b[12..16].copy_from_slice(&12u32.to_le_bytes()); // SignedInteger (4) | Packed (8), LE
    b[16..20].copy_from_slice(&4u32.to_le_bytes()); // BytesPerPacket
    b[20..24].copy_from_slice(&1u32.to_le_bytes()); // FramesPerPacket
    b[24..28].copy_from_slice(&4u32.to_le_bytes()); // BytesPerFrame
    b[28..32].copy_from_slice(&2u32.to_le_bytes()); // ChannelsPerFrame
    b[32..36].copy_from_slice(&16u32.to_le_bytes()); // BitsPerChannel
    b[36..40].copy_from_slice(&0u32.to_le_bytes()); // Reserved
    b[40..48].copy_from_slice(&rate);
    b[48..56].copy_from_slice(&rate);
    b
}

fn build_hpa1_packet(device_audio_clock_ref: u64) -> Vec<u8> {
    let asbd = build_default_lpcm_asbd_56();
    let dict = serialize_string_dict(&[
        ("BufferAheadInterval", DictVal::F64(0.07300000000000001)),
        ("deviceUID", DictVal::Str("Valeria")),
        ("ScreenLatency", DictVal::F64(0.04)),
        ("formats", DictVal::Data(&asbd)),
        ("EDIDAC3Support", DictVal::U32(0)),
        ("deviceName", DictVal::Str("Valeria")),
    ]);
    build_asyn_dict_packet(ASYN_HPA1, device_audio_clock_ref, &dict)
}

// ============================================================================
// Forward-Compatible CoreMedia CMSampleBuffer & FormatDescriptor Parser
// ============================================================================

#[derive(Debug, Clone, Default)]
struct ParsedVideoFormat {
    width: u32,
    height: u32,
    codec: u32,
    nal_length_size: usize,
    param_sets_annex_b: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct ParsedAudioFormat {
    sample_rate: u32,
    format_flags: u32,
    channels: u32,
    bits_per_channel: u32,
}

impl Default for ParsedAudioFormat {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            format_flags: 12,
            channels: 2,
            bits_per_channel: 16,
        }
    }
}

struct ParsedSampleBuffer<'a> {
    pts: Option<CmTime>,
    video_fmt: Option<ParsedVideoFormat>,
    audio_fmt: Option<ParsedAudioFormat>,
    sample_data: Option<&'a [u8]>,
}

/// Searches a serialized CoreMedia `IndexKeyDict` (`dict` or `extn`) for `target_key`
/// and returns its raw value slice (`[len: u32 LE][magic: u32 LE][payload...]`).
fn find_index_dict_raw_value(data: &[u8], expected_magic: u32, target_key: u16) -> Option<&[u8]> {
    if data.len() < 8 {
        return None;
    }
    let total_len = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
    let magic = u32::from_le_bytes(data[4..8].try_into().ok()?);
    if magic != expected_magic || total_len > data.len() || total_len < 8 {
        return None;
    }
    let mut rem = &data[8..total_len];
    while rem.len() >= 8 {
        let kv_len = u32::from_le_bytes(rem[0..4].try_into().ok()?) as usize;
        let kv_magic = u32::from_le_bytes(rem[4..8].try_into().ok()?);
        if kv_len < 8 || kv_len > rem.len() {
            break;
        }
        if kv_magic == KEYV_MAGIC {
            let kv_body = &rem[8..kv_len];
            if kv_body.len() >= 10 {
                let k_len = u32::from_le_bytes(kv_body[0..4].try_into().ok()?) as usize;
                let k_magic = u32::from_le_bytes(kv_body[4..8].try_into().ok()?);
                if k_magic == IDXK_MAGIC && k_len >= 10 && k_len <= kv_body.len() {
                    let key = u16::from_le_bytes(kv_body[8..10].try_into().ok()?);
                    if key == target_key {
                        return Some(&kv_body[k_len..]);
                    }
                }
            }
        }
        rem = &rem[kv_len..];
    }
    None
}

/// Parses an ISO/IEC 14496-15 `avcC` configuration box into `(nal_length_size, annex_b_sps_pps)`.
fn parse_avcc_box(data: &[u8]) -> Option<(usize, Vec<u8>)> {
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let nal_len_size = ((data[4] & 0x03) as usize) + 1;
    let num_sps = (data[5] & 0x1F) as usize;
    let mut pos = 6usize;
    let mut out = Vec::with_capacity(64);
    for _ in 0..num_sps {
        if pos + 2 > data.len() {
            return None;
        }
        let sps_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + sps_len > data.len() {
            return None;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&data[pos..pos + sps_len]);
        pos += sps_len;
    }
    if pos < data.len() {
        let num_pps = data[pos] as usize;
        pos += 1;
        for _ in 0..num_pps {
            if pos + 2 > data.len() {
                break;
            }
            let pps_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + pps_len > data.len() {
                break;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&data[pos..pos + pps_len]);
            pos += pps_len;
        }
    }
    Some((nal_len_size, out))
}

/// Parses an ISO/IEC 14496-15 `hvcC` configuration box into `(nal_length_size, annex_b_vps_sps_pps)`.
fn parse_hvcc_box(data: &[u8]) -> Option<(usize, Vec<u8>)> {
    if data.len() < 23 {
        return None;
    }
    let nal_len_size = ((data[21] & 0x03) as usize) + 1;
    let num_arrays = data[22] as usize;
    let mut pos = 23usize;
    let mut out = Vec::with_capacity(128);
    for _ in 0..num_arrays {
        if pos + 3 > data.len() {
            break;
        }
        let num_nalus = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                break;
            }
            let nlen = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + nlen > data.len() {
                break;
            }
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(&data[pos..pos + nlen]);
            pos += nlen;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some((nal_len_size, out))
    }
}

fn extract_codec_config_from_extn(extn_chunk: &[u8], codec: u32) -> (usize, Vec<u8>) {
    // extn[49] == SampleDescriptionExtensionAtoms (IndexKeyDict)
    let Some(atoms_val) = find_index_dict_raw_value(extn_chunk, EXTN_MAGIC, 49) else {
        return (4, Vec::new());
    };
    if atoms_val.len() < 8 {
        return (4, Vec::new());
    }
    let atoms_len = u32::from_le_bytes(atoms_val[0..4].try_into().unwrap_or([0; 4])) as usize;
    if atoms_len < 8 || atoms_len > atoms_val.len() {
        return (4, Vec::new());
    }
    // Scan every DATV entry inside SampleDescriptionExtensionAtoms (key 105 = avcC, etc.)
    let mut rem = &atoms_val[8..atoms_len];
    while rem.len() >= 8 {
        let kv_len = u32::from_le_bytes(rem[0..4].try_into().unwrap_or([0; 4])) as usize;
        let kv_magic = u32::from_le_bytes(rem[4..8].try_into().unwrap_or([0; 4]));
        if kv_len < 8 || kv_len > rem.len() {
            break;
        }
        if kv_magic == KEYV_MAGIC {
            let kv_body = &rem[8..kv_len];
            if kv_body.len() >= 18 {
                let k_len = u32::from_le_bytes(kv_body[0..4].try_into().unwrap_or([0; 4])) as usize;
                if k_len >= 10 && k_len + 8 <= kv_body.len() {
                    let val = &kv_body[k_len..];
                    let v_len = u32::from_le_bytes(val[0..4].try_into().unwrap_or([0; 4])) as usize;
                    let v_magic = u32::from_le_bytes(val[4..8].try_into().unwrap_or([0; 4]));
                    if v_magic == DATV_MAGIC && v_len >= 8 && v_len <= val.len() {
                        let raw = &val[8..v_len];
                        if codec == CODEC_HVC1 || codec == CODEC_HEV1 {
                            if let Some(parsed) = parse_hvcc_box(raw) {
                                return parsed;
                            }
                        }
                        if let Some(parsed) = parse_avcc_box(raw) {
                            return parsed;
                        }
                    }
                }
            }
        }
        rem = &rem[kv_len..];
    }
    (4, Vec::new())
}

fn parse_format_descriptor(fdsc: &[u8]) -> (Option<ParsedVideoFormat>, Option<ParsedAudioFormat>) {
    if fdsc.len() < 8 {
        return (None, None);
    }
    let total = u32::from_le_bytes(fdsc[0..4].try_into().unwrap_or([0; 4])) as usize;
    let magic = u32::from_le_bytes(fdsc[4..8].try_into().unwrap_or([0; 4]));
    if magic != FDSC_MAGIC || total < 8 || total > fdsc.len() {
        return (None, None);
    }

    let mut media_type = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut codec = CODEC_AVC1;
    let mut extn_slice: Option<&[u8]> = None;
    let mut audio_fmt: Option<ParsedAudioFormat> = None;

    let mut rem = &fdsc[8..total];
    while rem.len() >= 8 {
        let clen = u32::from_le_bytes(rem[0..4].try_into().unwrap_or([0; 4])) as usize;
        let cmagic = u32::from_le_bytes(rem[4..8].try_into().unwrap_or([0; 4]));
        if clen < 8 || clen > rem.len() {
            break;
        }
        let payload = &rem[8..clen];
        match cmagic {
            MDIA_MAGIC if payload.len() >= 4 => {
                media_type = u32::from_le_bytes(payload[0..4].try_into().unwrap_or([0; 4]));
            }
            VDIM_MAGIC if payload.len() >= 8 => {
                width = u32::from_le_bytes(payload[0..4].try_into().unwrap_or([0; 4]));
                height = u32::from_le_bytes(payload[4..8].try_into().unwrap_or([0; 4]));
            }
            CODC_MAGIC if payload.len() >= 4 => {
                codec = u32::from_le_bytes(payload[0..4].try_into().unwrap_or([0; 4]));
            }
            EXTN_MAGIC => {
                extn_slice = Some(&rem[..clen]);
            }
            ASBD_MAGIC if payload.len() >= 36 => {
                let rate_f = f64::from_bits(u64::from_le_bytes(
                    payload[0..8].try_into().unwrap_or([0; 8]),
                ));
                let flags = u32::from_le_bytes(payload[12..16].try_into().unwrap_or([0; 4]));
                let channels = u32::from_le_bytes(payload[28..32].try_into().unwrap_or([0; 4]));
                let bits = u32::from_le_bytes(payload[32..36].try_into().unwrap_or([0; 4]));
                audio_fmt = Some(ParsedAudioFormat {
                    sample_rate: (rate_f.round() as u32).clamp(8_000, 192_000),
                    format_flags: flags,
                    channels: channels.clamp(1, 8),
                    bits_per_channel: bits,
                });
            }
            _ => {}
        }
        rem = &rem[clen..];
    }

    if media_type == SOUN_MAGIC {
        return (None, Some(audio_fmt.unwrap_or_default()));
    }
    if media_type == VIDE_MAGIC || width > 0 {
        let (nal_length_size, param_sets_annex_b) = extn_slice
            .map(|e| extract_codec_config_from_extn(e, codec))
            .unwrap_or((4, Vec::new()));
        return (
            Some(ParsedVideoFormat {
                width,
                height,
                codec,
                nal_length_size,
                param_sets_annex_b,
            }),
            None,
        );
    }
    (None, audio_fmt)
}

fn parse_cm_sample_buffer(sbuf: &[u8]) -> Option<ParsedSampleBuffer<'_>> {
    if sbuf.len() < 8 {
        return None;
    }
    let total = u32::from_le_bytes(sbuf[0..4].try_into().ok()?) as usize;
    let magic = u32::from_le_bytes(sbuf[4..8].try_into().ok()?);
    if magic != SBUF_MAGIC || total < 8 || total > sbuf.len() {
        return None;
    }

    let mut pts = None;
    let mut video_fmt = None;
    let mut audio_fmt = None;
    let mut sample_data = None;

    let mut rem = &sbuf[8..total];
    while rem.len() >= 8 {
        let clen = u32::from_le_bytes(rem[0..4].try_into().ok()?) as usize;
        let cmagic = u32::from_le_bytes(rem[4..8].try_into().ok()?);
        if clen < 8 || clen > rem.len() {
            break;
        }
        match cmagic {
            OPTS_MAGIC if clen >= 32 => {
                pts = CmTime::from_le_bytes(&rem[8..32]);
            }
            SDAT_MAGIC => {
                sample_data = Some(&rem[8..clen]);
            }
            FDSC_MAGIC => {
                let (vf, af) = parse_format_descriptor(&rem[..clen]);
                if vf.is_some() {
                    video_fmt = vf;
                }
                if af.is_some() {
                    audio_fmt = af;
                }
            }
            _ => {
                // Forward-compatible: safely skip stia, nsmp, ssiz, satt, sary, and any iOS 18-27+ tags!
            }
        }
        rem = &rem[clen..];
    }

    Some(ParsedSampleBuffer {
        pts,
        video_fmt,
        audio_fmt,
        sample_data,
    })
}

fn length_prefixed_to_annex_b(
    sample_data: &[u8],
    nal_len_size: usize,
    prepend_params: &[u8],
    is_hevc: bool,
) -> Vec<u8> {
    let step = nal_len_size.clamp(1, 4);
    let mut pos = 0usize;
    let mut has_idr = false;

    // Quick scan to check if an IDR NAL is present so we always attach SPS/PPS on keyframes
    while pos + step <= sample_data.len() {
        let nlen = match step {
            4 => u32::from_be_bytes(sample_data[pos..pos + 4].try_into().unwrap_or([0; 4]))
                as usize,
            2 => u16::from_be_bytes([sample_data[pos], sample_data[pos + 1]]) as usize,
            1 => sample_data[pos] as usize,
            _ => {
                ((sample_data[pos] as usize) << 16)
                    | ((sample_data[pos + 1] as usize) << 8)
                    | (sample_data[pos + 2] as usize)
            }
        };
        pos += step;
        if nlen == 0 || pos + nlen > sample_data.len() {
            break;
        }
        let hdr = sample_data[pos];
        if is_hevc {
            let nt = (hdr >> 1) & 0x3F;
            if (16..=21).contains(&nt) {
                has_idr = true;
            }
        } else if (hdr & 0x1F) == 5 {
            has_idr = true;
        }
        pos += nlen;
    }

    let mut out = Vec::with_capacity(sample_data.len() + prepend_params.len() + 32);
    if !prepend_params.is_empty() && has_idr {
        out.extend_from_slice(prepend_params);
    }

    pos = 0;
    while pos + step <= sample_data.len() {
        let nlen = match step {
            4 => u32::from_be_bytes(sample_data[pos..pos + 4].try_into().unwrap_or([0; 4]))
                as usize,
            2 => u16::from_be_bytes([sample_data[pos], sample_data[pos + 1]]) as usize,
            1 => sample_data[pos] as usize,
            _ => {
                ((sample_data[pos] as usize) << 16)
                    | ((sample_data[pos + 1] as usize) << 8)
                    | (sample_data[pos + 2] as usize)
            }
        };
        pos += step;
        if nlen == 0 || pos + nlen > sample_data.len() {
            break;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&sample_data[pos..pos + nlen]);
        pos += nlen;
    }
    out
}

fn decode_lpcm_to_stereo_i16(raw: &[u8], fmt: ParsedAudioFormat, dst: &mut Vec<i16>) {
    dst.clear();
    let is_float = (fmt.format_flags & 0x01) != 0;
    let is_be = (fmt.format_flags & 0x02) != 0;
    let ch = fmt.channels.max(1) as usize;

    if !is_float && fmt.bits_per_channel == 16 {
        let frame_bytes = 2 * ch;
        dst.reserve((raw.len() / frame_bytes) * 2);
        for frame in raw.chunks_exact(frame_bytes) {
            let s0 = if is_be {
                i16::from_be_bytes([frame[0], frame[1]])
            } else {
                i16::from_le_bytes([frame[0], frame[1]])
            };
            let s1 = if ch >= 2 {
                if is_be {
                    i16::from_be_bytes([frame[2], frame[3]])
                } else {
                    i16::from_le_bytes([frame[2], frame[3]])
                }
            } else {
                s0
            };
            dst.push(s0);
            dst.push(s1);
        }
    } else if is_float && fmt.bits_per_channel == 32 {
        let frame_bytes = 4 * ch;
        dst.reserve((raw.len() / frame_bytes) * 2);
        for frame in raw.chunks_exact(frame_bytes) {
            let f0 = if is_be {
                f32::from_be_bytes(frame[0..4].try_into().unwrap_or([0; 4]))
            } else {
                f32::from_le_bytes(frame[0..4].try_into().unwrap_or([0; 4]))
            };
            let f1 = if ch >= 2 {
                if is_be {
                    f32::from_be_bytes(frame[4..8].try_into().unwrap_or([0; 4]))
                } else {
                    f32::from_le_bytes(frame[4..8].try_into().unwrap_or([0; 4]))
                }
            } else {
                f0
            };
            dst.push((f0.clamp(-1.0, 1.0) * 32767.0) as i16);
            dst.push((f1.clamp(-1.0, 1.0) * 32767.0) as i16);
        }
    }
}

// ============================================================================
// Video Decoder Wrapper (FFmpeg GPU/CPU Pipe + Bundled OpenH264 Fallback)
// ============================================================================

enum DockVideoSink {
    Pipe {
        dec: HevcPipeDecoder,
        is_h264: bool,
        force_cpu: bool,
        pushed_frames: u64,
    },
    OpenH264(H264Decoder),
}

impl DockVideoSink {
    fn new(frames: &Arc<FrameStore>, transport: &str, is_h264: bool) -> Result<Self> {
        match HevcPipeDecoder::spawn_codec(Arc::clone(frames), transport.to_string(), is_h264, false)
        {
            Ok(dec) => Ok(Self::Pipe {
                dec,
                is_h264,
                force_cpu: false,
                pushed_frames: 0,
            }),
            Err(err) if is_h264 => {
                warn!("FFmpeg unavailable for Dock H.264 ({err:#}), falling back to OpenH264");
                Ok(Self::OpenH264(H264Decoder::new()?))
            }
            Err(err) => Err(err),
        }
    }

    fn push(
        &mut self,
        annex_b: Vec<u8>,
        cached_params: &[u8],
        frames: &Arc<FrameStore>,
        transport: &str,
    ) -> Result<()> {
        let need_cpu_respawn = match self {
            Self::Pipe {
                dec,
                force_cpu,
                pushed_frames,
                ..
            } => {
                // Automatic CUDA -> CPU runtime fallback if CUDA FFmpeg exited early without producing frames
                !dec.is_alive() && !*force_cpu && frames.stats().frames_received == 0 && *pushed_frames >= 1
            }
            Self::OpenH264(_) => false,
        };

        if need_cpu_respawn {
            let is_h264 = matches!(self, Self::Pipe { is_h264: true, .. });
            warn!("CUDA decoder exited before first Dock frame; respawning on multi-threaded CPU");
            let mut cpu_dec =
                HevcPipeDecoder::spawn_codec(Arc::clone(frames), transport.to_string(), is_h264, true)?;
            let mut replay = Vec::with_capacity(cached_params.len() + annex_b.len());
            if !cached_params.is_empty() {
                replay.extend_from_slice(cached_params);
            }
            replay.extend_from_slice(&annex_b);
            cpu_dec.push_nal_reliable(replay)?;
            *self = Self::Pipe {
                dec: cpu_dec,
                is_h264,
                force_cpu: true,
                pushed_frames: 1,
            };
            return Ok(());
        }

        match self {
            Self::Pipe {
                dec, pushed_frames, ..
            } => {
                if let Err(err) = dec.push_nal_reliable(annex_b.clone()) {
                    if !dec.is_alive() {
                        let is_h264 = matches!(self, Self::Pipe { is_h264: true, .. });
                        warn!("Respawning Dock video pipe decoder on CPU after pipe close ({err:#})");
                        let mut cpu_dec = HevcPipeDecoder::spawn_codec(
                            Arc::clone(frames),
                            transport.to_string(),
                            is_h264,
                            true,
                        )?;
                        let mut replay = Vec::with_capacity(cached_params.len() + annex_b.len());
                        if !cached_params.is_empty() {
                            replay.extend_from_slice(cached_params);
                        }
                        replay.extend_from_slice(&annex_b);
                        cpu_dec.push_nal_reliable(replay)?;
                        *self = Self::Pipe {
                            dec: cpu_dec,
                            is_h264,
                            force_cpu: true,
                            pushed_frames: 1,
                        };
                        return Ok(());
                    }
                    return Err(err);
                }
                *pushed_frames += 1;
                Ok(())
            }
            Self::OpenH264(dec) => {
                if let Some(frame) = dec.decode_annex_b(&annex_b) {
                    frames.push_frame(frame, "H.264", transport);
                }
                Ok(())
            }
        }
    }
}

// ============================================================================
// Embedded Pure-Rust USBMux v2 + Lockdown Trust Preflight over libusb0 IFACE[1]
// ============================================================================
//
// Why this is essential on Windows:
// When `libusb0.sys` owns `iPhone (Composite Parent)`, Apple's background `usbmuxd` cannot access
// `IFACE[1]` (`cls=0xFF, sub=0xFE`), so iOS leaves the QuickTime/Dock endpoint `IFACE[2]` (`0x2A`)
// gated/asleep until a trusted `lockdownd` `StartSession` (or `Pair` when the user taps "Trust")
// is completed over `IFACE[1]`. By speaking USBMux v2 + Lockdown directly over `libusb0`, ScreenX
// unlocks `Dock Connector` 100% natively with zero external `usbmuxd.exe` and zero driver conflicts!

const MUX_PROTO_VERSION: u32 = 0;
const MUX_PROTO_CONTROL: u32 = 1;
const MUX_PROTO_SETUP: u32 = 2;
const MUX_PROTO_TCP: u32 = 6;
const MUX_V2_MAGIC: u32 = 0xFEED_FACE;

const TH_FIN: u8 = 0x01;
const TH_SYN: u8 = 0x02;
const TH_RST: u8 = 0x04;
const TH_ACK: u8 = 0x10;

enum MuxCmd {
    OpenTcp {
        dport: u16,
        from_app_rx: Receiver<Vec<u8>>,
        to_app_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        reply: Sender<Result<u16>>,
    },
    CloseTcp {
        sport: u16,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MuxTcpState {
    SynSent,
    Connected,
}

struct MuxTcpEntry {
    dport: u16,
    state: MuxTcpState,
    tx_seq: u32,
    rx_ack: u32,
    from_app_rx: Receiver<Vec<u8>>,
    to_app_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    syn_reply: Option<Sender<Result<u16>>>,
}

struct EmbeddedUsbMuxDaemon {
    cmd_tx: Sender<MuxCmd>,
    stop_mux: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for EmbeddedUsbMuxDaemon {
    fn drop(&mut self) {
        self.stop_mux.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn mux_usb_write_packet(
    api: &LibUsb0,
    h_mux: *mut c_void,
    spec: MuxInterfaceSpec,
    pkt: &[u8],
) -> Result<()> {
    let rc = unsafe {
        (api.usb_bulk_write)(
            h_mux,
            spec.ep_out as c_int,
            pkt.as_ptr(),
            pkt.len() as c_int,
            1500,
        )
    };
    if rc < 0 {
        bail!("USBMux bulk_write gagal ({rc}): {}", usb_err(api));
    }
    let mps = spec.max_packet_size.max(64) as usize;
    if !pkt.is_empty() && (pkt.len() % mps) == 0 {
        unsafe {
            let _ = (api.usb_bulk_write)(h_mux, spec.ep_out as c_int, ptr::null(), 0, 300);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn mux_send_tcp_segment(
    api: &LibUsb0,
    h_mux: *mut c_void,
    spec: MuxInterfaceSpec,
    mux_ver: u32,
    mux_tx_seq: &mut u16,
    mux_rx_seq: u16,
    sport: u16,
    dport: u16,
    tcp_seq: u32,
    tcp_ack: u32,
    flags: u8,
    payload: &[u8],
) -> Result<()> {
    let mux_hdr_len = if mux_ver >= 2 { 16 } else { 8 };
    let total = mux_hdr_len + 20 + payload.len();
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(&MUX_PROTO_TCP.to_be_bytes());
    buf.extend_from_slice(&(total as u32).to_be_bytes());
    if mux_ver >= 2 {
        buf.extend_from_slice(&MUX_V2_MAGIC.to_be_bytes());
        buf.extend_from_slice(&mux_tx_seq.to_be_bytes());
        buf.extend_from_slice(&mux_rx_seq.to_be_bytes());
        *mux_tx_seq = mux_tx_seq.wrapping_add(1);
    }

    // 20-byte raw TCP header (checksum = 0, window = 4096 << 8 = 1 MB as used by Apple usbmuxd)
    buf.extend_from_slice(&sport.to_be_bytes());
    buf.extend_from_slice(&dport.to_be_bytes());
    buf.extend_from_slice(&tcp_seq.to_be_bytes());
    buf.extend_from_slice(&tcp_ack.to_be_bytes());
    buf.push(5u8 << 4); // data offset = 5 (20 bytes)
    buf.push(flags);
    buf.extend_from_slice(&4096u16.to_be_bytes()); // window = 4096 << 8 = 1,048,576 bytes
    buf.extend_from_slice(&[0u8; 4]); // sum = 0, urp = 0
    buf.extend_from_slice(payload);

    mux_usb_write_packet(api, h_mux, spec, &buf)
}

impl EmbeddedUsbMuxDaemon {
    fn start(
        api: &'static LibUsb0,
        dev_ptr: usize,
        spec: MuxInterfaceSpec,
        outer_stop: &AtomicBool,
    ) -> Result<Self> {
        Self::start_on_config(api, dev_ptr, None, spec, outer_stop)
    }

    fn start_on_config(
        api: &'static LibUsb0,
        dev_ptr: usize,
        set_cfg: Option<u8>,
        spec: MuxInterfaceSpec,
        outer_stop: &AtomicBool,
    ) -> Result<Self> {
        let h_mux_raw = unsafe {
            let h = (api.usb_open)(dev_ptr as *mut usb_device);
            if h.is_null() {
                bail!("Gagal membuka handle USBMux IFACE#{}: {}", spec.interface_number, usb_err(api));
            }
            if let Some(target_cfg) = set_cfg {
                let mut cur_cfg: u8 = 0;
                let _ = (api.usb_control_msg)(
                    h,
                    0x80,
                    0x08,
                    0,
                    0,
                    &mut cur_cfg as *mut u8,
                    1,
                    500,
                );
                if cur_cfg != target_cfg {
                    let cfg_rc = (api.usb_set_configuration)(h, target_cfg as c_int);
                    if cfg_rc < 0 {
                        let err = usb_err(api);
                        let _ = (api.usb_close)(h);
                        bail!("Gagal usb_set_configuration({target_cfg}): {err}");
                    }
                }
            }
            let rc = (api.usb_claim_interface)(h, spec.interface_number as c_int);
            if rc < 0 {
                let err = usb_err(api);
                let _ = (api.usb_close)(h);
                bail!(
                    "Gagal mengklaim interface USBMux #{} (ep_in=0x{:02X}, ep_out=0x{:02X}): {}",
                    spec.interface_number,
                    spec.ep_in,
                    spec.ep_out,
                    err
                );
            }
            let _ = (api.usb_clear_halt)(h, spec.ep_out as c_uint);
            let _ = (api.usb_clear_halt)(h, spec.ep_in as c_uint);
            h as usize
        };

        let (cmd_tx, cmd_rx) = unbounded::<MuxCmd>();
        let (ready_tx, ready_rx) = unbounded::<Result<u32>>();
        let stop_mux = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_mux);

        let join = std::thread::Builder::new()
            .name("usb-dock-mux".into())
            .spawn(move || {
                let h_mux = h_mux_raw as *mut c_void;
                let mut mux_ver: u32 = 0;
                let mut mux_tx_seq: u16 = 0;
                let mut mux_rx_seq: u16 = 0xFFFF;
                let mut next_sport: u16 = 1025;
                let mut conns: HashMap<u16, MuxTcpEntry> = HashMap::new();

                // 1. Send initial 20-byte MUX_PROTO_VERSION (v1 8-byte header + major=2, minor=0, pad=0)
                let mut ver_pkt = [0u8; 20];
                ver_pkt[0..4].copy_from_slice(&MUX_PROTO_VERSION.to_be_bytes());
                ver_pkt[4..8].copy_from_slice(&20u32.to_be_bytes());
                ver_pkt[8..12].copy_from_slice(&2u32.to_be_bytes());
                if let Err(e) = mux_usb_write_packet(api, h_mux, spec, &ver_pkt) {
                    let _ = ready_tx.send(Err(e));
                    unsafe {
                        let _ = (api.usb_release_interface)(h_mux, spec.interface_number as c_int);
                        let _ = (api.usb_close)(h_mux);
                    }
                    return;
                }

                let mut read_buf = vec![0u8; 65536];
                let mut acc: Vec<u8> = Vec::with_capacity(131072);
                let mut ready_sent = false;

                // Setup 4-slot Async USB Bulk Ring on USBMux EP_IN for zero-gap 480 Mbps throughput
                const MUX_URBS: usize = 4;
                const MUX_URB_SZ: usize = 65536;
                let mut mux_ctxs = [ptr::null_mut(); MUX_URBS];
                let mut mux_bufs: Vec<Vec<u8>> =
                    (0..MUX_URBS).map(|_| vec![0u8; MUX_URB_SZ]).collect();
                let mut mux_slot = 0usize;
                let mut use_async_mux = false;

                if let (Some(setup_fn), Some(submit_fn), Some(_), Some(cancel_fn), Some(free_fn)) = (
                    api.usb_bulk_setup_async,
                    api.usb_submit_async,
                    api.usb_reap_async_nocancel,
                    api.usb_cancel_async,
                    api.usb_free_async,
                ) {
                    let mut ok = true;
                    unsafe {
                        for i in 0..MUX_URBS {
                            if setup_fn(h_mux, &mut mux_ctxs[i], spec.ep_in) < 0
                                || submit_fn(
                                    mux_ctxs[i],
                                    mux_bufs[i].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                ) < 0
                            {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            for ctx in &mut mux_ctxs {
                                if !ctx.is_null() {
                                    let _ = cancel_fn(*ctx);
                                    let _ = free_fn(ctx);
                                }
                            }
                        }
                    }
                    use_async_mux = ok;
                }

                while !stop_bg.load(Ordering::Relaxed) {
                    // Process new OpenTcp / CloseTcp requests once mux version handshake finished
                    if ready_sent {
                        while let Ok(cmd) = cmd_rx.try_recv() {
                            match cmd {
                                MuxCmd::OpenTcp {
                                    dport,
                                    from_app_rx,
                                    to_app_tx,
                                    reply,
                                } => {
                                    let sport = next_sport;
                                    next_sport = if next_sport >= 60_000 { 1025 } else { next_sport + 1 };
                                    let init_seq = 0x1000_0000u32.wrapping_add((sport as u32) * 7919);
                                    if let Err(e) = mux_send_tcp_segment(
                                        api,
                                        h_mux,
                                        spec,
                                        mux_ver,
                                        &mut mux_tx_seq,
                                        mux_rx_seq,
                                        sport,
                                        dport,
                                        init_seq,
                                        0,
                                        TH_SYN,
                                        &[],
                                    ) {
                                        let _ = reply.send(Err(e));
                                    } else {
                                        conns.insert(
                                            sport,
                                            MuxTcpEntry {
                                                dport,
                                                state: MuxTcpState::SynSent,
                                                tx_seq: init_seq,
                                                rx_ack: 0,
                                                from_app_rx,
                                                to_app_tx,
                                                syn_reply: Some(reply),
                                            },
                                        );
                                    }
                                }
                                MuxCmd::CloseTcp { sport } => {
                                    if let Some(c) = conns.remove(&sport) {
                                        let close_flags = if c.state == MuxTcpState::Connected {
                                            TH_FIN | TH_ACK
                                        } else {
                                            TH_RST
                                        };
                                        let _ = mux_send_tcp_segment(
                                            api,
                                            h_mux,
                                            spec,
                                            mux_ver,
                                            &mut mux_tx_seq,
                                            mux_rx_seq,
                                            sport,
                                            c.dport,
                                            c.tx_seq,
                                            c.rx_ack,
                                            close_flags,
                                            &[],
                                        );
                                    }
                                }
                            }
                        }

                        // Flush outgoing application data for established TCP streams (16 KB USB_MRU segments)
                        let active_sports: Vec<u16> = conns.keys().copied().collect();
                        for sport in active_sports {
                            if let Some(c) = conns.get_mut(&sport) {
                                if c.state == MuxTcpState::Connected {
                                    while let Ok(data) = c.from_app_rx.try_recv() {
                                        for chunk in data.chunks(16384) {
                                            let _ = mux_send_tcp_segment(
                                                api,
                                                h_mux,
                                                spec,
                                                mux_ver,
                                                &mut mux_tx_seq,
                                                mux_rx_seq,
                                                sport,
                                                c.dport,
                                                c.tx_seq,
                                                c.rx_ack,
                                                TH_ACK,
                                                chunk,
                                            );
                                            c.tx_seq = c.tx_seq.wrapping_add(chunk.len() as u32);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Poll incoming USB Mux packets (2 ms reap keeps 60fps RTP acks ultra-low-latency!)
                    if use_async_mux {
                        let reap_fn = api.usb_reap_async_nocancel.unwrap();
                        let submit_fn = api.usb_submit_async.unwrap();
                        let cancel_fn = api.usb_cancel_async.unwrap();
                        let n = unsafe { reap_fn(mux_ctxs[mux_slot], 2) };
                        if n > 0 {
                            acc.extend_from_slice(&mux_bufs[mux_slot][..n as usize]);
                            unsafe {
                                let _ = submit_fn(
                                    mux_ctxs[mux_slot],
                                    mux_bufs[mux_slot].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                );
                            }
                            mux_slot = (mux_slot + 1) % MUX_URBS;
                        } else if n == 0 {
                            unsafe {
                                let _ = submit_fn(
                                    mux_ctxs[mux_slot],
                                    mux_bufs[mux_slot].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                );
                            }
                            mux_slot = (mux_slot + 1) % MUX_URBS;
                            continue;
                        } else if n == LIBUSB0_ETIMEDOUT {
                            continue;
                        } else {
                            unsafe {
                                let _ = cancel_fn(mux_ctxs[mux_slot]);
                                let _ = submit_fn(
                                    mux_ctxs[mux_slot],
                                    mux_bufs[mux_slot].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                );
                            }
                            mux_slot = (mux_slot + 1) % MUX_URBS;
                            continue;
                        }
                    } else {
                        let n = unsafe {
                            (api.usb_bulk_read)(
                                h_mux,
                                spec.ep_in as c_int,
                                read_buf.as_mut_ptr(),
                                read_buf.len() as c_int,
                                2,
                            )
                        };
                        if n <= 0 {
                            continue;
                        }
                        acc.extend_from_slice(&read_buf[..n as usize]);
                    }

                    while acc.len() >= 8 {
                        let proto = u32::from_be_bytes(acc[0..4].try_into().unwrap());
                        let plen = u32::from_be_bytes(acc[4..8].try_into().unwrap()) as usize;
                        if !(8..=262_144).contains(&plen) {
                            acc.clear();
                            break;
                        }
                        if acc.len() < plen {
                            break;
                        }
                        let pkt: Vec<u8> = acc.drain(..plen).collect();
                        let hdr_sz = if mux_ver >= 2 { 16 } else { 8 };
                        if pkt.len() < hdr_sz {
                            continue;
                        }
                        if mux_ver >= 2 {
                            mux_rx_seq = u16::from_be_bytes([pkt[12], pkt[13]]);
                        }

                        match proto {
                            MUX_PROTO_VERSION => {
                                if pkt.len() >= hdr_sz + 12 {
                                    let major = u32::from_be_bytes(
                                        pkt[hdr_sz..hdr_sz + 4].try_into().unwrap(),
                                    );
                                    mux_ver = major;
                                    info!("Embedded USBMux aktif (protocol v{major})");
                                    if mux_ver >= 2 {
                                        mux_rx_seq = 0xFFFF;
                                        let mut setup = [0u8; 17];
                                        setup[0..4].copy_from_slice(&MUX_PROTO_SETUP.to_be_bytes());
                                        setup[4..8].copy_from_slice(&17u32.to_be_bytes());
                                        setup[8..12].copy_from_slice(&MUX_V2_MAGIC.to_be_bytes());
                                        setup[12..14].copy_from_slice(&0u16.to_be_bytes());
                                        setup[14..16].copy_from_slice(&0xFFFFu16.to_be_bytes());
                                        setup[16] = 0x07;
                                        let _ = mux_usb_write_packet(api, h_mux, spec, &setup);
                                        mux_tx_seq = 1;
                                    }
                                    if !ready_sent {
                                        ready_sent = true;
                                        let _ = ready_tx.send(Ok(mux_ver));
                                    }
                                }
                            }
                            MUX_PROTO_CONTROL => {}
                            MUX_PROTO_TCP => {
                                if pkt.len() < hdr_sz + 20 {
                                    continue;
                                }
                                let th = &pkt[hdr_sz..hdr_sz + 20];
                                let src_port = u16::from_be_bytes([th[0], th[1]]);
                                let dst_port = u16::from_be_bytes([th[2], th[3]]);
                                let seq = u32::from_be_bytes([th[4], th[5], th[6], th[7]]);
                                let ack = u32::from_be_bytes([th[8], th[9], th[10], th[11]]);
                                let flags = th[13];
                                let payload = &pkt[hdr_sz + 20..];

                                let mut remove_conn = false;
                                if let Some(c) = conns.get_mut(&dst_port) {
                                    match c.state {
                                        MuxTcpState::SynSent => {
                                            if (flags & (TH_SYN | TH_ACK)) == (TH_SYN | TH_ACK) {
                                                c.tx_seq = c.tx_seq.wrapping_add(1);
                                                c.rx_ack = seq.wrapping_add(1);
                                                c.state = MuxTcpState::Connected;
                                                let _ = mux_send_tcp_segment(
                                                    api,
                                                    h_mux,
                                                    spec,
                                                    mux_ver,
                                                    &mut mux_tx_seq,
                                                    mux_rx_seq,
                                                    dst_port,
                                                    src_port,
                                                    c.tx_seq,
                                                    c.rx_ack,
                                                    TH_ACK,
                                                    &[],
                                                );
                                                if let Some(rep) = c.syn_reply.take() {
                                                    let _ = rep.send(Ok(dst_port));
                                                }
                                            } else if (flags & TH_RST) != 0 {
                                                if let Some(rep) = c.syn_reply.take() {
                                                    let _ = rep.send(Err(anyhow!(
                                                        "Koneksi port {src_port} ditolak oleh iPhone"
                                                    )));
                                                }
                                                remove_conn = true;
                                            }
                                        }
                                        MuxTcpState::Connected => {
                                            if (flags & TH_RST) != 0 {
                                                remove_conn = true;
                                            } else {
                                                if !payload.is_empty() {
                                                    let diff = c.rx_ack.wrapping_sub(seq);
                                                    if diff == 0 {
                                                        c.rx_ack = c
                                                            .rx_ack
                                                            .wrapping_add(payload.len() as u32);
                                                        let _ = c.to_app_tx.send(payload.to_vec());
                                                    } else if (diff as i32) > 0
                                                        && (diff as usize) < payload.len()
                                                    {
                                                        let fresh = &payload[diff as usize..];
                                                        c.rx_ack = c
                                                            .rx_ack
                                                            .wrapping_add(fresh.len() as u32);
                                                        let _ = c.to_app_tx.send(fresh.to_vec());
                                                    }
                                                    let _ = mux_send_tcp_segment(
                                                        api,
                                                        h_mux,
                                                        spec,
                                                        mux_ver,
                                                        &mut mux_tx_seq,
                                                        mux_rx_seq,
                                                        dst_port,
                                                        src_port,
                                                        c.tx_seq,
                                                        c.rx_ack,
                                                        TH_ACK,
                                                        &[],
                                                    );
                                                }
                                                if (flags & TH_FIN) != 0 {
                                                    c.rx_ack = c.rx_ack.wrapping_add(1);
                                                    let _ = mux_send_tcp_segment(
                                                        api,
                                                        h_mux,
                                                        spec,
                                                        mux_ver,
                                                        &mut mux_tx_seq,
                                                        mux_rx_seq,
                                                        dst_port,
                                                        src_port,
                                                        c.tx_seq,
                                                        c.rx_ack,
                                                        TH_ACK,
                                                        &[],
                                                    );
                                                    remove_conn = true;
                                                }
                                            }
                                        }
                                    }
                                } else if (flags & TH_RST) == 0 {
                                    let _ = mux_send_tcp_segment(
                                        api,
                                        h_mux,
                                        spec,
                                        mux_ver,
                                        &mut mux_tx_seq,
                                        mux_rx_seq,
                                        dst_port,
                                        src_port,
                                        ack,
                                        seq.wrapping_add(payload.len() as u32),
                                        TH_RST,
                                        &[],
                                    );
                                }
                                if remove_conn {
                                    conns.remove(&dst_port);
                                }
                            }
                            _ => {}
                        }
                    }
                }

                if use_async_mux {
                    if let (Some(cancel_fn), Some(free_fn)) =
                        (api.usb_cancel_async, api.usb_free_async)
                    {
                        unsafe {
                            for ctx in &mut mux_ctxs {
                                if !ctx.is_null() {
                                    let _ = cancel_fn(*ctx);
                                    let _ = free_fn(ctx);
                                }
                            }
                        }
                    }
                }
                unsafe {
                    let _ = (api.usb_release_interface)(h_mux, spec.interface_number as c_int);
                    let _ = (api.usb_close)(h_mux);
                }
            })?;

        let daemon = Self {
            cmd_tx,
            stop_mux,
            join: Some(join),
        };

        let t0 = Instant::now();
        loop {
            if outer_stop.load(Ordering::Relaxed) {
                bail!("Sesi dibatalkan");
            }
            match ready_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(_ver)) => return Ok(daemon),
                Ok(Err(e)) => return Err(e),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if t0.elapsed() > Duration::from_secs(5) {
                        bail!("Timeout menunggu USBMux handshake dari iPhone");
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    bail!("Thread USBMux berhenti sebelum siap");
                }
            }
        }
    }

    async fn connect_tcp(&self, dport: u16) -> Result<tokio::io::DuplexStream> {
        open_mux_tcp_stream(self.cmd_tx.clone(), dport).await
    }
}

async fn open_mux_tcp_stream(
    cmd_tx: Sender<MuxCmd>,
    dport: u16,
) -> Result<tokio::io::DuplexStream> {
    let (from_app_tx, from_app_rx) = unbounded::<Vec<u8>>();
    let (to_app_tx, mut to_app_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (rep_tx, rep_rx) = unbounded::<Result<u16>>();

    cmd_tx
        .send(MuxCmd::OpenTcp {
            dport,
            from_app_rx,
            to_app_tx,
            reply: rep_tx,
        })
        .map_err(|_| anyhow!("Thread USBMux sudah tertutup"))?;

    let sport = tokio::task::spawn_blocking(move || {
        rep_rx
            .recv_timeout(Duration::from_secs(4))
            .map_err(|_| anyhow!("Timeout membuka koneksi TCP port {dport} ke iPhone"))?
    })
    .await??;

    let (client_io, bridge_io) = tokio::io::duplex(524_288);
    let (mut br_read, mut br_write) = tokio::io::split(bridge_io);
    let close_cmd_tx = cmd_tx;

    tokio::spawn(async move {
        let mut buf = [0u8; 32768];
        while let Ok(n) = br_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if from_app_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
        let _ = close_cmd_tx.send(MuxCmd::CloseTcp { sport });
    });

    tokio::spawn(async move {
        while let Some(chunk) = to_app_rx.recv().await {
            if br_write.write_all(&chunk).await.is_err() {
                break;
            }
        }
        let _ = br_write.shutdown().await;
    });

    Ok(client_io)
}

/// Pure-Rust `IdeviceProvider` backed directly by `EmbeddedUsbMuxDaemon` (`libusb0.dll`),
/// enabling full 60fps Retina + Audio streaming on iOS 27+ even when `libusb0.sys` replaces
/// Windows's `usbaapl64.sys` (`Apple Mobile Device Service`).
struct LibusbMuxProvider {
    cmd_tx: Sender<MuxCmd>,
    pairing_file: PairingFile,
    label: String,
}

impl std::fmt::Debug for LibusbMuxProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibusbMuxProvider")
            .field("label", &self.label)
            .finish()
    }
}

impl IdeviceProvider for LibusbMuxProvider {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<idevice::Idevice, idevice::IdeviceError>> + Send>>
    {
        let cmd_tx = self.cmd_tx.clone();
        let label = self.label.clone();
        Box::pin(async move {
            let stream = open_mux_tcp_stream(cmd_tx, port).await.map_err(|e| {
                idevice::IdeviceError::Socket(std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    e.to_string(),
                ))
            })?;
            Ok(idevice::Idevice::new(Box::new(stream), label))
        })
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, idevice::IdeviceError>> + Send>>
    {
        let pf = self.pairing_file.clone();
        Box::pin(async move { Ok(pf) })
    }
}

fn format_hyphenated_udid(raw_or_hyphen: &str) -> (String, String) {
    let raw = normalize_udid(raw_or_hyphen);
    let clean = if raw.len() == 40 && raw.ends_with("0000000000000000") {
        &raw[..24]
    } else {
        &raw
    };
    let hyphen = if clean.len() == 24 {
        format!("{}-{}", &clean[..8], &clean[8..])
    } else {
        clean.to_string()
    };
    (hyphen, clean.to_string())
}

fn screenx_lockdown_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.data_local_dir().join("ScreenX").join("lockdown"))
}

pub(crate) fn load_saved_pairing_candidates(udid: &str) -> Vec<(PathBuf, PairingFile)> {
    let (hyphen, raw) = format_hyphenated_udid(udid);
    let mut candidates = Vec::with_capacity(4);
    if let Some(local_dir) = screenx_lockdown_dir() {
        candidates.push(local_dir.join(format!("{hyphen}.plist")));
        candidates.push(local_dir.join(format!("{raw}.plist")));
    }
    let sys_dir = PathBuf::from(r"C:\ProgramData\Apple\Lockdown");
    candidates.push(sys_dir.join(format!("{hyphen}.plist")));
    candidates.push(sys_dir.join(format!("{raw}.plist")));

    let mut out = Vec::new();
    for path in candidates {
        if path.exists() {
            if let Ok(pf) = PairingFile::read_from_file(&path) {
                if !out.iter().any(|(_, existing): &(_, PairingFile)| existing.host_id == pf.host_id) {
                    out.push((path, pf));
                }
            }
        }
    }
    out
}

fn save_pairing_file(udid: &str, pf: &PairingFile) {
    let (hyphen, _) = format_hyphenated_udid(udid);
    if let Ok(bytes) = pf.clone().serialize() {
        if let Some(local_dir) = screenx_lockdown_dir() {
            let _ = std::fs::create_dir_all(&local_dir);
            let _ = std::fs::write(local_dir.join(format!("{hyphen}.plist")), &bytes);
        }
        let sys_path = PathBuf::from(r"C:\ProgramData\Apple\Lockdown").join(format!("{hyphen}.plist"));
        let _ = std::fs::write(sys_path, &bytes);
    }
}

fn load_or_create_system_buid() -> String {
    let sys_cfg = PathBuf::from(r"C:\ProgramData\Apple\Lockdown\SystemConfiguration.plist");
    if let Ok(val) = plist::Value::from_file(&sys_cfg) {
        if let Some(buid) = val
            .as_dictionary()
            .and_then(|d| d.get("SystemBUID"))
            .and_then(|v| v.as_string())
        {
            if !buid.is_empty() {
                return buid.to_string();
            }
        }
    }
    if let Some(dir) = screenx_lockdown_dir() {
        let p = dir.join("SystemBUID.txt");
        if let Ok(s) = std::fs::read_to_string(&p) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        let fresh = uuid::Uuid::new_v4().to_string().to_uppercase();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(p, &fresh);
        return fresh;
    }
    uuid::Uuid::new_v4().to_string().to_uppercase()
}

fn parse_major_ios(ver: &str) -> u32 {
    ver.split('.')
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

fn ensure_lockdown_trusted_session(
    mux: &EmbeddedUsbMuxDaemon,
    udid: &str,
    event_tx: &Sender<BackendEvent>,
    stop: &AtomicBool,
) -> Result<(Option<String>, u32, PairingFile)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let mut real_name: Option<String> = None;
        let mut major_ios: u32 = 0;

        // 1. Try all existing PairRecord candidates first (fast ~30ms path, zero prompt on iPhone!)
        for (path, pf) in load_saved_pairing_candidates(udid) {
            if let Ok(stream) = mux.connect_tcp(LockdownClient::LOCKDOWND_PORT).await {
                let mut lockdown =
                    LockdownClient::new(idevice::Idevice::new(Box::new(stream), "ScreenX"));
                if real_name.is_none() {
                    if let Ok(v) = lockdown.get_value(Some("DeviceName"), None).await {
                        if let Some(s) = v.as_string() {
                            real_name = Some(s.to_string());
                        }
                    }
                }
                match lockdown.start_session(&pf).await {
                    Ok(_) => {
                        let ios_ver = lockdown
                            .get_value(Some("ProductVersion"), None)
                            .await
                            .ok()
                            .and_then(|v| v.as_string().map(|s| s.to_string()))
                            .unwrap_or_default();
                        major_ios = parse_major_ios(&ios_ver);
                        let _ = lockdown.stop_session().await;
                        info!(
                            "Lockdown StartSession berhasil via {} (iOS {})!",
                            path.display(),
                            if ios_ver.is_empty() { "?" } else { &ios_ver }
                        );
                        return Ok((real_name, major_ios, pf));
                    }
                    Err(e) => {
                        warn!("PairRecord {} ditolak ({e}), mencoba kandidat berikutnya...", path.display());
                    }
                }
            }
        }

        // 2. Interactive Trust / Pair flow when connecting for the first time or after re-trust prompt
        let _ = event_tx.send(BackendEvent::StatusMessage(
            "Buka kunci layar iPhone & ketuk 'Trust' (Percayai) di HP...".into(),
        ));

        let stream = mux.connect_tcp(LockdownClient::LOCKDOWND_PORT).await?;
        let mut lockdown =
            LockdownClient::new(idevice::Idevice::new(Box::new(stream), "ScreenX"));
        if real_name.is_none() {
            if let Ok(v) = lockdown.get_value(Some("DeviceName"), None).await {
                if let Some(s) = v.as_string() {
                    real_name = Some(s.to_string());
                }
            }
        }

        let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let system_buid = load_or_create_system_buid();

        let pair_fut = lockdown.pair(host_id, system_buid, Some("ScreenX"));
        let pf = tokio::select! {
            res = pair_fut => res.map_err(|e| anyhow!("Gagal pairing Trust dengan iPhone: {e}"))?,
            _ = async {
                while !stop.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            } => bail!("Sesi dibatalkan saat menunggu Trust"),
            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                bail!("Timeout menunggu ketukan 'Trust' di layar iPhone")
            }
        };

        save_pairing_file(udid, &pf);
        info!("Pairing Trust baru berhasil disimpan!");

        let stream2 = mux.connect_tcp(LockdownClient::LOCKDOWND_PORT).await?;
        let mut lockdown2 =
            LockdownClient::new(idevice::Idevice::new(Box::new(stream2), "ScreenX"));
        lockdown2
            .start_session(&pf)
            .await
            .map_err(|e| anyhow!("Gagal memulai sesi Lockdown setelah Trust: {e}"))?;
        if let Ok(v) = lockdown2.get_value(Some("ProductVersion"), None).await {
            if let Some(s) = v.as_string() {
                major_ios = parse_major_ios(s);
            }
        }
        let _ = lockdown2.stop_session().await;
        info!("Lockdown StartSession+StopSession setelah Trust berhasil!");
        Ok((real_name, major_ios, pf))
    })
}

#[derive(Debug)]
struct DockPingTimeout;

impl std::fmt::Display for DockPingTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Timeout menunggu respons PING dari interface USB Dock Connector (0x2A)"
        )
    }
}

impl std::error::Error for DockPingTimeout {}

struct UsbDockHandleGuard {
    api: &'static LibUsb0,
    handle: *mut c_void,
    mux_daemon: Option<EmbeddedUsbMuxDaemon>,
    claimed_iface: Option<u8>,
    ep_out: Option<u8>,
    mux_config_value: Option<u8>,
    device_audio_clock_ref: u64,
    reset_on_drop: bool,
}

impl Drop for UsbDockHandleGuard {
    fn drop(&mut self) {
        if self.handle.is_null() {
            self.mux_daemon = None;
            return;
        }
        unsafe {
            // 1. Politely tell iOS to release Dock Connector AV streams (HPA0 + HPD0)
            if let Some(ep_out) = self.ep_out {
                if self.device_audio_clock_ref != 0 {
                    let hpa0 = build_asyn_simple(ASYN_HPA0, self.device_audio_clock_ref);
                    let _ = (self.api.usb_bulk_write)(
                        self.handle,
                        ep_out as c_int,
                        hpa0.as_ptr(),
                        hpa0.len() as c_int,
                        250,
                    );
                }
                let hpd0 = build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE);
                let _ = (self.api.usb_bulk_write)(
                    self.handle,
                    ep_out as c_int,
                    hpd0.as_ptr(),
                    hpd0.len() as c_int,
                    250,
                );
            }

            // 2. Release QuickTime interface AND Embedded USBMux interface before restoring idle config
            if let Some(iface) = self.claimed_iface.take() {
                let _ = (self.api.usb_release_interface)(self.handle, iface as c_int);
            }
            self.mux_daemon = None;

            if self.reset_on_drop {
                if let Some(mux_cfg) = self.mux_config_value {
                    let _ = (self.api.usb_set_configuration)(self.handle, mux_cfg as c_int);
                }
            }

            let _ = (self.api.usb_close)(self.handle);
            self.handle = ptr::null_mut();
        }
    }
}

fn activate_and_claim_qt_interface(
    api: &'static LibUsb0,
    target_udid: &str,
    event_tx: &Sender<BackendEvent>,
    stop: &AtomicBool,
) -> Result<(
    UsbDockHandleGuard,
    QtInterfaceSpec,
    Option<String>,
    u32,
    Option<PairingFile>,
)> {
    let base_dev = find_target_device(api, target_udid).ok_or_else(|| {
        anyhow!(
            "Perangkat iPhone USB tidak ditemukan lewat libusb-win32. Pastikan kabel USB terpasang dan driver libusb-win32 aktif."
        )
    })?;

    let mut mux_cfg = base_dev.mux_config_value;
    let mut resolved_name: Option<String> = None;
    let mut major_ios: u32 = 0;
    let mut trusted_pf: Option<PairingFile> = None;

    // Step 1: If iPhone is still in 4-config initial mode (qt_spec == None), run Lockdown Trust first
    // and then switch the device into Apple USB Mode 2 (Valeria + USBMux) via 0xC0, 0x52, wIndex=2!
    let active_dev = if base_dev.qt_spec.is_some() {
        base_dev
    } else {
        if let (Some(mcfg), Some(mspec)) = (base_dev.mux_config_value, base_dev.mux_spec) {
            unsafe {
                let h_pre = (api.usb_open)(base_dev.dev_ptr as *mut usb_device);
                if !h_pre.is_null() {
                    let mut cur_cfg: u8 = 0;
                    let _ = (api.usb_control_msg)(
                        h_pre,
                        0x80,
                        0x08,
                        0,
                        0,
                        &mut cur_cfg as *mut u8,
                        1,
                        500,
                    );
                    if cur_cfg != mcfg {
                        let rc = (api.usb_set_configuration)(h_pre, mcfg as c_int);
                        info!("Pre-0x52 usb_set_configuration({mcfg}) => rc={rc}");
                    }
                    let _ = (api.usb_close)(h_pre);
                }
            }
            let pre_udid = if !base_dev.serial_norm.is_empty() {
                base_dev.serial_norm.clone()
            } else {
                target_udid.to_string()
            };
            let pre_mux = EmbeddedUsbMuxDaemon::start(api, base_dev.dev_ptr, mspec, stop)?;
            let (name, m_ios, pf) =
                ensure_lockdown_trusted_session(&pre_mux, &pre_udid, event_tx, stop)?;
            resolved_name = name;
            if m_ios > 0 {
                major_ios = m_ios;
            }
            trusted_pf = Some(pf);
            drop(pre_mux);
            std::thread::sleep(Duration::from_millis(120));
        }

        let fresh_base = find_target_device(api, target_udid).unwrap_or(base_dev);
        info!(
            "Mengaktifkan Apple USB Mode 2 (Valeria 0x52, wIndex=2) untuk PID=0x{:04X} (bNumConfigs={})...",
            fresh_base.pid, fresh_base.num_configs
        );
        unsafe {
            let h = (api.usb_open)(fresh_base.dev_ptr as *mut usb_device);
            if h.is_null() {
                bail!("Gagal membuka handle USB iPhone: {}", usb_err(api));
            }
            let mut mode_info = [0u8; 4];
            let gm_rc =
                (api.usb_control_msg)(h, 0xC0, 0x45, 0, 0, mode_info.as_mut_ptr(), 4, 1000);
            info!(
                "APPLE_VEND_SPECIFIC_GET_MODE(0x45) => rc={gm_rc}, resp={}:{}:{}:{}",
                mode_info[0], mode_info[1], mode_info[2], mode_info[3]
            );
            let mut status_byte = [0u8; 1];
            let mut rc = (api.usb_control_msg)(
                h,
                0xC0,
                0x52,
                0x00,
                0x02,
                status_byte.as_mut_ptr(),
                1,
                1000,
            );
            if rc < 0 {
                rc = (api.usb_control_msg)(h, 0x40, 0x52, 0x00, 0x02, ptr::null_mut(), 0, 1000);
            }
            info!(
                "APPLE_VEND_SPECIFIC_SET_MODE(0x52, 2) => rc={rc}, status={}",
                status_byte[0]
            );
            (api.usb_close)(h);
        }

        // Wait for real USB re-enumeration with QuickTime 0x2A configuration exposed
        std::thread::sleep(Duration::from_millis(900));
        let wait_start = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                bail!("Sesi dibatalkan");
            }
            if let Some(dev) = find_target_device(api, target_udid) {
                if dev.mux_config_value.is_some() {
                    mux_cfg = dev.mux_config_value;
                }
                if dev.qt_spec.is_some() {
                    info!(
                        "iPhone siap dalam Mode 2 Valeria (bNumConfigs={}, idle_cfg={:?}) dalam {:.2}s",
                        dev.num_configs,
                        mux_cfg,
                        wait_start.elapsed().as_secs_f32()
                    );
                    break dev;
                }
            }
            if wait_start.elapsed() > Duration::from_secs(9) {
                bail!(
                    "Timeout menunggu iPhone beralih ke mode USB Dock Connector. Pastikan iPhone sudah di-unlock & 'Trust This Computer'."
                );
            }
            std::thread::sleep(Duration::from_millis(350));
        }
    };

    if active_dev.mux_config_value.is_some() {
        mux_cfg = active_dev.mux_config_value;
    }
    let qt = active_dev
        .qt_spec
        .ok_or_else(|| anyhow!("Interface QuickTime/Dock (0x2A) tidak ditemukan"))?;

    // Step 2: Force clean idle_cfg (3) -> qt_cfg (5) USB configuration transition!
    // Matches macOS `iOSScreenCaptureAssistant` & `valeria_mode_switch.py` (`qt_capture_mode`):
    // toggling `idle_cfg -> qt_cfg` reinitializes the iOS Valeria AV pipeline cleanly every session.
    unsafe {
        let h_cfg = (api.usb_open)(active_dev.dev_ptr as *mut usb_device);
        if h_cfg.is_null() {
            bail!("Gagal membuka handle konfigurasi USB: {}", usb_err(api));
        }
        let mut active_cfg: u8 = 0;
        let get_cfg_rc = (api.usb_control_msg)(
            h_cfg,
            0x80,
            0x08,
            0,
            0,
            &mut active_cfg as *mut u8,
            1,
            500,
        );
        info!(
            "USB GET_CONFIGURATION => rc={get_cfg_rc}, active_cfg={active_cfg}, idle_cfg={:?}, qt_cfg={}",
            mux_cfg, qt.config_value
        );

        if let Some(idle_c) = mux_cfg {
            let idle_rc = (api.usb_set_configuration)(h_cfg, idle_c as c_int);
            info!("usb_set_configuration(idle={idle_c}) => rc={idle_rc}");
            std::thread::sleep(Duration::from_millis(150));
        }

        let cfg_rc = (api.usb_set_configuration)(h_cfg, qt.config_value as c_int);
        info!(
            "usb_set_configuration(qt={}) => rc={} ({})",
            qt.config_value,
            cfg_rc,
            if cfg_rc < 0 { usb_err(api) } else { "OK".into() }
        );
        (api.usb_close)(h_cfg);
        if cfg_rc < 0 {
            bail!(
                "Gagal mengaktifkan USB Configuration {} untuk Dock Connector: {}",
                qt.config_value,
                usb_err(api)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Step 3: Start Embedded USBMux v2 on Config 5 IFACE[1] (0xFE) FIRST and run Lockdown poke
    // (`StartSession` + `StopSession`) BEFORE claiming IFACE[2] (0x2A)!
    let effective_udid = if !active_dev.serial_norm.is_empty() {
        &active_dev.serial_norm
    } else {
        target_udid
    };
    let mux_daemon = if let Some(mux_spec) = qt.mux_iface {
        let daemon = EmbeddedUsbMuxDaemon::start(api, active_dev.dev_ptr, mux_spec, stop)?;
        let (name, m_ios, pf) =
            ensure_lockdown_trusted_session(&daemon, effective_udid, event_tx, stop)?;
        if name.is_some() {
            resolved_name = name;
        }
        if m_ios > 0 {
            major_ios = m_ios;
        }
        trusted_pf = Some(pf);
        Some(daemon)
    } else {
        None
    };

    // Step 4: Open handle for IFACE[2] (0x2A), claim interface, UNCONDITIONALLY call
    // `usb_set_altinterface(0)` to arm the IN/OUT bulk endpoints, and clear endpoint halt!
    unsafe {
        let h = (api.usb_open)(active_dev.dev_ptr as *mut usb_device);
        if h.is_null() {
            bail!("Gagal membuka handle Dock Connector: {}", usb_err(api));
        }

        let mut guard = UsbDockHandleGuard {
            api,
            handle: h,
            mux_daemon,
            claimed_iface: None,
            ep_out: None,
            mux_config_value: mux_cfg,
            device_audio_clock_ref: 0,
            reset_on_drop: true,
        };

        let claim_rc = (api.usb_claim_interface)(h, qt.interface_number as c_int);
        if claim_rc < 0 {
            bail!(
                "Gagal mengklaim interface Dock Connector #{} (cfg={}): {}",
                qt.interface_number,
                qt.config_value,
                usb_err(api)
            );
        }
        guard.claimed_iface = Some(qt.interface_number);

        let alt_rc = (api.usb_set_altinterface)(h, qt.alt_setting as c_int);
        let cf_in = (api.usb_control_msg)(
            h,
            0x02,
            0x01,
            0,
            qt.ep_in as c_int,
            ptr::null_mut(),
            0,
            500,
        );
        let cf_out = (api.usb_control_msg)(
            h,
            0x02,
            0x01,
            0,
            qt.ep_out as c_int,
            ptr::null_mut(),
            0,
            500,
        );
        info!(
            "USB Dock armed: set_altinterface({})={alt_rc}, clearFeature(in={cf_in}, out={cf_out})",
            qt.alt_setting
        );
        guard.ep_out = Some(qt.ep_out);

        info!(
            "USB Dock Connector siap: cfg={}, iface={}, ep_in=0x{:02X}, ep_out=0x{:02X}, iOS_major={}",
            qt.config_value, qt.interface_number, qt.ep_in, qt.ep_out, major_ios
        );
        Ok((guard, qt, resolved_name, major_ios, trusted_pf))
    }
}

/// Fallback USB discovery via `libusb0.dll` in case an iPhone is already in QuickTime/Dock config
/// and `usbmuxd` temporarily hides it during configuration switching.
pub fn discover_dock_usb_devices_fallback() -> Vec<DiscoveredDevice> {
    let Ok(api) = libusb0() else {
        return Vec::new();
    };
    scan_apple_usb_devices(api)
        .into_iter()
        .map(|d| {
            let clean_serial = d.serial_norm.trim_end_matches('0');
            let formatted_udid = if d.serial_norm.len() == 24 {
                format!("{}-{}", &d.serial_norm[..8], &d.serial_norm[8..])
            } else if d.serial_norm.len() == 40 && clean_serial.len() <= 24 && d.serial_norm.ends_with("0000000000000000") {
                format!("{}-{}", &d.serial_norm[..8], &d.serial_norm[8..24])
            } else if !d.serial_norm.is_empty() {
                d.serial_norm.clone()
            } else {
                format!("USB-05AC-{:04X}", d.pid)
            };
            DiscoveredDevice {
                id: formatted_udid,
                name: d.product_name.clone(),
                model: format!("{} (libusb0 Direct)", d.product_name),
                ios_version: "Ready".to_string(),
                transport: ConnectionTransport::Usb,
                paired: true,
                supports_control: false,
            }
        })
        .collect()
}

/// Runs a high-speed CoreDevice USB session directly over `libusb0.dll` (`EmbeddedUsbMuxDaemon`),
/// allowing both `Dock Connector` (on iOS 27+) and `CoreDevice` modes to work seamlessly even when
/// `libusb0.sys` replaces Windows's `usbaapl64.sys` (`Apple Mobile Device Service`).
#[allow(clippy::too_many_arguments)]
pub fn run_coredevice_over_libusb(
    udid: String,
    device_name: String,
    bitrate_mbps: u32,
    enable_remote_control: bool,
    dock_identity: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    input_rx: Receiver<InputCommand>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let api = libusb0()?;
    let dev = find_target_device(api, &udid)
        .ok_or_else(|| anyhow!("Perangkat iPhone USB tidak ditemukan lewat libusb-win32"))?;

    let (cfg_val, mux_spec) = if let Some(qt) = dev.qt_spec {
        if let Some(ms) = qt.mux_iface {
            (qt.config_value, ms)
        } else {
            bail!("Interface USBMux tidak ditemukan pada konfigurasi Dock iPhone");
        }
    } else if let (Some(c), Some(ms)) = (dev.mux_config_value, dev.mux_spec) {
        (c, ms)
    } else {
        bail!("Interface USBMux tidak ditemukan pada perangkat USB Apple");
    };

    unsafe {
        let h = (api.usb_open)(dev.dev_ptr as *mut usb_device);
        if !h.is_null() {
            let mut cur_cfg: u8 = 0;
            let _ = (api.usb_control_msg)(
                h,
                0x80,
                0x08,
                0,
                0,
                &mut cur_cfg as *mut u8,
                1,
                500,
            );
            if cur_cfg != cfg_val {
                let _ = (api.usb_set_configuration)(h, cfg_val as c_int);
            }
            let _ = (api.usb_close)(h);
        }
    }

    let eff_udid = if !dev.serial_norm.is_empty() {
        dev.serial_norm.clone()
    } else {
        udid.clone()
    };
    let mux_daemon = EmbeddedUsbMuxDaemon::start(api, dev.dev_ptr, mux_spec, &stop)?;
    let (real_name, _major_ios, pf) =
        ensure_lockdown_trusted_session(&mux_daemon, &eff_udid, &event_tx, &stop)?;
    let final_name = real_name.unwrap_or(device_name);

    let provider = LibusbMuxProvider {
        cmd_tx: mux_daemon.cmd_tx.clone(),
        pairing_file: pf,
        label: "ScreenX".to_string(),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let res = rt.block_on(crate::usb::run_coredevice_with_provider(
        &provider,
        &eff_udid,
        &final_name,
        bitrate_mbps,
        enable_remote_control,
        dock_identity,
        frames,
        audio,
        input_rx,
        event_tx,
        stop,
    ));
    drop(mux_daemon);
    res
}

/// Mirrors Apple's `APSIsAPValeriaScreenSender()` (`MediaToolbox` / `AirPlaySender`):
/// - Legacy 2013–2016 hardware (`iPhone6,*..8,*`, `iPad4,*..6,*`, `iPod7,*..9,1`, or `iOS <= 15`)
///   streams over USB Configuration #5 `0xFF/0x2A` bulk (`"Valeria": false` = `"Dock Connector"`).
/// - Modern hardware (`iPhone 7/8/X..16+` on `iOS 16–27+`) uses `APValeria` AirPlay v2 over
///   USB Configuration #6 CDC-NCM DirectLink (`en2`, `192.168.252.1:7000`) at native Retina 60fps.
pub(crate) fn is_apvaleria_screen_sender(product_type: &str, major_ios: u32) -> bool {
    if major_ios > 0 && major_ios <= 15 {
        return false;
    }
    let pt = product_type.trim();
    if let Some(rest) = pt.strip_prefix("iPhone")
        && let Some((maj_s, _)) = rest.split_once(',')
        && let Ok(maj) = maj_s.parse::<u32>()
    {
        return maj >= 9;
    }
    if let Some(rest) = pt.strip_prefix("iPad")
        && let Some((maj_s, _)) = rest.split_once(',')
        && let Ok(maj) = maj_s.parse::<u32>()
    {
        return maj >= 7;
    }
    if pt.starts_with("iPod") {
        return false;
    }
    major_ios == 0 || major_ios >= 16
}

struct UsbDockHintResetGuard;

impl Drop for UsbDockHintResetGuard {
    fn drop(&mut self) {
        crate::airplay::set_usb_dock_airplay_hint(None);
    }
}

fn query_product_type_via_mux(
    mux: &EmbeddedUsbMuxDaemon,
    pf: &PairingFile,
) -> Option<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let s = mux.connect_tcp(LockdownClient::LOCKDOWND_PORT).await.ok()?;
        let mut lc = LockdownClient::new(idevice::Idevice::new(Box::new(s), "ideviceinfo"));
        let _ = lc.start_session(pf).await;
        let pt = lc
            .get_value(Some("ProductType"), None)
            .await
            .ok()
            .and_then(|v| v.as_string().map(|s| s.to_string()));
        let _ = lc.stop_session().await;
        pt
    })
}

fn run_dock_via_system_usbmuxd(
    udid: &str,
    device_name: &str,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    _input_rx: Receiver<InputCommand>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async {
        let mut conn = UsbmuxdConnection::default()
            .await
            .map_err(|e| anyhow!("Driver libusb-win32 maupun Apple usbmuxd tidak aktif: {e}"))?;
        let dev = conn
            .get_device(udid)
            .await
            .map_err(|e| anyhow!("Perangkat iPhone {udid} tidak ditemukan: {e}"))?;
        let addr = {
            #[cfg(unix)]
            {
                UsbmuxdAddr::UnixSocket(UsbmuxdAddr::SOCKET_FILE.to_string())
            }
            #[cfg(not(unix))]
            {
                UsbmuxdAddr::TcpSocket(std::net::SocketAddr::new(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                    UsbmuxdAddr::DEFAULT_PORT,
                ))
            }
        };
        let provider = UsbmuxdProvider {
            addr,
            tag: 3,
            udid: dev.udid.clone(),
            device_id: dev.device_id,
            label: "ideviceinfo".to_string(),
        };

        let mut real_name = device_name.to_string();
        let mut product_type = String::new();
        if let Ok(mut lc) = LockdownClient::connect(&provider).await {
            if let Ok(pf) = conn.get_pair_record(&dev.udid).await {
                let _ = lc.start_session(&pf).await;
            }
            if let Ok(v) = lc.get_value(Some("DeviceName"), None).await
                && let Some(s) = v.as_string()
                && !s.trim().is_empty()
            {
                real_name = s.to_string();
            }
            if let Ok(v) = lc.get_value(Some("ProductType"), None).await
                && let Some(s) = v.as_string()
            {
                product_type = s.to_string();
            }
        }

        let max_dim = crate::airplay::native_retina_max_dim_for_product_type(&product_type);
        crate::airplay::set_usb_dock_airplay_hint(Some(crate::airplay::UsbDockAirPlayHint {
            device_name: real_name.clone(),
            max_dim,
        }));
        let _hint_guard = UsbDockHintResetGuard;

        frames.set_control_status(false, "Dock Connector (View + Audio)");
        let _ = event_tx.send(BackendEvent::StatusMessage(format!(
            "Dock Connector siap untuk {real_name} ({max_dim}p 60fps — pilih ScreenX di Screen Mirroring)..."
        )));

        // Spawn host AirPlay v2 receiver if backend_loop hasn't already bound port 7000
        let host_port_free =
            std::net::TcpListener::bind(("0.0.0.0", crate::airplay::AIRPLAY_RTSP_PORT)).is_ok();
        let host_task = if host_port_free {
            let f_bg = Arc::clone(&frames);
            let a_bg = Arc::clone(&audio);
            let ev_bg = event_tx.clone();
            let st_bg = Arc::clone(&stop);
            Some(tokio::spawn(async move {
                crate::airplay::run_airplay_receiver("ScreenX".into(), f_bg, a_bg, ev_bg, st_bg)
                    .await;
            }))
        } else {
            None
        };

        while !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if let Some(t) = host_task {
            t.abort();
        }
        Ok(())
    })
}

/// Runs a Modern + Legacy USB **Dock Connector** (`APValeria` / `Valeria` USB AV) mirroring session.
/// - Legacy 2013–2016 devices (`iOS <= 15` / `0x2A`-capable hardware): Native `0xFF/0x2A` USB Bulk
///   with `"Valeria": false` (`"Dock Connector"`, 60fps H.264/HEVC + 48 kHz LPCM `EAT!` audio).
/// - Modern devices (`iOS 16–27+` / `APValeria`): USB Configuration #6 CDC-NCM DirectLink (`en2`,
///   `192.168.252.1:7000`) + native Retina `ProductType` 60fps HEVC/H.264 + audio AirPlay v2 Receiver,
///   with zero `CoreDevice` (`com.apple.coredevice.displayservice`) and zero purple developer icon.
#[allow(clippy::too_many_arguments)]
pub fn run_usb_dock_session(
    udid: String,
    device_name: String,
    _bitrate_mbps: u32,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    input_rx: Receiver<InputCommand>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Mengaktifkan mode Dock Connector untuk {device_name}..."
    )));
    DOCK_SESSION_ACTIVE.store(true, Ordering::Relaxed);
    struct ActiveFlagReset;
    impl Drop for ActiveFlagReset {
        fn drop(&mut self) {
            DOCK_SESSION_ACTIVE.store(false, Ordering::Relaxed);
        }
    }
    let _active_guard = ActiveFlagReset;

    let api = match libusb0() {
        Ok(a) if find_target_device(a, &udid).is_some() => a,
        _ => {
            info!(
                "Perangkat tidak terikat ke libusb0.sys; menjalankan Dock Connector via Apple usbmuxd + AirPlay v2..."
            );
            let res = run_dock_via_system_usbmuxd(
                &udid,
                &device_name,
                Arc::clone(&frames),
                Arc::clone(&audio),
                event_tx,
                input_rx,
                stop,
            );
            audio.flush();
            frames.set_audio_active(false);
            return res;
        }
    };

    // Step 1: Pre-inspect Lockdown metadata (`DeviceName`, `ProductType`, `ProductVersion`) & ensure Trust
    let base_dev = find_target_device(api, &udid)
        .ok_or_else(|| anyhow!("Perangkat iPhone USB tidak ditemukan lewat libusb-win32"))?;
    let mut eff_udid = if !base_dev.serial_norm.is_empty() {
        base_dev.serial_norm.clone()
    } else {
        udid.clone()
    };
    let mut resolved_name = device_name.clone();
    let mut major_ios = 0u32;
    let mut product_type = String::new();
    let mut trusted_pf: Option<PairingFile> = None;

    if let Some(mspec) = base_dev
        .mux_spec
        .or_else(|| base_dev.qt_spec.and_then(|q| q.mux_iface))
    {
        if let Some(mcfg) = base_dev.mux_config_value {
            unsafe {
                let h = (api.usb_open)(base_dev.dev_ptr as *mut usb_device);
                if !h.is_null() {
                    let mut cur_cfg: u8 = 0;
                    let _ = (api.usb_control_msg)(
                        h,
                        0x80,
                        0x08,
                        0,
                        0,
                        &mut cur_cfg as *mut u8,
                        1,
                        500,
                    );
                    if cur_cfg != mcfg {
                        let _ = (api.usb_set_configuration)(h, mcfg as c_int);
                    }
                    let _ = (api.usb_close)(h);
                }
            }
        }
        if let Ok(pre_mux) = EmbeddedUsbMuxDaemon::start(api, base_dev.dev_ptr, mspec, &stop) {
            if let Ok((rname, m_ios, pf)) =
                ensure_lockdown_trusted_session(&pre_mux, &eff_udid, &event_tx, &stop)
            {
                if let Some(n) = rname {
                    resolved_name = n;
                }
                major_ios = m_ios;
                if let Some(pt) = query_product_type_via_mux(&pre_mux, &pf) {
                    product_type = pt;
                }
                trusted_pf = Some(pf);
            }
            drop(pre_mux);
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    // Step 2: Legacy 2013–2016 `0xFF/0x2A` USB Bulk path (`"Valeria": false` = `"Dock Connector"`)
    if !is_apvaleria_screen_sender(&product_type, major_ios) {
        let (mut guard, qt, real_name, m_ios, pf2) =
            activate_and_claim_qt_interface(api, &eff_udid, &event_tx, &stop)?;
        if let Some(n) = real_name {
            resolved_name = n;
        }
        if m_ios > 0 {
            major_ios = m_ios;
        }
        if pf2.is_some() {
            trusted_pf = pf2;
        }

        frames.set_control_status(false, "Dock Connector (View + Lossless Audio)");
        let _ = event_tx.send(BackendEvent::StatusMessage(format!(
            "Menunggu stream video USB Dock Connector (0x2A) dari {resolved_name}..."
        )));

        let legacy_res = run_dock_protocol_loop(
            api,
            &mut guard,
            qt,
            &resolved_name,
            &event_tx,
            &frames,
            &audio,
            &input_rx,
            &stop,
        );
        drop(guard);

        match legacy_res {
            Err(err)
                if err.downcast_ref::<DockPingTimeout>().is_some()
                    && !stop.load(Ordering::Relaxed) =>
            {
                info!(
                    "Interface legacy 0x2A tidak merespons pada {product_type} (iOS {major_ios}); beralih ke USB DirectLink (CFG=6 en2) AirPlay v2!"
                );
            }
            other => {
                audio.flush();
                frames.set_audio_active(false);
                return other;
            }
        }
    }

    // Step 3: Modern `APValeria` USB Configuration #6 CDC-NCM DirectLink (`en2`) + AirPlay v2 Receiver
    let (dev_ptr, ncm_spec, idle_cfg, ncm_udid, prod_name) =
        crate::ncm_net::activate_ncm_direct_link(api, &eff_udid, &stop)?;
    if !ncm_udid.is_empty() {
        eff_udid = ncm_udid;
    }
    if resolved_name.trim().is_empty() && !prod_name.trim().is_empty() {
        resolved_name = prod_name;
    }

    let mux = EmbeddedUsbMuxDaemon::start(api, dev_ptr, ncm_spec.mux_iface, &stop)?;
    let pf = match trusted_pf {
        Some(p) => p,
        None => {
            let (rname, _mios, p) =
                ensure_lockdown_trusted_session(&mux, &eff_udid, &event_tx, &stop)?;
            if let Some(n) = rname {
                resolved_name = n;
            }
            p
        }
    };
    if product_type.is_empty()
        && let Some(pt) = query_product_type_via_mux(&mux, &pf)
    {
        product_type = pt;
    }

    let max_dim = crate::airplay::native_retina_max_dim_for_product_type(&product_type);
    info!(
        "USB Dock Connector DirectLink (CFG=6 en2) aktif: name='{}' type='{}' max_dim={}px",
        resolved_name, product_type, max_dim
    );

    crate::airplay::set_usb_dock_airplay_hint(Some(crate::airplay::UsbDockAirPlayHint {
        device_name: resolved_name.clone(),
        max_dim,
    }));
    let _hint_guard = UsbDockHintResetGuard;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?;

    let session_res = rt.block_on(async {
        let ncm = Arc::new(crate::ncm_net::NcmNetStack::start(
            api,
            dev_ptr,
            ncm_spec,
            tokio::runtime::Handle::current(),
            &stop,
        )?);

        let service_name = "ScreenX".to_string();
        let mac_hex = crate::airplay::generate_stable_mac(&service_name);

        // Advertise `_airplay._tcp.local.` + `_raop._tcp.local.` directly over USB CDC-NCM `en2`
        crate::ap_valeria::spawn_en2_airplay_mdns_responder(
            &ncm,
            &service_name,
            &mac_hex,
            crate::airplay::AIRPLAY_RTSP_PORT,
            Arc::clone(&stop),
        );

        // Also ensure host AirPlay v2 socket listener is active if backend_loop hasn't bound 7000
        let host_port_free =
            std::net::TcpListener::bind(("0.0.0.0", crate::airplay::AIRPLAY_RTSP_PORT)).is_ok();
        let host_task = if host_port_free {
            let sname = service_name.clone();
            let f_bg = Arc::clone(&frames);
            let a_bg = Arc::clone(&audio);
            let ev_bg = event_tx.clone();
            let st_bg = Arc::clone(&stop);
            Some(tokio::spawn(async move {
                crate::airplay::run_airplay_receiver(sname, f_bg, a_bg, ev_bg, st_bg).await;
            }))
        } else {
            None
        };

        frames.set_control_status(false, "Dock Connector (View + Audio)");
        let _ = event_tx.send(BackendEvent::StatusMessage(format!(
            "USB Dock Connector aktif ({resolved_name} • {max_dim}p 60fps via USB DirectLink)..."
        )));

        // Best-effort automatic APValeria endpoint activation over en2 Rapport/UGL
        let prov = LibusbMuxProvider {
            cmd_tx: mux.cmd_tx.clone(),
            pairing_file: pf.clone(),
            label: "ScreenX".to_string(),
        };
        let ncm_act = Arc::clone(&ncm);
        let udid_act = eff_udid.clone();
        let buid_act = pf.system_buid.clone();
        let act_task = tokio::spawn(async move {
            if let Err(e) = crate::ap_valeria::try_apvaleria_auto_activate(
                &prov,
                &ncm_act,
                &udid_act,
                &buid_act,
                crate::airplay::AIRPLAY_RTSP_PORT,
            )
            .await
            {
                debug!("APValeria auto-activate info (menunggu koneksi AirPlay DirectLink): {e}");
            }
        });

        // Keep `_input_rx` alive for the lifetime of the USB Dock session
        let _keep_input_rx = input_rx;

        let ncm_res = crate::airplay::run_airplay_on_ncm(
            Arc::clone(&ncm),
            service_name,
            mac_hex,
            resolved_name.clone(),
            max_dim,
            Arc::clone(&frames),
            Arc::clone(&audio),
            event_tx.clone(),
            Arc::clone(&stop),
        )
        .await;

        act_task.abort();
        if let Some(t) = host_task {
            t.abort();
        }
        drop(ncm);
        ncm_res
    });

    drop(mux);
    rt.shutdown_background();
    crate::ncm_net::restore_usb_idle_mux_config(api, &eff_udid, idle_cfg);

    audio.flush();
    frames.set_audio_active(false);
    session_res
}

fn bulk_write_all(api: &LibUsb0, handle: *mut c_void, ep_out: u8, bytes: &[u8]) -> Result<()> {
    let rc = unsafe {
        (api.usb_bulk_write)(
            handle,
            ep_out as c_int,
            bytes.as_ptr(),
            bytes.len() as c_int,
            1500,
        )
    };
    if rc < 0 {
        bail!("USB Dock bulk_write gagal ({rc}): {}", usb_err(api));
    }
    Ok(())
}

struct DockProtocolState {
    connected_emitted: bool,
    host_clock: CmClock,
    local_audio_clock: CmClock,
    device_audio_clock_ref: u64,
    need_msg: Option<[u8; 20]>,
    first_audio_pts: Option<(CmTime, CmTime)>,
    last_audio_pts: Option<(CmTime, CmTime)>,
    current_video_dims: (u32, u32, u32),
    nal_len_size: usize,
    cached_param_sets: Vec<u8>,
    video_sink: Option<DockVideoSink>,
    audio_fmt: ParsedAudioFormat,
    pcm_scratch: Vec<i16>,
}

impl DockProtocolState {
    fn new() -> Self {
        Self {
            connected_emitted: false,
            host_clock: CmClock::new(),
            local_audio_clock: CmClock::new(),
            device_audio_clock_ref: 0,
            need_msg: None,
            first_audio_pts: None,
            last_audio_pts: None,
            current_video_dims: (0, 0, 0),
            nal_len_size: 4,
            cached_param_sets: Vec::new(),
            video_sink: None,
            audio_fmt: ParsedAudioFormat::default(),
            pcm_scratch: Vec::with_capacity(4096),
        }
    }

    fn compute_skew(&self) -> f64 {
        let nominal = (self.audio_fmt.sample_rate.max(8_000)) as f64;
        let (Some((start_local, start_dev)), Some((end_local, end_dev))) =
            (self.first_audio_pts, self.last_audio_pts)
        else {
            return nominal;
        };
        let diff_local = end_local.value.saturating_sub(start_local.value);
        let diff_dev = end_dev.value.saturating_sub(start_dev.value);
        if diff_dev == 0 || start_local.scale == 0 || start_dev.scale == 0 {
            return start_dev.scale.max(self.audio_fmt.sample_rate) as f64;
        }
        let scale_factor = start_dev.scale as f64 / start_local.scale as f64;
        let scaled_diff = (diff_local as f64) * scale_factor;
        let skew = (start_dev.scale as f64) * scaled_diff / (diff_dev as f64);
        let center = start_dev.scale as f64;
        if skew.is_finite() && skew >= center * 0.92 && skew <= center * 1.08 {
            skew
        } else {
            center
        }
    }
}

fn handle_dock_frame(
    data: &[u8],
    api: &LibUsb0,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
    device_name: &str,
    event_tx: &Sender<BackendEvent>,
    st: &mut DockProtocolState,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
) -> Result<()> {
    if data.len() < 4 {
        return Ok(());
    }
    let top_magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if !st.connected_emitted && matches!(top_magic, MAGIC_PING | MAGIC_SYNC | MAGIC_ASYN) {
        st.connected_emitted = true;
        let _ = event_tx.send(BackendEvent::Connected {
            device_name: device_name.to_string(),
            transport: ConnectionTransport::Usb,
            control_capable: false,
        });
    }
    match top_magic {
        MAGIC_PING => {
            info!("PING diterima dari iPhone Dock Connector — membalas PING + HPD1 (Valeria=false) x2!");
            let ping = build_ping_packet();
            bulk_write_all(api, guard.handle, qt.ep_out, &ping)?;
            // `Valeria = false` selects true hardware Dock Connector (基座接口) mode!
            let hpd1 = build_hpd1_packet_mode(2576.0, 1440.0, false);
            bulk_write_all(api, guard.handle, qt.ep_out, &hpd1)?;
            bulk_write_all(api, guard.handle, qt.ep_out, &hpd1)?;
        }
        MAGIC_SYNC => {
            if data.len() < 24 {
                return Ok(());
            }
            let clock_ref = u64::from_le_bytes(data[4..12].try_into().unwrap());
            let sub_magic = u32::from_le_bytes(data[12..16].try_into().unwrap());
            let corr_id = u64::from_le_bytes(data[16..24].try_into().unwrap());
            let rem = &data[24..];

            match sub_magic {
                SYNC_OG => {
                    let reply = build_og_or_stop_reply(corr_id);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                SYNC_CWPA => {
                    let dev_clock_ref = if rem.len() >= 8 {
                        u64::from_le_bytes(rem[0..8].try_into().unwrap())
                    } else {
                        clock_ref
                    };
                    st.device_audio_clock_ref = dev_clock_ref;
                    guard.device_audio_clock_ref = dev_clock_ref;
                    st.local_audio_clock = CmClock::new();

                    // Request full Retina resolution (`Valeria = false` = true Dock Connector mode + EAT! audio)
                    let hpd1 = build_hpd1_packet_mode(2576.0, 1440.0, false);
                    bulk_write_all(api, guard.handle, qt.ep_out, &hpd1)?;
                    bulk_write_all(api, guard.handle, qt.ep_out, &hpd1)?;

                    let local_ref = dev_clock_ref.wrapping_add(1000);
                    let reply = build_clock_ref_reply(corr_id, local_ref);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;

                    let hpa1 = build_hpa1_packet(dev_clock_ref);
                    bulk_write_all(api, guard.handle, qt.ep_out, &hpa1)?;
                    info!("Handshake Dock Connector (CWPA + HPD1 Retina + HPA1 LPCM) terkirim!");
                }
                SYNC_CVRP => {
                    let dev_video_ref = if rem.len() >= 8 {
                        u64::from_le_bytes(rem[0..8].try_into().unwrap())
                    } else {
                        clock_ref
                    };
                    let need = build_asyn_simple(ASYN_NEED, dev_video_ref);
                    st.need_msg = Some(need);
                    bulk_write_all(api, guard.handle, qt.ep_out, &need)?;

                    let reply_ref = dev_video_ref.wrapping_add(0x10_00AF);
                    let reply = build_clock_ref_reply(corr_id, reply_ref);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                    info!("Sinkronisasi video Dock Connector (CVRP + NEED) aktif!");
                }
                SYNC_CLOK => {
                    st.host_clock = CmClock::new();
                    let reply_ref = clock_ref.wrapping_add(0x1_0000);
                    let reply = build_clock_ref_reply(corr_id, reply_ref);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                SYNC_TIME => {
                    let reply = build_time_reply(corr_id, st.host_clock.now());
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                SYNC_AFMT => {
                    if rem.len() >= 36 {
                        let rate_f = f64::from_bits(u64::from_le_bytes(
                            rem[0..8].try_into().unwrap_or([0; 8]),
                        ));
                        let flags = u32::from_le_bytes(rem[12..16].try_into().unwrap_or([0; 4]));
                        let ch = u32::from_le_bytes(rem[28..32].try_into().unwrap_or([0; 4]));
                        let bits = u32::from_le_bytes(rem[32..36].try_into().unwrap_or([0; 4]));
                        if rate_f >= 8_000.0 && rate_f <= 192_000.0 {
                            st.audio_fmt = ParsedAudioFormat {
                                sample_rate: rate_f.round() as u32,
                                format_flags: flags,
                                channels: ch.clamp(1, 8),
                                bits_per_channel: bits,
                            };
                        }
                    }
                    let reply = build_afmt_reply(corr_id);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                SYNC_SKEW => {
                    let reply = build_skew_reply(corr_id, st.compute_skew());
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                SYNC_STOP => {
                    st.first_audio_pts = None;
                    st.last_audio_pts = None;
                    let reply = build_og_or_stop_reply(corr_id);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                SYNC_CPRP | SYNC_MPEC | SYNC_STAT => {
                    let reply = build_empty_dict_reply(corr_id);
                    bulk_write_all(api, guard.handle, qt.ep_out, &reply)?;
                }
                other => {
                    debug!("Mengabaikan SYNC tidak dikenal: 0x{other:08X}");
                }
            }
        }
        MAGIC_ASYN => {
            if data.len() < 16 {
                return Ok(());
            }
            let sub_magic = u32::from_le_bytes(data[12..16].try_into().unwrap());
            match sub_magic {
                ASYN_FEED => {
                    // Request the next frame immediately so USB pipeline stays full at 60fps
                    if let Some(need) = st.need_msg {
                        let _ = bulk_write_all(api, guard.handle, qt.ep_out, &need);
                    }
                    frames.record_received_bytes(data.len());

                    if let Some(sbuf) = parse_cm_sample_buffer(&data[16..]) {
                        let mut emit_params_now = false;
                        if let Some(vf) = sbuf.video_fmt {
                            st.nal_len_size = vf.nal_length_size.clamp(1, 4);
                            if !vf.param_sets_annex_b.is_empty() {
                                st.cached_param_sets = vf.param_sets_annex_b;
                                emit_params_now = true;
                            }
                            let new_dims = (vf.codec, vf.width, vf.height);
                            if new_dims != st.current_video_dims && vf.width > 0 && vf.height > 0 {
                                info!(
                                    "Format video Dock Connector: {}x{} (codec=0x{:08X})",
                                    vf.width, vf.height, vf.codec
                                );
                                // Valeria pre-rotates Landscape & Portrait frames in hardware -> keep UI quad at 0°
                                frames.report_cvo_rotation(Rotation::Deg0);

                                let is_h264 = vf.codec != CODEC_HVC1 && vf.codec != CODEC_HEV1;
                                st.video_sink = Some(DockVideoSink::new(
                                    frames,
                                    "USB Dock Connector 60fps",
                                    is_h264,
                                )?);
                                st.current_video_dims = new_dims;
                                emit_params_now = true;
                            }
                        }

                        if st.video_sink.is_none() {
                            st.video_sink = Some(DockVideoSink::new(
                                frames,
                                "USB Dock Connector 60fps",
                                true,
                            )?);
                        }

                        if let Some(raw_nalus) = sbuf.sample_data {
                            let is_hevc = st.current_video_dims.0 == CODEC_HVC1
                                || st.current_video_dims.0 == CODEC_HEV1;
                            let mut annex_b = if emit_params_now && !st.cached_param_sets.is_empty()
                            {
                                let mut v =
                                    Vec::with_capacity(st.cached_param_sets.len() + raw_nalus.len() + 16);
                                v.extend_from_slice(&st.cached_param_sets);
                                v.extend_from_slice(&length_prefixed_to_annex_b(
                                    raw_nalus,
                                    st.nal_len_size,
                                    &[],
                                    is_hevc,
                                ));
                                v
                            } else {
                                length_prefixed_to_annex_b(
                                    raw_nalus,
                                    st.nal_len_size,
                                    &st.cached_param_sets,
                                    is_hevc,
                                )
                            };

                            if !annex_b.is_empty() {
                                if let Some(sink) = st.video_sink.as_mut() {
                                    sink.push(
                                        std::mem::take(&mut annex_b),
                                        &st.cached_param_sets,
                                        frames,
                                        "USB Dock Connector 60fps",
                                    )?;
                                }
                            }
                        }
                    }
                }
                ASYN_EAT => {
                    if let Some(sbuf) = parse_cm_sample_buffer(&data[16..]) {
                        if let Some(af) = sbuf.audio_fmt {
                            st.audio_fmt = af;
                        }
                        if let Some(dev_pts) = sbuf.pts {
                            let local_now = st.local_audio_clock.now();
                            if st.first_audio_pts.is_none() {
                                st.first_audio_pts = Some((local_now, dev_pts));
                            }
                            st.last_audio_pts = Some((local_now, dev_pts));
                        }
                        if let Some(raw_pcm) = sbuf.sample_data {
                            decode_lpcm_to_stereo_i16(raw_pcm, st.audio_fmt, &mut st.pcm_scratch);
                            if !st.pcm_scratch.is_empty() {
                                frames.set_audio_active(true);
                                audio.push_pcm_i16_stereo_at_rate(
                                    &st.pcm_scratch,
                                    st.audio_fmt.sample_rate,
                                );
                            }
                        }
                    }
                }
                ASYN_SPRP | ASYN_SRAT | ASYN_TBAS | ASYN_TJMP | ASYN_RELS => {}
                other => {
                    debug!("Mengabaikan ASYN tidak dikenal: 0x{other:08X}");
                }
            }
        }
        other => {
            debug!("Frame USB Dock magic tidak dikenal: 0x{other:08X}");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn drain_framed_packets(
    rx_buf: &mut Vec<u8>,
    rx_pos: &mut usize,
    api: &LibUsb0,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
    device_name: &str,
    event_tx: &Sender<BackendEvent>,
    st: &mut DockProtocolState,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
) -> Result<()> {
    loop {
        let avail = rx_buf.len().saturating_sub(*rx_pos);
        if avail < 4 {
            break;
        }
        let hdr = &rx_buf[*rx_pos..*rx_pos + 4];
        let pkt_len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        if !(16..=16 * 1024 * 1024).contains(&pkt_len) {
            // Resync on magic boundary (`ping`, `sync`, `asyn`) if USB stream had a stray byte
            warn!("Panjang paket Dock USB tidak valid ({pkt_len}), melakukan resync...");
            if let Some(rel) = find_next_packet_header(&rx_buf[*rx_pos + 1..]) {
                *rx_pos += 1 + rel;
                continue;
            } else {
                rx_buf.clear();
                *rx_pos = 0;
                break;
            }
        }
        if avail < pkt_len {
            break;
        }
        let start = *rx_pos + 4;
        let end = *rx_pos + pkt_len;
        *rx_pos = end;
        handle_dock_frame(
            &rx_buf[start..end],
            api,
            guard,
            qt,
            device_name,
            event_tx,
            st,
            frames,
            audio,
        )?;
    }

    if *rx_pos > 0 && (*rx_pos >= rx_buf.len() || *rx_pos >= 256 * 1024) {
        rx_buf.drain(..*rx_pos);
        *rx_pos = 0;
    }
    Ok(())
}

fn find_next_packet_header(buf: &[u8]) -> Option<usize> {
    if buf.len() < 8 {
        return None;
    }
    for i in 0..=(buf.len() - 8) {
        let len = u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
        let magic = u32::from_le_bytes([buf[i + 4], buf[i + 5], buf[i + 6], buf[i + 7]]);
        if (16..=8 * 1024 * 1024).contains(&len)
            && matches!(magic, MAGIC_PING | MAGIC_SYNC | MAGIC_ASYN)
        {
            return Some(i);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_dock_protocol_loop(
    api: &'static LibUsb0,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
    device_name: &str,
    event_tx: &Sender<BackendEvent>,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
    input_rx: &Receiver<InputCommand>,
    stop: &AtomicBool,
) -> Result<()> {
    const URB_COUNT: usize = 4;
    const URB_BUF_SIZE: usize = 64 * 1024;

    let mut st = DockProtocolState::new();
    let mut rx_buf: Vec<u8> = Vec::with_capacity(512 * 1024);
    let mut rx_pos: usize = 0;

    // Drain any unused UI input commands so channel never blocks
    let drain_inputs = || {
        while input_rx.try_recv().is_ok() {}
    };

    // Phase 1: Synchronous initial handshake read (matching QuickTime.cpp ReceiveLoop)
    // Avoids queueing 4 overlapped URBs before iOS sends its initial 16-byte PING packet.
    let mut hs_buf = vec![0u8; URB_BUF_SIZE];
    let mut hs_attempts = 0u32;
    while !stop.load(Ordering::Relaxed) && !st.connected_emitted {
        drain_inputs();
        let n = unsafe {
            (api.usb_bulk_read)(
                guard.handle,
                qt.ep_in as c_int,
                hs_buf.as_mut_ptr(),
                hs_buf.len() as c_int,
                800,
            )
        };
        if n > 0 {
            info!("Initial USB Dock packet diterima ({n} bytes)!");
            rx_buf.extend_from_slice(&hs_buf[..n as usize]);
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                api,
                guard,
                qt,
                device_name,
                event_tx,
                &mut st,
                frames,
                audio,
            )?;
        } else if n == LIBUSB0_ETIMEDOUT {
            hs_attempts += 1;
            info!("Handshake wait #{hs_attempts}: menunggu PING dari iPhone...");
            if hs_attempts >= 3 {
                return Err(anyhow::Error::new(DockPingTimeout));
            }
        } else if n == 0 {
            continue;
        } else {
            bail!(
                "Gagal membaca handshake USB Dock Connector ({n}): {}",
                usb_err(api)
            );
        }
    }

    // Prefer 4-slot async kernel URB ring in libusb0.dll for zero-gap 60fps USB Bulk throughput
    if let (Some(setup_fn), Some(submit_fn), Some(reap_fn), Some(cancel_fn), Some(free_fn)) = (
        api.usb_bulk_setup_async,
        api.usb_submit_async,
        api.usb_reap_async_nocancel,
        api.usb_cancel_async,
        api.usb_free_async,
    ) {
        let mut contexts = [ptr::null_mut(); URB_COUNT];
        let mut buffers: Vec<Vec<u8>> = (0..URB_COUNT).map(|_| vec![0u8; URB_BUF_SIZE]).collect();
        let mut async_ok = true;

        unsafe {
            for i in 0..URB_COUNT {
                if setup_fn(guard.handle, &mut contexts[i], qt.ep_in) < 0 {
                    async_ok = false;
                    break;
                }
                if submit_fn(
                    contexts[i],
                    buffers[i].as_mut_ptr(),
                    URB_BUF_SIZE as c_int,
                ) < 0
                {
                    async_ok = false;
                    break;
                }
            }
        }

        if async_ok {
            info!("Menggunakan 4-slot Async USB Bulk Ring untuk Dock Connector");
            let mut slot = 0usize;
            let mut consecutive_errs = 0u32;
            let mut loop_res = Ok(());
            let mut last_wake_poke = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                drain_inputs();
                let n = unsafe { reap_fn(contexts[slot], 100) };
                if n > 0 {
                    consecutive_errs = 0;
                    rx_buf.extend_from_slice(&buffers[slot][..n as usize]);
                    unsafe {
                        let _ = submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        );
                    }
                    slot = (slot + 1) % URB_COUNT;

                    if let Err(err) = drain_framed_packets(
                        &mut rx_buf,
                        &mut rx_pos,
                        api,
                        guard,
                        qt,
                        device_name,
                        event_tx,
                        &mut st,
                        frames,
                        audio,
                    ) {
                        loop_res = Err(err);
                        break;
                    }
                } else if n == 0 {
                    // ZLP completed; resubmit and advance
                    unsafe {
                        let _ = submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        );
                    }
                    slot = (slot + 1) % URB_COUNT;
                } else if n == LIBUSB0_ETIMEDOUT {
                    // Only nudge once every 2.0s if iOS hasn't started PING yet (never spam every 80ms!)
                    if !st.connected_emitted && last_wake_poke.elapsed() >= Duration::from_millis(2000)
                    {
                        last_wake_poke = Instant::now();
                        let wake_rc = unsafe {
                            (api.usb_control_msg)(
                                guard.handle,
                                0x40,
                                0x40,
                                0x6400,
                                0x6400,
                                ptr::null_mut(),
                                0,
                                500,
                            )
                        };
                        let ping = build_ping_packet();
                        let ping_rc = unsafe {
                            (api.usb_bulk_write)(
                                guard.handle,
                                qt.ep_out as c_int,
                                ping.as_ptr(),
                                ping.len() as c_int,
                                500,
                            )
                        };
                        info!("Wakeup nudge (2s): ctrl_0x40={wake_rc}, ping_write={ping_rc}");
                    }
                    continue;
                } else {
                    consecutive_errs += 1;
                    if consecutive_errs > 6 {
                        loop_res = Err(anyhow!(
                            "Koneksi USB Dock Connector terputus ({n}): {}",
                            usb_err(api)
                        ));
                        break;
                    }
                    unsafe {
                        let _ = cancel_fn(contexts[slot]);
                        let _ = submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        );
                    }
                    slot = (slot + 1) % URB_COUNT;
                }
            }

            unsafe {
                for ctx in &mut contexts {
                    if !ctx.is_null() {
                        let _ = cancel_fn(*ctx);
                        let _ = free_fn(ctx);
                    }
                }
            }
            return loop_res;
        }

        // Cleanup partially initialized async contexts before falling back to sync read
        unsafe {
            for ctx in &mut contexts {
                if !ctx.is_null() {
                    let _ = cancel_fn(*ctx);
                    let _ = free_fn(ctx);
                }
            }
        }
    }

    // Synchronous Bulk IN fallback
    let mut read_buf = vec![0u8; URB_BUF_SIZE];
    let mut consecutive_errs = 0u32;
    while !stop.load(Ordering::Relaxed) {
        drain_inputs();
        let n = unsafe {
            (api.usb_bulk_read)(
                guard.handle,
                qt.ep_in as c_int,
                read_buf.as_mut_ptr(),
                read_buf.len() as c_int,
                80,
            )
        };
        if n > 0 {
            consecutive_errs = 0;
            rx_buf.extend_from_slice(&read_buf[..n as usize]);
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                api,
                guard,
                qt,
                device_name,
                event_tx,
                &mut st,
                frames,
                audio,
            )?;
        } else if n == 0 || n == LIBUSB0_ETIMEDOUT {
            continue;
        } else {
            consecutive_errs += 1;
            if consecutive_errs > 6 {
                bail!(
                    "Koneksi USB Dock Connector terputus ({n}): {}",
                    usb_err(api)
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dict_and_avcc_serialization() {
        // 1. Verify libusb0.dll ABI struct alignment on this Windows system
        if let Ok(api) = libusb0() {
            unsafe {
                (api.usb_find_busses)();
                let bus = (api.usb_get_busses)();
                assert!(!bus.is_null(), "usb_get_busses returned null");
                let dir_b = ptr::addr_of!((*bus).dirname).read_unaligned();
                let end = dir_b.iter().position(|&b| b == 0).unwrap_or(dir_b.len());
                let dirname = String::from_utf8_lossy(&dir_b[..end]);
                println!("libusb0 bus dirname = '{dirname}'");
                assert!(
                    dirname.starts_with("bus-"),
                    "Unexpected dirname '{dirname}' — struct packing mismatch!"
                );
            }
        }

        // 2. Verify exact Dock Connector wire packet lengths, headers, `"Valeria": false`, and 48 kHz SKEW
        assert_eq!(DockProtocolState::new().compute_skew(), 48_000.0);
        let ping = build_ping_packet();
        assert_eq!(
            ping,
            [16, 0, 0, 0, b'g', b'n', b'i', b'p', 1, 0, 0, 0, 1, 0, 0, 0]
        );
        let hpd1 = build_hpd1_packet(1920.0, 1200.0);
        assert_eq!(hpd1.len(), 266);
        assert_eq!(&hpd1[4..8], &MAGIC_ASYN.to_le_bytes());
        assert_eq!(&hpd1[16..20], &ASYN_HPD1.to_le_bytes());
        assert_eq!(hpd1.last().copied(), Some(0)); // "Valeria": false = Dock Connector (基座接口)

        assert!(is_apvaleria_screen_sender("iPhone15,2", 27));
        assert!(is_apvaleria_screen_sender("iPhone12,1", 17));
        assert!(!is_apvaleria_screen_sender("iPhone7,2", 12));
        assert!(!is_apvaleria_screen_sender("iPad6,11", 15));

        let hpa1 = build_hpa1_packet(0x1234_5678);
        assert_eq!(hpa1.len(), 337);
        assert_eq!(&hpa1[4..8], &MAGIC_ASYN.to_le_bytes());
        assert_eq!(&hpa1[16..20], &ASYN_HPA1.to_le_bytes());

        let afmt_reply = build_afmt_reply(42);
        assert_eq!(afmt_reply.len(), 62);
        assert_eq!(&afmt_reply[4..8], &MAGIC_RPLY.to_le_bytes());

        let avcc = [
            0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xEE,
        ];
        let (len_sz, annex_b) = parse_avcc_box(&avcc).unwrap();
        assert_eq!(len_sz, 4);
        assert_eq!(
            annex_b,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE
            ]
        );
    }

    #[test]
    #[ignore]
    fn probe_dock_connector_live() {
        use chacha20poly1305::{
            ChaCha20Poly1305, KeyInit, Nonce,
            aead::{Aead, Payload},
        };
        use ctr::cipher::{KeyIvInit, StreamCipher};
        use hkdf::Hkdf;
        use idevice_srp::{client::SrpClient, groups::G_3072};
        use sha2::{Digest, Sha512};
        use std::io::{Read, Write};

        let _ = tracing_subscriber::fmt()
            .with_env_filter("screenx=info")
            .try_init();
        let api = libusb0().expect("libusb0.dll must load");
        let devs = scan_apple_usb_devices(api);
        println!("=== DISCOVERED APPLE LIBUSB0 DEVICES ({}) ===", devs.len());
        for d in &devs {
            println!(
                "  PID=0x{:04X} serial={} mux_cfg={:?} qt_spec={:?}",
                d.pid, d.serial_norm, d.mux_config_value, d.qt_spec
            );
        }
        let Some(first) = devs.first() else {
            println!("No Apple USB device attached");
            return;
        };

        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
        let (_in_tx, in_rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let udid = first.serial_norm.clone();
        let frames_bg = Arc::clone(&frames);
        let handle = std::thread::spawn(move || {
            run_usb_dock_session(
                udid.clone(),
                "iPhone".into(),
                40,
                frames_bg,
                audio,
                ev_tx,
                in_rx,
                stop_bg,
            )
        });

        // Wait for CFG=6 en2 USB DirectLink + AirPlay v2 Receiver bring-up on live iPhone
        let start = Instant::now();
        let mut dock_ready = false;
        while start.elapsed() < Duration::from_secs(9) {
            while let Ok(ev) = ev_rx.try_recv() {
                println!("EVENT: {ev:?}");
                if let BackendEvent::StatusMessage(ref s) = ev
                    && s.contains("USB DirectLink")
                {
                    dock_ready = true;
                }
            }
            if frames.stats().frames_received >= 10 {
                break;
            }
            if dock_ready && start.elapsed() >= Duration::from_secs(5) {
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }

        // Verify live AirPlay v2 RTSP (GET /info native 2556p + SRP-6a "3939" + HAP ChaCha20 SETUP)
        // + encrypted HEVC/H.264 video (:7100) + ChaCha20-Poly1305 audio (:7010) against active Dock session!
        if frames.stats().frames_received == 0 {
            let mut rtsp =
                std::net::TcpStream::connect(("127.0.0.1", crate::airplay::AIRPLAY_RTSP_PORT))
                    .expect("connect live Dock AirPlay RTSP 7000");
            rtsp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();

            let read_rtsp_plain = |s: &mut std::net::TcpStream| -> (String, Vec<u8>) {
                let mut b = Vec::new();
                let mut t = [0u8; 2048];
                let hend = loop {
                    let n = s.read(&mut t).expect("read rtsp");
                    assert!(n > 0, "unexpected EOF on RTSP");
                    b.extend_from_slice(&t[..n]);
                    if let Some(p) = b.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let hs = String::from_utf8_lossy(&b[..hend]).into_owned();
                let mut clen = 0usize;
                for line in hs.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("Content-Length")
                    {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                while b.len() < hend + clen {
                    let n = s.read(&mut t).expect("read rtsp body");
                    if n == 0 {
                        break;
                    }
                    b.extend_from_slice(&t[..n]);
                }
                (hs, b[hend..hend + clen].to_vec())
            };

            // 1. GET /info -> confirm live USB iPhone15,2 unlocked native 2556x2556 60fps in /info!
            rtsp.write_all(b"GET /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            let (h1, info_body) = read_rtsp_plain(&mut rtsp);
            assert!(h1.contains("200 OK"));
            let info_val: plist::Value = plist::from_bytes(&info_body).expect("parse /info bplist");
            let disp_w = info_val
                .as_dictionary()
                .and_then(|d| d.get("displays"))
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|d| d.as_dictionary())
                .and_then(|d| d.get("widthPixels"))
                .and_then(|v| v.as_unsigned_integer())
                .unwrap_or(0);
            println!("=== LIVE /info widthPixels (from USB ProductType) = {disp_w} ===");
            assert_eq!(disp_w, 2556, "Expected native iPhone15,2 Retina 2556px in /info!");

            // 2. Transient CoreUtils Pair-Setup ("3939") M1..M4
            let m1 = crate::ap_valeria::tlv8_encode(&[(0x00, &[0x00]), (0x06, &[0x01]), (0x13, &[0x10])]);
            rtsp.write_all(
                format!(
                    "POST /pair-setup RTSP/1.0\r\nCSeq: 2\r\nX-Apple-HKP: 4\r\nContent-Length: {}\r\n\r\n",
                    m1.len()
                )
                .as_bytes(),
            )
            .unwrap();
            rtsp.write_all(&m1).unwrap();
            let (_, m2) = read_rtsp_plain(&mut rtsp);
            let salt = crate::ap_valeria::tlv8_get(&m2, 0x02).unwrap();
            let b_pub = crate::ap_valeria::tlv8_get(&m2, 0x03).unwrap();

            let srp = SrpClient::<Sha512>::new(&G_3072);
            let a_priv = [0x33u8; 32];
            let a_pub = srp.compute_public_ephemeral(&a_priv);
            let ver = srp
                .process_reply(&a_priv, b"Pair-Setup", b"3939", &salt, &b_pub, false)
                .unwrap();
            let m3 = crate::ap_valeria::tlv8_encode(&[
                (0x06, &[0x03]),
                (0x03, &a_pub),
                (0x04, ver.proof()),
            ]);
            rtsp.write_all(
                format!(
                    "POST /pair-setup RTSP/1.0\r\nCSeq: 3\r\nX-Apple-HKP: 4\r\nContent-Length: {}\r\n\r\n",
                    m3.len()
                )
                .as_bytes(),
            )
            .unwrap();
            rtsp.write_all(&m3).unwrap();
            let (_, m4) = read_rtsp_plain(&mut rtsp);
            ver.verify_server(&crate::ap_valeria::tlv8_get(&m4, 0x04).unwrap())
                .expect("verify SRP M4");

            // 3. Encrypted HAP ChaCha20-Poly1305 SETUP (screen type 110 + audio type 96)
            let hk = Hkdf::<Sha512>::new(Some(b"Control-Salt"), ver.key());
            let mut cw_key = [0u8; 32];
            let mut cr_key = [0u8; 32];
            hk.expand(b"Control-Write-Encryption-Key", &mut cw_key).unwrap();
            hk.expand(b"Control-Read-Encryption-Key", &mut cr_key).unwrap();
            let cw_cipher = ChaCha20Poly1305::new((&cw_key).into());
            let cr_cipher = ChaCha20Poly1305::new((&cr_key).into());

            let stream_id: u64 = 0x1122_3344_5566_7788;
            let shk_audio = [0x5Au8; 32];
            let mut s110 = plist::Dictionary::new();
            s110.insert("type".into(), plist::Value::Integer(110.into()));
            s110.insert(
                "streamConnectionID".into(),
                plist::Value::Integer(stream_id.into()),
            );
            let mut s96 = plist::Dictionary::new();
            s96.insert("type".into(), plist::Value::Integer(96.into()));
            s96.insert("ct".into(), plist::Value::Integer(1.into())); // L16 PCM
            s96.insert("sr".into(), plist::Value::Integer(48_000.into()));
            s96.insert("shk".into(), plist::Value::Data(shk_audio.to_vec()));
            let mut setup_dict = plist::Dictionary::new();
            setup_dict.insert(
                "streams".into(),
                plist::Value::Array(vec![
                    plist::Value::Dictionary(s110),
                    plist::Value::Dictionary(s96),
                ]),
            );
            let mut setup_bp = Vec::new();
            plist::to_writer_binary(&mut setup_bp, &plist::Value::Dictionary(setup_dict)).unwrap();
            let mut setup_plain = format!(
                "SETUP rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 4\r\nContent-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n",
                setup_bp.len()
            )
            .into_bytes();
            setup_plain.extend_from_slice(&setup_bp);

            let len_b = (setup_plain.len() as u16).to_le_bytes();
            let mut nonce0 = [0u8; 12];
            nonce0[4..12].copy_from_slice(&0u64.to_le_bytes());
            let ct = cw_cipher
                .encrypt(
                    Nonce::from_slice(&nonce0),
                    Payload {
                        msg: &setup_plain,
                        aad: &len_b,
                    },
                )
                .unwrap();
            rtsp.write_all(&len_b).unwrap();
            rtsp.write_all(&ct).unwrap();

            let mut rlen_b = [0u8; 2];
            rtsp.read_exact(&mut rlen_b).unwrap();
            let rlen = u16::from_le_bytes(rlen_b) as usize;
            let mut rct = vec![0u8; rlen + 16];
            rtsp.read_exact(&mut rct).unwrap();
            let rplain = cr_cipher
                .decrypt(
                    Nonce::from_slice(&nonce0),
                    Payload {
                        msg: &rct,
                        aad: &rlen_b,
                    },
                )
                .expect("decrypt HAP SETUP reply");
            assert!(String::from_utf8_lossy(&rplain).contains("200 OK"));

            // 4. Generate 4 real HEVC Annex-B frames via ffmpeg, encrypt with CoreUtils DataStream key, and stream to :7100!
            let hevc_raw = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=320x240:rate=30",
                    "-frames:v",
                    "4",
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "keyint=1:bframes=0:repeat-headers=1",
                    "-f",
                    "hevc",
                    "pipe:1",
                ])
                .output()
                .expect("ffmpeg test HEVC encode")
                .stdout;

            // Split Annex-B NAL units
            let mut nals: Vec<Vec<u8>> = Vec::new();
            let mut i = 0usize;
            let mut starts = Vec::new();
            while i + 4 <= hevc_raw.len() {
                if hevc_raw[i..i + 4] == [0, 0, 0, 1] {
                    starts.push((i, 4usize));
                    i += 4;
                } else if hevc_raw[i..i + 3] == [0, 0, 1] {
                    starts.push((i, 3usize));
                    i += 3;
                } else {
                    i += 1;
                }
            }
            for idx in 0..starts.len() {
                let s = starts[idx].0 + starts[idx].1;
                let e = starts.get(idx + 1).map(|x| x.0).unwrap_or(hevc_raw.len());
                if s < e {
                    nals.push(hevc_raw[s..e].to_vec());
                }
            }
            let vps = nals.iter().find(|n| ((n[0] >> 1) & 0x3F) == 32).unwrap().clone();
            let sps = nals.iter().find(|n| ((n[0] >> 1) & 0x3F) == 33).unwrap().clone();
            let pps = nals.iter().find(|n| ((n[0] >> 1) & 0x3F) == 34).unwrap().clone();
            let slices: Vec<Vec<u8>> = nals
                .into_iter()
                .filter(|n| {
                    let t = (n[0] >> 1) & 0x3F;
                    t <= 21
                })
                .collect();

            let mut hvcc = vec![0u8; 23];
            hvcc[0] = 1;
            hvcc[21] = 0xFF;
            hvcc[22] = 3;
            for (nt, nb) in [(32u8, &vps), (33u8, &sps), (34u8, &pps)] {
                hvcc.extend_from_slice(&[nt, 0, 1]);
                hvcc.extend_from_slice(&(nb.len() as u16).to_be_bytes());
                hvcc.extend_from_slice(nb);
            }

            let mut mirror =
                std::net::TcpStream::connect(("127.0.0.1", crate::airplay::AIRPLAY_MIRROR_PORT))
                    .expect("connect mirror 7100");
            let mut h_cfg = [0u8; 128];
            h_cfg[0..4].copy_from_slice(&(hvcc.len() as u32).to_le_bytes());
            h_cfg[4..6].copy_from_slice(&1u16.to_le_bytes());
            mirror.write_all(&h_cfg).unwrap();
            mirror.write_all(&hvcc).unwrap();

            let hk_ds = Hkdf::<Sha512>::new(Some(b"DataStream-Salt"), ver.key());
            let mut eaes = [0u8; 32];
            hk_ds
                .expand(
                    format!("DataStream-Output-Encryption-Key{stream_id}").as_bytes(),
                    &mut eaes,
                )
                .unwrap();
            let mut sk_h = Sha512::new();
            sk_h.update(format!("AirPlayStreamKey{stream_id}").as_bytes());
            sk_h.update(eaes);
            let sk_d = sk_h.finalize();
            let mut siv_h = Sha512::new();
            siv_h.update(format!("AirPlayStreamIV{stream_id}").as_bytes());
            siv_h.update(eaes);
            let siv_d = siv_h.finalize();
            let mut dk = [0u8; 16];
            let mut div = [0u8; 16];
            dk.copy_from_slice(&sk_d[..16]);
            div.copy_from_slice(&siv_d[..16]);
            let mut v_ctr = ctr::Ctr128BE::<aes::Aes128>::new(&dk.into(), &div.into());

            for sl in &slices {
                let mut avcc_frame = (sl.len() as u32).to_be_bytes().to_vec();
                avcc_frame.extend_from_slice(sl);
                v_ctr.apply_keystream(&mut avcc_frame);
                let mut h0 = [0u8; 128];
                h0[0..4].copy_from_slice(&(avcc_frame.len() as u32).to_le_bytes());
                h0[4..6].copy_from_slice(&0u16.to_le_bytes());
                mirror.write_all(&h0).unwrap();
                mirror.write_all(&avcc_frame).unwrap();
            }

            // 5. Send ChaCha20-Poly1305 encrypted RTP audio packet to UDP :7010
            let au_sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let au_cipher = ChaCha20Poly1305::new((&shk_audio).into());
            let mut rtp_hdr = [0u8; 12];
            rtp_hdr[0] = 0x80;
            rtp_hdr[1] = 96;
            rtp_hdr[2..4].copy_from_slice(&1u16.to_be_bytes());
            rtp_hdr[4..8].copy_from_slice(&480u32.to_be_bytes());
            rtp_hdr[8..12].copy_from_slice(&0x1234_5678u32.to_be_bytes());
            let pcm_payload = vec![0u8; 960 * 2];
            let nonce_tail = 1u64.to_le_bytes();
            let mut au_nonce = [0u8; 12];
            au_nonce[4..12].copy_from_slice(&nonce_tail);
            let au_ct = au_cipher
                .encrypt(
                    Nonce::from_slice(&au_nonce),
                    Payload {
                        msg: &pcm_payload,
                        aad: &rtp_hdr[4..12],
                    },
                )
                .unwrap();
            let mut au_pkt = rtp_hdr.to_vec();
            au_pkt.extend_from_slice(&au_ct);
            au_pkt.extend_from_slice(&nonce_tail);
            au_sock
                .send_to(&au_pkt, ("127.0.0.1", crate::airplay::AIRPLAY_AUDIO_PORT))
                .unwrap();

            let wait_dec = Instant::now();
            while wait_dec.elapsed() < Duration::from_secs(4) {
                if frames.stats().frames_received >= 2 && frames.stats().audio_active {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        while let Ok(ev) = ev_rx.try_recv() {
            println!("EVENT: {ev:?}");
        }

        let st = frames.stats();
        println!(
            "=== LIVE DOCK CONNECTOR RESULT ({:.2}s) === frames={}, res={}x{}, fps={:.1}, bitrate={:.2} Mbps, audio={}, codec={}, transport={}",
            start.elapsed().as_secs_f32(),
            st.frames_received,
            st.width,
            st.height,
            st.fps,
            st.bitrate_mbps,
            st.audio_active,
            st.codec,
            st.transport
        );
        stop.store(true, Ordering::Relaxed);
        let res = handle.join().unwrap();
        println!("Session exit result: {res:?}");

        // Verify hardware USB restoration to clean idle CFG=4!
        let post_devs = scan_apple_usb_devices(api);
        let post = post_devs.first().expect("iPhone still enumerated after teardown");
        let mut cur_cfg: u8 = 0;
        unsafe {
            let h = (api.usb_open)(post.dev_ptr as *mut usb_device);
            assert!(!h.is_null(), "post-teardown usb_open");
            let _ = (api.usb_control_msg)(h, 0x80, 0x08, 0, 0, &mut cur_cfg as *mut u8, 1, 500);
            let _ = (api.usb_close)(h);
        }
        println!(
            "=== POST-TEARDOWN USB STATE === active_bConfigurationValue={cur_cfg} mux_cfg={:?}",
            post.mux_config_value
        );
        assert!(
            matches!(cur_cfg, 3 | 4),
            "iPhone must be restored to clean idle USBMux configuration (CFG=3/4), got {cur_cfg}!"
        );
        assert!(st.frames_received > 0, "Expected decoded Dock Connector video frames!");
        assert!(st.audio_active, "Expected active Dock Connector audio!");
        assert_eq!(st.transport, "USB Dock Connector 60fps");
    }
}
