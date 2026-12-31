//! Android Open Accessory (AOA 2.0) USB host transport — zero USB debugging (no ADB) required.
//!
//! When an Android device is plugged in via USB with USB Debugging **OFF**:
//! 1. If it already exposes a Google AOA Accessory PID (`18D1:2D00/2D01/2D04/2D05`), ScreenX
//!    claims the bulk IN/OUT endpoints directly via `libusb0.dll`.
//! 2. If it is a standard Android device bound to `libusb0`, ScreenX sends the standard AOA 2.0
//!    vendor control handshake (`51` GET_PROTOCOL → `52` SEND_STRING → `53` START), causing the
//!    phone to re-enumerate in Accessory Mode and automatically launch the companion
//!    **ScreenX Android** app (no Developer Options, no USB Debugging, no Wi-Fi).
//! 3. Over the AOA bulk pipe, both sides speak the compact `SXAM` binary framing carrying
//!    Annex-B H.264/HEVC video (decoded via ScreenX's in-process `avcodec` with GPU `D3D11VA`)
//!    and 48 kHz stereo `s16le` PCM game/system audio (played via native WASAPI).

use std::ffi::{c_int, c_uint};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::audio::AudioPlayer;
use crate::avcodec_dec::InProcessVideoDecoder;
use crate::state::{
    BackendEvent, ConnectionTransport, DiscoveredDevice, FrameStore, InputCommand, Rotation,
};
use crate::usb_dock::{LIBUSB0_ETIMEDOUT, LIBUSB0_SCAN_LOCK, LibUsb0, libusb0, usb_err};

/// Google's USB Vendor ID used by Android Open Accessory mode.
pub const GOOGLE_VID: u16 = 0x18D1;
pub const AOA_PID_ACCESSORY: u16 = 0x2D00;
pub const AOA_PID_ACCESSORY_ADB: u16 = 0x2D01;
pub const AOA_PID_AUDIO_ACCESSORY: u16 = 0x2D04;
pub const AOA_PID_AUDIO_ACCESSORY_ADB: u16 = 0x2D05;

/// Standard AOA 1.0 / 2.0 control requests on Endpoint 0.
pub const AOA_REQ_GET_PROTOCOL: u8 = 51;
pub const AOA_REQ_SEND_STRING: u8 = 52;
pub const AOA_REQ_START: u8 = 53;

/// Identifying strings matched by `android/app/src/main/res/xml/accessory_filter.xml`.
pub const AOA_MANUFACTURER: &str = "ScreenX";
pub const AOA_MODEL: &str = "ScreenX Mirror";
pub const AOA_DESCRIPTION: &str = "ScreenX Zero-Debugging USB Mirror";
pub const AOA_VERSION: &str = "1.0";
pub const AOA_URI: &str = "https://github.com/zh6xk/screenx/releases/latest";
pub const AOA_SERIAL: &str = "ScreenX-AOA-001";

/// Compact `SXAM` wire framing header (16 bytes, little-endian).
pub const WIRE_MAGIC: [u8; 4] = *b"SXAM";
pub const WIRE_HEADER_LEN: usize = 16;
pub const WIRE_MAX_PAYLOAD: usize = 8 * 1024 * 1024; // 8 MiB safety cap

// Phone -> Host packet kinds
pub const KIND_HELLO: u8 = 0x01;
pub const KIND_VIDEO_CONFIG: u8 = 0x02;
pub const KIND_VIDEO_FRAME: u8 = 0x03;
pub const KIND_AUDIO_PCM: u8 = 0x04;
pub const KIND_ROTATION: u8 = 0x05;
pub const KIND_KEEPALIVE: u8 = 0x06;

// Host -> Phone control packet kinds
pub const KIND_REQUEST_KEYFRAME: u8 = 0x81;
#[allow(dead_code)]
pub const KIND_SET_BITRATE: u8 = 0x82;
pub const KIND_STOP: u8 = 0x83;
pub const KIND_PING: u8 = 0x84;

#[allow(dead_code)]
pub const CODEC_H264: u8 = 0;
pub const CODEC_HEVC: u8 = 1;
pub const FLAG_KEYFRAME: u8 = 0x01;

/// USB Vendor IDs commonly used by Android OEMs (for AOA switching discovery).
pub const ANDROID_KNOWN_VIDS: &[u16] = &[
    GOOGLE_VID, // Google / Pixel / Nexus / AOA
    0x04E8,     // Samsung
    0x2717,     // Xiaomi / Redmi / POCO
    0x22D9,     // OPPO / Realme / OnePlus
    0x2A70,     // OnePlus
    0x2D95,     // Vivo / iQOO
    0x12D1,     // Huawei
    0x339B,     // Honor
    0x22B8,     // Motorola
    0x0FCE,     // Sony
    0x1004,     // LG
    0x0B05,     // ASUS
    0x0BB4,     // HTC
    0x0E8D,     // MediaTek / Infinix / Tecno / Itel / Nothing
    0x1782,     // Unisoc / Spreadtrum
    0x3463,     // Nothing
    0x17EF,     // Lenovo
    0x2B4C,     // ZUK
    0x2A45,     // Meizu
    0x19D2,     // ZTE / Nubia
    0x04DD,     // Sharp
];

/// Returns true when `(vid, pid)` is an Android device already enumerated in AOA Accessory mode.
#[inline]
pub fn is_aoa_accessory_pid(vid: u16, pid: u16) -> bool {
    vid == GOOGLE_VID
        && matches!(
            pid,
            AOA_PID_ACCESSORY
                | AOA_PID_ACCESSORY_ADB
                | AOA_PID_AUDIO_ACCESSORY
                | AOA_PID_AUDIO_ACCESSORY_ADB
        )
}

/// Returns true for known Android phone/tablet USB vendor IDs (excluding Apple `0x05AC`).
#[inline]
pub fn is_known_android_vid(vid: u16) -> bool {
    ANDROID_KNOWN_VIDS.contains(&vid)
}

/// JSON metadata sent by the companion Android app in `KIND_HELLO`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AndroidHello {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub android_version: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub refresh_hz: u32,
    #[serde(default)]
    pub codec: String,
}

/// Parsed `SXAM` frame emitted by [`WireFrameParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireFrame {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub pts_us: u32,
    pub payload: Vec<u8>,
}

/// Encodes one `SXAM` framed packet ready for USB bulk transmission.
pub fn encode_wire_frame(kind: u8, flags: u8, codec: u8, pts_us: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
    out.extend_from_slice(&WIRE_MAGIC);
    out.push(kind);
    out.push(flags);
    out.push(codec);
    out.push(0); // reserved
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&pts_us.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Streaming byte parser that reassembles `SXAM` frames across arbitrary USB bulk chunks
/// with an O(1) read cursor and magic resynchronization if any partial packet is lost on the bus.
pub struct WireFrameParser {
    buf: Vec<u8>,
    pos: usize,
}

impl Default for WireFrameParser {
    fn default() -> Self {
        Self::new()
    }
}

impl WireFrameParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64 * 1024),
            pos: 0,
        }
    }

    #[inline]
    fn compact_if_needed(&mut self) {
        if self.pos == 0 {
            return;
        }
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if self.buf.capacity() > 1024 * 1024 {
                self.buf.shrink_to(128 * 1024);
            }
        } else if self.pos >= 32 * 1024 {
            let rem = self.buf.len() - self.pos;
            self.buf.copy_within(self.pos.., 0);
            self.buf.truncate(rem);
            self.pos = 0;
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.pos > 0 && self.buf.len().saturating_add(bytes.len()) > WIRE_MAX_PAYLOAD {
            let rem = self.buf.len().saturating_sub(self.pos);
            self.buf.copy_within(self.pos.., 0);
            self.buf.truncate(rem);
            self.pos = 0;
        }
        // Hard cap prevents unbounded RAM growth on garbage or stalled oversized headers.
        const MAX_BUF: usize = WIRE_MAX_PAYLOAD * 2;
        if self.buf.len().saturating_add(bytes.len()) > MAX_BUF {
            let keep = (self.buf.len() - self.pos).min(3);
            let keep_start = self.buf.len() - keep;
            self.buf.copy_within(keep_start.., 0);
            self.buf.truncate(keep);
            self.pos = 0;
            if bytes.len() > MAX_BUF {
                let tail = &bytes[bytes.len() - 3..];
                self.buf.extend_from_slice(tail);
                return;
            }
        }
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_frame(&mut self) -> Option<WireFrame> {
        loop {
            let avail = self.buf.len().saturating_sub(self.pos);
            if avail < WIRE_HEADER_LEN {
                self.compact_if_needed();
                return None;
            }
            let slice = &self.buf[self.pos..];
            // Resync onto `SXAM` magic if needed
            if slice[..4] != WIRE_MAGIC {
                if let Some(rel) = slice.windows(4).position(|w| w == WIRE_MAGIC) {
                    self.pos += rel;
                    if self.buf.len() - self.pos < WIRE_HEADER_LEN {
                        self.compact_if_needed();
                        return None;
                    }
                } else {
                    // Retain up to 3 trailing bytes in case magic spans chunk boundary
                    let keep = avail.min(3);
                    self.pos = self.buf.len() - keep;
                    self.compact_if_needed();
                    return None;
                }
            }

            let hdr = &self.buf[self.pos..];
            let kind = hdr[4];
            let flags = hdr[5];
            let codec = hdr[6];
            let payload_len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
            let pts_us = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);

            if payload_len > WIRE_MAX_PAYLOAD {
                // Corrupt header: advance past magic and resync
                self.pos += 4;
                continue;
            }

            let total_len = WIRE_HEADER_LEN + payload_len;
            if self.buf.len() - self.pos < total_len {
                self.compact_if_needed();
                return None;
            }

            let payload = self.buf[self.pos + WIRE_HEADER_LEN..self.pos + total_len].to_vec();
            self.pos += total_len;
            self.compact_if_needed();
            return Some(WireFrame {
                kind,
                flags,
                codec,
                pts_us,
                payload,
            });
        }
    }
}

/// Converts raw little-endian `s16le` bytes into `i16` stereo samples (drops trailing odd byte).
fn bytes_to_i16_le(bytes: &[u8]) -> Vec<i16> {
    let pairs = bytes.len() / 2;
    let mut out = Vec::with_capacity(pairs);
    for chunk in bytes.as_chunks::<2>().0 {
        out.push(i16::from_le_bytes(*chunk));
    }
    out
}

fn map_rotation_byte(code: u8) -> Rotation {
    match code {
        1 => Rotation::Deg90,
        2 => Rotation::Deg180,
        3 => Rotation::Deg270,
        _ => Rotation::Deg0,
    }
}

// ============================================================================
// libusb-win32 AOA Host Transport (Zero USB Debugging)
// ============================================================================

#[repr(C, packed)]
struct UsbDeviceDescriptorRaw {
    b_length: u8,
    b_descriptor_type: u8,
    bcd_usb: u16,
    b_device_class: u8,
    b_device_sub_class: u8,
    b_device_protocol: u8,
    b_max_packet_size0: u8,
    id_vendor: u16,
    id_product: u16,
    bcd_device: u16,
    i_manufacturer: u8,
    i_product: u8,
    i_serial_number: u8,
    b_num_configurations: u8,
}

#[repr(C, packed)]
struct UsbEndpointDescriptorRaw {
    b_length: u8,
    b_descriptor_type: u8,
    b_endpoint_address: u8,
    bm_attributes: u8,
    w_max_packet_size: u16,
    b_interval: u8,
    b_refresh: u8,
    b_synch_address: u8,
    extra: *mut u8,
    extra_len: c_int,
}

#[repr(C, packed)]
struct UsbInterfaceDescriptorRaw {
    b_length: u8,
    b_descriptor_type: u8,
    b_interface_number: u8,
    b_alternate_setting: u8,
    b_num_endpoints: u8,
    b_interface_class: u8,
    b_interface_sub_class: u8,
    b_interface_protocol: u8,
    i_interface: u8,
    endpoint: *mut UsbEndpointDescriptorRaw,
    extra: *mut u8,
    extra_len: c_int,
}

#[repr(C, packed)]
struct UsbInterfaceRaw {
    altsetting: *mut UsbInterfaceDescriptorRaw,
    num_altsetting: c_int,
}

#[repr(C, packed)]
struct UsbConfigDescriptorRaw {
    b_length: u8,
    b_descriptor_type: u8,
    w_total_length: u16,
    b_num_interfaces: u8,
    b_configuration_value: u8,
    i_configuration: u8,
    bm_attributes: u8,
    max_power: u8,
    interface: *mut UsbInterfaceRaw,
    extra: *mut u8,
    extra_len: c_int,
}

#[repr(C, packed)]
struct UsbDeviceRaw {
    next: *mut UsbDeviceRaw,
    prev: *mut UsbDeviceRaw,
    filename: [u8; 512],
    bus: *mut std::ffi::c_void,
    descriptor: UsbDeviceDescriptorRaw,
    config: *mut UsbConfigDescriptorRaw,
    dev: *mut std::ffi::c_void,
    devnum: u8,
    num_children: u8,
    children: *mut *mut UsbDeviceRaw,
}

#[repr(C, packed)]
struct UsbBusRaw {
    next: *mut UsbBusRaw,
    prev: *mut UsbBusRaw,
    dirname: [u8; 512],
    devices: *mut UsbDeviceRaw,
    location: u32,
    root_dev: *mut UsbDeviceRaw,
}

struct AoaEndpoints {
    config_value: u8,
    interface_number: u8,
    ep_in: u8,
    ep_out: u8,
}

unsafe fn find_aoa_bulk_endpoints(dev: *mut UsbDeviceRaw) -> Option<AoaEndpoints> {
    if dev.is_null() {
        return None;
    }
    let num_cfg = unsafe { (*dev).descriptor.b_num_configurations } as usize;
    let cfgs = unsafe { (*dev).config };
    if cfgs.is_null() || num_cfg == 0 {
        return None;
    }
    for c_idx in 0..num_cfg {
        let cfg = unsafe { &*cfgs.add(c_idx) };
        let ifaces = cfg.interface;
        let num_ifaces = cfg.b_num_interfaces as usize;
        if ifaces.is_null() {
            continue;
        }
        // Interface 0 is always the AOA bulk accessory interface per Android spec
        for i_idx in 0..num_ifaces {
            let iface = unsafe { &*ifaces.add(i_idx) };
            if iface.altsetting.is_null() || iface.num_altsetting <= 0 {
                continue;
            }
            let alt = unsafe { &*iface.altsetting };
            if alt.endpoint.is_null() || alt.b_num_endpoints < 2 {
                continue;
            }
            let mut ep_in: Option<u8> = None;
            let mut ep_out: Option<u8> = None;
            for e_idx in 0..(alt.b_num_endpoints as usize) {
                let ep = unsafe { &*alt.endpoint.add(e_idx) };
                // Bulk transfer type == 0x02
                if (ep.bm_attributes & 0x03) != 0x02 {
                    continue;
                }
                if (ep.b_endpoint_address & 0x80) != 0 {
                    ep_in.get_or_insert(ep.b_endpoint_address);
                } else {
                    ep_out.get_or_insert(ep.b_endpoint_address);
                }
            }
            if let (Some(ei), Some(eo)) = (ep_in, ep_out) {
                return Some(AoaEndpoints {
                    config_value: cfg.b_configuration_value,
                    interface_number: alt.b_interface_number,
                    ep_in: ei,
                    ep_out: eo,
                });
            }
        }
    }
    None
}

unsafe fn read_usb_string(api: &LibUsb0, handle: *mut std::ffi::c_void, idx: u8) -> String {
    if idx == 0 || handle.is_null() {
        return String::new();
    }
    let mut buf = [0i8; 256];
    let n = unsafe { (api.usb_get_string_simple)(handle, idx as c_int, buf.as_mut_ptr(), 255) };
    if n <= 0 {
        return String::new();
    }
    let bytes: Vec<u8> = buf[..n as usize].iter().map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

/// Executes the standard AOA 2.0 vendor control handshake (`51` -> `52` -> `53`).
unsafe fn send_aoa_switch_handshake(api: &LibUsb0, handle: *mut std::ffi::c_void) -> Result<u16> {
    let mut proto_buf = [0u8; 2];
    let rc = unsafe {
        (api.usb_control_msg)(
            handle,
            0xC0, // IN | VENDOR | DEVICE
            AOA_REQ_GET_PROTOCOL as c_int,
            0,
            0,
            proto_buf.as_mut_ptr(),
            2,
            1000,
        )
    };
    if rc < 2 {
        bail!(
            "Perangkat Android tidak merespons AOA GET_PROTOCOL (rc={rc}, {})",
            usb_err(api)
        );
    }
    let proto = u16::from_le_bytes(proto_buf);
    if proto < 1 {
        bail!("Versi protokol AOA tidak didukung: {proto}");
    }

    let strings: [(c_int, &str); 6] = [
        (0, AOA_MANUFACTURER),
        (1, AOA_MODEL),
        (2, AOA_DESCRIPTION),
        (3, AOA_VERSION),
        (4, AOA_URI),
        (5, AOA_SERIAL),
    ];
    for (idx, val) in strings {
        let mut bytes = val.as_bytes().to_vec();
        bytes.push(0); // null-terminated C string per AOA spec
        let s_rc = unsafe {
            (api.usb_control_msg)(
                handle,
                0x40, // OUT | VENDOR | DEVICE
                AOA_REQ_SEND_STRING as c_int,
                0,
                idx,
                bytes.as_mut_ptr(),
                bytes.len() as c_int,
                1000,
            )
        };
        if s_rc < 0 {
            bail!(
                "AOA SEND_STRING idx={idx} gagal (rc={s_rc}, {})",
                usb_err(api)
            );
        }
    }

    let start_rc = unsafe {
        (api.usb_control_msg)(
            handle,
            0x40, // OUT | VENDOR | DEVICE
            AOA_REQ_START as c_int,
            0,
            0,
            std::ptr::null_mut(),
            0,
            1000,
        )
    };
    if start_rc < 0 {
        bail!(
            "AOA START gagal (rc={start_rc}, {})",
            usb_err(api)
        );
    }
    Ok(proto)
}

/// Scans `libusb0` devices for Android phones already in AOA Accessory mode (`18D1:2D00/2D01/2D04/2D05`)
/// or known Android devices currently accessible via `libusb0` for automatic AOA switching.
pub fn discover_aoa_devices() -> Vec<DiscoveredDevice> {
    let Ok(api) = libusb0() else {
        return Vec::new();
    };
    let _guard = LIBUSB0_SCAN_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let mut out = Vec::new();
    unsafe {
        (api.usb_find_busses)();
        (api.usb_find_devices)();
        let mut bus = (api.usb_get_busses)().cast::<UsbBusRaw>();
        while !bus.is_null() {
            let mut dev = (*bus).devices;
            while !dev.is_null() {
                let vid = (*dev).descriptor.id_vendor;
                let pid = (*dev).descriptor.id_product;
                if is_aoa_accessory_pid(vid, pid) || (vid != 0x05AC && is_known_android_vid(vid)) {
                    let is_aoa = is_aoa_accessory_pid(vid, pid);
                    let mut serial = String::new();
                    let mut product = String::new();
                    let h = (api.usb_open)(dev.cast());
                    if !h.is_null() {
                        serial = read_usb_string(api, h, (*dev).descriptor.i_serial_number);
                        product = read_usb_string(api, h, (*dev).descriptor.i_product);
                        (api.usb_close)(h);
                    }
                    let id = if !serial.is_empty() {
                        format!("AOA-{serial}")
                    } else {
                        format!("AOA-{vid:04X}-{pid:04X}")
                    };
                    let name = if !product.is_empty() {
                        product
                    } else {
                        "Android Device".to_string()
                    };
                    if !out.iter().any(|d: &DiscoveredDevice| d.id == id) {
                        out.push(DiscoveredDevice {
                            id,
                            name,
                            model: if is_aoa {
                                "Android USB (AOA Ready)".to_string()
                            } else {
                                "Android USB (No Debugging)".to_string()
                            },
                            ios_version: if is_aoa {
                                "AOA 2.0".to_string()
                            } else {
                                "USB Switch".to_string()
                            },
                            transport: ConnectionTransport::AndroidUsb,
                            paired: is_aoa,
                            needs_driver_install: false,
                            usb_pid: Some(pid),
                            usb_vid: Some(vid),
                        });
                    }
                }
                dev = (*dev).next;
            }
            bus = (*bus).next;
        }
    }
    out
}

unsafe fn find_aoa_or_android_device(
    api: &LibUsb0,
    target_id: &str,
) -> Option<(*mut UsbDeviceRaw, u16, u16, bool)> {
    unsafe {
        (api.usb_find_busses)();
        (api.usb_find_devices)();
        let mut bus = (api.usb_get_busses)().cast::<UsbBusRaw>();
        let mut fallback: Option<(*mut UsbDeviceRaw, u16, u16, bool)> = None;
        while !bus.is_null() {
            let mut dev = (*bus).devices;
            while !dev.is_null() {
                let vid = (*dev).descriptor.id_vendor;
                let pid = (*dev).descriptor.id_product;
                let is_aoa = is_aoa_accessory_pid(vid, pid);
                if is_aoa || (vid != 0x05AC && is_known_android_vid(vid)) {
                    let h = (api.usb_open)(dev.cast());
                    let serial = if !h.is_null() {
                        let s = read_usb_string(api, h, (*dev).descriptor.i_serial_number);
                        (api.usb_close)(h);
                        s
                    } else {
                        String::new()
                    };
                    let dev_id = if !serial.is_empty() {
                        format!("AOA-{serial}")
                    } else {
                        format!("AOA-{vid:04X}-{pid:04X}")
                    };
                    if target_id.is_empty() || dev_id == target_id {
                        return Some((dev, vid, pid, is_aoa));
                    }
                    if is_aoa && fallback.is_none() {
                        fallback = Some((dev, vid, pid, true));
                    }
                }
                dev = (*dev).next;
            }
            bus = (*bus).next;
        }
        fallback
    }
}

/// Runs a full Android AOA 2.0 mirroring session (zero USB debugging / no ADB).
#[allow(clippy::too_many_arguments)]
pub fn run_android_aoa_session(
    target_id: String,
    initial_name: String,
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

    let api = libusb0()?;
    let _ = event_tx.send(BackendEvent::StatusMessage(
        "Connecting Android USB (AOA 2.0, no debugging)...".to_string(),
    ));

    // Step 1: Locate device; if not yet in AOA Accessory mode, send 51 -> 52 -> 53 handshake
    let mut found_aoa = false;
    {
        let _guard = LIBUSB0_SCAN_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((dev, vid, pid, is_aoa)) =
            unsafe { find_aoa_or_android_device(api, &target_id) }
        {
            if is_aoa {
                found_aoa = true;
            } else {
                let h = unsafe { (api.usb_open)(dev.cast()) };
                if h.is_null() {
                    bail!("Gagal membuka perangkat Android {:04X}:{:04X}", vid, pid);
                }
                let res = unsafe { send_aoa_switch_handshake(api, h) };
                unsafe {
                    (api.usb_close)(h);
                }
                let proto = res?;
                info!(
                    "AOA handshake sukses (proto={proto}) untuk {:04X}:{:04X}; menunggu re-enumerasi 18D1:2D00...",
                    vid, pid
                );
                let _ = event_tx.send(BackendEvent::StatusMessage(
                    "Switching Android to USB Accessory mode...".to_string(),
                ));
            }
        }
    }

    // Step 2: Wait up to 6s for Android to re-enumerate under `18D1:2D00/2D01/2D04/2D05`
    let started_wait = Instant::now();
    let deadline = started_wait + Duration::from_secs(if found_aoa { 1 } else { 6 });
    let mut opened_handle: Option<(*mut std::ffi::c_void, AoaEndpoints)> = None;
    while !stop.load(Ordering::Acquire) {
        {
            let _guard = LIBUSB0_SCAN_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let match_id = if started_wait.elapsed() < Duration::from_secs(3) {
                target_id.as_str()
            } else {
                ""
            };
            if let Some((dev, _vid, pid, true)) = unsafe { find_aoa_or_android_device(api, match_id) }
                && let Some(eps) = unsafe { find_aoa_bulk_endpoints(dev) }
            {
                let h = unsafe { (api.usb_open)(dev.cast()) };
                if !h.is_null() {
                    unsafe {
                        let _ = (api.usb_set_configuration)(h, eps.config_value as c_int);
                        let claim_rc =
                            (api.usb_claim_interface)(h, eps.interface_number as c_int);
                        if claim_rc == 0 {
                            let _ = (api.usb_clear_halt)(h, eps.ep_in as c_uint);
                            let _ = (api.usb_clear_halt)(h, eps.ep_out as c_uint);
                            info!(
                                "Android AOA accessory terbuka (PID=0x{pid:04X}, iface={}, ep_in=0x{:02X}, ep_out=0x{:02X})",
                                eps.interface_number, eps.ep_in, eps.ep_out
                            );
                            opened_handle = Some((h, eps));
                            break;
                        }
                        debug!("AOA claim_interface gagal rc={claim_rc}: {}", usb_err(api));
                        (api.usb_close)(h);
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "Menunggu perangkat Android mode AOA (18D1:2D00/2D01). Pastikan driver USB AOA terpasang dan aplikasi ScreenX Android dibuka."
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let Some((handle, eps)) = opened_handle else {
        return Ok(());
    };

    struct AoaGuard {
        api: &'static LibUsb0,
        handle: *mut std::ffi::c_void,
        iface: u8,
        ep_out: u8,
    }
    impl Drop for AoaGuard {
        fn drop(&mut self) {
            let stop_pkt = encode_wire_frame(KIND_STOP, 0, 0, 0, &[]);
            unsafe {
                let _ = (self.api.usb_bulk_write)(
                    self.handle,
                    self.ep_out as c_int,
                    stop_pkt.as_ptr() as *mut u8,
                    stop_pkt.len() as c_int,
                    100,
                );
                let _ = (self.api.usb_release_interface)(self.handle, self.iface as c_int);
                (self.api.usb_close)(self.handle);
            }
        }
    }
    let guard = AoaGuard {
        api,
        handle,
        iface: eps.interface_number,
        ep_out: eps.ep_out,
    };

    // Prompt companion app to start streaming with an immediate keyframe
    let ping_pkt = encode_wire_frame(KIND_PING, 0, 0, 0, &[]);
    let key_pkt = encode_wire_frame(KIND_REQUEST_KEYFRAME, 0, 0, 0, &[]);
    unsafe {
        let _ = (guard.api.usb_bulk_write)(
            guard.handle,
            guard.ep_out as c_int,
            ping_pkt.as_ptr() as *mut u8,
            ping_pkt.len() as c_int,
            250,
        );
        let _ = (guard.api.usb_bulk_write)(
            guard.handle,
            guard.ep_out as c_int,
            key_pkt.as_ptr() as *mut u8,
            key_pkt.len() as c_int,
            250,
        );
    }

    let mut device_name = initial_name;
    let mut connected_sent = false;
    let mut decoder: Option<InProcessVideoDecoder> = None;
    let mut decoder_is_h264: Option<bool> = None;
    let mut cached_params: Vec<u8> = Vec::new();
    let mut parser = WireFrameParser::new();
    let mut consecutive_errors: u32 = 0;
    let mut last_rx = Instant::now();
    let mut last_recovery_ping = Instant::now();
    let mut last_kf_req = Instant::now() - Duration::from_secs(5);
    let mut stat_start = Instant::now();
    let mut stat_bytes: u64 = 0;
    let mut stat_frames: u64 = 0;

    let _ = event_tx.send(BackendEvent::StatusMessage(
        "Waiting for ScreenX Android app on phone (Allow USB Accessory)...".to_string(),
    ));

    let send_ctrl = |kind: u8| {
        let pkt = encode_wire_frame(kind, 0, 0, 0, &[]);
        unsafe {
            let _ = (guard.api.usb_bulk_write)(
                guard.handle,
                guard.ep_out as c_int,
                pkt.as_ptr() as *mut u8,
                pkt.len() as c_int,
                80,
            );
        }
    };

    let drain_parser = |parser: &mut WireFrameParser,
                            device_name: &mut String,
                            connected_sent: &mut bool,
                            decoder: &mut Option<InProcessVideoDecoder>,
                            decoder_is_h264: &mut Option<bool>,
                            cached_params: &mut Vec<u8>,
                            stat_frames: &mut u64,
                            last_kf_req: &mut Instant| {
        let was_awaiting_kf = decoder.as_ref().is_some_and(|d| d.is_awaiting_keyframe());
        while let Some(frame) = parser.next_frame() {
            process_wire_frame(
                frame,
                &frames,
                &audio,
                &event_tx,
                device_name,
                connected_sent,
                decoder,
                decoder_is_h264,
                cached_params,
                stat_frames,
            );
        }
        let now_awaiting_kf = decoder.as_ref().is_some_and(|d| d.is_awaiting_keyframe());
        if now_awaiting_kf
            && !was_awaiting_kf
            && last_kf_req.elapsed() >= Duration::from_millis(500)
        {
            *last_kf_req = Instant::now();
            send_ctrl(KIND_REQUEST_KEYFRAME);
        }
    };

    // Prefer an 8-slot Async USB Bulk Ring (8 × 16 KB, matching Android f_accessory's 16 KB
    // transfers) so Windows xHCI always keeps IN URBs queued and Android out.write() never stalls.
    if let (Some(setup_fn), Some(submit_fn), Some(reap_fn), Some(cancel_fn), Some(free_fn)) = (
        guard.api.usb_bulk_setup_async,
        guard.api.usb_submit_async,
        guard.api.usb_reap_async_nocancel,
        guard.api.usb_cancel_async,
        guard.api.usb_free_async,
    ) {
        const URB_COUNT: usize = 8;
        const URB_BUF_SIZE: usize = 16 * 1024;
        let mut contexts: [*mut std::ffi::c_void; URB_COUNT] = [std::ptr::null_mut(); URB_COUNT];
        let mut buffers: Vec<Vec<u8>> = (0..URB_COUNT).map(|_| vec![0u8; URB_BUF_SIZE]).collect();
        let mut slot_submitted = [false; URB_COUNT];
        let mut setup_ok = true;
        unsafe {
            for ctx in &mut contexts {
                if setup_fn(guard.handle, ctx, eps.ep_in) < 0 || ctx.is_null() {
                    setup_ok = false;
                    break;
                }
            }
        }
        if setup_ok {
            info!("Menggunakan 8-slot Async USB Bulk Ring (8x16KB) untuk Android AOA");
            unsafe {
                for i in 0..URB_COUNT {
                    if submit_fn(contexts[i], buffers[i].as_mut_ptr(), URB_BUF_SIZE as c_int) >= 0 {
                        slot_submitted[i] = true;
                    }
                }
            }
            let mut slot = 0usize;
            while !stop.load(Ordering::Acquire) {
                while let Ok(_cmd) = input_rx.try_recv() {}

                if !slot_submitted[slot] {
                    let s_rc = unsafe {
                        submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        )
                    };
                    slot_submitted[slot] = s_rc >= 0;
                    if !slot_submitted[slot] {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                }

                let n = unsafe { reap_fn(contexts[slot], 60) };
                if n > 0 {
                    slot_submitted[slot] = false;
                    consecutive_errors = 0;
                    last_rx = Instant::now();
                    stat_bytes += n as u64;
                    parser.push(&buffers[slot][..n as usize]);
                    let s_rc = unsafe {
                        submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            URB_BUF_SIZE as c_int,
                        )
                    };
                    slot_submitted[slot] = s_rc >= 0;
                    slot = (slot + 1) % URB_COUNT;

                    // Burst-reap any additional already-completed URBs (0ms poll) so large IDR
                    // keyframes spanning multiple 16 KB chunks assemble instantaneously in one pass.
                    for _ in 1..URB_COUNT {
                        if !slot_submitted[slot] {
                            break;
                        }
                        let n_more = unsafe { reap_fn(contexts[slot], 0) };
                        if n_more > 0 {
                            slot_submitted[slot] = false;
                            stat_bytes += n_more as u64;
                            parser.push(&buffers[slot][..n_more as usize]);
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

                    drain_parser(
                        &mut parser,
                        &mut device_name,
                        &mut connected_sent,
                        &mut decoder,
                        &mut decoder_is_h264,
                        &mut cached_params,
                        &mut stat_frames,
                        &mut last_kf_req,
                    );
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
                    // Only send recovery PING + KEYFRAME when USB IN is genuinely silent (>= 4s),
                    // never blocking the active streaming loop with periodic 2s writes!
                    if last_rx.elapsed() >= Duration::from_secs(4)
                        && last_recovery_ping.elapsed() >= Duration::from_secs(3)
                    {
                        last_recovery_ping = Instant::now();
                        send_ctrl(KIND_PING);
                        send_ctrl(KIND_REQUEST_KEYFRAME);
                    }
                    continue;
                } else {
                    slot_submitted[slot] = false;
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= 6 {
                        warn!("Android AOA async bulk read error ({n}): {}", usb_err(guard.api));
                        break;
                    }
                    unsafe {
                        for i in 0..URB_COUNT {
                            if !contexts[i].is_null() {
                                let _ = cancel_fn(contexts[i]);
                            }
                            slot_submitted[i] = false;
                        }
                        let _ = (guard.api.usb_clear_halt)(guard.handle, eps.ep_in as c_uint);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    unsafe {
                        for i in 0..URB_COUNT {
                            if submit_fn(
                                contexts[i],
                                buffers[i].as_mut_ptr(),
                                URB_BUF_SIZE as c_int,
                            ) >= 0
                            {
                                slot_submitted[i] = true;
                            }
                        }
                    }
                    slot = 0;
                    continue;
                }

                if stat_start.elapsed() >= Duration::from_secs(15) {
                    let secs = stat_start.elapsed().as_secs_f64().max(0.001);
                    let mbps = (stat_bytes as f64 * 8.0) / (secs * 1_000_000.0);
                    let fps = stat_frames as f64 / secs;
                    info!("Android AOA stats: {mbps:.2} Mbps, {fps:.1} fps, device={device_name}");
                    stat_start = Instant::now();
                    stat_bytes = 0;
                    stat_frames = 0;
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
            if let Some(mut dec) = decoder.take() {
                dec.stop_and_join();
            }
            audio.flush();
            return Ok(());
        } else {
            unsafe {
                for ctx in &mut contexts {
                    if !ctx.is_null() {
                        let _ = free_fn(ctx);
                    }
                }
            }
        }
    }

    // Fallback synchronous loop when libusb0 async symbols are unavailable
    let mut read_buf = vec![0u8; 16 * 1024];
    while !stop.load(Ordering::Acquire) {
        while let Ok(_cmd) = input_rx.try_recv() {}

        let n = unsafe {
            (guard.api.usb_bulk_read)(
                guard.handle,
                eps.ep_in as c_int,
                read_buf.as_mut_ptr(),
                read_buf.len() as c_int,
                60,
            )
        };
        if n == LIBUSB0_ETIMEDOUT {
            if last_rx.elapsed() >= Duration::from_secs(4)
                && last_recovery_ping.elapsed() >= Duration::from_secs(3)
            {
                last_recovery_ping = Instant::now();
                send_ctrl(KIND_PING);
                send_ctrl(KIND_REQUEST_KEYFRAME);
            }
            continue;
        }
        if n < 0 {
            consecutive_errors = consecutive_errors.saturating_add(1);
            if consecutive_errors >= 8 {
                warn!("Android AOA bulk read error ({n}): {}", usb_err(guard.api));
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
            continue;
        }
        consecutive_errors = 0;
        if n == 0 {
            continue;
        }

        last_rx = Instant::now();
        stat_bytes += n as u64;
        parser.push(&read_buf[..n as usize]);
        drain_parser(
            &mut parser,
            &mut device_name,
            &mut connected_sent,
            &mut decoder,
            &mut decoder_is_h264,
            &mut cached_params,
            &mut stat_frames,
            &mut last_kf_req,
        );

        if stat_start.elapsed() >= Duration::from_secs(15) {
            let secs = stat_start.elapsed().as_secs_f64().max(0.001);
            let mbps = (stat_bytes as f64 * 8.0) / (secs * 1_000_000.0);
            let fps = stat_frames as f64 / secs;
            info!("Android AOA stats: {mbps:.2} Mbps, {fps:.1} fps, device={device_name}");
            stat_start = Instant::now();
            stat_bytes = 0;
            stat_frames = 0;
        }
    }

    if let Some(mut dec) = decoder.take() {
        dec.stop_and_join();
    }
    audio.flush();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_wire_frame(
    frame: WireFrame,
    frames: &Arc<FrameStore>,
    audio: &Arc<AudioPlayer>,
    event_tx: &Sender<BackendEvent>,
    device_name: &mut String,
    connected_sent: &mut bool,
    decoder: &mut Option<InProcessVideoDecoder>,
    decoder_is_h264: &mut Option<bool>,
    cached_params: &mut Vec<u8>,
    stat_frames: &mut u64,
) {
    match frame.kind {
        KIND_HELLO => {
            if let Ok(hello) = serde_json::from_slice::<AndroidHello>(&frame.payload)
                && !hello.name.trim().is_empty()
            {
                *device_name = hello.name.trim().to_string();
                info!(
                    "Android HELLO: name='{}' model='{}' os={} {}x{}@{}Hz codec={}",
                    hello.name,
                    hello.model,
                    hello.android_version,
                    hello.width,
                    hello.height,
                    hello.refresh_hz,
                    hello.codec
                );
            }
            if !*connected_sent {
                *connected_sent = true;
                let _ = event_tx.send(BackendEvent::Connected {
                    device_name: device_name.clone(),
                    transport: ConnectionTransport::AndroidUsb,
                });
            }
        }
        KIND_VIDEO_CONFIG | KIND_VIDEO_FRAME => {
            if !*connected_sent {
                *connected_sent = true;
                let _ = event_tx.send(BackendEvent::Connected {
                    device_name: device_name.clone(),
                    transport: ConnectionTransport::AndroidUsb,
                });
            }
            let is_h264 = frame.codec != CODEC_HEVC;
            let config_changed = frame.kind == KIND_VIDEO_CONFIG
                && !cached_params.is_empty()
                && cached_params != &frame.payload;
            if *decoder_is_h264 != Some(is_h264) || config_changed {
                if config_changed {
                    info!("Android video config changed (rotation/resize); refreshing decoder cleanly");
                }
                if let Some(mut old) = decoder.take() {
                    old.stop_and_join();
                }
                *decoder_is_h264 = None;
                match InProcessVideoDecoder::spawn(
                    Arc::clone(frames),
                    "Android USB".to_string(),
                    is_h264,
                    false, // 4:2:0 so GPU D3D11VA hardware decode activates automatically
                    None,
                ) {
                    Ok(dec) => {
                        *decoder = Some(dec);
                        *decoder_is_h264 = Some(is_h264);
                    }
                    Err(e) => {
                        warn!("Gagal membuka decoder video Android: {e:#}");
                        return;
                    }
                }
            }
            if let Some(dec) = decoder.as_mut() {
                if frame.kind == KIND_VIDEO_CONFIG {
                    cached_params.clear();
                    cached_params.extend_from_slice(&frame.payload);
                    let _ = dec.push_nal_reliable(frame.payload);
                } else {
                    let is_key = (frame.flags & FLAG_KEYFRAME) != 0;
                    frames.record_received_bytes(frame.payload.len());
                    let _ = dec.push_nal_nonblocking(frame.payload, is_key, cached_params);
                    *stat_frames += 1;
                }
            }
        }
        KIND_AUDIO_PCM => {
            let samples = bytes_to_i16_le(&frame.payload);
            if !samples.is_empty() {
                audio.push_pcm_i16_stereo_at_rate(&samples, 48_000);
            }
        }
        KIND_ROTATION => {
            if let Some(&rot_code) = frame.payload.first() {
                let rot = map_rotation_byte(rot_code);
                frames.report_cvo_rotation(rot);
            }
        }
        KIND_KEEPALIVE => {}
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aoa_pid_and_vendor_helpers() {
        assert!(is_aoa_accessory_pid(GOOGLE_VID, AOA_PID_ACCESSORY));
        assert!(is_aoa_accessory_pid(GOOGLE_VID, AOA_PID_ACCESSORY_ADB));
        assert!(is_aoa_accessory_pid(GOOGLE_VID, AOA_PID_AUDIO_ACCESSORY));
        assert!(is_aoa_accessory_pid(GOOGLE_VID, AOA_PID_AUDIO_ACCESSORY_ADB));
        assert!(!is_aoa_accessory_pid(0x05AC, 0x12A8));
        assert!(is_known_android_vid(0x04E8)); // Samsung
        assert!(is_known_android_vid(0x2717)); // Xiaomi
        assert!(is_known_android_vid(0x22D9)); // OPPO/Realme
        assert!(!is_known_android_vid(0x05AC)); // Apple
        assert_eq!(AOA_URI, "https://github.com/zh6xk/screenx/releases/latest");
    }

    #[test]
    fn test_aoa_wire_codec_roundtrip_and_resync() {
        let mut parser = WireFrameParser::new();

        // Feed garbage prefix + split frame across arbitrary chunk boundaries
        let hello_json = br#"{"name":"Pixel 9","model":"tokay","android_version":"15","width":1080,"height":2424,"refresh_hz":120,"codec":"h264"}"#;
        let p1 = encode_wire_frame(KIND_HELLO, 0, CODEC_H264, 0, hello_json);
        let p2 = encode_wire_frame(KIND_AUDIO_PCM, 0, 0, 21_333, &[0x01, 0x00, 0xFE, 0xFF]);

        let mut stream = vec![0xDE, 0xAD, 0xBE, 0xEF];
        stream.extend_from_slice(&p1);
        stream.extend_from_slice(&p2);

        parser.push(&stream[..7]);
        assert!(parser.next_frame().is_none());
        parser.push(&stream[7..]);

        let f1 = parser.next_frame().expect("HELLO frame");
        assert_eq!(f1.kind, KIND_HELLO);
        let parsed: AndroidHello = serde_json::from_slice(&f1.payload).unwrap();
        assert_eq!(parsed.name, "Pixel 9");
        assert_eq!(parsed.refresh_hz, 120);

        let f2 = parser.next_frame().expect("AUDIO frame");
        assert_eq!(f2.kind, KIND_AUDIO_PCM);
        assert_eq!(f2.pts_us, 21_333);
        assert_eq!(bytes_to_i16_le(&f2.payload), vec![1, -2]);
        assert!(parser.next_frame().is_none());
    }

    #[test]
    fn test_aoa_malformed_oversize_header_recovers_cleanly() {
        let mut parser = WireFrameParser::new();
        let mut bad = Vec::new();
        bad.extend_from_slice(&WIRE_MAGIC);
        bad.push(KIND_VIDEO_FRAME);
        bad.push(0);
        bad.push(CODEC_H264);
        bad.push(0);
        bad.extend_from_slice(&(u32::MAX).to_le_bytes()); // exceeds 8 MiB cap
        bad.extend_from_slice(&0u32.to_le_bytes());
        let good = encode_wire_frame(KIND_KEEPALIVE, 0, 0, 42, &[]);
        bad.extend_from_slice(&good);

        parser.push(&bad);
        let f = parser.next_frame().expect("resynced KEEPALIVE");
        assert_eq!(f.kind, KIND_KEEPALIVE);
        assert_eq!(f.pts_us, 42);
    }

    #[test]
    fn test_aoa_parser_caps_unbounded_garbage_buffer() {
        let mut parser = WireFrameParser::new();
        let chunk = vec![0xAAu8; 1024 * 1024]; // 1 MiB garbage
        for _ in 0..20 {
            parser.push(&chunk);
        }
        assert!(parser.buf.len() <= WIRE_MAX_PAYLOAD * 2);
        let good = encode_wire_frame(KIND_KEEPALIVE, 0, 0, 99, &[]);
        parser.push(&good);
        let f = parser.next_frame().expect("recovers after cap");
        assert_eq!(f.kind, KIND_KEEPALIVE);
        assert_eq!(f.pts_us, 99);
    }

    #[test]
    fn test_aoa_parser_cursor_compaction_many_frames() {
        let mut parser = WireFrameParser::new();
        let payload = vec![0x5Au8; 1024];
        let mut batch = Vec::new();
        for i in 0u32..120 {
            batch.extend_from_slice(&encode_wire_frame(
                KIND_VIDEO_FRAME,
                if i == 0 { FLAG_KEYFRAME } else { 0 },
                CODEC_H264,
                i,
                &payload,
            ));
        }
        let mut parsed_count = 0u32;
        for chunk in batch.chunks(16 * 1024) {
            parser.push(chunk);
            while let Some(f) = parser.next_frame() {
                assert_eq!(f.pts_us, parsed_count);
                assert_eq!(f.payload.len(), 1024);
                parsed_count += 1;
            }
        }
        assert_eq!(parsed_count, 120);
        assert_eq!(parser.pos, 0);
        assert!(parser.buf.is_empty());
    }
}
