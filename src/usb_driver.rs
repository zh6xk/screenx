//! Automatic Zero-Reboot Windows `libusb-win32` Composite Parent USB Driver Manager.
//!
//! Ensures ANY plugged-in Apple iPhone or iPad (`USB\VID_05AC&PID_XXXX`, Composite Parent)
//! automatically receives the exact same `libusb-win32 1.2.6.0` Composite Parent driver
//! (`iPhone (Composite Parent)` / `iPad (Composite Parent)`, `Service = libusb0`, stripping
//! `LowerFilters` / `UpperFilters`) with **zero Windows reboot**, even on fresh PCs or
//! newly attached iPad/iPhone PIDs that have never been installed before.

use std::ffi::{OsStr, c_void};
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tracing::{info, warn};

pub const APPLE_VID: u16 = 0x05AC;

// Official LGPL-2.1 signed libusb-win32 1.2.6.0 binaries (04/28/2019, kernel-signed libusb0.sys)
const EMBED_AMD64_LIBUSB0_SYS: &[u8] = include_bytes!("../assets/libusb0/amd64/libusb0.sys");
const EMBED_AMD64_LIBUSB0_DLL: &[u8] = include_bytes!("../assets/libusb0/amd64/libusb0.dll");
const EMBED_AMD64_LIBUSBK_DLL: &[u8] = include_bytes!("../assets/libusb0/amd64/libusbk.dll");
const EMBED_X86_LIBUSB0_DLL: &[u8] = include_bytes!("../assets/libusb0/x86/libusb0_x86.dll");

/// Connected Apple iPhone / iPad USB Composite Parent device discovered via Win32 SetupAPI.
#[derive(Debug, Clone)]
pub struct AppleUsbParentInfo {
    pub pid: u16,
    pub instance_id: String,
    pub serial: String,
    pub composite_name: String,
    pub current_service: String,
    pub is_libusb0: bool,
    pub problem_code: u32,
}

impl AppleUsbParentInfo {
    /// True when the device is NOT currently running on `libusb0.sys` (e.g. still on
    /// Windows/Apple `usbccgp` `Apple Mobile Device USB Composite Device`) or has a PnP error.
    pub fn needs_driver_install(&self) -> bool {
        !self.is_libusb0 || self.problem_code != 0
    }
}

/// Returns true for genuine Apple iOS / iPadOS composite mobile PIDs (`0x1290..=0x12AF`),
/// excluding Recovery/DFU (`0x1281`/`0x1227`), Apple KIS (`0x1881`), and HID accessories.
pub fn is_apple_mobile_composite_pid(pid: u16) -> bool {
    (0x1290..=0x12AF).contains(&pid)
}

/// Exact Composite Parent device name matching `oem41.inf` (`iPhone (Composite Parent)`)
/// and `oem43.inf` (`iPad (Composite Parent)`).
pub fn composite_device_name_for_pid(pid: u16, existing_desc: &str) -> String {
    let low = existing_desc.to_ascii_lowercase();
    if matches!(
        pid,
        0x129A | 0x129F | 0x12A2 | 0x12A3 | 0x12A4 | 0x12A5 | 0x12A6 | 0x12AB
    ) || low.contains("ipad")
    {
        "iPad (Composite Parent)".to_string()
    } else if matches!(pid, 0x1291 | 0x1293 | 0x1299 | 0x129E | 0x12AA) || low.contains("ipod") {
        "iPod (Composite Parent)".to_string()
    } else {
        "iPhone (Composite Parent)".to_string()
    }
}

/// Generates an INF file matching `oem41.inf` / `oem43.inf` identically (`libusb-win32 1.2.6.0`,
/// `Class = "libusb-win32 devices"`, `Service = libusb0`, `DelReg = LowerFilters, UpperFilters`).
#[cfg(test)]
pub fn render_composite_parent_inf(pid: u16, device_name: &str, device_guid: &str) -> String {
    render_usb_libusb_inf(APPLE_VID, pid, device_name, device_guid)
}

/// Generates a signed-ready `libusb-win32 1.2.6.0` INF for any USB `(vid, pid)` device.
pub fn render_usb_libusb_inf(vid: u16, pid: u16, device_name: &str, device_guid: &str) -> String {
    let hwid = format!("VID_{vid:04X}&PID_{pid:04X}");
    let vendor_label = if vid == APPLE_VID { "Apple " } else { "Android " };
    format!(
        "; {device_name}.inf\r\n\
; Copyright (c) 2010 libusb-win32 (GNU LGPL)\r\n\
[Strings]\r\n\
DeviceName = \"{device_name}\"\r\n\
VendorName = \"{vendor_label}\"\r\n\
SourceName = \"{device_name} Install Disk\"\r\n\
DeviceID   = \"{hwid}\"\r\n\
DeviceGUID = \"{device_guid}\"\r\n\
\r\n\
[Version]\r\n\
Signature   = \"$Windows NT$\"\r\n\
Class       = \"libusb-win32 devices\"\r\n\
ClassGuid   = {{EB781AAF-9C70-4523-A5DF-642A87ECA567}}\r\n\
Provider    = \"libusb-win32\"\r\n\
CatalogFile = {device_name}.cat\r\n\
DriverVer   = 04/28/2019, 1.2.6.0\r\n\
\r\n\
[ClassInstall32]\r\n\
Addreg = libusb_class_install_add_reg\r\n\
\r\n\
[libusb_class_install_add_reg]\r\n\
HKR,,,0,\"libusb-win32 devices\"\r\n\
HKR,,Icon,,-20\r\n\
\r\n\
[Manufacturer]\r\n\
%VendorName% = Devices, NT, NTAMD64\r\n\
\r\n\
;--------------------------------------------------------------------------\r\n\
; libusb-win32 files\r\n\
;--------------------------------------------------------------------------\r\n\
\r\n\
[SourceDisksNames]\r\n\
1 = %SourceName%\r\n\
\r\n\
[SourceDisksFiles.x86]\r\n\
libusb0.sys     = 1,amd64\r\n\
libusb0_x86.dll = 1,x86\r\n\
\r\n\
[SourceDisksFiles.amd64]\r\n\
libusb0.sys     = 1,amd64\r\n\
libusb0.dll     = 1,amd64\r\n\
libusbk.dll     = 1,amd64\r\n\
libusb0_x86.dll = 1,x86\r\n\
\r\n\
[DestinationDirs]\r\n\
libusb_files_sys       = 10,system32\\drivers\r\n\
libusb_files_dll       = 10,system32\r\n\
libusb_files_dll_wow64 = 10,syswow64\r\n\
libusb_files_dll_x86   = 10,system32\r\n\
\r\n\
[libusb_files_sys]\r\n\
libusb0.sys\r\n\
\r\n\
[libusb_files_dll]\r\n\
libusb0.dll\r\n\
libusbk.dll\r\n\
\r\n\
[libusb_files_dll_x86]\r\n\
libusb0.dll, libusb0_x86.dll\r\n\
\r\n\
[libusb_files_dll_wow64]\r\n\
libusb0.dll, libusb0_x86.dll\r\n\
\r\n\
;--------------------------------------------------------------------------\r\n\
; libusb-win32 device driver\r\n\
;--------------------------------------------------------------------------\r\n\
\r\n\
[LIBUSB_WIN32_DEV.NT]\r\n\
CopyFiles = libusb_files_sys, libusb_files_dll_x86\r\n\
\r\n\
[LIBUSB_WIN32_DEV.NTAMD64]\r\n\
CopyFiles = libusb_files_sys, libusb_files_dll, libusb_files_dll_wow64\r\n\
\r\n\
[LIBUSB_WIN32_DEV.NT.HW]\r\n\
DelReg = libusb_del_reg_hw\r\n\
AddReg = libusb_add_reg_hw\r\n\
\r\n\
[LIBUSB_WIN32_DEV.NTAMD64.HW]\r\n\
DelReg = libusb_del_reg_hw\r\n\
AddReg = libusb_add_reg_hw\r\n\
\r\n\
[LIBUSB_WIN32_DEV.NT.Services]\r\n\
AddService = libusb0, 0x00000002, libusb_add_service\r\n\
\r\n\
[LIBUSB_WIN32_DEV.NTAMD64.Services]\r\n\
AddService = libusb0, 0x00000002, libusb_add_service\r\n\
\r\n\
; Remove legacy filter drivers (including AppleLowerFilter) cleanly\r\n\
[libusb_del_reg_hw]\r\n\
HKR,,LowerFilters\r\n\
HKR,,UpperFilters\r\n\
\r\n\
; libusb-win32 device properties\r\n\
[libusb_add_reg_hw]\r\n\
HKR,,SurpriseRemovalOK,0x00010001,1\r\n\
HKR,,DeviceInterfaceGUIDs,0x00010000,%DeviceGUID%\r\n\
\r\n\
;--------------------------------------------------------------------------\r\n\
; libusb-win32 service\r\n\
;--------------------------------------------------------------------------\r\n\
\r\n\
[libusb_add_service]\r\n\
DisplayName   = \"libusb-win32 - Kernel Driver 04/28/2019 1.2.6.0\"\r\n\
ServiceType   = 1\r\n\
StartType     = 3\r\n\
ErrorControl  = 0\r\n\
ServiceBinary = %12%\\libusb0.sys\r\n\
\r\n\
;--------------------------------------------------------------------------\r\n\
; libusb-win32 devices\r\n\
;--------------------------------------------------------------------------\r\n\
\r\n\
[Devices]\r\n\
%DeviceName% = LIBUSB_WIN32_DEV, USB\\%DeviceID%\r\n\
\r\n\
[Devices.NT]\r\n\
%DeviceName% = LIBUSB_WIN32_DEV.NT, USB\\%DeviceID%\r\n\
\r\n\
[Devices.NTAMD64]\r\n\
%DeviceName% = LIBUSB_WIN32_DEV.NTAMD64, USB\\%DeviceID%\r\n"
    )
}

/// Checks `C:\Windows\INF\oem*.inf` for an already staged `libusb-win32` (`Service = libusb0`)
/// INF matching `VID_05AC&PID_XXXX` so existing signed DriverStore packages are reused cleanly.
#[allow(dead_code)]
pub fn find_existing_libusb0_oem_inf(pid: u16) -> Option<PathBuf> {
    find_existing_libusb0_oem_inf_for_vid(APPLE_VID, pid)
}

/// Checks `C:\Windows\INF\oem*.inf` for an already staged `libusb-win32` (`Service = libusb0`)
/// INF matching `VID_XXXX&PID_YYYY`.
pub fn find_existing_libusb0_oem_inf_for_vid(vid: u16, pid: u16) -> Option<PathBuf> {
    let target_hwid = format!("VID_{vid:04X}&PID_{pid:04X}").to_ascii_uppercase();
    let inf_dir = Path::new(r"C:\Windows\INF");
    let entries = fs::read_dir(inf_dir).ok()?;

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let low = fname.to_ascii_lowercase();
        if !low.starts_with("oem") || !low.ends_with(".inf") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let upper = content.to_ascii_uppercase();
        if upper.contains(&target_hwid)
            && upper.contains("LIBUSB-WIN32")
            && upper.contains("ADDSERVICE")
            && upper.contains("LIBUSB0")
            && !upper.contains("&MI_")
        {
            return Some(path);
        }
    }
    None
}

/// Path where ScreenX stages extracted/generated `libusb-win32` driver packages.
#[allow(dead_code)]
pub fn driver_package_dir(pid: u16) -> PathBuf {
    driver_package_dir_for_vid(APPLE_VID, pid)
}

/// Path where ScreenX stages extracted/generated `libusb-win32` driver packages for `(vid, pid)`.
pub fn driver_package_dir_for_vid(vid: u16, pid: u16) -> PathBuf {
    let base = directories::BaseDirs::new()
        .map(|b| b.data_local_dir().join("ScreenX").join("drivers"))
        .unwrap_or_else(|| std::env::temp_dir().join("ScreenX").join("drivers"));
    base.join(format!("VID_{vid:04X}_PID_{pid:04X}"))
}

/// Ensures `libusb0.dll` exists in `%LOCALAPPDATA%\ScreenX\drivers\runtime\libusb0.dll`
/// as a zero-reboot fallback path before or immediately after driver installation.
pub fn ensure_local_libusb0_dll() -> Option<PathBuf> {
    let dir = directories::BaseDirs::new()
        .map(|b| b.data_local_dir().join("ScreenX").join("drivers").join("runtime"))
        .unwrap_or_else(|| std::env::temp_dir().join("ScreenX").join("drivers").join("runtime"));
    let dll_path = dir.join("libusb0.dll");
    if dll_path.exists() {
        return Some(dll_path);
    }
    fs::create_dir_all(&dir).ok()?;
    fs::write(&dll_path, EMBED_AMD64_LIBUSB0_DLL).ok()?;
    Some(dll_path)
}

/// Handles elevated CLI driver installer modes:
/// - `--install-dock-driver <PID_HEX> <DEVICE_NAME> [--log <PATH>]`
/// - `--install-android-driver <VID_HEX> <PID_HEX> <DEVICE_NAME> [--log <PATH>]`
pub fn maybe_run_elevated_driver_cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(|s| s.as_str())?;
    let is_android = match mode {
        "--install-dock-driver" => false,
        "--install-android-driver" => true,
        _ => return None,
    };

    let log_path = args
        .iter()
        .position(|a| a == "--log")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let result = (|| -> Result<()> {
        if is_android {
            let vid_str = args.get(2).map(|s| s.as_str()).unwrap_or("");
            let pid_str = args.get(3).map(|s| s.as_str()).unwrap_or("");
            let device_name = args
                .get(4)
                .cloned()
                .unwrap_or_else(|| "Android USB (AOA)".to_string());
            let vid = u16::from_str_radix(vid_str.trim_start_matches("0x"), 16)
                .with_context(|| format!("VID USB tidak valid: '{vid_str}'"))?;
            let pid = u16::from_str_radix(pid_str.trim_start_matches("0x"), 16)
                .with_context(|| format!("PID USB tidak valid: '{pid_str}'"))?;
            install_android_driver_direct(vid, pid, &device_name)
        } else {
            let pid_str = args.get(2).map(|s| s.as_str()).unwrap_or("");
            let device_name = args
                .get(3)
                .cloned()
                .unwrap_or_else(|| "iPhone (Composite Parent)".to_string());
            let pid = u16::from_str_radix(pid_str.trim_start_matches("0x"), 16)
                .with_context(|| format!("PID USB tidak valid: '{pid_str}'"))?;
            install_composite_parent_driver_direct(pid, &device_name)
        }
    })();

    match result {
        Ok(()) => {
            if let Some(p) = log_path {
                let _ = fs::write(p, "OK\n");
            }
            Some(0)
        }
        Err(e) => {
            if let Some(p) = log_path {
                let _ = fs::write(p, format!("ERR: {e:#}\n"));
            }
            Some(1)
        }
    }
}

/// Automatically installs the signed `libusb-win32` driver for an Android USB device
/// (`vid:pid`, including AOA `18D1:2D00/2D01/2D04/2D05`) with zero Windows reboot.
pub fn auto_install_android_driver(vid: u16, pid: u16, device_name: &str) -> Result<()> {
    if vid == APPLE_VID
        || (!crate::usb_aoa::is_aoa_accessory_pid(vid, pid)
            && !crate::usb_aoa::is_known_android_vid(vid))
    {
        bail!("VID_PID {vid:04X}:{pid:04X} bukan perangkat Android yang didukung");
    }

    let safe_name = sanitize_driver_name(device_name, vid, pid);
    #[cfg(windows)]
    {
        if is_process_elevated() {
            return install_android_driver_direct(vid, pid, &safe_name);
        }
        win_impl::run_elevated_driver_helper_for_vid_impl(vid, pid, &safe_name, true)
    }

    #[cfg(not(windows))]
    {
        let _ = safe_name;
        bail!("Instalasi driver USB otomatis hanya didukung di Windows");
    }
}

/// Installs the Android `libusb-win32` driver directly (requires Administrator privileges).
pub fn install_android_driver_direct(vid: u16, pid: u16, device_name: &str) -> Result<()> {
    let safe_name = sanitize_driver_name(device_name, vid, pid);
    #[cfg(windows)]
    {
        win_impl::install_driver_direct_for_vid_impl(vid, pid, &safe_name)
    }
    #[cfg(not(windows))]
    {
        let _ = (vid, pid, safe_name);
        bail!("Windows only");
    }
}

fn sanitize_driver_name(name: &str, vid: u16, pid: u16) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        format!("Android_USB_{vid:04X}_{pid:04X}")
    } else {
        cleaned
    }
}

/// Automatically installs the exact `libusb-win32` Composite Parent driver for `pid`
/// with **zero Windows reboot**. If the current process is already elevated, installs directly;
/// otherwise spawns a hidden elevated helper (`--install-dock-driver`) via UAC and waits for it.
pub fn auto_install_composite_parent_driver(pid: u16, device_name: &str) -> Result<()> {
    if !is_apple_mobile_composite_pid(pid) {
        bail!("PID 0x{pid:04X} bukan perangkat iPhone/iPad yang didukung");
    }

    #[cfg(windows)]
    {
        if is_process_elevated() {
            return install_composite_parent_driver_direct(pid, device_name);
        }
        run_elevated_driver_helper(pid, device_name)
    }

    #[cfg(not(windows))]
    {
        let _ = device_name;
        bail!("Instalasi driver USB otomatis hanya didukung di Windows");
    }
}

/// Installs the driver directly (requires Administrator privileges).
pub fn install_composite_parent_driver_direct(pid: u16, device_name: &str) -> Result<()> {
    #[cfg(windows)]
    {
        win_impl::install_driver_direct_impl(pid, device_name)
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, device_name);
        bail!("Windows only");
    }
}

/// Enumerates all currently connected Apple iPhone/iPad Composite Parent USB devices.
pub fn scan_apple_composite_parents() -> Vec<AppleUsbParentInfo> {
    #[cfg(windows)]
    {
        win_impl::scan_apple_composite_parents_impl()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Connected Android USB device discovered via read-only Win32 SetupAPI registry scan.
#[derive(Debug, Clone)]
pub struct AndroidUsbDeviceInfo {
    pub vid: u16,
    pub pid: u16,
    #[allow(dead_code)]
    pub instance_id: String,
    pub serial: String,
    pub description: String,
    #[allow(dead_code)]
    pub current_service: String,
    pub is_aoa_mode: bool,
    pub is_libusb0: bool,
}

impl AndroidUsbDeviceInfo {
    pub fn needs_driver_install(&self) -> bool {
        !self.is_libusb0
    }
}

/// Enumerates plugged-in Android USB devices (both AOA `18D1:2D00/2D01/2D04/2D05` and
/// known Android OEM VIDs) using read-only SetupAPI inspection.
pub fn scan_android_usb_devices() -> Vec<AndroidUsbDeviceInfo> {
    #[cfg(windows)]
    {
        win_impl::scan_android_usb_devices_impl()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
pub fn is_process_elevated() -> bool {
    win_impl::is_process_elevated_impl()
}

#[cfg(windows)]
fn run_elevated_driver_helper(pid: u16, device_name: &str) -> Result<()> {
    win_impl::run_elevated_driver_helper_impl(pid, device_name)
}

#[cfg(windows)]
#[allow(non_camel_case_types, clippy::upper_case_acronyms)]
mod win_impl {
    use super::*;

    type BOOL = i32;
    type DWORD = u32;
    type HDEVINFO = *mut c_void;
    type HANDLE = *mut c_void;
    type HCERTSTORE = *mut c_void;
    type PCCERT_CONTEXT = *const c_void;
    type HCRYPTPROV = usize;
    type HCRYPTKEY = usize;

    const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
    const DIGCF_PRESENT: DWORD = 0x0000_0002;
    const DIGCF_ALLCLASSES: DWORD = 0x0000_0004;
    const SPDRP_DEVICEDESC: DWORD = 0x0000_0000;
    const SPDRP_SERVICE: DWORD = 0x0000_0004;
    const SPDRP_FRIENDLYNAME: DWORD = 0x0000_000C;
    const SPDRP_ADDRESS: DWORD = 0x0000_001C;
    const CM_REENUMERATE_SYNCHRONOUS: DWORD = 0x0000_0001;
    const CM_GET_DEVICE_INTERFACE_LIST_PRESENT: DWORD = 0x0000_0000;
    const IOCTL_USB_HUB_CYCLE_PORT: DWORD = 0x0022_0444;
    const GENERIC_WRITE: DWORD = 0x4000_0000;
    const FILE_SHARE_WRITE: DWORD = 0x0000_0002;
    const GUID_DEVINTERFACE_USB_HUB: GUID = GUID {
        data1: 0xF18A_0E88,
        data2: 0xC30C,
        data3: 0x11D0,
        data4: [0x88, 0x15, 0x00, 0xA0, 0xC9, 0x06, 0xBE, 0xD8],
    };

    const SPOST_PATH: DWORD = 1;
    const INSTALLFLAG_FORCE: DWORD = 0x0000_0001;

    const DIF_PROPERTYCHANGE: DWORD = 0x0000_0012;
    const DICS_ENABLE: DWORD = 0x0000_0001;
    const DICS_DISABLE: DWORD = 0x0000_0002;
    const DICS_PROPCHANGE: DWORD = 0x0000_0003;
    const DICS_FLAG_GLOBAL: DWORD = 0x0000_0001;

    const SEE_MASK_NOCLOSEPROCESS: DWORD = 0x0000_0040;
    const SW_HIDE: i32 = 0;
    const INFINITE: DWORD = 0xFFFF_FFFF;

    const TOKEN_QUERY: DWORD = 0x0008;
    const TOKEN_ELEVATION_CLASS: DWORD = 20;

    // CryptoAPI / Cert / WinTrust / MSSign32 constants
    const PROV_RSA_AES: DWORD = 24;
    const CRYPT_NEWKEYSET: DWORD = 0x0000_0008;
    const CRYPT_DELETEKEYSET: DWORD = 0x0000_0010;
    const CRYPT_MACHINE_KEYSET: DWORD = 0x0000_0020;
    const CRYPT_SILENT: DWORD = 0x0000_0040;
    const CRYPT_EXPORTABLE: DWORD = 0x0000_0001;
    const AT_SIGNATURE: DWORD = 2;

    const X509_ASN_ENCODING: DWORD = 0x0000_0001;
    const PKCS_7_ASN_ENCODING: DWORD = 0x0001_0000;
    const CERT_X500_NAME_STR: DWORD = 3;
    const X509_ENHANCED_KEY_USAGE: *const u8 = 36 as *const u8;

    const CERT_STORE_PROV_MEMORY: *const u8 = 2 as *const u8;
    const CERT_STORE_PROV_SYSTEM_W: *const u8 = 10 as *const u8;
    const CERT_SYSTEM_STORE_LOCAL_MACHINE: DWORD = 0x0002_0000;
    const CERT_STORE_MAXIMUM_ALLOWED_FLAG: DWORD = 0x0000_1000;
    const CERT_STORE_ADD_REPLACE_EXISTING: DWORD = 3;
    const CERT_KEY_PROV_INFO_PROP_ID: DWORD = 2;
    const CERT_FRIENDLY_NAME_PROP_ID: DWORD = 11;

    #[repr(C)]
    struct CERT_CONTEXT {
        dw_cert_encoding_type: DWORD,
        pb_cert_encoded: *const u8,
        cb_cert_encoded: DWORD,
        p_cert_info: *mut c_void,
        h_cert_store: HCERTSTORE,
    }

    const CRYPTCAT_OPEN_CREATENEW: DWORD = 0x0000_0001;
    const CRYPTCAT_VERSION_1: DWORD = 0x0000_0100;
    const CRYPTCAT_ATTR_AUTHENTICATED: DWORD = 0x1000_0000;
    const CRYPTCAT_ATTR_NAMEASCII: DWORD = 0x0000_0001;
    const CRYPTCAT_ATTR_DATAASCII: DWORD = 0x0001_0000;
    const CRYPTCAT_ATTR_FLAGS: DWORD =
        CRYPTCAT_ATTR_AUTHENTICATED | CRYPTCAT_ATTR_NAMEASCII | CRYPTCAT_ATTR_DATAASCII;

    const SIGNER_SUBJECT_FILE: DWORD = 1;
    const SIGNER_CERT_STORE: DWORD = 2;
    const SIGNER_CERT_POLICY_CHAIN: DWORD = 2;
    const SIGNER_NO_ATTR: DWORD = 0;
    const CALG_SHA_256: DWORD = 0x0000_800C;

    const GENERIC_READ: DWORD = 0x8000_0000;
    const FILE_SHARE_READ: DWORD = 0x0000_0001;
    const OPEN_EXISTING: DWORD = 3;
    const FILE_ATTRIBUTE_NORMAL: DWORD = 0x0000_0080;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SP_DEVINFO_DATA {
        cb_size: DWORD,
        class_guid: GUID,
        dev_inst: DWORD,
        reserved: usize,
    }

    #[repr(C)]
    struct SP_CLASSINSTALL_HEADER {
        cb_size: DWORD,
        install_function: DWORD,
    }

    #[repr(C)]
    struct SP_PROPCHANGE_PARAMS {
        header: SP_CLASSINSTALL_HEADER,
        state_change: DWORD,
        scope: DWORD,
        hw_profile: DWORD,
    }

    #[repr(C)]
    struct SHELLEXECUTEINFOW {
        cb_size: DWORD,
        f_mask: DWORD,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: DWORD,
        h_icon_or_monitor: *mut c_void,
        h_process: HANDLE,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SYSTEMTIME {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CRYPTOAPI_BLOB {
        cb_data: DWORD,
        pb_data: *mut u8,
    }

    #[repr(C)]
    struct CRYPT_ALGORITHM_IDENTIFIER {
        psz_obj_id: *const u8,
        parameters: CRYPTOAPI_BLOB,
    }

    #[repr(C)]
    struct CRYPT_KEY_PROV_INFO {
        pwsz_container_name: *const u16,
        pwsz_prov_name: *const u16,
        dw_prov_type: DWORD,
        dw_flags: DWORD,
        c_prov_param: DWORD,
        rg_prov_param: *mut c_void,
        dw_key_spec: DWORD,
    }

    #[repr(C)]
    struct CERT_ENHKEY_USAGE {
        c_usage_identifier: DWORD,
        rgpsz_usage_identifier: *mut *const u8,
    }

    #[repr(C)]
    struct CERT_EXTENSION {
        psz_obj_id: *const u8,
        f_critical: BOOL,
        value: CRYPTOAPI_BLOB,
    }

    #[repr(C)]
    struct CERT_EXTENSIONS {
        c_extension: DWORD,
        rg_extension: *mut CERT_EXTENSION,
    }

    #[repr(C)]
    struct SIP_SUBJECTINFO {
        cb_size: DWORD,
        pg_subject_type: *mut GUID,
        h_file: HANDLE,
        pws_file_name: *const u16,
        pws_display_name: *const u16,
        dw_reserved1: DWORD,
        dw_int_version: DWORD,
        h_prov: HCRYPTPROV,
        digest_algorithm: CRYPT_ALGORITHM_IDENTIFIER,
        dw_flags: DWORD,
        dw_encoding_type: DWORD,
        dw_reserved2: DWORD,
        fdw_capi_settings: DWORD,
        fdw_security_settings: DWORD,
        dw_index: DWORD,
        dw_union_choice: DWORD,
        ps_add_info: *mut c_void,
        p_client_data: *mut c_void,
    }

    #[repr(C)]
    struct SIGNER_FILE_INFO {
        cb_size: DWORD,
        pwsz_file_name: *const u16,
        h_file: HANDLE,
    }

    #[repr(C)]
    struct SIGNER_SUBJECT_INFO {
        cb_size: DWORD,
        pdw_index: *mut DWORD,
        dw_subject_choice: DWORD,
        p_signer_file_info: *mut SIGNER_FILE_INFO,
    }

    #[repr(C)]
    struct SIGNER_CERT_STORE_INFO {
        cb_size: DWORD,
        p_signing_cert: PCCERT_CONTEXT,
        dw_cert_policy: DWORD,
        h_cert_store: HCERTSTORE,
    }

    #[repr(C)]
    struct SIGNER_CERT {
        cb_size: DWORD,
        dw_cert_choice: DWORD,
        p_cert_store_info: *mut SIGNER_CERT_STORE_INFO,
        hwnd: *mut c_void,
    }

    #[repr(C)]
    struct SIGNER_SIGNATURE_INFO {
        cb_size: DWORD,
        algid_hash: DWORD,
        dw_attr_choice: DWORD,
        p_attr_authcode: *mut c_void,
        ps_authenticated: *mut c_void,
        ps_unauthenticated: *mut c_void,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLastError() -> DWORD;
        fn GetCurrentProcess() -> HANDLE;
        fn CloseHandle(h: HANDLE) -> BOOL;
        fn WaitForSingleObject(h: HANDLE, ms: DWORD) -> DWORD;
        fn GetExitCodeProcess(h: HANDLE, code: *mut DWORD) -> BOOL;
        fn GetSystemTime(st: *mut SYSTEMTIME);
        fn CreateFileW(
            name: *const u16,
            access: DWORD,
            share: DWORD,
            sec: *mut c_void,
            disp: DWORD,
            flags: DWORD,
            tmpl: HANDLE,
        ) -> HANDLE;
        fn DeviceIoControl(
            h_device: HANDLE,
            dw_io_control_code: DWORD,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: DWORD,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: DWORD,
            lp_bytes_returned: *mut DWORD,
            lp_overlapped: *mut c_void,
        ) -> BOOL;
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(proc_h: HANDLE, access: DWORD, tok: *mut HANDLE) -> BOOL;
        fn GetTokenInformation(
            tok: HANDLE,
            class: DWORD,
            info: *mut c_void,
            len: DWORD,
            ret_len: *mut DWORD,
        ) -> BOOL;
        fn CryptAcquireContextW(
            prov: *mut HCRYPTPROV,
            container: *const u16,
            provider: *const u16,
            prov_type: DWORD,
            flags: DWORD,
        ) -> BOOL;
        fn CryptReleaseContext(prov: HCRYPTPROV, flags: DWORD) -> BOOL;
        fn CryptGenKey(
            prov: HCRYPTPROV,
            algid: DWORD,
            flags: DWORD,
            key: *mut HCRYPTKEY,
        ) -> BOOL;
        fn CryptDestroyKey(key: HCRYPTKEY) -> BOOL;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteExW(info: *mut SHELLEXECUTEINFOW) -> BOOL;
    }

    #[link(name = "setupapi")]
    unsafe extern "system" {
        fn SetupDiGetClassDevsW(
            class_guid: *const GUID,
            enumerator: *const u16,
            hwnd_parent: *mut c_void,
            flags: DWORD,
        ) -> HDEVINFO;
        fn SetupDiDestroyDeviceInfoList(set: HDEVINFO) -> BOOL;
        fn SetupDiEnumDeviceInfo(
            set: HDEVINFO,
            member_index: DWORD,
            info: *mut SP_DEVINFO_DATA,
        ) -> BOOL;
        fn SetupDiGetDeviceInstanceIdW(
            set: HDEVINFO,
            info: *mut SP_DEVINFO_DATA,
            buf: *mut u16,
            buf_chars: DWORD,
            req_chars: *mut DWORD,
        ) -> BOOL;
        fn SetupDiGetDeviceRegistryPropertyW(
            set: HDEVINFO,
            info: *mut SP_DEVINFO_DATA,
            prop: DWORD,
            reg_type: *mut DWORD,
            buf: *mut u8,
            buf_size: DWORD,
            req_size: *mut DWORD,
        ) -> BOOL;
        fn SetupDiSetClassInstallParamsW(
            set: HDEVINFO,
            info: *mut SP_DEVINFO_DATA,
            params: *const SP_CLASSINSTALL_HEADER,
            params_size: DWORD,
        ) -> BOOL;
        fn SetupDiCallClassInstaller(
            func: DWORD,
            set: HDEVINFO,
            info: *mut SP_DEVINFO_DATA,
        ) -> BOOL;
        fn SetupCopyOEMInfW(
            src_inf: *const u16,
            src_media_loc: *const u16,
            src_media_type: DWORD,
            copy_style: DWORD,
            dest_inf: *mut u16,
            dest_inf_chars: DWORD,
            req_size: *mut DWORD,
            dest_inf_file_part: *mut *mut u16,
        ) -> BOOL;
    }

    #[link(name = "cfgmgr32")]
    unsafe extern "system" {
        fn CM_Get_DevNode_Status(
            status: *mut DWORD,
            problem: *mut DWORD,
            dev_inst: DWORD,
            flags: DWORD,
        ) -> DWORD;
        fn CM_Get_Parent(
            pdn_dev_inst: *mut DWORD,
            dn_dev_inst: DWORD,
            ul_flags: DWORD,
        ) -> DWORD;
        fn CM_Get_Device_IDW(
            dn_dev_inst: DWORD,
            buffer: *mut u16,
            buffer_len: DWORD,
            ul_flags: DWORD,
        ) -> DWORD;
        fn CM_Get_Device_Interface_List_SizeW(
            pul_len: *mut DWORD,
            interface_class_guid: *const GUID,
            p_device_id: *const u16,
            ul_flags: DWORD,
        ) -> DWORD;
        fn CM_Get_Device_Interface_ListW(
            interface_class_guid: *const GUID,
            p_device_id: *const u16,
            buffer: *mut u16,
            buffer_len: DWORD,
            ul_flags: DWORD,
        ) -> DWORD;
        fn CM_Reenumerate_DevNode(dn_dev_inst: DWORD, ul_flags: DWORD) -> DWORD;
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CertStrToNameW(
            encoding: DWORD,
            x500: *const u16,
            str_type: DWORD,
            reserved: *mut c_void,
            encoded: *mut u8,
            cb_encoded: *mut DWORD,
            err_ptr: *mut *const u16,
        ) -> BOOL;
        fn CryptEncodeObjectEx(
            encoding: DWORD,
            struct_type: *const u8,
            struct_info: *const c_void,
            flags: DWORD,
            encode_para: *mut c_void,
            encoded: *mut c_void,
            cb_encoded: *mut DWORD,
        ) -> BOOL;
        fn CertCreateSelfSignCertificate(
            prov: HCRYPTPROV,
            subject_blob: *const CRYPTOAPI_BLOB,
            flags: DWORD,
            key_prov_info: *const CRYPT_KEY_PROV_INFO,
            sig_alg: *const CRYPT_ALGORITHM_IDENTIFIER,
            start_time: *const SYSTEMTIME,
            end_time: *const SYSTEMTIME,
            extensions: *const CERT_EXTENSIONS,
        ) -> PCCERT_CONTEXT;
        fn CertSetCertificateContextProperty(
            cert: PCCERT_CONTEXT,
            prop_id: DWORD,
            flags: DWORD,
            data: *const c_void,
        ) -> BOOL;
        fn CertFreeCertificateContext(cert: PCCERT_CONTEXT) -> BOOL;
        fn CertOpenStore(
            provider: *const u8,
            encoding: DWORD,
            crypt_prov: HCRYPTPROV,
            flags: DWORD,
            para: *const c_void,
        ) -> HCERTSTORE;
        fn CertCloseStore(store: HCERTSTORE, flags: DWORD) -> BOOL;
        fn CertAddCertificateContextToStore(
            store: HCERTSTORE,
            cert: PCCERT_CONTEXT,
            add_disp: DWORD,
            store_context: *mut PCCERT_CONTEXT,
        ) -> BOOL;
        fn CertAddEncodedCertificateToStore(
            store: HCERTSTORE,
            encoding: DWORD,
            cert_encoded: *const u8,
            cb_cert_encoded: DWORD,
            add_disp: DWORD,
            store_context: *mut PCCERT_CONTEXT,
        ) -> BOOL;
    }

    #[link(name = "wintrust")]
    unsafe extern "system" {
        fn CryptCATOpen(
            file_name: *const u16,
            open_flags: DWORD,
            prov: HCRYPTPROV,
            public_ver: DWORD,
            encoding: DWORD,
        ) -> HANDLE;
        fn CryptCATClose(cat: HANDLE) -> BOOL;
        fn CryptCATPersistStore(cat: HANDLE) -> BOOL;
        fn CryptCATPutCatAttrInfo(
            cat: HANDLE,
            ref_tag: *const u16,
            attr_type: DWORD,
            cb_data: DWORD,
            pb_data: *const u8,
        ) -> *mut c_void;
        fn CryptCATPutMemberInfo(
            cat: HANDLE,
            file_name: *const u16,
            ref_tag: *const u16,
            subject_type: *const GUID,
            cert_version: DWORD,
            cb_indirect_data: DWORD,
            pb_indirect_data: *const u8,
        ) -> *mut c_void;
        fn CryptCATPutAttrInfo(
            cat: HANDLE,
            member: *mut c_void,
            ref_tag: *const u16,
            attr_type: DWORD,
            cb_data: DWORD,
            pb_data: *const u8,
        ) -> *mut c_void;
        fn CryptCATAdminAcquireContext(
            cat_admin: *mut HANDLE,
            subsystem: *const GUID,
            flags: DWORD,
        ) -> BOOL;
        fn CryptCATAdminReleaseContext(cat_admin: HANDLE, flags: DWORD) -> BOOL;
        fn CryptCATAdminCalcHashFromFileHandle(
            file: HANDLE,
            cb_hash: *mut DWORD,
            pb_hash: *mut u8,
            flags: DWORD,
        ) -> BOOL;
        fn CryptSIPRetrieveSubjectGuid(
            file_name: *const u16,
            file: HANDLE,
            subject_guid: *mut GUID,
        ) -> BOOL;
        fn CryptSIPCreateIndirectData(
            subject_info: *mut SIP_SUBJECTINFO,
            cb_indirect_data: *mut DWORD,
            indirect_data: *mut u8,
        ) -> BOOL;
    }

    type FnUpdateDriverForPlugAndPlayDevicesW = unsafe extern "system" fn(
        hwnd_parent: *mut c_void,
        hwid: *const u16,
        full_inf_path: *const u16,
        install_flags: DWORD,
        reboot_required: *mut BOOL,
    ) -> BOOL;

    type FnSignerSignEx = unsafe extern "system" fn(
        dw_flags: DWORD,
        p_subject_info: *mut SIGNER_SUBJECT_INFO,
        p_signer_cert: *mut SIGNER_CERT,
        p_signature_info: *mut SIGNER_SIGNATURE_INFO,
        p_provider_info: *mut c_void,
        pwsz_http_time_stamp: *const u16,
        ps_request: *mut c_void,
        p_sip_data: *mut c_void,
        pp_signer_context: *mut *mut c_void,
    ) -> i32;

    type FnSignerFreeSignerContext = unsafe extern "system" fn(*mut c_void) -> i32;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn wide_to_string(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end]).trim().to_string()
    }

    pub(super) fn is_process_elevated_impl() -> bool {
        unsafe {
            let mut tok: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
                return false;
            }
            let mut elevated: DWORD = 0;
            let mut ret_len: DWORD = 0;
            let ok = GetTokenInformation(
                tok,
                TOKEN_ELEVATION_CLASS,
                (&mut elevated as *mut DWORD).cast::<c_void>(),
                std::mem::size_of::<DWORD>() as DWORD,
                &mut ret_len,
            );
            CloseHandle(tok);
            ok != 0 && elevated != 0
        }
    }

    fn get_dev_reg_string(set: HDEVINFO, info: &mut SP_DEVINFO_DATA, prop: DWORD) -> String {
        let mut buf = [0u16; 260];
        let mut req = 0u32;
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                info,
                prop,
                ptr::null_mut(),
                buf.as_mut_ptr().cast::<u8>(),
                (buf.len() * 2) as DWORD,
                &mut req,
            )
        };
        if ok != 0 {
            wide_to_string(&buf)
        } else {
            String::new()
        }
    }

    pub(super) fn scan_apple_composite_parents_impl() -> Vec<AppleUsbParentInfo> {
        let mut out = Vec::new();
        let enum_usb = to_wide("USB");
        let set = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                enum_usb.as_ptr(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            )
        };
        if set.is_null() || set == INVALID_HANDLE_VALUE {
            return out;
        }

        let mut idx = 0u32;
        loop {
            let mut dev_info = SP_DEVINFO_DATA {
                cb_size: std::mem::size_of::<SP_DEVINFO_DATA>() as DWORD,
                class_guid: GUID::default(),
                dev_inst: 0,
                reserved: 0,
            };
            let ok = unsafe { SetupDiEnumDeviceInfo(set, idx, &mut dev_info) };
            if ok == 0 {
                break;
            }
            idx += 1;

            let mut id_buf = [0u16; 320];
            let ok_id = unsafe {
                SetupDiGetDeviceInstanceIdW(
                    set,
                    &mut dev_info,
                    id_buf.as_mut_ptr(),
                    id_buf.len() as DWORD,
                    ptr::null_mut(),
                )
            };
            if ok_id == 0 {
                continue;
            }
            let inst_id = wide_to_string(&id_buf);
            let upper = inst_id.to_ascii_uppercase();
            if !upper.starts_with("USB\\VID_05AC&PID_") || upper.contains("&MI_") {
                continue;
            }
            let pid_hex = &upper["USB\\VID_05AC&PID_".len()..];
            if pid_hex.len() < 4 {
                continue;
            }
            let Ok(pid) = u16::from_str_radix(&pid_hex[..4], 16) else {
                continue;
            };
            if !is_apple_mobile_composite_pid(pid) {
                continue;
            }

            let serial = inst_id
                .rsplit('\\')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let service = get_dev_reg_string(set, &mut dev_info, SPDRP_SERVICE);
            let desc = get_dev_reg_string(set, &mut dev_info, SPDRP_DEVICEDESC);
            let friendly = get_dev_reg_string(set, &mut dev_info, SPDRP_FRIENDLYNAME);
            let hint_desc = if !friendly.is_empty() {
                &friendly
            } else {
                &desc
            };

            let mut dn_status = 0u32;
            let mut problem_code = 0u32;
            unsafe {
                let _ = CM_Get_DevNode_Status(&mut dn_status, &mut problem_code, dev_info.dev_inst, 0);
            }

            let is_libusb0 = service.eq_ignore_ascii_case("libusb0");
            out.push(AppleUsbParentInfo {
                pid,
                instance_id: inst_id,
                serial,
                composite_name: composite_device_name_for_pid(pid, hint_desc),
                current_service: service,
                is_libusb0,
                problem_code,
            });
        }

        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
        out
    }

    pub(super) fn scan_android_usb_devices_impl() -> Vec<AndroidUsbDeviceInfo> {
        let mut out = Vec::new();
        let enum_usb = to_wide("USB");
        let set = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                enum_usb.as_ptr(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            )
        };
        if set.is_null() || set == INVALID_HANDLE_VALUE {
            return out;
        }

        let mut idx = 0u32;
        loop {
            let mut dev_info = SP_DEVINFO_DATA {
                cb_size: std::mem::size_of::<SP_DEVINFO_DATA>() as DWORD,
                class_guid: GUID::default(),
                dev_inst: 0,
                reserved: 0,
            };
            if unsafe { SetupDiEnumDeviceInfo(set, idx, &mut dev_info) } == 0 {
                break;
            }
            idx += 1;

            let mut id_buf = [0u16; 320];
            if unsafe {
                SetupDiGetDeviceInstanceIdW(
                    set,
                    &mut dev_info,
                    id_buf.as_mut_ptr(),
                    id_buf.len() as DWORD,
                    ptr::null_mut(),
                )
            } == 0
            {
                continue;
            }
            let inst_id = wide_to_string(&id_buf);
            let upper = inst_id.to_ascii_uppercase();
            if !upper.starts_with("USB\\VID_") || upper.contains("&MI_") {
                continue;
            }
            let Some(pid_pos) = upper.find("&PID_") else {
                continue;
            };
            if upper.len() < pid_pos + 9 || "USB\\VID_".len() + 4 > pid_pos {
                continue;
            }
            let Ok(vid) = u16::from_str_radix(&upper["USB\\VID_".len()..pid_pos], 16) else {
                continue;
            };
            let Ok(pid) = u16::from_str_radix(&upper[pid_pos + 5..pid_pos + 9], 16) else {
                continue;
            };
            if vid == APPLE_VID {
                continue;
            }
            let is_aoa_mode = crate::usb_aoa::is_aoa_accessory_pid(vid, pid);
            if !is_aoa_mode && !crate::usb_aoa::is_known_android_vid(vid) {
                continue;
            }

            let service = get_dev_reg_string(set, &mut dev_info, SPDRP_SERVICE);
            let friendly = get_dev_reg_string(set, &mut dev_info, SPDRP_FRIENDLYNAME);
            let desc = if !friendly.is_empty() {
                friendly
            } else {
                get_dev_reg_string(set, &mut dev_info, SPDRP_DEVICEDESC)
            };
            let serial = inst_id
                .rsplit('\\')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();

            out.push(AndroidUsbDeviceInfo {
                vid,
                pid,
                instance_id: inst_id,
                serial,
                description: if desc.is_empty() {
                    "Android Device".to_string()
                } else {
                    desc
                },
                is_libusb0: service.eq_ignore_ascii_case("libusb0"),
                current_service: service,
                is_aoa_mode,
            });
        }

        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
        out
    }

    /// Generates the unsigned `.cat` file containing hashes for the `.inf` and all 4 `libusb-win32`
    /// binaries, stamped with `OS` and `HWID1` attributes identically to `libwdi`.
    pub(super) fn create_catalog_file(
        cat_path: &Path,
        pkg_dir: &Path,
        inf_name: &str,
        vid: u16,
        pid: u16,
    ) -> Result<()> {
        let cat_w = to_wide(&cat_path.to_string_lossy());
        let h_cat = unsafe {
            CryptCATOpen(
                cat_w.as_ptr(),
                CRYPTCAT_OPEN_CREATENEW,
                0,
                CRYPTCAT_VERSION_1,
                0,
            )
        };
        if h_cat.is_null() || h_cat == INVALID_HANDLE_VALUE {
            bail!("CryptCATOpen gagal (err={})", unsafe { GetLastError() });
        }

        struct CatGuard(HANDLE);
        impl Drop for CatGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CryptCATClose(self.0);
                }
            }
        }
        let _cat_guard = CatGuard(h_cat);

        // Catalog-wide attributes matching oem41.inf / libwdi pki.c
        let os_key = to_wide("OS");
        let os_val = to_wide("7_X86,7_X64,8_X86,8_X64,8_ARM,10_X86,10_X64,10_ARM");
        let hwid_key = to_wide("HWID1");
        let hwid_val = to_wide(&format!("usb\\vid_{vid:04x}&pid_{pid:04x}"));
        unsafe {
            let _ = CryptCATPutCatAttrInfo(
                h_cat,
                os_key.as_ptr(),
                CRYPTCAT_ATTR_FLAGS,
                (os_val.len() * 2) as DWORD,
                os_val.as_ptr().cast::<u8>(),
            );
            let _ = CryptCATPutCatAttrInfo(
                h_cat,
                hwid_key.as_ptr(),
                CRYPTCAT_ATTR_FLAGS,
                (hwid_val.len() * 2) as DWORD,
                hwid_val.as_ptr().cast::<u8>(),
            );
        }

        let mut cat_admin: HANDLE = ptr::null_mut();
        if unsafe { CryptCATAdminAcquireContext(&mut cat_admin, ptr::null(), 0) } == 0 {
            bail!("CryptCATAdminAcquireContext gagal (err={})", unsafe {
                GetLastError()
            });
        }
        struct AdminGuard(HANDLE);
        impl Drop for AdminGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CryptCATAdminReleaseContext(self.0, 0);
                }
            }
        }
        let _admin_guard = AdminGuard(cat_admin);

        let members: [(&str, PathBuf); 5] = [
            (inf_name, pkg_dir.join(inf_name)),
            ("libusb0.sys", pkg_dir.join("amd64").join("libusb0.sys")),
            ("libusb0.dll", pkg_dir.join("amd64").join("libusb0.dll")),
            ("libusbk.dll", pkg_dir.join("amd64").join("libusbk.dll")),
            ("libusb0_x86.dll", pkg_dir.join("x86").join("libusb0_x86.dll")),
        ];

        let attr_os_key = to_wide("OSAttr");
        let attr_os_val = to_wide("2:5.1,2:5.2,2:6.0,2:6.1");
        let attr_file_key = to_wide("File");

        for (base_name, full_path) in &members {
            let file_w = to_wide(&full_path.to_string_lossy());
            let h_file = unsafe {
                CreateFileW(
                    file_w.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ,
                    ptr::null_mut(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    ptr::null_mut(),
                )
            };
            if h_file.is_null() || h_file == INVALID_HANDLE_VALUE {
                bail!("Gagal membuka {} untuk hash catalog", full_path.display());
            }

            let mut hash_len: DWORD = 0;
            unsafe {
                let _ = CryptCATAdminCalcHashFromFileHandle(h_file, &mut hash_len, ptr::null_mut(), 0);
            }
            if hash_len == 0 {
                unsafe { CloseHandle(h_file) };
                bail!("CryptCATAdminCalcHashFromFileHandle ukuran 0 untuk {base_name}");
            }
            let mut hash_bytes = vec![0u8; hash_len as usize];
            let ok_hash = unsafe {
                CryptCATAdminCalcHashFromFileHandle(
                    h_file,
                    &mut hash_len,
                    hash_bytes.as_mut_ptr(),
                    0,
                )
            };
            let mut sip_guid = GUID::default();
            let ok_sip = unsafe { CryptSIPRetrieveSubjectGuid(file_w.as_ptr(), h_file, &mut sip_guid) };
            let is_flat = ok_sip == 0;
            if is_flat {
                // Flat file SIP {DE351A42-8E59-11D0-8C47-00C04FC295EE} for .inf files
                sip_guid = GUID {
                    data1: 0xDE35_1A42,
                    data2: 0x8E59,
                    data3: 0x11D0,
                    data4: [0x8C, 0x47, 0x00, 0xC0, 0x4F, 0xC2, 0x95, 0xEE],
                };
            }

            let oid_sha1 = b"1.3.14.3.2.26\0";
            let mut subj = SIP_SUBJECTINFO {
                cb_size: std::mem::size_of::<SIP_SUBJECTINFO>() as DWORD,
                pg_subject_type: &mut sip_guid,
                h_file,
                pws_file_name: file_w.as_ptr(),
                pws_display_name: file_w.as_ptr(),
                dw_reserved1: 0,
                dw_int_version: 0,
                h_prov: 0,
                digest_algorithm: CRYPT_ALGORITHM_IDENTIFIER {
                    psz_obj_id: oid_sha1.as_ptr(),
                    parameters: CRYPTOAPI_BLOB {
                        cb_data: 0,
                        pb_data: ptr::null_mut(),
                    },
                },
                dw_flags: 0x0000_0001, // SPC_INC_PE_RESOURCES_FLAG
                dw_encoding_type: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                dw_reserved2: 0,
                fdw_capi_settings: 0,
                fdw_security_settings: 0,
                dw_index: 0,
                dw_union_choice: if is_flat { 1 } else { 0 },
                ps_add_info: ptr::null_mut(),
                p_client_data: ptr::null_mut(),
            };

            let mut cb_indirect: DWORD = 0;
            let ok_sz = unsafe {
                CryptSIPCreateIndirectData(&mut subj, &mut cb_indirect, ptr::null_mut())
            };
            let mut indirect_buf = vec![0u8; cb_indirect as usize];
            let ok_ind = if ok_sz != 0 && cb_indirect > 0 {
                unsafe {
                    CryptSIPCreateIndirectData(
                        &mut subj,
                        &mut cb_indirect,
                        indirect_buf.as_mut_ptr(),
                    )
                }
            } else {
                0
            };
            unsafe { CloseHandle(h_file) };

            if ok_hash == 0 {
                bail!("Gagal menghitung hash catalog untuk {base_name}");
            }
            if ok_ind == 0 {
                bail!(
                    "CryptSIPCreateIndirectData gagal untuk {base_name} (err={})",
                    unsafe { GetLastError() }
                );
            }

            let ref_tag_str: String = hash_bytes.iter().map(|b| format!("{b:02X}")).collect();
            let ref_tag_w = to_wide(&ref_tag_str);
            let member = unsafe {
                CryptCATPutMemberInfo(
                    h_cat,
                    file_w.as_ptr(),
                    ref_tag_w.as_ptr(),
                    &sip_guid,
                    0x0000_0200,
                    cb_indirect,
                    indirect_buf.as_ptr(),
                )
            };
            if member.is_null() {
                bail!(
                    "CryptCATPutMemberInfo gagal untuk {base_name} (err={})",
                    unsafe { GetLastError() }
                );
            }

            let base_w = to_wide(base_name);
            unsafe {
                let _ = CryptCATPutAttrInfo(
                    h_cat,
                    member,
                    attr_os_key.as_ptr(),
                    CRYPTCAT_ATTR_FLAGS,
                    (attr_os_val.len() * 2) as DWORD,
                    attr_os_val.as_ptr().cast::<u8>(),
                );
                let _ = CryptCATPutAttrInfo(
                    h_cat,
                    member,
                    attr_file_key.as_ptr(),
                    CRYPTCAT_ATTR_FLAGS,
                    (base_w.len() * 2) as DWORD,
                    base_w.as_ptr().cast::<u8>(),
                );
            }
        }

        if unsafe { CryptCATPersistStore(h_cat) } == 0 {
            bail!("CryptCATPersistStore gagal (err={})", unsafe {
                GetLastError()
            });
        }
        Ok(())
    }

    /// Generates an ephemeral RSA-2048 SHA-256 Code-Signing self-signed certificate,
    /// adds it to `Root` + `TrustedPublisher` (LocalMachine in production, CurrentUser in tests),
    /// signs `cat_path` via `mssign32.dll!SignerSignEx`, and destroys the private key container.
    pub(super) fn self_sign_catalog(
        cat_path: &Path,
        subject_cn: &str,
        install_to_local_machine: bool,
    ) -> Result<()> {
        let container = format!("ScreenX_WDI_{}", uuid::Uuid::new_v4().simple());
        let container_w = to_wide(&container);
        let prov_w = to_wide("Microsoft Enhanced RSA and AES Cryptographic Provider");

        let mut prov: HCRYPTPROV = 0;
        let mut keyset_flags = CRYPT_NEWKEYSET | CRYPT_SILENT;
        if install_to_local_machine {
            keyset_flags |= CRYPT_MACHINE_KEYSET;
        }
        let mut ok_ctx = unsafe {
            CryptAcquireContextW(
                &mut prov,
                container_w.as_ptr(),
                prov_w.as_ptr(),
                PROV_RSA_AES,
                keyset_flags,
            )
        };
        let mut used_machine_keyset = install_to_local_machine;
        if ok_ctx == 0 && install_to_local_machine {
            used_machine_keyset = false;
            ok_ctx = unsafe {
                CryptAcquireContextW(
                    &mut prov,
                    container_w.as_ptr(),
                    prov_w.as_ptr(),
                    PROV_RSA_AES,
                    CRYPT_NEWKEYSET | CRYPT_SILENT,
                )
            };
        }
        if ok_ctx == 0 {
            bail!("CryptAcquireContextW gagal (err={})", unsafe {
                GetLastError()
            });
        }

        struct KeyContainerGuard {
            prov: HCRYPTPROV,
            container_w: Vec<u16>,
            prov_w: Vec<u16>,
            machine: bool,
        }
        impl Drop for KeyContainerGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CryptReleaseContext(self.prov, 0);
                    let mut tmp: HCRYPTPROV = 0;
                    let flags = CRYPT_DELETEKEYSET
                        | CRYPT_SILENT
                        | if self.machine { CRYPT_MACHINE_KEYSET } else { 0 };
                    let _ = CryptAcquireContextW(
                        &mut tmp,
                        self.container_w.as_ptr(),
                        self.prov_w.as_ptr(),
                        PROV_RSA_AES,
                        flags,
                    );
                }
            }
        }
        let _key_guard = KeyContainerGuard {
            prov,
            container_w: container_w.clone(),
            prov_w: prov_w.clone(),
            machine: used_machine_keyset,
        };

        // Generate 2048-bit RSA signature key
        let mut h_key: HCRYPTKEY = 0;
        let ok_key = unsafe {
            CryptGenKey(
                prov,
                AT_SIGNATURE,
                (2048u32 << 16) | CRYPT_EXPORTABLE,
                &mut h_key,
            )
        };
        if ok_key == 0 {
            bail!("CryptGenKey gagal (err={})", unsafe { GetLastError() });
        }
        unsafe {
            let _ = CryptDestroyKey(h_key);
        }

        // Encode subject X.500 name: CN=USB\VID_05AC&PID_XXXX (ScreenX autogenerated)
        let x500 = format!("CN=\"{subject_cn}\"");
        let x500_w = to_wide(&x500);
        let mut subj_len: DWORD = 0;
        if unsafe {
            CertStrToNameW(
                X509_ASN_ENCODING,
                x500_w.as_ptr(),
                CERT_X500_NAME_STR,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut subj_len,
                ptr::null_mut(),
            )
        } == 0
        {
            bail!("CertStrToNameW gagal (err={})", unsafe { GetLastError() });
        }
        let mut subj_buf = vec![0u8; subj_len as usize];
        if unsafe {
            CertStrToNameW(
                X509_ASN_ENCODING,
                x500_w.as_ptr(),
                CERT_X500_NAME_STR,
                ptr::null_mut(),
                subj_buf.as_mut_ptr(),
                &mut subj_len,
                ptr::null_mut(),
            )
        } == 0
        {
            bail!("CertStrToNameW(2) gagal (err={})", unsafe { GetLastError() });
        }
        let subj_blob = CRYPTOAPI_BLOB {
            cb_data: subj_len,
            pb_data: subj_buf.as_mut_ptr(),
        };

        // Encode Enhanced Key Usage: Code Signing (1.3.6.1.5.5.7.3.3)
        let oid_code_signing = b"1.3.6.1.5.5.7.3.3\0";
        let mut usage_oid_ptr: *const u8 = oid_code_signing.as_ptr();
        let eku = CERT_ENHKEY_USAGE {
            c_usage_identifier: 1,
            rgpsz_usage_identifier: &mut usage_oid_ptr,
        };
        let mut eku_encoded_len: DWORD = 0;
        if unsafe {
            CryptEncodeObjectEx(
                X509_ASN_ENCODING,
                X509_ENHANCED_KEY_USAGE,
                (&eku as *const CERT_ENHKEY_USAGE).cast::<c_void>(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut eku_encoded_len,
            )
        } == 0
        {
            bail!("CryptEncodeObjectEx(EKU) gagal (err={})", unsafe {
                GetLastError()
            });
        }
        let mut eku_buf = vec![0u8; eku_encoded_len as usize];
        if unsafe {
            CryptEncodeObjectEx(
                X509_ASN_ENCODING,
                X509_ENHANCED_KEY_USAGE,
                (&eku as *const CERT_ENHKEY_USAGE).cast::<c_void>(),
                0,
                ptr::null_mut(),
                eku_buf.as_mut_ptr().cast::<c_void>(),
                &mut eku_encoded_len,
            )
        } == 0
        {
            bail!("CryptEncodeObjectEx(EKU-2) gagal");
        }

        let oid_eku_ext = b"2.5.29.37\0";
        let mut ext = CERT_EXTENSION {
            psz_obj_id: oid_eku_ext.as_ptr(),
            f_critical: 1,
            value: CRYPTOAPI_BLOB {
                cb_data: eku_encoded_len,
                pb_data: eku_buf.as_mut_ptr(),
            },
        };
        let exts = CERT_EXTENSIONS {
            c_extension: 1,
            rg_extension: &mut ext,
        };

        let kpi = CRYPT_KEY_PROV_INFO {
            pwsz_container_name: container_w.as_ptr(),
            pwsz_prov_name: prov_w.as_ptr(),
            dw_prov_type: PROV_RSA_AES,
            dw_flags: if used_machine_keyset {
                CRYPT_MACHINE_KEYSET | CRYPT_SILENT
            } else {
                CRYPT_SILENT
            },
            c_prov_param: 0,
            rg_prov_param: ptr::null_mut(),
            dw_key_spec: AT_SIGNATURE,
        };

        let oid_sha256_rsa = b"1.2.840.113549.1.1.11\0";
        let sig_alg = CRYPT_ALGORITHM_IDENTIFIER {
            psz_obj_id: oid_sha256_rsa.as_ptr(),
            parameters: CRYPTOAPI_BLOB {
                cb_data: 0,
                pb_data: ptr::null_mut(),
            },
        };

        let mut start_st = SYSTEMTIME {
            year: 2024,
            month: 1,
            day_of_week: 0,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe { GetSystemTime(&mut start_st) };
        // Backdate start by 1 year to avoid clock-skew rejection; valid for 10 years
        start_st.year = start_st.year.saturating_sub(1).max(2020);
        let mut end_st = start_st;
        end_st.year = end_st.year.saturating_add(11);

        let cert = unsafe {
            CertCreateSelfSignCertificate(
                prov,
                &subj_blob,
                0,
                &kpi,
                &sig_alg,
                &start_st,
                &end_st,
                &exts,
            )
        };
        if cert.is_null() {
            bail!("CertCreateSelfSignCertificate gagal (err={})", unsafe {
                GetLastError()
            });
        }
        struct CertGuard(PCCERT_CONTEXT);
        impl Drop for CertGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CertFreeCertificateContext(self.0);
                }
            }
        }
        let _cert_guard = CertGuard(cert);

        // Attach friendly name & key provider info
        let friendly_w = to_wide("ScreenX USB Dock Driver (autogenerated)");
        let friendly_blob = CRYPTOAPI_BLOB {
            cb_data: (friendly_w.len() * 2) as DWORD,
            pb_data: friendly_w.as_ptr() as *mut u8,
        };
        unsafe {
            let _ = CertSetCertificateContextProperty(
                cert,
                CERT_FRIENDLY_NAME_PROP_ID,
                0,
                (&friendly_blob as *const CRYPTOAPI_BLOB).cast::<c_void>(),
            );
            let _ = CertSetCertificateContextProperty(
                cert,
                CERT_KEY_PROV_INFO_PROP_ID,
                0,
                (&kpi as *const CRYPT_KEY_PROV_INFO).cast::<c_void>(),
            );
        }

        // Extract public X.509 DER bytes (never leak private-key CERT_KEY_PROV_INFO into LocalMachine stores!).
        let cert_ctx = unsafe { &*(cert as *const CERT_CONTEXT) };
        if cert_ctx.pb_cert_encoded.is_null() || cert_ctx.cb_cert_encoded == 0 {
            bail!("CertCreateSelfSignCertificate menghasilkan DER kosong");
        }
        let der_bytes = unsafe {
            std::slice::from_raw_parts(cert_ctx.pb_cert_encoded, cert_ctx.cb_cert_encoded as usize)
        };

        // Install public certificate into LocalMachine\Root + LocalMachine\TrustedPublisher so Windows
        // trusts the signed .cat on fresh PCs (without CERT_STORE_OPEN_EXISTING_FLAG which fails with
        // 0x80070005 on uninitialized TrustedPublisher stores before iTunes/3uTools has ever run!).
        if install_to_local_machine {
            for store_name in ["Root", "TrustedPublisher"] {
                let s_w = to_wide(store_name);
                let mut store = unsafe {
                    CertOpenStore(
                        CERT_STORE_PROV_SYSTEM_W,
                        0,
                        0,
                        CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_MAXIMUM_ALLOWED_FLAG,
                        s_w.as_ptr().cast::<c_void>(),
                    )
                };
                if store.is_null() {
                    store = unsafe {
                        CertOpenStore(
                            CERT_STORE_PROV_SYSTEM_W,
                            0,
                            0,
                            CERT_SYSTEM_STORE_LOCAL_MACHINE,
                            s_w.as_ptr().cast::<c_void>(),
                        )
                    };
                }

                let mut added_ok = false;
                let mut last_err: DWORD = 0;
                if !store.is_null() {
                    let ok_add = unsafe {
                        CertAddEncodedCertificateToStore(
                            store,
                            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                            der_bytes.as_ptr(),
                            der_bytes.len() as DWORD,
                            CERT_STORE_ADD_REPLACE_EXISTING,
                            ptr::null_mut(),
                        )
                    };
                    if ok_add != 0 {
                        added_ok = true;
                    } else {
                        last_err = unsafe { GetLastError() };
                    }
                    unsafe {
                        let _ = CertCloseStore(store, 0);
                    }
                } else {
                    last_err = unsafe { GetLastError() };
                }

                // Fallback via `certutil -addstore -f` (initializes virgin registry stores cleanly)
                if !added_ok {
                    let cer_tmp = cat_path.with_extension("cer");
                    if fs::write(&cer_tmp, der_bytes).is_ok() {
                        use std::os::windows::process::CommandExt;
                        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                        let out = std::process::Command::new("certutil")
                            .args(["-addstore", "-f", store_name])
                            .arg(&cer_tmp)
                            .creation_flags(CREATE_NO_WINDOW)
                            .output();
                        let _ = fs::remove_file(&cer_tmp);
                        if let Ok(o) = out
                            && o.status.success()
                        {
                            info!(
                                "Sertifikat berhasil ditambahkan ke LocalMachine\\{store_name} via certutil"
                            );
                            added_ok = true;
                        }
                    }
                }

                if !added_ok {
                    // On locked-down campus/enterprise GPO machines where TrustedPublisher is read-only
                    // (0x80070005 / ERROR_ACCESS_DENIED), continue since LocalMachine\Root + signed .cat
                    // still lets PnP driver installation proceed.
                    if store_name == "TrustedPublisher"
                        && (last_err == 5 || last_err == 0x8007_0005)
                    {
                        warn!(
                            "LocalMachine\\TrustedPublisher dibatasi policy (err=0x{last_err:08X}); melanjutkan dengan LocalMachine\\Root"
                        );
                    } else {
                        bail!(
                            "Gagal menambahkan sertifikat ke LocalMachine\\{store_name} (err=0x{last_err:08X})"
                        );
                    }
                }
            }
        } else {
            // Test mode: verify CertAddEncodedCertificateToStore against an in-memory store
            let test_store = unsafe {
                CertOpenStore(
                    CERT_STORE_PROV_MEMORY,
                    X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                    0,
                    0,
                    ptr::null(),
                )
            };
            if !test_store.is_null() {
                let ok = unsafe {
                    CertAddEncodedCertificateToStore(
                        test_store,
                        X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                        der_bytes.as_ptr(),
                        der_bytes.len() as DWORD,
                        CERT_STORE_ADD_REPLACE_EXISTING,
                        ptr::null_mut(),
                    )
                };
                unsafe {
                    let _ = CertCloseStore(test_store, 0);
                }
                if ok == 0 {
                    bail!("CertAddEncodedCertificateToStore (test memory store) gagal");
                }
            }
        }

        // Put cert in an in-memory store for SignerSignEx
        let mem_store = unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                0,
                0,
                ptr::null(),
            )
        };
        if mem_store.is_null() {
            bail!("CertOpenStore(MEMORY) gagal");
        }
        struct StoreGuard(HCERTSTORE);
        impl Drop for StoreGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CertCloseStore(self.0, 0);
                }
            }
        }
        let _mem_guard = StoreGuard(mem_store);

        let mut store_cert: PCCERT_CONTEXT = ptr::null();
        if unsafe {
            CertAddCertificateContextToStore(
                mem_store,
                cert,
                CERT_STORE_ADD_REPLACE_EXISTING,
                &mut store_cert,
            )
        } == 0
        {
            bail!("CertAddCertificateContextToStore(mem) gagal");
        }
        let _store_cert_guard = CertGuard(store_cert);
        unsafe {
            let _ = CertSetCertificateContextProperty(
                store_cert,
                CERT_KEY_PROV_INFO_PROP_ID,
                0,
                (&kpi as *const CRYPT_KEY_PROV_INFO).cast::<c_void>(),
            );
        }

        // Load mssign32.dll!SignerSignEx dynamically
        let mssign = unsafe {
            libloading::Library::new("mssign32.dll")
                .context("Gagal memuat mssign32.dll untuk signing catalog")?
        };
        let signer_sign_ex: FnSignerSignEx = unsafe {
            *mssign
                .get(b"SignerSignEx\0")
                .context("SignerSignEx tidak ditemukan di mssign32.dll")?
        };
        let signer_free: Option<FnSignerFreeSignerContext> = unsafe {
            mssign.get(b"SignerFreeSignerContext\0").ok().map(|f| *f)
        };

        let cat_w = to_wide(&cat_path.to_string_lossy());
        let mut index: DWORD = 0;
        let mut file_info = SIGNER_FILE_INFO {
            cb_size: std::mem::size_of::<SIGNER_FILE_INFO>() as DWORD,
            pwsz_file_name: cat_w.as_ptr(),
            h_file: ptr::null_mut(),
        };
        let mut subj_info = SIGNER_SUBJECT_INFO {
            cb_size: std::mem::size_of::<SIGNER_SUBJECT_INFO>() as DWORD,
            pdw_index: &mut index,
            dw_subject_choice: SIGNER_SUBJECT_FILE,
            p_signer_file_info: &mut file_info,
        };
        let mut cert_store_info = SIGNER_CERT_STORE_INFO {
            cb_size: std::mem::size_of::<SIGNER_CERT_STORE_INFO>() as DWORD,
            p_signing_cert: store_cert,
            dw_cert_policy: SIGNER_CERT_POLICY_CHAIN,
            h_cert_store: mem_store,
        };
        let mut signer_cert = SIGNER_CERT {
            cb_size: std::mem::size_of::<SIGNER_CERT>() as DWORD,
            dw_cert_choice: SIGNER_CERT_STORE,
            p_cert_store_info: &mut cert_store_info,
            hwnd: ptr::null_mut(),
        };
        let mut sig_info = SIGNER_SIGNATURE_INFO {
            cb_size: std::mem::size_of::<SIGNER_SIGNATURE_INFO>() as DWORD,
            algid_hash: CALG_SHA_256,
            dw_attr_choice: SIGNER_NO_ATTR,
            p_attr_authcode: ptr::null_mut(),
            ps_authenticated: ptr::null_mut(),
            ps_unauthenticated: ptr::null_mut(),
        };

        let mut signer_ctx: *mut c_void = ptr::null_mut();
        let hr = unsafe {
            signer_sign_ex(
                0,
                &mut subj_info,
                &mut signer_cert,
                &mut sig_info,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut signer_ctx,
            )
        };
        if !signer_ctx.is_null() {
            if let Some(free_fn) = signer_free {
                unsafe {
                    let _ = free_fn(signer_ctx);
                }
            } else {
                unsafe {
                    let _ = LocalFree(signer_ctx);
                }
            }
        }
        if hr != 0 {
            bail!("SignerSignEx gagal dengan HRESULT=0x{:08X}", hr as u32);
        }
        Ok(())
    }

    /// Writes the 4 signed `libusb-win32` binaries + `.inf` + signed `.cat` into `pkg_dir`.
    #[cfg(test)]
    pub(super) fn prepare_driver_package(
        pkg_dir: &Path,
        pid: u16,
        device_name: &str,
        install_cert_to_machine: bool,
    ) -> Result<PathBuf> {
        prepare_driver_package_for_vid(pkg_dir, APPLE_VID, pid, device_name, install_cert_to_machine)
    }

    pub(super) fn prepare_driver_package_for_vid(
        pkg_dir: &Path,
        vid: u16,
        pid: u16,
        device_name: &str,
        install_cert_to_machine: bool,
    ) -> Result<PathBuf> {
        let amd64_dir = pkg_dir.join("amd64");
        let x86_dir = pkg_dir.join("x86");
        fs::create_dir_all(&amd64_dir)?;
        fs::create_dir_all(&x86_dir)?;

        fs::write(amd64_dir.join("libusb0.sys"), EMBED_AMD64_LIBUSB0_SYS)?;
        fs::write(amd64_dir.join("libusb0.dll"), EMBED_AMD64_LIBUSB0_DLL)?;
        fs::write(amd64_dir.join("libusbk.dll"), EMBED_AMD64_LIBUSBK_DLL)?;
        fs::write(x86_dir.join("libusb0_x86.dll"), EMBED_X86_LIBUSB0_DLL)?;

        let guid = format!("{{{}}}", uuid::Uuid::new_v4().to_string().to_uppercase());
        let inf_name = format!("{device_name}.inf");
        let cat_name = format!("{device_name}.cat");
        let inf_path = pkg_dir.join(&inf_name);
        let cat_path = pkg_dir.join(&cat_name);

        let inf_text = render_usb_libusb_inf(vid, pid, device_name, &guid);
        fs::write(&inf_path, inf_text.as_bytes())?;

        create_catalog_file(&cat_path, pkg_dir, &inf_name, vid, pid)?;
        let cn = format!("USB\\VID_{vid:04X}&PID_{pid:04X} (ScreenX autogenerated)");
        self_sign_catalog(&cat_path, &cn, install_cert_to_machine)?;

        Ok(inf_path)
    }

    /// Soft-cycles a connected USB device node (`DICS_DISABLE` -> `DICS_ENABLE`)
    /// so Windows immediately loads `libusb0.sys` without requiring a reboot.
    fn soft_cycle_usb_device(vid: u16, pid: u16) -> bool {
        let target_prefix = format!("USB\\VID_{vid:04X}&PID_{pid:04X}\\");
        let enum_usb = to_wide("USB");
        let set = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                enum_usb.as_ptr(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            )
        };
        if set.is_null() || set == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut cycled = false;
        let mut idx = 0u32;
        loop {
            let mut dev_info = SP_DEVINFO_DATA {
                cb_size: std::mem::size_of::<SP_DEVINFO_DATA>() as DWORD,
                class_guid: GUID::default(),
                dev_inst: 0,
                reserved: 0,
            };
            if unsafe { SetupDiEnumDeviceInfo(set, idx, &mut dev_info) } == 0 {
                break;
            }
            idx += 1;

            let mut id_buf = [0u16; 320];
            if unsafe {
                SetupDiGetDeviceInstanceIdW(
                    set,
                    &mut dev_info,
                    id_buf.as_mut_ptr(),
                    id_buf.len() as DWORD,
                    ptr::null_mut(),
                )
            } == 0
            {
                continue;
            }
            let upper = wide_to_string(&id_buf).to_ascii_uppercase();
            if !upper.starts_with(&target_prefix) || upper.contains("&MI_") {
                continue;
            }

            let mut apply_state = |state: DWORD| -> bool {
                let params = SP_PROPCHANGE_PARAMS {
                    header: SP_CLASSINSTALL_HEADER {
                        cb_size: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as DWORD,
                        install_function: DIF_PROPERTYCHANGE,
                    },
                    state_change: state,
                    scope: DICS_FLAG_GLOBAL,
                    hw_profile: 0,
                };
                unsafe {
                    SetupDiSetClassInstallParamsW(
                        set,
                        &mut dev_info,
                        &params.header,
                        std::mem::size_of::<SP_PROPCHANGE_PARAMS>() as DWORD,
                    ) != 0
                        && SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set, &mut dev_info) != 0
                }
            };

            let _ = apply_state(DICS_PROPCHANGE);
            std::thread::sleep(Duration::from_millis(200));
            let _ = apply_state(DICS_DISABLE);
            std::thread::sleep(Duration::from_millis(350));
            if apply_state(DICS_ENABLE) {
                cycled = true;
            }
        }

        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
        cycled
    }

    /// Performs a true software USB hub port cycle (`IOCTL_USB_HUB_CYCLE_PORT`) + synchronous
    /// parent hub re-enumeration so a freshly bound `libusb0.sys` device immediately disconnects
    /// from the legacy `usbccgp`/MTP stack and re-enumerates live with zero cable unplug/replug.
    fn try_cycle_usb_hub_port(vid: u16, pid: u16) -> bool {
        #[repr(C)]
        struct USB_CYCLE_PORT_PARAMS {
            connection_index: DWORD,
            status_returned: DWORD,
        }

        let target_prefix = format!("USB\\VID_{vid:04X}&PID_{pid:04X}\\");
        let enum_usb = to_wide("USB");
        let set = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                enum_usb.as_ptr(),
                ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            )
        };
        if set.is_null() || set == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut cycled = false;
        let mut idx = 0u32;
        loop {
            let mut dev_info = SP_DEVINFO_DATA {
                cb_size: std::mem::size_of::<SP_DEVINFO_DATA>() as DWORD,
                class_guid: GUID::default(),
                dev_inst: 0,
                reserved: 0,
            };
            if unsafe { SetupDiEnumDeviceInfo(set, idx, &mut dev_info) } == 0 {
                break;
            }
            idx += 1;

            let mut id_buf = [0u16; 320];
            if unsafe {
                SetupDiGetDeviceInstanceIdW(
                    set,
                    &mut dev_info,
                    id_buf.as_mut_ptr(),
                    id_buf.len() as DWORD,
                    ptr::null_mut(),
                )
            } == 0
            {
                continue;
            }
            let upper = wide_to_string(&id_buf).to_ascii_uppercase();
            if !upper.starts_with(&target_prefix) || upper.contains("&MI_") {
                continue;
            }

            let mut port_num: DWORD = 0;
            let mut reg_type: DWORD = 0;
            let mut req: DWORD = 0;
            let got_port = unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    set,
                    &mut dev_info,
                    SPDRP_ADDRESS,
                    &mut reg_type,
                    (&mut port_num as *mut DWORD).cast::<u8>(),
                    std::mem::size_of::<DWORD>() as DWORD,
                    &mut req,
                )
            } != 0
                && port_num > 0;

            let mut parent_inst: DWORD = 0;
            if unsafe { CM_Get_Parent(&mut parent_inst, dev_info.dev_inst, 0) } != 0
                || parent_inst == 0
            {
                continue;
            }

            if got_port {
                let mut parent_id_buf = [0u16; 320];
                if unsafe {
                    CM_Get_Device_IDW(
                        parent_inst,
                        parent_id_buf.as_mut_ptr(),
                        parent_id_buf.len() as DWORD,
                        0,
                    )
                } == 0
                {
                    let mut list_len: DWORD = 0;
                    if unsafe {
                        CM_Get_Device_Interface_List_SizeW(
                            &mut list_len,
                            &GUID_DEVINTERFACE_USB_HUB,
                            parent_id_buf.as_ptr(),
                            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
                        )
                    } == 0
                        && list_len > 1
                    {
                        let mut iface_buf = vec![0u16; list_len as usize];
                        if unsafe {
                            CM_Get_Device_Interface_ListW(
                                &GUID_DEVINTERFACE_USB_HUB,
                                parent_id_buf.as_ptr(),
                                iface_buf.as_mut_ptr(),
                                list_len,
                                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
                            )
                        } == 0
                            && iface_buf[0] != 0
                        {
                            let hub_path = wide_to_string(&iface_buf);
                            let hub_w = to_wide(&hub_path);
                            let h_hub = unsafe {
                                CreateFileW(
                                    hub_w.as_ptr(),
                                    GENERIC_READ | GENERIC_WRITE,
                                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                                    ptr::null_mut(),
                                    OPEN_EXISTING,
                                    0,
                                    ptr::null_mut(),
                                )
                            };
                            if !h_hub.is_null() && h_hub != INVALID_HANDLE_VALUE {
                                let mut params = USB_CYCLE_PORT_PARAMS {
                                    connection_index: port_num,
                                    status_returned: 0,
                                };
                                let mut returned: DWORD = 0;
                                let ok_ioctl = unsafe {
                                    DeviceIoControl(
                                        h_hub,
                                        IOCTL_USB_HUB_CYCLE_PORT,
                                        (&mut params as *mut USB_CYCLE_PORT_PARAMS)
                                            .cast::<c_void>(),
                                        std::mem::size_of::<USB_CYCLE_PORT_PARAMS>() as DWORD,
                                        (&mut params as *mut USB_CYCLE_PORT_PARAMS)
                                            .cast::<c_void>(),
                                        std::mem::size_of::<USB_CYCLE_PORT_PARAMS>() as DWORD,
                                        &mut returned,
                                        ptr::null_mut(),
                                    )
                                };
                                unsafe {
                                    let _ = CloseHandle(h_hub);
                                }
                                if ok_ioctl != 0 {
                                    info!(
                                        "USB hub port cycle berhasil (hub={hub_path}, port={port_num}, PID=0x{pid:04X})"
                                    );
                                    cycled = true;
                                } else {
                                    warn!(
                                        "IOCTL_USB_HUB_CYCLE_PORT gagal (port={port_num}, err={})",
                                        unsafe { GetLastError() }
                                    );
                                }
                            }
                        }
                    }
                }
            }

            let _ = unsafe { CM_Reenumerate_DevNode(parent_inst, CM_REENUMERATE_SYNCHRONOUS) };
        }

        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(set);
        }
        cycled
    }

    pub(super) fn install_driver_direct_impl(pid: u16, device_name: &str) -> Result<()> {
        install_driver_direct_for_vid_impl(APPLE_VID, pid, device_name)
    }

    pub(super) fn install_driver_direct_for_vid_impl(
        vid: u16,
        pid: u16,
        device_name: &str,
    ) -> Result<()> {
        info!("Memulai instalasi otomatis driver USB libusb-win32: {device_name} (VID_{vid:04X}&PID_{pid:04X})");

        // Ensure libusb0.dll is also present in System32 for immediate zero-restart loading
        let sys_dll = Path::new(r"C:\Windows\System32\libusb0.dll");
        if !sys_dll.exists() {
            let _ = fs::write(sys_dll, EMBED_AMD64_LIBUSB0_DLL);
        }

        // 2. Live PnP swap via newdev.dll!UpdateDriverForPlugAndPlayDevicesW (zero reboot!)
        let newdev = unsafe {
            libloading::Library::new("newdev.dll")
                .context("Gagal memuat newdev.dll untuk instalasi driver USB")?
        };
        let update_driver: FnUpdateDriverForPlugAndPlayDevicesW = unsafe {
            *newdev
                .get(b"UpdateDriverForPlugAndPlayDevicesW\0")
                .context("UpdateDriverForPlugAndPlayDevicesW tidak ditemukan")?
        };

        let hwid_str = format!("USB\\VID_{vid:04X}&PID_{pid:04X}");
        let hwid_w = to_wide(&hwid_str);
        let mut reboot_req: BOOL = 0;

        let try_update = |path: &Path, reboot_out: &mut BOOL| -> std::result::Result<(), DWORD> {
            let inf_w = to_wide(&path.to_string_lossy());
            let ok = unsafe {
                update_driver(
                    ptr::null_mut(),
                    hwid_w.as_ptr(),
                    inf_w.as_ptr(),
                    INSTALLFLAG_FORCE,
                    reboot_out,
                )
            };
            if ok != 0 {
                Ok(())
            } else {
                Err(unsafe { GetLastError() })
            }
        };

        // 1. Reuse existing valid libusb-win32 oemXX.inf if already in C:\Windows\INF;
        //    if absent or rejected, build & self-sign a fresh package identical to oem41.inf / oem43.inf.
        let mut installed = false;
        if let Some(existing) = find_existing_libusb0_oem_inf_for_vid(vid, pid) {
            info!(
                "Mencoba paket driver libusb-win32 yang sudah ada: {}",
                existing.display()
            );
            match try_update(&existing, &mut reboot_req) {
                Ok(()) => installed = true,
                Err(e) => warn!(
                    "INF lama {} ditolak (err=0x{e:08X}), membuat paket baru...",
                    existing.display()
                ),
            }
        }

        if !installed {
            let pkg_dir = driver_package_dir_for_vid(vid, pid);
            let generated = prepare_driver_package_for_vid(&pkg_dir, vid, pid, device_name, true)?;
            let inf_w = to_wide(&generated.to_string_lossy());
            let dir_w = to_wide(&pkg_dir.to_string_lossy());
            let mut dest_buf = [0u16; 320];
            let ok_copy = unsafe {
                SetupCopyOEMInfW(
                    inf_w.as_ptr(),
                    dir_w.as_ptr(),
                    SPOST_PATH,
                    0,
                    dest_buf.as_mut_ptr(),
                    dest_buf.len() as DWORD,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            let staged_inf = if ok_copy == 0 {
                let err = unsafe { GetLastError() };
                warn!("SetupCopyOEMInfW warning (err={err}), melanjutkan dengan INF lokal");
                generated
            } else {
                let oem_inf = PathBuf::from(wide_to_string(&dest_buf));
                info!("Driver staged ke DriverStore: {}", oem_inf.display());
                oem_inf
            };
            try_update(&staged_inf, &mut reboot_req).map_err(|err| {
                anyhow!(
                    "UpdateDriverForPlugAndPlayDevicesW gagal untuk {hwid_str} (Win32 err=0x{err:08X})"
                )
            })?;
        }

        info!(
            "UpdateDriverForPlugAndPlayDevicesW berhasil untuk {hwid_str} (reboot_req={reboot_req})"
        );

        // 3. Re-enumerate the USB device live so ZERO cable unplug/replug & ZERO Windows restart is needed!
        let check_ready = || -> bool {
            if vid == APPLE_VID {
                scan_apple_composite_parents_impl()
                    .iter()
                    .any(|d| d.pid == pid && d.is_libusb0 && d.problem_code == 0)
            } else {
                scan_android_usb_devices_impl()
                    .iter()
                    .any(|d| d.vid == vid && d.pid == pid && d.is_libusb0)
            }
        };

        if reboot_req != 0 || !check_ready() {
            info!("Melakukan re-enumerasi USB live agar driver libusb0 aktif tanpa restart Windows...");
            let _ = soft_cycle_usb_device(vid, pid);
            let settle = Instant::now();
            while settle.elapsed() < Duration::from_millis(1200) {
                if check_ready() {
                    info!("Driver {device_name} (libusb0) aktif 100% tanpa restart!");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            info!("Menjalankan software USB hub port cycle (IOCTL_USB_HUB_CYCLE_PORT) untuk {vid:04X}:{pid:04X}...");
            let _ = try_cycle_usb_hub_port(vid, pid);
        }

        let wait_start = Instant::now();
        let mut retried_cycle = false;
        while wait_start.elapsed() < Duration::from_secs(10) {
            if check_ready() {
                std::thread::sleep(Duration::from_millis(300));
                info!("Driver {device_name} (libusb0) aktif 100% tanpa restart/cabut-colok!");
                return Ok(());
            }
            if !retried_cycle && wait_start.elapsed() >= Duration::from_secs(4) {
                retried_cycle = true;
                let _ = soft_cycle_usb_device(vid, pid);
                let _ = try_cycle_usb_hub_port(vid, pid);
            }
            std::thread::sleep(Duration::from_millis(250));
        }

        if !check_ready() {
            warn!("Driver {device_name} ({vid:04X}:{pid:04X}) terpasang di registry tetapi DevNode belum siap sepenuhnya");
        }
        Ok(())
    }

    pub(super) fn run_elevated_driver_helper_impl(pid: u16, device_name: &str) -> Result<()> {
        run_elevated_driver_helper_for_vid_impl(APPLE_VID, pid, device_name, false)
    }

    pub(super) fn run_elevated_driver_helper_for_vid_impl(
        vid: u16,
        pid: u16,
        device_name: &str,
        is_android: bool,
    ) -> Result<()> {
        let exe = std::env::current_exe().context("Gagal mendapatkan lokasi screenx.exe")?;
        let log_path = std::env::temp_dir().join(format!(
            "screenx_drv_{:04x}_{:04x}_{}.log",
            vid,
            pid,
            uuid::Uuid::new_v4().simple()
        ));
        let params = if is_android {
            format!(
                "--install-android-driver {vid:04X} {pid:04X} \"{device_name}\" --log \"{}\"",
                log_path.display()
            )
        } else {
            format!(
                "--install-dock-driver {pid:04X} \"{device_name}\" --log \"{}\"",
                log_path.display()
            )
        };

        let verb_w = to_wide("runas");
        let exe_w = to_wide(&exe.to_string_lossy());
        let params_w = to_wide(&params);

        let mut sei = SHELLEXECUTEINFOW {
            cb_size: std::mem::size_of::<SHELLEXECUTEINFOW>() as DWORD,
            f_mask: SEE_MASK_NOCLOSEPROCESS,
            hwnd: ptr::null_mut(),
            lp_verb: verb_w.as_ptr(),
            lp_file: exe_w.as_ptr(),
            lp_parameters: params_w.as_ptr(),
            lp_directory: ptr::null(),
            n_show: SW_HIDE,
            h_inst_app: ptr::null_mut(),
            lp_id_list: ptr::null_mut(),
            lp_class: ptr::null(),
            hkey_class: ptr::null_mut(),
            dw_hot_key: 0,
            h_icon_or_monitor: ptr::null_mut(),
            h_process: ptr::null_mut(),
        };

        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == 1223 {
                bail!("Izin Administrator (UAC) dibatalkan — klik 'Instal Driver USB' untuk mencoba lagi");
            }
            bail!("Gagal meminta izin Administrator untuk instalasi driver USB (err={err})");
        }

        let mut exit_code: DWORD = 1;
        if !sei.h_process.is_null() {
            unsafe {
                let _ = WaitForSingleObject(sei.h_process, INFINITE);
                let _ = GetExitCodeProcess(sei.h_process, &mut exit_code);
                let _ = CloseHandle(sei.h_process);
            }
        }

        let log_txt = fs::read_to_string(&log_path).unwrap_or_default();
        let _ = fs::remove_file(&log_path);

        if exit_code == 0 {
            Ok(())
        } else {
            let detail = log_txt.trim();
            if detail.is_empty() {
                bail!("Instalasi driver USB gagal (kode keluar {exit_code})");
            } else {
                bail!("{detail}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pid_classification_and_inf_template() {
        assert!(is_apple_mobile_composite_pid(0x12A8)); // iPhone
        assert!(is_apple_mobile_composite_pid(0x12AB)); // iPad
        assert!(!is_apple_mobile_composite_pid(0x1881)); // Apple KIS
        assert!(!is_apple_mobile_composite_pid(0x1281)); // Recovery Mode

        assert_eq!(
            composite_device_name_for_pid(0x12A8, "Apple Mobile Device USB Composite Device"),
            "iPhone (Composite Parent)"
        );
        assert_eq!(
            composite_device_name_for_pid(0x12AB, "Apple Mobile Device USB Composite Device"),
            "iPad (Composite Parent)"
        );
        assert_eq!(
            composite_device_name_for_pid(0x12A9, "Apple iPad"),
            "iPad (Composite Parent)"
        );

        let inf = render_composite_parent_inf(
            0x12AB,
            "iPad (Composite Parent)",
            "{27A75979-8D22-4DEE-95E3-8CC245D7E7C1}",
        );
        assert!(inf.contains("DeviceName = \"iPad (Composite Parent)\""));
        assert!(inf.contains("DeviceID   = \"VID_05AC&PID_12AB\""));
        assert!(inf.contains("Class       = \"libusb-win32 devices\""));
        assert!(inf.contains("ClassGuid   = {EB781AAF-9C70-4523-A5DF-642A87ECA567}"));
        assert!(inf.contains("Provider    = \"libusb-win32\""));
        assert!(inf.contains("DriverVer   = 04/28/2019, 1.2.6.0"));
        assert!(inf.contains("CatalogFile = iPad (Composite Parent).cat"));
        assert!(inf.contains("HKR,,LowerFilters"));
        assert!(inf.contains("HKR,,UpperFilters"));
        assert!(inf.contains("AddService = libusb0, 0x00000002, libusb_add_service"));
        assert!(inf.contains("ServiceBinary = %12%\\libusb0.sys"));
    }

    #[cfg(windows)]
    #[test]
    fn test_catalog_generation_self_signing_and_setupapi_scan() {
        // 1. SetupAPI scan runs cleanly without panicking
        let parents = scan_apple_composite_parents();
        for p in &parents {
            println!("SetupAPI Apple Parent: {p:?}");
        }

        // 2. Verify full end-to-end driver package generation + CryptCAT catalog creation
        //    + RSA-2048 SHA-256 self-signing via mssign32!SignerSignEx in a temp folder!
        let tmp = std::env::temp_dir().join(format!(
            "screenx_wdi_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let inf_path =
            win_impl::prepare_driver_package(&tmp, 0x12AB, "iPad (Composite Parent)", false)
                .expect("prepare_driver_package (INF + CAT + SignerSignEx) must succeed");
        let cat_path = tmp.join("iPad (Composite Parent).cat");
        assert!(inf_path.exists());
        assert!(cat_path.exists());
        let cat_bytes = fs::read(&cat_path).unwrap();
        assert!(
            cat_bytes.len() > 1500,
            "Signed .cat must contain member hashes + Authenticode PKCS#7 signature (got {} B)",
            cat_bytes.len()
        );
        // Verify PKCS#7 ASN.1 SEQUENCE tag (0x30) at byte 0
        assert_eq!(cat_bytes[0], 0x30);

        let _ = fs::remove_dir_all(&tmp);
    }
}
