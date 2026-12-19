//! Lightweight zero-dependency GitHub Releases update checker powered by Windows `winhttp.dll`.
//! Loads `winhttp.dll` dynamically on demand so idle RAM and binary size stay minimal.

use std::ffi::c_void;

use serde::Deserialize;

const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_RELEASES_PATH: &str = "/repos/zh6xk/screenx/releases/latest";
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub release_url: String,
    pub download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { latest_version: String },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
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

fn parse_release_response(current_version: &str, json_body: &str) -> Result<UpdateCheckOutcome, String> {
    let rel: GhLatestRelease = serde_json::from_str(json_body)
        .map_err(|e| format!("Invalid GitHub release payload: {e}"))?;

    if rel.draft || rel.prerelease {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_version: current_version.trim_start_matches(['v', 'V']).to_string(),
        });
    }

    let clean_ver = rel
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();

    if !is_newer_version(current_version, &rel.tag_name) {
        return Ok(UpdateCheckOutcome::UpToDate {
            latest_version: clean_ver,
        });
    }

    // Prefer the direct x64 Windows Setup `.exe` asset if published, falling back to the release page.
    let download_url = rel
        .assets
        .iter()
        .find(|a| {
            let n = a.name.to_ascii_lowercase();
            n.ends_with(".exe") && n.contains("setup")
        })
        .or_else(|| {
            rel.assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        })
        .map(|a| a.browser_download_url.clone())
        .unwrap_or_else(|| rel.html_url.clone());

    Ok(UpdateCheckOutcome::UpdateAvailable(ReleaseInfo {
        version: clean_ver,
        tag_name: rel.tag_name,
        release_url: rel.html_url,
        download_url,
    }))
}

/// Queries GitHub Releases over HTTPS using Windows WinHTTP (`winhttp.dll`) with a short timeout.
pub fn check_latest_release(current_version: &str) -> Result<UpdateCheckOutcome, String> {
    let body = fetch_https_get(GITHUB_API_HOST, GITHUB_RELEASES_PATH, current_version)?;
    parse_release_response(current_version, &body)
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
fn fetch_https_get(host: &str, path: &str, current_version: &str) -> Result<String, String> {
    type HInternet = *mut c_void;

    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const INTERNET_DEFAULT_HTTPS_PORT: u16 = 443;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
    const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    type FnWinHttpOpen = unsafe extern "system" fn(
        *const u16,
        u32,
        *const u16,
        *const u16,
        u32,
    ) -> HInternet;
    type FnWinHttpSetTimeouts =
        unsafe extern "system" fn(HInternet, i32, i32, i32, i32) -> i32;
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

        // 5s resolve/connect/send/receive timeouts so startup never hangs offline
        let _ = set_timeouts(h_session, 5000, 5000, 5000, 6000);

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

        let hdr_w = wide_nul("Accept: application/vnd.github+json\r\n");
        let _ = add_headers(
            h_req,
            hdr_w.as_ptr(),
            u32::MAX,
            WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
        );

        if send_req(
            h_req,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            0,
            0,
        ) == 0
        {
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
            return Err(format!("GitHub API HTTP {status_code}"));
        }

        let mut out = Vec::with_capacity(8192);
        loop {
            let mut avail: u32 = 0;
            if query_avail(h_req, &mut avail) == 0 || avail == 0 {
                break;
            }
            let chunk_len = (avail as usize).min(16384);
            if out.len() + chunk_len > MAX_RESPONSE_BYTES {
                break;
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            let mut read_now: u32 = 0;
            if read_data(
                h_req,
                out[start..].as_mut_ptr().cast::<c_void>(),
                chunk_len as u32,
                &mut read_now,
            ) == 0
            {
                out.truncate(start);
                break;
            }
            out.truncate(start + read_now as usize);
            if read_now == 0 {
                break;
            }
        }

        String::from_utf8(out).map_err(|e| format!("UTF-8 decode error: {e}"))
    }
}

#[cfg(not(windows))]
fn fetch_https_get(_host: &str, _path: &str, _current_version: &str) -> Result<String, String> {
    Err("WinHTTP update checker is Windows-only".to_string())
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
        let sample = r#"{
            "tag_name": "v0.0.9",
            "html_url": "https://github.com/zh6xk/screenx/releases/tag/v0.0.9",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "ScreenX-Setup-0.0.9-x64.exe.sha256",
                    "browser_download_url": "https://example.com/setup.sha256"
                },
                {
                    "name": "ScreenX-Setup-0.0.9-x64.exe",
                    "browser_download_url": "https://example.com/ScreenX-Setup-0.0.9-x64.exe"
                }
            ]
        }"#;

        let res = parse_release_response("0.0.8", sample).expect("valid payload");
        match res {
            UpdateCheckOutcome::UpdateAvailable(info) => {
                assert_eq!(info.version, "0.0.9");
                assert_eq!(info.tag_name, "v0.0.9");
                assert_eq!(
                    info.download_url,
                    "https://example.com/ScreenX-Setup-0.0.9-x64.exe"
                );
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
    }
}
