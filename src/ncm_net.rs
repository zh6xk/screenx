//! Userspace USB CDC-NCM (`CFG=6` `en2` DirectLink) Ethernet + Dual-Stack IPv4/IPv6 + TCP/UDP Engine.
//!
//! Modern iPhones & iPads (`APSIsAPValeriaScreenSender() == true`) expose public USB DirectLink
//! (`en2`, `AppleUSBDeviceNCM11Data`) on USB Configuration 6 unlocked via Apple's
//! `kVendorRequestSelectExtendedFunction` (`0xC0, 0x52, 0x00, 0x04`).
//! This module drives `IF#3` (NCM Control) + `IF#4 alt=1` (NCM Data) directly over `libusb0.dll`
//! with a 4-slot async URB ring, subnet-only DHCPv4 (`192.168.250.1/24` <-> `192.168.250.2/24`,
//! preserving the iPhone's Wi-Fi/Cellular internet default route), IPv6 link-local Neighbor
//! Discovery, mDNS service discovery (`_rdlink._tcp.local.`), and bidirectional TCP + UDP sockets.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, unbounded};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::usb_dock::{
    APPLE_VID, LIBUSB0_ETIMEDOUT, LIBUSB0_SCAN_LOCK, LibUsb0, MuxInterfaceSpec, normalize_udid,
    usb_device, usb_err,
};

pub const HOST_MAC: [u8; 6] = [0x02, 0x53, 0x43, 0x52, 0x4E, 0x58]; // 02:53:43:52:4E:58 ('SCRNX')
pub const HOST_IPV4: Ipv4Addr = Ipv4Addr::new(192, 168, 252, 1);
pub const PEER_DHCP_IPV4: Ipv4Addr = Ipv4Addr::new(192, 168, 252, 2);
pub const HOST_IPV6: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x0053, 0x43ff, 0xfe52, 0x4e58);

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

const TCP_MSS: usize = 1400;
const OUR_WSCALE: u8 = 6; // 65535 << 6 = ~4 MB receive window for 60fps 2556x1180 video

#[derive(Debug, Clone, Copy)]
pub(crate) struct NcmInterfaceSpec {
    pub(crate) config_value: u8,
    pub(crate) ctrl_iface: u8,
    pub(crate) ctrl_ep_intr: u8,
    pub(crate) data_iface: u8,
    pub(crate) data_alt: u8,
    pub(crate) ep_in: u8,
    pub(crate) ep_out: u8,
    pub(crate) mux_iface: MuxInterfaceSpec,
}

#[derive(Debug, Clone)]
pub(crate) struct NcmPeerInfo {
    pub(crate) peer_ipv4: Option<Ipv4Addr>,
    pub(crate) peer_ipv6: Option<Ipv6Addr>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MdnsServiceRecord {
    pub(crate) service_type: String,
    pub(crate) instance_name: String,
    pub(crate) target_host: String,
    pub(crate) port: u16,
    pub(crate) txt: HashMap<String, String>,
}

struct FoundRawAppleDev {
    dev_ptr: usize,
    serial_norm: String,
    product_name: String,
}

fn scan_raw_apple_devs(api: &LibUsb0) -> Vec<FoundRawAppleDev> {
    let _guard = LIBUSB0_SCAN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    unsafe {
        (api.usb_find_busses)();
        (api.usb_find_devices)();
        let mut bus = (api.usb_get_busses)();
        while !bus.is_null() {
            let mut dev = ptr::addr_of!((*bus).devices).read_unaligned();
            while !dev.is_null() {
                let desc = ptr::addr_of!((*dev).descriptor).read_unaligned();
                if desc.idVendor == APPLE_VID {
                    let mut serial_norm = String::new();
                    let mut product_name = String::from("iPhone");
                    let h = (api.usb_open)(dev);
                    if !h.is_null() {
                        if desc.iSerialNumber != 0 {
                            let mut sbuf = [0 as c_char; 256];
                            let n = (api.usb_get_string_simple)(
                                h,
                                desc.iSerialNumber as c_int,
                                sbuf.as_mut_ptr(),
                                sbuf.len(),
                            );
                            if n > 0 {
                                serial_norm = normalize_udid(
                                    &CStr::from_ptr(sbuf.as_ptr()).to_string_lossy(),
                                );
                            }
                        }
                        if desc.iProduct != 0 {
                            let mut pbuf = [0 as c_char; 256];
                            let n = (api.usb_get_string_simple)(
                                h,
                                desc.iProduct as c_int,
                                pbuf.as_mut_ptr(),
                                pbuf.len(),
                            );
                            if n > 0 {
                                let s = CStr::from_ptr(pbuf.as_ptr())
                                    .to_string_lossy()
                                    .trim()
                                    .to_string();
                                if !s.is_empty() {
                                    product_name = s;
                                }
                            }
                        }
                        let _ = (api.usb_close)(h);
                    }
                    out.push(FoundRawAppleDev {
                        dev_ptr: dev as usize,
                        serial_norm,
                        product_name,
                    });
                }
                dev = ptr::addr_of!((*dev).next).read_unaligned();
            }
            bus = ptr::addr_of!((*bus).next).read_unaligned();
        }
    }
    out
}

fn find_matching_raw_dev(api: &LibUsb0, target_norm: &str) -> Option<FoundRawAppleDev> {
    let devs = scan_raw_apple_devs(api);
    if !target_norm.is_empty() {
        for d in &devs {
            if d.serial_norm == target_norm
                || (!d.serial_norm.is_empty()
                    && (d.serial_norm.starts_with(target_norm)
                        || target_norm.starts_with(&d.serial_norm)))
            {
                return Some(FoundRawAppleDev {
                    dev_ptr: d.dev_ptr,
                    serial_norm: d.serial_norm.clone(),
                    product_name: d.product_name.clone(),
                });
            }
        }
    }
    devs.into_iter().next()
}

/// Reads live EP0 descriptors from the device to locate the idle USBMux config (`CFG=4`)
/// and the `'NCM Control Direct'` (`CFG=6` `en2`) interface specification.
unsafe fn query_live_ncm_and_idle_configs(
    api: &LibUsb0,
    h: *mut c_void,
    preferred_ncm_cfg: u8,
) -> (Option<u8>, Option<NcmInterfaceSpec>) {
    let mut ddesc = [0u8; 18];
    let rc_d = unsafe { (api.usb_control_msg)(h, 0x80, 0x06, 0x0100, 0, ddesc.as_mut_ptr(), 18, 800) };
    if rc_d < 18 {
        return (None, None);
    }
    let n_cfgs = ddesc[17];
    let mut idle_mux_cfg: Option<u8> = None;
    let mut best_ncm: Option<NcmInterfaceSpec> = None;

    for ci in 0..n_cfgs {
        let mut hdr = [0u8; 9];
        let hrc = unsafe {
            (api.usb_control_msg)(
                h,
                0x80,
                0x06,
                0x0200 | (ci as c_int),
                0,
                hdr.as_mut_ptr(),
                9,
                800,
            )
        };
        if hrc < 9 || hdr[1] != 0x02 {
            continue;
        }
        let tlen = (u16::from_le_bytes([hdr[2], hdr[3]]) as usize).clamp(9, 4096);
        let cval = hdr[5];
        let mut cbuf = vec![0u8; tlen];
        let crc = unsafe {
            (api.usb_control_msg)(
                h,
                0x80,
                0x06,
                0x0200 | (ci as c_int),
                0,
                cbuf.as_mut_ptr(),
                tlen as c_int,
                1000,
            )
        };
        if crc < 9 {
            continue;
        }
        let slice = &cbuf[..(crc as usize).min(tlen)];
        let mut pos = 0usize;

        let mut has_mux = false;
        let mut has_qt_0x2a = false;
        let mut has_ncm = false;
        let mut mux_if = 1u8;
        let mut mux_in = 0u8;
        let mut mux_out = 0u8;
        let mut mux_mps = 512u16;

        let mut ctrl_if = 0u8;
        let mut ctrl_intr = 0x87u8;
        let mut data_if: Option<u8> = None;
        let mut data_alt = 1u8;
        let mut ncm_in = 0u8;
        let mut ncm_out = 0u8;

        let mut cur_if = (0u8, 0u8, 0u8, 0u8, 0u8); // (num, alt, num_ep, class, subclass)

        while pos + 2 <= slice.len() {
            let dlen = slice[pos] as usize;
            let dtype = slice[pos + 1];
            if dlen < 2 || pos + dlen > slice.len() {
                break;
            }
            let d = &slice[pos..pos + dlen];
            if dtype == 0x04 && dlen >= 9 {
                cur_if = (d[2], d[3], d[4], d[5], d[6]);
                if cur_if.3 == 0xFF && cur_if.4 == 0xFE && !has_mux {
                    has_mux = true;
                    mux_if = cur_if.0;
                } else if cur_if.3 == 0xFF && cur_if.4 == 0x2A {
                    has_qt_0x2a = true;
                } else if cur_if.3 == 0x02 && cur_if.4 == 0x0D && !has_ncm {
                    // Always select the FIRST CDC-NCM Control/Data pair (`IF#3 + IF#4` = public `en2`);
                    // `IF#5 + IF#6` in CFG=6 is private `anpi0` Aux which `airplayd` ignores.
                    has_ncm = true;
                    ctrl_if = cur_if.0;
                } else if cur_if.3 == 0x0A && cur_if.2 >= 2 && has_ncm && data_if.is_none() {
                    data_if = Some(cur_if.0);
                    data_alt = cur_if.1;
                }
            } else if dtype == 0x05 && dlen >= 7 {
                let ep_addr = d[2];
                let mps = u16::from_le_bytes([d[4], d[5]]) & 0x07FF;
                if cur_if.3 == 0xFF && cur_if.4 == 0xFE && cur_if.0 == mux_if {
                    if (ep_addr & 0x80) != 0 {
                        mux_in = ep_addr;
                    } else {
                        mux_out = ep_addr;
                        if mps > 0 {
                            mux_mps = mps;
                        }
                    }
                } else if cur_if.3 == 0x02 && cur_if.4 == 0x0D && cur_if.0 == ctrl_if {
                    if (ep_addr & 0x80) != 0 {
                        ctrl_intr = ep_addr;
                    }
                } else if cur_if.3 == 0x0A && Some(cur_if.0) == data_if && cur_if.1 == data_alt {
                    if (ep_addr & 0x80) != 0 {
                        ncm_in = ep_addr;
                    } else {
                        ncm_out = ep_addr;
                    }
                }
            }
            pos += dlen;
        }

        if has_mux && !has_qt_0x2a && !has_ncm && mux_in != 0 && mux_out != 0 {
            idle_mux_cfg = Some(cval);
        }

        if has_mux
            && has_ncm
            && !has_qt_0x2a
            && mux_in != 0
            && mux_out != 0
            && ncm_in != 0
            && ncm_out != 0
            && let Some(dif) = data_if
        {
            let spec = NcmInterfaceSpec {
                config_value: cval,
                ctrl_iface: ctrl_if,
                ctrl_ep_intr: ctrl_intr,
                data_iface: dif,
                data_alt,
                ep_in: ncm_in,
                ep_out: ncm_out,
                mux_iface: MuxInterfaceSpec {
                    interface_number: mux_if,
                    ep_in: mux_in,
                    ep_out: mux_out,
                    max_packet_size: mux_mps,
                },
            };
            if preferred_ncm_cfg != 0 && cval == preferred_ncm_cfg {
                best_ncm = Some(spec);
            } else if best_ncm.is_none_or(|b| cval >= b.config_value) {
                best_ncm = Some(spec);
            }
        }
    }

    (idle_mux_cfg, best_ncm)
}

/// Unlocks and activates `CFG=6` (`'NCM Control Direct'`, `0xC0, 0x52, 0x00, 0x04`) on the iPhone,
/// returning `(dev_ptr, NcmInterfaceSpec, idle_mux_cfg, resolved_udid, product_name)`.
pub(crate) fn activate_ncm_direct_link(
    api: &'static LibUsb0,
    target_udid: &str,
    stop: &AtomicBool,
) -> Result<(usize, NcmInterfaceSpec, Option<u8>, String, String)> {
    let target_norm = normalize_udid(target_udid);
    let dev0 = find_matching_raw_dev(api, &target_norm)
        .ok_or_else(|| anyhow!("Perangkat iPhone USB tidak ditemukan lewat libusb0.dll"))?;

    let mut preferred_cfg = 0u8;
    let mut did_reset = false;

    unsafe {
        let h = (api.usb_open)(dev0.dev_ptr as *mut usb_device);
        if h.is_null() {
            bail!("Gagal membuka perangkat USB Apple: {}", usb_err(api));
        }
        let mut sb = [0xFFu8; 1];
        let rc = (api.usb_control_msg)(h, 0xC0, 0x52, 0x00, 0x04, sb.as_mut_ptr(), 1, 1000);
        info!(
            "USB kVendorRequestSelectExtendedFunction(NCM Direct=4) => rc={rc}, sb=0x{:02X}",
            sb[0]
        );
        if rc == 1 && sb[0] == 0 {
            let rst = (api.usb_reset)(h);
            info!("USB NCM Direct memerlukan re-enumerasi descriptor => usb_reset={rst}");
            let _ = (api.usb_close)(h);
            did_reset = true;
        } else {
            if rc == 1 && sb[0] != 0xFF {
                preferred_cfg = sb[0];
            }
            let _ = (api.usb_close)(h);
        }
    }

    if did_reset {
        std::thread::sleep(Duration::from_millis(900));
    }

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if stop.load(Ordering::Relaxed) {
            bail!("Sesi dibatalkan saat mengaktifkan USB NCM DirectLink");
        }
        if let Some(dev) = find_matching_raw_dev(api, &target_norm) {
            unsafe {
                let h = (api.usb_open)(dev.dev_ptr as *mut usb_device);
                if !h.is_null() {
                    let (idle_cfg, ncm_opt) =
                        query_live_ncm_and_idle_configs(api, h, preferred_cfg);
                    if let Some(spec) = ncm_opt {
                        let mut cur_cfg = 0u8;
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
                        if cur_cfg != spec.config_value {
                            let sc_rc =
                                (api.usb_set_configuration)(h, spec.config_value as c_int);
                            if sc_rc < 0 {
                                let err = usb_err(api);
                                let _ = (api.usb_close)(h);
                                bail!(
                                    "Gagal mengaktifkan USB Configuration {} (NCM DirectLink): {err}",
                                    spec.config_value
                                );
                            }
                            info!(
                                "USB NCM DirectLink aktif: CFG={} (ctrl=IF#{} intr=0x{:02X}, data=IF#{} alt={} IN=0x{:02X} OUT=0x{:02X}, mux=IF#{})",
                                spec.config_value,
                                spec.ctrl_iface,
                                spec.ctrl_ep_intr,
                                spec.data_iface,
                                spec.data_alt,
                                spec.ep_in,
                                spec.ep_out,
                                spec.mux_iface.interface_number
                            );
                        }
                        let _ = (api.usb_close)(h);
                        let eff_udid = if !dev.serial_norm.is_empty() {
                            dev.serial_norm
                        } else {
                            target_norm
                        };
                        return Ok((dev.dev_ptr, spec, idle_cfg, eff_udid, dev.product_name));
                    }
                    let _ = (api.usb_close)(h);
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "Timeout menunggu konfigurasi USB CDC-NCM DirectLink (CFG=6) aktif pada iPhone"
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Restores the iPhone back to idle `CFG=4` USBMux configuration when an `APValeria` session ends.
pub(crate) fn restore_usb_idle_mux_config(
    api: &'static LibUsb0,
    target_udid: &str,
    idle_cfg: Option<u8>,
) {
    let target_norm = normalize_udid(target_udid);
    if let Some(dev) = find_matching_raw_dev(api, &target_norm) {
        unsafe {
            let h = (api.usb_open)(dev.dev_ptr as *mut usb_device);
            if !h.is_null() {
                let cfg = idle_cfg.unwrap_or(4);
                let _ = (api.usb_set_configuration)(h, cfg as c_int);
                let _ = (api.usb_close)(h);
            }
        }
    }
}

// ============================================================================
// CDC-NCM NTH16 + NDP16 Framing
// ============================================================================

pub(crate) fn wrap_ncm_ntb16_batch(seq: u16, frames: &[Vec<u8>], max_size: usize) -> Vec<u8> {
    if frames.is_empty() {
        return Vec::new();
    }
    let ndp_len = 8 + (frames.len() + 1) * 4;
    let data_start = (12 + ndp_len + 3) & !3;
    let mut total_len = data_start;
    let mut offsets = Vec::with_capacity(frames.len());
    let mut count = 0usize;

    for f in frames {
        let aligned = (total_len + 3) & !3;
        if count > 0 && aligned + f.len() > max_size {
            break;
        }
        offsets.push((aligned, f.len()));
        total_len = aligned + f.len();
        count += 1;
    }

    let actual_ndp_len = 8 + (count + 1) * 4;
    let mut out = vec![0u8; total_len];
    // NTH16 (12 bytes)
    out[0..4].copy_from_slice(b"NCMH");
    out[4..6].copy_from_slice(&12u16.to_le_bytes());
    out[6..8].copy_from_slice(&seq.to_le_bytes());
    out[8..10].copy_from_slice(&(total_len as u16).to_le_bytes());
    out[10..12].copy_from_slice(&12u16.to_le_bytes());
    // NDP16
    out[12..16].copy_from_slice(b"NCM0");
    out[16..18].copy_from_slice(&(actual_ndp_len as u16).to_le_bytes());
    out[18..20].copy_from_slice(&0u16.to_le_bytes());

    for (i, &(off, flen)) in offsets.iter().enumerate() {
        let epos = 20 + i * 4;
        out[epos..epos + 2].copy_from_slice(&(off as u16).to_le_bytes());
        out[epos + 2..epos + 4].copy_from_slice(&(flen as u16).to_le_bytes());
        out[off..off + flen].copy_from_slice(&frames[i]);
    }
    out
}

pub(crate) fn unwrap_ncm_ntb16(buf: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    if buf.len() < 28 {
        return out;
    }
    if &buf[0..4] == b"NCMH" {
        let mut ndp_idx = u16::from_le_bytes([buf[10], buf[11]]) as usize;
        let mut hops = 0usize;
        while ndp_idx != 0 && ndp_idx + 12 <= buf.len() && hops < 16 {
            hops += 1;
            if &buf[ndp_idx..ndp_idx + 4] != b"NCM0" && &buf[ndp_idx..ndp_idx + 4] != b"NCM1" {
                break;
            }
            let ndp_len = u16::from_le_bytes([buf[ndp_idx + 4], buf[ndp_idx + 5]]) as usize;
            let next_ndp = u16::from_le_bytes([buf[ndp_idx + 6], buf[ndp_idx + 7]]) as usize;
            let end = (ndp_idx + ndp_len).min(buf.len());
            let mut pos = ndp_idx + 8;
            while pos + 4 <= end {
                let d_idx = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
                let d_len = u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
                if d_idx == 0 && d_len == 0 {
                    break;
                }
                if d_idx + d_len <= buf.len() && d_len >= 14 {
                    out.push(&buf[d_idx..d_idx + d_len]);
                }
                pos += 4;
            }
            ndp_idx = next_ndp;
        }
    } else if &buf[0..4] == b"ncmh" && buf.len() >= 40 {
        let mut ndp_idx = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
        let mut hops = 0usize;
        while ndp_idx != 0 && ndp_idx + 24 <= buf.len() && hops < 16 {
            hops += 1;
            if &buf[ndp_idx..ndp_idx + 4] != b"ncm0" && &buf[ndp_idx..ndp_idx + 4] != b"ncm1" {
                break;
            }
            let ndp_len = u16::from_le_bytes([buf[ndp_idx + 4], buf[ndp_idx + 5]]) as usize;
            let next_ndp = u32::from_le_bytes([
                buf[ndp_idx + 8],
                buf[ndp_idx + 9],
                buf[ndp_idx + 10],
                buf[ndp_idx + 11],
            ]) as usize;
            let end = (ndp_idx + ndp_len).min(buf.len());
            let mut pos = ndp_idx + 16;
            while pos + 8 <= end {
                let d_idx =
                    u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
                        as usize;
                let d_len =
                    u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]])
                        as usize;
                if d_idx == 0 && d_len == 0 {
                    break;
                }
                if d_idx + d_len <= buf.len() && d_len >= 14 {
                    out.push(&buf[d_idx..d_idx + d_len]);
                }
                pos += 8;
            }
            ndp_idx = next_ndp;
        }
    }
    out
}

// ============================================================================
// Checksum & Ethernet / IPv4 / IPv6 Packet Builders
// ============================================================================

fn fold_checksum(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    let c = !(sum as u16);
    if c == 0 { 0xFFFF } else { c }
}

fn ipv4_hdr_checksum(hdr: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut i = 0;
    while i + 1 < hdr.len() {
        sum += u16::from_be_bytes([hdr[i], hdr[i + 1]]) as u32;
        i += 2;
    }
    if i < hdr.len() {
        sum += (hdr[i] as u32) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn ipv4_upper_checksum(src: &[u8; 4], dst: &[u8; 4], proto: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    sum += u16::from_be_bytes([src[0], src[1]]) as u32;
    sum += u16::from_be_bytes([src[2], src[3]]) as u32;
    sum += u16::from_be_bytes([dst[0], dst[1]]) as u32;
    sum += u16::from_be_bytes([dst[2], dst[3]]) as u32;
    sum += proto as u32;
    sum += payload.len() as u32;
    let mut i = 0;
    while i + 1 < payload.len() {
        sum += u16::from_be_bytes([payload[i], payload[i + 1]]) as u32;
        i += 2;
    }
    if i < payload.len() {
        sum += (payload[i] as u32) << 8;
    }
    fold_checksum(sum)
}

fn ipv6_upper_checksum(src: &[u8; 16], dst: &[u8; 16], next_hdr: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in src.chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    for chunk in dst.chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    let plen = payload.len() as u32;
    sum += (plen >> 16) + (plen & 0xFFFF);
    sum += next_hdr as u32;
    let mut i = 0;
    while i + 1 < payload.len() {
        sum += u16::from_be_bytes([payload[i], payload[i + 1]]) as u32;
        i += 2;
    }
    if i < payload.len() {
        sum += (payload[i] as u32) << 8;
    }
    fold_checksum(sum)
}

fn build_ipv4_eth(
    src_mac: &[u8; 6],
    dst_mac: &[u8; 6],
    src_ip: &[u8; 4],
    dst_ip: &[u8; 4],
    proto: u8,
    ip_id: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_ip = 20 + payload.len();
    let mut out = Vec::with_capacity(14 + total_ip);
    out.extend_from_slice(dst_mac);
    out.extend_from_slice(src_mac);
    out.extend_from_slice(&0x0800u16.to_be_bytes());

    let mut ip = [0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&(total_ip as u16).to_be_bytes());
    ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
    ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // Don't Fragment
    ip[8] = 64;
    ip[9] = proto;
    ip[12..16].copy_from_slice(src_ip);
    ip[16..20].copy_from_slice(dst_ip);
    let csum = ipv4_hdr_checksum(&ip);
    ip[10..12].copy_from_slice(&csum.to_be_bytes());

    out.extend_from_slice(&ip);
    out.extend_from_slice(payload);
    out
}

fn build_ipv6_eth(
    src_mac: &[u8; 6],
    dst_mac: &[u8; 6],
    src_ip: &[u8; 16],
    dst_ip: &[u8; 16],
    next_hdr: u8,
    hop_limit: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(54 + payload.len());
    out.extend_from_slice(dst_mac);
    out.extend_from_slice(src_mac);
    out.extend_from_slice(&0x86DDu16.to_be_bytes());
    out.extend_from_slice(&[0x60, 0x00, 0x00, 0x00]);
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.push(next_hdr);
    out.push(hop_limit);
    out.extend_from_slice(src_ip);
    out.extend_from_slice(dst_ip);
    out.extend_from_slice(payload);
    out
}

fn build_udp_eth(
    src_mac: &[u8; 6],
    dst_mac: &[u8; 6],
    local_port: u16,
    dst: SocketAddr,
    ip_id: &mut u16,
    payload: &[u8],
) -> Vec<u8> {
    let ulen = (8 + payload.len()) as u16;
    let mut udp = Vec::with_capacity(8 + payload.len());
    udp.extend_from_slice(&local_port.to_be_bytes());
    udp.extend_from_slice(&dst.port().to_be_bytes());
    udp.extend_from_slice(&ulen.to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(payload);

    match dst.ip() {
        IpAddr::V4(v4) => {
            let sip = HOST_IPV4.octets();
            let dip = v4.octets();
            let csum = ipv4_upper_checksum(&sip, &dip, 17, &udp);
            udp[6..8].copy_from_slice(&csum.to_be_bytes());
            *ip_id = ip_id.wrapping_add(1);
            build_ipv4_eth(src_mac, dst_mac, &sip, &dip, 17, *ip_id, &udp)
        }
        IpAddr::V6(v6) => {
            let sip = HOST_IPV6.octets();
            let dip = v6.octets();
            let csum = ipv6_upper_checksum(&sip, &dip, 17, &udp);
            udp[6..8].copy_from_slice(&csum.to_be_bytes());
            build_ipv6_eth(src_mac, dst_mac, &sip, &dip, 17, 255, &udp)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tcp_eth(
    src_mac: &[u8; 6],
    dst_mac: &[u8; 6],
    local_port: u16,
    peer: SocketAddr,
    seq: u32,
    ack: u32,
    flags: u8,
    win: u16,
    include_syn_opts: bool,
    ip_id: &mut u16,
    payload: &[u8],
) -> Vec<u8> {
    let opts: &[u8] = if include_syn_opts {
        // MSS = 1400 (0x0578), NOP, Window Scale = OUR_WSCALE (6)
        &[0x02, 0x04, 0x05, 0x78, 0x01, 0x03, 0x03, OUR_WSCALE]
    } else {
        &[]
    };
    let hdr_len = 20 + opts.len();
    let mut tcp = Vec::with_capacity(hdr_len + payload.len());
    tcp.extend_from_slice(&local_port.to_be_bytes());
    tcp.extend_from_slice(&peer.port().to_be_bytes());
    tcp.extend_from_slice(&seq.to_be_bytes());
    tcp.extend_from_slice(&ack.to_be_bytes());
    tcp.push(((hdr_len / 4) as u8) << 4);
    tcp.push(flags);
    tcp.extend_from_slice(&win.to_be_bytes());
    tcp.extend_from_slice(&[0, 0, 0, 0]); // checksum + urgent
    tcp.extend_from_slice(opts);
    tcp.extend_from_slice(payload);

    match peer.ip() {
        IpAddr::V4(v4) => {
            let sip = HOST_IPV4.octets();
            let dip = v4.octets();
            let csum = ipv4_upper_checksum(&sip, &dip, 6, &tcp);
            tcp[16..18].copy_from_slice(&csum.to_be_bytes());
            *ip_id = ip_id.wrapping_add(1);
            build_ipv4_eth(src_mac, dst_mac, &sip, &dip, 6, *ip_id, &tcp)
        }
        IpAddr::V6(v6) => {
            let sip = HOST_IPV6.octets();
            let dip = v6.octets();
            let csum = ipv6_upper_checksum(&sip, &dip, 6, &tcp);
            tcp[16..18].copy_from_slice(&csum.to_be_bytes());
            build_ipv6_eth(src_mac, dst_mac, &sip, &dip, 6, 64, &tcp)
        }
    }
}

fn handle_dhcpv4_packet(udp_payload: &[u8], ip_id: &mut u16) -> Option<(Vec<u8>, [u8; 6], bool)> {
    // BOOTP minimum 240 bytes (236 header + 4 magic cookie 63 82 53 63)
    if udp_payload.len() < 240 || udp_payload[0] != 1 {
        return None;
    }
    if &udp_payload[236..240] != &[99, 130, 83, 99] {
        return None;
    }
    let xid = &udp_payload[4..8];
    let bootp_flags = u16::from_be_bytes([udp_payload[10], udp_payload[11]]);
    let ciaddr = Ipv4Addr::new(
        udp_payload[12],
        udp_payload[13],
        udp_payload[14],
        udp_payload[15],
    );
    let mut chaddr = [0u8; 6];
    chaddr.copy_from_slice(&udp_payload[28..34]);

    let mut msg_type = 0u8;
    let mut requested_ip: Option<Ipv4Addr> = None;
    let mut pos = 240usize;
    while pos < udp_payload.len() {
        let opt = udp_payload[pos];
        if opt == 255 {
            break;
        }
        if opt == 0 {
            pos += 1;
            continue;
        }
        if pos + 2 > udp_payload.len() {
            break;
        }
        let olen = udp_payload[pos + 1] as usize;
        if pos + 2 + olen > udp_payload.len() {
            break;
        }
        if opt == 53 && olen >= 1 {
            msg_type = udp_payload[pos + 2];
        } else if opt == 50 && olen == 4 {
            requested_ip = Some(Ipv4Addr::new(
                udp_payload[pos + 2],
                udp_payload[pos + 3],
                udp_payload[pos + 4],
                udp_payload[pos + 5],
            ));
        }
        pos += 2 + olen;
    }

    let eff_req_ip = requested_ip.or(if !ciaddr.is_unspecified() {
        Some(ciaddr)
    } else {
        None
    });

    let reply_type = match msg_type {
        1 => 2u8, // DISCOVER -> OFFER
        3 => {
            if let Some(rip) = eff_req_ip
                && rip != PEER_DHCP_IPV4
            {
                6u8 // REQUEST for stale subnet IP -> NAK (instant INIT-REBOOT reset!)
            } else {
                5u8 // REQUEST -> ACK
            }
        }
        _ => return None,
    };

    let is_nak = reply_type == 6;
    let is_ack = reply_type == 5;

    let mut bootp = vec![0u8; 240];
    bootp[0] = 2; // BOOTREPLY
    bootp[1] = 1; // Ethernet
    bootp[2] = 6; // HLEN
    bootp[4..8].copy_from_slice(xid);
    bootp[10..12].copy_from_slice(&bootp_flags.to_be_bytes());
    if !is_nak {
        bootp[16..20].copy_from_slice(&PEER_DHCP_IPV4.octets()); // yiaddr
    }
    // Leave siaddr (bootp[20..24]) = 0.0.0.0 so iOS configd never installs a fallback router on en2!
    bootp[28..34].copy_from_slice(&chaddr);
    bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);

    // DHCP Options: NO Option 3 (Router) and NO Option 6 (DNS) so iPhone keeps Wi-Fi/Cellular default route!
    bootp.extend_from_slice(&[53, 1, reply_type]); // DHCP Message Type
    bootp.extend_from_slice(&[54, 4]); // Server Identifier
    bootp.extend_from_slice(&HOST_IPV4.octets());
    if !is_nak {
        bootp.extend_from_slice(&[51, 4, 0x00, 0x01, 0x51, 0x80]); // Lease Time: 86400s
        bootp.extend_from_slice(&[1, 4, 255, 255, 255, 0]); // Subnet Mask: /24
    }
    bootp.push(255); // End

    // RFC 2131 §4.3.2: DHCPNAK MUST always be broadcast
    let broadcast = is_nak || (bootp_flags & 0x8000) != 0;
    let dst_mac = if broadcast { [0xFF; 6] } else { chaddr };
    let dst_ip = if broadcast {
        [255, 255, 255, 255]
    } else {
        PEER_DHCP_IPV4.octets()
    };
    let src_ip = HOST_IPV4.octets();

    let ulen = (8 + bootp.len()) as u16;
    let mut udp = Vec::with_capacity(8 + bootp.len());
    udp.extend_from_slice(&67u16.to_be_bytes());
    udp.extend_from_slice(&68u16.to_be_bytes());
    udp.extend_from_slice(&ulen.to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(&bootp);
    let csum = ipv4_upper_checksum(&src_ip, &dst_ip, 17, &udp);
    udp[6..8].copy_from_slice(&csum.to_be_bytes());

    *ip_id = ip_id.wrapping_add(1);
    let eth = build_ipv4_eth(&HOST_MAC, &dst_mac, &src_ip, &dst_ip, 17, *ip_id, &udp);
    Some((eth, chaddr, is_ack))
}

// ============================================================================
// Minimal RFC 1035 / mDNS Parser for SRV, TXT, PTR Discovery on en2
// ============================================================================

fn read_dns_name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut end_pos = pos;
    let mut hops = 0usize;

    loop {
        if pos >= pkt.len() || hops > 32 {
            return None;
        }
        hops += 1;
        let b = pkt[pos];
        if b == 0 {
            if !jumped {
                end_pos = pos + 1;
            }
            break;
        }
        if (b & 0xC0) == 0xC0 {
            if pos + 1 >= pkt.len() {
                return None;
            }
            let ptr_off = (((b as usize) & 0x3F) << 8) | (pkt[pos + 1] as usize);
            if !jumped {
                end_pos = pos + 2;
                jumped = true;
            }
            pos = ptr_off;
        } else {
            let len = (b & 0x3F) as usize;
            if pos + 1 + len > pkt.len() {
                return None;
            }
            labels.push(String::from_utf8_lossy(&pkt[pos + 1..pos + 1 + len]).to_string());
            pos += 1 + len;
            if !jumped {
                end_pos = pos;
            }
        }
    }

    let mut name = labels.join(".");
    if !name.is_empty() {
        name.push('.');
    }
    Some((name, end_pos))
}

fn parse_mdns_packet(pkt: &[u8], store: &Mutex<HashMap<String, MdnsServiceRecord>>) {
    if pkt.len() < 12 {
        return;
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let nscount = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let arcount = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12usize;
    for _ in 0..qdcount {
        let Some((_, next)) = read_dns_name(pkt, pos) else {
            return;
        };
        if next + 4 > pkt.len() {
            return;
        }
        pos = next + 4;
    }

    let total_rr = ancount + nscount + arcount;
    let mut map = store.lock();

    for _ in 0..total_rr {
        let Some((owner, next)) = read_dns_name(pkt, pos) else {
            return;
        };
        if next + 10 > pkt.len() {
            return;
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rdlen = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start + rdlen;
        if rdata_end > pkt.len() {
            return;
        }

        match rtype {
            // PTR
            12 => {
                if let Some((target_inst, _)) = read_dns_name(pkt, rdata_start) {
                    let rec = map.entry(target_inst.clone()).or_insert_with(|| MdnsServiceRecord {
                        service_type: owner.clone(),
                        instance_name: target_inst,
                        ..Default::default()
                    });
                    if rec.service_type.is_empty() {
                        rec.service_type = owner;
                    }
                }
            }
            // TXT
            16 => {
                let rec = map.entry(owner.clone()).or_insert_with(|| MdnsServiceRecord {
                    instance_name: owner.clone(),
                    ..Default::default()
                });
                let mut tpos = rdata_start;
                while tpos < rdata_end {
                    let slen = pkt[tpos] as usize;
                    tpos += 1;
                    if tpos + slen > rdata_end {
                        break;
                    }
                    let kv_str = String::from_utf8_lossy(&pkt[tpos..tpos + slen]);
                    if let Some((k, v)) = kv_str.split_once('=') {
                        rec.txt.insert(k.to_string(), v.to_string());
                    } else if !kv_str.is_empty() {
                        rec.txt.insert(kv_str.to_string(), String::new());
                    }
                    tpos += slen;
                }
            }
            // SRV
            33 if rdlen >= 6 => {
                let srv_port =
                    u16::from_be_bytes([pkt[rdata_start + 4], pkt[rdata_start + 5]]);
                let target = read_dns_name(pkt, rdata_start + 6)
                    .map(|(n, _)| n)
                    .unwrap_or_default();
                let svc_type = extract_service_type_from_instance(&owner);
                let rec = map.entry(owner.clone()).or_insert_with(|| MdnsServiceRecord {
                    instance_name: owner,
                    ..Default::default()
                });
                if !svc_type.is_empty() && rec.service_type.is_empty() {
                    rec.service_type = svc_type;
                }
                rec.port = srv_port;
                rec.target_host = target;
            }
            _ => {}
        }

        pos = rdata_end;
    }
}

fn extract_service_type_from_instance(inst: &str) -> String {
    if let Some(idx) = inst.find("._") {
        inst[idx + 1..].to_string()
    } else if inst.starts_with('_') {
        inst.to_string()
    } else {
        String::new()
    }
}

fn build_mdns_query_dns(qnames: &[&str]) -> Vec<u8> {
    let mut dns = Vec::with_capacity(64 * qnames.len());
    dns.extend_from_slice(&[0, 0, 0, 0]);
    dns.extend_from_slice(&(qnames.len() as u16).to_be_bytes());
    dns.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for q in qnames {
        for lbl in q.trim_end_matches('.').split('.') {
            if !lbl.is_empty() {
                dns.push(lbl.len() as u8);
                dns.extend_from_slice(lbl.as_bytes());
            }
        }
        dns.push(0);
        dns.extend_from_slice(&[0x00, 0x0C, 0x00, 0x01]); // PTR IN
    }
    dns
}

// ============================================================================
// Userspace TCP + UDP State Machine over CDC-NCM
// ============================================================================

#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn seq_le(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) <= 0
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TcpPhase {
    SynSent,
    SynReceived,
    Established,
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct TcpKey {
    local_port: u16,
    peer: SocketAddr,
}

struct TxSeg {
    seq: u32,
    data: Vec<u8>,
    sent_at: Instant,
}

struct TcpFlow {
    phase: TcpPhase,
    snd_una: u32,
    snd_nxt: u32,
    rcv_nxt: u32,
    peer_win: u32,
    peer_wscale: u8,
    syn_sent_at: Instant,
    syn_retries: u8,
    pending_connect: Option<(oneshot::Sender<Result<DuplexStream>>, DuplexStream)>,
    pending_accept: Option<(mpsc::UnboundedSender<(SocketAddr, DuplexStream)>, DuplexStream)>,
    from_app_rx: Receiver<Vec<u8>>,
    to_app_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    tx_queue: VecDeque<Vec<u8>>,
    tx_unacked: VecDeque<TxSeg>,
    ooo: BTreeMap<u32, Vec<u8>>,
    needs_ack: bool,
}

enum NcmCmd {
    ConnectTcp {
        peer: SocketAddr,
        reply: oneshot::Sender<Result<DuplexStream>>,
    },
    ListenTcp {
        local_port: u16,
        accept_tx: mpsc::UnboundedSender<(SocketAddr, DuplexStream)>,
    },
    CloseTcp {
        key: TcpKey,
    },
    BindUdp {
        local_port: u16,
        rx_tx: mpsc::UnboundedSender<(SocketAddr, Vec<u8>)>,
    },
    SendUdp {
        local_port: u16,
        dst: SocketAddr,
        data: Vec<u8>,
    },
    QueryMdns {
        services: Vec<String>,
    },
}

#[derive(Clone)]
pub(crate) struct NcmUdpSender {
    local_port: u16,
    cmd_tx: Sender<NcmCmd>,
}

impl NcmUdpSender {
    pub(crate) fn send_to(&self, dst: SocketAddr, data: Vec<u8>) -> Result<()> {
        self.cmd_tx
            .send(NcmCmd::SendUdp {
                local_port: self.local_port,
                dst,
                data,
            })
            .map_err(|_| anyhow!("NCM network stack sudah berhenti"))
    }
}

pub(crate) struct NcmNetStack {
    cmd_tx: Sender<NcmCmd>,
    peer_state: Arc<Mutex<Option<NcmPeerInfo>>>,
    mdns_cache: Arc<Mutex<HashMap<String, MdnsServiceRecord>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl NcmNetStack {
    pub(crate) fn start(
        api: &'static LibUsb0,
        dev_ptr: usize,
        spec: NcmInterfaceSpec,
        rt_handle: tokio::runtime::Handle,
        parent_stop: &Arc<AtomicBool>,
    ) -> Result<Self> {
        let h_ctrl_usize: usize;
        let h_data_usize: usize;
        let mut max_in_size = 32768usize;
        let mut max_out_size = 16384usize;

        unsafe {
            let h_ctrl = (api.usb_open)(dev_ptr as *mut usb_device);
            if h_ctrl.is_null() {
                bail!("Gagal membuka handle NCM Control: {}", usb_err(api));
            }
            let clm_c = (api.usb_claim_interface)(h_ctrl, spec.ctrl_iface as c_int);
            if clm_c < 0 {
                let err = usb_err(api);
                let _ = (api.usb_close)(h_ctrl);
                bail!(
                    "Gagal mengklaim NCM Control IF#{}: {err}",
                    spec.ctrl_iface
                );
            }

            let mut ntb_p = [0u8; 28];
            let rc_ntb = (api.usb_control_msg)(
                h_ctrl,
                0xA1,
                0x80,
                0,
                spec.ctrl_iface as c_int,
                ntb_p.as_mut_ptr(),
                28,
                500,
            );
            if rc_ntb >= 20 {
                let mi = u32::from_le_bytes([ntb_p[4], ntb_p[5], ntb_p[6], ntb_p[7]]) as usize;
                let mo = u32::from_le_bytes([ntb_p[16], ntb_p[17], ntb_p[18], ntb_p[19]]) as usize;
                if (2048..=131_072).contains(&mi) {
                    max_in_size = mi;
                }
                if (2048..=65_535).contains(&mo) {
                    max_out_size = mo.min(32764);
                }
            }

            // Separate handle for NCM Data so libusb0's 2-arg usb_set_altinterface targets data_iface!
            let h_data = (api.usb_open)(dev_ptr as *mut usb_device);
            if h_data.is_null() {
                let _ = (api.usb_release_interface)(h_ctrl, spec.ctrl_iface as c_int);
                let _ = (api.usb_close)(h_ctrl);
                bail!("Gagal membuka handle NCM Data: {}", usb_err(api));
            }
            let clm_d = (api.usb_claim_interface)(h_data, spec.data_iface as c_int);
            if clm_d < 0 {
                let err = usb_err(api);
                let _ = (api.usb_close)(h_data);
                let _ = (api.usb_release_interface)(h_ctrl, spec.ctrl_iface as c_int);
                let _ = (api.usb_close)(h_ctrl);
                bail!("Gagal mengklaim NCM Data IF#{}: {err}", spec.data_iface);
            }
            let alt_rc = (api.usb_set_altinterface)(h_data, spec.data_alt as c_int);
            if alt_rc < 0 {
                warn!(
                    "usb_set_altinterface(IF#{} -> {}) => {alt_rc}: {}",
                    spec.data_iface,
                    spec.data_alt,
                    usb_err(api)
                );
            }

            // Drain initial CDC-NCM interrupt notifications (NETWORK_CONNECTION + SPEED_CHANGE)
            // on EP 0x87 so AppleUSBDeviceNCM immediately unblocks enableBSDInterface() [en2]!
            let mut intr_buf = [0u8; 64];
            for _ in 0..4 {
                let ni = (api.usb_bulk_read)(
                    h_ctrl,
                    spec.ctrl_ep_intr as c_int,
                    intr_buf.as_mut_ptr(),
                    intr_buf.len() as c_int,
                    120,
                );
                if ni <= 0 {
                    break;
                }
            }

            h_ctrl_usize = h_ctrl as usize;
            h_data_usize = h_data as usize;
        }

        let (cmd_tx, cmd_rx) = unbounded::<NcmCmd>();
        let peer_state = Arc::new(Mutex::new(None));
        let mdns_cache = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let peer_bg = Arc::clone(&peer_state);
        let mdns_bg = Arc::clone(&mdns_cache);
        let stop_bg = Arc::clone(&stop);
        let parent_bg = Arc::clone(parent_stop);
        let cmd_tx_bg = cmd_tx.clone();

        let join = thread::Builder::new()
            .name("screenx-ncm-en2".into())
            .spawn(move || {
                run_ncm_io_loop(
                    api,
                    h_ctrl_usize,
                    h_data_usize,
                    spec,
                    max_in_size,
                    max_out_size,
                    rt_handle,
                    cmd_rx,
                    cmd_tx_bg,
                    peer_bg,
                    mdns_bg,
                    stop_bg,
                    parent_bg,
                );
            })?;

        Ok(Self {
            cmd_tx,
            peer_state,
            mdns_cache,
            stop,
            join: Some(join),
        })
    }

    #[allow(dead_code)]
    pub(crate) fn peer_info(&self) -> Option<NcmPeerInfo> {
        self.peer_state.lock().clone()
    }

    pub(crate) async fn wait_for_peer(&self, timeout: Duration) -> Result<NcmPeerInfo> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(info) = self.peer_state.lock().clone() {
                if info.peer_ipv4.is_some() || info.peer_ipv6.is_some() {
                    return Ok(info);
                }
            }
            if Instant::now() >= deadline {
                bail!("Timeout menunggu iPhone mengaktifkan antarmuka USB DirectLink (en2)");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) fn query_mdns(&self, services: &[&str]) {
        let _ = self.cmd_tx.send(NcmCmd::QueryMdns {
            services: services.iter().map(|s| (*s).to_string()).collect(),
        });
    }

    pub(crate) fn mdns_records(&self) -> Vec<MdnsServiceRecord> {
        self.mdns_cache.lock().values().cloned().collect()
    }

    pub(crate) fn find_mdns_service_port(&self, service_substr: &str) -> Option<MdnsServiceRecord> {
        let needle = service_substr.to_ascii_lowercase();
        self.mdns_cache
            .lock()
            .values()
            .find(|r| {
                r.port != 0
                    && (r.service_type.to_ascii_lowercase().contains(&needle)
                        || r.instance_name.to_ascii_lowercase().contains(&needle))
            })
            .cloned()
    }

    pub(crate) async fn connect_tcp(&self, peer: SocketAddr) -> Result<DuplexStream> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(NcmCmd::ConnectTcp { peer, reply: tx })
            .map_err(|_| anyhow!("NCM network stack sudah tertutup"))?;
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| anyhow!("Timeout menghubungkan TCP ke {peer} via USB en2"))?
            .map_err(|_| anyhow!("Koneksi TCP ke {peer} dibatalkan"))?
    }

    pub(crate) fn listen_tcp(
        &self,
        local_port: u16,
    ) -> Result<mpsc::UnboundedReceiver<(SocketAddr, DuplexStream)>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.cmd_tx
            .send(NcmCmd::ListenTcp {
                local_port,
                accept_tx: tx,
            })
            .map_err(|_| anyhow!("NCM network stack sudah tertutup"))?;
        Ok(rx)
    }

    pub(crate) fn bind_udp(
        &self,
        local_port: u16,
    ) -> Result<(mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>)>, NcmUdpSender)> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.cmd_tx
            .send(NcmCmd::BindUdp {
                local_port,
                rx_tx: tx,
            })
            .map_err(|_| anyhow!("NCM network stack sudah tertutup"))?;
        let sender = NcmUdpSender {
            local_port,
            cmd_tx: self.cmd_tx.clone(),
        };
        Ok((rx, sender))
    }
}

impl Drop for NcmNetStack {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn spawn_tcp_duplex_bridge(
    rt_handle: &tokio::runtime::Handle,
    key: TcpKey,
    cmd_tx: Sender<NcmCmd>,
) -> (
    DuplexStream,
    Receiver<Vec<u8>>,
    mpsc::UnboundedSender<Vec<u8>>,
) {
    let (app_io, stack_io) = tokio::io::duplex(2 * 1024 * 1024);
    let (mut st_read, mut st_write) = tokio::io::split(stack_io);
    let (from_app_tx, from_app_rx) = unbounded::<Vec<u8>>();
    let (to_app_tx, mut to_app_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    rt_handle.spawn(async move {
        let mut buf = [0u8; 32768];
        while let Ok(n) = st_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if from_app_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
        let _ = cmd_tx.send(NcmCmd::CloseTcp { key });
    });

    rt_handle.spawn(async move {
        while let Some(chunk) = to_app_rx.recv().await {
            if st_write.write_all(&chunk).await.is_err() {
                break;
            }
        }
        let _ = st_write.shutdown().await;
    });

    (app_io, from_app_rx, to_app_tx)
}

fn parse_tcp_options_wscale(tcp_hdr: &[u8]) -> Option<u8> {
    if tcp_hdr.len() <= 20 {
        return None;
    }
    let opts = &tcp_hdr[20..];
    let mut i = 0usize;
    while i < opts.len() {
        let kind = opts[i];
        if kind == 0 {
            break;
        }
        if kind == 1 {
            i += 1;
            continue;
        }
        if i + 2 > opts.len() {
            break;
        }
        let len = (opts[i + 1] as usize).max(2);
        if i + len > opts.len() {
            break;
        }
        if kind == 3 && len >= 3 {
            return Some(opts[i + 2].min(14));
        }
        i += len;
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn handle_incoming_tcp_segment(
    peer: SocketAddr,
    local_port: u16,
    smac: [u8; 6],
    tcp_pkt: &[u8],
    rt_handle: &tokio::runtime::Handle,
    cmd_tx: &Sender<NcmCmd>,
    tcp_flows: &mut HashMap<TcpKey, TcpFlow>,
    tcp_listeners: &HashMap<u16, mpsc::UnboundedSender<(SocketAddr, DuplexStream)>>,
    out_eth_frames: &mut Vec<Vec<u8>>,
    ip_id: &mut u16,
) {
    if tcp_pkt.len() < 20 {
        return;
    }
    let seg_seq = u32::from_be_bytes([tcp_pkt[4], tcp_pkt[5], tcp_pkt[6], tcp_pkt[7]]);
    let seg_ack = u32::from_be_bytes([tcp_pkt[8], tcp_pkt[9], tcp_pkt[10], tcp_pkt[11]]);
    let data_off = (((tcp_pkt[12] >> 4) as usize) * 4).clamp(20, tcp_pkt.len());
    let flags = tcp_pkt[13];
    let raw_win = u16::from_be_bytes([tcp_pkt[14], tcp_pkt[15]]) as u32;
    let payload = &tcp_pkt[data_off..];
    let tcp_hdr = &tcp_pkt[..data_off];

    let key = TcpKey { local_port, peer };

    if let Some(flow) = tcp_flows.get_mut(&key) {
        if (flags & TCP_RST) != 0 {
            if let Some((reply, _)) = flow.pending_connect.take() {
                let _ = reply.send(Err(anyhow!("Koneksi TCP ke {peer} ditolak (RST)")));
            }
            flow.to_app_tx = None;
            flow.phase = TcpPhase::Closed;
            tcp_flows.remove(&key);
            return;
        }

        match flow.phase {
            TcpPhase::SynSent => {
                if (flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK)
                    && seg_ack == flow.snd_nxt
                {
                    flow.snd_una = seg_ack;
                    flow.rcv_nxt = seg_seq.wrapping_add(1);
                    flow.peer_wscale = parse_tcp_options_wscale(tcp_hdr).unwrap_or(0);
                    flow.peer_win = (raw_win << flow.peer_wscale).max(4096);
                    flow.phase = TcpPhase::Established;

                    out_eth_frames.push(build_tcp_eth(
                        &HOST_MAC,
                        &smac,
                        local_port,
                        peer,
                        flow.snd_nxt,
                        flow.rcv_nxt,
                        TCP_ACK,
                        65535,
                        false,
                        ip_id,
                        &[],
                    ));

                    if let Some((reply, app_io)) = flow.pending_connect.take() {
                        let _ = reply.send(Ok(app_io));
                    }
                }
                return;
            }
            TcpPhase::SynReceived => {
                if (flags & TCP_ACK) != 0 && seg_ack == flow.snd_nxt {
                    flow.snd_una = seg_ack;
                    flow.peer_win = (raw_win << flow.peer_wscale).max(4096);
                    flow.phase = TcpPhase::Established;
                    if let Some((accept_tx, app_io)) = flow.pending_accept.take() {
                        let _ = accept_tx.send((peer, app_io));
                    }
                    // Fall through in case the peer piggybacked data on the 3rd-way ACK!
                } else {
                    return;
                }
            }
            TcpPhase::Established => {}
            TcpPhase::Closed => {
                return;
            }
        }

        // Process ACK progression in Established state
        if (flags & TCP_ACK) != 0 {
            flow.peer_win = (raw_win << flow.peer_wscale).max(2048);
            if seq_lt(flow.snd_una, seg_ack) && seq_le(seg_ack, flow.snd_nxt) {
                flow.snd_una = seg_ack;
                while let Some(front) = flow.tx_unacked.front() {
                    let seg_end = front.seq.wrapping_add(front.data.len() as u32);
                    if seq_le(seg_end, flow.snd_una) {
                        flow.tx_unacked.pop_front();
                    } else {
                        break;
                    }
                }
            }
        }

        // Process incoming payload (in-order, overlapping retransmit, or out-of-order buffer)
        if !payload.is_empty() {
            let seg_end = seg_seq.wrapping_add(payload.len() as u32);
            if seq_le(seg_seq, flow.rcv_nxt) {
                if seq_lt(flow.rcv_nxt, seg_end) {
                    let skip = flow.rcv_nxt.wrapping_sub(seg_seq) as usize;
                    let new_bytes = &payload[skip..];
                    flow.rcv_nxt = flow.rcv_nxt.wrapping_add(new_bytes.len() as u32);
                    if let Some(tx) = flow.to_app_tx.as_ref() {
                        let _ = tx.send(new_bytes.to_vec());
                    }
                    // Drain any contiguous buffered out-of-order segments
                    loop {
                        let next_key = flow.ooo.keys().next().copied();
                        let Some(kseq) = next_key else {
                            break;
                        };
                        if seq_le(kseq, flow.rcv_nxt) {
                            let buf = flow.ooo.remove(&kseq).unwrap();
                            let bend = kseq.wrapping_add(buf.len() as u32);
                            if seq_lt(flow.rcv_nxt, bend) {
                                let bskip = flow.rcv_nxt.wrapping_sub(kseq) as usize;
                                let tail = &buf[bskip..];
                                flow.rcv_nxt = flow.rcv_nxt.wrapping_add(tail.len() as u32);
                                if let Some(tx) = flow.to_app_tx.as_ref() {
                                    let _ = tx.send(tail.to_vec());
                                }
                            }
                        } else {
                            break;
                        }
                    }
                }
                flow.needs_ack = true;
            } else if flow.ooo.len() < 256 {
                flow.ooo.entry(seg_seq).or_insert_with(|| payload.to_vec());
                flow.needs_ack = true;
            }
        }

        // Process FIN
        if (flags & TCP_FIN) != 0 {
            let fin_seq = seg_seq.wrapping_add(payload.len() as u32);
            if fin_seq == flow.rcv_nxt {
                flow.rcv_nxt = flow.rcv_nxt.wrapping_add(1);
                flow.to_app_tx = None; // Delivers EOF via st_write.shutdown().await
                flow.needs_ack = true;
            }
        }
        return;
    }

    // No existing flow: check if this is an inbound SYN for an active listener!
    if (flags & (TCP_SYN | TCP_ACK | TCP_RST)) == TCP_SYN {
        if let Some(accept_tx) = tcp_listeners.get(&local_port) {
            let peer_wscale = parse_tcp_options_wscale(tcp_hdr).unwrap_or(0);
            let (app_io, from_app_rx, to_app_tx) =
                spawn_tcp_duplex_bridge(rt_handle, key, cmd_tx.clone());
            let iss: u32 = 0x5800_0000 ^ ((peer.port() as u32) << 10) ^ (local_port as u32);
            let rcv_nxt = seg_seq.wrapping_add(1);

            out_eth_frames.push(build_tcp_eth(
                &HOST_MAC,
                &smac,
                local_port,
                peer,
                iss,
                rcv_nxt,
                TCP_SYN | TCP_ACK,
                65535,
                true,
                ip_id,
                &[],
            ));

            tcp_flows.insert(
                key,
                TcpFlow {
                    phase: TcpPhase::SynReceived,
                    snd_una: iss,
                    snd_nxt: iss.wrapping_add(1),
                    rcv_nxt,
                    peer_win: (raw_win << peer_wscale).max(16384),
                    peer_wscale,
                    syn_sent_at: Instant::now(),
                    syn_retries: 0,
                    pending_connect: None,
                    pending_accept: Some((accept_tx.clone(), app_io)),
                    from_app_rx,
                    to_app_tx: Some(to_app_tx),
                    tx_queue: VecDeque::new(),
                    tx_unacked: VecDeque::new(),
                    ooo: BTreeMap::new(),
                    needs_ack: false,
                },
            );
            return;
        }
    }

    // Unmatched non-RST packet -> reply RST so peer fails fast instead of hanging
    if (flags & TCP_RST) == 0 {
        let (rst_seq, rst_ack, rst_flags) = if (flags & TCP_ACK) != 0 {
            (seg_ack, 0, TCP_RST)
        } else {
            let syn_fin_add = u32::from((flags & (TCP_SYN | TCP_FIN)) != 0);
            (
                0,
                seg_seq
                    .wrapping_add(payload.len() as u32)
                    .wrapping_add(syn_fin_add),
                TCP_RST | TCP_ACK,
            )
        };
        out_eth_frames.push(build_tcp_eth(
            &HOST_MAC,
            &smac,
            local_port,
            peer,
            rst_seq,
            rst_ack,
            rst_flags,
            0,
            false,
            ip_id,
            &[],
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn process_incoming_eth_frame(
    ef: &[u8],
    rt_handle: &tokio::runtime::Handle,
    cmd_tx: &Sender<NcmCmd>,
    peer_mac: &mut Option<[u8; 6]>,
    peer_ipv4: &mut Option<Ipv4Addr>,
    peer_ipv6: &mut Option<Ipv6Addr>,
    peer_changed: &mut bool,
    mdns_cache: &Mutex<HashMap<String, MdnsServiceRecord>>,
    tcp_flows: &mut HashMap<TcpKey, TcpFlow>,
    tcp_listeners: &HashMap<u16, mpsc::UnboundedSender<(SocketAddr, DuplexStream)>>,
    udp_sockets: &HashMap<u16, mpsc::UnboundedSender<(SocketAddr, Vec<u8>)>>,
    out_eth_frames: &mut Vec<Vec<u8>>,
    ip_id: &mut u16,
) {
    if ef.len() < 14 {
        return;
    }
    let smac = [ef[6], ef[7], ef[8], ef[9], ef[10], ef[11]];
    let et = u16::from_be_bytes([ef[12], ef[13]]);

    if smac != HOST_MAC && (smac[0] & 0x01) == 0 && *peer_mac != Some(smac) {
        *peer_mac = Some(smac);
        *peer_changed = true;
    }

    match et {
        // ARP
        0x0806 if ef.len() >= 42 => {
            let oper = u16::from_be_bytes([ef[20], ef[21]]);
            let sha = [ef[22], ef[23], ef[24], ef[25], ef[26], ef[27]];
            let spa = Ipv4Addr::new(ef[28], ef[29], ef[30], ef[31]);
            let tpa = Ipv4Addr::new(ef[38], ef[39], ef[40], ef[41]);

            if sha != HOST_MAC && *peer_mac != Some(sha) {
                *peer_mac = Some(sha);
                *peer_changed = true;
            }
            if !spa.is_unspecified()
                && spa != HOST_IPV4
                && (spa.octets()[..3] == HOST_IPV4.octets()[..3] || spa.is_link_local())
                && *peer_ipv4 != Some(spa)
            {
                *peer_ipv4 = Some(spa);
                *peer_changed = true;
            }

            if oper == 1 && tpa == HOST_IPV4 {
                let mut rep = Vec::with_capacity(42);
                rep.extend_from_slice(&sha);
                rep.extend_from_slice(&HOST_MAC);
                rep.extend_from_slice(&0x0806u16.to_be_bytes());
                rep.extend_from_slice(&[0x00, 0x01, 0x08, 0x00, 6, 4, 0x00, 0x02]);
                rep.extend_from_slice(&HOST_MAC);
                rep.extend_from_slice(&HOST_IPV4.octets());
                rep.extend_from_slice(&sha);
                rep.extend_from_slice(&spa.octets());
                out_eth_frames.push(rep);
            }
        }
        // IPv4
        0x0800 if ef.len() >= 34 => {
            let ihl = ((ef[14] & 0x0F) as usize) * 4;
            if ihl < 20 || 14 + ihl > ef.len() {
                return;
            }
            let total_len = u16::from_be_bytes([ef[16], ef[17]]) as usize;
            let ip_end = (14 + total_len).clamp(14 + ihl, ef.len());
            let proto = ef[23];
            let sip = Ipv4Addr::new(ef[26], ef[27], ef[28], ef[29]);
            let dip = Ipv4Addr::new(ef[30], ef[31], ef[32], ef[33]);
            let payload = &ef[14 + ihl..ip_end];

            if !sip.is_unspecified()
                && sip != HOST_IPV4
                && (sip.octets()[..3] == HOST_IPV4.octets()[..3] || sip.is_link_local())
                && *peer_ipv4 != Some(sip)
            {
                *peer_ipv4 = Some(sip);
                *peer_changed = true;
            }

            match proto {
                // ICMPv4 Echo Request -> Reply
                1 if dip == HOST_IPV4 && payload.len() >= 8 && payload[0] == 8 => {
                    let mut rep = payload.to_vec();
                    rep[0] = 0;
                    rep[2] = 0;
                    rep[3] = 0;
                    let csum = ipv4_hdr_checksum(&rep);
                    rep[2..4].copy_from_slice(&csum.to_be_bytes());
                    *ip_id = ip_id.wrapping_add(1);
                    out_eth_frames.push(build_ipv4_eth(
                        &HOST_MAC,
                        &smac,
                        &HOST_IPV4.octets(),
                        &sip.octets(),
                        1,
                        *ip_id,
                        &rep,
                    ));
                }
                // UDPv4
                17 if payload.len() >= 8 => {
                    let sp = u16::from_be_bytes([payload[0], payload[1]]);
                    let dp = u16::from_be_bytes([payload[2], payload[3]]);
                    let ulen =
                        (u16::from_be_bytes([payload[4], payload[5]]) as usize).clamp(8, payload.len());
                    let upayload = &payload[8..ulen];

                    if dp == 67 && sp == 68 {
                        if let Some((dhcp_eth, chaddr, is_ack)) =
                            handle_dhcpv4_packet(upayload, ip_id)
                        {
                            *peer_mac = Some(chaddr);
                            if is_ack && *peer_ipv4 != Some(PEER_DHCP_IPV4) {
                                *peer_ipv4 = Some(PEER_DHCP_IPV4);
                                *peer_changed = true;
                                info!(
                                    "DHCPv4 USB DirectLink (en2): memberikan IP {} ke iPhone",
                                    PEER_DHCP_IPV4
                                );
                            }
                            out_eth_frames.push(dhcp_eth);
                        }
                    } else {
                        if sp == 5353 || dp == 5353 {
                            parse_mdns_packet(upayload, mdns_cache);
                        }
                        if let Some(tx) = udp_sockets.get(&dp) {
                            let _ = tx.send((SocketAddr::new(IpAddr::V4(sip), sp), upayload.to_vec()));
                        }
                    }
                }
                // TCPv4
                6 if dip == HOST_IPV4 && payload.len() >= 20 => {
                    let sp = u16::from_be_bytes([payload[0], payload[1]]);
                    let dp = u16::from_be_bytes([payload[2], payload[3]]);
                    handle_incoming_tcp_segment(
                        SocketAddr::new(IpAddr::V4(sip), sp),
                        dp,
                        smac,
                        payload,
                        rt_handle,
                        cmd_tx,
                        tcp_flows,
                        tcp_listeners,
                        out_eth_frames,
                        ip_id,
                    );
                }
                _ => {}
            }
        }
        // IPv6
        0x86DD if ef.len() >= 54 => {
            let plen = u16::from_be_bytes([ef[18], ef[19]]) as usize;
            let ip_end = (54 + plen).clamp(54, ef.len());
            let nh = ef[20];
            let mut sip_b = [0u8; 16];
            let mut dip_b = [0u8; 16];
            sip_b.copy_from_slice(&ef[22..38]);
            dip_b.copy_from_slice(&ef[38..54]);
            let sip = Ipv6Addr::from(sip_b);
            let dip = Ipv6Addr::from(dip_b);
            let payload = &ef[54..ip_end];

            if (sip_b[0] == 0xfe && (sip_b[1] & 0xc0) == 0x80)
                && sip != HOST_IPV6
                && *peer_ipv6 != Some(sip)
            {
                *peer_ipv6 = Some(sip);
                *peer_changed = true;
            }

            match nh {
                // ICMPv6
                58 if payload.len() >= 8 => {
                    let icmp_type = payload[0];
                    if icmp_type == 135 && payload.len() >= 24 {
                        // Neighbor Solicitation targeting HOST_IPV6
                        let target = &payload[8..24];
                        let our_ip6 = HOST_IPV6.octets();
                        if target == our_ip6 {
                            let mut na = Vec::with_capacity(32);
                            na.extend_from_slice(&[136, 0, 0, 0]);
                            na.extend_from_slice(&0x6000_0000u32.to_be_bytes());
                            na.extend_from_slice(&our_ip6);
                            na.extend_from_slice(&[2, 1]);
                            na.extend_from_slice(&HOST_MAC);
                            let dst_ip = if sip.is_unspecified() {
                                [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01]
                            } else {
                                sip_b
                            };
                            let dst_mac = if sip.is_unspecified() {
                                [0x33, 0x33, 0, 0, 0, 1]
                            } else {
                                smac
                            };
                            let csum = ipv6_upper_checksum(&our_ip6, &dst_ip, 58, &na);
                            na[2..4].copy_from_slice(&csum.to_be_bytes());
                            out_eth_frames.push(build_ipv6_eth(
                                &HOST_MAC,
                                &dst_mac,
                                &our_ip6,
                                &dst_ip,
                                58,
                                255,
                                &na,
                            ));
                        }
                    } else if icmp_type == 128 && dip == HOST_IPV6 {
                        let our_ip6 = HOST_IPV6.octets();
                        let mut rep = payload.to_vec();
                        rep[0] = 129;
                        rep[2] = 0;
                        rep[3] = 0;
                        let csum = ipv6_upper_checksum(&our_ip6, &sip_b, 58, &rep);
                        rep[2..4].copy_from_slice(&csum.to_be_bytes());
                        out_eth_frames.push(build_ipv6_eth(
                            &HOST_MAC,
                            &smac,
                            &our_ip6,
                            &sip_b,
                            58,
                            64,
                            &rep,
                        ));
                    }
                }
                // UDPv6
                17 if payload.len() >= 8 => {
                    let sp = u16::from_be_bytes([payload[0], payload[1]]);
                    let dp = u16::from_be_bytes([payload[2], payload[3]]);
                    let ulen =
                        (u16::from_be_bytes([payload[4], payload[5]]) as usize).clamp(8, payload.len());
                    let upayload = &payload[8..ulen];

                    if sp == 5353 || dp == 5353 {
                        parse_mdns_packet(upayload, mdns_cache);
                    }
                    if let Some(tx) = udp_sockets.get(&dp) {
                        let _ = tx.send((SocketAddr::new(IpAddr::V6(sip), sp), upayload.to_vec()));
                    }
                }
                // TCPv6
                6 if dip == HOST_IPV6 && payload.len() >= 20 => {
                    let sp = u16::from_be_bytes([payload[0], payload[1]]);
                    let dp = u16::from_be_bytes([payload[2], payload[3]]);
                    handle_incoming_tcp_segment(
                        SocketAddr::new(IpAddr::V6(sip), sp),
                        dp,
                        smac,
                        payload,
                        rt_handle,
                        cmd_tx,
                        tcp_flows,
                        tcp_listeners,
                        out_eth_frames,
                        ip_id,
                    );
                }
                _ => {}
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ncm_io_loop(
    api: &'static LibUsb0,
    h_ctrl_usize: usize,
    h_data_usize: usize,
    spec: NcmInterfaceSpec,
    max_in_size: usize,
    max_out_size: usize,
    rt_handle: tokio::runtime::Handle,
    cmd_rx: Receiver<NcmCmd>,
    cmd_tx_for_accept: Sender<NcmCmd>,
    peer_state: Arc<Mutex<Option<NcmPeerInfo>>>,
    mdns_cache: Arc<Mutex<HashMap<String, MdnsServiceRecord>>>,
    stop: Arc<AtomicBool>,
    parent_stop: Arc<AtomicBool>,
) {
    let h_ctrl = h_ctrl_usize as *mut c_void;
    let h_data = h_data_usize as *mut c_void;

    let mut ncm_seq: u16 = 1;
    let mut ip_id: u16 = 1;
    let mut next_ephemeral_port: u16 = 49200;

    let mut peer_mac: Option<[u8; 6]> = None;
    let mut peer_ipv4: Option<Ipv4Addr> = None;
    let mut peer_ipv6: Option<Ipv6Addr> = None;

    let mut tcp_flows: HashMap<TcpKey, TcpFlow> = HashMap::new();
    let mut tcp_listeners: HashMap<u16, mpsc::UnboundedSender<(SocketAddr, DuplexStream)>> =
        HashMap::new();
    let mut udp_sockets: HashMap<u16, mpsc::UnboundedSender<(SocketAddr, Vec<u8>)>> =
        HashMap::new();

    let mut out_eth_frames: Vec<Vec<u8>> = Vec::with_capacity(64);

    // Send initial ICMPv6 Router Solicitation + mDNS PTR discovery to wake IPv6 & _rdlink._tcp immediately
    {
        let all_routers_mac = [0x33, 0x33, 0x00, 0x00, 0x00, 0x02];
        let all_routers_ip = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02];
        let our_ip6 = HOST_IPV6.octets();
        let mut rs = vec![133u8, 0, 0, 0, 0, 0, 0, 0, 1, 1];
        rs.extend_from_slice(&HOST_MAC);
        let rs_csum = ipv6_upper_checksum(&our_ip6, &all_routers_ip, 58, &rs);
        rs[2..4].copy_from_slice(&rs_csum.to_be_bytes());
        out_eth_frames.push(build_ipv6_eth(
            &HOST_MAC,
            &all_routers_mac,
            &our_ip6,
            &all_routers_ip,
            58,
            255,
            &rs,
        ));

        let qdns = build_mdns_query_dns(&[
            "_rdlink._tcp.local.",
            "_airplay._tcp.local.",
            "_remotepairing._tcp.local.",
        ]);
        let mdns_mac6 = [0x33, 0x33, 0x00, 0x00, 0x00, 0xfb];
        let mdns_v6 = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb)),
            5353,
        );
        out_eth_frames.push(build_udp_eth(
            &HOST_MAC,
            &mdns_mac6,
            5353,
            mdns_v6,
            &mut ip_id,
            &qdns,
        ));
    }

    const URB_COUNT: usize = 4;
    let urb_buf_size = max_in_size.max(32768);
    let mut contexts = [ptr::null_mut(); URB_COUNT];
    let mut buffers: Vec<Vec<u8>> = (0..URB_COUNT).map(|_| vec![0u8; urb_buf_size]).collect();
    let mut async_ok = false;

    if let (Some(setup_fn), Some(submit_fn)) = (api.usb_bulk_setup_async, api.usb_submit_async) {
        async_ok = true;
        unsafe {
            for i in 0..URB_COUNT {
                if setup_fn(h_data, &mut contexts[i], spec.ep_in) < 0
                    || submit_fn(
                        contexts[i],
                        buffers[i].as_mut_ptr(),
                        urb_buf_size as c_int,
                    ) < 0
                {
                    async_ok = false;
                    break;
                }
            }
        }
        if !async_ok {
            unsafe {
                for ctx in &mut contexts {
                    if !ctx.is_null() {
                        if let Some(cancel_fn) = api.usb_cancel_async {
                            let _ = cancel_fn(*ctx);
                        }
                        if let Some(free_fn) = api.usb_free_async {
                            let _ = free_fn(ctx);
                        }
                    }
                }
            }
        }
    }

    let mut sync_rx_buf = if async_ok {
        Vec::new()
    } else {
        vec![0u8; urb_buf_size]
    };
    let mut slot = 0usize;
    let mut last_intr_poll = Instant::now();

    let flush_tx = |frames: &mut Vec<Vec<u8>>, seq: &mut u16| {
        let mut idx = 0usize;
        while idx < frames.len() {
            let slice = &frames[idx..];
            let ntb = wrap_ncm_ntb16_batch(*seq, slice, max_out_size);
            if ntb.is_empty() {
                break;
            }
            *seq = seq.wrapping_add(1);
            let ndp_len = u16::from_le_bytes([ntb[16], ntb[17]]) as usize;
            let packed = ((ndp_len.saturating_sub(8)) / 4).saturating_sub(1).max(1);
            unsafe {
                let _ = (api.usb_bulk_write)(
                    h_data,
                    spec.ep_out as c_int,
                    ntb.as_ptr(),
                    ntb.len() as c_int,
                    250,
                );
            }
            idx += packed;
        }
        frames.clear();
    };

    flush_tx(&mut out_eth_frames, &mut ncm_seq);

    while !stop.load(Ordering::Relaxed) && !parent_stop.load(Ordering::Relaxed) {
        // 1. Periodically drain NCM Control interrupt endpoint so link status never stalls
        if last_intr_poll.elapsed() >= Duration::from_millis(200) {
            last_intr_poll = Instant::now();
            let mut intr_buf = [0u8; 64];
            unsafe {
                let _ = (api.usb_bulk_read)(
                    h_ctrl,
                    spec.ctrl_ep_intr as c_int,
                    intr_buf.as_mut_ptr(),
                    intr_buf.len() as c_int,
                    2,
                );
            }
        }

        // 2. Process control commands from async tasks
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                NcmCmd::ListenTcp {
                    local_port,
                    accept_tx,
                } => {
                    tcp_listeners.insert(local_port, accept_tx);
                }
                NcmCmd::BindUdp { local_port, rx_tx } => {
                    udp_sockets.insert(local_port, rx_tx);
                }
                NcmCmd::SendUdp {
                    local_port,
                    dst,
                    data,
                } => {
                    let dmac = resolve_dst_mac(dst.ip(), peer_mac);
                    out_eth_frames.push(build_udp_eth(
                        &HOST_MAC,
                        &dmac,
                        local_port,
                        dst,
                        &mut ip_id,
                        &data,
                    ));
                }
                NcmCmd::QueryMdns { services } => {
                    let refs: Vec<&str> = services.iter().map(|s| s.as_str()).collect();
                    let qdns = build_mdns_query_dns(&refs);
                    let mdns_mac6 = [0x33, 0x33, 0x00, 0x00, 0x00, 0xfb];
                    let mdns_v6 = SocketAddr::new(
                        IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb)),
                        5353,
                    );
                    out_eth_frames.push(build_udp_eth(
                        &HOST_MAC,
                        &mdns_mac6,
                        5353,
                        mdns_v6,
                        &mut ip_id,
                        &qdns,
                    ));
                    let mdns_mac4 = [0x01, 0x00, 0x5e, 0x00, 0x00, 0xfb];
                    let mdns_v4 =
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 251)), 5353);
                    out_eth_frames.push(build_udp_eth(
                        &HOST_MAC,
                        &mdns_mac4,
                        5353,
                        mdns_v4,
                        &mut ip_id,
                        &qdns,
                    ));
                }
                NcmCmd::ConnectTcp { peer, reply } => {
                    let Some(pmac) = peer_mac else {
                        let _ = reply.send(Err(anyhow!(
                            "Alamat MAC USB DirectLink iPhone belum terdeteksi"
                        )));
                        continue;
                    };
                    let mut local_port = next_ephemeral_port;
                    next_ephemeral_port = if next_ephemeral_port >= 65500 {
                        49200
                    } else {
                        next_ephemeral_port + 1
                    };
                    while tcp_flows.contains_key(&TcpKey { local_port, peer }) {
                        local_port = local_port.wrapping_add(1).max(49200);
                    }
                    let key = TcpKey { local_port, peer };
                    let (app_io, from_app_rx, to_app_tx) =
                        spawn_tcp_duplex_bridge(&rt_handle, key, cmd_tx_for_accept.clone());
                    let iss: u32 = 0x2400_0000 ^ ((local_port as u32) << 11);

                    out_eth_frames.push(build_tcp_eth(
                        &HOST_MAC,
                        &pmac,
                        local_port,
                        peer,
                        iss,
                        0,
                        TCP_SYN,
                        65535,
                        true,
                        &mut ip_id,
                        &[],
                    ));

                    tcp_flows.insert(
                        key,
                        TcpFlow {
                            phase: TcpPhase::SynSent,
                            snd_una: iss,
                            snd_nxt: iss.wrapping_add(1),
                            rcv_nxt: 0,
                            peer_win: 65535,
                            peer_wscale: 0,
                            syn_sent_at: Instant::now(),
                            syn_retries: 0,
                            pending_connect: Some((reply, app_io)),
                            pending_accept: None,
                            from_app_rx,
                            to_app_tx: Some(to_app_tx),
                            tx_queue: VecDeque::new(),
                            tx_unacked: VecDeque::new(),
                            ooo: BTreeMap::new(),
                            needs_ack: false,
                        },
                    );
                }
                NcmCmd::CloseTcp { key } => {
                    if let Some(mut flow) = tcp_flows.remove(&key) {
                        if flow.phase == TcpPhase::Established
                            && let Some(pmac) = peer_mac
                        {
                            out_eth_frames.push(build_tcp_eth(
                                &HOST_MAC,
                                &pmac,
                                key.local_port,
                                key.peer,
                                flow.snd_nxt,
                                flow.rcv_nxt,
                                TCP_FIN | TCP_ACK,
                                65535,
                                false,
                                &mut ip_id,
                                &[],
                            ));
                        }
                        flow.phase = TcpPhase::Closed;
                    }
                }
            }
        }

        // 3. Pump outgoing application TCP buffers + SYN/data retransmissions
        if let Some(pmac) = peer_mac {
            let mut dead_keys = Vec::new();
            for (&key, flow) in tcp_flows.iter_mut() {
                match flow.phase {
                    TcpPhase::SynSent | TcpPhase::SynReceived => {
                        if flow.syn_sent_at.elapsed() >= Duration::from_millis(400) {
                            if flow.syn_retries >= 6 {
                                if let Some((reply, _)) = flow.pending_connect.take() {
                                    let _ = reply.send(Err(anyhow!(
                                        "Timeout menunggu respons TCP SYN+ACK dari {}",
                                        key.peer
                                    )));
                                }
                                dead_keys.push(key);
                            } else {
                                flow.syn_retries += 1;
                                flow.syn_sent_at = Instant::now();
                                let flags = if flow.phase == TcpPhase::SynSent {
                                    TCP_SYN
                                } else {
                                    TCP_SYN | TCP_ACK
                                };
                                out_eth_frames.push(build_tcp_eth(
                                    &HOST_MAC,
                                    &pmac,
                                    key.local_port,
                                    key.peer,
                                    flow.snd_una,
                                    flow.rcv_nxt,
                                    flags,
                                    65535,
                                    true,
                                    &mut ip_id,
                                    &[],
                                ));
                            }
                        }
                    }
                    TcpPhase::Established => {
                        while let Ok(chunk) = flow.from_app_rx.try_recv() {
                            for seg in chunk.chunks(TCP_MSS) {
                                flow.tx_queue.push_back(seg.to_vec());
                            }
                        }

                        // Retransmit oldest un-ACKed segment on 250ms RTO
                        if let Some(front) = flow.tx_unacked.front_mut()
                            && front.sent_at.elapsed() >= Duration::from_millis(250)
                        {
                            front.sent_at = Instant::now();
                            out_eth_frames.push(build_tcp_eth(
                                &HOST_MAC,
                                &pmac,
                                key.local_port,
                                key.peer,
                                front.seq,
                                flow.rcv_nxt,
                                TCP_PSH | TCP_ACK,
                                65535,
                                false,
                                &mut ip_id,
                                &front.data,
                            ));
                        }

                        while let Some(next_seg) = flow.tx_queue.front() {
                            let in_flight = flow.snd_nxt.wrapping_sub(flow.snd_una);
                            if in_flight.saturating_add(next_seg.len() as u32) > flow.peer_win {
                                break;
                            }
                            let seg_data = flow.tx_queue.pop_front().unwrap();
                            let seq = flow.snd_nxt;
                            flow.snd_nxt = flow.snd_nxt.wrapping_add(seg_data.len() as u32);
                            flow.needs_ack = false;
                            out_eth_frames.push(build_tcp_eth(
                                &HOST_MAC,
                                &pmac,
                                key.local_port,
                                key.peer,
                                seq,
                                flow.rcv_nxt,
                                TCP_PSH | TCP_ACK,
                                65535,
                                false,
                                &mut ip_id,
                                &seg_data,
                            ));
                            flow.tx_unacked.push_back(TxSeg {
                                seq,
                                data: seg_data,
                                sent_at: Instant::now(),
                            });
                        }
                    }
                    TcpPhase::Closed => {
                        dead_keys.push(key);
                    }
                }
            }
            for k in dead_keys {
                tcp_flows.remove(&k);
            }
        }

        if !out_eth_frames.is_empty() {
            flush_tx(&mut out_eth_frames, &mut ncm_seq);
        }

        // 4. Reap incoming NCM Bulk IN URBs (4-slot async ring or short sync read)
        let mut peer_changed = false;
        if async_ok {
            let reap_fn = api.usb_reap_async_nocancel.unwrap();
            let submit_fn = api.usb_submit_async.unwrap();
            // Drain up to 8 ready URBs per iteration for 100+ Mbps burst throughput
            for _ in 0..8 {
                let timeout_ms = if out_eth_frames.is_empty() { 4 } else { 0 };
                let n = unsafe { reap_fn(contexts[slot], timeout_ms) };
                if n > 0 {
                    for ef in unwrap_ncm_ntb16(&buffers[slot][..n as usize]) {
                        process_incoming_eth_frame(
                            ef,
                            &rt_handle,
                            &cmd_tx_for_accept,
                            &mut peer_mac,
                            &mut peer_ipv4,
                            &mut peer_ipv6,
                            &mut peer_changed,
                            &mdns_cache,
                            &mut tcp_flows,
                            &tcp_listeners,
                            &udp_sockets,
                            &mut out_eth_frames,
                            &mut ip_id,
                        );
                    }
                    unsafe {
                        let _ = submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            urb_buf_size as c_int,
                        );
                    }
                    slot = (slot + 1) % URB_COUNT;
                } else if n == 0 {
                    unsafe {
                        let _ = submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            urb_buf_size as c_int,
                        );
                    }
                    slot = (slot + 1) % URB_COUNT;
                } else if n == LIBUSB0_ETIMEDOUT {
                    break;
                } else {
                    if let Some(cancel_fn) = api.usb_cancel_async {
                        unsafe {
                            let _ = cancel_fn(contexts[slot]);
                        }
                    }
                    unsafe {
                        let _ = submit_fn(
                            contexts[slot],
                            buffers[slot].as_mut_ptr(),
                            urb_buf_size as c_int,
                        );
                    }
                    slot = (slot + 1) % URB_COUNT;
                    break;
                }
            }
        } else {
            let n = unsafe {
                (api.usb_bulk_read)(
                    h_data,
                    spec.ep_in as c_int,
                    sync_rx_buf.as_mut_ptr(),
                    sync_rx_buf.len() as c_int,
                    5,
                )
            };
            if n > 0 {
                for ef in unwrap_ncm_ntb16(&sync_rx_buf[..n as usize]) {
                    process_incoming_eth_frame(
                        ef,
                        &rt_handle,
                        &cmd_tx_for_accept,
                        &mut peer_mac,
                        &mut peer_ipv4,
                        &mut peer_ipv6,
                        &mut peer_changed,
                        &mdns_cache,
                        &mut tcp_flows,
                        &tcp_listeners,
                        &udp_sockets,
                        &mut out_eth_frames,
                        &mut ip_id,
                    );
                }
            }
        }

        if peer_changed
            && let Some(m) = peer_mac
        {
            debug!(
                "NCM DirectLink peer: MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} IPv4={:?} IPv6={:?}",
                m[0], m[1], m[2], m[3], m[4], m[5], peer_ipv4, peer_ipv6
            );
            *peer_state.lock() = Some(NcmPeerInfo {
                peer_ipv4,
                peer_ipv6,
            });
        }

        // Emit coalesced ACKs for any TCP flow that received data during this batch
        if let Some(pmac) = peer_mac {
            for (&key, flow) in tcp_flows.iter_mut() {
                if flow.phase == TcpPhase::Established && flow.needs_ack {
                    flow.needs_ack = false;
                    out_eth_frames.push(build_tcp_eth(
                        &HOST_MAC,
                        &pmac,
                        key.local_port,
                        key.peer,
                        flow.snd_nxt,
                        flow.rcv_nxt,
                        TCP_ACK,
                        65535,
                        false,
                        &mut ip_id,
                        &[],
                    ));
                }
            }
        }

        if !out_eth_frames.is_empty() {
            flush_tx(&mut out_eth_frames, &mut ncm_seq);
        }
    }

    // Politely send RST/FIN on active TCP flows before tearing down USB interfaces
    if let Some(pmac) = peer_mac {
        for (&key, flow) in &tcp_flows {
            if flow.phase == TcpPhase::Established {
                out_eth_frames.push(build_tcp_eth(
                    &HOST_MAC,
                    &pmac,
                    key.local_port,
                    key.peer,
                    flow.snd_nxt,
                    flow.rcv_nxt,
                    TCP_FIN | TCP_ACK,
                    65535,
                    false,
                    &mut ip_id,
                    &[],
                ));
            }
        }
        if !out_eth_frames.is_empty() {
            flush_tx(&mut out_eth_frames, &mut ncm_seq);
        }
    }

    unsafe {
        if async_ok {
            for ctx in &mut contexts {
                if !ctx.is_null() {
                    if let Some(cancel_fn) = api.usb_cancel_async {
                        let _ = cancel_fn(*ctx);
                    }
                    if let Some(free_fn) = api.usb_free_async {
                        let _ = free_fn(ctx);
                    }
                }
            }
        }
        let _ = (api.usb_set_altinterface)(h_data, 0);
        let _ = (api.usb_release_interface)(h_data, spec.data_iface as c_int);
        let _ = (api.usb_close)(h_data);
        let _ = (api.usb_release_interface)(h_ctrl, spec.ctrl_iface as c_int);
        let _ = (api.usb_close)(h_ctrl);
    }
}

fn resolve_dst_mac(ip: IpAddr, peer_mac: Option<[u8; 6]>) -> [u8; 6] {
    match ip {
        IpAddr::V4(v4) if v4.is_multicast() => {
            let o = v4.octets();
            [0x01, 0x00, 0x5e, o[1] & 0x7f, o[2], o[3]]
        }
        IpAddr::V4(v4) if v4.is_broadcast() => [0xff; 6],
        IpAddr::V6(v6) if v6.is_multicast() => {
            let o = v6.octets();
            [0x33, 0x33, o[12], o[13], o[14], o[15]]
        }
        _ => peer_mac.unwrap_or([0xff; 6]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dhcpv4_nak_on_stale_subnet_and_ack_on_valid_request() {
        let mut req = vec![0u8; 240];
        req[0] = 1; // BOOTREQUEST
        req[1] = 1;
        req[2] = 6;
        req[4..8].copy_from_slice(&0x1122_3344u32.to_be_bytes());
        req[28..34].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        req[236..240].copy_from_slice(&[99, 130, 83, 99]);

        // 1. Stale INIT-REBOOT REQUEST for 192.168.250.2 -> must return DHCP NAK (type 6), is_ack=false
        let mut stale = req.clone();
        stale.extend_from_slice(&[53, 1, 3, 50, 4, 192, 168, 250, 2, 255]);
        let mut ip_id = 1u16;
        let (nak_eth, mac, is_ack) = handle_dhcpv4_packet(&stale, &mut ip_id).unwrap();
        assert!(!is_ack);
        assert_eq!(mac, [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        // Broadcast Ethernet destination + DHCP option 53 = 6 (NAK)
        assert_eq!(&nak_eth[0..6], &[0xFF; 6]);
        let bootp_off = 14 + 20 + 8;
        assert_eq!(&nak_eth[bootp_off + 240..bootp_off + 243], &[53, 1, 6]);

        // 2. Valid REQUEST for PEER_DHCP_IPV4 (192.168.252.2) -> must return DHCP ACK (type 5), is_ack=true
        let mut valid = req;
        valid.extend_from_slice(&[53, 1, 3, 50, 4]);
        valid.extend_from_slice(&PEER_DHCP_IPV4.octets());
        valid.push(255);
        let (ack_eth, _, is_ack2) = handle_dhcpv4_packet(&valid, &mut ip_id).unwrap();
        assert!(is_ack2);
        assert_eq!(&ack_eth[bootp_off + 240..bootp_off + 243], &[53, 1, 5]);
        assert_eq!(
            &ack_eth[bootp_off + 16..bootp_off + 20],
            &PEER_DHCP_IPV4.octets()
        );
    }
}
