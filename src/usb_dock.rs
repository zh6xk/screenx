use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
use crate::video::{
    DockMatteConfig, H264Decoder, HevcPipeDecoder, is_ffmpeg_available,
    native_resolution_for_product_type,
};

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

/// Apple MFi / USB Extra-Current vendor control request (`ipad_charge` / macOS / DouWan protocol):
/// `bmRequestType = 0x40` (Host-to-Device | Vendor | Device), `bRequest = 0x40`,
/// `wValue = 0x6400`, `wIndex = 0x6400` (Fast Charge ON) or `0x0000` (standard 500 mA limit).
pub const APPLE_USB_CTRL_VENDOR_OUT: c_int = 0x40;
pub const APPLE_VEND_SET_EXTRA_CURRENT: c_int = 0x40;
pub const APPLE_EXTRA_CURRENT_WVALUE: c_int = 0x6400;
pub const APPLE_EXTRA_CURRENT_ENABLE_WINDEX: c_int = 0x6400;
pub const APPLE_EXTRA_CURRENT_DISABLE_WINDEX: c_int = 0x0000;

#[inline]
pub const fn apple_fast_charge_ctrl_params(enabled: bool) -> (c_int, c_int, c_int, c_int) {
    (
        APPLE_USB_CTRL_VENDOR_OUT,
        APPLE_VEND_SET_EXTRA_CURRENT,
        APPLE_EXTRA_CURRENT_WVALUE,
        if enabled {
            APPLE_EXTRA_CURRENT_ENABLE_WINDEX
        } else {
            APPLE_EXTRA_CURRENT_DISABLE_WINDEX
        },
    )
}

#[inline]
pub(crate) unsafe fn send_apple_usb_fast_charge_raw(
    api: &LibUsb0,
    handle: *mut c_void,
    enabled: bool,
    timeout_ms: c_int,
) -> c_int {
    if handle.is_null() {
        return -22;
    }
    let (req_type, req, w_value, w_index) = apple_fast_charge_ctrl_params(enabled);
    unsafe {
        (api.usb_control_msg)(
            handle,
            req_type,
            req,
            w_value,
            w_index,
            ptr::null_mut(),
            0,
            timeout_ms,
        )
    }
}

/// Applies Apple USB Fast Charge (`0x40 / 0x40 / 0x6400 / enable?0x6400:0`) to attached Apple USB
/// devices when NO active USB Dock Connector mirroring session owns the USB handle.
/// Opens EP0 briefly under `LIBUSB0_SCAN_LOCK` and closes immediately so auto-connect is never blocked.
pub fn apply_idle_usb_fast_charge(enabled: bool) -> usize {
    if DOCK_SESSION_ACTIVE.load(Ordering::Acquire) {
        return 0;
    }
    let Ok(api) = libusb0() else {
        return 0;
    };
    let _guard = LIBUSB0_SCAN_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if DOCK_SESSION_ACTIVE.load(Ordering::Acquire) {
        return 0;
    }
    let mut count = 0usize;
    unsafe {
        (api.usb_find_busses)();
        (api.usb_find_devices)();
        let mut bus_ptr = (api.usb_get_busses)();
        while !bus_ptr.is_null() {
            let mut dev_ptr = ptr::addr_of!((*bus_ptr).devices).read_unaligned();
            while !dev_ptr.is_null() {
                let desc = ptr::addr_of!((*dev_ptr).descriptor).read_unaligned();
                if desc.idVendor == APPLE_VID {
                    let pid = desc.idProduct;
                    let h = (api.usb_open)(dev_ptr);
                    if !h.is_null() {
                        let rc = send_apple_usb_fast_charge_raw(api, h, enabled, 600);
                        let _ = (api.usb_close)(h);
                        info!(
                            "USB Fast Charge idle-applied (PID=0x{pid:04X}, enabled={enabled}, rc={rc})"
                        );
                        if rc >= 0 {
                            count += 1;
                        }
                    }
                }
                dev_ptr = ptr::addr_of!((*dev_ptr).next).read_unaligned();
            }
            bus_ptr = ptr::addr_of!((*bus_ptr).next).read_unaligned();
        }
    }
    count
}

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
type FnUsbResetEp = unsafe extern "C" fn(*mut c_void, c_uint) -> c_int;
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
    pub(crate) usb_clear_halt: FnUsbClearHalt,
    pub(crate) usb_resetep: FnUsbResetEp,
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

static LIBUSB0: OnceLock<LibUsb0> = OnceLock::new();
static LIBUSB0_INIT_LOCK: Mutex<()> = Mutex::new(());
pub(crate) static LIBUSB0_SCAN_LOCK: Mutex<()> = Mutex::new(());
static DOCK_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn libusb0() -> Result<&'static LibUsb0> {
    if let Some(api) = LIBUSB0.get() {
        return Ok(api);
    }
    let _init_guard = LIBUSB0_INIT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(api) = LIBUSB0.get() {
        return Ok(api);
    }
    let loaded = unsafe {
        let lib = libloading::Library::new("libusb0.dll")
            .or_else(|e| {
                if let Some(local_dll) = crate::usb_driver::ensure_local_libusb0_dll() {
                    libloading::Library::new(&local_dll).map_err(|_| e)
                } else {
                    Err(e)
                }
            })
            .map_err(|e| {
                anyhow!(
                    "libusb0.dll tidak ditemukan ({e}). Driver USB Dock Connector sedang disiapkan."
                )
            })?;
        let usb_init: FnUsbInit = *lib.get(b"usb_init\0").map_err(|e| anyhow!("{e}"))?;
        let usb_find_busses: FnUsbFindBusses =
            *lib.get(b"usb_find_busses\0").map_err(|e| anyhow!("{e}"))?;
        let usb_find_devices: FnUsbFindDevices =
            *lib.get(b"usb_find_devices\0").map_err(|e| anyhow!("{e}"))?;
        let usb_get_busses: FnUsbGetBusses =
            *lib.get(b"usb_get_busses\0").map_err(|e| anyhow!("{e}"))?;
        let usb_open: FnUsbOpen = *lib.get(b"usb_open\0").map_err(|e| anyhow!("{e}"))?;
        let usb_close: FnUsbClose = *lib.get(b"usb_close\0").map_err(|e| anyhow!("{e}"))?;
        let usb_reset: FnUsbReset = *lib.get(b"usb_reset\0").map_err(|e| anyhow!("{e}"))?;
        let usb_get_string_simple: FnUsbGetStringSimple = *lib
            .get(b"usb_get_string_simple\0")
            .map_err(|e| anyhow!("{e}"))?;
        let usb_set_configuration: FnUsbSetConfiguration = *lib
            .get(b"usb_set_configuration\0")
            .map_err(|e| anyhow!("{e}"))?;
        let usb_claim_interface: FnUsbClaimInterface = *lib
            .get(b"usb_claim_interface\0")
            .map_err(|e| anyhow!("{e}"))?;
        let usb_release_interface: FnUsbReleaseInterface = *lib
            .get(b"usb_release_interface\0")
            .map_err(|e| anyhow!("{e}"))?;
        let usb_set_altinterface: FnUsbSetAltInterface = *lib
            .get(b"usb_set_altinterface\0")
            .map_err(|e| anyhow!("{e}"))?;
        let usb_clear_halt: FnUsbClearHalt =
            *lib.get(b"usb_clear_halt\0").map_err(|e| anyhow!("{e}"))?;
        let usb_resetep: FnUsbResetEp =
            *lib.get(b"usb_resetep\0").map_err(|e| anyhow!("{e}"))?;
        let usb_control_msg: FnUsbControlMsg =
            *lib.get(b"usb_control_msg\0").map_err(|e| anyhow!("{e}"))?;
        let usb_bulk_write: FnUsbBulkWrite =
            *lib.get(b"usb_bulk_write\0").map_err(|e| anyhow!("{e}"))?;
        let usb_bulk_read: FnUsbBulkRead =
            *lib.get(b"usb_bulk_read\0").map_err(|e| anyhow!("{e}"))?;
        let usb_bulk_setup_async = lib.get(b"usb_bulk_setup_async\0").ok().map(|f| *f);
        let usb_submit_async = lib.get(b"usb_submit_async\0").ok().map(|f| *f);
        let usb_reap_async_nocancel = lib.get(b"usb_reap_async_nocancel\0").ok().map(|f| *f);
        let usb_cancel_async = lib.get(b"usb_cancel_async\0").ok().map(|f| *f);
        let usb_free_async = lib.get(b"usb_free_async\0").ok().map(|f| *f);
        let usb_strerror: FnUsbStrError =
            *lib.get(b"usb_strerror\0").map_err(|e| anyhow!("{e}"))?;

        usb_init();
        LibUsb0 {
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
            usb_resetep,
            usb_control_msg,
            usb_bulk_write,
            usb_bulk_read,
            usb_bulk_setup_async,
            usb_submit_async,
            usb_reap_async_nocancel,
            usb_cancel_async,
            usb_free_async,
            usb_strerror,
        }
    };
    Ok(LIBUSB0.get_or_init(|| loaded))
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
    max_packet_size: u16,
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

pub(crate) fn udids_match(target: &str, candidate: &str) -> bool {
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
#[allow(clippy::type_complexity)]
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
            if cls == USB_CLASS_VENDOR_SPEC && sub == QUICKTIME_SUBCLASS
                && let (Some(i), Some(o)) = (ein, eout) {
                    *found_qt = Some(QtInterfaceSpec {
                        config_value: cfg_val,
                        interface_number: if_num,
                        alt_setting: alt_num,
                        ep_in: i,
                        ep_out: o,
                        max_packet_size: if mps > 0 { mps } else { 512 },
                        mux_iface: None,
                    });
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
    let _guard = LIBUSB0_SCAN_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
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

                    if !h_probe.is_null()
                        && let Some((l_pid, l_ncfg, l_iprod, l_iser, l_mcfg, l_mspec, l_qt)) =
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

                    let config_base = ptr::addr_of!((*dev_ptr).config).read_unaligned();
                    if !live_ok && !config_base.is_null() {
                        for c_idx in 0..(desc.bNumConfigurations as usize).min(16) {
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
                                        let mut qt_mps = 512u16;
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
                                                            qt_mps = mps;
                                                        }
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
                                                max_packet_size: qt_mps,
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
        // When a specific real UDID is requested (e.g. Multi-Device `--device <UDID>`), never hijack another device.
        if !target_udid.to_ascii_uppercase().starts_with("USB-") {
            return None;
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

// SYNC subtypes (little-endian 4CC matching CoreMedia & DouWan IRecorder::onSync)
const SYNC_OG: u32 = 0x676F_2120; // ' !og' ('go! ')
const SYNC_CWPA: u32 = 0x6377_7061; // 'apwc' ('cwpa')
const SYNC_CVRP: u32 = 0x6376_7270; // 'prvc' ('cvrp')
const SYNC_CLOK: u32 = 0x636C_6F6B; // 'kolc' ('clok')
const SYNC_TIME: u32 = 0x7469_6D65; // 'emit' ('time')
const SYNC_AFMT: u32 = 0x6166_6D74; // 'tmfa' ('afmt')
const SYNC_SKEW: u32 = 0x736B_6577; // 'weks' ('skew')
const SYNC_STOP: u32 = 0x7374_6F70; // 'pots' ('stop')
const SYNC_CPRP: u32 = 0x6370_7270; // 'prpc' ('cprp')
const SYNC_CEPM: u32 = 0x6365_706D; // 'mpec' ('cepm' = 0x6365706D in IRecorder::onSync!)
const SYNC_MPEC_ALT: u32 = 0x6D70_6563;
const SYNC_STAT: u32 = 0x7374_6174; // 'tats' ('stat')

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
const ASYN_TSMU: u32 = 0x7473_6D75;
const ASYN_UCLK: u32 = 0x7563_6C6B;
const ASYN_BGNM: u32 = 0x6267_6E6D;
const ASYN_ENDM: u32 = 0x656E_646D;
const ASYN_AVPT: u32 = 0x6176_7074;
const ASYN_IOUT: u32 = 0x696F_7574;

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

const EMPTY_CFTYPE: u64 = 1;
const NANOSECOND_SCALE: u32 = 1_000_000_000;

const fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => panic!("invalid hex digit"),
    }
}

const fn decode_const_hex<const N: usize>(hex: &[u8]) -> [u8; N] {
    assert!(hex.len() == N * 2, "const hex length mismatch");
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        out[i] = (hex_nibble(hex[i * 2]) << 4) | hex_nibble(hex[i * 2 + 1]);
        i += 1;
    }
    out
}

/// Exact 321-byte (`0x141`) `ASYN HPA1` submagic + dictionary payload (`0x437C10` in `libairplay.dll`):
/// `"BufferAheadInterval": 0.073`, `"deviceUID": "Valeria"`, `"ScreenLatency": 0.04`,
/// `"formats": 48kHz 16-bit 2ch LPCM ASBD`, `"EDIDAC3Support": 0u32`, `"deviceName": "Valeria"`.
const DOUWAN_HPA1_TEMPLATE_321: [u8; 321] = decode_const_hex(
    b"316170683d01000074636964340000007679656b1b0000006b7274734275666665724168656164496e74657276616c1100000076626d6e06e4a59bc420b0b23f280000007679656b110000006b7274736465766963655549440f0000007672747356616c657269612e0000007679656b150000006b72747353637265656e4c6174656e63791100000076626d6e067b14ae47e17aa43f570000007679656b0f0000006b727473666f726d6174734000000076746164000000000070e7406d63706c0c000000040000000100000004000000020000001000000000000000000000000070e740000000000070e7402b0000007679656b160000006b72747345444944414333537570706f72740d00000076626d6e0300000000290000007679656b120000006b7274736465766963654e616d650f0000007672747356616c65726961",
);

/// Exact 250-byte (`0xFA`) `SYNC afmt` reply payload (`0x437D70` in `libairplay.dll`):
/// `status = 0u32` + dictionary (`"Error": 0`, `"PreferredAudioChannelLayout"` stereo, `"DefaultAudioChannelLayout"` stereo).
const DOUWAN_AFMT_REPLY_250: [u8; 250] = decode_const_hex(
    b"00000000f600000074636964220000007679656b0d0000006b7274734572726f720d00000076626d6e0300000000670000007679656b230000006b727473507265666572726564417564696f4368616e6e656c4c61796f75743c0000007674616400000000000000000200000001000000000000000000000000000000000000000200000000000000000000000000000000000000650000007679656b210000006b72747344656661756c74417564696f4368616e6e656c4c61796f75743c0000007674616400000000000000000200000001000000000000000000000000000000000000000200000000000000000000000000000000000000",
);

/// Exact 1,570-byte (`0x622`) `SYNC cprp` reply payload (`0x437E90` in `libairplay.dll`):
/// `status = 0u32` + `srp1` property header + all 21 `ImageQueue` / `VideoDecoder` performance keys.
const DOUWAN_CPRP_REPLY_1570: [u8; 1570] = decode_const_hex(
    b"000000000e0600000081741301000000000000000e06000074636964430000007679656b2e0000006b7274734e756d6265724f6654696d6573496d616765517565756554726f75626c6544657465637465640d00000076626d6e0300000000400000007679656b2b0000006b7274734e756d6265724f664672616d65734465636f6465644279566964656f4465636f6465720d00000076626d6e0300000000400000007679656b2b0000006b7274734e756d6265724f664672616d6573466c757368656446726f6d496d61676551756575650d00000076626d6e0300000000410000007679656b2c0000006b7274734e756d6265724f6643616c6c73546f47657451756575654f63637570616e6379496e666f0d00000076626d6e0300000000400000007679656b2b0000006b7274734e756d6265724f664672616d657344726f7070656446726f6d496d61676551756575650d00000076626d6e03000000003c0000007679656b270000006b7274734e756d6265724f664672616d65735374696c6c496e496d61676551756575650d00000076626d6e03000000004f0000007679656b3a0000006b7274734e756d6265724f664672616d65734e6f744164646564546f496d6167655175657565447565546f4c6174654172726976616c0d00000076626d6e0300000000420000007679656b2d0000006b7274734e756d6265724f6654696d65735175616c6974794f665365727669636544656772616465640d00000076626d6e0300000000480000007679656b330000006b7274734e756d6265724f66426c61636b4672616d657353796e74686573697a6564466f72456d7074794d656469610d00000076626d6e0300000000420000007679656b2d0000006b7274734e756d6265724f664672616d6573436f6e73756d656441744c6561737431366d734c6174650d00000076626d6e0300000000400000007679656b2b0000006b7274734e756d6265724f664672616d65735265706c616365644279426c61636b4672616d65730d00000076626d6e0300000000400000007679656b2b0000006b7274734e756d6265724f664672616d657344726f707065644279566964656f4465636f6465720d00000076626d6e03000000003f0000007679656b2a0000006b7274734e756d6265724f664672616d657352656a65637465644279496d61676551756575650d00000076626d6e03000000003a0000007679656b250000006b7274734e756d6265724f664672616d657352656379636c65644279466f7263650d00000076626d6e0300000000390000007679656b240000006b7274734e756d6265724f664465636f64654572726f72734e6f7469666965640d00000076626d6e0300000000420000007679656b2d0000006b7274734e756d6265724f6654696d65735175616c6974794f6653657276696365496d70726f7665640d00000076626d6e0300000000410000007679656b2c0000006b7274734e756d6265724f664672616d65734465636f646564496e48696768506f7765724d6f64650d00000076626d6e03000000003c0000007679656b270000006b7274734e756d6265724f664672616d65734465636f646564466f72436174636875700d00000076626d6e03000000003c0000007679656b270000006b727473576f7273745175616c6974794f6653657276696365546965724e756d6265720d00000076626d6e0300000000420000007679656b2d0000006b7274734e756d6265724f664672616d6573446973706c6179656446726f6d496d61676551756575650d00000076626d6e0300000000470000007679656b320000006b7274734e756d6265724f664672616d65734f7574707574546f6f4c617465466f7254696d656261736554696d650d00000076626d6e0300000000400000007679656b2b0000006b7274734e756d6265724f664672616d65734465636f646564496e4c6f77506f7765724d6f64650d00000076626d6e0300000000420000007679656b2d0000006b7274734e756d6265724f664672616d657344726f70706564496e466c75736848616e647368616b650d00000076626d6e0300000000330000007679656b220000006b7274735573696e6753616e64626f786564566964656f4465636f64657209000000766c756200",
);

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

#[allow(dead_code)]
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
                // CoreMedia boolean value tag has length=9 (1 byte payload) in header!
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

/// Exact 24-byte `SYNC go! ` (`OG`) reply (`0x094B65` in `libairplay.dll`).
fn build_og_reply(correlation_id: u64) -> [u8; 24] {
    let mut pkt = [0u8; 24];
    pkt[0..4].copy_from_slice(&24u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..24].copy_from_slice(&0u64.to_le_bytes());
    pkt
}

/// Exact 28-byte `SYNC stop` reply (`0x094B1C` in `libairplay.dll`: `[28, 'ylpr', corr_id, 0u32, 0u64]`).
fn build_stop_reply(correlation_id: u64) -> [u8; 28] {
    let mut pkt = [0u8; 28];
    pkt[0..4].copy_from_slice(&28u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..28].fill(0);
    pkt
}

/// Exact 24-byte `SYNC stat` reply (`0x094B31` in `libairplay.dll`: `[24, 'ylpr', corr_id, 0u32, 4u32]`).
fn build_stat_reply(correlation_id: u64) -> [u8; 24] {
    let mut pkt = [0u8; 24];
    pkt[0..4].copy_from_slice(&24u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..20].copy_from_slice(&0u32.to_le_bytes());
    pkt[20..24].copy_from_slice(&4u32.to_le_bytes());
    pkt
}

/// Exact 28-byte `SYNC cepm` (`mpec`) reply (`0x094847` in `libairplay.dll`: `[28, 'ylpr', corr_id, 0u32, 0x00B1C650u32, 0u32]`).
fn build_cepm_reply(correlation_id: u64) -> [u8; 28] {
    let mut pkt = [0u8; 28];
    pkt[0..4].copy_from_slice(&28u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..20].copy_from_slice(&0u32.to_le_bytes());
    pkt[20..24].copy_from_slice(&0x00B1_C650u32.to_le_bytes());
    pkt[24..28].copy_from_slice(&0u32.to_le_bytes());
    pkt
}

/// Exact 20-byte `SYNC cvrp` rejection reply (`0x094797` in `libairplay.dll`: `status = 0xFFFFCD92` / `-12910`)
/// when a secondary play resource (`DisallowMultiplePlayResources`) requests an extra display while mirroring.
fn build_cvrp_busy_reply(correlation_id: u64) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..4].copy_from_slice(&20u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&MAGIC_RPLY.to_le_bytes());
    pkt[8..16].copy_from_slice(&correlation_id.to_le_bytes());
    pkt[16..20].copy_from_slice(&0xFFFF_CD92u32.to_le_bytes());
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

/// Exact 266-byte (`0x10A`) `SYNC afmt` reply matching DouWan `0x094860..0x094900` (`0x437D70`).
fn build_afmt_reply(correlation_id: u64) -> Vec<u8> {
    let total = (16 + DOUWAN_AFMT_REPLY_250.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&MAGIC_RPLY.to_le_bytes());
    out.extend_from_slice(&correlation_id.to_le_bytes());
    out.extend_from_slice(&DOUWAN_AFMT_REPLY_250);
    out
}

/// Exact 1,586-byte (`0x632`) `SYNC cprp` reply matching DouWan `0x0947B7..0x094838` (`0x437E90`).
fn build_cprp_reply(correlation_id: u64) -> Vec<u8> {
    let total = (16 + DOUWAN_CPRP_REPLY_1570.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&MAGIC_RPLY.to_le_bytes());
    out.extend_from_slice(&correlation_id.to_le_bytes());
    out.extend_from_slice(&DOUWAN_CPRP_REPLY_1570);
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

#[derive(Debug, Clone, Copy, PartialEq)]
struct Hpd1Profile {
    width: f64,
    height: f64,
    stevenote_444: bool,
    prefer_hevc_444: bool,
}

/// Exact 172-byte (`0xAC`) Pure USB Dock Connector compatibility `ASYN HPD1` packet:
/// - `"Valeria": Bool(false)` -> Pure hardware Dock Connector (`"Dock Connector"`) with
///   **real clock & real battery** (zero `9:41` status bar override!).
/// - `"DisplaySize": {"Width": width, "Height": height}` (landscape fallback `1920 x 1200`).
fn build_pure_dock_hpd1_packet(width: f64, height: f64) -> Vec<u8> {
    let dict = serialize_string_dict(&[
        ("Valeria", DictVal::Bool(false)),
        (
            "DisplaySize",
            DictVal::Dict(vec![
                ("Width", DictVal::F64(width)),
                ("Height", DictVal::F64(height)),
            ]),
        ),
    ]);
    build_asyn_dict_packet(ASYN_HPD1, EMPTY_CFTYPE, &dict)
}

/// Apple Native Presentation (`Stevenote` + `H264DecoderSupports444` + optional `HEVCDecoderSupports444`)
/// Pure Dock Connector `ASYN HPD1`:
/// - `"Valeria": Bool(false)` -> **REAL clock & REAL battery** (no `9:41` demo status bar override!).
/// - `"Stevenote": Bool(true)` + `"H264DecoderSupports444": Bool(true)` -> unlocks iOS's **100% Native
///   Retina panel resolution** (e.g., `1179×2556` on iPhone 14/15 Pro, `2388×1668`/`2420×1668` on iPad Pro)
///   with zero 1440p/720p downscaling.
/// - `"HEVCDecoderSupports444": Bool(true)` (default) -> verified on iPhone 14 Pro (iOS 27.2.1) to unlock
///   native `1179×2556` **HEVC Main 4:4:4 RExt (`hvc1`, `I444`)** at ~58.4 fps decode, giving ~35–50%
///   better fast-motion sharpness per Mbps than H.264 4:4:4!
/// - `"DisplaySize": {"Width": edge, "Height": edge}` (`edge >= 4096.0`) prevents iOS from silently
///   selecting a lower encoder tier during landscape 3840×2160 presentation timing negotiation.
fn build_stevenote_dock_hpd1_packet(edge: f64, prefer_hevc_444: bool) -> Vec<u8> {
    let dict = serialize_string_dict(&[
        ("Valeria", DictVal::Bool(false)),
        ("HEVCDecoderSupports444", DictVal::Bool(prefer_hevc_444)),
        (
            "DisplaySize",
            DictVal::Dict(vec![
                ("Width", DictVal::F64(edge)),
                ("Height", DictVal::F64(edge)),
            ]),
        ),
        ("Stevenote", DictVal::Bool(true)),
        ("H264DecoderSupports444", DictVal::Bool(true)),
    ]);
    build_asyn_dict_packet(ASYN_HPD1, EMPTY_CFTYPE, &dict)
}

fn build_hpd1_for_profile(profile: Hpd1Profile) -> Vec<u8> {
    if profile.stevenote_444 {
        build_stevenote_dock_hpd1_packet(profile.width.max(profile.height), profile.prefer_hevc_444)
    } else {
        build_pure_dock_hpd1_packet(profile.width, profile.height)
    }
}

/// Computes the Pure Dock Connector `HPD1` negotiation profile for a plugged-in iPhone or iPad:
/// - When `allow_stevenote_444 == true` (in-process `avcodec` or `ffmpeg` available on modern iOS >= 13),
///   locks **exclusively** to Apple Native Presentation (`stevenote_444 = true`, `4096×4096`, `"Valeria": false`)
///   so reconnects can **never** silently downgrade after 1.8s to a non-native `1920×1200` cropped stream!
/// - Only falls back to `1920×1200` Landscape (`stevenote_444 = false`, `"Valeria": false`) when no 4:4:4
///   decoder is available or on legacy iOS <= 12 devices.
fn native_hpd1_tiers_for(
    native_dims: Option<(u32, u32)>,
    product_type: &str,
    allow_stevenote_444: bool,
    prefer_hevc_444: bool,
) -> Vec<Hpd1Profile> {
    let resolved = native_dims
        .filter(|&(w, h)| w >= 320 && h >= 320)
        .map(|(w, h)| (w.min(h), w.max(h)))
        .or_else(|| native_resolution_for_product_type(product_type));

    if allow_stevenote_444 {
        let edge = resolved
            .map(|(_, long_px)| long_px.max(4096) as f64)
            .unwrap_or(4096.0);
        return vec![Hpd1Profile {
            width: edge,
            height: edge,
            stevenote_444: true,
            prefer_hevc_444,
        }];
    }

    vec![Hpd1Profile {
        width: 1920.0,
        height: 1200.0,
        stevenote_444: false,
        prefer_hevc_444: false,
    }]
}

fn native_hpd1_tiers(
    native_dims: Option<(u32, u32)>,
    product_type: &str,
    major_ios: u32,
    prefer_hevc_444: bool,
) -> Vec<Hpd1Profile> {
    let legacy_pre_ios13 = major_ios > 0 && major_ios <= 12;
    let has_444_decoder =
        crate::avcodec_dec::is_inproc_avcodec_available() || is_ffmpeg_available();
    native_hpd1_tiers_for(
        native_dims,
        product_type,
        has_444_decoder && !legacy_pre_ios13,
        prefer_hevc_444,
    )
}

/// Identifies iPad models whose physical native Stevenote panel stream is encoded in landscape orientation
/// (`width > height`, e.g., iPad Pro M4 11"/13", iPad mini 6/7) so SpringBoard portrait-relative turns
/// receive a +1 quarter-turn offset.
fn is_fixed_landscape_canvas(product_type: &str, enc_w: u32, enc_h: u32) -> bool {
    if enc_w <= enc_h || enc_h == 0 {
        return false;
    }
    let pt = product_type.trim();
    matches!(
        pt,
        "iPad14,1" | "iPad14,2" | "iPad16,1" | "iPad16,2" | "iPad16,3" | "iPad16,4" | "iPad16,5"
            | "iPad16,6"
    )
}

/// Maps iOS `SpringBoardServices` `InterfaceOrientation` (`1..=4`) to the exact ScreenX display
/// `Rotation` required to present a raw physical-panel Stevenote frame upright.
fn springboard_orientation_to_rotation(
    raw_ori: u8,
    product_type: &str,
    enc_w: u32,
    enc_h: u32,
) -> Option<Rotation> {
    let base_turns: u8 = match raw_ori {
        1 => 0, // Portrait
        2 => 2, // PortraitUpsideDown
        3 => 3, // LandscapeRight (notch left, USB-C right) -> 270° CW (90° CCW)
        4 => 1, // LandscapeLeft (notch right, USB-C left) -> 90° CW
        _ => return None,
    };
    let turns = if is_fixed_landscape_canvas(product_type, enc_w, enc_h) {
        (base_turns + 1) % 4
    } else {
        base_turns
    };
    Some(match turns {
        0 => Rotation::Deg0,
        1 => Rotation::Deg90,
        2 => Rotation::Deg180,
        _ => Rotation::Deg270,
    })
}

/// Exact 337-byte (`0x151`) DouWan `ASYN HPA1` packet (`0x437C10` + `IRecorder::sendAsyn` `0x093880`),
/// routing iPhone audio output cleanly to **"Dock Connector"** at 48 kHz 16-bit stereo LPCM.
fn build_hpa1_packet(device_audio_clock_ref: u64) -> Vec<u8> {
    debug_assert_eq!(&DOUWAN_HPA1_TEMPLATE_321[0..4], &ASYN_HPA1.to_le_bytes());
    let total = (16 + DOUWAN_HPA1_TEMPLATE_321.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&MAGIC_ASYN.to_le_bytes());
    out.extend_from_slice(&device_audio_clock_ref.to_le_bytes());
    out.extend_from_slice(&DOUWAN_HPA1_TEMPLATE_321);
    out
}

// ============================================================================
// Forward-Compatible CoreMedia CMSampleBuffer & FormatDescriptor Parser
// ============================================================================

#[derive(Debug, Clone, Default)]
struct ParsedVideoFormat {
    width: u32,
    height: u32,
    codec: u32,
    sps_profile_idc: u8,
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

/// Parses an ISO/IEC 14496-15 `avcC` configuration box into `(nal_length_size, sps_profile_idc, annex_b_sps_pps)`.
fn parse_avcc_box(data: &[u8]) -> Option<(usize, u8, Vec<u8>)> {
    if data.len() < 7 || data[0] != 1 {
        return None;
    }
    let mut profile_idc = data[1];
    let nal_len_size = ((data[4] & 0x03) as usize) + 1;
    let num_sps = (data[5] & 0x1F) as usize;
    let mut pos = 6usize;
    let mut out = Vec::with_capacity(64);
    for sps_idx in 0..num_sps {
        if pos + 2 > data.len() {
            return None;
        }
        let sps_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + sps_len > data.len() {
            return None;
        }
        if sps_idx == 0 && sps_len >= 2 {
            profile_idc = data[pos + 1];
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
    Some((nal_len_size, profile_idc, out))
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

fn extract_codec_config_from_extn(extn_chunk: &[u8], codec: u32) -> (usize, u8, Vec<u8>) {
    // extn[49] == SampleDescriptionExtensionAtoms (IndexKeyDict)
    let Some(atoms_val) = find_index_dict_raw_value(extn_chunk, EXTN_MAGIC, 49) else {
        return (4, 0, Vec::new());
    };
    if atoms_val.len() < 8 {
        return (4, 0, Vec::new());
    }
    let atoms_len = u32::from_le_bytes(atoms_val[0..4].try_into().unwrap_or([0; 4])) as usize;
    if atoms_len < 8 || atoms_len > atoms_val.len() {
        return (4, 0, Vec::new());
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
                        if (codec == CODEC_HVC1 || codec == CODEC_HEV1)
                            && let Some((nlen, bytes)) = parse_hvcc_box(raw) {
                                return (nlen, 0, bytes);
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
    (4, 0, Vec::new())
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
        let (nal_length_size, sps_profile_idc, param_sets_annex_b) = extn_slice
            .map(|e| extract_codec_config_from_extn(e, codec))
            .unwrap_or((4, 0, Vec::new()));
        return (
            Some(ParsedVideoFormat {
                width,
                height,
                codec,
                sps_profile_idc,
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

fn length_prefixed_to_annex_b_with_idr(
    sample_data: &[u8],
    nal_len_size: usize,
    prepend_params: &[u8],
    is_hevc: bool,
) -> (Vec<u8>, bool) {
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
        if nlen == 0 || nlen > sample_data.len().saturating_sub(pos) {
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
        if nlen == 0 || nlen > sample_data.len().saturating_sub(pos) {
            break;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&sample_data[pos..pos + nlen]);
        pos += nlen;
    }
    (out, has_idr)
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
    InProc {
        dec: crate::avcodec_dec::InProcessVideoDecoder,
        is_h264: bool,
        is_444: bool,
        matte_cfg: Arc<DockMatteConfig>,
    },
    Pipe {
        dec: HevcPipeDecoder,
        is_h264: bool,
        force_cpu: bool,
        pushed_frames: u64,
        matte_cfg: Arc<DockMatteConfig>,
    },
    OpenH264(H264Decoder),
}

impl DockVideoSink {
    fn new(
        frames: &Arc<FrameStore>,
        transport: &str,
        is_h264: bool,
        is_444: bool,
        matte_cfg: Arc<DockMatteConfig>,
    ) -> Result<Self> {
        // Priority #1: Zero-subprocess In-Process `avcodec` (DXVA2/D3D11VA/QSV/CUDA GPU for 4:2:0,
        // 2.8ms low-delay multi-core CPU for Native Retina 1179x2556 H.264 High 4:4:4) -> YUV direct to D3D9/OpenGL!
        if let Ok(dec) = crate::avcodec_dec::InProcessVideoDecoder::spawn(
            Arc::clone(frames),
            transport.to_string(),
            is_h264,
            is_444,
            Some(Arc::clone(&matte_cfg)),
        ) {
            return Ok(Self::InProc {
                dec,
                is_h264,
                is_444,
                matte_cfg,
            });
        }

        // Priority #2: Zero-swscale YUV4MPEG2 FFmpeg pipe fallback
        let force_cpu = is_h264 || is_444;
        match HevcPipeDecoder::spawn_codec_with_matte(
            Arc::clone(frames),
            transport.to_string(),
            is_h264,
            force_cpu,
            Some(Arc::clone(&matte_cfg)),
        ) {
            Ok(dec) => Ok(Self::Pipe {
                dec,
                is_h264,
                force_cpu,
                pushed_frames: 0,
                matte_cfg,
            }),
            Err(err) if is_h264 => {
                warn!("FFmpeg unavailable for Dock H.264 ({err:#}), falling back to OpenH264");
                Ok(Self::OpenH264(H264Decoder::with_matte(Some(matte_cfg))?))
            }
            Err(err) => Err(err),
        }
    }

    #[allow(dead_code)]
    fn in_flight(&self) -> usize {
        match self {
            Self::InProc { dec, .. } => dec.in_flight(),
            Self::Pipe { dec, .. } => dec.in_flight_frames(),
            Self::OpenH264(_) => 0,
        }
    }

    fn push(
        &mut self,
        annex_b: Vec<u8>,
        is_keyframe: bool,
        cached_params: &[u8],
        frames: &Arc<FrameStore>,
        transport: &str,
    ) -> Result<()> {
        if let Self::InProc {
            dec,
            is_h264,
            is_444,
            matte_cfg,
        } = self
        {
            let target_mode = frames.hw_decoder_mode();
            let mode_changed = is_keyframe && dec.configured_hw_mode() != target_mode;
            if mode_changed && *is_444 && dec.is_alive() {
                // H.264 High 4:4:4 Predictive cannot use GPU HW decoders (D3D11VA/DXVA2/QSV/CUDA).
                // Keep the running multi-core CPU worker untouched so switching modes causes zero flicker/ghosting!
                dec.set_configured_hw_mode(target_mode);
                return dec.push_nal_nonblocking(annex_b, is_keyframe, cached_params);
            }
            if mode_changed || !dec.is_alive() {
                let h264 = *is_h264;
                let s444 = *is_444;
                let mcfg = Arc::clone(matte_cfg);
                // Stop & join the old worker FIRST so old/new decoders never interleave frames
                // into FrameStore or fight over GPU HW contexts during live decoder switching.
                dec.stop_and_join();
                frames.clear_pacing_queue();
                if let Ok(mut reopened) = crate::avcodec_dec::InProcessVideoDecoder::spawn(
                    Arc::clone(frames),
                    transport.to_string(),
                    h264,
                    s444,
                    Some(Arc::clone(&mcfg)),
                ) {
                    let mut replay = Vec::with_capacity(cached_params.len() + annex_b.len());
                    if !cached_params.is_empty()
                        && !crate::avcodec_dec::annex_b_contains_sps(&annex_b)
                    {
                        replay.extend_from_slice(cached_params);
                    }
                    replay.extend_from_slice(&annex_b);
                    reopened.push_nal_nonblocking(replay, true, &[])?;
                    *dec = reopened;
                    return Ok(());
                }
            }
            return dec.push_nal_nonblocking(annex_b, is_keyframe, cached_params);
        }

        let need_cpu_respawn = match self {
            Self::InProc { .. } => false,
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
            let (is_h264, matte_cfg) = match self {
                Self::Pipe {
                    is_h264, matte_cfg, ..
                } => (*is_h264, Arc::clone(matte_cfg)),
                Self::InProc { .. } | Self::OpenH264(_) => unreachable!(),
            };
            warn!("CUDA decoder exited before first Dock frame; respawning on multi-threaded CPU");
            let mut cpu_dec = HevcPipeDecoder::spawn_codec_with_matte(
                Arc::clone(frames),
                transport.to_string(),
                is_h264,
                true,
                Some(Arc::clone(&matte_cfg)),
            )?;
            let mut replay = Vec::with_capacity(cached_params.len() + annex_b.len());
            if !cached_params.is_empty() {
                replay.extend_from_slice(cached_params);
            }
            replay.extend_from_slice(&annex_b);
            cpu_dec.push_nal_nonblocking(replay, true, &[])?;
            *self = Self::Pipe {
                dec: cpu_dec,
                is_h264,
                force_cpu: true,
                pushed_frames: 1,
                matte_cfg,
            };
            return Ok(());
        }

        match self {
            Self::InProc { .. } => unreachable!(),
            Self::Pipe {
                dec,
                pushed_frames,
                is_h264,
                matte_cfg,
                ..
            } => {
                if !dec.is_alive() {
                    let h264 = *is_h264;
                    let mcfg = Arc::clone(matte_cfg);
                    warn!("Respawning Dock video pipe decoder on CPU after pipe exit");
                    let mut cpu_dec = HevcPipeDecoder::spawn_codec_with_matte(
                        Arc::clone(frames),
                        transport.to_string(),
                        h264,
                        true,
                        Some(Arc::clone(&mcfg)),
                    )?;
                    let mut replay = Vec::with_capacity(cached_params.len() + annex_b.len());
                    if !cached_params.is_empty() {
                        replay.extend_from_slice(cached_params);
                    }
                    replay.extend_from_slice(&annex_b);
                    cpu_dec.push_nal_nonblocking(replay, true, &[])?;
                    *self = Self::Pipe {
                        dec: cpu_dec,
                        is_h264: h264,
                        force_cpu: true,
                        pushed_frames: 1,
                        matte_cfg: mcfg,
                    };
                    return Ok(());
                }
                dec.push_nal_nonblocking(annex_b, is_keyframe, cached_params)?;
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

unsafe fn invalidate_libusb_device_cache(dev_ptr: usize) {
    if dev_ptr != 0 {
        unsafe {
            let fname_ptr = ptr::addr_of_mut!((*(dev_ptr as *mut usb_device)).filename).cast::<u8>();
            ptr::copy_nonoverlapping(c"xxx".as_ptr().cast::<u8>(), fname_ptr, 4);
        }
    }
}

struct SharedUsbDeviceHandle {
    api: &'static LibUsb0,
    handle_raw: usize,
    claimed_mux_iface: Option<u8>,
    claimed_qt_iface: Option<u8>,
    qt_write_lock: std::sync::Mutex<()>,
}

unsafe impl Send for SharedUsbDeviceHandle {}
unsafe impl Sync for SharedUsbDeviceHandle {}

impl SharedUsbDeviceHandle {
    fn raw(&self) -> *mut c_void {
        self.handle_raw as *mut c_void
    }
}

impl Drop for SharedUsbDeviceHandle {
    fn drop(&mut self) {
        let h = self.raw();
        if !h.is_null() {
            unsafe {
                if let Some(qt_if) = self.claimed_qt_iface.take() {
                    let _ = (self.api.usb_release_interface)(h, qt_if as c_int);
                }
                if let Some(mux_if) = self.claimed_mux_iface.take() {
                    let _ = (self.api.usb_release_interface)(h, mux_if as c_int);
                }
                let _ = (self.api.usb_close)(h);
            }
            self.handle_raw = 0;
        }
    }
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
    let mut last_rc: c_int = 0;
    for attempt in 0..3 {
        let rc = unsafe {
            (api.usb_bulk_write)(
                h_mux,
                spec.ep_out as c_int,
                pkt.as_ptr(),
                pkt.len() as c_int,
                1500,
            )
        };
        if rc >= 0 {
            let mps = spec.max_packet_size.max(64) as usize;
            if !pkt.is_empty() && pkt.len().is_multiple_of(mps) {
                unsafe {
                    let _ = (api.usb_bulk_write)(h_mux, spec.ep_out as c_int, ptr::null(), 0, 300);
                }
            }
            return Ok(());
        }
        last_rc = rc;
        if attempt < 2 {
            if rc != LIBUSB0_ETIMEDOUT {
                unsafe {
                    let _ = (api.usb_clear_halt)(h_mux, spec.ep_out as c_uint);
                }
            }
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    bail!("USBMux bulk_write gagal ({last_rc}): {}", usb_err(api));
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
                bail!(
                    "Gagal membuka handle USBMux IFACE#{}: {}",
                    spec.interface_number,
                    usb_err(api)
                );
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
            let _ = (api.usb_resetep)(h, spec.ep_in as c_uint);
            let _ = (api.usb_resetep)(h, spec.ep_out as c_uint);
            h as usize
        };
        Self::spawn_with_handle(api, h_mux_raw, None, spec, outer_stop)
    }

    fn start_with_shared_handle(
        api: &'static LibUsb0,
        shared: Arc<SharedUsbDeviceHandle>,
        spec: MuxInterfaceSpec,
        outer_stop: &AtomicBool,
    ) -> Result<Self> {
        let h = shared.raw();
        unsafe {
            let _ = (api.usb_resetep)(h, spec.ep_in as c_uint);
            let _ = (api.usb_resetep)(h, spec.ep_out as c_uint);
        }
        Self::spawn_with_handle(api, h as usize, Some(shared), spec, outer_stop)
    }

    fn spawn_with_handle(
        api: &'static LibUsb0,
        h_mux_raw: usize,
        shared_owner: Option<Arc<SharedUsbDeviceHandle>>,
        spec: MuxInterfaceSpec,
        outer_stop: &AtomicBool,
    ) -> Result<Self> {
        let (cmd_tx, cmd_rx) = unbounded::<MuxCmd>();
        let (ready_tx, ready_rx) = unbounded::<Result<u32>>();
        let stop_mux = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_mux);

        let join = std::thread::Builder::new()
            .name("usb-dock-mux".into())
            .spawn(move || {
                let _keep_shared = shared_owner;
                let owns_raw_handle = _keep_shared.is_none();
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
                    if owns_raw_handle {
                        unsafe {
                            let _ = (api.usb_release_interface)(h_mux, spec.interface_number as c_int);
                            let _ = (api.usb_close)(h_mux);
                        }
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
                let mut mux_submitted = [false; MUX_URBS];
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
                            mux_submitted[i] = true;
                        }
                        if !ok {
                            for i in 0..MUX_URBS {
                                if !mux_ctxs[i].is_null() {
                                    let _ = cancel_fn(mux_ctxs[i]);
                                    let _ = free_fn(&mut mux_ctxs[i]);
                                }
                                mux_submitted[i] = false;
                            }
                        }
                    }
                    use_async_mux = ok;
                }

                let mut consecutive_mux_errs: u32 = 0;
                let mut mux_err_since: Option<Instant> = None;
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
                            if let Some(c) = conns.get_mut(&sport)
                                && c.state == MuxTcpState::Connected {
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

                    // Poll incoming USB Mux packets (10 ms reap cuts idle kernel syscalls 5x while keeping
                    // Marco/Polo & SpringBoard latency <10ms; recovers cleanly from transient USB stalls!)
                    if use_async_mux
                        && let (Some(reap_fn), Some(submit_fn), Some(cancel_fn)) = (
                            api.usb_reap_async_nocancel,
                            api.usb_submit_async,
                            api.usb_cancel_async,
                        )
                    {
                        if !mux_submitted[mux_slot] {
                            let s_rc = unsafe {
                                submit_fn(
                                    mux_ctxs[mux_slot],
                                    mux_bufs[mux_slot].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                )
                            };
                            if s_rc >= 0 {
                                mux_submitted[mux_slot] = true;
                            }
                        }
                        let n = if mux_submitted[mux_slot] {
                            unsafe { reap_fn(mux_ctxs[mux_slot], 10) }
                        } else {
                            -5
                        };
                        if n > 0 {
                            consecutive_mux_errs = 0;
                            mux_err_since = None;
                            mux_submitted[mux_slot] = false;
                            acc.extend_from_slice(&mux_bufs[mux_slot][..n as usize]);
                            let s_rc = unsafe {
                                submit_fn(
                                    mux_ctxs[mux_slot],
                                    mux_bufs[mux_slot].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                )
                            };
                            mux_submitted[mux_slot] = s_rc >= 0;
                            mux_slot = (mux_slot + 1) % MUX_URBS;
                        } else if n == 0 {
                            consecutive_mux_errs = 0;
                            mux_err_since = None;
                            mux_submitted[mux_slot] = false;
                            let s_rc = unsafe {
                                submit_fn(
                                    mux_ctxs[mux_slot],
                                    mux_bufs[mux_slot].as_mut_ptr(),
                                    MUX_URB_SZ as c_int,
                                )
                            };
                            mux_submitted[mux_slot] = s_rc >= 0;
                            mux_slot = (mux_slot + 1) % MUX_URBS;
                            continue;
                        } else if n == LIBUSB0_ETIMEDOUT {
                            continue;
                        } else {
                            // Full ring recovery instead of 4-URB cancel cascade disconnect:
                            // cancel all queued URBs, clear endpoint halt, pause briefly, and re-arm!
                            consecutive_mux_errs = consecutive_mux_errs.saturating_add(1);
                            let err_start = *mux_err_since.get_or_insert_with(Instant::now);
                            if consecutive_mux_errs >= 6
                                && err_start.elapsed() >= Duration::from_millis(2500)
                            {
                                warn!(
                                    "Embedded USBMux terputus ({n}: {}, retries={consecutive_mux_errs}); menghentikan daemon USBMux dengan bersih",
                                    usb_err(api)
                                );
                                break;
                            }
                            warn!(
                                "Embedded USBMux transient error ({n}: {}, recovery #{consecutive_mux_errs}); clear_halt & re-arm ring...",
                                usb_err(api)
                            );
                            unsafe {
                                for i in 0..MUX_URBS {
                                    if !mux_ctxs[i].is_null() {
                                        let _ = cancel_fn(mux_ctxs[i]);
                                    }
                                    mux_submitted[i] = false;
                                }
                                let _ = (api.usb_clear_halt)(h_mux, spec.ep_in as c_uint);
                            }
                            std::thread::sleep(Duration::from_millis(
                                (35 * consecutive_mux_errs as u64).min(200),
                            ));
                            if stop_bg.load(Ordering::Relaxed) {
                                break;
                            }
                            unsafe {
                                for i in 0..MUX_URBS {
                                    let s_rc = submit_fn(
                                        mux_ctxs[i],
                                        mux_bufs[i].as_mut_ptr(),
                                        MUX_URB_SZ as c_int,
                                    );
                                    mux_submitted[i] = s_rc >= 0;
                                }
                            }
                            mux_slot = 0;
                            continue;
                        }
                    } else {
                        let n = unsafe {
                            (api.usb_bulk_read)(
                                h_mux,
                                spec.ep_in as c_int,
                                read_buf.as_mut_ptr(),
                                read_buf.len() as c_int,
                                10,
                            )
                        };
                        if n == 0 || n == LIBUSB0_ETIMEDOUT {
                            continue;
                        }
                        if n < 0 {
                            consecutive_mux_errs = consecutive_mux_errs.saturating_add(1);
                            let err_start = *mux_err_since.get_or_insert_with(Instant::now);
                            if consecutive_mux_errs >= 8
                                && err_start.elapsed() >= Duration::from_millis(2500)
                            {
                                warn!(
                                    "Embedded USBMux sync read terputus ({n}: {}); keluar bersih",
                                    usb_err(api)
                                );
                                break;
                            }
                            unsafe {
                                let _ = (api.usb_clear_halt)(h_mux, spec.ep_in as c_uint);
                            }
                            std::thread::sleep(Duration::from_millis(40));
                            continue;
                        }
                        consecutive_mux_errs = 0;
                        mux_err_since = None;
                        acc.extend_from_slice(&read_buf[..n as usize]);
                    }

                    while acc.len() >= 8 {
                        let proto = u32::from_be_bytes([acc[0], acc[1], acc[2], acc[3]]);
                        let plen = u32::from_be_bytes([acc[4], acc[5], acc[6], acc[7]]) as usize;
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
                                    let major = u32::from_be_bytes([
                                        pkt[hdr_sz],
                                        pkt[hdr_sz + 1],
                                        pkt[hdr_sz + 2],
                                        pkt[hdr_sz + 3],
                                    ]);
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

                if use_async_mux
                    && let (Some(cancel_fn), Some(free_fn)) =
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
                if owns_raw_handle {
                    unsafe {
                        let _ = (api.usb_release_interface)(h_mux, spec.interface_number as c_int);
                        let _ = (api.usb_close)(h_mux);
                    }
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
        if path.exists()
            && let Ok(pf) = PairingFile::read_from_file(&path)
                && !out.iter().any(|(_, existing): &(_, PairingFile)| existing.host_id == pf.host_id) {
                    out.push((path, pf));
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
    if let Ok(val) = plist::Value::from_file(&sys_cfg)
        && let Some(buid) = val
            .as_dictionary()
            .and_then(|d| d.get("SystemBUID"))
            .and_then(|v| v.as_string())
            && !buid.is_empty() {
                return buid.to_string();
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
                if real_name.is_none()
                    && let Ok(v) = lockdown.get_value(Some("DeviceName"), None).await
                        && let Some(s) = v.as_string() {
                            real_name = Some(s.to_string());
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
        if real_name.is_none()
            && let Ok(v) = lockdown.get_value(Some("DeviceName"), None).await
                && let Some(s) = v.as_string() {
                    real_name = Some(s.to_string());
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
        if let Ok(v) = lockdown2.get_value(Some("ProductVersion"), None).await
            && let Some(s) = v.as_string() {
                major_ios = parse_major_ios(s);
            }
        let _ = lockdown2.stop_session().await;
        info!("Lockdown StartSession+StopSession setelah Trust berhasil!");
        Ok((real_name, major_ios, pf))
    })
}

struct PersistentLockdownSession {
    stop_ld: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    orientation: Arc<AtomicU8>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PersistentLockdownSession {
    fn drop(&mut self) {
        self.stop_ld.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
        if let Some(j) = self.join.take() {
            // Bound join so a hung USB transfer never freezes app close
            let deadline = Instant::now() + Duration::from_millis(450);
            while !j.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if j.is_finished() {
                let _ = j.join();
            } else {
                warn!("PersistentLockdownSession thread exceeded 450ms teardown budget; detaching cleanly");
            }
        }
    }
}

async fn query_lockdown_native_screen(
    ld: &mut LockdownClient,
    product_type: &str,
) -> Option<(u32, u32)> {
    let as_f64 = |v: &plist::Value| -> Option<f64> {
        v.as_real()
            .or_else(|| v.as_unsigned_integer().map(|n| n as f64))
            .or_else(|| v.as_signed_integer().map(|n| n as f64))
    };

    if let Ok(itunes) = ld.get_value(None, Some("com.apple.mobile.iTunes")).await
        && let Some(dict) = itunes.as_dictionary()
    {
        let w = dict
            .get("ScreenWidth")
            .or_else(|| dict.get("MainScreenWidth"))
            .and_then(as_f64);
        let h = dict
            .get("ScreenHeight")
            .or_else(|| dict.get("MainScreenHeight"))
            .and_then(as_f64);
        let scale = dict
            .get("ScreenScaleFactor")
            .or_else(|| dict.get("MainScreenScaleFactor"))
            .and_then(as_f64)
            .unwrap_or(1.0);

        if let (Some(mut wf), Some(mut hf)) = (w, h)
            && wf >= 240.0
            && hf >= 240.0
        {
            if wf.max(hf) < 1200.0 && (2.0..=4.0).contains(&scale) {
                wf *= scale;
                hf *= scale;
            }
            let wi = wf.round() as u32;
            let hi = hf.round() as u32;
            let short = wi.min(hi);
            let long = wi.max(hi);
            if (640..=4096).contains(&short) && (960..=4096).contains(&long) {
                return Some((short, long));
            }
        }
    }

    native_resolution_for_product_type(product_type)
}

impl PersistentLockdownSession {
    /// Replicates DouWan `IRecorder::handleShake` (`0x093B20`):
    /// Opens a persistent `lockdownd` SSL session with `Label = "iOSScreenCaptureAssistant"`
    /// (running interactive `Pair` first if no trusted `PairRecord` exists yet), queries the
    /// device's exact native screen resolution, starts `com.apple.mobile.heartbeat` keep-alive,
    /// and **keeps the Lockdown SSL session open** for the entire lifetime of the USB `0xFF/0x2A` session.
    #[allow(clippy::type_complexity)]
    fn start(
        mux: &EmbeddedUsbMuxDaemon,
        udid: &str,
        event_tx: &Sender<BackendEvent>,
        outer_stop: &AtomicBool,
    ) -> Result<(Self, Option<String>, u32, String, Option<(u32, u32)>, PairingFile)> {
        let cmd_tx = mux.cmd_tx.clone();
        let udid_owned = udid.to_string();
        let ev_tx = event_tx.clone();
        let stop_ld = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_ld);
        let stop_notify = Arc::new(tokio::sync::Notify::new());
        let stop_notify_bg = Arc::clone(&stop_notify);
        let orientation = Arc::new(AtomicU8::new(0));
        let orientation_bg = Arc::clone(&orientation);
        let (ready_tx, ready_rx) =
            unbounded::<Result<(Option<String>, u32, String, Option<(u32, u32)>, PairingFile)>>();

        let join = std::thread::Builder::new()
            .name("usb-dock-lockdown".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow!("Gagal membuat runtime Lockdown: {e}")));
                        return;
                    }
                };

                rt.block_on(async move {
                    let mut real_name: Option<String> = None;
                    let mut major_ios: u32 = 0;
                    let mut product_type = String::new();
                    let mut active_ld: Option<(LockdownClient, PairingFile)> = None;

                    // 1. Try existing PairRecord candidates with label "iOSScreenCaptureAssistant"
                    for (path, pf) in load_saved_pairing_candidates(&udid_owned) {
                        if stop_bg.load(Ordering::Acquire) {
                            let _ = ready_tx.send(Err(anyhow!("Sesi dibatalkan")));
                            return;
                        }
                        if let Ok(stream) =
                            open_mux_tcp_stream(cmd_tx.clone(), LockdownClient::LOCKDOWND_PORT).await
                        {
                            let mut ld = LockdownClient::new(idevice::Idevice::new(
                                Box::new(stream),
                                "iOSScreenCaptureAssistant",
                            ));
                            if real_name.is_none()
                                && let Ok(v) = ld.get_value(Some("DeviceName"), None).await
                                && let Some(s) = v.as_string()
                                && !s.trim().is_empty()
                            {
                                real_name = Some(s.to_string());
                            }
                            match ld.start_session(&pf).await {
                                Ok(_) => {
                                    if let Ok(v) = ld.get_value(Some("ProductVersion"), None).await
                                        && let Some(s) = v.as_string()
                                    {
                                        major_ios = parse_major_ios(s);
                                    }
                                    if let Ok(v) = ld.get_value(Some("ProductType"), None).await
                                        && let Some(s) = v.as_string()
                                    {
                                        product_type = s.to_string();
                                    }
                                    info!(
                                        "Persistent Lockdown SSL ('iOSScreenCaptureAssistant') aktif via {} (type={}, iOS_major={})",
                                        path.display(),
                                        if product_type.is_empty() { "?" } else { &product_type },
                                        major_ios
                                    );
                                    active_ld = Some((ld, pf));
                                    break;
                                }
                                Err(e) => {
                                    warn!(
                                        "PairRecord {} ditolak ({e}), mencoba kandidat berikutnya...",
                                        path.display()
                                    );
                                }
                            }
                        }
                    }

                    // 2. Interactive Trust / Pair flow if no saved PairRecord succeeded
                    if active_ld.is_none() {
                        let _ = ev_tx.send(BackendEvent::StatusMessage(
                            "Buka kunci layar iPhone & ketuk 'Trust' (Percayai) di HP...".into(),
                        ));

                        let pair_res: Result<(LockdownClient, PairingFile)> = async {
                            let stream =
                                open_mux_tcp_stream(cmd_tx.clone(), LockdownClient::LOCKDOWND_PORT)
                                    .await?;
                            let mut ld_pair = LockdownClient::new(idevice::Idevice::new(
                                Box::new(stream),
                                "iOSScreenCaptureAssistant",
                            ));
                            if real_name.is_none()
                                && let Ok(v) = ld_pair.get_value(Some("DeviceName"), None).await
                                && let Some(s) = v.as_string()
                                && !s.trim().is_empty()
                            {
                                real_name = Some(s.to_string());
                            }
                            let host_id = uuid::Uuid::new_v4().to_string().to_uppercase();
                            let system_buid = load_or_create_system_buid();
                            let pf = tokio::select! {
                                res = ld_pair.pair(host_id, system_buid, Some("ScreenX")) => {
                                    res.map_err(|e| anyhow!("Gagal pairing Trust dengan iPhone: {e}"))?
                                }
                                _ = async {
                                    while !stop_bg.load(Ordering::Relaxed) {
                                        tokio::time::sleep(Duration::from_millis(150)).await;
                                    }
                                } => bail!("Sesi dibatalkan saat menunggu Trust"),
                                _ = tokio::time::sleep(Duration::from_secs(60)) => {
                                    bail!("Timeout menunggu ketukan 'Trust' di layar iPhone")
                                }
                            };
                            save_pairing_file(&udid_owned, &pf);

                            let stream2 =
                                open_mux_tcp_stream(cmd_tx.clone(), LockdownClient::LOCKDOWND_PORT)
                                    .await?;
                            let mut ld = LockdownClient::new(idevice::Idevice::new(
                                Box::new(stream2),
                                "iOSScreenCaptureAssistant",
                            ));
                            ld.start_session(&pf)
                                .await
                                .map_err(|e| anyhow!("Gagal memulai sesi Lockdown setelah Trust: {e}"))?;
                            if let Ok(v) = ld.get_value(Some("ProductVersion"), None).await
                                && let Some(s) = v.as_string()
                            {
                                major_ios = parse_major_ios(s);
                            }
                            if let Ok(v) = ld.get_value(Some("ProductType"), None).await
                                && let Some(s) = v.as_string()
                            {
                                product_type = s.to_string();
                            }
                            Ok((ld, pf))
                        }
                        .await;

                        match pair_res {
                            Ok(pair) => active_ld = Some(pair),
                            Err(e) => {
                                let _ = ready_tx.send(Err(e));
                                return;
                            }
                        }
                    }

                    let Some((mut ld_client, pf)) = active_ld else {
                        let _ = ready_tx.send(Err(anyhow!("Lockdown session tidak tersedia")));
                        return;
                    };
                    let native_dims = query_lockdown_native_screen(&mut ld_client, &product_type).await;
                    if let Some((sw, lh)) = native_dims {
                        info!("Resolusi layar native terdeteksi untuk {product_type}: {sw}x{lh}");
                    }

                    // 3. Self-healing Marco/Polo Heartbeat + live SpringBoard hardware orientation monitor
                    //    (prevents iOS lockdownd / mediaserverd idle teardown after several minutes!)
                    let prov = LibusbMuxProvider {
                        cmd_tx: cmd_tx.clone(),
                        pairing_file: pf.clone(),
                        label: "iOSScreenCaptureAssistant".to_string(),
                    };
                    let initial_hb = tokio::time::timeout(
                        Duration::from_millis(1200),
                        idevice::services::heartbeat::HeartbeatClient::connect(&prov),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok());

                    // Probe initial SpringBoard orientation right away so Landscape apps open upright on frame 1
                    let mut initial_sb = tokio::time::timeout(
                        Duration::from_millis(750),
                        idevice::services::springboardservices::SpringBoardServicesClient::connect(
                            &prov,
                        ),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                    if let Some(ref mut sb_client) = initial_sb
                        && let Ok(Ok(ori)) = tokio::time::timeout(
                            Duration::from_millis(350),
                            sb_client.get_interface_orientation(),
                        )
                        .await
                    {
                        let raw = ori as u8;
                        if (1..=4).contains(&raw) {
                            orientation_bg.store(raw, Ordering::Relaxed);
                            info!("SpringBoard orientasi awal terdeteksi: {ori:?} ({raw})");
                        }
                    }

                    let sb_stop = Arc::clone(&stop_bg);
                    let sb_ori = Arc::clone(&orientation_bg);
                    let sb_prov = LibusbMuxProvider {
                        cmd_tx: cmd_tx.clone(),
                        pairing_file: pf.clone(),
                        label: "iOSScreenCaptureAssistant".to_string(),
                    };
                    let sb_task = tokio::spawn(async move {
                        let mut sb = initial_sb;
                        while !sb_stop.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(900)).await;
                            if sb_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            if sb.is_none() {
                                sb = tokio::time::timeout(
                                    Duration::from_millis(1200),
                                    idevice::services::springboardservices::SpringBoardServicesClient::connect(
                                        &sb_prov,
                                    ),
                                )
                                .await
                                .ok()
                                .and_then(|r| r.ok());
                                if sb.is_none() {
                                    tokio::time::sleep(Duration::from_millis(1000)).await;
                                    continue;
                                }
                            }
                            if let Some(ref mut client) = sb {
                                match tokio::time::timeout(
                                    Duration::from_millis(1500),
                                    client.get_interface_orientation(),
                                )
                                .await
                                {
                                    Ok(Ok(ori)) => {
                                        let raw = ori as u8;
                                        if (1..=4).contains(&raw) {
                                            sb_ori.store(raw, Ordering::Relaxed);
                                        }
                                    }
                                    Ok(Err(_)) | Err(_) => {
                                        sb = None;
                                    }
                                }
                            }
                        }
                    });

                    // Self-healing Heartbeat supervisor: automatically connects if startup missed the
                    // window AND reconnects cleanly if Marco/Polo ever drops during a long session!
                    let hb_stop = Arc::clone(&stop_bg);
                    let hb_prov = LibusbMuxProvider {
                        cmd_tx: cmd_tx.clone(),
                        pairing_file: pf.clone(),
                        label: "iOSScreenCaptureAssistant".to_string(),
                    };
                    let hb_task = tokio::spawn(async move {
                        let mut hb = initial_hb;
                        while !hb_stop.load(Ordering::Relaxed) {
                            if hb.is_none() {
                                match tokio::time::timeout(
                                    Duration::from_millis(3000),
                                    idevice::services::heartbeat::HeartbeatClient::connect(&hb_prov),
                                )
                                .await
                                {
                                    Ok(Ok(client)) => {
                                        info!("com.apple.mobile.heartbeat tersambung (Marco/Polo keep-alive aktif)");
                                        hb = Some(client);
                                    }
                                    _ => {
                                        tokio::time::sleep(Duration::from_millis(1500)).await;
                                        continue;
                                    }
                                }
                            }
                            if let Some(ref mut hb_client) = hb {
                                // Never cancel TLS read mid-record with a 250ms timeout; iOS sends Marco every ~10-15s.
                                match hb_client.get_marco(25).await {
                                    Ok(_interval) => {
                                        if hb_client.send_polo().await.is_err() {
                                            warn!("Heartbeat send_polo gagal; menyambungkan ulang com.apple.mobile.heartbeat...");
                                            hb = None;
                                        }
                                    }
                                    Err(e) => {
                                        if !hb_stop.load(Ordering::Relaxed) {
                                            warn!("Heartbeat get_marco terputus ({e}); menyambungkan ulang...");
                                        }
                                        hb = None;
                                        tokio::time::sleep(Duration::from_millis(800)).await;
                                    }
                                }
                            }
                        }
                    });

                    let pf_keepalive = pf.clone();
                    let _ = ready_tx.send(Ok((real_name, major_ios, product_type, native_dims, pf)));

                    // Keep the persistent `"iOSScreenCaptureAssistant"` Lockdown SSL session actively
                    // serviced every 20s so iOS lockdownd never closes it for idle timeout after 2-5 min!
                    let mut last_ld_ping = Instant::now();
                    while !stop_bg.load(Ordering::Acquire) {
                        tokio::select! {
                            _ = stop_notify_bg.notified() => break,
                            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                        }
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        if last_ld_ping.elapsed() >= Duration::from_secs(20) {
                            last_ld_ping = Instant::now();
                            let ok = matches!(
                                tokio::time::timeout(
                                    Duration::from_secs(3),
                                    ld_client.get_value(Some("DeviceName"), None),
                                )
                                .await,
                                Ok(Ok(_))
                            );
                            if !ok && !stop_bg.load(Ordering::Acquire) {
                                warn!("Persistent Lockdown SSL idle timeout; membuka ulang sesi 'iOSScreenCaptureAssistant'...");
                                if let Ok(stream) = open_mux_tcp_stream(
                                    cmd_tx.clone(),
                                    LockdownClient::LOCKDOWND_PORT,
                                )
                                .await
                                {
                                    let mut fresh_ld = LockdownClient::new(idevice::Idevice::new(
                                        Box::new(stream),
                                        "iOSScreenCaptureAssistant",
                                    ));
                                    if matches!(
                                        tokio::time::timeout(
                                            Duration::from_secs(4),
                                            fresh_ld.start_session(&pf_keepalive),
                                        )
                                        .await,
                                        Ok(Ok(_))
                                    ) {
                                        ld_client = fresh_ld;
                                        info!("Persistent Lockdown SSL berhasil disambungkan ulang!");
                                    }
                                }
                            }
                        }
                    }

                    sb_task.abort();
                    hb_task.abort();
                    let _ = tokio::time::timeout(
                        Duration::from_millis(120),
                        ld_client.stop_session(),
                    )
                    .await;
                });
                rt.shutdown_timeout(Duration::from_millis(100));
            })?;

        let sess = Self {
            stop_ld,
            stop_notify,
            orientation,
            join: Some(join),
        };

        loop {
            if outer_stop.load(Ordering::Relaxed) {
                bail!("Sesi dibatalkan");
            }
            match ready_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok((name, m_ios, pt, native_dims, pf))) => {
                    return Ok((sess, name, m_ios, pt, native_dims, pf));
                }
                Ok(Err(e)) => return Err(e),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    bail!("Thread Lockdown berhenti sebelum sesi siap");
                }
            }
        }
    }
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

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(40)));
    }
    !stop.load(Ordering::Acquire)
}

fn bulk_write_qt(
    api: &LibUsb0,
    shared: &SharedUsbDeviceHandle,
    ep_out: u8,
    max_packet_size: u16,
    bytes: &[u8],
) -> Result<()> {
    bulk_write_qt_timeout(api, shared, ep_out, max_packet_size, bytes, 1000)
}

fn bulk_write_qt_timeout(
    api: &LibUsb0,
    shared: &SharedUsbDeviceHandle,
    ep_out: u8,
    max_packet_size: u16,
    bytes: &[u8],
    timeout_ms: c_int,
) -> Result<()> {
    let _lock = shared
        .qt_write_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let h = shared.raw();
    if h.is_null() {
        bail!("USB Dock handle tidak aktif");
    }
    // Normal streaming writes (>= 250ms budget) tolerate transient USB stalls / timeouts via
    // clear_halt + bounded retry; fast teardown writes (<= 150ms) never delay shutdown.
    let max_attempts = if timeout_ms >= 250 { 3 } else { 1 };
    let mut last_rc: c_int = 0;
    for attempt in 0..max_attempts {
        let rc = unsafe {
            (api.usb_bulk_write)(
                h,
                ep_out as c_int,
                bytes.as_ptr(),
                bytes.len() as c_int,
                timeout_ms,
            )
        };
        if rc >= 0 {
            // Replicate DouWan UsbRecorder::write (0x097B04): send ZLP when len % max_packet_size == 0
            let mps = max_packet_size.max(64) as usize;
            if !bytes.is_empty() && bytes.len().is_multiple_of(mps) {
                unsafe {
                    let _ =
                        (api.usb_bulk_write)(h, ep_out as c_int, ptr::null(), 0, timeout_ms.min(250));
                }
            }
            return Ok(());
        }
        last_rc = rc;
        if attempt + 1 < max_attempts {
            warn!(
                "USB Dock bulk_write transient error ({rc}: {}, attempt {}/{max_attempts}); retrying...",
                usb_err(api),
                attempt + 1
            );
            if rc != LIBUSB0_ETIMEDOUT {
                unsafe {
                    let _ = (api.usb_clear_halt)(h, ep_out as c_uint);
                }
            }
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    if last_rc == LIBUSB0_ETIMEDOUT {
        // Stale warm-adopted CFG=5 pipe (e.g. after app force-kill/reopen):
        // force endpoint reset on the next auto-reconnect attempt.
        FORCE_COLD_RESET_EP.store(true, Ordering::Relaxed);
    }
    bail!("USB Dock bulk_write gagal ({last_rc}): {}", usb_err(api));
}

static FORCE_COLD_RESET_EP: AtomicBool = AtomicBool::new(false);

struct UsbDockHandleGuard {
    api: &'static LibUsb0,
    shared_handle: Option<Arc<SharedUsbDeviceHandle>>,
    lockdown_session: Option<PersistentLockdownSession>,
    mux_daemon: Option<EmbeddedUsbMuxDaemon>,
    ep_out: Option<u8>,
    max_packet_size: u16,
    device_audio_clock_ref: u64,
    graceful_closed: bool,
}

impl UsbDockHandleGuard {
    fn orientation_handle(&self) -> Arc<AtomicU8> {
        self.lockdown_session
            .as_ref()
            .map(|s| Arc::clone(&s.orientation))
            .unwrap_or_else(|| Arc::new(AtomicU8::new(0)))
    }
}

impl Drop for UsbDockHandleGuard {
    fn drop(&mut self) {
        // 1. Fallback safety net if session aborted before `perform_graceful_dock_teardown` ran:
        //    Send ASYN HPA0 FIRST, then ASYN HPD0(1) under a strict 150ms write cap so a yanked
        //    or stuck USB pipe never hangs close/disconnect.
        if !self.graceful_closed
            && let (Some(sh), Some(ep_out)) = (&self.shared_handle, self.ep_out)
        {
            let aud_ref = if self.device_audio_clock_ref != 0 {
                self.device_audio_clock_ref
            } else {
                EMPTY_CFTYPE
            };
            let hpa0 = build_asyn_simple(ASYN_HPA0, aud_ref);
            if bulk_write_qt_timeout(self.api, sh, ep_out, self.max_packet_size, &hpa0, 150).is_ok()
            {
                let hpd0 = build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE);
                let _ =
                    bulk_write_qt_timeout(self.api, sh, ep_out, self.max_packet_size, &hpd0, 150);
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        // 2. Stop persistent Lockdown SSL session first, then USBMux thread, then close shared handle
        self.lockdown_session = None;
        self.mux_daemon = None;
        self.shared_handle = None;
    }
}

/// Replicates DouWan `UsbMonitor` + `DeviceHandler::init` + `IRecorder::handleShake` + `UsbRecorder::start`:
/// 1. Resets leftover 6-config Mode 4 (CDC-NCM) back to 4-config Mode 1 if needed.
/// 2. Switches 4-config Mode 1 -> 5-config Mode 2 (`Valeria` `0xFF/0x2A` + `USBMux` `0xFF/0xFE`),
///    invalidating `dev->filename = "xxx\0"` (`0x07D2A7`) so `libusb0.dll` reloads all 5 config descriptors.
/// 3. Opens **one shared `usb_dev_handle*`**, sets `CFG=5` only if not already `5`, claims USBMux,
///    keeps `"iOSScreenCaptureAssistant"` Lockdown SSL open, and arms `0x2A` via `usb_resetep` + `0x40/0x40/0x6400/0x6400`.
#[allow(clippy::type_complexity)]
fn activate_douwan_valeria_session(
    api: &'static LibUsb0,
    target_udid: &str,
    initial_fast_charge: bool,
    event_tx: &Sender<BackendEvent>,
    stop: &AtomicBool,
) -> Result<(
    UsbDockHandleGuard,
    QtInterfaceSpec,
    Option<String>,
    u32,
    String,
    Option<(u32, u32)>,
    PairingFile,
    bool,
)> {
    let mut base_dev = find_target_device(api, target_udid).ok_or_else(|| {
        anyhow!(
            "Perangkat iPhone USB tidak ditemukan lewat libusb-win32. Pastikan kabel USB terpasang dan driver libusb-win32 aktif."
        )
    })?;

    let mut resolved_name: Option<String> = None;
    let mut major_ios: u32 = 0;
    let mut product_type = String::new();

    // Step 0: If iPhone was left in 6-config Mode 4 (CDC-NCM DirectLink), reset to 4-config Mode 1 first
    if base_dev.num_configs == 6 && base_dev.qt_spec.is_none() {
        info!(
            "iPhone berada di Mode 4 (6-config NCM); mengembalikan ke Mode 1 terlebih dahulu sebelum Mode 2 Valeria..."
        );
        unsafe {
            let h = (api.usb_open)(base_dev.dev_ptr as *mut usb_device);
            if !h.is_null() {
                let mut sb = [0u8; 1];
                let mut rc =
                    (api.usb_control_msg)(h, 0xC0, 0x52, 0, 1, sb.as_mut_ptr(), 1, 1000);
                if rc < 0 {
                    rc = (api.usb_control_msg)(h, 0x40, 0x52, 0, 1, ptr::null_mut(), 0, 1000);
                }
                let rrc = (api.usb_reset)(h);
                let _ = (api.usb_close)(h);
                invalidate_libusb_device_cache(base_dev.dev_ptr);
                info!("Reset Mode 4 -> Mode 1: ctrl_rc={rc}, reset_rc={rrc}");
            }
        }
        if !sleep_interruptible(Duration::from_millis(1200), stop) {
            bail!("Sesi dibatalkan");
        }
        let t_reset = Instant::now();
        while t_reset.elapsed() < Duration::from_secs(6) {
            if stop.load(Ordering::Relaxed) {
                bail!("Sesi dibatalkan");
            }
            if let Some(d) = find_target_device(api, target_udid)
                && (d.num_configs == 4 || d.qt_spec.is_some())
            {
                base_dev = d;
                break;
            }
            if !sleep_interruptible(Duration::from_millis(300), stop) {
                bail!("Sesi dibatalkan");
            }
        }
    }

    // Step 1: If iPhone is in 4-config Mode 1 (qt_spec == None), verify Trust first, then switch to 5-config Mode 2
    let entered_from_mode1 = base_dev.qt_spec.is_none();
    let active_dev = if !entered_from_mode1 {
        base_dev
    } else {
        if let (Some(mcfg), Some(mspec)) = (base_dev.mux_config_value, base_dev.mux_spec) {
            let pre_udid = if !base_dev.serial_norm.is_empty() {
                base_dev.serial_norm.clone()
            } else {
                target_udid.to_string()
            };
            let pre_mux =
                EmbeddedUsbMuxDaemon::start_on_config(api, base_dev.dev_ptr, Some(mcfg), mspec, stop)?;
            let (name, m_ios, pf) =
                ensure_lockdown_trusted_session(&pre_mux, &pre_udid, event_tx, stop)?;
            resolved_name = name;
            if m_ios > 0 {
                major_ios = m_ios;
            }
            if let Some(pt) = query_product_type_via_mux(&pre_mux, &pf) {
                product_type = pt;
            }
            drop(pre_mux);
            std::thread::sleep(Duration::from_millis(100));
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
            if let Some(mcfg) = fresh_base.mux_config_value {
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
                // DouWan DeviceHandler::init (0x0820F7) exact control transfer
                rc = (api.usb_control_msg)(h, 0x40, 0x52, 0x00, 0x02, ptr::null_mut(), 0, 1000);
            }
            info!(
                "APPLE_VEND_SPECIFIC_SET_MODE(0x52, 2) => rc={rc}, status={}",
                status_byte[0]
            );
            let _ = (api.usb_close)(h);
            // Force libusb0.dll to discard cached 4-config usb_device on next usb_find_devices()!
            invalidate_libusb_device_cache(fresh_base.dev_ptr);
        }

        if !sleep_interruptible(Duration::from_millis(850), stop) {
            bail!("Sesi dibatalkan");
        }
        let wait_start = Instant::now();
        let mut fallback_reset_sent = false;
        loop {
            if stop.load(Ordering::Relaxed) {
                bail!("Sesi dibatalkan");
            }
            if let Some(dev) = find_target_device(api, target_udid) {
                if dev.qt_spec.is_some() {
                    info!(
                        "iPhone siap dalam Mode 2 Valeria (bNumConfigs={}) dalam {:.2}s",
                        dev.num_configs,
                        wait_start.elapsed().as_secs_f32()
                    );
                    break dev;
                }
                // Fallback if device staged Mode 2 without detaching on its own after 2.6s
                if !fallback_reset_sent && wait_start.elapsed() >= Duration::from_millis(2600) {
                    fallback_reset_sent = true;
                    unsafe {
                        let h2 = (api.usb_open)(dev.dev_ptr as *mut usb_device);
                        if !h2.is_null() {
                            let rc2 = (api.usb_control_msg)(
                                h2,
                                0x40,
                                0x52,
                                0,
                                2,
                                ptr::null_mut(),
                                0,
                                1000,
                            );
                            let rrc2 = (api.usb_reset)(h2);
                            let _ = (api.usb_close)(h2);
                            invalidate_libusb_device_cache(dev.dev_ptr);
                            info!("Fallback 0x40/0x52 + usb_reset => ctrl={rc2}, reset={rrc2}");
                        }
                    }
                    if !sleep_interruptible(Duration::from_millis(900), stop) {
                        bail!("Sesi dibatalkan");
                    }
                    continue;
                }
            }
            if wait_start.elapsed() > Duration::from_secs(9) {
                bail!(
                    "Timeout menunggu iPhone beralih ke mode USB Dock Connector (0x2A). Pastikan layar iPhone tidak terkunci & sudah 'Trust This Computer'."
                );
            }
            if !sleep_interruptible(Duration::from_millis(300), stop) {
                bail!("Sesi dibatalkan");
            }
        }
    };

    let qt = active_dev
        .qt_spec
        .ok_or_else(|| anyhow!("Interface QuickTime/Dock (0x2A) tidak ditemukan"))?;
    let mux_spec = qt
        .mux_iface
        .ok_or_else(|| anyhow!("Interface USBMux (0xFE) tidak ditemukan pada konfigurasi Valeria"))?;

    // Step 2: Open ONE shared usb_dev_handle* (matching DouWan DeviceHandler + UsbRecorder!)
    let mut newly_configured_cfg5 = entered_from_mode1;
    let shared_handle = unsafe {
        let h = (api.usb_open)(active_dev.dev_ptr as *mut usb_device);
        if h.is_null() {
            bail!("Gagal membuka handle USB Valeria: {}", usb_err(api));
        }
        let mut active_cfg: u8 = 0;
        let _ = (api.usb_control_msg)(
            h,
            0x80,
            0x08,
            0,
            0,
            &mut active_cfg as *mut u8,
            1,
            500,
        );
        let force_reset = FORCE_COLD_RESET_EP.swap(false, Ordering::Relaxed);
        // Only call usb_set_configuration(qt.config_value) when not already in CFG=5 (DouWan 0x081BD1),
        // OR when recovering from a stalled warm-adopted pipe (`bulk_write -116` timeout).
        if active_cfg != qt.config_value || force_reset {
            newly_configured_cfg5 = true;
            let cfg_rc = (api.usb_set_configuration)(h, qt.config_value as c_int);
            info!(
                "usb_set_configuration(valeria_cfg={}) => rc={cfg_rc} (prev={active_cfg}, force_reset={force_reset})",
                qt.config_value
            );
            if cfg_rc < 0 {
                let err = usb_err(api);
                let _ = (api.usb_close)(h);
                bail!(
                    "Gagal mengaktifkan USB Configuration {} untuk Dock Connector: {}",
                    qt.config_value,
                    err
                );
            }
        } else {
            info!(
                "USB Configuration {} sudah aktif; mempertahankan pipa tanpa reset ulang",
                qt.config_value
            );
        }

        let claim_mux_rc = (api.usb_claim_interface)(h, mux_spec.interface_number as c_int);
        if claim_mux_rc < 0 {
            let err = usb_err(api);
            let _ = (api.usb_close)(h);
            bail!(
                "Gagal mengklaim interface USBMux #{} pada CFG={}: {}",
                mux_spec.interface_number,
                qt.config_value,
                err
            );
        }
        // Best-effort software claim on interface 2 in libusb0.sys (zero USB bus traffic)
        let claim_qt_rc = (api.usb_claim_interface)(h, qt.interface_number as c_int);
        let claimed_qt_iface = if claim_qt_rc >= 0 {
            Some(qt.interface_number)
        } else {
            None
        };

        Arc::new(SharedUsbDeviceHandle {
            api,
            handle_raw: h as usize,
            claimed_mux_iface: Some(mux_spec.interface_number),
            claimed_qt_iface,
            qt_write_lock: std::sync::Mutex::new(()),
        })
    };

    // Step 3: Start Embedded USBMux + Persistent Lockdown SSL ("iOSScreenCaptureAssistant")
    let effective_udid = if !active_dev.serial_norm.is_empty() {
        &active_dev.serial_norm
    } else {
        target_udid
    };
    let mux_daemon =
        EmbeddedUsbMuxDaemon::start_with_shared_handle(api, Arc::clone(&shared_handle), mux_spec, stop)?;
    let (lockdown_session, ld_name, ld_ios, ld_pt, native_dims, trusted_pf) =
        PersistentLockdownSession::start(&mux_daemon, effective_udid, event_tx, stop)?;
    if ld_name.is_some() {
        resolved_name = ld_name;
    }
    if ld_ios > 0 {
        major_ios = ld_ios;
    }
    if !ld_pt.is_empty() {
        product_type = ld_pt;
    }

    // Step 4: Arm 0x2A endpoints ONLY on a newly activated Mode 2 / CFG=5 transition!
    //         Never blast `usb_resetep` or vendor `0x40/0x40/0x6400/0x6400` upfront when adopting an
    //         already-active warm `CFG=5` pipe on reconnect (prevents USB data-toggle desync; Phase 1
    //         still sends a `+1.2s` wakeup nudge if `0x2A` happens to be idle).
    if newly_configured_cfg5 {
        unsafe {
            let h = shared_handle.raw();
            let rep_in = (api.usb_resetep)(h, qt.ep_in as c_uint);
            let rep_out = (api.usb_resetep)(h, qt.ep_out as c_uint);
            let wake_rc = send_apple_usb_fast_charge_raw(api, h, initial_fast_charge, 1000);
            info!(
                "USB 0x2A cold-armed: cfg={}, qt_iface={} (alt={}), ep_in=0x{:02X} (reset={rep_in}), ep_out=0x{:02X} (reset={rep_out}), fast_charge={initial_fast_charge} (rc={wake_rc})",
                qt.config_value, qt.interface_number, qt.alt_setting, qt.ep_in, qt.ep_out
            );
        }
    } else {
        info!(
            "USB 0x2A warm-adopted pada CFG={} tanpa reset endpoint (ep_in=0x{:02X}, ep_out=0x{:02X})",
            qt.config_value, qt.ep_in, qt.ep_out
        );
    }

    let guard = UsbDockHandleGuard {
        api,
        shared_handle: Some(shared_handle),
        lockdown_session: Some(lockdown_session),
        mux_daemon: Some(mux_daemon),
        ep_out: Some(qt.ep_out),
        max_packet_size: qt.max_packet_size,
        device_audio_clock_ref: 0,
        graceful_closed: false,
    };

    Ok((
        guard,
        qt,
        resolved_name,
        major_ios,
        product_type,
        native_dims,
        trusted_pf,
        newly_configured_cfg5,
    ))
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
                model: format!("{} • USB Dock Connector", d.product_name),
                ios_version: "Siap".to_string(),
                transport: ConnectionTransport::Usb,
                paired: true,
                needs_driver_install: false,
                usb_pid: Some(d.pid),
                usb_vid: Some(0x05AC),
            }
        })
        .collect()
}

/// Mirrors Apple's `APSIsAPValeriaScreenSender()` (`MediaToolbox` / `AirPlaySender`):
/// - Legacy 2013–2016 hardware (`iPhone6,*..8,*`, `iPad4,*..6,*`, `iPod7,*..9,1`, or `iOS <= 15`)
///   streams over USB Configuration #5 `0xFF/0x2A` bulk (`"Valeria": false` = `"Dock Connector"`).
/// - Modern hardware (`iPhone 7/8/X..16+` on `iOS 16–27+`) uses `APValeria` AirPlay v2 over
///   USB Configuration #6 CDC-NCM DirectLink (`en2`, `192.168.252.1:7000`) at native Retina 60fps.
#[cfg(test)]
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
            std::net::TcpListener::bind(("127.0.0.1", crate::airplay::AIRPLAY_RTSP_PORT)).is_ok();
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

/// Runs a Pure USB **Dock Connector** (`0xFF/0x2A`, `"Valeria": false`) mirroring session:
/// - Real clock & real battery (no `9:41` override),
/// - Device-native Retina resolution negotiation (auto-queried per plugged-in iPhone/iPad),
/// - Lossless 48 kHz stereo LPCM audio (`EAT!`) + zero-cap 60/120fps low-latency decoder pipeline.
#[allow(clippy::too_many_arguments)]
struct UsbPowerKeepAwakeGuard;

impl UsbPowerKeepAwakeGuard {
    fn acquire() -> Self {
        #[cfg(windows)]
        unsafe {
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
            const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            let _ = SetThreadExecutionState(
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
            );
        }
        Self
    }
}

impl Drop for UsbPowerKeepAwakeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            const ES_CONTINUOUS: u32 = 0x8000_0000;
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_usb_dock_session(
    udid: String,
    device_name: String,
    auto_trim_bars: bool,
    fast_charge: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    input_rx: Receiver<InputCommand>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }

    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Menyambungkan Dock Connector ke {device_name}..."
    )));
    DOCK_SESSION_ACTIVE.store(true, Ordering::Relaxed);
    struct ActiveFlagReset;
    impl Drop for ActiveFlagReset {
        fn drop(&mut self) {
            DOCK_SESSION_ACTIVE.store(false, Ordering::Relaxed);
        }
    }
    let _active_guard = ActiveFlagReset;
    let _power_guard = UsbPowerKeepAwakeGuard::acquire();

    let api = match libusb0() {
        Ok(a) if find_target_device(a, &udid).is_some() => a,
        _ => {
            info!(
                "Perangkat tidak terikat ke libusb0.sys; menjalankan fallback Apple usbmuxd + AirPlay v2..."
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

    let base_dev = find_target_device(api, &udid)
        .ok_or_else(|| anyhow!("Perangkat Apple USB tidak ditemukan lewat libusb-win32"))?;
    let mut eff_udid = if !base_dev.serial_norm.is_empty() {
        base_dev.serial_norm.clone()
    } else {
        udid.clone()
    };
    let mut resolved_name = device_name.clone();

    let (
        mut guard,
        qt,
        real_name,
        major_ios,
        mut product_type,
        native_dims,
        pf_active,
        newly_configured_cfg5,
    ) = activate_douwan_valeria_session(api, &eff_udid, fast_charge, &event_tx, &stop)?;
    if let Some(n) = real_name
        && !n.trim().is_empty()
    {
        resolved_name = n;
    }
    let trusted_pf: Option<PairingFile> = Some(pf_active);

    frames.set_control_status(false, "Dock Connector Murni (Native + Lossless Audio)");
    let res_hint = native_dims
        .or_else(|| native_resolution_for_product_type(&product_type))
        .map(|(s, l)| format!("{s}×{l}"))
        .unwrap_or_else(|| "Native".to_string());
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Menghubungkan Dock Connector ({res_hint}) ke {resolved_name}..."
    )));

    let valeria_res = run_dock_protocol_loop(
        api,
        &mut guard,
        qt,
        &resolved_name,
        &product_type,
        major_ios,
        native_dims,
        auto_trim_bars,
        fast_charge,
        newly_configured_cfg5,
        &event_tx,
        &frames,
        &audio,
        &input_rx,
        &stop,
    );
    drop(guard);

    match valeria_res {
        Err(err)
            if err.downcast_ref::<DockPingTimeout>().is_some()
                && !stop.load(Ordering::Relaxed) =>
        {
            warn!(
                "Interface USB 0x2A tidak merespons pada {product_type} (iOS {major_ios}); beralih ke fallback USB DirectLink (CFG=6 en2) AirPlay v2!"
            );
        }
        other => {
            audio.flush();
            frames.set_audio_active(false);
            return other;
        }
    }

    // Step 2: Fallback `APValeria` USB Configuration #6 CDC-NCM DirectLink (`en2`) + PlayFair v3 AirPlay v2 Receiver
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
            std::net::TcpListener::bind(("127.0.0.1", crate::airplay::AIRPLAY_RTSP_PORT)).is_ok();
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
            "Pilih 'ScreenX' di Screen Mirroring iPhone ({resolved_name} • {max_dim}p 60fps via USB DirectLink)..."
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

struct DockProtocolState {
    hpd1_tiers: Vec<Hpd1Profile>,
    hpd1_tier_idx: usize,
    tier_retry_at: Option<Instant>,
    product_type: String,
    orientation_atomic: Arc<AtomicU8>,
    last_applied_ori: u8,
    stevenote_active: bool,
    matte_cfg: Arc<DockMatteConfig>,
    handshake_seen: bool,
    connected_emitted: bool,
    ping_sent: bool,
    last_ping_sent_at: Option<Instant>,
    last_any_rx: Instant,
    last_video_rx: Instant,
    hpd1_sent: bool,
    proactive_ping_at: Option<Instant>,
    pending_hpd1_at: Option<Instant>,
    fallback_hpd1_at: Option<Instant>,
    pending_hpa1: Option<(Instant, u64)>,
    cvrp_active: bool,
    active_video_ref: u64,
    host_clock: CmClock,
    local_audio_clock: CmClock,
    device_audio_clock_ref: u64,
    need_msg: Option<[u8; 20]>,
    stopping: bool,
    rels_count: u8,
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
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_tiers(
            true,
            None,
            "",
            Arc::new(AtomicU8::new(0)),
            vec![Hpd1Profile {
                width: 1920.0,
                height: 1200.0,
                stevenote_444: false,
                prefer_hevc_444: false,
            }],
        )
    }

    fn new_with_options(
        auto_trim_bars: bool,
        native_dims: Option<(u32, u32)>,
        product_type: &str,
        major_ios: u32,
        prefer_hevc_444: bool,
        orientation_atomic: Arc<AtomicU8>,
    ) -> Self {
        let hpd1_tiers = native_hpd1_tiers(native_dims, product_type, major_ios, prefer_hevc_444);
        Self::new_with_tiers(
            auto_trim_bars,
            native_dims,
            product_type,
            orientation_atomic,
            hpd1_tiers,
        )
    }

    fn new_with_tiers(
        auto_trim_bars: bool,
        native_dims: Option<(u32, u32)>,
        product_type: &str,
        orientation_atomic: Arc<AtomicU8>,
        hpd1_tiers: Vec<Hpd1Profile>,
    ) -> Self {
        let stevenote_active = hpd1_tiers.first().is_some_and(|p| p.stevenote_444);
        Self {
            hpd1_tiers,
            hpd1_tier_idx: 0,
            tier_retry_at: None,
            product_type: product_type.to_string(),
            orientation_atomic,
            last_applied_ori: 0,
            stevenote_active,
            matte_cfg: DockMatteConfig::with_native_dims(auto_trim_bars, native_dims, product_type),
            handshake_seen: false,
            connected_emitted: false,
            ping_sent: false,
            last_ping_sent_at: None,
            last_any_rx: Instant::now(),
            last_video_rx: Instant::now(),
            hpd1_sent: false,
            proactive_ping_at: None,
            pending_hpd1_at: None,
            fallback_hpd1_at: None,
            pending_hpa1: None,
            cvrp_active: false,
            active_video_ref: 0,
            host_clock: CmClock::new(),
            local_audio_clock: CmClock::new(),
            device_audio_clock_ref: 0,
            need_msg: None,
            stopping: false,
            rels_count: 0,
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

    fn current_hpd1_profile(&self) -> Hpd1Profile {
        self.hpd1_tiers
            .get(self.hpd1_tier_idx)
            .copied()
            .unwrap_or(Hpd1Profile {
                width: 1920.0,
                height: 1200.0,
                stevenote_444: false,
                prefer_hevc_444: false,
            })
    }

    /// Syncs live SpringBoard hardware orientation into `FrameStore` whenever Apple's Native
    /// Presentation (`Stevenote` High 4:4:4) raw-panel stream is active.
    fn sync_stevenote_orientation(&mut self, frames: &Arc<FrameStore>, force: bool) {
        if !self.stevenote_active {
            return;
        }
        let raw_ori = self.orientation_atomic.load(Ordering::Relaxed);
        if raw_ori == 0 || (!force && raw_ori == self.last_applied_ori) {
            return;
        }
        let (_, enc_w, enc_h) = self.current_video_dims;
        if let Some(rot) =
            springboard_orientation_to_rotation(raw_ori, &self.product_type, enc_w, enc_h)
        {
            self.last_applied_ori = raw_ori;
            frames.report_cvo_rotation(rot);
        }
    }

    fn set_auto_trim_bars(&mut self, enabled: bool) {
        self.matte_cfg.set_enabled(enabled);
    }

    fn arm_startup_timers(&mut self, now: Instant) {
        // Send +100ms proactive PING if iOS has not sent PING first.
        // Never send HPD1 blindly before SYNC_CWPA; HPD1 is emitted deterministically as packet #1
        // upon receiving SYNC_CWPA so cold Session 1 locks into the full 30+ Mbps Stevenote tier!
        self.proactive_ping_at = Some(now + Duration::from_millis(100));
        self.fallback_hpd1_at = None;
    }

    fn begin_graceful_teardown(
        &mut self,
        write_pkt: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.stopping = true;
        self.need_msg = None;
        self.pending_hpa1 = None;
        self.pending_hpd1_at = None;
        self.fallback_hpd1_at = None;
        self.tier_retry_at = None;

        // 1. Unplug Dock audio FIRST (HPA0), then unplug Dock display SECOND (HPD0),
        //    so iOS triggers SYNC_STOP + 2x ASYN_RELS cleanly!
        let aud_ref = if self.device_audio_clock_ref != 0 {
            self.device_audio_clock_ref
        } else {
            EMPTY_CFTYPE
        };
        let hpa0 = build_asyn_simple(ASYN_HPA0, aud_ref);
        write_pkt(&hpa0)?;
        let hpd0 = build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE);
        write_pkt(&hpd0)?;
        Ok(())
    }

    fn finish_graceful_teardown(
        &mut self,
        write_pkt: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        // Final HPD0(1) after draining SYNC_STOP + 2x ASYN_RELS guarantees iOS closes the clock session!
        let hpd0 = build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE);
        write_pkt(&hpd0)?;
        Ok(())
    }

    fn flush_due_timers(
        &mut self,
        now: Instant,
        write_pkt: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if self.stopping {
            return Ok(());
        }

        if !self.ping_sent
            && let Some(deadline) = self.proactive_ping_at
            && now >= deadline
        {
            self.proactive_ping_at = None;
            self.ping_sent = true;
            self.last_ping_sent_at = Some(now);
            let ping = build_ping_packet();
            write_pkt(&ping)?;
            info!("Proactive PING (16B, +100ms) terkirim ke perangkat Apple");
        }

        if let Some((deadline, clk_ref)) = self.pending_hpa1
            && now >= deadline
        {
            self.pending_hpa1 = None;
            let hpa1 = build_hpa1_packet(clk_ref);
            write_pkt(&hpa1)?;
            info!("ASYN HPA1 (337B -> Dock Connector 48kHz LPCM) terkirim!");
        }

        // Automatic HPD1 fallback if iOS did not accept Native Stevenote 4:4:4 tier within 1.8s
        if self.hpd1_sent
            && !self.cvrp_active
            && let Some(retry_at) = self.tier_retry_at
            && now >= retry_at
        {
            self.tier_retry_at = None;
            if self.hpd1_tier_idx + 1 < self.hpd1_tiers.len() {
                let prev = self.current_hpd1_profile();
                self.hpd1_tier_idx += 1;
                let next = self.current_hpd1_profile();
                self.stevenote_active = next.stevenote_444;
                warn!(
                    "iOS belum merespons HPD1 {:.0}x{:.0} (stevenote={}); mencoba tier fallback {:.0}x{:.0} (stevenote={})...",
                    prev.width, prev.height, prev.stevenote_444, next.width, next.height, next.stevenote_444
                );
                let hpd0 = build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE);
                write_pkt(&hpd0)?;
                self.hpd1_sent = false;
                self.pending_hpd1_at = Some(now + Duration::from_millis(25));
            }
        }

        if !self.hpd1_sent {
            let due_afmt = self.pending_hpd1_at.is_some_and(|t| now >= t);
            let due_fallback = self.fallback_hpd1_at.is_some_and(|t| now >= t);
            if due_afmt || due_fallback {
                self.pending_hpd1_at = None;
                self.fallback_hpd1_at = None;
                self.hpd1_sent = true;
                let prof = self.current_hpd1_profile();
                self.stevenote_active = prof.stevenote_444;
                let hpd1 = build_hpd1_for_profile(prof);
                write_pkt(&hpd1)?;
                if self.hpd1_tier_idx + 1 < self.hpd1_tiers.len() {
                    self.tier_retry_at = Some(now + Duration::from_millis(1800));
                }
                info!(
                    "Pure Dock Connector ASYN HPD1 ({}B, Valeria=false, Stevenote444={}, HEVC444={}, DisplaySize={:.0}x{:.0}, tier={}) terkirim!",
                    hpd1.len(),
                    prof.stevenote_444,
                    prof.prefer_hevc_444,
                    prof.width,
                    prof.height,
                    self.hpd1_tier_idx
                );
            }
        }
        Ok(())
    }

    fn emit_connected_if_needed(&mut self, device_name: &str, event_tx: &Sender<BackendEvent>) {
        if !self.connected_emitted {
            self.connected_emitted = true;
            let _ = event_tx.send(BackendEvent::Connected {
                device_name: device_name.to_string(),
                transport: ConnectionTransport::Usb,
            });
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

#[allow(clippy::too_many_arguments)]
fn handle_dock_frame(
    data: &[u8],
    device_name: &str,
    event_tx: &Sender<BackendEvent>,
    st: &mut DockProtocolState,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
    write_pkt: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if data.len() < 4 {
        return Ok(());
    }
    let top_magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if matches!(top_magic, MAGIC_PING | MAGIC_SYNC | MAGIC_ASYN) {
        st.handshake_seen = true;
        st.last_any_rx = Instant::now();
    }

    match top_magic {
        MAGIC_PING => {
            // Replicate DouWan IRecorder::onPing (0x093A6A -> 0x094DC0) & WiredCast QuickTimeSession:
            // Deduplicate only within 1.5s of our initial +100ms proactive PING, and ALWAYS reply to
            // any subsequent keepalive PING sent by iOS later in a long session!
            let recently_replied = st
                .last_ping_sent_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
            if !st.ping_sent || !recently_replied {
                st.ping_sent = true;
                st.proactive_ping_at = None;
                st.last_ping_sent_at = Some(Instant::now());
                let ping = build_ping_packet();
                write_pkt(&ping)?;
                info!("PING diterima dari iPhone (0x2A) -> membalas PING (16B)");
            } else {
                debug!("PING diterima dari iPhone (0x2A) — PING host baru saja terkirim");
            }
        }
        MAGIC_SYNC => {
            if data.len() < 24 {
                return Ok(());
            }
            let clock_ref = u64::from_le_bytes([
                data[4], data[5], data[6], data[7], data[8], data[9], data[10], data[11],
            ]);
            let sub_magic = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
            let corr_id = u64::from_le_bytes([
                data[16], data[17], data[18], data[19], data[20], data[21], data[22], data[23],
            ]);
            let rem = &data[24..];

            match sub_magic {
                SYNC_OG => {
                    let reply = build_og_reply(corr_id);
                    write_pkt(&reply)?;
                }
                SYNC_CWPA => {
                    let dev_clock_ref = if rem.len() >= 8 {
                        u64::from_le_bytes([
                            rem[0], rem[1], rem[2], rem[3], rem[4], rem[5], rem[6], rem[7],
                        ])
                    } else {
                        clock_ref
                    };
                    st.device_audio_clock_ref = dev_clock_ref;
                    st.local_audio_clock = CmClock::new();
                    let local_audio_ref = dev_clock_ref.wrapping_add(0x1000);

                    // CRITICAL FIX FOR COLD SESSION 1 HIGH BITRATE (~30-45 Mbps):
                    // Emit Pure Dock Connector ASYN HPD1 (`Stevenote: true`, `Valeria: false`, `4096x4096`)
                    // IMMEDIATELY as packet #1 on SYNC_CWPA — BEFORE RPLY(cwpa) and ASYN HPA1!
                    // Attaching the Stevenote display before CEPM/CPRP/AFMT prevents iOS FigScreenCapture
                    // from latching a cold low-bitrate (~2-4 Mbps) budget on Session 1!
                    if !st.hpd1_sent {
                        st.hpd1_sent = true;
                        st.pending_hpd1_at = None;
                        st.fallback_hpd1_at = None;
                        let prof = st.current_hpd1_profile();
                        st.stevenote_active = prof.stevenote_444;
                        let hpd1 = build_hpd1_for_profile(prof);
                        write_pkt(&hpd1)?;
                        if st.hpd1_tier_idx + 1 < st.hpd1_tiers.len() {
                            st.tier_retry_at = Some(Instant::now() + Duration::from_millis(4500));
                        }
                        info!(
                            "Pure Dock Connector ASYN HPD1 ({}B, Valeria=false, Stevenote444={}, HEVC444={}, DisplaySize={:.0}x{:.0}) terkirim langsung pada SYNC cwpa!",
                            hpd1.len(),
                            prof.stevenote_444,
                            prof.prefer_hevc_444,
                            prof.width,
                            prof.height
                        );
                    }

                    let reply = build_clock_ref_reply(corr_id, local_audio_ref);
                    write_pkt(&reply)?;

                    let hpa1 = build_hpa1_packet(dev_clock_ref);
                    st.pending_hpa1 = None;
                    write_pkt(&hpa1)?;
                    info!(
                        "SYNC cwpa diterima (dev_audio_ref=0x{dev_clock_ref:016X}) -> HPD1 + RPLY(28B) + HPA1(337B)"
                    );
                }
                SYNC_AFMT => {
                    if rem.len() >= 36 {
                        let rate_f = f64::from_bits(u64::from_le_bytes(
                            rem[0..8].try_into().unwrap_or([0; 8]),
                        ));
                        let flags = u32::from_le_bytes(rem[12..16].try_into().unwrap_or([0; 4]));
                        let ch = u32::from_le_bytes(rem[28..32].try_into().unwrap_or([0; 4]));
                        let bits = u32::from_le_bytes(rem[32..36].try_into().unwrap_or([0; 4]));
                        if (8_000.0..=192_000.0).contains(&rate_f) {
                            st.audio_fmt = ParsedAudioFormat {
                                sample_rate: rate_f.round() as u32,
                                format_flags: flags,
                                channels: ch.clamp(1, 8),
                                bits_per_channel: bits,
                            };
                        }
                    }
                    if !st.hpd1_sent {
                        st.hpd1_sent = true;
                        st.pending_hpd1_at = None;
                        st.fallback_hpd1_at = None;
                        let prof = st.current_hpd1_profile();
                        st.stevenote_active = prof.stevenote_444;
                        let hpd1 = build_hpd1_for_profile(prof);
                        write_pkt(&hpd1)?;
                    }
                    let reply = build_afmt_reply(corr_id);
                    write_pkt(&reply)?;
                    info!("SYNC afmt diterima -> RPLY(266B)");
                }
                SYNC_CVRP => {
                    let dev_video_ref = if rem.len() >= 8 {
                        u64::from_le_bytes([
                            rem[0], rem[1], rem[2], rem[3], rem[4], rem[5], rem[6], rem[7],
                        ])
                    } else {
                        clock_ref
                    };
                    // Accept primary video resource; reject secondary DisallowMultiplePlayResources with -12910 (0xFFFFCD92).
                    // Never re-send duplicate HPA1 here so audio never interrupts video IDR rate-control startup!
                    if !st.cvrp_active || st.active_video_ref == dev_video_ref {
                        st.cvrp_active = true;
                        st.tier_retry_at = None;
                        st.active_video_ref = dev_video_ref;
                        let local_video_ref = dev_video_ref.wrapping_add(0x1000AF);

                        // Send 28B RPLY FIRST so iOS completes SYNC cvrp before receiving ASYN NEED!
                        let reply = build_clock_ref_reply(corr_id, local_video_ref);
                        write_pkt(&reply)?;

                        if !st.stopping {
                            let need = build_asyn_simple(ASYN_NEED, dev_video_ref);
                            st.need_msg = Some(need);
                            write_pkt(&need)?;
                        }

                        st.emit_connected_if_needed(device_name, event_tx);
                        info!(
                            "SYNC cvrp diterima (dev_video_ref=0x{dev_video_ref:016X}) -> RPLY(28B) + ASYN NEED(20B) aktif!"
                        );
                    } else {
                        let busy = build_cvrp_busy_reply(corr_id);
                        write_pkt(&busy)?;
                        info!(
                            "Secondary SYNC cvrp (0x{dev_video_ref:016X}) ditolak bersih dengan 0xFFFFCD92"
                        );
                    }
                }
                SYNC_CLOK => {
                    st.host_clock = CmClock::new();
                    let local_clk_ref = clock_ref.wrapping_add(0x10000);
                    let reply = build_clock_ref_reply(corr_id, local_clk_ref);
                    write_pkt(&reply)?;
                }
                SYNC_TIME => {
                    let reply = build_time_reply(corr_id, st.host_clock.now());
                    write_pkt(&reply)?;
                }
                SYNC_SKEW => {
                    let reply = build_skew_reply(corr_id, st.compute_skew());
                    write_pkt(&reply)?;
                }
                SYNC_STOP => {
                    st.first_audio_pts = None;
                    st.last_audio_pts = None;
                    let reply = build_stop_reply(corr_id);
                    write_pkt(&reply)?;
                }
                SYNC_STAT => {
                    let reply = build_stat_reply(corr_id);
                    write_pkt(&reply)?;
                }
                SYNC_CEPM | SYNC_MPEC_ALT => {
                    let reply = build_cepm_reply(corr_id);
                    write_pkt(&reply)?;
                }
                SYNC_CPRP => {
                    let reply = build_cprp_reply(corr_id);
                    write_pkt(&reply)?;
                }
                other => {
                    debug!("Mengabaikan SYNC tidak dikenal: 0x{other:08X} -> membalas OG 24B");
                    let reply = build_og_reply(corr_id);
                    write_pkt(&reply)?;
                }
            }
        }
        MAGIC_ASYN => {
            if data.len() < 16 {
                return Ok(());
            }
            let async_ref = u64::from_le_bytes([
                data[4], data[5], data[6], data[7], data[8], data[9], data[10], data[11],
            ]);
            let sub_magic = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
            match sub_magic {
                ASYN_FEED => {
                    if st.stopping {
                        return Ok(());
                    }
                    st.last_video_rx = Instant::now();
                    // CRITICAL: Always emit ASYN_NEED unconditionally and immediately (<0.02ms) on every
                    // ASYN_FEED (matching QuickTimeSession & DouWan IRecorder::onAsync). Deferring ASYN_NEED
                    // by even >=16.67ms triggers iOS FigScreenCapture `ConsumedAtLeast16msLate` ->
                    // `QualityOfServiceDegraded`, causing sudden sticky bitrate drops during heavy motion!
                    if let Some(need) = st.need_msg
                        && let Err(e) = write_pkt(&need)
                    {
                        warn!("Gagal mengirim ASYN_NEED pada ASYN_FEED: {e}");
                    }
                    st.emit_connected_if_needed(device_name, event_tx);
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
                            if vf.sps_profile_idc == 244 {
                                st.stevenote_active = true;
                            }
                            if new_dims != st.current_video_dims && vf.width > 0 && vf.height > 0 {
                                info!(
                                    "Format video Dock Connector: {}x{} (codec=0x{:08X}, profile_idc={}, stevenote={})",
                                    vf.width,
                                    vf.height,
                                    vf.codec,
                                    vf.sps_profile_idc,
                                    st.stevenote_active
                                );
                                st.current_video_dims = new_dims;
                                if st.stevenote_active {
                                    // Native Stevenote streams output raw physical panel pixels -> apply live SpringBoard orientation!
                                    st.sync_stevenote_orientation(frames, true);
                                } else {
                                    // Legacy non-Stevenote fallback pre-rotates frames in hardware -> keep UI quad at 0°
                                    frames.report_cvo_rotation(Rotation::Deg0);
                                }

                                let is_h264 = vf.codec != CODEC_HVC1 && vf.codec != CODEC_HEV1;
                                let is_444 = vf.sps_profile_idc == 244 || st.stevenote_active;
                                st.video_sink = Some(DockVideoSink::new(
                                    frames,
                                    "USB Dock Connector",
                                    is_h264,
                                    is_444,
                                    Arc::clone(&st.matte_cfg),
                                )?);
                                emit_params_now = true;
                            }
                        }

                        if st.video_sink.is_none() {
                            st.video_sink = Some(DockVideoSink::new(
                                frames,
                                "USB Dock Connector",
                                true,
                                st.stevenote_active,
                                Arc::clone(&st.matte_cfg),
                            )?);
                            emit_params_now = true;
                        }

                        if let Some(raw_nalus) = sbuf.sample_data {
                            let is_hevc = st.current_video_dims.0 == CODEC_HVC1
                                || st.current_video_dims.0 == CODEC_HEV1;
                            // Only prepend `fdsc` parameter sets on initial decoder configuration (`emit_params_now`)!
                            // Re-prepending older `fdsc` SPS/PPS onto subsequent IDRs overwrites newer in-band
                            // PPS updates across in-flight frame-threaded workers and causes periodic GOP glitches.
                            let (mut annex_b, has_idr) =
                                if emit_params_now && !st.cached_param_sets.is_empty() {
                                    let (body, idr) = length_prefixed_to_annex_b_with_idr(
                                        raw_nalus,
                                        st.nal_len_size,
                                        &[],
                                        is_hevc,
                                    );
                                    let mut v = Vec::with_capacity(
                                        st.cached_param_sets.len() + body.len(),
                                    );
                                    v.extend_from_slice(&st.cached_param_sets);
                                    v.extend_from_slice(&body);
                                    (v, idr)
                                } else {
                                    length_prefixed_to_annex_b_with_idr(
                                        raw_nalus,
                                        st.nal_len_size,
                                        &[],
                                        is_hevc,
                                    )
                                };
                            let is_keyframe = emit_params_now || has_idr;

                            if !annex_b.is_empty() {
                                frames.replay_buffer().push_video_au(
                                    &annex_b,
                                    is_keyframe,
                                    is_hevc,
                                    &st.cached_param_sets,
                                );
                                if let Some(sink) = st.video_sink.as_mut() {
                                    sink.push(
                                        std::mem::take(&mut annex_b),
                                        is_keyframe,
                                        &st.cached_param_sets,
                                        frames,
                                        "USB Dock Connector",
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
                ASYN_RELS => {
                    st.rels_count = st.rels_count.saturating_add(1);
                    if st.cvrp_active && (async_ref == st.active_video_ref || async_ref == 0) {
                        info!(
                            "ASYN rels diterima (count={}) -> merilis resource video CVRP aktif",
                            st.rels_count
                        );
                        st.cvrp_active = false;
                        st.active_video_ref = 0;
                        st.need_msg = None;
                    }
                }
                ASYN_SPRP | ASYN_SRAT | ASYN_TBAS | ASYN_TJMP | ASYN_TSMU | ASYN_UCLK
                | ASYN_BGNM | ASYN_ENDM | ASYN_AVPT | ASYN_IOUT => {}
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

#[inline]
fn is_known_asyn_submagic(sub: u32) -> bool {
    matches!(
        sub,
        ASYN_FEED
            | ASYN_EAT
            | ASYN_NEED
            | ASYN_HPD1
            | ASYN_HPA1
            | ASYN_HPD0
            | ASYN_HPA0
            | ASYN_SPRP
            | ASYN_SRAT
            | ASYN_TBAS
            | ASYN_TJMP
            | ASYN_RELS
            | ASYN_TSMU
            | ASYN_UCLK
            | ASYN_BGNM
            | ASYN_ENDM
            | ASYN_AVPT
            | ASYN_IOUT
    )
}

#[inline]
fn is_valid_dock_packet_header(buf: &[u8]) -> bool {
    if buf.len() < 8 {
        return false;
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let magic = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    match magic {
        MAGIC_PING => len == 16,
        MAGIC_RPLY => (16..=64 * 1024).contains(&len),
        MAGIC_SYNC => {
            if !(24..=256 * 1024).contains(&len) {
                return false;
            }
            if buf.len() >= 20 {
                buf[16..20]
                    .iter()
                    .all(|&b| b.is_ascii_graphic() || b == b' ')
            } else {
                true
            }
        }
        MAGIC_ASYN => {
            if !(20..=8 * 1024 * 1024).contains(&len) {
                return false;
            }
            if buf.len() >= 20 {
                let sub = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
                is_known_asyn_submagic(sub)
                    || buf[16..20]
                        .iter()
                        .all(|&b| b.is_ascii_graphic() || b == b' ')
            } else {
                true
            }
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_framed_packets(
    rx_buf: &mut Vec<u8>,
    rx_pos: &mut usize,
    device_name: &str,
    event_tx: &Sender<BackendEvent>,
    st: &mut DockProtocolState,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
    write_pkt: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut resynced_in_batch = false;
    loop {
        let avail = rx_buf.len().saturating_sub(*rx_pos);
        if avail < 8 {
            break;
        }
        let slice = &rx_buf[*rx_pos..];
        let pkt_len = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize;
        if !is_valid_dock_packet_header(slice) {
            // Immediate 0ms magic+length resync (never wait for bogus MBs or starve ASYN_NEED credit!)
            let bad_magic = u32::from_le_bytes([slice[4], slice[5], slice[6], slice[7]]);
            warn!(
                "Header paket Dock USB tidak valid (len={pkt_len}, magic=0x{bad_magic:08X}), melakukan resync..."
            );
            resynced_in_batch = true;
            if let Some(rel) = find_next_packet_header(&slice[1..]) {
                *rx_pos += 1 + rel;
                continue;
            } else {
                // Keep last 19 bytes in case a valid header spans the next URB boundary
                let keep = avail.min(19);
                let skip = avail - keep;
                *rx_pos += skip;
                break;
            }
        }
        if avail < pkt_len {
            // Hard cap against corrupt USB stream noise causing unbounded rx_buf growth
            if avail > 12 * 1024 * 1024 {
                warn!("rx_buf melebihi batas 12 MB saat menunggu paket ({pkt_len}B); mereset buffer");
                rx_buf.clear();
                *rx_pos = 0;
                resynced_in_batch = true;
            }
            break;
        }
        let start = *rx_pos + 4;
        let end = *rx_pos + pkt_len;
        *rx_pos = end;
        handle_dock_frame(
            &rx_buf[start..end],
            device_name,
            event_tx,
            st,
            frames,
            audio,
            write_pkt,
        )?;
    }

    // If a transient USB slip skipped an ASYN_FEED frame, immediately replenish ASYN_NEED credit
    // so iOS FigScreenCapture never stalls or degrades video QoS bitrate.
    if resynced_in_batch
        && st.cvrp_active
        && !st.stopping
        && let Some(need) = st.need_msg
    {
        let _ = write_pkt(&need);
    }

    if *rx_pos > 0 && (*rx_pos >= rx_buf.len() || *rx_pos >= 512 * 1024) {
        rx_buf.drain(..*rx_pos);
        *rx_pos = 0;
        if rx_buf.is_empty() && rx_buf.capacity() > 1024 * 1024 {
            rx_buf.shrink_to(512 * 1024);
        }
    }
    Ok(())
}

fn find_next_packet_header(buf: &[u8]) -> Option<usize> {
    if buf.len() < 16 {
        return None;
    }
    for i in 0..=(buf.len() - 16) {
        let rem = &buf[i..];
        let magic = u32::from_le_bytes([rem[4], rem[5], rem[6], rem[7]]);
        if magic == MAGIC_PING {
            if is_valid_dock_packet_header(rem) {
                return Some(i);
            }
        } else if rem.len() >= 20 && is_valid_dock_packet_header(rem) {
            return Some(i);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn perform_graceful_dock_teardown(
    api: &'static LibUsb0,
    shared: &Arc<SharedUsbDeviceHandle>,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
    device_name: &str,
    event_tx: &Sender<BackendEvent>,
    st: &mut DockProtocolState,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
    rx_buf: &mut Vec<u8>,
    rx_pos: &mut usize,
) {
    if !st.handshake_seen || guard.graceful_closed {
        return;
    }

    // Strict bounded teardown: never hang app close / disconnect for seconds on a stuck USB pipe!
    const TEARDOWN_WRITE_TIMEOUT_MS: c_int = 150;
    const TEARDOWN_TOTAL_BUDGET_MS: u64 = 400;
    let deadline = Instant::now() + Duration::from_millis(TEARDOWN_TOTAL_BUDGET_MS);

    let h_raw = shared.raw();
    if h_raw.is_null() {
        guard.graceful_closed = true;
        return;
    }
    {
        let mut write_fn = |pkt: &[u8]| {
            bulk_write_qt_timeout(
                api,
                shared,
                qt.ep_out,
                qt.max_packet_size,
                pkt,
                TEARDOWN_WRITE_TIMEOUT_MS,
            )
        };
        if st.begin_graceful_teardown(&mut write_fn).is_err() {
            // Cable yanked or endpoint already dead -> skip drain and mark closed so Drop won't retry
            guard.graceful_closed = true;
            return;
        }
    }

    let mut drain_buf = vec![0u8; 64 * 1024];
    while st.rels_count < 2 && Instant::now() < deadline {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(10, 50) as c_int;
        let n = unsafe {
            (api.usb_bulk_read)(
                h_raw,
                qt.ep_in as c_int,
                drain_buf.as_mut_ptr(),
                drain_buf.len() as c_int,
                rem_ms,
            )
        };
        if n > 0 {
            rx_buf.extend_from_slice(&drain_buf[..n as usize]);
            let mut write_fn = |pkt: &[u8]| {
                bulk_write_qt_timeout(
                    api,
                    shared,
                    qt.ep_out,
                    qt.max_packet_size,
                    pkt,
                    TEARDOWN_WRITE_TIMEOUT_MS,
                )
            };
            let _ = drain_framed_packets(
                rx_buf,
                rx_pos,
                device_name,
                event_tx,
                st,
                frames,
                audio,
                &mut write_fn,
            );
        } else if n < 0 && n != LIBUSB0_ETIMEDOUT {
            break;
        }
    }

    if Instant::now() < deadline {
        let mut write_fn = |pkt: &[u8]| {
            bulk_write_qt_timeout(
                api,
                shared,
                qt.ep_out,
                qt.max_packet_size,
                pkt,
                TEARDOWN_WRITE_TIMEOUT_MS,
            )
        };
        let _ = st.finish_graceful_teardown(&mut write_fn);
    }
    guard.graceful_closed = true;
    info!(
        "Graceful 4-step USB Dock teardown selesai (rels_count={})",
        st.rels_count
    );
}

#[allow(clippy::too_many_arguments)]
fn run_dock_protocol_loop(
    api: &'static LibUsb0,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
    device_name: &str,
    product_type: &str,
    major_ios: u32,
    native_dims: Option<(u32, u32)>,
    initial_auto_trim_bars: bool,
    initial_fast_charge: bool,
    newly_configured_cfg5: bool,
    event_tx: &Sender<BackendEvent>,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
    input_rx: &Receiver<InputCommand>,
    stop: &AtomicBool,
) -> Result<()> {
    // CRITICAL FOR ZERO PACKET LOSS ON libusb0.sys:
    // `libusb0.sys` (`transfer.c`) has `LIBUSB_MAX_READ_WRITE = 65536` (64 KB). Submitting any single
    // bulk IN URB > 64 KB forces `libusb0.sys` to split it into 64 KB sub-IRPs, which triggers the
    // known `libusb-win32` Issue #45 short-packet sub-URB cancellation race (dropping the start of the
    // next `ASYN_FEED` packet every few minutes under heavy 35-45 Mbps motion -> iOS QoS bitrate drop!).
    // Using 16 x 64 KB (`65536` B) slots keeps the exact same 1 MB ring footprint while ensuring EVERY
    // URB is <= `LIBUSB_MAX_READ_WRITE` (zero kernel sub-URB splitting, zero packet boundary loss!).
    const URB_COUNT: usize = 16;
    const URB_BUF_SIZE: usize = 64 * 1024;

    let shared = guard
        .shared_handle
        .as_ref()
        .cloned()
        .ok_or_else(|| anyhow!("Handle USB Valeria tidak aktif"))?;
    let h_raw = shared.raw();

    let mut st = DockProtocolState::new_with_options(
        initial_auto_trim_bars,
        native_dims,
        product_type,
        major_ios,
        frames.prefer_hevc_444(),
        guard.orientation_handle(),
    );
    let loop_start = Instant::now();
    st.arm_startup_timers(loop_start);

    let mut rx_buf: Vec<u8> = Vec::with_capacity(512 * 1024);
    let mut rx_pos: usize = 0;

    let cur_fast_charge = std::cell::Cell::new(initial_fast_charge);
    let poll_dock_inputs = |st: &mut DockProtocolState| {
        while let Ok(cmd) = input_rx.try_recv() {
            match cmd {
                InputCommand::SetAutoTrimBars(enabled) => {
                    st.set_auto_trim_bars(enabled);
                }
                InputCommand::SetFastCharge(enabled) => {
                    cur_fast_charge.set(enabled);
                    let rc = unsafe { send_apple_usb_fast_charge_raw(api, h_raw, enabled, 600) };
                    info!(
                        "USB Fast Charge live-updated during mirroring: enabled={enabled}, rc={rc}"
                    );
                }
            }
        }
        st.sync_stevenote_orientation(frames, false);
    };

    // Pre-allocate the 16 x 64 KB URB ring buffer BEFORE Phase 1 so:
    // 1. Phase 1 reuses `buffers[0]` instead of allocating a separate 64 KB `hs_buf`.
    // 2. Phase 1 -> Phase 2 transitions into async bulk reads with ZERO heap allocation lag
    //    right after `SYNC_CVRP` sends `ASYN_NEED`.
    let mut buffers: Vec<Vec<u8>> = (0..URB_COUNT).map(|_| vec![0u8; URB_BUF_SIZE]).collect();

    // Warm `avcodec` before handshake timers start so cold plug-ins don't stall on DLL load.
    let _ = crate::avcodec_dec::is_inproc_avcodec_available();

    // Sync USB Fast Charge BEFORE Phase 1 handshake reads on warm-adopted CFG=5 reconnects!
    // Sending this blocking control transfer (up to 600ms) right after SYNC_CVRP/ASYN_NEED stalled
    // initial ASYN_FEED reaping and triggered iOS `ConsumedAtLeast16msLate` low-Mbps QoS latching.
    if !newly_configured_cfg5 {
        let fc = cur_fast_charge.get();
        let rc = unsafe { send_apple_usb_fast_charge_raw(api, h_raw, fc, 600) };
        info!("USB Fast Charge pre-synced on warm-adopted CFG=5 session: enabled={fc}, rc={rc}");
    }

    // Phase 1: Synchronous initial handshake read
    // Short 40ms timeout ensures +5ms HPA1 and +100ms PING / HPD1 timers fire with millisecond precision!
    let mut wake_retry_sent = false;
    while !stop.load(Ordering::Relaxed) && !st.connected_emitted {
        poll_dock_inputs(&mut st);
        {
            let mut write_fn =
                |pkt: &[u8]| bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, pkt);
            st.flush_due_timers(Instant::now(), &mut write_fn)?;
        }

        let n = unsafe {
            (api.usb_bulk_read)(
                h_raw,
                qt.ep_in as c_int,
                buffers[0].as_mut_ptr(),
                buffers[0].len() as c_int,
                40,
            )
        };
        if n > 0 {
            rx_buf.extend_from_slice(&buffers[0][..n as usize]);
            let mut write_fn =
                |pkt: &[u8]| bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, pkt);
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                device_name,
                event_tx,
                &mut st,
                frames,
                audio,
                &mut write_fn,
            )?;
            guard.device_audio_clock_ref = st.device_audio_clock_ref;
            st.flush_due_timers(Instant::now(), &mut write_fn)?;
        } else if n == LIBUSB0_ETIMEDOUT || n == 0 {
            let elapsed = loop_start.elapsed();
            if !st.handshake_seen && !wake_retry_sent && elapsed >= Duration::from_millis(1200) {
                wake_retry_sent = true;
                let fc = cur_fast_charge.get();
                let wake_rc = unsafe { send_apple_usb_fast_charge_raw(api, h_raw, fc, 500) };
                let ping = build_ping_packet();
                let _ = bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, &ping);
                info!("USB 0x2A wakeup nudge (+1.2s): ctrl_0x40={wake_rc}, fast_charge={fc}");
            }
            if !st.handshake_seen && elapsed >= Duration::from_millis(6500) {
                return Err(anyhow::Error::new(DockPingTimeout));
            }
            if st.handshake_seen && elapsed >= Duration::from_secs(14) {
                bail!(
                    "Handshake USB Dock Connector (0x2A) diterima tetapi iPhone belum memulai stream video. Buka kunci layar iPhone lalu coba kembali."
                );
            }
        } else {
            bail!(
                "Gagal membaca handshake USB Dock Connector ({n}): {}",
                usb_err(api)
            );
        }
    }

    if stop.load(Ordering::Relaxed) {
        perform_graceful_dock_teardown(
            api,
            &shared,
            guard,
            qt,
            device_name,
            event_tx,
            &mut st,
            frames,
            audio,
            &mut rx_buf,
            &mut rx_pos,
        );
        return Ok(());
    }

    // Phase 2: 16-slot async kernel URB ring in libusb0.dll for zero-gap 60fps USB Bulk throughput
    if let (Some(setup_fn), Some(submit_fn), Some(reap_fn), Some(cancel_fn), Some(free_fn)) = (
        api.usb_bulk_setup_async,
        api.usb_submit_async,
        api.usb_reap_async_nocancel,
        api.usb_cancel_async,
        api.usb_free_async,
    ) {
        let mut contexts = [ptr::null_mut(); URB_COUNT];
        let mut slot_submitted = [false; URB_COUNT];
        let mut async_ok = true;

        unsafe {
            for i in 0..URB_COUNT {
                if setup_fn(h_raw, &mut contexts[i], qt.ep_in) < 0 {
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
                slot_submitted[i] = true;
            }
        }

        if async_ok {
            info!("Menggunakan {URB_COUNT}-slot Async USB Bulk Ring untuk Dock Connector");
            let mut slot = 0usize;
            let mut ring_recoveries = 0u32;
            let mut err_streak_start: Option<Instant> = None;
            let mut last_need_nudge = Instant::now();
            let mut need_nudges: u32 = 0;
            let mut last_silence_nudge = Instant::now();
            let mut silence_nudges: u32 = 0;
            let mut last_stats_log = Instant::now();
            let mut loop_res = Ok(());

            while !stop.load(Ordering::Relaxed) {
                poll_dock_inputs(&mut st);
                if last_stats_log.elapsed() >= Duration::from_secs(15) {
                    last_stats_log = Instant::now();
                    let s = frames.stats();
                    if s.width > 0 && s.height > 0 {
                        info!(
                            "Dock stream stats: {}x{} {:.1} fps, {:.1} Mbps, dec={}",
                            s.width, s.height, s.fps, s.bitrate_mbps, s.hw_decoder_active
                        );
                    }
                }
                {
                    let mut write_fn = |pkt: &[u8]| {
                        bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, pkt)
                    };
                    if let Err(err) = st.flush_due_timers(Instant::now(), &mut write_fn) {
                        loop_res = Err(err);
                        break;
                    }
                }

                // Never re-submit an individual unsubmitted slot out-of-order behind already-queued URBs
                // (which would scramble byte ordering in `rx_buf`); if `!slot_submitted[slot]`, fall into
                // the clean full-ring FIFO recovery below (`n = -5`).
                // Hardware USB interrupts still wake `reap_fn` immediately (<0.05 ms) on packet arrival.
                let n = if slot_submitted[slot] {
                    unsafe { reap_fn(contexts[slot], 20) }
                } else {
                    -5
                };
                if n > 0 {
                    ring_recoveries = 0;
                    err_streak_start = None;
                    silence_nudges = 0;
                    slot_submitted[slot] = false;
                    rx_buf.extend_from_slice(&buffers[slot][..n as usize]);
                    let s_rc = unsafe {
                        submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        )
                    };
                    slot_submitted[slot] = s_rc >= 0;
                    slot = (slot + 1) % URB_COUNT;

                    // Burst-reap any additional already-completed URBs (0ms poll) so large IDR keyframes
                    // spanning >256 KB assemble instantaneously in one pass.
                    for _ in 1..URB_COUNT {
                        if !slot_submitted[slot] {
                            break;
                        }
                        let n_more = unsafe { reap_fn(contexts[slot], 0) };
                        if n_more > 0 {
                            slot_submitted[slot] = false;
                            rx_buf.extend_from_slice(&buffers[slot][..n_more as usize]);
                            let s_rc = unsafe {
                                submit_fn(
                                    contexts[slot],
                                    buffers[slot].as_mut_ptr(),
                                    URB_BUF_SIZE as c_int,
                                )
                            };
                            slot_submitted[slot] = s_rc >= 0;
                            slot = (slot + 1) % URB_COUNT;
                        } else if n_more == 0 {
                            slot_submitted[slot] = false;
                            let s_rc = unsafe {
                                submit_fn(
                                    contexts[slot],
                                    buffers[slot].as_mut_ptr(),
                                    URB_BUF_SIZE as c_int,
                                )
                            };
                            slot_submitted[slot] = s_rc >= 0;
                            slot = (slot + 1) % URB_COUNT;
                        } else {
                            break;
                        }
                    }

                    let prev_video_rx = st.last_video_rx;
                    let mut write_fn = |pkt: &[u8]| {
                        bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, pkt)
                    };
                    if let Err(err) = drain_framed_packets(
                        &mut rx_buf,
                        &mut rx_pos,
                        device_name,
                        event_tx,
                        &mut st,
                        frames,
                        audio,
                        &mut write_fn,
                    ) {
                        loop_res = Err(err);
                        break;
                    }
                    if st.last_video_rx != prev_video_rx {
                        need_nudges = 0;
                    }
                    guard.device_audio_clock_ref = st.device_audio_clock_ref;
                } else if n == 0 {
                    slot_submitted[slot] = false;
                    let s_rc = unsafe {
                        submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        )
                    };
                    slot_submitted[slot] = s_rc >= 0;
                    slot = (slot + 1) % URB_COUNT;
                } else if n == LIBUSB0_ETIMEDOUT {
                    // In-place QuickTime silence/stall recovery:
                    // 1. If a single ASYN_NEED got lost during a bus hiccup, nudge NEED so iOS resumes video.
                    if st.cvrp_active
                        && !st.stopping
                        && let Some(need) = st.need_msg
                        && st.last_video_rx.elapsed() >= Duration::from_millis(2500)
                        && last_need_nudge.elapsed() >= Duration::from_secs(2)
                        && need_nudges < 3
                    {
                        need_nudges += 1;
                        last_need_nudge = Instant::now();
                        info!(
                            "Video Dock diam {:.1}s -> mengirim ulang ASYN NEED (nudge #{need_nudges})",
                            st.last_video_rx.elapsed().as_secs_f32()
                        );
                        let _ = bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, &need);
                    }
                    // 2. If complete 0x2A USB silence persists >= 6s, probe with PING + clear_halt
                    if !st.stopping
                        && st.last_any_rx.elapsed() >= Duration::from_secs(6)
                        && last_silence_nudge.elapsed() >= Duration::from_secs(4)
                    {
                        silence_nudges += 1;
                        last_silence_nudge = Instant::now();
                        warn!(
                            "Pipa USB 0x2A diam {:.1}s -> mengirim keepalive PING pemulihan (#{silence_nudges})",
                            st.last_any_rx.elapsed().as_secs_f32()
                        );
                        if silence_nudges >= 2 {
                            unsafe {
                                let _ = (api.usb_clear_halt)(h_raw, qt.ep_out as c_uint);
                            }
                        }
                        let ping = build_ping_packet();
                        st.last_ping_sent_at = Some(Instant::now());
                        let _ = bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, &ping);
                        if let Some(need) = st.need_msg {
                            let _ = bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, &need);
                        }
                    }
                    continue;
                } else {
                    // Prevent 8-URB cancel cascade disconnect on a single transient xHCI CRC / bus glitch:
                    // cancel the entire ring, clear_halt on ep_in (and ep_out on repeat), pause with
                    // backoff, and re-arm all 8 slots cleanly. Real cable unplug still fails out in ~2.5s.
                    ring_recoveries = ring_recoveries.saturating_add(1);
                    let streak_start = *err_streak_start.get_or_insert_with(Instant::now);
                    let err_str = usb_err(api);
                    if ring_recoveries >= 6 && streak_start.elapsed() >= Duration::from_millis(2500)
                    {
                        loop_res = Err(anyhow!(
                            "Koneksi USB Dock Connector terputus ({n}, recoveries={ring_recoveries}): {err_str}"
                        ));
                        break;
                    }
                    warn!(
                        "USB 0x2A transient error ({n}: {err_str}, ring recovery #{ring_recoveries}); clear_halt & re-arm 8-URB ring..."
                    );
                    unsafe {
                        for i in 0..URB_COUNT {
                            if !contexts[i].is_null() {
                                let _ = cancel_fn(contexts[i]);
                            }
                            slot_submitted[i] = false;
                        }
                        let _ = (api.usb_clear_halt)(h_raw, qt.ep_in as c_uint);
                        if ring_recoveries >= 2 {
                            let _ = (api.usb_clear_halt)(h_raw, qt.ep_out as c_uint);
                        }
                    }
                    let backoff_ms = match ring_recoveries {
                        1 => 40,
                        2 => 80,
                        3 => 150,
                        _ => 250,
                    };
                    if !sleep_interruptible(Duration::from_millis(backoff_ms), stop) {
                        break;
                    }
                    unsafe {
                        for i in 0..URB_COUNT {
                            let s_rc = submit_fn(
                                contexts[i],
                                buffers[i].as_mut_ptr(),
                                URB_BUF_SIZE as c_int,
                            );
                            slot_submitted[i] = s_rc >= 0;
                        }
                    }
                    slot = 0;
                    if let Some(need) = st.need_msg {
                        let _ = bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, &need);
                    }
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
            if stop.load(Ordering::Relaxed) {
                perform_graceful_dock_teardown(
                    api,
                    &shared,
                    guard,
                    qt,
                    device_name,
                    event_tx,
                    &mut st,
                    frames,
                    audio,
                    &mut rx_buf,
                    &mut rx_pos,
                );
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
    let mut err_streak_start: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        poll_dock_inputs(&mut st);
        {
            let mut write_fn =
                |pkt: &[u8]| bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, pkt);
            st.flush_due_timers(Instant::now(), &mut write_fn)?;
        }
        let n = unsafe {
            (api.usb_bulk_read)(
                h_raw,
                qt.ep_in as c_int,
                read_buf.as_mut_ptr(),
                read_buf.len() as c_int,
                40,
            )
        };
        if n > 0 {
            consecutive_errs = 0;
            err_streak_start = None;
            rx_buf.extend_from_slice(&read_buf[..n as usize]);
            let mut write_fn =
                |pkt: &[u8]| bulk_write_qt(api, &shared, qt.ep_out, qt.max_packet_size, pkt);
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                device_name,
                event_tx,
                &mut st,
                frames,
                audio,
                &mut write_fn,
            )?;
            guard.device_audio_clock_ref = st.device_audio_clock_ref;
        } else if n == 0 || n == LIBUSB0_ETIMEDOUT {
            continue;
        } else {
            consecutive_errs += 1;
            let streak_start = *err_streak_start.get_or_insert_with(Instant::now);
            if consecutive_errs >= 8 && streak_start.elapsed() >= Duration::from_millis(2500) {
                bail!(
                    "Koneksi USB Dock Connector terputus ({n}): {}",
                    usb_err(api)
                );
            }
            unsafe {
                let _ = (api.usb_clear_halt)(h_raw, qt.ep_in as c_uint);
            }
            if !sleep_interruptible(Duration::from_millis(60), stop) {
                break;
            }
        }
    }

    if stop.load(Ordering::Relaxed) {
        perform_graceful_dock_teardown(
            api,
            &shared,
            guard,
            qt,
            device_name,
            event_tx,
            &mut st,
            frames,
            audio,
            &mut rx_buf,
            &mut rx_pos,
        );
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

        // 2. Verify exact Pure Dock Connector (`"Valeria": false` -> Real Clock & Battery)
        //    with device-native resolution tiers + 48 kHz SKEW
        assert_eq!(DockProtocolState::new().compute_skew(), 48_000.0);
        let ping = build_ping_packet();
        assert_eq!(
            ping,
            [16, 0, 0, 0, b'g', b'n', b'i', b'p', 1, 0, 0, 0, 1, 0, 0, 0]
        );
        let pure_hpd1 = build_pure_dock_hpd1_packet(1920.0, 1200.0);
        assert_eq!(pure_hpd1.len(), 172); // 0xAC exact Pure Dock Connector HPD1!
        assert_eq!(&pure_hpd1[4..8], &MAGIC_ASYN.to_le_bytes());
        assert_eq!(&pure_hpd1[16..20], &ASYN_HPD1.to_le_bytes());
        assert_eq!(pure_hpd1[59], 0); // byte 8 + 0x33 = 59: "Valeria" bulv == 0 (false -> REAL clock & battery!)

        let stevenote_hpd1 = build_stevenote_dock_hpd1_packet(4096.0, true);
        assert_eq!(&stevenote_hpd1[4..8], &MAGIC_ASYN.to_le_bytes());
        assert_eq!(&stevenote_hpd1[16..20], &ASYN_HPD1.to_le_bytes());
        assert_eq!(stevenote_hpd1[59], 0); // "Valeria" bulv == 0 (false -> REAL clock & battery!)
        assert!(stevenote_hpd1.windows(9).any(|w| w == b"Stevenote"));
        assert!(stevenote_hpd1.windows(22).any(|w| w == b"H264DecoderSupports444"));
        assert!(stevenote_hpd1.windows(22).any(|w| w == b"HEVCDecoderSupports444"));
        // Verify HEVCDecoderSupports444 boolean flips cleanly between true and false
        let hevc_key = b"HEVCDecoderSupports444";
        let pos_on = stevenote_hpd1
            .windows(hevc_key.len())
            .position(|w| w == hevc_key)
            .unwrap()
            + hevc_key.len()
            + 8;
        assert_eq!(stevenote_hpd1[pos_on], 1);
        let stevenote_h264_only = build_stevenote_dock_hpd1_packet(4096.0, false);
        assert_eq!(stevenote_h264_only[pos_on], 0);

        let native_tiers_15pro = native_hpd1_tiers_for(None, "iPhone15,2", true, true);
        assert_eq!(
            native_tiers_15pro,
            vec![Hpd1Profile {
                width: 4096.0,
                height: 4096.0,
                stevenote_444: true,
                prefer_hevc_444: true,
            }],
            "Modern devices with 4:4:4 decoder MUST lock exclusively to Native Stevenote 4096x4096 HEVC 4:4:4 without silent 1920x1200 fallback!"
        );
        let fallback_only = native_hpd1_tiers_for(None, "iPhone15,2", false, true);
        assert_eq!(
            fallback_only,
            vec![Hpd1Profile {
                width: 1920.0,
                height: 1200.0,
                stevenote_444: false,
                prefer_hevc_444: false,
            }]
        );

        // Verify SpringBoard hardware orientation mapping for Portrait-native iPhone & Landscape-native iPad Pro M4
        assert_eq!(
            springboard_orientation_to_rotation(1, "iPhone15,2", 1179, 2556),
            Some(Rotation::Deg0)
        );
        assert_eq!(
            springboard_orientation_to_rotation(3, "iPhone15,2", 1179, 2556),
            Some(Rotation::Deg270)
        );
        assert_eq!(
            springboard_orientation_to_rotation(4, "iPhone15,2", 1179, 2556),
            Some(Rotation::Deg90)
        );
        assert_eq!(
            springboard_orientation_to_rotation(3, "iPad16,3", 2420, 1668),
            Some(Rotation::Deg0)
        );

        assert!(is_apvaleria_screen_sender("iPhone15,2", 27));
        assert!(is_apvaleria_screen_sender("iPhone12,1", 17));
        assert!(!is_apvaleria_screen_sender("iPhone7,2", 12));
        assert!(!is_apvaleria_screen_sender("iPad6,11", 15));

        let hpa1 = build_hpa1_packet(0x1234_5678);
        assert_eq!(hpa1.len(), 337); // 0x151 exact DouWan HPA1
        assert_eq!(&hpa1[4..8], &MAGIC_ASYN.to_le_bytes());
        assert_eq!(&hpa1[16..20], &ASYN_HPA1.to_le_bytes());

        let afmt_reply = build_afmt_reply(42);
        assert_eq!(afmt_reply.len(), 266); // 0x10A exact DouWan AFMT reply
        assert_eq!(&afmt_reply[4..8], &MAGIC_RPLY.to_le_bytes());

        let cprp_reply = build_cprp_reply(99);
        assert_eq!(cprp_reply.len(), 1586); // 0x632 exact DouWan CPRP reply
        assert_eq!(&cprp_reply[4..8], &MAGIC_RPLY.to_le_bytes());

        let cepm_reply = build_cepm_reply(77);
        assert_eq!(cepm_reply.len(), 28);
        assert_eq!(
            u32::from_le_bytes(cepm_reply[20..24].try_into().unwrap()),
            0x00B1_C650
        );

        let avcc = [
            0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x64, 0x00, 0x28, 0x01, 0x00,
            0x02, 0x68, 0xEE,
        ];
        let (len_sz, profile_idc, annex_b) = parse_avcc_box(&avcc).unwrap();
        assert_eq!(len_sz, 4);
        assert_eq!(profile_idc, 0x64);
        assert_eq!(
            annex_b,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE
            ]
        );

        let avcc_444 = [
            0x01, 0xF4, 0x00, 0x33, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0xF4, 0x00, 0x33, 0x01, 0x00,
            0x02, 0x68, 0xEE,
        ];
        let (_, profile_444, _) = parse_avcc_box(&avcc_444).unwrap();
        assert_eq!(profile_444, 244);
    }

    #[test]
    fn test_pure_dock_connector_full_wire_protocol_hot_swap_and_media_decode() {
        // 1A. Verify byte-for-byte match between build_pure_dock_hpd1_packet(1920.0, 1200.0)[40..172] and
        //     Pure Dock Connector (Valeria=0 -> REAL clock & battery)!
        const PURE_DOCK_HPD1_TAIL_132: [u8; 132] = decode_const_hex(
            b"6b72747356616c6572696109000000766c756200700000007679656b130000006b727473446973706c617953697a655500000074636964260000007679656b0d0000006b72747357696474681100000076626d6e060000000000009e40270000007679656b0e0000006b7274734865696768741100000076626d6e060000000000c09240",
        );
        let pure_hpd1 = build_pure_dock_hpd1_packet(1920.0, 1200.0);
        assert_eq!(pure_hpd1.len(), 172);
        assert_eq!(u32::from_le_bytes(pure_hpd1[0..4].try_into().unwrap()), 172);
        assert_eq!(u32::from_le_bytes(pure_hpd1[4..8].try_into().unwrap()), MAGIC_ASYN);
        assert_eq!(u64::from_le_bytes(pure_hpd1[8..16].try_into().unwrap()), EMPTY_CFTYPE);
        assert_eq!(u32::from_le_bytes(pure_hpd1[16..20].try_into().unwrap()), ASYN_HPD1);
        assert_eq!(&pure_hpd1[40..172], &PURE_DOCK_HPD1_TAIL_132);

        // Verify HPD0 & HPA0 teardown packets (20 bytes each)
        let hpd0 = build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE);
        assert_eq!(hpd0.len(), 20);
        assert_eq!(&hpd0[16..20], b"0dph");
        let hpa0 = build_asyn_simple(ASYN_HPA0, 0xCAFE_1234);
        assert_eq!(hpa0.len(), 20);
        assert_eq!(&hpa0[16..20], b"0aph");

        // Helper to build incoming SYNC packet from iOS:
        // [len: u32][MAGIC_SYNC: u32][clock_ref: u64][sub_magic: u32][corr_id: u64][payload...]
        let make_sync = |clock_ref: u64, sub_magic: u32, corr_id: u64, payload: &[u8]| -> Vec<u8> {
            let total = (28 + payload.len()) as u32;
            let mut v = Vec::with_capacity(total as usize);
            v.extend_from_slice(&total.to_le_bytes());
            v.extend_from_slice(&MAGIC_SYNC.to_le_bytes());
            v.extend_from_slice(&clock_ref.to_le_bytes());
            v.extend_from_slice(&sub_magic.to_le_bytes());
            v.extend_from_slice(&corr_id.to_le_bytes());
            v.extend_from_slice(payload);
            v
        };

        // Helper to build incoming ASYN packet from iOS:
        // [len: u32][MAGIC_ASYN: u32][async_ref: u64][sub_magic: u32][payload...]
        let make_asyn = |async_ref: u64, sub_magic: u32, payload: &[u8]| -> Vec<u8> {
            let total = (20 + payload.len()) as u32;
            let mut v = Vec::with_capacity(total as usize);
            v.extend_from_slice(&total.to_le_bytes());
            v.extend_from_slice(&MAGIC_ASYN.to_le_bytes());
            v.extend_from_slice(&async_ref.to_le_bytes());
            v.extend_from_slice(&sub_magic.to_le_bytes());
            v.extend_from_slice(payload);
            v
        };

        // 2. Simulate full DouWan 0xFF/0x2A Valeria session with arbitrary fragmented USB reads
        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
        let mut st = DockProtocolState::new();
        let t0 = Instant::now();
        st.arm_startup_timers(t0);

        let mut sent_pkts: Vec<Vec<u8>> = Vec::new();
        let mut rx_buf: Vec<u8> = Vec::new();
        let mut rx_pos: usize = 0;

        // Step A: +100ms proactive PING fires once
        {
            let mut w = |p: &[u8]| -> Result<()> {
                sent_pkts.push(p.to_vec());
                Ok(())
            };
            st.flush_due_timers(t0 + Duration::from_millis(105), &mut w)
                .unwrap();
        }
        assert_eq!(sent_pkts.len(), 1);
        assert_eq!(sent_pkts[0], build_ping_packet());
        sent_pkts.clear();

        // Incoming PING + SYNC cwpa + SYNC afmt + SYNC cepm + SYNC cprp + SYNC clok + SYNC time
        let dev_audio_ref = 0xCAFE_0000_0000_0001u64;
        let mut afmt_asbd = [0u8; 40];
        afmt_asbd[0..8].copy_from_slice(&48_000.0f64.to_bits().to_le_bytes());
        afmt_asbd[8..12].copy_from_slice(b"mcpl");
        afmt_asbd[12..16].copy_from_slice(&12u32.to_le_bytes());
        afmt_asbd[28..32].copy_from_slice(&2u32.to_le_bytes());
        afmt_asbd[32..36].copy_from_slice(&16u32.to_le_bytes());

        let mut wire_batch_1 = Vec::new();
        wire_batch_1.extend_from_slice(&build_ping_packet());
        wire_batch_1.extend_from_slice(&make_sync(1, SYNC_CWPA, 101, &dev_audio_ref.to_le_bytes()));
        wire_batch_1.extend_from_slice(&make_sync(dev_audio_ref, SYNC_AFMT, 102, &afmt_asbd));
        wire_batch_1.extend_from_slice(&make_sync(1, SYNC_CEPM, 103, &[]));
        wire_batch_1.extend_from_slice(&make_sync(1, SYNC_MPEC_ALT, 104, &[]));
        wire_batch_1.extend_from_slice(&make_sync(1, SYNC_CPRP, 105, &[]));
        wire_batch_1.extend_from_slice(&make_sync(1, SYNC_CLOK, 106, &[]));
        wire_batch_1.extend_from_slice(&make_sync(1, SYNC_TIME, 107, &[]));

        // Feed in 7-byte fragments to stress-test framing reassembly!
        for chunk in wire_batch_1.chunks(7) {
            rx_buf.extend_from_slice(chunk);
            let mut w = |p: &[u8]| -> Result<()> {
                sent_pkts.push(p.to_vec());
                Ok(())
            };
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                "iPhone 15 Pro",
                &ev_tx,
                &mut st,
                &frames,
                &audio,
                &mut w,
            )
            .unwrap();
        }
        assert!(st.handshake_seen);
        assert_eq!(st.device_audio_clock_ref, dev_audio_ref);

        // Verify deterministic immediate replies on SYNC_CWPA .. SYNC_TIME:
        // [0] = Pure Dock HPD1 IMMEDIATELY as packet #1 on SYNC_CWPA!
        // [1] = cwpa RPLY (28B, distinct clock ref dev_audio_ref + 0x1000)
        // [2] = HPA1 (337B -> Dock Connector 48kHz LPCM) IMMEDIATELY on SYNC_CWPA!
        // [3] = afmt RPLY (266B, zero bogus ASYN NEED(0)!)
        // [4] = cepm RPLY (28B, 0x00B1C650)
        // [5] = mpec_alt RPLY (28B, 0x00B1C650)
        // [6] = cprp RPLY (1586B)
        // [7] = clok RPLY (28B, distinct clock ref + 0x10000)
        // [8] = time RPLY (44B)
        // Notice PING was NOT duplicated because proactive PING already set ping_sent = true!
        assert_eq!(sent_pkts.len(), 9);
        assert_eq!(sent_pkts[0], build_pure_dock_hpd1_packet(1920.0, 1200.0));
        assert_eq!(
            sent_pkts[1],
            build_clock_ref_reply(101, dev_audio_ref.wrapping_add(0x1000))
        );
        assert_eq!(sent_pkts[2], build_hpa1_packet(dev_audio_ref));
        assert_eq!(sent_pkts[3], build_afmt_reply(102));
        assert_eq!(sent_pkts[4], build_cepm_reply(103));
        assert_eq!(sent_pkts[5], build_cepm_reply(104));
        assert_eq!(sent_pkts[6], build_cprp_reply(105));
        assert_eq!(
            sent_pkts[7],
            build_clock_ref_reply(106, 1u64.wrapping_add(0x10000))
        );
        assert_eq!(sent_pkts[8].len(), 44);
        sent_pkts.clear();

        // Step B: Verify no delayed duplicate HPD1/HPA1 fires after SYNC_CWPA already sent them!
        {
            let mut w = |p: &[u8]| -> Result<()> {
                sent_pkts.push(p.to_vec());
                Ok(())
            };
            st.flush_due_timers(Instant::now() + Duration::from_millis(120), &mut w)
                .unwrap();
        }
        assert!(sent_pkts.is_empty());

        // Step B2: Verify mid-session keepalive PING (>= 1.5s after startup PING) ALWAYS gets a 16B PING reply!
        st.last_ping_sent_at = Instant::now().checked_sub(Duration::from_secs(5));
        rx_buf.extend_from_slice(&build_ping_packet());
        {
            let mut w = |p: &[u8]| -> Result<()> {
                sent_pkts.push(p.to_vec());
                Ok(())
            };
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                "iPhone 15 Pro",
                &ev_tx,
                &mut st,
                &frames,
                &audio,
                &mut w,
            )
            .unwrap();
        }
        assert_eq!(
            sent_pkts,
            vec![build_ping_packet().to_vec()],
            "mid-session keepalive PING from iOS must receive a 16B PING reply"
        );
        sent_pkts.clear();

        // Step C: Primary SYNC cvrp accepted (28B RPLY BEFORE 20B ASYN NEED!) + Secondary SYNC cvrp rejected with 0xFFFFCD92!
        let primary_vref = 0xBEEF_1111_2222_3333u64;
        let secondary_vref = 0xDEAD_9999_8888_7777u64;
        let mut wire_batch_2 = Vec::new();
        wire_batch_2.extend_from_slice(&make_sync(1, SYNC_CVRP, 201, &primary_vref.to_le_bytes()));
        wire_batch_2.extend_from_slice(&make_sync(1, SYNC_CVRP, 202, &secondary_vref.to_le_bytes()));
        wire_batch_2.extend_from_slice(&make_sync(1, SYNC_OG, 203, &[]));

        rx_buf.extend_from_slice(&wire_batch_2);
        {
            let mut w = |p: &[u8]| -> Result<()> {
                sent_pkts.push(p.to_vec());
                Ok(())
            };
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                "iPhone 15 Pro",
                &ev_tx,
                &mut st,
                &frames,
                &audio,
                &mut w,
            )
            .unwrap();
        }
        assert_eq!(sent_pkts.len(), 4);
        // [0]: 28B RPLY for primary CVRP FIRST!
        assert_eq!(sent_pkts[0].len(), 28);
        assert_eq!(&sent_pkts[0][4..8], &MAGIC_RPLY.to_le_bytes());
        assert_eq!(
            u64::from_le_bytes(sent_pkts[0][8..16].try_into().unwrap()),
            201
        );
        // [1]: 20B ASYN NEED(primary_vref) SECOND!
        assert_eq!(sent_pkts[1], build_asyn_simple(ASYN_NEED, primary_vref));
        // [2]: 20B RPLY (0xFFFFCD92) rejecting secondary DisallowMultiplePlayResources CVRP!
        assert_eq!(sent_pkts[2], build_cvrp_busy_reply(202));
        // [3]: 24B RPLY for SYNC go!
        assert_eq!(sent_pkts[3], build_og_reply(203));
        sent_pkts.clear();

        // Connected event must have been emitted once!
        let ev = ev_rx.try_recv().expect("Connected event");
        assert!(matches!(
            ev,
            BackendEvent::Connected {
                ref device_name,
                transport: ConnectionTransport::Usb,
            } if device_name == "iPhone 15 Pro"
        ));

        // Step D: ASYN eat! (48 kHz 16-bit stereo LPCM CMSampleBuffer) + ASYN feed (CMSampleBuffer)
        let build_audio_sbuf = |pts_val: u64, pcm_bytes: &[u8]| -> Vec<u8> {
            let mut opts = [0u8; 32];
            opts[0..4].copy_from_slice(&32u32.to_le_bytes());
            opts[4..8].copy_from_slice(&OPTS_MAGIC.to_le_bytes());
            CmTime {
                value: pts_val,
                scale: 48_000,
                flags: 1,
                epoch: 0,
            }
            .write_into(&mut opts[8..32]);

            let sdat_len = (8 + pcm_bytes.len()) as u32;
            let total = 8 + opts.len() + (sdat_len as usize);
            let mut sbuf = Vec::with_capacity(total);
            sbuf.extend_from_slice(&(total as u32).to_le_bytes());
            sbuf.extend_from_slice(&SBUF_MAGIC.to_le_bytes());
            sbuf.extend_from_slice(&opts);
            sbuf.extend_from_slice(&sdat_len.to_le_bytes());
            sbuf.extend_from_slice(&SDAT_MAGIC.to_le_bytes());
            sbuf.extend_from_slice(pcm_bytes);
            sbuf
        };

        let mut pcm_raw = Vec::with_capacity(192 * 4);
        for i in 0..192i16 {
            let sample = (i * 120).to_le_bytes();
            pcm_raw.extend_from_slice(&sample);
            pcm_raw.extend_from_slice(&sample);
        }
        let eat_pkt = make_asyn(dev_audio_ref, ASYN_EAT, &build_audio_sbuf(0, &pcm_raw));

        // Minimal video CMSampleBuffer (`sbuf` -> `fdsc` (`mdia=vide`, `vdim=64x64`, `codc=avc1`) + `sdat`)
        let mut fdsc = Vec::new();
        fdsc.extend_from_slice(&0u32.to_le_bytes()); // placeholder len
        fdsc.extend_from_slice(&FDSC_MAGIC.to_le_bytes());
        // mdia = vide
        fdsc.extend_from_slice(&12u32.to_le_bytes());
        fdsc.extend_from_slice(&MDIA_MAGIC.to_le_bytes());
        fdsc.extend_from_slice(&VIDE_MAGIC.to_le_bytes());
        // vdim = 64 x 64
        fdsc.extend_from_slice(&16u32.to_le_bytes());
        fdsc.extend_from_slice(&VDIM_MAGIC.to_le_bytes());
        fdsc.extend_from_slice(&64u32.to_le_bytes());
        fdsc.extend_from_slice(&64u32.to_le_bytes());
        // codc = avc1
        fdsc.extend_from_slice(&12u32.to_le_bytes());
        fdsc.extend_from_slice(&CODC_MAGIC.to_le_bytes());
        fdsc.extend_from_slice(&CODEC_AVC1.to_le_bytes());
        let fdsc_len = fdsc.len() as u32;
        fdsc[0..4].copy_from_slice(&fdsc_len.to_le_bytes());

        // Length-prefixed SPS + PPS NALUs inside sdat
        let sample_nalus: &[u8] = &[
            0, 0, 0, 4, 0x67, 0x42, 0x00, 0x0A, // SPS
            0, 0, 0, 2, 0x68, 0xCE, // PPS
        ];
        let sdat_v_len = (8 + sample_nalus.len()) as u32;
        let v_sbuf_len = (8 + fdsc.len() + (sdat_v_len as usize)) as u32;
        let mut v_sbuf = Vec::with_capacity(v_sbuf_len as usize);
        v_sbuf.extend_from_slice(&v_sbuf_len.to_le_bytes());
        v_sbuf.extend_from_slice(&SBUF_MAGIC.to_le_bytes());
        v_sbuf.extend_from_slice(&fdsc);
        v_sbuf.extend_from_slice(&sdat_v_len.to_le_bytes());
        v_sbuf.extend_from_slice(&SDAT_MAGIC.to_le_bytes());
        v_sbuf.extend_from_slice(sample_nalus);
        let feed_pkt = make_asyn(primary_vref, ASYN_FEED, &v_sbuf);

        let mut wire_batch_3 = Vec::new();
        wire_batch_3.extend_from_slice(&eat_pkt);
        wire_batch_3.extend_from_slice(&feed_pkt);
        wire_batch_3.extend_from_slice(&make_sync(dev_audio_ref, SYNC_SKEW, 301, &[]));
        wire_batch_3.extend_from_slice(&make_sync(1, SYNC_STAT, 302, &[]));
        wire_batch_3.extend_from_slice(&make_asyn(primary_vref, ASYN_RELS, &[]));
        wire_batch_3.extend_from_slice(&make_sync(1, SYNC_CVRP, 303, &secondary_vref.to_le_bytes()));
        wire_batch_3.extend_from_slice(&make_sync(1, SYNC_STOP, 304, &[]));

        rx_buf.extend_from_slice(&wire_batch_3);
        {
            let mut w = |p: &[u8]| -> Result<()> {
                sent_pkts.push(p.to_vec());
                Ok(())
            };
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                "iPhone 15 Pro",
                &ev_tx,
                &mut st,
                &frames,
                &audio,
                &mut w,
            )
            .unwrap();
        }

        assert!(frames.stats().audio_active, "EAT! LPCM audio must activate audio");
        assert_eq!(st.current_video_dims, (CODEC_AVC1, 64, 64));

        // Verify replies from wire_batch_3:
        // [0]: ASYN NEED(primary_vref) upon ASYN_FEED
        // [1]: SYNC skew RPLY (28B)
        // [2]: SYNC stat RPLY (24B, value=4)
        // [3]: After ASYN_RELS released primary_vref, SYNC cvrp(secondary_vref) is ACCEPTED (28B RPLY)!
        // [4]: ASYN NEED(secondary_vref) (20B)!
        // [5]: SYNC stop RPLY (28B)!
        assert_eq!(sent_pkts.len(), 6);
        assert_eq!(sent_pkts[0], build_asyn_simple(ASYN_NEED, primary_vref));
        assert_eq!(sent_pkts[1].len(), 28);
        assert_eq!(sent_pkts[2], build_stat_reply(302));
        assert_eq!(sent_pkts[3].len(), 28);
        assert_eq!(sent_pkts[4], build_asyn_simple(ASYN_NEED, secondary_vref));
        assert_eq!(sent_pkts[5], build_stop_reply(304));
        sent_pkts.clear();

        // VerifySYNC cvrp did NOT schedule any duplicate +5ms HPA1 audio re-negotiation!
        st.flush_due_timers(Instant::now() + Duration::from_millis(10), &mut |p: &[u8]| {
            sent_pkts.push(p.to_vec());
            Ok(())
        })
        .unwrap();
        assert!(
            sent_pkts.is_empty(),
            "SYNC_CVRP must NOT re-send duplicate HPA1 during video startup!"
        );

        // Step E: Verify Cold Session 1 immediate Stevenote 4:4:4 HPD1 on SYNC_CWPA, NO silent 1.8s
        //         downgrade to 1920x1200, SpringBoard orientation, and 4-step graceful USB teardown!
        let ori_atomic = Arc::new(AtomicU8::new(3)); // LandscapeRight (PUBG Mobile)
        let mut st_native = DockProtocolState::new_with_tiers(
            true,
            None,
            "iPhone15,2",
            Arc::clone(&ori_atomic),
            native_hpd1_tiers_for(None, "iPhone15,2", true, true),
        );
        st_native.current_video_dims = (CODEC_AVC1, 1179, 2556);
        let tn0 = Instant::now();
        st_native.arm_startup_timers(tn0);

        // Even after 3.7s before CWPA, only proactive PING fires — NEVER blind pre-CWPA HPD1 or 1920x1200 downgrade!
        let mut tier_pkts: Vec<Vec<u8>> = Vec::new();
        st_native
            .flush_due_timers(tn0 + Duration::from_millis(3700), &mut |p| {
                tier_pkts.push(p.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(tier_pkts, vec![build_ping_packet().to_vec()]);
        assert!(!st_native.hpd1_sent);
        tier_pkts.clear();

        // When SYNC_CWPA arrives on Session 1, Stevenote 4096x4096 (Valeria=false) fires IMMEDIATELY as packet #1!
        let cwpa_native = make_sync(1, SYNC_CWPA, 501, &dev_audio_ref.to_le_bytes());
        rx_buf.clear();
        rx_pos = 0;
        rx_buf.extend_from_slice(&cwpa_native);
        drain_framed_packets(
            &mut rx_buf,
            &mut rx_pos,
            "iPhone 15 Pro",
            &ev_tx,
            &mut st_native,
            &frames,
            &audio,
            &mut |p| {
                tier_pkts.push(p.to_vec());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(tier_pkts.len(), 3);
        assert_eq!(tier_pkts[0], build_stevenote_dock_hpd1_packet(4096.0, true));
        assert_eq!(
            tier_pkts[1],
            build_clock_ref_reply(501, dev_audio_ref.wrapping_add(0x1000))
        );
        assert_eq!(tier_pkts[2], build_hpa1_packet(dev_audio_ref));
        assert!(st_native.stevenote_active);
        tier_pkts.clear();

        // Even if SYNC_CVRP takes 5 seconds on a busy iPhone, st_native NEVER downgrades to 1920x1200!
        st_native
            .flush_due_timers(tn0 + Duration::from_millis(8500), &mut |p| {
                tier_pkts.push(p.to_vec());
                Ok(())
            })
            .unwrap();
        assert!(tier_pkts.is_empty());
        assert!(st_native.stevenote_active);

        // Verify live SpringBoard hardware orientation rotates Stevenote raw panel automatically
        let rot_frames = FrameStore::new();
        st_native.sync_stevenote_orientation(&rot_frames, true);
        assert_eq!(rot_frames.take_pending_auto_rotation(), Some(Rotation::Deg270));
        ori_atomic.store(4, Ordering::Relaxed); // LandscapeLeft
        st_native.sync_stevenote_orientation(&rot_frames, false);
        assert_eq!(rot_frames.take_pending_auto_rotation(), Some(Rotation::Deg90));
        ori_atomic.store(1, Ordering::Relaxed); // Portrait
        st_native.sync_stevenote_orientation(&rot_frames, false);
        assert_eq!(rot_frames.take_pending_auto_rotation(), Some(Rotation::Deg0));

        // Verify full 4-step graceful teardown:
        // Step 1: HPA0(dev_audio_ref) -> Step 2: HPD0(1) -> Step 3: suppress NEED on late FEED,
        //         reply RPLY to SYNC_STOP, count 2x ASYN_RELS -> Step 4: final HPD0(1)!
        st_native
            .begin_graceful_teardown(&mut |p| {
                tier_pkts.push(p.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            tier_pkts,
            vec![
                build_asyn_simple(ASYN_HPA0, dev_audio_ref).to_vec(),
                build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE).to_vec(),
            ]
        );
        tier_pkts.clear();

        let mut teardown_rx = Vec::new();
        teardown_rx.extend_from_slice(&feed_pkt); // late FEED during teardown must NOT trigger ASYN_NEED!
        teardown_rx.extend_from_slice(&make_sync(1, SYNC_STOP, 601, &[]));
        teardown_rx.extend_from_slice(&make_asyn(dev_audio_ref, ASYN_RELS, &[]));
        teardown_rx.extend_from_slice(&make_asyn(primary_vref, ASYN_RELS, &[]));
        rx_buf.extend_from_slice(&teardown_rx);
        drain_framed_packets(
            &mut rx_buf,
            &mut rx_pos,
            "iPhone 15 Pro",
            &ev_tx,
            &mut st_native,
            &frames,
            &audio,
            &mut |p| {
                tier_pkts.push(p.to_vec());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(tier_pkts, vec![build_stop_reply(601).to_vec()]);
        assert_eq!(st_native.rels_count, 2);
        tier_pkts.clear();

        st_native
            .finish_graceful_teardown(&mut |p| {
                tier_pkts.push(p.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            tier_pkts,
            vec![build_asyn_simple(ASYN_HPD0, EMPTY_CFTYPE).to_vec()]
        );

        assert!(st_native.matte_cfg.is_enabled());
        st_native.set_auto_trim_bars(false);
        assert!(!st_native.matte_cfg.is_enabled());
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
                true,
                true,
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
        assert_eq!(st.transport, "USB Dock Connector");
    }

    #[test]
    #[ignore]
    fn probe_valeria_941_live() {
        let api = libusb0().expect("libusb0.dll");
        let devs = scan_apple_usb_devices_live(api);
        assert!(!devs.is_empty(), "No Apple USB device attached");
        let mut dev = devs[0].clone();
        println!(
            "INITIAL USB: serial={} pid=0x{:04x} num_configs={} mux_cfg={:?} qt_spec={:?}",
            dev.serial_norm, dev.pid, dev.num_configs, dev.mux_config_value, dev.qt_spec
        );

        let stop = Arc::new(AtomicBool::new(false));
        let (ev_tx, _ev_rx) = crossbeam_channel::unbounded();

        // Step A: If stuck in 6-config Mode 4 (NCM DirectLink), reset cleanly to 4-config Mode 1 first!
        if dev.num_configs == 6 {
            println!("Device is in 6-config Mode 4; resetting to 4-config Mode 1 via 0xC0, 0x52, 0, 1 + usb_reset...");
            unsafe {
                let h = (api.usb_open)(dev.dev_ptr as *mut usb_device);
                assert!(!h.is_null());
                let mut sb = [0u8; 1];
                let rc = (api.usb_control_msg)(h, 0xC0, 0x52, 0, 1, sb.as_mut_ptr(), 1, 1000);
                let rrc = (api.usb_reset)(h);
                let _ = (api.usb_close)(h);
                println!("Mode 1 reset => ctrl_rc={rc} status={} reset_rc={rrc}", sb[0]);
            }
            std::thread::sleep(Duration::from_millis(1800));
            for _ in 0..15 {
                let ds = scan_apple_usb_devices_live(api);
                if let Some(d) = ds.first()
                    && d.num_configs == 4 {
                        dev = d.clone();
                        break;
                    }
                std::thread::sleep(Duration::from_millis(300));
            }
            println!("AFTER Mode 1 reset: num_configs={} mux_cfg={:?}", dev.num_configs, dev.mux_config_value);
        }

        // Step B: If in 4-config Mode 1, perform Lockdown StartSession, then switch to 5-config Mode 2 (0xC0, 0x52, 0, 2 + usb_reset)!
        if dev.num_configs != 5 {
            if let (Some(mcfg), Some(mspec)) = (dev.mux_config_value, dev.mux_spec) {
                unsafe {
                    let h = (api.usb_open)(dev.dev_ptr as *mut usb_device);
                    if !h.is_null() {
                        let _ = (api.usb_set_configuration)(h, mcfg as c_int);
                        let _ = (api.usb_close)(h);
                    }
                }
                let pre_mux = EmbeddedUsbMuxDaemon::start(api, dev.dev_ptr, mspec, &stop).expect("pre_mux");
                let _ = ensure_lockdown_trusted_session(&pre_mux, &dev.serial_norm, &ev_tx, &stop).expect("lockdown trust");
                drop(pre_mux);
                std::thread::sleep(Duration::from_millis(150));
            }
            let fresh = scan_apple_usb_devices_live(api).into_iter().next().expect("fresh");
            unsafe {
                let h = (api.usb_open)(fresh.dev_ptr as *mut usb_device);
                assert!(!h.is_null());
                let mut sb = [0u8; 1];
                let rc = (api.usb_control_msg)(h, 0xC0, 0x52, 0, 2, sb.as_mut_ptr(), 1, 1000);
                let rrc = (api.usb_reset)(h);
                let _ = (api.usb_close)(h);
                println!("Mode 2 switch (0xC0, 0x52, 0, 2) => ctrl_rc={rc} status={} reset_rc={rrc}", sb[0]);
            }
            std::thread::sleep(Duration::from_millis(1800));
            for _ in 0..20 {
                let ds = scan_apple_usb_devices_live(api);
                if let Some(d) = ds.first()
                    && d.num_configs == 5 && d.qt_spec.is_some() {
                        dev = d.clone();
                        break;
                    }
                std::thread::sleep(Duration::from_millis(300));
            }
        }

        println!(
            "MODE 2 READY: num_configs={} mux_cfg={:?} qt_spec={:?}",
            dev.num_configs, dev.mux_config_value, dev.qt_spec
        );
        let qt = dev.qt_spec.expect("qt_spec in Mode 2");
        let mux_spec = qt.mux_iface.expect("mux_iface in CFG=5");

        // Step C: Open ONE SINGLE usb_dev_handle (matching DouWan DeviceHandler + UsbRecorder!)
        let h_raw = unsafe {
            let h = (api.usb_open)(dev.dev_ptr as *mut usb_device);
            assert!(!h.is_null(), "single usb_open");
            if let Some(icfg) = dev.mux_config_value {
                let rc0 = (api.usb_set_configuration)(h, icfg as c_int);
                println!("set_configuration(idle={icfg}) => {rc0}");
                std::thread::sleep(Duration::from_millis(120));
            }
            let rc1 = (api.usb_set_configuration)(h, qt.config_value as c_int);
            println!("set_configuration(qt={}) => {rc1}", qt.config_value);
            let rc_claim_qt = (api.usb_claim_interface)(h, qt.interface_number as c_int);
            println!("claim_interface(qt={}) => {rc_claim_qt}", qt.interface_number);
            h as usize
        };

        // Start EmbeddedUsbMuxDaemon (claims mux interface 1 on its handle) + persistent Lockdown SSL + SyslogRelay!
        let mux = EmbeddedUsbMuxDaemon::start(api, dev.dev_ptr, mux_spec, &stop).expect("CFG=5 mux");
        let pfs = load_saved_pairing_candidates(&dev.serial_norm);
        assert!(!pfs.is_empty(), "Must have saved PairRecord");
        let pf = pfs[0].1.clone();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let stop_syslog = Arc::clone(&stop);
        let mux_cmd = mux.cmd_tx.clone();
        let pf_bg = pf.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let bg_lockdown = std::thread::spawn(move || {
            rt.block_on(async move {
                // 1. Open persistent Lockdown SSL session labeled "iOSScreenCaptureAssistant" and KEEP IT OPEN!
                let stream = open_mux_tcp_stream(mux_cmd.clone(), LockdownClient::LOCKDOWND_PORT)
                    .await
                    .expect("connect lockdownd");
                let mut ld = LockdownClient::new(idevice::Idevice::new(
                    Box::new(stream),
                    "iOSScreenCaptureAssistant",
                ));
                ld.start_session(&pf_bg).await.expect("persistent start_session");
                println!("PERSISTENT Lockdown SSL session ('iOSScreenCaptureAssistant') ACTIVE!");

                // 2. Also start Heartbeat + SyslogRelay so we see iOS kernel/daemon logs live!
                let prov = LibusbMuxProvider {
                    cmd_tx: mux_cmd.clone(),
                    pairing_file: pf_bg.clone(),
                    label: "iOSScreenCaptureAssistant".to_string(),
                };
                let _hb = idevice::services::heartbeat::HeartbeatClient::connect(&prov).await.ok();
                let mut syslog = idevice::services::syslog_relay::SyslogRelayClient::connect(&prov)
                    .await
                    .ok();
                if syslog.is_some() {
                    println!("LIVE iOS SyslogRelay CONNECTED!");
                }
                let _ = ready_tx.send(());

                while !stop_syslog.load(Ordering::Relaxed) {
                    if let Some(ref mut sl) = syslog {
                        if let Ok(Ok(line)) =
                            tokio::time::timeout(Duration::from_millis(200), sl.next()).await
                        {
                            let low = line.to_ascii_lowercase();
                            if low.contains("valeria")
                                || low.contains("screencapture")
                                || low.contains("virtualdisplay")
                                || low.contains("dock")
                                || low.contains("hpd1")
                                || low.contains("airplay")
                                || low.contains("display")
                                || low.contains("usb")
                                || low.contains("mediaserverd")
                                || low.contains("avconferenced")
                            {
                                println!("[IOS-SYSLOG] {}", line.trim());
                            }
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                drop(ld);
            });
        });

        ready_rx.recv_timeout(Duration::from_secs(5)).expect("lockdown ready");

        // Step D: Replicate UsbRecorder::start (usb_resetep(ep_in), usb_resetep(ep_out), 0x40/0x40/0x6400/0x6400)
        unsafe {
            let h = h_raw as *mut c_void;
            let rep_in = (api.usb_resetep)(h, qt.ep_in as c_uint);
            let rep_out = (api.usb_resetep)(h, qt.ep_out as c_uint);
            let qc_rc = (api.usb_control_msg)(h, 0x40, 0x40, 0x6400, 0x6400, ptr::null_mut(), 0, 1000);
            println!("UsbRecorder::start => resetep_in={rep_in} resetep_out={rep_out} ctrl_40_6400={qc_rc}");
        }

        // Exact DouWan 172-byte ASYN HPD1 ("Valeria": true, Width=2048.0, Height=1440.0, clock_ref=1)
        let douwan_dict = serialize_string_dict(&[
            ("Valeria", DictVal::Bool(true)),
            (
                "DisplaySize",
                DictVal::Dict(vec![
                    ("Width", DictVal::F64(2048.0)),
                    ("Height", DictVal::F64(1440.0)),
                ]),
            ),
        ]);
        let douwan_hpd1 = build_asyn_dict_packet(ASYN_HPD1, 1, &douwan_dict);
        assert_eq!(douwan_hpd1.len(), 172, "Exact 172-byte (0xAC) DouWan HPD1 packet!");
        let ping = build_ping_packet();

        // Spawn reader thread on ep_in (0x87) just like UsbRecorder::readLoop (200ms timeout, 16KB buffer)
        let stop_rd = Arc::clone(&stop);
        let got_pkts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let got_pkts_rd = Arc::clone(&got_pkts);
        let rd_thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; 0x4000];
            while !stop_rd.load(Ordering::Relaxed) {
                let n = unsafe {
                    (api.usb_bulk_read)(
                        h_raw as *mut c_void,
                        qt.ep_in as c_int,
                        buf.as_mut_ptr(),
                        buf.len() as c_int,
                        200,
                    )
                };
                if n > 0 {
                    got_pkts_rd.fetch_add(1, Ordering::Relaxed);
                    let slice = &buf[..n as usize];
                    let preview_len = slice.len().min(48);
                    println!(
                        "!!! GOT 0x2A USB PACKET ({n} bytes): hex={} ascii={:?}",
                        slice[..preview_len]
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>(),
                        String::from_utf8_lossy(&slice[..preview_len])
                    );
                } else if n != -116 {
                    println!("usb_bulk_read(0x{:02x}) => {n} ({})", qt.ep_in, usb_err(api));
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });

        std::thread::sleep(Duration::from_millis(100));
        unsafe {
            let h = h_raw as *mut c_void;
            let w_ping = (api.usb_bulk_write)(h, qt.ep_out as c_int, ping.as_ptr(), ping.len() as c_int, 1000);
            println!("Sent PING (16B) => rc={w_ping}");
        }
        std::thread::sleep(Duration::from_millis(300));
        unsafe {
            let h = h_raw as *mut c_void;
            let w_hpd1 = (api.usb_bulk_write)(h, qt.ep_out as c_int, douwan_hpd1.as_ptr(), douwan_hpd1.len() as c_int, 1000);
            println!("Sent DouWan 9:41 HPD1 (172B, Valeria=true) => rc={w_hpd1}");
        }
        std::thread::sleep(Duration::from_millis(1700));
        if got_pkts.load(Ordering::Relaxed) == 0 {
            unsafe {
                let h = h_raw as *mut c_void;
                let w_ping2 = (api.usb_bulk_write)(h, qt.ep_out as c_int, ping.as_ptr(), ping.len() as c_int, 1000);
                let w_hpd2 = (api.usb_bulk_write)(h, qt.ep_out as c_int, douwan_hpd1.as_ptr(), douwan_hpd1.len() as c_int, 1000);
                println!("Sent 2000ms timer PING={w_ping2} + HPD1={w_hpd2}");
            }
        }

        std::thread::sleep(Duration::from_secs(4));
        println!("TOTAL 0x2A PACKETS RECEIVED: {}", got_pkts.load(Ordering::Relaxed));

        stop.store(true, Ordering::Relaxed);
        let _ = rd_thread.join();
        let _ = bg_lockdown.join();
        drop(mux);
        unsafe {
            let h = h_raw as *mut c_void;
            let _ = (api.usb_release_interface)(h, qt.interface_number as c_int);
            if let Some(icfg) = dev.mux_config_value {
                let _ = (api.usb_set_configuration)(h, icfg as c_int);
            }
            let _ = (api.usb_close)(h);
        }
    }

    #[test]
    fn test_malformed_usb_dock_packets_never_panic() {
        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        let (ev_tx, _ev_rx) = unbounded::<BackendEvent>();
        let mut st = DockProtocolState::new();
        let mut write_noop = |_pkt: &[u8]| Ok(());

        // 1. Feed truncated, oversized, corrupt magic, and random noise into drain_framed_packets
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x01, 0x02, 0x03],
            vec![0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00],
            // Valid 20-byte SYNC length but truncated sub-header
            [20u32.to_le_bytes().as_slice(), &MAGIC_SYNC.to_le_bytes(), &[0u8; 12]].concat(),
            // Valid 20-byte ASYN_FEED with corrupt sbuf payload
            [
                24u32.to_le_bytes().as_slice(),
                &MAGIC_ASYN.to_le_bytes(),
                &1u64.to_le_bytes(),
                &ASYN_FEED.to_le_bytes(),
                &[0xFF, 0xFF, 0xFF, 0x7F],
            ]
            .concat(),
            // Valid 24-byte ASYN_EAT with truncated audio
            [
                24u32.to_le_bytes().as_slice(),
                &MAGIC_ASYN.to_le_bytes(),
                &1u64.to_le_bytes(),
                &ASYN_EAT.to_le_bytes(),
                &[0x10, 0x00, 0x00, 0x00],
            ]
            .concat(),
        ];
        for mut buf in cases {
            let mut pos = 0usize;
            let _ = drain_framed_packets(
                &mut buf,
                &mut pos,
                "Test-iPhone",
                &ev_tx,
                &mut st,
                &frames,
                &audio,
                &mut write_noop,
            );
        }

        // 2. Corrupt 4-byte u32::MAX NAL length must never overflow or panic
        let corrupt_nal = [0xFFu8, 0xFF, 0xFF, 0xFF, 0x65, 0x01, 0x02];
        let (out, idr) = length_prefixed_to_annex_b_with_idr(&corrupt_nal, 4, &[], false);
        assert!(out.is_empty());
        assert!(!idr);

        // 3. Truncated / corrupt LPCM audio buffers must never panic
        let mut pcm = Vec::new();
        decode_lpcm_to_stereo_i16(&[0x01], ParsedAudioFormat::default(), &mut pcm);
        assert!(pcm.is_empty());
        decode_lpcm_to_stereo_i16(
            &[0x00, 0x00, 0xC0, 0x7F, 0x00, 0x00, 0xC0, 0xFF], // NaN / -NaN float32
            ParsedAudioFormat {
                sample_rate: 48_000,
                format_flags: 0x01,
                channels: 2,
                bits_per_channel: 32,
            },
            &mut pcm,
        );
        assert_eq!(pcm.len(), 2);

        // 4. sleep_interruptible exits immediately when stop is already true
        let stop = AtomicBool::new(true);
        let t0 = Instant::now();
        assert!(!sleep_interruptible(Duration::from_secs(5), &stop));
        assert!(t0.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn test_apple_usb_fast_charge_ctrl_params() {
        let (rt_on, req_on, val_on, idx_on) = apple_fast_charge_ctrl_params(true);
        assert_eq!((rt_on, req_on, val_on, idx_on), (0x40, 0x40, 0x6400, 0x6400));
        // Must NEVER send bRequest 0x52 (APPLE_VEND_SPECIFIC_SET_MODE), which resets USB configuration!
        assert_ne!(req_on, 0x52);

        let (rt_off, req_off, val_off, idx_off) = apple_fast_charge_ctrl_params(false);
        assert_eq!(
            (rt_off, req_off, val_off, idx_off),
            (0x40, 0x40, 0x6400, 0x0000)
        );
        assert_ne!(req_off, 0x52);
    }

    #[test]
    fn test_multi_64kb_urb_reassembly_instant_magic_resync_and_credit_replenish() {
        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        let (ev_tx, _ev_rx) = crossbeam_channel::unbounded();
        let mut st = DockProtocolState::new();
        let vref: u64 = 0x0000_007D_07D9_4E00;
        st.cvrp_active = true;
        st.active_video_ref = vref;
        st.need_msg = Some(build_asyn_simple(ASYN_NEED, vref));

        // 1. Build a 310 KB high-motion ASYN_FEED packet split across 5 x 64 KB (65536 B) URBs
        let big_payload = vec![0xABu8; 310 * 1024];
        let total_len = (20 + big_payload.len()) as u32;
        let mut feed_pkt = Vec::with_capacity(total_len as usize);
        feed_pkt.extend_from_slice(&total_len.to_le_bytes());
        feed_pkt.extend_from_slice(&MAGIC_ASYN.to_le_bytes());
        feed_pkt.extend_from_slice(&vref.to_le_bytes());
        feed_pkt.extend_from_slice(&ASYN_FEED.to_le_bytes());
        feed_pkt.extend_from_slice(&big_payload);

        let mut rx_buf = Vec::new();
        let mut rx_pos = 0usize;
        let mut outbound: Vec<Vec<u8>> = Vec::new();

        for urb_chunk in feed_pkt.chunks(64 * 1024) {
            rx_buf.extend_from_slice(urb_chunk);
            drain_framed_packets(
                &mut rx_buf,
                &mut rx_pos,
                "iPhone 15 Pro",
                &ev_tx,
                &mut st,
                &frames,
                &audio,
                &mut |pkt| {
                    outbound.push(pkt.to_vec());
                    Ok(())
                },
            )
            .expect("64KB URB reassembly");
        }
        assert_eq!(
            outbound,
            vec![build_asyn_simple(ASYN_NEED, vref).to_vec()],
            "5 x 64KB URB chunks must reassemble into 1 ASYN_FEED and emit immediate ASYN_NEED"
        );
        outbound.clear();

        // 2. Inject bogus header whose length IS in 16..=8MB (e.g. 0x002A_027A = 2,753,146 bytes,
        //    which previously stalled drain_framed_packets waiting for 2.75 MB!) + false 'asyn'
        //    with non-ASCII binary submagic (0xFF00_FE01), followed by a valid PING and ASYN_FEED.
        let mut noisy_stream = Vec::new();
        noisy_stream.extend_from_slice(&0x002A_027Au32.to_le_bytes()); // in-range length, bad magic!
        noisy_stream.extend_from_slice(&0xDEADBEEFu32.to_le_bytes());
        // False 'asyn' inside random CABAC bytes with invalid binary submagic: must NOT false-latch!
        noisy_stream.extend_from_slice(&1024u32.to_le_bytes());
        noisy_stream.extend_from_slice(&MAGIC_ASYN.to_le_bytes());
        noisy_stream.extend_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        noisy_stream.extend_from_slice(&[0xFF, 0x00, 0xFE, 0x01]);
        // Followed immediately by a real 16B PING packet
        st.ping_sent = false;
        noisy_stream.extend_from_slice(&build_ping_packet());

        rx_buf.extend_from_slice(&noisy_stream);
        drain_framed_packets(
            &mut rx_buf,
            &mut rx_pos,
            "iPhone 15 Pro",
            &ev_tx,
            &mut st,
            &frames,
            &audio,
            &mut |pkt| {
                outbound.push(pkt.to_vec());
                Ok(())
            },
        )
        .expect("0ms magic resync + credit replenish");

        // Must immediately reply to the real PING AND replenish ASYN_NEED credit without stalling!
        assert!(outbound.contains(&build_ping_packet().to_vec()));
        assert!(outbound.contains(&build_asyn_simple(ASYN_NEED, vref).to_vec()));
    }
}
