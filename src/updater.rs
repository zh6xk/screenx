//! Lightweight zero-dependency GitHub Releases launcher-style self-updater powered by
//! Windows `winhttp.dll` (HTTPS) and streaming `sha2::Sha256` verification.
//! Loads `winhttp.dll` dynamically on demand so idle RAM and binary size stay minimal.

use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_RELEASES_PATH: &str = "/repos/zh6xk/screenx/releases?per_page=15";
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_INSTALLER_BYTES: u64 = 120 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 4 * 1024;
const UPDATE_FILE_PREFIX: &str = "ScreenX-Update-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub release_url: String,
    pub download_url: String,
    pub sha256_url: Option<String>,
    pub asset_size: Option<u64>,
}

impl ReleaseInfo {
    pub fn is_direct_installer(&self) -> bool {
        self.download_url.to_ascii_lowercase().ends_with(".exe")
            && parse_https_url(&self.download_url).is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { latest_version: String },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpdateInstallState {
    #[default]
    Idle,
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    Verifying {
        version: String,
    },
    Installing {
        version: String,
    },
}

impl UpdateInstallState {
    pub fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

#[derive(Debug, Clone)]
pub enum UpdateInstallMsg {
    Progress { downloaded: u64, total: u64 },
    Verifying,
    ReadyToInstall {
        installer_path: PathBuf,
        version: String,
    },
    Failed(String),
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Deserialize)]
struct GhLatestRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

/// Parses `"v0.0.8"`, `"0.0.8"`, or `"0.0.8-rc.1"` into `(major, minor, patch)`.
pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some((major, minor, patch))
}

/// Returns `true` strictly when `candidate` has a higher `(major, minor, patch)` than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Parses an HTTPS GitHub URL into `(host, path_and_query)`. Rejects HTTP and non-GitHub hosts.
fn parse_https_url(raw: &str) -> Option<(String, String)> {
    let rest = raw.trim().strip_prefix("https://")?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let host = host_port.split(':').next()?.trim().to_ascii_lowercase();
    let allowed_host = host == "github.com"
        || host.ends_with(".github.com")
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com");
    if !allowed_host || host.is_empty() {
        return None;
    }
    Some((host, path.to_string()))
}

/// Extracts a 64-character lowercase SHA-256 hex digest from a `.sha256` file payload.
pub fn parse_sha256_checksum(raw: &str) -> Option<String> {
    let first = raw
        .trim()
        .trim_start_matches('\u{feff}')
        .split_whitespace()
        .next()?;
    if first.len() == 64 && first.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(first.to_ascii_lowercase())
    } else {
        None
    }
}

/// Returns `true` only for Windows PC installer assets matching `ScreenX-Setup-*-x64.exe`.
fn is_pc_setup_asset(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low.starts_with("screenx-setup-") && low.ends_with("-x64.exe")
}

fn extract_pc_release(rel: GhLatestRelease) -> Option<((u32, u32, u32), ReleaseInfo)> {
    if rel.draft || rel.prerelease {
        return None;
    }

    let tag_low = rel.tag_name.trim().to_ascii_lowercase();
    if tag_low.starts_with("android") {
        return None;
    }

    let semver = parse_semver(&rel.tag_name)?;
    let asset = rel.assets.iter().find(|a| is_pc_setup_asset(&a.name))?;

    let sha_name = format!("{}.sha256", asset.name.to_ascii_lowercase());
    let sha_url = rel
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase() == sha_name)
        .or_else(|| {
            rel.assets.iter().find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.starts_with("screenx-setup-") && n.ends_with("-x64.exe.sha256")
            })
        })
        .map(|a| a.browser_download_url.clone());

    let clean_ver = rel
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();

    Some((
        semver,
        ReleaseInfo {
            version: clean_ver,
            tag_name: rel.tag_name,
            release_url: rel.html_url,
            download_url: asset.browser_download_url.clone(),
            sha256_url: sha_url,
            asset_size: asset.size,
        },
    ))
}

fn parse_release_response(
    current_version: &str,
    json_body: &str,
) -> Result<UpdateCheckOutcome, String> {
    let releases: Vec<GhLatestRelease> = serde_json::from_str(json_body)
        .map_err(|e| format!("Invalid GitHub release payload: {e}"))?;

    let latest_pc = releases
        .into_iter()
        .filter_map(extract_pc_release)
        .max_by_key(|(ver, _)| *ver);

    let Some((_, info)) = latest_pc else {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_version: current_version
                .trim()
                .trim_start_matches(['v', 'V'])
                .to_string(),
        });
    };

    if !is_newer_version(current_version, &info.tag_name) {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_version: info.version,
        });
    }

    Ok(UpdateCheckOutcome::UpdateAvailable(info))
}

/// Queries GitHub Releases over HTTPS using Windows WinHTTP (`winhttp.dll`) with a short timeout.
pub fn check_latest_release(current_version: &str) -> Result<UpdateCheckOutcome, String> {
    let mut out = Vec::with_capacity(8192);
    winhttp_https_get(
        GITHUB_API_HOST,
        GITHUB_RELEASES_PATH,
        current_version,
        Some("Accept: application/vnd.github+json\r\n"),
        6000,
        MAX_RESPONSE_BYTES as u64,
        |_total| {},
        |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    let body = String::from_utf8(out).map_err(|e| format!("UTF-8 decode error: {e}"))?;
    parse_release_response(current_version, &body)
}

/// Builds silent in-place Inno Setup arguments with auto-relaunch (`RELAUNCH=1`).
/// Avoids passing `/DIR=` when running a local `target\release` or `target\debug` dev binary.
pub fn build_silent_installer_args(current_exe: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "/VERYSILENT".to_string(),
        "/SUPPRESSMSGBOXES".to_string(),
        "/NORESTART".to_string(),
        "/SP-".to_string(),
        "/CLOSEAPPLICATIONS".to_string(),
        "/FORCECLOSEAPPLICATIONS".to_string(),
        "/RELAUNCH=1".to_string(),
    ];
    if let Some(dir) = current_exe.and_then(|p| p.parent()) {
        let s = dir.to_string_lossy();
        let low = s.to_ascii_lowercase();
        if !low.contains("\\target\\") && !low.ends_with("\\target") {
            args.push(format!("/DIR={s}"));
        }
    }
    args
}

/// Removes temporary `%TEMP%\ScreenX-Update-*.exe` and `.part` files left after self-update.
pub fn cleanup_stale_update_files() {
    let tmp = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(&tmp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(UPDATE_FILE_PREFIX) && (s.ends_with(".exe") || s.ends_with(".part")) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Downloads the release installer directly to `%TEMP%`, verifies SHA-256 (when available),
/// and reports progress over `tx` for a seamless launcher-style in-app update experience.
pub fn download_and_verify_update(
    rel: &ReleaseInfo,
    tx: &Sender<UpdateInstallMsg>,
    wake: impl Fn(),
) {
    let res = download_and_verify_inner(rel, tx, &wake);
    match res {
        Ok(installer_path) => {
            let _ = tx.send(UpdateInstallMsg::ReadyToInstall {
                installer_path,
                version: rel.version.clone(),
            });
        }
        Err(err) => {
            let _ = tx.send(UpdateInstallMsg::Failed(err));
        }
    }
    wake();
}

fn download_and_verify_inner(
    rel: &ReleaseInfo,
    tx: &Sender<UpdateInstallMsg>,
    wake: &impl Fn(),
) -> Result<PathBuf, String> {
    let (host, path) = parse_https_url(&rel.download_url)
        .ok_or_else(|| "Unsupported update URL (must be HTTPS GitHub Release)".to_string())?;

    let safe_ver: String = rel
        .version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    let ver_tag = if safe_ver.is_empty() {
        "latest"
    } else {
        &safe_ver
    };

    let tmp_dir = std::env::temp_dir();
    let final_path = tmp_dir.join(format!("{UPDATE_FILE_PREFIX}{ver_tag}.exe"));
    let part_path = tmp_dir.join(format!("{UPDATE_FILE_PREFIX}{ver_tag}.exe.part"));
    let _ = fs::remove_file(&part_path);
    let _ = fs::remove_file(&final_path);

    let mut file =
        File::create(&part_path).map_err(|e| format!("Failed creating temp file: {e}"))?;
    let mut hasher = Sha256::new();
    let total_expected = std::cell::Cell::new(rel.asset_size.unwrap_or(0));
    let mut downloaded: u64 = 0;
    let mut last_ui_push = Instant::now() - Duration::from_secs(1);

    let dl_res = winhttp_https_get(
        &host,
        &path,
        env!("CARGO_PKG_VERSION"),
        Some("Accept: application/octet-stream\r\n"),
        60_000,
        MAX_INSTALLER_BYTES,
        |content_len| {
            if content_len > 0 {
                total_expected.set(content_len);
            }
            let _ = tx.send(UpdateInstallMsg::Progress {
                downloaded: 0,
                total: total_expected.get(),
            });
            wake();
        },
        |chunk| {
            file.write_all(chunk)
                .map_err(|e| format!("Disk write error: {e}"))?;
            hasher.update(chunk);
            downloaded += chunk.len() as u64;
            let tot = total_expected.get();
            if last_ui_push.elapsed() >= Duration::from_millis(80)
                || (tot > 0 && downloaded >= tot)
            {
                last_ui_push = Instant::now();
                let _ = tx.send(UpdateInstallMsg::Progress {
                    downloaded,
                    total: tot,
                });
                wake();
            }
            Ok(())
        },
    );

    if let Err(err) = dl_res {
        drop(file);
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    file.flush()
        .map_err(|e| format!("Failed flushing installer file: {e}"))?;
    drop(file);

    if downloaded < 1024 * 1024 {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded update file is unexpectedly small".to_string());
    }

    let _ = tx.send(UpdateInstallMsg::Verifying);
    wake();

    let actual_sha = format!("{:x}", hasher.finalize());
    let Some(sha_url) = &rel.sha256_url else {
        let _ = fs::remove_file(&part_path);
        return Err("Missing SHA-256 checksum asset for release".to_string());
    };
    let (shost, spath) =
        parse_https_url(sha_url).ok_or_else(|| "Invalid SHA-256 asset URL".to_string())?;
    let mut sha_bytes = Vec::with_capacity(256);
    winhttp_https_get(
        &shost,
        &spath,
        env!("CARGO_PKG_VERSION"),
        Some("Accept: text/plain\r\n"),
        10_000,
        MAX_CHECKSUM_BYTES as u64,
        |_t| {},
        |chunk| {
            sha_bytes.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    let sha_txt = String::from_utf8_lossy(&sha_bytes);
    let expected_sha = parse_sha256_checksum(&sha_txt)
        .ok_or_else(|| "Invalid SHA-256 checksum file format".to_string())?;
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&part_path);
        return Err("SHA-256 checksum mismatch (download corrupted)".to_string());
    }

    fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("Failed finalizing update file: {e}")
    })?;
    Ok(final_path)
}

/// Formats installer CLI arguments for `ShellExecuteW`, quoting `/DIR=...` or any argument
/// containing spaces (e.g. `C:\Program Files\ScreenX`).
fn format_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.contains(' ') || a.contains('\t') {
                if let Some(dir) = a.strip_prefix("/DIR=") {
                    format!("/DIR=\"{dir}\"")
                } else {
                    format!("\"{a}\"")
                }
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Launches the verified silent Inno Setup installer detached so it survives ScreenX closing
/// and automatically relaunches the updated ScreenX binary when finished.
/// Falls back to UAC elevation (`ShellExecuteW("runas")`) when the installer requires admin
/// (`ERROR_ELEVATION_REQUIRED` / os error 740).
pub fn launch_silent_installer(installer_path: &Path) -> Result<(), String> {
    if !installer_path.exists() {
        return Err("Update installer file missing".to_string());
    }
    let current_exe = std::env::current_exe().ok();
    let args = build_silent_installer_args(current_exe.as_deref());
    let mut cmd = std::process::Command::new(installer_path);
    cmd.args(&args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    match cmd.spawn() {
        Ok(_) => Ok(()),
        #[cfg(windows)]
        Err(e) if e.raw_os_error() == Some(740) => {
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
            use windows::core::PCWSTR;
            let verb: Vec<u16> = "runas\0".encode_utf16().collect();
            let file: Vec<u16> = installer_path
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let params_str = format_shell_args(&args);
            let params: Vec<u16> = params_str
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let rc = unsafe {
                ShellExecuteW(
                    None,
                    PCWSTR(verb.as_ptr()),
                    PCWSTR(file.as_ptr()),
                    PCWSTR(params.as_ptr()),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if (rc.0 as isize) <= 32 {
                return Err(format!(
                    "Failed launching elevated updater (ShellExecute code {})",
                    rc.0 as isize
                ));
            }
            Ok(())
        }
        Err(e) => Err(format!("Failed launching updater: {e}")),
    }
}

/// Opens an HTTPS release or installer download URL in the user's default browser.
pub fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return;
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::PCWSTR;
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = trimmed.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn winhttp_https_get(
    host: &str,
    path: &str,
    current_version: &str,
    extra_header: Option<&str>,
    recv_timeout_ms: i32,
    max_bytes: u64,
    mut on_content_length: impl FnMut(u64),
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    type HInternet = *mut c_void;

    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const INTERNET_DEFAULT_HTTPS_PORT: u16 = 443;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
    const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
    const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP: u32 = 1;

    type FnWinHttpOpen = unsafe extern "system" fn(
        *const u16,
        u32,
        *const u16,
        *const u16,
        u32,
    ) -> HInternet;
    type FnWinHttpSetTimeouts =
        unsafe extern "system" fn(HInternet, i32, i32, i32, i32) -> i32;
    type FnWinHttpSetOption =
        unsafe extern "system" fn(HInternet, u32, *mut c_void, u32) -> i32;
    type FnWinHttpConnect =
        unsafe extern "system" fn(HInternet, *const u16, u16, u32) -> HInternet;
    type FnWinHttpOpenRequest = unsafe extern "system" fn(
        HInternet,
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *const *const u16,
        u32,
    ) -> HInternet;
    type FnWinHttpAddRequestHeaders =
        unsafe extern "system" fn(HInternet, *const u16, u32, u32) -> i32;
    type FnWinHttpSendRequest = unsafe extern "system" fn(
        HInternet,
        *const u16,
        u32,
        *mut c_void,
        u32,
        u32,
        usize,
    ) -> i32;
    type FnWinHttpReceiveResponse = unsafe extern "system" fn(HInternet, *mut c_void) -> i32;
    type FnWinHttpQueryHeaders = unsafe extern "system" fn(
        HInternet,
        u32,
        *const u16,
        *mut c_void,
        *mut u32,
        *mut u32,
    ) -> i32;
    type FnWinHttpQueryDataAvailable = unsafe extern "system" fn(HInternet, *mut u32) -> i32;
    type FnWinHttpReadData =
        unsafe extern "system" fn(HInternet, *mut c_void, u32, *mut u32) -> i32;
    type FnWinHttpCloseHandle = unsafe extern "system" fn(HInternet) -> i32;

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct HandleGuard {
        handle: HInternet,
        close_fn: FnWinHttpCloseHandle,
    }
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    let _ = (self.close_fn)(self.handle);
                }
            }
        }
    }

    let lib = unsafe { libloading::Library::new("winhttp.dll") }
        .map_err(|e| format!("winhttp.dll unavailable: {e}"))?;

    unsafe {
        let open: FnWinHttpOpen = *lib
            .get(b"WinHttpOpen\0")
            .map_err(|e| format!("WinHttpOpen missing: {e}"))?;
        let set_timeouts: FnWinHttpSetTimeouts = *lib
            .get(b"WinHttpSetTimeouts\0")
            .map_err(|e| format!("WinHttpSetTimeouts missing: {e}"))?;
        let set_option: Option<FnWinHttpSetOption> = lib
            .get(b"WinHttpSetOption\0")
            .ok()
            .map(|s| *s);
        let connect: FnWinHttpConnect = *lib
            .get(b"WinHttpConnect\0")
            .map_err(|e| format!("WinHttpConnect missing: {e}"))?;
        let open_req: FnWinHttpOpenRequest = *lib
            .get(b"WinHttpOpenRequest\0")
            .map_err(|e| format!("WinHttpOpenRequest missing: {e}"))?;
        let add_headers: FnWinHttpAddRequestHeaders = *lib
            .get(b"WinHttpAddRequestHeaders\0")
            .map_err(|e| format!("WinHttpAddRequestHeaders missing: {e}"))?;
        let send_req: FnWinHttpSendRequest = *lib
            .get(b"WinHttpSendRequest\0")
            .map_err(|e| format!("WinHttpSendRequest missing: {e}"))?;
        let recv_resp: FnWinHttpReceiveResponse = *lib
            .get(b"WinHttpReceiveResponse\0")
            .map_err(|e| format!("WinHttpReceiveResponse missing: {e}"))?;
        let query_headers: FnWinHttpQueryHeaders = *lib
            .get(b"WinHttpQueryHeaders\0")
            .map_err(|e| format!("WinHttpQueryHeaders missing: {e}"))?;
        let query_avail: FnWinHttpQueryDataAvailable = *lib
            .get(b"WinHttpQueryDataAvailable\0")
            .map_err(|e| format!("WinHttpQueryDataAvailable missing: {e}"))?;
        let read_data: FnWinHttpReadData = *lib
            .get(b"WinHttpReadData\0")
            .map_err(|e| format!("WinHttpReadData missing: {e}"))?;
        let close_handle: FnWinHttpCloseHandle = *lib
            .get(b"WinHttpCloseHandle\0")
            .map_err(|e| format!("WinHttpCloseHandle missing: {e}"))?;

        let ua_w = wide_nul(&format!("ScreenX/{current_version}"));
        let mut h_session = open(
            ua_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_session.is_null() {
            h_session = open(
                ua_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
        }
        if h_session.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }
        let _sess_guard = HandleGuard {
            handle: h_session,
            close_fn: close_handle,
        };

        let _ = set_timeouts(h_session, 6000, 6000, 6000, recv_timeout_ms);

        let host_w = wide_nul(host);
        let h_connect = connect(h_session, host_w.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0);
        if h_connect.is_null() {
            return Err("WinHttpConnect failed".to_string());
        }
        let _conn_guard = HandleGuard {
            handle: h_connect,
            close_fn: close_handle,
        };

        let verb_w = wide_nul("GET");
        let path_w = wide_nul(path);
        let h_req = open_req(
            h_connect,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_req.is_null() {
            return Err("WinHttpOpenRequest failed".to_string());
        }
        let _req_guard = HandleGuard {
            handle: h_req,
            close_fn: close_handle,
        };

        // Follow GitHub -> githubusercontent HTTPS redirects, disallow HTTPS -> HTTP downgrades.
        if let Some(opt_fn) = set_option {
            let mut policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
            let _ = opt_fn(
                h_req,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&mut policy as *mut u32).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );
        }

        if let Some(hdr) = extra_header {
            let hdr_w = wide_nul(hdr);
            let _ = add_headers(
                h_req,
                hdr_w.as_ptr(),
                u32::MAX,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }

        if send_req(h_req, std::ptr::null(), 0, std::ptr::null_mut(), 0, 0, 0) == 0 {
            return Err("Network request failed (offline or blocked)".to_string());
        }
        if recv_resp(h_req, std::ptr::null_mut()) == 0 {
            return Err("No HTTP response received".to_string());
        }

        let mut status_code: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        if query_headers(
            h_req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status_code as *mut u32).cast::<c_void>(),
            &mut status_len,
            std::ptr::null_mut(),
        ) != 0
            && status_code != 200
        {
            return Err(format!("GitHub HTTP {status_code}"));
        }

        let mut content_len_buf = [0u16; 32];
        let mut content_len_bytes = (content_len_buf.len() * 2) as u32;
        let mut content_len = 0u64;
        if query_headers(
            h_req,
            WINHTTP_QUERY_CONTENT_LENGTH,
            std::ptr::null(),
            content_len_buf.as_mut_ptr().cast::<c_void>(),
            &mut content_len_bytes,
            std::ptr::null_mut(),
        ) != 0
        {
            let chars = (content_len_bytes as usize) / 2;
            let len_str = String::from_utf16_lossy(&content_len_buf[..chars]);
            content_len = len_str.trim_end_matches('\0').trim().parse::<u64>().unwrap_or(0);
        }
        on_content_length(content_len);

        let mut chunk = vec![0u8; 64 * 1024];
        let mut total_read = 0u64;
        loop {
            let mut avail: u32 = 0;
            if query_avail(h_req, &mut avail) == 0 {
                return Err("Network stream interrupted while downloading".to_string());
            }
            if avail == 0 {
                break;
            }
            let want = (avail as usize).min(chunk.len());
            if total_read.saturating_add(want as u64) > max_bytes {
                return Err("Download exceeds maximum allowed size".to_string());
            }
            let mut read_now: u32 = 0;
            if read_data(
                h_req,
                chunk.as_mut_ptr().cast::<c_void>(),
                want as u32,
                &mut read_now,
            ) == 0
            {
                return Err("Failed reading download stream".to_string());
            }
            if read_now == 0 {
                break;
            }
            total_read += read_now as u64;
            on_chunk(&chunk[..read_now as usize])?;
        }

        Ok(())
    }
}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn winhttp_https_get(
    _host: &str,
    _path: &str,
    _current_version: &str,
    _extra_header: Option<&str>,
    _recv_timeout_ms: i32,
    _max_bytes: u64,
    _on_content_length: impl FnMut(u64),
    _on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    Err("WinHTTP updater is Windows-only".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_semver_comparison() {
        assert_eq!(parse_semver("0.0.8"), Some((0, 0, 8)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("V0.10.2-beta.1"), Some((0, 10, 2)));
        assert!(is_newer_version("0.0.7", "v0.0.8"));
        assert!(is_newer_version("0.0.8", "0.1.0"));
        assert!(is_newer_version("0.9.9", "v1.0.0"));
        assert!(!is_newer_version("0.0.8", "v0.0.8"));
        assert!(!is_newer_version("0.0.8", "v0.0.7"));
        assert!(!is_newer_version("0.0.8", "invalid"));
    }

    #[test]
    fn test_parse_github_release_prefers_setup_exe() {
        let sample = r#"[
            {
                "tag_name": "android-v0.3.0",
                "html_url": "https://github.com/zh6xk/screenx/releases/tag/android-v0.3.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "ScreenX-Android-0.3.0.apk",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/android-v0.3.0/ScreenX-Android-0.3.0.apk",
                        "size": 120000
                    }
                ]
            },
            {
                "tag_name": "v0.9.9",
                "html_url": "https://github.com/zh6xk/screenx/releases/tag/v0.9.9",
                "draft": false,
                "prerelease": true,
                "assets": [
                    {
                        "name": "ScreenX-Setup-0.9.9-x64.exe",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.9.9/ScreenX-Setup-0.9.9-x64.exe",
                        "size": 26032597
                    }
                ]
            },
            {
                "tag_name": "v0.8.0",
                "html_url": "https://github.com/zh6xk/screenx/releases/tag/v0.8.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "ScreenX-Android-0.8.0.apk",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.8.0/ScreenX-Android-0.8.0.apk",
                        "size": 150000
                    }
                ]
            },
            {
                "tag_name": "v0.0.9",
                "html_url": "https://github.com/zh6xk/screenx/releases/tag/v0.0.9",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "ScreenX-Android-0.0.9.apk.sha256",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.0.9/android.sha256",
                        "size": 96
                    },
                    {
                        "name": "ScreenX-Setup-0.0.9-x64.exe.sha256",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.0.9/setup.sha256",
                        "size": 96
                    },
                    {
                        "name": "ScreenX-Portable-0.0.9.exe",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.0.9/ScreenX-Portable-0.0.9.exe",
                        "size": 10000000
                    },
                    {
                        "name": "ScreenX-Setup-0.0.9-x64.exe",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.0.9/ScreenX-Setup-0.0.9-x64.exe",
                        "size": 26032597
                    }
                ]
            },
            {
                "tag_name": "v0.0.8",
                "html_url": "https://github.com/zh6xk/screenx/releases/tag/v0.0.8",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "ScreenX-Setup-0.0.8-x64.exe",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/v0.0.8/ScreenX-Setup-0.0.8-x64.exe",
                        "size": 25000000
                    }
                ]
            }
        ]"#;

        let res = parse_release_response("0.0.8", sample).expect("valid payload");
        match res {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert_eq!(info.version, "0.0.9");
                assert_eq!(info.tag_name, "v0.0.9");
                assert_eq!(
                    info.download_url,
                    "https://github.com/zh6xk/screenx/releases/download/v0.0.9/ScreenX-Setup-0.0.9-x64.exe"
                );
                assert_eq!(
                    info.sha256_url.as_deref(),
                    Some("https://github.com/zh6xk/screenx/releases/download/v0.0.9/setup.sha256")
                );
                assert_eq!(info.asset_size, Some(26032597));
                assert!(info.is_direct_installer());
            }
            other => panic!("expected UpdateAvailable, got {other:?}"),
        }

        let same = parse_release_response("0.0.9", sample).expect("valid payload");
        assert_eq!(
            same,
            UpdateCheckOutcome::UpToDate {
                latest_version: "0.0.9".to_string()
            }
        );

        let android_only = r#"[
            {
                "tag_name": "android-v0.4.0",
                "html_url": "https://github.com/zh6xk/screenx/releases/tag/android-v0.4.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {
                        "name": "ScreenX-Android-0.4.0.apk",
                        "browser_download_url": "https://github.com/zh6xk/screenx/releases/download/android-v0.4.0/ScreenX-Android-0.4.0.apk",
                        "size": 120000
                    }
                ]
            }
        ]"#;
        assert_eq!(
            parse_release_response("0.0.18", android_only).expect("valid payload"),
            UpdateCheckOutcome::UpToDate {
                latest_version: "0.0.18".to_string()
            }
        );
    }

    #[test]
    fn test_release_without_checksum_is_rejected() {
        let raw_sha = "";
        assert!(parse_sha256_checksum(raw_sha).is_none());
        assert!(parse_sha256_checksum("deadbeef").is_none());
    }
    #[test]
    fn test_updater_url_sha256_and_silent_args() {
        assert_eq!(
            parse_https_url("https://github.com/zh6xk/screenx/releases/download/v0.0.15/a.exe"),
            Some((
                "github.com".to_string(),
                "/zh6xk/screenx/releases/download/v0.0.15/a.exe".to_string()
            ))
        );
        assert!(parse_https_url("https://release-assets.githubusercontent.com/file").is_some());
        assert!(parse_https_url("http://github.com/zh6xk/screenx").is_none());
        assert!(parse_https_url("https://evil.example.com/screenx.exe").is_none());

        let valid_sha = "d0cb5f4d7207e15b26e8ad49ac1b9af07e40a0addc70c3d8f1880dace66365c1";
        assert_eq!(
            parse_sha256_checksum(&format!("{valid_sha}  ScreenX-Setup-0.0.14-x64.exe\n")),
            Some(valid_sha.to_string())
        );
        assert_eq!(
            parse_sha256_checksum(&valid_sha.to_ascii_uppercase()),
            Some(valid_sha.to_string())
        );
        assert!(parse_sha256_checksum("not-a-hash").is_none());

        let prod_args = build_silent_installer_args(Some(Path::new(
            r"C:\Users\me\AppData\Local\Programs\ScreenX\screenx.exe",
        )));
        assert!(prod_args.contains(&"/VERYSILENT".to_string()));
        assert!(prod_args.contains(&"/RELAUNCH=1".to_string()));
        assert!(prod_args.contains(
            &r"/DIR=C:\Users\me\AppData\Local\Programs\ScreenX".to_string()
        ));

        let dev_args = build_silent_installer_args(Some(Path::new(
            r"E:\AI\screenX\target\release\screenx.exe",
        )));
        assert!(!dev_args.iter().any(|a| a.starts_with("/DIR=")));

        let pf_args = build_silent_installer_args(Some(Path::new(
            r"C:\Program Files\ScreenX\screenx.exe",
        )));
        let joined = format_shell_args(&pf_args);
        assert!(joined.contains(r#"/DIR="C:\Program Files\ScreenX""#));
    }
}
