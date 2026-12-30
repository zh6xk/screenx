//! Native Rust Google OAuth 2.0 (PKCE) & YouTube Data API v3 controller.
//!
//! Uses dynamically loaded Windows `winhttp.dll` (zero new crates, zero WebView,
//! virtually zero idle RAM). Designed for a single embedded ScreenX Desktop
//! OAuth Client ID so end users simply click "Login Google" once.

use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::streamlabs_tiktok::open_url_in_default_browser;

/// Embedded Google Cloud OAuth 2.0 Desktop App Client ID (project: screenx-519213).
/// End users only click "Login Google" without visiting Google Cloud.
pub const DEFAULT_CLIENT_ID: &str =
    "566570256621-u9t8kjca4h0l5phq4023f9kbjrgeujrr.apps.googleusercontent.com";
/// Embedded Desktop App Client Secret (keep private if pushing to a public repo).
pub const DEFAULT_CLIENT_SECRET: &str = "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";

const OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/youtube";
const MAX_HTTP_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YouTubeOAuthConfig {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub channel_title: String,
    #[serde(default)]
    pub channel_id: String,
}

impl YouTubeOAuthConfig {
    pub fn effective_client_id(&self) -> String {
        if !self.client_id.trim().is_empty() {
            return self.client_id.trim().to_string();
        }
        if let Ok(env_id) = std::env::var("SCREENX_GOOGLE_CLIENT_ID")
            && !env_id.trim().is_empty()
        {
            return env_id.trim().to_string();
        }
        DEFAULT_CLIENT_ID.trim().to_string()
    }

    pub fn effective_client_secret(&self) -> String {
        if !self.client_secret.trim().is_empty() {
            return self.client_secret.trim().to_string();
        }
        if let Ok(env_sec) = std::env::var("SCREENX_GOOGLE_CLIENT_SECRET")
            && !env_sec.trim().is_empty()
        {
            return env_sec.trim().to_string();
        }
        DEFAULT_CLIENT_SECRET.trim().to_string()
    }

    pub fn has_embedded_client_id() -> bool {
        !DEFAULT_CLIENT_ID.trim().is_empty()
    }

    pub fn is_logged_in(&self) -> bool {
        !self.refresh_token.trim().is_empty()
    }
}

fn config_file_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(base).join("ScreenX").join("youtube_oauth.json"))
}

pub fn load_config() -> YouTubeOAuthConfig {
    let Some(path) = config_file_path() else {
        return YouTubeOAuthConfig::default();
    };
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &YouTubeOAuthConfig) {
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

pub fn clear_tokens(cfg: &mut YouTubeOAuthConfig) {
    cfg.refresh_token.clear();
    cfg.access_token.clear();
    cfg.expires_at = 0;
    cfg.channel_title.clear();
    cfg.channel_id.clear();
    save_config(cfg);
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(h) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(h, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn extract_query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next()? == name {
            return Some(percent_decode(it.next().unwrap_or("")));
        }
    }
    None
}

fn generate_pkce() -> (String, String) {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

/// Runs official Google OAuth 2.0 PKCE login in the user's default browser.
pub fn run_google_oauth_flow(
    mut cfg: YouTubeOAuthConfig,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
) -> Result<YouTubeOAuthConfig> {
    let client_id = cfg.effective_client_id();
    if client_id.is_empty() {
        return Err(anyhow!(
            "Client ID Google OAuth belum diisi. Masukkan dari Google Cloud Console dulu."
        ));
    }
    let client_secret = cfg.effective_client_secret();

    let (verifier, challenge) = generate_pkce();
    let listener =
        TcpListener::bind("127.0.0.1:0").context("Gagal membuka port callback lokal.")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&code_challenge={}&code_challenge_method=S256",
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(OAUTH_SCOPE),
        url_encode(&challenge),
    );
    open_url_in_default_browser(&auth_url);

    let deadline = Instant::now() + timeout;
    let auth_code = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Login Google dibatalkan."));
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("Waktu login Google habis (timeout)."));
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("");
                let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
                let code = extract_query_param(query, "code");
                let err = extract_query_param(query, "error");

                let ok = code.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
                let body = if ok {
                    "<h2>Login Google berhasil! Tab ini bisa ditutup.</h2>"
                } else {
                    "<h2>Login Google gagal atau dibatalkan.</h2>"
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
                return Err(anyhow!(
                    "Login Google ditolak: {}",
                    err.unwrap_or_else(|| "tanpa auth code".to_string())
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(e) => return Err(anyhow!("Gagal menerima callback Google: {e}")),
        }
    };

    let mut form = format!(
        "code={}&client_id={}&redirect_uri={}&grant_type=authorization_code&code_verifier={}",
        url_encode(&auth_code),
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(&verifier),
    );
    if !client_secret.is_empty() {
        form.push_str(&format!("&client_secret={}", url_encode(&client_secret)));
    }

    let (status, resp_body) = winhttp_request(
        "POST",
        "oauth2.googleapis.com",
        "/token",
        "Content-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\n",
        Some(form.as_bytes()),
    )?;
    if !(200..300).contains(&status) {
        let snippet = String::from_utf8_lossy(&resp_body);
        return Err(anyhow!(
            "Tukar token Google gagal (HTTP {status}): {}",
            snippet.chars().take(160).collect::<String>()
        ));
    }

    let json: Value =
        serde_json::from_slice(&resp_body).context("Respon token Google bukan JSON valid.")?;
    let access_token = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("access_token tidak ditemukan."))?;
    let expires_in = json
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(3600);
    let refresh_token = json
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    cfg.access_token = access_token.to_string();
    cfg.expires_at = now_unix() + expires_in.saturating_sub(60);
    if !refresh_token.is_empty() {
        cfg.refresh_token = refresh_token.to_string();
    }
    if let Ok((id, title)) = fetch_channel_info(&cfg.access_token) {
        cfg.channel_id = id;
        cfg.channel_title = title;
    }
    save_config(&cfg);
    Ok(cfg)
}

fn ensure_valid_access_token(cfg: &mut YouTubeOAuthConfig) -> Result<String> {
    if !cfg.access_token.is_empty() && now_unix() < cfg.expires_at {
        return Ok(cfg.access_token.clone());
    }
    if cfg.refresh_token.trim().is_empty() {
        return Err(anyhow!("Belum login Google."));
    }
    let client_id = cfg.effective_client_id();
    if client_id.is_empty() {
        return Err(anyhow!("Client ID Google OAuth belum diisi."));
    }
    let client_secret = cfg.effective_client_secret();
    let mut form = format!(
        "refresh_token={}&client_id={}&grant_type=refresh_token",
        url_encode(&cfg.refresh_token),
        url_encode(&client_id),
    );
    if !client_secret.is_empty() {
        form.push_str(&format!("&client_secret={}", url_encode(&client_secret)));
    }
    let (status, body) = winhttp_request(
        "POST",
        "oauth2.googleapis.com",
        "/token",
        "Content-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\n",
        Some(form.as_bytes()),
    )?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("Refresh token Google gagal (HTTP {status})."));
    }
    let json: Value = serde_json::from_slice(&body)?;
    let tok = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("access_token tidak ditemukan saat refresh."))?;
    let expires_in = json.get("expires_in").and_then(|v| v.as_u64()).unwrap_or(3600);
    cfg.access_token = tok.to_string();
    cfg.expires_at = now_unix() + expires_in.saturating_sub(60);
    save_config(cfg);
    Ok(cfg.access_token.clone())
}

fn fetch_channel_info(access_token: &str) -> Result<(String, String)> {
    let hdr = format!("Authorization: Bearer {access_token}\r\nAccept: application/json\r\n");
    let (status, body) = winhttp_request(
        "GET",
        "www.googleapis.com",
        "/youtube/v3/channels?part=snippet&mine=true",
        &hdr,
        None,
    )?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("HTTP {status}"));
    }
    let json: Value = serde_json::from_slice(&body)?;
    let first = json
        .get("items")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());
    let id = first
        .and_then(|i| i.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title = first
        .and_then(|i| i.get("snippet"))
        .and_then(|s| s.get("title"))
        .and_then(|t| t.as_str())
        .unwrap_or("YouTube")
        .to_string();
    Ok((id, title))
}

/// Resolves the best YouTube live-chat target (active broadcast URL if live,
/// otherwise the signed-in channel's live URL).
#[allow(dead_code)]
pub fn fetch_live_chat_target() -> Result<String> {
    let mut cfg = load_config();
    if !cfg.is_logged_in() {
        return Err(anyhow!("Belum login Google."));
    }
    let token = ensure_valid_access_token(&mut cfg)?;
    let hdr = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");

    if let Ok((status, body)) = winhttp_request(
        "GET",
        "www.googleapis.com",
        "/youtube/v3/liveBroadcasts?broadcastStatus=active&part=id",
        &hdr,
        None,
    ) && (200..300).contains(&status)
        && let Ok(json) = serde_json::from_slice::<Value>(&body)
        && let Some(vid) = json
            .get("items")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|i| i.get("id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    {
        return Ok(format!("https://www.youtube.com/watch?v={vid}"));
    }

    if cfg.channel_id.trim().is_empty()
        && let Ok((id, title)) = fetch_channel_info(&token)
    {
        cfg.channel_id = id;
        if cfg.channel_title.trim().is_empty() {
            cfg.channel_title = title;
        }
        save_config(&cfg);
    }

    if !cfg.channel_id.trim().is_empty() {
        return Ok(format!(
            "https://www.youtube.com/channel/{}/live",
            cfg.channel_id.trim()
        ));
    }
    Err(anyhow!("Channel YouTube tidak ditemukan."))
}

/// Fetches the signed-in channel's YouTube Live RTMP ingestion URL and Stream Key.
/// Returns `(server_url, stream_key)`.
pub fn fetch_stream_ingestion() -> Result<(String, String)> {
    let mut cfg = load_config();
    if !cfg.is_logged_in() {
        return Err(anyhow!("Belum login Google."));
    }
    let token = ensure_valid_access_token(&mut cfg)?;
    let hdr = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");

    let (status, body) = winhttp_request(
        "GET",
        "www.googleapis.com",
        "/youtube/v3/liveStreams?part=id,snippet,cdn&mine=true",
        &hdr,
        None,
    )?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("Gagal mengambil stream key YouTube (HTTP {status})."));
    }
    let json: Value = serde_json::from_slice(&body)?;
    let items = json
        .get("items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("Tidak ada live stream ditemukan di akun YouTube ini."))?;

    for item in items {
        let Some(info) = item.get("cdn").and_then(|c| c.get("ingestionInfo")) else {
            continue;
        };
        let url = info
            .get("rtmpsIngestionAddress")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| info.get("ingestionAddress").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();
        let key = info
            .get("streamName")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !url.is_empty() && !key.is_empty() {
            return Ok((url, key));
        }
    }

    Err(anyhow!(
        "Stream key YouTube belum ada. Buka YouTube Studio Live sekali untuk mengaktifkan live streaming."
    ))
}

fn json_escape(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"Live Stream\"".to_string())
}

fn unix_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Civil date from Unix epoch days (Howard Hinnant algorithm)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Ensures there is an active/upcoming YouTube Live broadcast bound to the channel's
/// default stream key with `enableAutoStart = true` so pushing RTMP frames actually
/// creates a visible live stream on YouTube. Returns the broadcast video ID.
pub fn ensure_broadcast_ready(title_hint: &str) -> Result<String> {
    let mut cfg = load_config();
    if !cfg.is_logged_in() {
        return Err(anyhow!("Belum login Google."));
    }
    let token = ensure_valid_access_token(&mut cfg)?;
    let hdr_get = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");
    let hdr_json = format!(
        "Authorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\n"
    );

    // 1. Find the channel's liveStream ID.
    let (st_s, body_s) = winhttp_request(
        "GET",
        "www.googleapis.com",
        "/youtube/v3/liveStreams?part=id,cdn&mine=true",
        &hdr_get,
        None,
    )?;
    if !(200..300).contains(&st_s) {
        return Err(anyhow!("Gagal membaca liveStream YouTube (HTTP {st_s})."));
    }
    let js: Value = serde_json::from_slice(&body_s)?;
    let stream_id = js
        .get("items")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| item.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
        })
        .ok_or_else(|| {
            anyhow!("Stream key YouTube belum ada. Buka YouTube Studio Live sekali.")
        })?;

    // 2. Reuse an existing active or upcoming broadcast bound to this stream if present.
    for status_filter in ["active", "upcoming"] {
        let path = format!(
            "/youtube/v3/liveBroadcasts?broadcastStatus={status_filter}&part=id,contentDetails"
        );
        if let Ok((st, body)) = winhttp_request("GET", "www.googleapis.com", &path, &hdr_get, None)
            && (200..300).contains(&st)
            && let Ok(jb) = serde_json::from_slice::<Value>(&body)
            && let Some(items) = jb.get("items").and_then(|v| v.as_array())
        {
            for item in items {
                let bound = item
                    .get("contentDetails")
                    .and_then(|c| c.get("boundStreamId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if bound == stream_id
                    && let Some(bid) = item.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
                {
                    return Ok(bid.to_string());
                }
            }
        }
    }

    // 3. Create a new public broadcast with auto-start/auto-stop enabled.
    let title = if !title_hint.trim().is_empty() {
        title_hint.trim().to_string()
    } else if !cfg.channel_title.trim().is_empty() {
        format!("Live Stream {}", cfg.channel_title.trim())
    } else {
        "Live Stream".to_string()
    };
    let start_iso = unix_to_rfc3339(now_unix() + 10);
    let payload = format!(
        r#"{{"snippet":{{"title":{},"scheduledStartTime":{}}},"status":{{"privacyStatus":"public"}},"contentDetails":{{"enableAutoStart":true,"enableAutoStop":true}}}}"#,
        json_escape(&title),
        json_escape(&start_iso),
    );
    let (st_c, body_c) = winhttp_request(
        "POST",
        "www.googleapis.com",
        "/youtube/v3/liveBroadcasts?part=snippet,status,contentDetails",
        &hdr_json,
        Some(payload.as_bytes()),
    )?;
    if !(200..300).contains(&st_c) {
        let snippet = String::from_utf8_lossy(&body_c);
        return Err(anyhow!(
            "Gagal membuat siaran YouTube (HTTP {st_c}): {}",
            snippet.chars().take(120).collect::<String>()
        ));
    }
    let jc: Value = serde_json::from_slice(&body_c)?;
    let broadcast_id = jc
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("ID siaran YouTube kosong."))?
        .to_string();

    // 4. Bind the new broadcast to the channel's stream key.
    let bind_path = format!(
        "/youtube/v3/liveBroadcasts/bind?id={}&part=id,contentDetails&streamId={}",
        url_encode(&broadcast_id),
        url_encode(&stream_id),
    );
    let (st_b, body_b) =
        winhttp_request("POST", "www.googleapis.com", &bind_path, &hdr_get, Some(&[]))?;
    if !(200..300).contains(&st_b) {
        let snippet = String::from_utf8_lossy(&body_b);
        return Err(anyhow!(
            "Gagal mengaitkan stream key YouTube (HTTP {st_b}): {}",
            snippet.chars().take(120).collect::<String>()
        ));
    }
    Ok(broadcast_id)
}

/// Starts a lightweight native Rust background poller that reads real YouTube Live Chat
/// messages via the official YouTube Data API v3 (`liveChat/messages`) using the user's
/// Google OAuth token. Zero cookies, zero Python, zero WebView RAM.
pub fn spawn_live_chat_poller(
    buffer: Arc<parking_lot::Mutex<crate::streamer::LiveChatBuffer>>,
    status_out: Arc<parking_lot::Mutex<String>>,
    stop_flag: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::collections::HashSet;
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut live_chat_id: Option<String> = None;
        let mut page_token: Option<String> = None;
        let mut is_first_page = true;

        *status_out.lock() = "YT: Mencari live aktif...".to_string();

        while !stop_flag.load(Ordering::Relaxed) {
            let mut cfg = load_config();
            if !cfg.is_logged_in() {
                *status_out.lock() = "YT: Login dulu".to_string();
                break;
            }
            let Ok(token) = ensure_valid_access_token(&mut cfg) else {
                *status_out.lock() = "YT: Token perlu login ulang".to_string();
                break;
            };
            let hdr = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");

            if live_chat_id.is_none() {
                let mut found: Option<String> = None;
                for st_filter in ["active", "upcoming"] {
                    let path = format!(
                        "/youtube/v3/liveBroadcasts?broadcastStatus={st_filter}&part=snippet"
                    );
                    if let Ok((st, body)) = winhttp_request("GET", "www.googleapis.com", &path, &hdr, None)
                        && (200..300).contains(&st)
                        && let Ok(json) = serde_json::from_slice::<Value>(&body)
                        && let Some(items) = json.get("items").and_then(|v| v.as_array())
                    {
                        for item in items {
                            if let Some(cid) = item
                                .get("snippet")
                                .and_then(|s| s.get("liveChatId"))
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                found = Some(cid.to_string());
                                break;
                            }
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                if let Some(cid) = found {
                    live_chat_id = Some(cid);
                    page_token = None;
                    is_first_page = true;
                    *status_out.lock() = "YT: Terhubung".to_string();
                } else {
                    *status_out.lock() = "YT: Standby (belum live)".to_string();
                    for _ in 0..50 {
                        if stop_flag.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    continue;
                }
            }

            let Some(ref cid) = live_chat_id else {
                continue;
            };
            let mut path = format!(
                "/youtube/v3/liveChat/messages?liveChatId={}&part=snippet,authorDetails&maxResults=200",
                url_encode(cid)
            );
            if let Some(ref pt) = page_token {
                path.push_str(&format!("&pageToken={}", url_encode(pt)));
            }

            let mut wait_ms: u64 = 1500;
            match winhttp_request("GET", "www.googleapis.com", &path, &hdr, None) {
                Ok((st, body)) if (200..300).contains(&st) => {
                    if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                        *status_out.lock() = "YT: Terhubung".to_string();
                        if let Some(ms) = json.get("pollingIntervalMillis").and_then(|v| v.as_u64()) {
                            wait_ms = ms.clamp(1200, 4000);
                        }
                        if let Some(next_pt) = json
                            .get("nextPageToken")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            page_token = Some(next_pt.to_string());
                        }
                        if let Some(items) = json.get("items").and_then(|v| v.as_array()) {
                            let mut buf = buffer.lock();
                            for item in items {
                                let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                if !id.is_empty() && !seen_ids.insert(id.to_string()) {
                                    continue;
                                }
                                if seen_ids.len() > 2000 {
                                    seen_ids.clear();
                                    if !id.is_empty() {
                                        seen_ids.insert(id.to_string());
                                    }
                                }
                                // Push existing recent chat messages even on first poll so user sees live messages right away.
                                let text = item
                                    .get("snippet")
                                    .and_then(|s| s.get("displayMessage"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim();
                                if text.is_empty() {
                                    continue;
                                }
                                let author_raw = item
                                    .get("authorDetails")
                                    .and_then(|a| a.get("displayName"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("YouTube");
                                if !is_first_page || items.len() <= 20 {
                                    buf.push(crate::streamer::ChatMessage {
                                        platform: crate::streamer::StreamPlatform::YouTube,
                                        author: crate::streamer::format_handle(author_raw),
                                        text: text.chars().take(280).collect(),
                                    });
                                }
                            }
                            if is_first_page {
                                is_first_page = false;
                            }
                        }
                    }
                }
                Ok((403 | 404, _)) => {
                    // Broadcast ended or chat disabled -> re-scan for next active broadcast calmly.
                    live_chat_id = None;
                    page_token = None;
                    *status_out.lock() = "YT: Standby (menunggu live)".to_string();
                    wait_ms = 5000;
                }
                Ok((st, _)) => {
                    *status_out.lock() = format!("YT: Standby (HTTP {st})");
                    wait_ms = 5000;
                }
                Err(_) => {
                    *status_out.lock() = "YT: Standby (jaringan)".to_string();
                    wait_ms = 5000;
                }
            }

            let ticks = (wait_ms / 100).max(1);
            for _ in 0..ticks {
                if stop_flag.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    })
}

/// Ends all currently active YouTube Live broadcasts on the signed-in channel.
/// Returns the number of broadcasts transitioned to `complete`.
pub fn stop_active_broadcasts() -> Result<usize> {
    let mut cfg = load_config();
    if !cfg.is_logged_in() {
        return Err(anyhow!("Belum login Google."));
    }
    let token = ensure_valid_access_token(&mut cfg)?;
    let hdr = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");

    let (status, body) = winhttp_request(
        "GET",
        "www.googleapis.com",
        "/youtube/v3/liveBroadcasts?broadcastStatus=active&part=id,status",
        &hdr,
        None,
    )?;
    if !(200..300).contains(&status) {
        return Err(anyhow!("Gagal cek live aktif YouTube (HTTP {status})."));
    }
    let json: Value = serde_json::from_slice(&body)?;
    let ids: Vec<String> = json
        .get("items")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut ended = 0usize;
    for id in ids {
        let path = format!(
            "/youtube/v3/liveBroadcasts/transition?broadcastStatus=complete&id={}&part=id,status",
            url_encode(&id)
        );
        let (st, _) = winhttp_request("POST", "www.googleapis.com", &path, &hdr, Some(&[]))?;
        if (200..300).contains(&st) {
            ended += 1;
        }
    }
    Ok(ended)
}

// ---------------------------------------------------------------------------
// Minimal dynamically loaded WinHTTP HTTPS client (0 KB idle RAM)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn winhttp_request(
    method: &str,
    host: &str,
    path_and_query: &str,
    extra_headers: &str,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    type HInternet = *mut c_void;
    type WinHttpOpenFn =
        unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> HInternet;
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

        let ua = wide("ScreenX/1.0");
        let h_session = open(
            ua.as_ptr(),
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
    _extra_headers: &str,
    _body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    Err(anyhow!("Fitur ini hanya tersedia di Windows."))
}
