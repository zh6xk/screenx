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
const MAX_YT_HTML_BYTES: usize = 3 * 1024 * 1024;
const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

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
    #[serde(default)]
    pub cached_rtmp_url: String,
    #[serde(default)]
    pub cached_stream_key: String,
    /// When false (default = OBS 0-quota mode), pushes straight to the persistent YouTube
    /// stream key without calling `liveBroadcasts` create/bind/transition APIs (~154 units/stream).
    #[serde(default)]
    pub auto_broadcast_api: bool,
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
    cfg.cached_rtmp_url.clear();
    cfg.cached_stream_key.clear();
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
        let body_str = String::from_utf8_lossy(&body);
        if body_str.contains("quotaExceeded") {
            return Err(anyhow!(
                "Daily YouTube API quota exceeded (resets 15:00 WIB). Paste your Stream Key manually from YouTube Studio."
            ));
        }
        return Err(anyhow!("Failed to fetch YouTube stream key (HTTP {status})."));
    }
    let json: Value = serde_json::from_slice(&body)?;
    let items = json
        .get("items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("No live stream found on this YouTube account."))?;

    for item in items {
        let Some(info) = item.get("cdn").and_then(|c| c.get("ingestionInfo")) else {
            continue;
        };
        // Prefer standard `rtmp://` (`ingestionAddress`) to match StreamPlatform::YouTube and
        // avoid FFmpeg Schannel TLS hostname mismatches on `rtmps://a.rtmp.youtube.com`.
        let url = info
            .get("ingestionAddress")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| info.get("rtmpsIngestionAddress").and_then(|v| v.as_str()))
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
            cfg.cached_rtmp_url = url.clone();
            cfg.cached_stream_key = key.clone();
            save_config(&cfg);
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
        if String::from_utf8_lossy(&body_s).contains("quotaExceeded") {
            return Err(anyhow!(
                "Daily YouTube API quota exceeded (resets 15:00 WIB). Paste your Stream Key manually from YouTube Studio."
            ));
        }
        return Err(anyhow!("Failed to read YouTube liveStream (HTTP {st_s})."));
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
        if snippet.contains("quotaExceeded") {
            return Err(anyhow!(
                "Daily YouTube API quota exceeded (resets 15:00 WIB). Start your broadcast from YouTube Studio instead."
            ));
        }
        return Err(anyhow!(
            "Failed to create YouTube broadcast (HTTP {st_c}): {}",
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

fn extract_json_str_after(haystack: &str, needle: &str) -> Option<String> {
    let pos = haystack.find(needle)?;
    let rest = &haystack[pos + needle.len()..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn extract_youtube_video_id_from_html(html: &str) -> Option<String> {
    for needle in [
        "\"canonicalUrl\":\"https://www.youtube.com/watch?v=",
        "<link rel=\"canonical\" href=\"https://www.youtube.com/watch?v=",
        "\"videoId\":\"",
    ] {
        if let Some(val) = extract_json_str_after(html, needle) {
            let vid: String = val.chars().take(11).collect();
            if vid.len() == 11
                && vid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Some(vid);
            }
        }
    }
    None
}

fn extract_innertube_chat_params(html: &str) -> (Option<String>, Option<String>) {
    let api_key = extract_json_str_after(html, "\"INNERTUBE_API_KEY\":\"");
    let continuation = html
        .find("\"liveChatRenderer\"")
        .and_then(|pos| {
            let end = (pos + 4096).min(html.len());
            let mut slice_end = end;
            while slice_end > pos && !html.is_char_boundary(slice_end) {
                slice_end -= 1;
            }
            extract_json_str_after(&html[pos..slice_end], "\"continuation\":\"")
        })
        .or_else(|| {
            if html.contains("liveChatContinuation") || html.contains("live_chat") {
                extract_json_str_after(html, "\"continuation\":\"")
            } else {
                None
            }
        });
    (api_key, continuation)
}

fn youtube_text_from_runs(runs: &[Value]) -> String {
    let mut out = String::new();
    for r in runs {
        if let Some(t) = r.get("text").and_then(|v| v.as_str()) {
            out.push_str(t);
        } else if let Some(emoji) = r.get("emoji") {
            if let Some(sc) = emoji
                .get("shortcuts")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
            {
                out.push_str(sc);
            } else if let Some(eid) = emoji.get("emojiId").and_then(|v| v.as_str()) {
                out.push_str(eid);
            }
        }
    }
    out.trim().to_string()
}

struct InnerTubeChatBatch {
    messages: Vec<crate::streamer::ChatMessage>,
    next: Option<(String, u64)>,
}

fn extract_youtube_viewers_from_html(html: &str) -> Option<u64> {
    for needle in [r#""concurrentViewers":""#, r#""concurrentViewers":"#] {
        if let Some(pos) = html.find(needle) {
            let rest = &html[pos + needle.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u64>() {
                return Some(n);
            }
        }
    }
    None
}

fn extract_viewers_from_updated_metadata(json: &Value) -> Option<u64> {
    let actions = json.get("actions")?.as_array()?;
    for act in actions {
        let vc = act
            .get("updateViewershipAction")
            .and_then(|a| a.get("viewCount"))
            .and_then(|v| v.get("videoViewCountRenderer"));
        if let Some(r) = vc {
            if let Some(raw) = r.get("originalViewCount").and_then(|v| v.as_str()) {
                let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = digits.parse::<u64>() {
                    return Some(n);
                }
            }
            if let Some(runs) = r
                .get("viewCount")
                .and_then(|v| v.get("runs"))
                .and_then(|v| v.as_array())
            {
                let txt = youtube_text_from_runs(runs);
                let digits: String = txt.chars().filter(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = digits.parse::<u64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn parse_innertube_chat_response(
    json: &Value,
    seen_ids: &mut std::collections::HashSet<String>,
    is_first_page: bool,
) -> Option<InnerTubeChatBatch> {
    let lc = json
        .get("continuationContents")
        .and_then(|c| c.get("liveChatContinuation"))?;

    let mut msgs = Vec::new();
    if let Some(actions) = lc.get("actions").and_then(|v| v.as_array()) {
        let show_backlog = !is_first_page || actions.len() <= 20;
        for act in actions {
            let Some(item_wrap) = act.get("addChatItemAction").and_then(|a| a.get("item")) else {
                continue;
            };
            let (kind, item, default_text, badge) =
                if let Some(r) = item_wrap.get("liveChatTextMessageRenderer") {
                    (crate::streamer::ChatEventKind::Chat, r, "", None)
                } else if let Some(r) = item_wrap.get("liveChatPaidMessageRenderer") {
                    let amt = r
                        .get("purchaseAmountText")
                        .and_then(|v| v.get("simpleText"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    (
                        crate::streamer::ChatEventKind::Gift,
                        r,
                        "Super Chat",
                        amt.or_else(|| Some("Super Chat".to_string())),
                    )
                } else if let Some(r) = item_wrap.get("liveChatPaidStickerRenderer") {
                    let amt = r
                        .get("purchaseAmountText")
                        .and_then(|v| v.get("simpleText"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    (
                        crate::streamer::ChatEventKind::Gift,
                        r,
                        "Super Sticker",
                        amt.or_else(|| Some("Super Sticker".to_string())),
                    )
                } else if let Some(r) = item_wrap.get("liveChatMembershipItemRenderer") {
                    (
                        crate::streamer::ChatEventKind::Member,
                        r,
                        "joined membership",
                        Some("Member".to_string()),
                    )
                } else {
                    continue;
                };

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
            if !show_backlog {
                continue;
            }

            let runs = item
                .get("message")
                .and_then(|m| m.get("runs"))
                .and_then(|v| v.as_array())
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            let mut text = youtube_text_from_runs(runs);
            if text.is_empty() && kind == crate::streamer::ChatEventKind::Member {
                let sub_runs = item
                    .get("headerSubtext")
                    .and_then(|m| m.get("runs"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.as_slice())
                    .unwrap_or(&[]);
                text = youtube_text_from_runs(sub_runs);
                if text.is_empty() {
                    text = item
                        .get("headerSubtext")
                        .and_then(|m| m.get("simpleText"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                }
            }
            if text.is_empty() {
                if kind == crate::streamer::ChatEventKind::Chat {
                    continue;
                }
                text = default_text.to_string();
            }
            let author_raw = item
                .get("authorName")
                .and_then(|a| a.get("simpleText"))
                .and_then(|v| v.as_str())
                .unwrap_or("YouTube");
            msgs.push(crate::streamer::ChatMessage {
                platform: crate::streamer::StreamPlatform::YouTube,
                kind,
                author: crate::streamer::format_handle(author_raw),
                text: text.chars().take(280).collect(),
                badge,
            });
        }
    }

    let mut next_cont: Option<(String, u64)> = None;
    if let Some(conts) = lc.get("continuations").and_then(|v| v.as_array()) {
        for c in conts {
            for k in [
                "invalidationContinuationData",
                "timedContinuationData",
                "liveChatReplayContinuationData",
            ] {
                if let Some(obj) = c.get(k)
                    && let Some(tok) = obj
                        .get("continuation")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                {
                    let wait_ms = obj
                        .get("timeoutMs")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(2000)
                        .clamp(1500, 5000);
                    next_cont = Some((tok.to_string(), wait_ms));
                    break;
                }
            }
            if next_cont.is_some() {
                break;
            }
        }
    }

    Some(InnerTubeChatBatch {
        messages: msgs,
        next: next_cont,
    })
}

fn sleep_interruptible(ms: u64, stop_flag: &AtomicBool) -> bool {
    let ticks = (ms / 100).max(1);
    for _ in 0..ticks {
        if stop_flag.load(Ordering::Relaxed) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Starts a pure-Rust zero-quota YouTube Live Chat poller using YouTube's public InnerTube
/// web endpoint over `winhttp.dll`. Zero YouTube Data API v3 quota, zero Python, zero WebView.
pub fn spawn_live_chat_poller(
    buffer: Arc<parking_lot::Mutex<crate::streamer::LiveChatBuffer>>,
    status_out: Arc<parking_lot::Mutex<String>>,
    stop_flag: Arc<AtomicBool>,
    target_hint: Option<String>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::collections::HashSet;
        let mut seen_ids: HashSet<String> = HashSet::new();
        let web_get_hdrs =
            "Accept: text/html,application/xhtml+xml\r\nAccept-Language: en-US,en;q=0.9\r\nAccept-Encoding: identity\r\nCookie: SOCS=CAI\r\n";
        let web_post_hdrs =
            "Content-Type: application/json\r\nAccept: application/json\r\nAccept-Encoding: identity\r\nOrigin: https://www.youtube.com\r\n";

        *status_out.lock() = "YT: Mencari live aktif...".to_string();

        while !stop_flag.load(Ordering::Relaxed) {
            // Resolve channel live path (UC... channel_id or @handle) using 0 API quota.
            let mut live_path: Option<String> = None;
            if let Some(ref hint) = target_hint {
                let h = hint.trim();
                if h.starts_with("UC") && h.len() == 24 {
                    live_path = Some(format!("/channel/{h}/live"));
                } else if h.starts_with('@') {
                    live_path = Some(format!("/{h}/live"));
                }
            }
            if live_path.is_none() {
                let mut cfg = load_config();
                if cfg.channel_id.trim().is_empty()
                    && cfg.is_logged_in()
                    && let Ok(tok) = ensure_valid_access_token(&mut cfg)
                    && let Ok((id, title)) = fetch_channel_info(&tok)
                    && !id.is_empty()
                {
                    cfg.channel_id = id;
                    if cfg.channel_title.trim().is_empty() {
                        cfg.channel_title = title;
                    }
                    save_config(&cfg);
                }
                let cid = cfg.channel_id.trim();
                if cid.starts_with("UC") {
                    live_path = Some(format!("/channel/{cid}/live"));
                }
            }

            let Some(channel_live_path) = live_path else {
                *status_out.lock() = "YT: Login dulu".to_string();
                return;
            };

            let Ok((st, body)) = winhttp_request_with_opts(
                "GET",
                "www.youtube.com",
                &channel_live_path,
                WEB_USER_AGENT,
                web_get_hdrs,
                None,
                MAX_YT_HTML_BYTES,
            ) else {
                *status_out.lock() = "YT: Standby (jaringan)".to_string();
                if sleep_interruptible(8000, &stop_flag) {
                    return;
                }
                continue;
            };
            if !(200..300).contains(&st) {
                *status_out.lock() = format!("YT: Standby (HTTP {st})");
                if sleep_interruptible(12_000, &stop_flag) {
                    return;
                }
                continue;
            }

            let html = String::from_utf8_lossy(&body);
            let is_live = html.contains("\"isLiveNow\":true")
                || html.contains("\"isLive\":true")
                || html.contains("\"liveChatRenderer\"");
            if !is_live {
                *status_out.lock() = "YT: Standby (belum live)".to_string();
                if sleep_interruptible(12_000, &stop_flag) {
                    return;
                }
                continue;
            }

            let vid_opt = extract_youtube_video_id_from_html(&html);
            if let Some(v) = extract_youtube_viewers_from_html(&html) {
                buffer
                    .lock()
                    .set_viewers(crate::streamer::StreamPlatform::YouTube, v);
            }
            let (mut api_key, mut continuation) = extract_innertube_chat_params(&html);
            if continuation.is_none()
                && let Some(ref vid) = vid_opt
                && let Ok((cst, cbody)) = winhttp_request_with_opts(
                    "GET",
                    "www.youtube.com",
                    &format!("/live_chat?v={vid}"),
                    WEB_USER_AGENT,
                    web_get_hdrs,
                    None,
                    MAX_YT_HTML_BYTES,
                )
                && (200..300).contains(&cst)
            {
                let chtml = String::from_utf8_lossy(&cbody);
                let (k2, c2) = extract_innertube_chat_params(&chtml);
                if api_key.is_none() {
                    api_key = k2;
                }
                continuation = c2;
            }

            let (Some(key), Some(mut cont)) = (api_key, continuation) else {
                *status_out.lock() = "YT: Chat belum aktif, cek lagi...".to_string();
                if sleep_interruptible(8000, &stop_flag) {
                    return;
                }
                continue;
            };

            *status_out.lock() = "YT: Terhubung".to_string();
            let mut is_first_page = true;
            let mut last_viewer_poll = std::time::Instant::now() - Duration::from_secs(15);
            let api_path = format!("/youtubei/v1/live_chat/get_live_chat?key={}", url_encode(&key));
            let meta_path = format!("/youtubei/v1/updated_metadata?key={}", url_encode(&key));

            while !stop_flag.load(Ordering::Relaxed) {
                if let Some(ref vid) = vid_opt
                    && last_viewer_poll.elapsed() >= Duration::from_secs(15)
                {
                    last_viewer_poll = std::time::Instant::now();
                    let meta_payload = format!(
                        r#"{{"context":{{"client":{{"clientName":"WEB","clientVersion":"2.20250101.00.00"}}}},"videoId":{}}}"#,
                        json_escape(vid),
                    );
                    if let Ok((mst, mbody)) = winhttp_request_with_opts(
                        "POST",
                        "www.youtube.com",
                        &meta_path,
                        WEB_USER_AGENT,
                        web_post_hdrs,
                        Some(meta_payload.as_bytes()),
                        64 * 1024,
                    ) && (200..300).contains(&mst)
                        && let Ok(mjson) = serde_json::from_slice::<Value>(&mbody)
                        && let Some(cnt) = extract_viewers_from_updated_metadata(&mjson)
                    {
                        buffer
                            .lock()
                            .set_viewers(crate::streamer::StreamPlatform::YouTube, cnt);
                    }
                }
                let payload = format!(
                    r#"{{"context":{{"client":{{"clientName":"WEB","clientVersion":"2.20250101.00.00"}}}},"continuation":{}}}"#,
                    json_escape(&cont),
                );
                match winhttp_request_with_opts(
                    "POST",
                    "www.youtube.com",
                    &api_path,
                    WEB_USER_AGENT,
                    web_post_hdrs,
                    Some(payload.as_bytes()),
                    MAX_HTTP_BYTES,
                ) {
                    Ok((pst, pbody)) if (200..300).contains(&pst) => {
                        let Ok(json) = serde_json::from_slice::<Value>(&pbody) else {
                            break;
                        };
                        let Some(batch) =
                            parse_innertube_chat_response(&json, &mut seen_ids, is_first_page)
                        else {
                            *status_out.lock() = "YT: Live selesai".to_string();
                            break;
                        };
                        is_first_page = false;
                        if !batch.messages.is_empty() {
                            let mut buf = buffer.lock();
                            for m in batch.messages {
                                buf.push(m);
                            }
                        }
                        let Some((next_tok, wait_ms)) = batch.next else {
                            break;
                        };
                        cont = next_tok;
                        if sleep_interruptible(wait_ms, &stop_flag) {
                            return;
                        }
                    }
                    Ok((pst, _)) => {
                        *status_out.lock() = format!("YT: Reconnect (HTTP {pst})");
                        if sleep_interruptible(6000, &stop_flag) {
                            return;
                        }
                        break;
                    }
                    Err(_) => {
                        *status_out.lock() = "YT: Standby (jaringan)".to_string();
                        if sleep_interruptible(6000, &stop_flag) {
                            return;
                        }
                        break;
                    }
                }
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
    winhttp_request_with_opts(
        method,
        host,
        path_and_query,
        "ScreenX/1.0",
        extra_headers,
        body,
        MAX_HTTP_BYTES,
    )
}

#[cfg(windows)]
fn winhttp_request_with_opts(
    method: &str,
    host: &str,
    path_and_query: &str,
    user_agent: &str,
    extra_headers: &str,
    body: Option<&[u8]>,
    max_bytes: usize,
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

        let ua = wide(user_agent);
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
            if out.len() + chunk_len > max_bytes {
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

#[cfg(not(windows))]
fn winhttp_request_with_opts(
    _method: &str,
    _host: &str,
    _path_and_query: &str,
    _user_agent: &str,
    _extra_headers: &str,
    _body: Option<&[u8]>,
    _max_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    Err(anyhow!("Fitur ini hanya tersedia di Windows."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_innertube_extract_and_parse_chat() {
        let html = r#"{"INNERTUBE_API_KEY":"AIzaTestKey123","liveChatRenderer":{"continuations":[{"reloadContinuationData":{"continuation":"CONT_INIT_1"}}]},"videoId":"dQw4w9WgXcQ","concurrentViewers":"428"}"#;
        let (key, cont) = extract_innertube_chat_params(html);
        assert_eq!(key.as_deref(), Some("AIzaTestKey123"));
        assert_eq!(cont.as_deref(), Some("CONT_INIT_1"));
        assert_eq!(
            extract_youtube_video_id_from_html(html).as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(extract_youtube_viewers_from_html(html), Some(428));

        let resp: Value = serde_json::json!({
            "continuationContents": {
                "liveChatContinuation": {
                    "actions": [
                        {
                            "addChatItemAction": {
                                "item": {
                                    "liveChatTextMessageRenderer": {
                                        "id": "msg-1",
                                        "authorName": {"simpleText": "@Ibra"},
                                        "message": {
                                            "runs": [
                                                {"text": "mantap "},
                                                {"emoji": {"shortcuts": [":fire:"]}}
                                            ]
                                        }
                                    }
                                }
                            }
                        },
                        {
                            "addChatItemAction": {
                                "item": {
                                    "liveChatPaidMessageRenderer": {
                                        "id": "sc-1",
                                        "authorName": {"simpleText": "Sultan"},
                                        "purchaseAmountText": {"simpleText": "Rp 100.000"},
                                        "message": {"runs": [{"text": "gas bang!"}]}
                                    }
                                }
                            }
                        },
                        {
                            "addChatItemAction": {
                                "item": {
                                    "liveChatMembershipItemRenderer": {
                                        "id": "mem-1",
                                        "authorName": {"simpleText": "Dina"},
                                        "headerSubtext": {"runs": [{"text": "Welcome to VIP!"}]}
                                    }
                                }
                            }
                        }
                    ],
                    "continuations": [
                        {"timedContinuationData": {"continuation": "CONT_NEXT_2", "timeoutMs": 2500}}
                    ]
                }
            }
        });
        let mut seen = HashSet::new();
        let batch = parse_innertube_chat_response(&resp, &mut seen, true).unwrap();
        assert_eq!(batch.messages.len(), 3);
        assert_eq!(batch.messages[0].kind, crate::streamer::ChatEventKind::Chat);
        assert_eq!(batch.messages[0].author, "Ibra");
        assert_eq!(batch.messages[0].text, "mantap :fire:");
        assert_eq!(batch.messages[1].kind, crate::streamer::ChatEventKind::Gift);
        assert_eq!(batch.messages[1].badge.as_deref(), Some("Rp 100.000"));
        assert_eq!(batch.messages[1].text, "gas bang!");
        assert_eq!(batch.messages[2].kind, crate::streamer::ChatEventKind::Member);
        assert_eq!(batch.messages[2].badge.as_deref(), Some("Member"));
        assert_eq!(batch.messages[2].text, "Welcome to VIP!");
        assert_eq!(batch.next, Some(("CONT_NEXT_2".to_string(), 2500)));

        let meta_resp: Value = serde_json::json!({
            "actions": [{
                "updateViewershipAction": {
                    "viewCount": {
                        "videoViewCountRenderer": {
                            "originalViewCount": "512"
                        }
                    }
                }
            }]
        });
        assert_eq!(extract_viewers_from_updated_metadata(&meta_resp), Some(512));

        // Duplicate ID is ignored on replay
        let batch2 = parse_innertube_chat_response(&resp, &mut seen, false).unwrap();
        assert!(batch2.messages.is_empty());
    }

    #[test]
    fn test_oauth_config_cache_defaults_backward_compat() {
        let legacy = r#"{"refresh_token":"rt","channel_id":"UC1234567890123456789012"}"#;
        let cfg: YouTubeOAuthConfig = serde_json::from_str(legacy).unwrap();
        assert!(cfg.is_logged_in());
        assert_eq!(cfg.cached_rtmp_url, "");
        assert_eq!(cfg.cached_stream_key, "");
        assert!(!cfg.auto_broadcast_api);
    }
}
