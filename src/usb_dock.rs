use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender};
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
const APPLE_VID: u16 = 0x05AC;
const USB_CLASS_VENDOR_SPEC: u8 = 0xFF;
const USBMUX_SUBCLASS: u8 = 0xFE;
const QUICKTIME_SUBCLASS: u8 = 0x2A;
const USB_ENDPOINT_TYPE_MASK: u8 = 0x03;
const USB_ENDPOINT_TYPE_BULK: u8 = 0x02;
const USB_ENDPOINT_DIR_IN: u8 = 0x80;
const LIBUSB0_ETIMEDOUT: c_int = -116;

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
struct usb_device_descriptor {
    bLength: u8,
    bDescriptorType: u8,
    bcdUSB: u16,
    bDeviceClass: u8,
    bDeviceSubClass: u8,
    bDeviceProtocol: u8,
    bMaxPacketSize0: u8,
    idVendor: u16,
    idProduct: u16,
    bcdDevice: u16,
    iManufacturer: u8,
    iProduct: u8,
    iSerialNumber: u8,
    bNumConfigurations: u8,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
struct usb_device {
    next: *mut usb_device,
    prev: *mut usb_device,
    filename: [u8; LIBUSB_PATH_MAX],
    bus: *mut usb_bus,
    descriptor: usb_device_descriptor,
    config: *mut usb_config_descriptor,
    dev: *mut c_void,
    devnum: u8,
    num_children: u8,
    children: *mut *mut usb_device,
}

#[repr(C, packed)]
#[allow(non_camel_case_types, non_snake_case)]
struct usb_bus {
    next: *mut usb_bus,
    prev: *mut usb_bus,
    dirname: [u8; LIBUSB_PATH_MAX],
    devices: *mut usb_device,
    location: u32,
    root_dev: *mut usb_device,
}

type FnUsbInit = unsafe extern "C" fn();
type FnUsbFindBusses = unsafe extern "C" fn() -> c_int;
type FnUsbFindDevices = unsafe extern "C" fn() -> c_int;
type FnUsbGetBusses = unsafe extern "C" fn() -> *mut usb_bus;
type FnUsbOpen = unsafe extern "C" fn(*mut usb_device) -> *mut c_void;
type FnUsbClose = unsafe extern "C" fn(*mut c_void) -> c_int;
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

struct LibUsb0 {
    _lib: libloading::Library,
    usb_find_busses: FnUsbFindBusses,
    usb_find_devices: FnUsbFindDevices,
    usb_get_busses: FnUsbGetBusses,
    usb_open: FnUsbOpen,
    usb_close: FnUsbClose,
    usb_get_string_simple: FnUsbGetStringSimple,
    usb_set_configuration: FnUsbSetConfiguration,
    usb_claim_interface: FnUsbClaimInterface,
    usb_release_interface: FnUsbReleaseInterface,
    usb_set_altinterface: FnUsbSetAltInterface,
    usb_clear_halt: FnUsbClearHalt,
    usb_control_msg: FnUsbControlMsg,
    usb_bulk_write: FnUsbBulkWrite,
    usb_bulk_read: FnUsbBulkRead,
    usb_bulk_setup_async: Option<FnUsbBulkSetupAsync>,
    usb_submit_async: Option<FnUsbSubmitAsync>,
    usb_reap_async_nocancel: Option<FnUsbReapAsyncNocancel>,
    usb_cancel_async: Option<FnUsbCancelAsync>,
    usb_free_async: Option<FnUsbFreeAsync>,
    usb_strerror: FnUsbStrError,
}

unsafe impl Send for LibUsb0 {}
unsafe impl Sync for LibUsb0 {}

static LIBUSB0: OnceLock<std::result::Result<LibUsb0, String>> = OnceLock::new();
static LIBUSB0_SCAN_LOCK: Mutex<()> = Mutex::new(());

fn libusb0() -> Result<&'static LibUsb0> {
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

fn usb_err(api: &LibUsb0) -> String {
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
struct QtInterfaceSpec {
    config_value: u8,
    interface_number: u8,
    alt_setting: u8,
    ep_in: u8,
    ep_out: u8,
}

#[derive(Debug, Clone)]
struct DiscoveredAppleUsb {
    dev_ptr: usize,
    pid: u16,
    product_name: String,
    serial_norm: String,
    mux_config_value: Option<u8>,
    qt_spec: Option<QtInterfaceSpec>,
}

fn normalize_udid(s: &str) -> String {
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

fn scan_apple_usb_devices(api: &LibUsb0) -> Vec<DiscoveredAppleUsb> {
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
                    let config_base = ptr::addr_of!((*dev_ptr).config).read_unaligned();
                    let mut mux_config_value = None;
                    let mut qt_spec = None;

                    if !config_base.is_null() {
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
                                            });
                                        }
                                    }
                                }
                            }

                            if has_mux && found_qt.is_none() {
                                mux_config_value = Some(cfg_val);
                            }
                            if let Some(qt) = found_qt {
                                qt_spec = Some(qt);
                            }
                        }
                    }

                    // Only consider genuine iOS USB mux / QuickTime devices (ignore Apple keyboards/mice/KIS)
                    if mux_config_value.is_some() || qt_spec.is_some() {
                        let mut serial_norm = String::new();
                        let mut product_name = String::new();
                        if desc.iSerialNumber != 0 || desc.iProduct != 0 {
                            let h = (api.usb_open)(dev_ptr);
                            if !h.is_null() {
                                if desc.iSerialNumber != 0 {
                                    let mut sbuf = [0i8; 128];
                                    let n = (api.usb_get_string_simple)(
                                        h,
                                        desc.iSerialNumber as c_int,
                                        sbuf.as_mut_ptr(),
                                        sbuf.len(),
                                    );
                                    if n > 0 {
                                        let raw = CStr::from_ptr(sbuf.as_ptr()).to_string_lossy();
                                        serial_norm = normalize_udid(&raw);
                                    }
                                }
                                if desc.iProduct != 0 {
                                    let mut pbuf = [0i8; 128];
                                    let n = (api.usb_get_string_simple)(
                                        h,
                                        desc.iProduct as c_int,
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
                                (api.usb_close)(h);
                            }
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
                            pid: desc.idProduct,
                            product_name,
                            serial_norm,
                            mux_config_value,
                            qt_spec,
                        });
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
    let devs = scan_apple_usb_devices(api);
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
    pkt[8..16].copy_from_slice(&0x0000_0001_0000_0000u64.to_le_bytes());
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

fn build_hpd1_packet(max_w: f64, max_h: f64) -> Vec<u8> {
    let dict = serialize_string_dict(&[
        ("Valeria", DictVal::Bool(true)),
        ("HEVCDecoderSupports444", DictVal::Bool(true)),
        (
            "DisplaySize",
            DictVal::Dict(vec![
                ("Width", DictVal::F64(max_w)),
                ("Height", DictVal::F64(max_h)),
            ]),
        ),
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
// Dock Connector Session Lifecycle (USB Activation, Bulk Loop & Clean Reset)
// ============================================================================

struct UsbDockHandleGuard {
    api: &'static LibUsb0,
    handle: *mut c_void,
    claimed_iface: Option<u8>,
    ep_out: Option<u8>,
    mux_config_value: Option<u8>,
    device_audio_clock_ref: u64,
    reset_on_drop: bool,
}

impl Drop for UsbDockHandleGuard {
    fn drop(&mut self) {
        if self.handle.is_null() {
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

            // 2. Release QuickTime interface
            if let Some(iface) = self.claimed_iface.take() {
                let _ = (self.api.usb_release_interface)(self.handle, iface as c_int);
            }

            // 3. Exit hidden QuickTime/Dock config back to standard USBMux mode on disconnect
            if self.reset_on_drop {
                let _ = (self.api.usb_control_msg)(
                    self.handle,
                    0x40,
                    0x52,
                    0x00,
                    0x00,
                    ptr::null_mut(),
                    0,
                    500,
                );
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
    stop: &AtomicBool,
) -> Result<(UsbDockHandleGuard, QtInterfaceSpec)> {
    let initial = find_target_device(api, target_udid).ok_or_else(|| {
        anyhow!(
            "Perangkat iPhone USB tidak ditemukan lewat libusb-win32. Pastikan kabel USB terpasang dan driver libusb-win32 aktif."
        )
    })?;

    let mut mux_cfg = initial.mux_config_value;

    // Step 1: If QuickTime (0x2A) config is not active yet, trigger bRequest = 0x52, wIndex = 0x02
    let active_dev = if initial.qt_spec.is_some() {
        info!("iPhone sudah berada pada konfigurasi USB Dock Connector (0x2A)");
        initial
    } else {
        info!(
            "Mengaktifkan konfigurasi USB Dock Connector (0x52, wIndex=2) untuk PID=0x{:04X}...",
            initial.pid
        );
        unsafe {
            let h = (api.usb_open)(initial.dev_ptr as *mut usb_device);
            if h.is_null() {
                bail!("Gagal membuka handle USB iPhone: {}", usb_err(api));
            }
            let rc = (api.usb_control_msg)(h, 0x40, 0x52, 0x00, 0x02, ptr::null_mut(), 0, 1000);
            debug!("Control transfer 0x52 (enable QT/Dock) rc={rc}");
            (api.usb_close)(h);
        }

        // Wait for USB re-enumeration with hidden QuickTime 0x2A configuration exposed
        let wait_start = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                bail!("Sesi dibatalkan");
            }
            std::thread::sleep(Duration::from_millis(350));
            if let Some(dev) = find_target_device(api, target_udid) {
                if dev.mux_config_value.is_some() {
                    mux_cfg = dev.mux_config_value;
                }
                if dev.qt_spec.is_some() {
                    info!(
                        "iPhone berhasil re-enumerasi dengan konfigurasi Dock Connector dalam {:.2}s",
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
        }
    };

    let qt = active_dev
        .qt_spec
        .ok_or_else(|| anyhow!("Interface QuickTime/Dock (0x2A) tidak ditemukan"))?;

    unsafe {
        let h = (api.usb_open)(active_dev.dev_ptr as *mut usb_device);
        if h.is_null() {
            bail!("Gagal membuka handle Dock Connector: {}", usb_err(api));
        }

        let mut guard = UsbDockHandleGuard {
            api,
            handle: h,
            claimed_iface: None,
            ep_out: None,
            mux_config_value: mux_cfg,
            device_audio_clock_ref: 0,
            reset_on_drop: true,
        };

        // Try claiming directly first in case Windows/usbmuxd already selected qt.config_value;
        // if that fails, explicitly switch configuration to qt.config_value and claim again.
        let mut claim_rc = (api.usb_claim_interface)(h, qt.interface_number as c_int);
        if claim_rc < 0 {
            let cfg_rc = (api.usb_set_configuration)(h, qt.config_value as c_int);
            debug!(
                "usb_set_configuration({}) => rc={} ({})",
                qt.config_value,
                cfg_rc,
                usb_err(api)
            );
            claim_rc = (api.usb_claim_interface)(h, qt.interface_number as c_int);
        }
        if claim_rc < 0 {
            bail!(
                "Gagal mengklaim interface Dock Connector #{} (cfg={}): {}",
                qt.interface_number,
                qt.config_value,
                usb_err(api)
            );
        }
        guard.claimed_iface = Some(qt.interface_number);

        if qt.alt_setting != 0 {
            let _ = (api.usb_set_altinterface)(h, qt.alt_setting as c_int);
        }

        // Clear any stale endpoint halt from previous sessions
        let _ = (api.usb_clear_halt)(h, qt.ep_in as c_uint);
        let _ = (api.usb_clear_halt)(h, qt.ep_out as c_uint);
        let _ = (api.usb_control_msg)(
            h,
            0x02,
            0x01,
            0,
            qt.ep_in as c_int,
            ptr::null_mut(),
            0,
            250,
        );
        let _ = (api.usb_control_msg)(
            h,
            0x02,
            0x01,
            0,
            qt.ep_out as c_int,
            ptr::null_mut(),
            0,
            250,
        );
        guard.ep_out = Some(qt.ep_out);

        info!(
            "USB Dock Connector siap: cfg={}, iface={}, ep_in=0x{:02X}, ep_out=0x{:02X}",
            qt.config_value, qt.interface_number, qt.ep_in, qt.ep_out
        );
        Ok((guard, qt))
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

/// Runs a DouWan-style USB **Dock Connector** (`Valeria` / QuickTime USB AV) mirroring session.
/// - Makes iOS route video & lossless 48 kHz LPCM stereo audio via **"Dock Connector"** instead of *Paired Computer*.
/// - Requires zero Developer Mode and zero Developer Disk Image (DDI).
pub fn run_usb_dock_session(
    udid: String,
    device_name: String,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    input_rx: Receiver<InputCommand>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Mengaktifkan mode Dock Connector untuk {device_name}..."
    )));
    let api = libusb0()?;
    let (mut guard, qt) = activate_and_claim_qt_interface(api, &udid, &stop)?;

    frames.set_control_status(false, "Dock Connector (View + Lossless Audio)");
    let _ = event_tx.send(BackendEvent::Connected {
        device_name,
        transport: ConnectionTransport::Usb,
        control_capable: false,
    });

    let result = run_dock_protocol_loop(
        api,
        &mut guard,
        qt,
        &frames,
        &audio,
        &input_rx,
        &stop,
    );

    audio.flush();
    frames.set_audio_active(false);
    result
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
    st: &mut DockProtocolState,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
) -> Result<()> {
    if data.len() < 4 {
        return Ok(());
    }
    let top_magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
    match top_magic {
        MAGIC_PING => {
            let ping = build_ping_packet();
            bulk_write_all(api, guard.handle, qt.ep_out, &ping)?;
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

                    // Request full Retina resolution (2576x1440 fits iPhone 14/15/16 Pro/Max crisp native output)
                    let hpd1 = build_hpd1_packet(2576.0, 1440.0);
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
                    let reply = build_og_or_stop_reply(corr_id);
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

fn drain_framed_packets(
    rx_buf: &mut Vec<u8>,
    rx_pos: &mut usize,
    api: &LibUsb0,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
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
        handle_dock_frame(&rx_buf[start..end], api, guard, qt, st, frames, audio)?;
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

fn run_dock_protocol_loop(
    api: &'static LibUsb0,
    guard: &mut UsbDockHandleGuard,
    qt: QtInterfaceSpec,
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

            while !stop.load(Ordering::Relaxed) {
                drain_inputs();
                let n = unsafe { reap_fn(contexts[slot], 80) };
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
                    // Request remains pending on nocancel timeout — keep same slot!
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

        // 2. Verify exact macOS QuickTime wire packet lengths, headers, and 48 kHz SKEW default
        assert_eq!(DockProtocolState::new().compute_skew(), 48_000.0);
        let hpd1 = build_hpd1_packet(1920.0, 1200.0);
        assert_eq!(hpd1.len(), 219);
        assert_eq!(&hpd1[4..8], &MAGIC_ASYN.to_le_bytes());
        assert_eq!(&hpd1[16..20], &ASYN_HPD1.to_le_bytes());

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
        let api = libusb0().expect("libusb0.dll must load");
        unsafe {
            let nb = (api.usb_find_busses)();
            let nd = (api.usb_find_devices)();
            println!("usb_find_busses={nb}, usb_find_devices={nd}");
            let mut bus = (api.usb_get_busses)();
            while !bus.is_null() {
                let d_ptr = ptr::addr_of!((*bus).devices).read_unaligned();
                println!("BUS {:p} devices_ptr={:p}", bus, d_ptr);
                let mut dev = d_ptr;
                while !dev.is_null() {
                    let fname_b = ptr::addr_of!((*dev).filename).read_unaligned();
                    let end = fname_b.iter().position(|&b| b == 0).unwrap_or(fname_b.len());
                    let fname = String::from_utf8_lossy(&fname_b[..end]);
                    let desc = ptr::addr_of!((*dev).descriptor).read_unaligned();
                    let vid = desc.idVendor;
                    let pid = desc.idProduct;
                    let ncfg = desc.bNumConfigurations;
                    let cfg_base = ptr::addr_of!((*dev).config).read_unaligned();
                    println!(
                        "  RAW DEV {:p}: file='{}' VID=0x{:04X} PID=0x{:04X} bNumConfigs={} cfg_ptr={:p}",
                        dev, fname, vid, pid, ncfg, cfg_base
                    );
                    if !cfg_base.is_null() {
                        for ci in 0..(ncfg as usize).min(8) {
                            let cp = cfg_base.add(ci);
                            let cval = ptr::addr_of!((*cp).bConfigurationValue).read_unaligned();
                            let nifc = ptr::addr_of!((*cp).bNumInterfaces).read_unaligned();
                            let ip = ptr::addr_of!((*cp).interface).read_unaligned();
                            println!("    CFG[{ci}]: val={cval} nIfaces={nifc} iface_ptr={:p}", ip);
                            if !ip.is_null() {
                                for ii in 0..(nifc as usize).min(16) {
                                    let ifp = ip.add(ii);
                                    let nalt = ptr::addr_of!((*ifp).num_altsetting).read_unaligned();
                                    let ap = ptr::addr_of!((*ifp).altsetting).read_unaligned();
                                    println!("      IFACE[{ii}]: num_alt={nalt} alt_ptr={:p}", ap);
                                    if !ap.is_null() && (0..=16).contains(&nalt) {
                                        for ai in 0..(nalt as usize) {
                                            let alt = ap.add(ai);
                                            let inum = ptr::addr_of!((*alt).bInterfaceNumber).read_unaligned();
                                            let anum = ptr::addr_of!((*alt).bAlternateSetting).read_unaligned();
                                            let icls = ptr::addr_of!((*alt).bInterfaceClass).read_unaligned();
                                            let isub = ptr::addr_of!((*alt).bInterfaceSubClass).read_unaligned();
                                            let nep = ptr::addr_of!((*alt).bNumEndpoints).read_unaligned();
                                            println!("        ALT[{ai}]: ifNum={inum} alt={anum} cls=0x{icls:02X} sub=0x{isub:02X} nEp={nep}");
                                        }
                                    }
                                }
                            }
                        }
                    }
                    dev = ptr::addr_of!((*dev).next).read_unaligned();
                }
                bus = ptr::addr_of!((*bus).next).read_unaligned();
            }
        }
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
                udid,
                "iPhone".into(),
                frames_bg,
                audio,
                ev_tx,
                in_rx,
                stop_bg,
            )
        });

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(6) {
            while let Ok(ev) = ev_rx.try_recv() {
                println!("EVENT: {ev:?}");
            }
            let st = frames.stats();
            if st.frames_received > 0 && start.elapsed() > Duration::from_secs(4) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        let st = frames.stats();
        println!(
            "=== LIVE DOCK CONNECTOR RESULT === frames={}, res={}x{}, fps={:.1}, bitrate={:.2} Mbps, audio={}, codec={}, transport={}",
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
        assert!(st.frames_received > 0, "Expected decoded Dock Connector video frames!");
    }
}
