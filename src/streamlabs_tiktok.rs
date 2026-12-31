//! Native Rust Streamlabs TikTok Stream Key & Live Manager.
//!
//! Mirrors the core workflow of StreamLabs TikTok Stream Key Generator using
//! pure Rust + dynamically loaded Windows `winhttp.dll` (zero new crates,
//! zero WebView/Python/Qt overhead, virtually zero idle RAM).

use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

const STREAMLABS_HOST: &str = "streamlabs.com";
const UA_AUTH: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) StreamlabsDesktop/1.20.4 Chrome/122.0.6261.156 Electron/29.3.1 Safari/537.36";
const UA_STREAM: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) StreamlabsDesktop/1.17.0 Chrome/122.0.6261.156 Electron/29.3.1 Safari/537.36";
const MAX_HTTP_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TikTokSlabsConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub game_name: String,
    #[serde(default)]
    pub game_id: String,
    #[serde(default)]
    pub audience_type: String,
}

impl Default for TikTokSlabsConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            username: String::new(),
            title: String::new(),
            game_name: String::new(),
            game_id: String::new(),
            audience_type: "0".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TikTokAccountInfo {
    pub username: String,
    pub status: String,
    pub can_go_live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TikTokGameCategory {
    pub full_name: String,
    pub game_mask_id: String,
}

#[derive(Debug, Clone)]
pub struct TikTokLiveSession {
    pub rtmp: String,
    pub key: String,
    pub stream_id: String,
}

fn config_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(base).join("ScreenX").join("tiktok_streamlabs.json"))
}

pub fn load_config() -> TikTokSlabsConfig {
    let Some(path) = config_file_path() else {
        return TikTokSlabsConfig::default();
    };
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &TikTokSlabsConfig) {
    let Some(path) = config_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let tmp = path.with_extension("tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Scans Streamlabs Desktop's local LevelDB logs (`%APPDATA%\slobs-client\Local Storage\leveldb\*.log`)
/// for `"apiToken":"<hex>"` — exact native equivalent of "Load from PC".
pub fn find_local_streamlabs_token() -> Result<String> {
    let appdata = std::env::var_os("APPDATA")
        .ok_or_else(|| anyhow!("Variabel APPDATA tidak ditemukan."))?;
    let dir = PathBuf::from(appdata)
        .join("slobs-client")
        .join("Local Storage")
        .join("leveldb");
    if !dir.is_dir() {
        return Err(anyhow!(
            "Folder Streamlabs Desktop tidak ditemukan. Pastikan Streamlabs terpasang & sudah login TikTok."
        ));
    }

    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(&dir)
        .context("Gagal membaca folder Local Storage Streamlabs.")?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|x| x.to_str())
                .map(|x| x.eq_ignore_ascii_case("log"))
                .unwrap_or(false)
        })
        .map(|p| {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mtime, p)
        })
        .collect();
    logs.sort_by_key(|a| std::cmp::Reverse(a.0));

    for (_, path) in logs {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let cleaned: String = bytes
            .into_iter()
            .filter(|&b| b != 0)
            .map(|b| if b.is_ascii() { b as char } else { ' ' })
            .collect();
        if let Some(tok) = extract_api_token(&cleaned) {
            return Ok(tok);
        }
    }

    Err(anyhow!(
        "Token Streamlabs tidak ditemukan di PC. Pastikan sudah login TikTok di Streamlabs Desktop."
    ))
}

fn extract_api_token(haystack: &str) -> Option<String> {
    let lower = haystack.to_ascii_lowercase();
    let needle = "\"apitoken\":\"";
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find(needle) {
        let start = offset + pos + needle.len();
        let rest = &lower[start..];
        if let Some(end) = rest.find('"') {
            let candidate = &rest[..end];
            if candidate.len() >= 16 && candidate.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(candidate.to_string());
            }
        }
        offset = start;
    }
    None
}

fn generate_pkce() -> (String, String) {
    let mut raw = [0u8; 64];
    rand::rng().fill_bytes(&mut raw);
    let verifier = hex::encode(raw);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

fn extract_query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let k = it.next()?;
        let v = it.next().unwrap_or("");
        if k == name {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Opens a URL in the user's default browser without `cmd.exe` splitting `&` query params.
pub fn open_url_in_default_browser(url: &str) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::PCWSTR;
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            ShellExecuteW(
                None,
                PCWSTR(op.as_ptr()),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Runs Streamlabs PKCE OAuth flow using the user's DEFAULT browser and an ephemeral
/// `127.0.0.1` callback listener (zero WebView / zero extra browser profile).
pub fn run_web_oauth_flow(timeout: Duration, cancel: Arc<AtomicBool>) -> Result<String> {
    let (verifier, challenge) = generate_pkce();
    let listener =
        TcpListener::bind("127.0.0.1:0").context("Gagal membuka port callback lokal.")?;
    let port = listener
        .local_addr()
        .context("Gagal membaca port callback.")?
        .port();
    listener.set_nonblocking(true)?;

    let login_url = format!(
        "https://streamlabs.com/slobs/login?skip_splash=true&external=electron&tiktok&force_verify&origin=slobs&port={port}&code_challenge={challenge}&code_flow=true"
    );

    open_url_in_default_browser(&login_url);

    let deadline = Instant::now() + timeout;
    let auth_code = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Login Streamlabs dibatalkan."));
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("Waktu login browser habis (timeout)."));
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("");
                let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                let code = extract_query_param(query, "code");

                let body = if code.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
                    "<h2>Authentication successful! You can close this tab.</h2>"
                } else {
                    "<h2>Authentication failed. Please try again.</h2>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();

                if let Some(c) = code.filter(|s| !s.is_empty()) {
                    break c;
                }
                return Err(anyhow!("Callback diterima tapi tidak berisi auth code."));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(e) => return Err(anyhow!("Gagal menerima callback OAuth: {e}")),
        }
    };

    let path = format!(
        "/api/v5/slobs/auth/data?code={}&code_verifier={}",
        url_encode(&auth_code),
        url_encode(&verifier)
    );
    let headers = "Accept: */*\r\nAccept-Language: en-US\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: cors\r\nSec-Fetch-Dest: empty\r\n";
    let (status, body) = winhttp_request("GET", STREAMLABS_HOST, &path, UA_AUTH, headers, None)?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("Gagal tukar token (HTTP {status})."));
    }
    let json: Value =
        serde_json::from_slice(&body).context("Respon auth Streamlabs bukan JSON valid.")?;
    if json.get("success").and_then(|v| v.as_bool()) == Some(false) {
        let msg = json
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Streamlabs menolak token.");
        return Err(anyhow!("{msg}"));
    }
    let tok = json
        .get("data")
        .and_then(|d| d.get("oauth_token"))
        .and_then(|v| v.as_str())
        .or_else(|| json.get("oauth_token").and_then(|v| v.as_str()))
        .ok_or_else(|| anyhow!("oauth_token tidak ditemukan di respon Streamlabs."))?;
    Ok(tok.to_string())
}

pub fn fetch_account_info(token: &str) -> Result<TikTokAccountInfo> {
    let tok = token.trim();
    if tok.is_empty() {
        return Err(anyhow!("Token Streamlabs kosong."));
    }
    let headers = format!("Authorization: Bearer {tok}\r\nAccept: application/json\r\n");
    let (status, body) = winhttp_request(
        "GET",
        STREAMLABS_HOST,
        "/api/v5/slobs/tiktok/info",
        UA_STREAM,
        &headers,
        None,
    )?;
    if !(200..300).contains(&status) {
        let snippet = String::from_utf8_lossy(&body);
        return Err(anyhow!(
            "Verifikasi token gagal (HTTP {status}): {}",
            snippet.chars().take(120).collect::<String>()
        ));
    }
    let json: Value = serde_json::from_slice(&body).context("Respon info TikTok tidak valid.")?;
    // When Streamlabs returns `{"platform":"tiktok","info":[]}`, the token has no linked TikTok info.
    if json
        .get("info")
        .and_then(|v| v.as_array())
        .map(|a| a.is_empty())
        .unwrap_or(false)
        && json.get("user").is_none()
    {
        return Err(anyhow!(
            "Token terbaca, tapi akun TikTok belum terhubung di Streamlabs. Klik Load Web untuk login TikTok."
        ));
    }
    let root = json.get("info").filter(|v| v.is_object()).unwrap_or(&json);
    let user = root.get("user").unwrap_or(root);
    let username = user
        .get("username")
        .and_then(|v| v.as_str())
        .or_else(|| json.get("username").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();
    let app_status = root
        .get("application_status")
        .and_then(|v| v.get("status"))
        .and_then(|v| v.as_str())
        .or_else(|| root.get("status").and_then(|v| v.as_str()))
        .or_else(|| json.get("status").and_then(|v| v.as_str()))
        .unwrap_or("Unknown")
        .to_string();
    let can_go_live = root
        .get("can_be_live")
        .and_then(|v| v.as_bool())
        .or_else(|| json.get("can_be_live").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    if username.is_empty() && app_status == "Unknown" {
        return Err(anyhow!(
            "Info TikTok kosong dari Streamlabs. Coba klik Load Web untuk login ulang TikTok."
        ));
    }
    Ok(TikTokAccountInfo {
        username: if username.is_empty() {
            "Unknown".to_string()
        } else {
            username
        },
        status: app_status,
        can_go_live,
    })
}

pub fn search_categories(token: &str, query: &str) -> Result<Vec<TikTokGameCategory>> {
    let tok = token.trim();
    if tok.is_empty() {
        return Ok(Vec::new());
    }
    let path = format!("/api/v5/slobs/tiktok/info?category={}", url_encode(query.trim()));
    let headers = format!("Authorization: Bearer {tok}\r\nAccept: application/json\r\n");
    let (status, body) = winhttp_request("GET", STREAMLABS_HOST, &path, UA_STREAM, &headers, None)?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("Gagal mencari kategori game (HTTP {status})."));
    }
    let json: Value = serde_json::from_slice(&body).context("Respon kategori tidak valid.")?;
    let mut out = Vec::new();
    if let Some(arr) = json.get("categories").and_then(|v| v.as_array()) {
        for item in arr {
            let full_name = item
                .get("full_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let game_mask_id = item
                .get("game_mask_id")
                .and_then(|v| v.as_str())
                .or_else(|| item.get("id").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            if !full_name.is_empty() && !game_mask_id.is_empty() {
                out.push(TikTokGameCategory {
                    full_name: full_name.to_string(),
                    game_mask_id: game_mask_id.to_string(),
                });
            }
        }
    }
    Ok(out)
}

pub fn start_tiktok_stream(
    token: &str,
    title: &str,
    category_id: &str,
    audience_type: &str,
) -> Result<TikTokLiveSession> {
    let tok = token.trim();
    if tok.is_empty() {
        return Err(anyhow!("Token Streamlabs belum diisi."));
    }
    let title = if title.trim().is_empty() {
        "Live via ScreenX"
    } else {
        title.trim()
    };
    let cat = if category_id.trim().is_empty() {
        "Other"
    } else {
        category_id.trim()
    };
    let aud = if audience_type == "1" { "1" } else { "0" };

    let boundary = format!("----ScreenXBoundary{:08X}", rand::random::<u32>());
    let mut body = Vec::new();
    for (name, val) in [
        ("title", title),
        ("device_platform", "win32"),
        ("category", cat),
        ("audience_type", aud),
    ] {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let headers = format!(
        "Authorization: Bearer {tok}\r\nAccept: application/json\r\nContent-Type: multipart/form-data; boundary={boundary}\r\n"
    );
    let (status, resp_body) = winhttp_request(
        "POST",
        STREAMLABS_HOST,
        "/api/v5/slobs/tiktok/stream/start",
        UA_STREAM,
        &headers,
        Some(&body),
    )?;
    if !(200..300).contains(&status) {
        let snippet = String::from_utf8_lossy(&resp_body);
        return Err(anyhow!(
            "TikTok stream start gagal (HTTP {status}): {}",
            snippet.chars().take(160).collect::<String>()
        ));
    }
    let json: Value =
        serde_json::from_slice(&resp_body).context("Respon start TikTok bukan JSON valid.")?;
    if let Some(obj) = json.as_object() {
        let keys: Vec<&str> = obj
            .keys()
            .map(String::as_str)
            .filter(|k| !matches!(*k, "key" | "rtmp" | "token" | "stream_key"))
            .collect();
        tracing::info!("Streamlabs TikTok start response meta keys: {:?}", keys);
    }
    let rtmp = json
        .get("rtmp")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("URL RTMP tidak ditemukan di respon Streamlabs."))?
        .to_string();
    let key = json
        .get("key")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Stream Key tidak ditemukan di respon Streamlabs."))?
        .to_string();
    let stream_id = json
        .get("id")
        .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
        .unwrap_or_default();
    Ok(TikTokLiveSession {
        rtmp,
        key,
        stream_id,
    })
}

pub fn end_tiktok_stream(token: &str, stream_id: &str) -> Result<()> {
    let tok = token.trim();
    let sid = stream_id.trim();
    if tok.is_empty() || sid.is_empty() {
        return Ok(());
    }
    let path = format!("/api/v5/slobs/tiktok/stream/{sid}/end");
    let headers = format!("Authorization: Bearer {tok}\r\nAccept: application/json\r\n");
    let _ = winhttp_request("POST", STREAMLABS_HOST, &path, UA_STREAM, &headers, Some(&[]))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal dynamically loaded WinHTTP HTTPS client (zero new crates / 0 KB idle RAM)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn winhttp_request(
    method: &str,
    host: &str,
    path_and_query: &str,
    user_agent: &str,
    extra_headers: &str,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    type HInternet = *mut c_void;
    type WinHttpOpenFn = unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> HInternet;
    type WinHttpConnectFn = unsafe extern "system" fn(HInternet, *const u16, u16, u32) -> HInternet;
    type WinHttpOpenRequestFn = unsafe extern "system" fn(
        HInternet,
        *const u16,
        *const u16,
        *const u16,
        *const u16,
        *const *const u16,
        u32,
    ) -> HInternet;
    type WinHttpSetTimeoutsFn = unsafe extern "system" fn(HInternet, i32, i32, i32, i32) -> i32;
    type WinHttpSendRequestFn =
        unsafe extern "system" fn(HInternet, *const u16, u32, *const c_void, u32, u32, usize) -> i32;
    type WinHttpReceiveResponseFn = unsafe extern "system" fn(HInternet, *mut c_void) -> i32;
    type WinHttpQueryHeadersFn = unsafe extern "system" fn(
        HInternet,
        u32,
        *const u16,
        *mut c_void,
        *mut u32,
        *mut u32,
    ) -> i32;
    type WinHttpQueryDataAvailableFn = unsafe extern "system" fn(HInternet, *mut u32) -> i32;
    type WinHttpReadDataFn = unsafe extern "system" fn(HInternet, *mut c_void, u32, *mut u32) -> i32;
    type WinHttpCloseHandleFn = unsafe extern "system" fn(HInternet) -> i32;

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let lib = libloading::Library::new("winhttp.dll")
            .context("Gagal memuat winhttp.dll sistem.")?;
        let open: libloading::Symbol<WinHttpOpenFn> = lib.get(b"WinHttpOpen")?;
        let connect: libloading::Symbol<WinHttpConnectFn> = lib.get(b"WinHttpConnect")?;
        let open_req: libloading::Symbol<WinHttpOpenRequestFn> = lib.get(b"WinHttpOpenRequest")?;
        let set_timeouts: libloading::Symbol<WinHttpSetTimeoutsFn> = lib.get(b"WinHttpSetTimeouts")?;
        let send_req: libloading::Symbol<WinHttpSendRequestFn> = lib.get(b"WinHttpSendRequest")?;
        let recv_resp: libloading::Symbol<WinHttpReceiveResponseFn> =
            lib.get(b"WinHttpReceiveResponse")?;
        let query_hdrs: libloading::Symbol<WinHttpQueryHeadersFn> =
            lib.get(b"WinHttpQueryHeaders")?;
        let query_avail: libloading::Symbol<WinHttpQueryDataAvailableFn> =
            lib.get(b"WinHttpQueryDataAvailable")?;
        let read_data: libloading::Symbol<WinHttpReadDataFn> = lib.get(b"WinHttpReadData")?;
        let close: libloading::Symbol<WinHttpCloseHandleFn> = lib.get(b"WinHttpCloseHandle")?;

        let ua_w = wide(user_agent);
        let h_session = open(
            ua_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_session.is_null() {
            return Err(anyhow!("WinHttpOpen gagal."));
        }
        let _ = set_timeouts(h_session, 10_000, 10_000, 15_000, 20_000);

        let host_w = wide(host);
        let h_conn = connect(h_session, host_w.as_ptr(), 443, 0);
        if h_conn.is_null() {
            close(h_session);
            return Err(anyhow!("WinHttpConnect gagal."));
        }

        let verb_w = wide(method);
        let path_w = wide(path_and_query);
        let h_req = open_req(
            h_conn,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_req.is_null() {
            close(h_conn);
            close(h_session);
            return Err(anyhow!("WinHttpOpenRequest gagal."));
        }

        let hdrs_w = wide(extra_headers);
        let (body_ptr, body_len) = match body {
            Some(b) if !b.is_empty() => (b.as_ptr() as *const c_void, b.len() as u32),
            _ => (std::ptr::null(), 0u32),
        };
        let sent = send_req(
            h_req,
            if extra_headers.is_empty() {
                std::ptr::null()
            } else {
                hdrs_w.as_ptr()
            },
            if extra_headers.is_empty() {
                0
            } else {
                u32::MAX
            },
            body_ptr,
            body_len,
            body_len,
            0,
        );
        if sent == 0 || recv_resp(h_req, std::ptr::null_mut()) == 0 {
            close(h_req);
            close(h_conn);
            close(h_session);
            return Err(anyhow!("Gagal terhubung ke {host}."));
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let mut idx: u32 = 0;
        let _ = query_hdrs(
            h_req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&mut status_code as *mut u32).cast::<c_void>(),
            &mut status_len,
            &mut idx,
        );

        let mut out = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if query_avail(h_req, &mut avail) == 0 || avail == 0 {
                break;
            }
            let chunk_len = avail.min(16 * 1024) as usize;
            if out.len() + chunk_len > MAX_HTTP_BYTES {
                break;
            }
            let start = out.len();
            out.resize(start + chunk_len, 0);
            let mut read: u32 = 0;
            if read_data(
                h_req,
                out[start..].as_mut_ptr().cast::<c_void>(),
                chunk_len as u32,
                &mut read,
            ) == 0
                || read == 0
            {
                out.truncate(start);
                break;
            }
            out.truncate(start + read as usize);
        }

        close(h_req);
        close(h_conn);
        close(h_session);
        Ok((status_code as u16, out))
    }
}

#[cfg(not(windows))]
fn winhttp_request(
    _method: &str,
    _host: &str,
    _path_and_query: &str,
    _user_agent: &str,
    _extra_headers: &str,
    _body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    Err(anyhow!("Fitur ini hanya tersedia di Windows."))
}
