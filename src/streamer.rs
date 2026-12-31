//! Multi-stream RTMP / RTMPS live streaming engine (YouTube Live, TikTok Live, Custom RTMP)
//! plus a lightweight fixed-size Live Chat ring buffer (no WebView / Chromium).
//!
//! Uses ScreenX's bundled FFmpeg CLI (`bin/ffmpeg.exe`) with two loopback TCP
//! inputs (raw YUV420p video + 48 kHz stereo s16le PCM audio).
//! - Single target: pushes directly with `-f flv`.
//! - Multiple targets (multi-streaming): encodes **once** and fans out via FFmpeg's
//!   `-f tee` muxer with `onfail=ignore`, so extra platforms add near-zero CPU/RAM.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, bounded};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::audio::AudioPlayer;
use crate::recorder::{
    MicCaptureHandle, MicNoiseGate, ResolvedEncoder, blit_yuv_to_i420_canvas,
    compute_even_record_dims, fill_i420_bg, mix_phone_and_mic_chunk, resolve_encoder,
    resolve_ffmpeg_exe, rotation_to_u8, start_mic_capture, u8_to_rotation,
};
use crate::state::{FrameStore, RecordEncoderMode, RecordMicMode, Rotation, YuvVideoFrame};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum chat messages kept in memory so RAM usage stays tiny.
pub const MAX_CHAT_MESSAGES: usize = 50;

/// Default loopback TCP port for the unified live-chat JSON listener.
pub const DEFAULT_CHAT_PORT: u16 = 17888;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StreamPlatform {
    #[default]
    YouTube,
    TikTok,
    Custom,
}

impl StreamPlatform {
    pub fn label(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube Live",
            Self::TikTok => "TikTok Live",
            Self::Custom => "Custom RTMP",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::YouTube => "YT",
            Self::TikTok => "TT",
            Self::Custom => "RTMP",
        }
    }

    pub fn default_server_url(self) -> &'static str {
        match self {
            // Standard YouTube RTMP ingest avoids Schannel/TLS cert hostname mismatches seen with rtmps://a.rtmp.youtube.com
            Self::YouTube => "rtmp://a.rtmp.youtube.com/live2",
            Self::TikTok => "",
            Self::Custom => "",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamTarget {
    pub platform: StreamPlatform,
    pub server_url: String,
    pub stream_key: String,
    pub enabled: bool,
}

impl StreamTarget {
    pub fn new(platform: StreamPlatform, enabled: bool) -> Self {
        Self {
            platform,
            server_url: platform.default_server_url().to_string(),
            stream_key: String::new(),
            enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamStatus {
    Offline,
    Connecting,
    Live,
    Reconnecting { attempt: u8 },
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StreamResolution {
    Source,
    P720,
    #[default]
    P1080,
    P1440,
}

impl StreamResolution {
    pub const ALL: [Self; 4] = [Self::Source, Self::P720, Self::P1080, Self::P1440];

    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "Asli (Source)",
            Self::P720 => "720p HD",
            Self::P1080 => "1080p FHD",
            Self::P1440 => "1440p QHD",
        }
    }

    pub fn max_long_edge(self) -> usize {
        match self {
            Self::Source => usize::MAX,
            Self::P720 => 1280,
            Self::P1080 => 1920,
            Self::P1440 => 2560,
        }
    }
}

/// Computes a standard broadcast canvas matching the current orientation
/// (`1920×1080` landscape or `1080×1920` portrait) so YouTube and TikTok
/// recognize true 720p/1080p/1440p instead of downgrading non-standard ultrawide
/// heights like `1920×886`.
pub fn stream_canvas_dims(raw_w: usize, raw_h: usize, res: StreamResolution) -> (usize, usize) {
    let portrait = raw_h > raw_w;
    match res {
        StreamResolution::Source => compute_even_record_dims(raw_w, raw_h, usize::MAX),
        StreamResolution::P720 => {
            if portrait {
                (720, 1280)
            } else {
                (1280, 720)
            }
        }
        StreamResolution::P1080 => {
            if portrait {
                (1080, 1920)
            } else {
                (1920, 1080)
            }
        }
        StreamResolution::P1440 => {
            if portrait {
                (1440, 2560)
            } else {
                (2560, 1440)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetHealth {
    Connecting,
    Healthy,
    Slow,
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct LiveStreamHealthSnapshot {
    pub bitrate_kbps: u32,
    pub fps: f32,
    pub dropped_frames: u64,
    pub speed: f32,
    pub targets: Vec<(StreamPlatform, TargetHealth)>,
}

#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub targets: Vec<StreamTarget>,
    pub width: usize,
    pub height: usize,
    pub rotation: Rotation,
    pub resolution: StreamResolution,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub encoder_mode: RecordEncoderMode,
    pub mic_mode: RecordMicMode,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            targets: vec![
                StreamTarget::new(StreamPlatform::YouTube, true),
                StreamTarget::new(StreamPlatform::TikTok, false),
                StreamTarget::new(StreamPlatform::Custom, false),
            ],
            width: 1280,
            height: 720,
            rotation: Rotation::Deg0,
            resolution: StreamResolution::P1080,
            fps: 60,
            video_bitrate_kbps: 9000,
            audio_bitrate_kbps: 128,
            encoder_mode: RecordEncoderMode::Auto,
            mic_mode: RecordMicMode::PhoneOnly,
        }
    }
}

/// Normalized live-chat event kind shared across YouTube and TikTok.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatEventKind {
    #[default]
    Chat,
    Join,
    Gift,
    Member,
}

/// A single lightweight live-chat entry.
#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub platform: StreamPlatform,
    pub kind: ChatEventKind,
    pub author: String,
    pub text: String,
    pub badge: Option<String>,
}

/// Fixed-capacity ring buffer for live chat messages (capped at `MAX_CHAT_MESSAGES`)
/// plus latest live viewer counts per platform.
#[derive(Debug, Default)]
pub struct LiveChatBuffer {
    messages: VecDeque<ChatMessage>,
    yt_viewers: Option<u64>,
    tt_viewers: Option<u64>,
}

impl LiveChatBuffer {
    pub fn new() -> Self {
        Self {
            messages: VecDeque::with_capacity(MAX_CHAT_MESSAGES),
            yt_viewers: None,
            tt_viewers: None,
        }
    }

    pub fn push(&mut self, msg: ChatMessage) {
        if self.messages.len() >= MAX_CHAT_MESSAGES {
            self.messages.pop_front();
        }
        self.messages.push_back(msg);
    }

    pub fn set_viewers(&mut self, platform: StreamPlatform, count: u64) {
        match platform {
            StreamPlatform::YouTube => self.yt_viewers = Some(count),
            StreamPlatform::TikTok => self.tt_viewers = Some(count),
            StreamPlatform::Custom => {}
        }
    }

    pub fn viewers(&self) -> (Option<u64>, Option<u64>) {
        (self.yt_viewers, self.tt_viewers)
    }

    pub fn clear(&mut self) {
        self.messages.clear();
        self.yt_viewers = None;
        self.tt_viewers = None;
    }

    pub fn iter(&self) -> impl Iterator<Item = &ChatMessage> {
        self.messages.iter()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn snapshot(&self) -> Vec<ChatMessage> {
        self.messages.iter().cloned().collect()
    }
}

/// Normalizes a display name cleanly without prepending `@`.
pub fn format_handle(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('@');
    if trimmed.is_empty() {
        "user".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone)]
pub enum IncomingChatEvent {
    Message(ChatMessage),
    Viewers {
        platform: StreamPlatform,
        count: u64,
    },
}

#[derive(Debug, Deserialize)]
struct IncomingChatJson {
    #[serde(default)]
    platform: String,
    #[serde(default)]
    kind: String,
    #[serde(default, alias = "author")]
    username: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    badge: String,
    #[serde(default)]
    gift: String,
    #[serde(default)]
    count: Option<u64>,
    #[serde(default)]
    amount: String,
    #[serde(default)]
    viewers: Option<u64>,
}

/// Parses one newline-delimited JSON line into a normalized `IncomingChatEvent`
/// (normal chat, join notice, gift/SuperChat, membership, or live viewer count update).
pub fn parse_chat_event_line(line: &str) -> Option<IncomingChatEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: IncomingChatJson = serde_json::from_str(trimmed).ok()?;
    let platform = match parsed.platform.trim().to_ascii_lowercase().as_str() {
        "youtube" | "yt" => StreamPlatform::YouTube,
        "tiktok" | "tt" => StreamPlatform::TikTok,
        _ => StreamPlatform::Custom,
    };
    let kind_raw = parsed.kind.trim().to_ascii_lowercase();
    if kind_raw == "viewers" || (parsed.viewers.is_some() && parsed.text.trim().is_empty()) {
        return parsed
            .viewers
            .map(|count| IncomingChatEvent::Viewers { platform, count });
    }

    let kind = match kind_raw.as_str() {
        "join" | "enter" => ChatEventKind::Join,
        "gift" | "superchat" | "supersticker" | "paid" => ChatEventKind::Gift,
        "member" | "membership" | "sponsor" => ChatEventKind::Member,
        _ => ChatEventKind::Chat,
    };

    let badge = if !parsed.badge.trim().is_empty() {
        Some(parsed.badge.trim().chars().take(64).collect())
    } else if !parsed.amount.trim().is_empty() {
        Some(parsed.amount.trim().chars().take(64).collect())
    } else if !parsed.gift.trim().is_empty() {
        let g = parsed.gift.trim();
        let label = match parsed.count {
            Some(c) if c > 1 => format!("{g} ×{c}"),
            _ => g.to_string(),
        };
        Some(label.chars().take(64).collect())
    } else if kind == ChatEventKind::Member {
        Some("Member".to_string())
    } else {
        None
    };

    let text_trimmed = parsed.text.trim();
    let text: String = if !text_trimmed.is_empty() {
        text_trimmed.chars().take(280).collect()
    } else {
        match kind {
            ChatEventKind::Join => "joined".to_string(),
            ChatEventKind::Member => "joined membership".to_string(),
            ChatEventKind::Gift => badge.clone().unwrap_or_else(|| "sent a gift".to_string()),
            ChatEventKind::Chat => return None,
        }
    };

    Some(IncomingChatEvent::Message(ChatMessage {
        platform,
        kind,
        author: format_handle(&parsed.username),
        text,
        badge,
    }))
}

/// Parses one newline-delimited JSON chat line into a `ChatMessage`.
pub fn parse_chat_json_line(line: &str) -> Option<ChatMessage> {
    match parse_chat_event_line(line)? {
        IncomingChatEvent::Message(msg) => Some(msg),
        IncomingChatEvent::Viewers { .. } => None,
    }
}

/// Lightweight loopback TCP listener (`127.0.0.1:<port>`) accepting newline-delimited JSON
/// chat messages from YouTube/TikTok bridges without embedding WebView/Chromium.
pub struct LiveChatListener {
    stop_flag: Arc<AtomicBool>,
    port: u16,
    thread: Option<JoinHandle<()>>,
}

impl LiveChatListener {
    pub fn start(port: u16, buffer: Arc<Mutex<LiveChatBuffer>>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .with_context(|| format!("Gagal membuka port chat lokal 127.0.0.1:{port}"))?;
        let actual_port = listener.local_addr()?.port();
        listener
            .set_nonblocking(true)
            .context("Gagal set nonblocking pada listener chat")?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let thread = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let buf_ref = Arc::clone(&buffer);
                        let stop_client = Arc::clone(&stop_bg);
                        thread::spawn(move || {
                            let reader = BufReader::new(stream);
                            for line in reader.lines() {
                                if stop_client.load(Ordering::Relaxed) {
                                    break;
                                }
                                match line {
                                    Ok(l) => match parse_chat_event_line(&l) {
                                        Some(IncomingChatEvent::Message(msg)) => {
                                            buf_ref.lock().push(msg);
                                        }
                                        Some(IncomingChatEvent::Viewers { platform, count }) => {
                                            buf_ref.lock().set_viewers(platform, count);
                                        }
                                        None => {}
                                    },
                                    Err(e)
                                        if e.kind() == std::io::ErrorKind::TimedOut
                                            || e.kind() == std::io::ErrorKind::WouldBlock =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        });

        info!("Unified live chat listener aktif di 127.0.0.1:{actual_port}");
        Ok(Self {
            stop_flag,
            port: actual_port,
            thread: Some(thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("Unified live chat listener dihentikan");
    }
}

impl Drop for LiveChatListener {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
    }
}

fn resolve_chat_bridge_script() -> Result<std::path::PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..4 {
            if let Some(d) = dir {
                let candidate = d.join("scripts").join("live-chat-bridge.py");
                if candidate.is_file() {
                    return Ok(candidate);
                }
                dir = d.parent().map(|p| p.to_path_buf());
            } else {
                break;
            }
        }
    }
    let cwd_candidate = std::path::PathBuf::from("scripts").join("live-chat-bridge.py");
    if cwd_candidate.is_file() {
        return Ok(cwd_candidate);
    }
    Err(anyhow!("File scripts/live-chat-bridge.py tidak ditemukan."))
}

/// Saved one-time browser login status for YouTube & TikTok live chat.
#[derive(Debug, Clone, Default)]
pub struct ChatAuthStatus {
    pub yt_logged_in: bool,
    pub yt_label: String,
    pub tt_logged_in: bool,
    pub tt_label: String,
}

fn chat_auth_file_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(std::path::PathBuf::from(base).join("ScreenX").join("live_chat_auth.json"))
}

pub fn load_chat_auth_status() -> ChatAuthStatus {
    let Some(path) = chat_auth_file_path() else {
        return ChatAuthStatus::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ChatAuthStatus::default();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return ChatAuthStatus::default();
    };
    let yt = val.get("youtube");
    let tt = val.get("tiktok");
    ChatAuthStatus {
        yt_logged_in: yt
            .and_then(|v| v.get("logged_in"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        yt_label: yt
            .and_then(|v| v.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        tt_logged_in: tt
            .and_then(|v| v.get("logged_in"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        tt_label: tt
            .and_then(|v| v.get("label"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

/// Opens a one-time visible browser login window for YouTube or TikTok live chat.
pub fn launch_chat_login(platform: StreamPlatform) -> Result<Child> {
    let p_arg = match platform {
        StreamPlatform::YouTube => "youtube",
        StreamPlatform::TikTok => "tiktok",
        StreamPlatform::Custom => {
            return Err(anyhow!("Login hanya tersedia untuk YouTube dan TikTok."));
        }
    };
    let script = resolve_chat_bridge_script()?;
    let mut cmd = Command::new("python");
    cmd.arg(&script)
        .args(["--login", p_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn()
        .context("Gagal membuka browser login. Pastikan Python & Playwright terpasang.")
}

/// Removes saved login state and browser profile for YouTube or TikTok live chat.
pub fn logout_chat_platform(platform: StreamPlatform) -> Result<()> {
    let p_arg = match platform {
        StreamPlatform::YouTube => "youtube",
        StreamPlatform::TikTok => "tiktok",
        StreamPlatform::Custom => return Ok(()),
    };
    let script = resolve_chat_bridge_script()?;
    let mut cmd = Command::new("python");
    cmd.arg(&script)
        .args(["--logout", p_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd.status();
    Ok(())
}

/// Manages a hidden Python live-chat bridge process (YouTube InnerTube + TikTokLive)
/// that pushes real comments into `LiveChatListener` over `127.0.0.1:<port>`.
pub struct ManagedChatBridge {
    child: Arc<Mutex<Option<Child>>>,
    status: Arc<Mutex<String>>,
}

impl ManagedChatBridge {
    pub fn start(
        port: u16,
        youtube_target: &str,
        auto_youtube: bool,
        tiktok_target: &str,
        auto_tiktok: bool,
    ) -> Result<Self> {
        let yt = youtube_target.trim();
        let tt = tiktok_target.trim();
        if yt.is_empty() && !auto_youtube && tt.is_empty() && !auto_tiktok {
            return Err(anyhow!("Login YouTube atau TikTok dulu di panel Live Chat."));
        }
        let script = resolve_chat_bridge_script()?;

        let mut cmd = Command::new("python");
        cmd.arg(&script)
            .arg("--port")
            .arg(port.to_string());
        if !yt.is_empty() {
            cmd.args(["--youtube", yt]);
        }
        if auto_youtube {
            cmd.arg("--auto-youtube");
        }
        if !tt.is_empty() {
            cmd.args(["--tiktok", tt]);
        }
        if auto_tiktok {
            cmd.arg("--auto-tiktok");
        }
        Self::spawn_bridge(cmd)
    }

    fn spawn_bridge(mut cmd: Command) -> Result<Self> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .context("Gagal menjalankan Python bridge live chat. Pastikan Python terpasang.")?;
        let status = Arc::new(Mutex::new("Menghubungkan live chat...".to_string()));
        let status_bg = Arc::clone(&status);
        let stderr_pipe = child.stderr.take();
        thread::spawn(move || {
            if let Some(stderr) = stderr_pipe {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        info!("[chat-bridge] {trimmed}");
                        *status_bg.lock() = trimmed.to_string();
                    }
                }
            }
        });

        Ok(Self {
            child: Arc::new(Mutex::new(Some(child))),
            status,
        })
    }

    pub fn status_text(&self) -> String {
        self.status.lock().clone()
    }

    pub fn stop(self) {
        let child = self.child.lock().take();
        thread::spawn(move || {
            if let Some(mut c) = child {
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    let pid = c.id().to_string();
                    let _ = Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &pid])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .creation_flags(CREATE_NO_WINDOW)
                        .status();
                }
                let _ = c.kill();
                let _ = c.wait();
            }
        });
    }
}

impl Drop for ManagedChatBridge {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
        }
    }
}

/// Validates, normalizes, and joins `server_url` + `stream_key` into a full RTMP/RTMPS URL.
pub fn build_target_url(server_url: &str, stream_key: &str) -> Result<String> {
    let raw_base = server_url.trim().trim_end_matches('/');
    let key = stream_key.trim().trim_start_matches('/');

    if raw_base.is_empty() {
        return Err(anyhow!("Server URL is empty."));
    }
    if key.is_empty() {
        return Err(anyhow!("Stream Key is empty."));
    }
    if raw_base.chars().any(|c| c.is_control() || c.is_whitespace())
        || key.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(anyhow!("Invalid Server URL or Stream Key."));
    }
    let lower = raw_base.to_ascii_lowercase();
    let scheme_len = if lower.starts_with("rtmps://") {
        8
    } else if lower.starts_with("rtmp://") {
        7
    } else {
        return Err(anyhow!(
            "Unsupported protocol. Use an rtmp:// or rtmps:// URL."
        ));
    };

    // Fix common ingest pitfalls:
    // 1. YouTube's TLS cert matches `a.rtmps.youtube.com` / `b.rtmps.youtube.com`, not `a.rtmp.youtube.com`.
    let mut base = if lower.starts_with("rtmps://a.rtmp.youtube.com") {
        format!("rtmps://a.rtmps.youtube.com{}", &raw_base["rtmps://a.rtmp.youtube.com".len()..])
    } else if lower.starts_with("rtmps://b.rtmp.youtube.com") {
        format!("rtmps://b.rtmps.youtube.com{}", &raw_base["rtmps://b.rtmp.youtube.com".len()..])
    } else {
        raw_base.to_string()
    };

    // 2. Kick / Amazon IVS dashboard URLs sometimes omit `/app` (e.g. `rtmps://<id>.global-contribute.live-video.net:443`).
    // Without `/app`, FFmpeg treats the stream key as the RTMP app name and sends an empty publish path.
    let rest = &base[scheme_len..];
    if !rest.contains('/') {
        let host = rest.split(':').next().unwrap_or("").to_ascii_lowercase();
        if host.ends_with(".live-video.net") {
            base.push_str("/app");
        }
    }

    Ok(format!("{base}/{key}"))
}

/// Builds FFmpeg output arguments for 1 or more enabled targets.
///
/// Returns `(is_tee, output_spec, secrets_to_redact, masked_summary)`.
pub fn build_multi_target_output(targets: &[StreamTarget]) -> Result<(bool, String, Vec<String>, String)> {
    let active: Vec<&StreamTarget> = targets.iter().filter(|t| t.enabled).collect();
    if active.is_empty() {
        return Err(anyhow!("Select at least 1 live stream destination."));
    }

    let mut urls = Vec::with_capacity(active.len());
    let mut secrets = Vec::with_capacity(active.len());
    let mut labels = Vec::with_capacity(active.len());

    for t in active {
        let url = build_target_url(&t.server_url, &t.stream_key)
            .with_context(|| format!("{}: invalid Server URL or Stream Key", t.platform.label()))?;
        urls.push(url);
        secrets.push(t.stream_key.trim().to_string());
        labels.push(format!("{} ({})", t.platform.label(), mask_target_url(&t.server_url)));
    }

    if urls.len() == 1 {
        Ok((false, urls.remove(0), secrets, labels.remove(0)))
    } else {
        // FFmpeg `tee` muxer: single encode fanned out to all RTMP/RTMPS targets.
        let tee_spec = urls
            .into_iter()
            .map(|u| format!("[f=flv:flvflags=no_duration_filesize:onfail=ignore]{u}"))
            .collect::<Vec<_>>()
            .join("|");
        Ok((true, tee_spec, secrets, labels.join(" + ")))
    }
}

/// Masks one or more stream keys inside any diagnostic text.
pub fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        let s = secret.trim();
        if !s.is_empty() {
            out = out.replace(s, "***");
        }
    }
    out
}

/// Convenience helper for redacting a single secret.
pub fn redact_secret(text: &str, secret: &str) -> String {
    let s = secret.trim();
    if s.is_empty() {
        return text.to_string();
    }
    text.replace(s, "***")
}

/// Returns a display-safe masked version of the stream destination URL.
pub fn mask_target_url(server_url: &str) -> String {
    let base = server_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    format!("{base}/***")
}

/// Validates an external chat URL (only `http://` or `https://`).
pub fn validate_chat_url(url: &str) -> Result<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("URL chat belum diisi."));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(anyhow!("URL chat tidak valid."));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return Err(anyhow!("URL chat harus diawali http:// atau https://."));
    }
    Ok(trimmed.to_string())
}

fn even_dim(v: usize) -> usize {
    v.max(16) & !1
}

fn sleep_until_or_stop(deadline: Instant, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let rem = deadline - now;
        if rem > Duration::from_millis(2) {
            thread::sleep(rem - Duration::from_millis(1));
        } else {
            thread::yield_now();
        }
    }
}

fn write_all_interruptible(sock: &mut std::net::TcpStream, data: &[u8], stop: &AtomicBool) -> bool {
    // Non-blocking 256 KB writes + WSAPoll avoid Windows SO_SNDTIMEO byte duplication.
    // Once byte 0 of a frame is sent, finish the frame (with a 500 ms cap on stop) so FFmpeg
    // never receives a truncated rawvideo frame (`Invalid buffer size`).
    const CHUNK: usize = 262_144;
    let mut offset = 0usize;
    let mut stop_stall: Option<Instant> = None;
    while offset < data.len() {
        if offset == 0 && stop.load(Ordering::Relaxed) {
            return false;
        }
        let end = (offset + CHUNK).min(data.len());
        match sock.write(&data[offset..end]) {
            Ok(0) => return false,
            Ok(n) => {
                offset += n;
                stop_stall = None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if stop.load(Ordering::Relaxed) {
                    let start = *stop_stall.get_or_insert_with(Instant::now);
                    if start.elapsed() >= Duration::from_millis(500) {
                        return false;
                    }
                }
                if !crate::recorder::wait_socket_writable(sock, 100) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn spawn_ffmpeg_streamer(
    ffmpeg_exe: &Path,
    video_port: u16,
    audio_port: u16,
    width: usize,
    height: usize,
    fps: u32,
    video_bitrate_kbps: u32,
    audio_bitrate_kbps: u32,
    encoder: ResolvedEncoder,
    is_tee: bool,
    output_spec: &str,
) -> Result<Child> {
    let fps_str = fps.clamp(15, 60).to_string();
    let gop_str = (fps.clamp(15, 60) * 2).to_string();
    let size_str = format!("{width}x{height}");
    let v_bitrate = format!("{}k", video_bitrate_kbps.clamp(500, 25_000));
    let buf_size = format!("{}k", video_bitrate_kbps.clamp(500, 25_000));
    let a_bitrate = format!("{}k", audio_bitrate_kbps.clamp(64, 320));
    let v_url = format!("tcp://127.0.0.1:{video_port}");
    let a_url = format!("tcp://127.0.0.1:{audio_port}");

    let mut cmd = Command::new(ffmpeg_exe);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("warning")
        .arg("-progress")
        .arg("pipe:2")
        .arg("-nostdin")
        .arg("-threads")
        .arg("2")
        .arg("-fflags")
        .arg("nobuffer")
        .arg("-probesize")
        .arg("32")
        .arg("-analyzeduration")
        .arg("0")
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg("yuv420p")
        .arg("-s")
        .arg(&size_str)
        .arg("-r")
        .arg(&fps_str)
        .arg("-i")
        .arg(&v_url)
        .arg("-probesize")
        .arg("32")
        .arg("-analyzeduration")
        .arg("0")
        .arg("-f")
        .arg("s16le")
        .arg("-ar")
        .arg("48000")
        .arg("-ac")
        .arg("2")
        .arg("-i")
        .arg(&a_url)
        .arg("-map")
        .arg("0:v:0")
        .arg("-map")
        .arg("1:a:0")
        .arg("-c:v")
        .arg(encoder.ffmpeg_name());

    match encoder {
        ResolvedEncoder::Nvenc => {
            cmd.args([
                "-preset",
                "p4",
                "-tune",
                "ll",
                "-rc",
                "cbr",
                "-profile:v",
                "high",
                "-forced-idr",
                "1",
                "-bf",
                "0",
            ]);
        }
        ResolvedEncoder::Qsv => {
            cmd.args(["-preset", "veryfast", "-profile:v", "high", "-look_ahead", "0"]);
        }
        ResolvedEncoder::Amf => {
            cmd.args(["-quality", "speed", "-rc", "cbr", "-profile:v", "high"]);
        }
        ResolvedEncoder::Cpu => {
            cmd.args([
                "-preset",
                "veryfast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "high",
            ]);
        }
    }

    cmd.args([
        "-pix_fmt",
        "yuv420p",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        "tv",
        "-b:v",
        &v_bitrate,
        "-maxrate",
        &v_bitrate,
        "-bufsize",
        &buf_size,
        "-g",
        &gop_str,
        "-keyint_min",
        &gop_str,
        "-c:a",
        "aac",
        "-b:a",
        &a_bitrate,
        "-ar",
        "48000",
        "-ac",
        "2",
        "-max_muxing_queue_size",
        "256",
    ]);

    if is_tee {
        // Async per-target FIFO inside tee: isolates slow cellular/tethering targets and drops
        // overflow packets cleanly instead of stalling NVENC or freezing all platforms together.
        cmd.args([
            "-flags",
            "+global_header",
            "-f",
            "tee",
            "-use_fifo",
            "1",
            "-fifo_options",
            "queue_size=180:drop_pkts_on_overflow=1:attempt_recovery=1:max_recovery_attempts=3:recovery_wait_time=2:restart_with_keyframe=1",
            output_spec,
        ]);
    } else {
        cmd.args([
            "-f",
            "fifo",
            "-fifo_format",
            "flv",
            "-format_opts",
            "flvflags=no_duration_filesize",
            "-queue_size",
            "180",
            "-drop_pkts_on_overflow",
            "1",
            "-attempt_recovery",
            "1",
            "-max_recovery_attempts",
            "3",
            "-recovery_wait_time",
            "2",
            "-restart_with_keyframe",
            "1",
            output_spec,
        ]);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .with_context(|| format!("Failed to start FFmpeg ({})", encoder.ffmpeg_name()))
}

/// Master-slave A/V lockstep ceiling: returns `true` when the audio writer must hold so its
/// sample-counted timeline never runs far ahead of FFmpeg's frame-counted video timeline during
/// RTMP TLS handshake, NVENC init, or mid-stream upload stalls.
/// Note: `startup_lead_ms` / `steady_lead_ms` must stay above FFmpeg's `s16le` demuxer read block
/// (`16,000 B` = `83.33 ms` @ 48 kHz stereo) so FFmpeg never deadlocks waiting to finish an audio
/// packet while `v_thread` blocks on a large (e.g. `2360x1640` / `1440p`) rawvideo frame.
#[inline]
pub(crate) fn audio_should_wait_for_video(
    v_frames: u64,
    fps: u32,
    audio_chunks: u64,
    chunk_ms: u64,
    startup_lead_ms: u64,
    steady_lead_ms: u64,
) -> bool {
    let video_ms = (v_frames * 1000) / fps.max(1) as u64;
    let audio_ms = audio_chunks * chunk_ms;
    let max_lead = if v_frames <= 2 {
        startup_lead_ms
    } else {
        steady_lead_ms
    };
    audio_ms >= video_ms + max_lead
}

fn is_fatal_ffmpeg_line(low: &str) -> bool {
    low.contains("all tee outputs failed")
        || low.contains("task finished with error")
        || low.contains("terminating thread with error")
        || low.contains("maximal number of recovery attempts")
        || low.contains("error opening input files")
        || low.contains("error opening output")
        || low.contains("error opening rtmp")
        || low.contains("cannot open connection")
        || low.contains("certificate's owner does not match")
        || low.contains("server error:")
        || low.contains("failed to publish")
        || low.contains("operation not permitted")
        || low.contains("connection refused")
        || low.contains("connection timed out")
        || low.contains("error parsing options")
}

/// Parses one FFmpeg `-progress pipe:2` line (`key=value`).
/// Returns `true` if the line belongs to the progress stream (so stderr skips warning logs for it).
fn parse_ffmpeg_progress_line(
    line: &str,
    bitrate_kbps: &AtomicU32,
    fps_x10: &AtomicU32,
    ffmpeg_drops: &AtomicU64,
    speed_x100: &AtomicU32,
) -> bool {
    let Some((key, val)) = line.trim().split_once('=') else {
        return false;
    };
    let val = val.trim();
    match key.trim() {
        "bitrate" => {
            if let Some(num) = val.strip_suffix("kbits/s")
                && let Ok(v) = num.trim().parse::<f32>()
                && v.is_finite()
                && v >= 0.0
            {
                bitrate_kbps.store(v.round() as u32, Ordering::Relaxed);
            }
            true
        }
        "fps" => {
            if let Ok(v) = val.parse::<f32>()
                && v.is_finite()
                && v >= 0.0
            {
                fps_x10.store((v * 10.0).round() as u32, Ordering::Relaxed);
            }
            true
        }
        "drop_frames" => {
            if let Ok(v) = val.parse::<u64>() {
                ffmpeg_drops.fetch_max(v, Ordering::Relaxed);
            }
            true
        }
        "speed" => {
            if let Some(num) = val.strip_suffix('x')
                && let Ok(v) = num.trim().parse::<f32>()
                && v.is_finite()
                && v >= 0.0
            {
                speed_x100.store((v * 100.0).round() as u32, Ordering::Relaxed);
            }
            true
        }
        "frame"
        | "total_size"
        | "out_time_us"
        | "out_time_ms"
        | "out_time"
        | "dup_frames"
        | "progress" => true,
        k if k.starts_with("stream_") => true,
        _ => false,
    }
}

fn match_target_indices(low: &str, hints: &[(StreamPlatform, String)]) -> Vec<usize> {
    let mut matched = Vec::new();
    for (i, (plat, host)) in hints.iter().enumerate() {
        if (!host.is_empty() && low.contains(host.as_str()))
            || (*plat == StreamPlatform::YouTube && low.contains("youtube"))
            || (*plat == StreamPlatform::TikTok && low.contains("tiktok"))
        {
            matched.push(i);
        }
    }
    matched
}

fn extract_rtmp_host_lower(url: &str) -> String {
    let rest = url
        .trim()
        .strip_prefix("rtmps://")
        .or_else(|| url.trim().strip_prefix("rtmp://"))
        .unwrap_or(url.trim());
    rest.split(['/', ':'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub struct LiveStreamer {
    stop_flag: Arc<AtomicBool>,
    rotation_code: Arc<AtomicU8>,
    started_at: Instant,
    encoder_name: String,
    target_count: usize,
    active_targets: Arc<AtomicU64>,
    last_warning: Arc<Mutex<Option<String>>>,
    summary_label: String,
    status: Arc<Mutex<StreamStatus>>,
    video_frames_sent: Arc<AtomicU64>,
    audio_chunks_sent: Arc<AtomicU64>,
    bitrate_kbps: Arc<AtomicU32>,
    fps_x10: Arc<AtomicU32>,
    ffmpeg_drops: Arc<AtomicU64>,
    fifo_drops: Arc<AtomicU64>,
    speed_x100: Arc<AtomicU32>,
    target_health: Arc<Mutex<Vec<(StreamPlatform, TargetHealth)>>>,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    _mic_handle: Option<MicCaptureHandle>,
    child: Arc<Mutex<Option<Child>>>,
    workers: Vec<JoinHandle<()>>,
}

/// Non-blocking accept helper so worker threads always exit promptly when `stop_flag` is set.
fn accept_with_stop(listener: &TcpListener, stop_flag: &AtomicBool) -> Option<std::net::TcpStream> {
    let _ = listener.set_nonblocking(true);
    while !stop_flag.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((sock, _)) => {
                let _ = sock.set_nonblocking(false);
                let _ = sock.set_nodelay(true);
                return Some(sock);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return None,
        }
    }
    None
}

impl LiveStreamer {
    /// Starts a single- or multi-target RTMP/RTMPS live stream session.
    pub fn start(
        config: StreamConfig,
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
    ) -> Result<Self> {
        let (is_tee, output_spec, secrets, summary_label) =
            build_multi_target_output(&config.targets)?;
        let target_count = secrets.len();
        let target_hints: Vec<(StreamPlatform, String)> = config
            .targets
            .iter()
            .filter(|t| t.enabled)
            .map(|t| (t.platform, extract_rtmp_host_lower(&t.server_url)))
            .collect();
        let initial_target_health: Vec<(StreamPlatform, TargetHealth)> = target_hints
            .iter()
            .map(|(p, _)| (*p, TargetHealth::Connecting))
            .collect();
        let ffmpeg_exe = resolve_ffmpeg_exe()?;

        let (mic_handle, active_mic_ring) = match config.mic_mode {
            RecordMicMode::PhoneOnly => (None, None),
            RecordMicMode::LaptopMic | RecordMicMode::PhoneMic => {
                let ring = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(9_600)));
                match start_mic_capture(config.mic_mode, Arc::clone(&ring)) {
                    Some(h) => (Some(h), Some(ring)),
                    None => {
                        warn!("Live stream microphone unavailable; streaming pure phone audio");
                        (None, None)
                    }
                }
            }
        };

        let (raw_w, raw_h) = match config.rotation {
            Rotation::Deg0 | Rotation::Deg180 => (config.width, config.height),
            Rotation::Deg90 | Rotation::Deg270 => (config.height, config.width),
        };
        let (out_w, out_h) = stream_canvas_dims(raw_w, raw_h, config.resolution);
        let fps = config.fps.clamp(15, 60);
        let initial_frame = frames.latest_yuv();

        let chosen_encoder = resolve_encoder(&ffmpeg_exe, config.encoder_mode, out_w, out_h);

        let v_listener = TcpListener::bind("127.0.0.1:0")
            .context("Gagal membuka port TCP video untuk live stream")?;
        let a_listener = TcpListener::bind("127.0.0.1:0")
            .context("Gagal membuka port TCP audio untuk live stream")?;
        let v_port = v_listener.local_addr()?.port();
        let a_port = a_listener.local_addr()?.port();

        let (encoder, mut child) = match spawn_ffmpeg_streamer(
            &ffmpeg_exe,
            v_port,
            a_port,
            out_w,
            out_h,
            fps,
            config.video_bitrate_kbps,
            config.audio_bitrate_kbps,
            chosen_encoder,
            is_tee,
            &output_spec,
        ) {
            Ok(c) => (chosen_encoder, c),
            Err(hw_err) if chosen_encoder != ResolvedEncoder::Cpu => {
                warn!(
                    "{} live stream failed ({hw_err:#}); falling back to libx264",
                    chosen_encoder.ffmpeg_name()
                );
                let c = spawn_ffmpeg_streamer(
                    &ffmpeg_exe,
                    v_port,
                    a_port,
                    out_w,
                    out_h,
                    fps,
                    config.video_bitrate_kbps,
                    config.audio_bitrate_kbps,
                    ResolvedEncoder::Cpu,
                    is_tee,
                    &output_spec,
                )?;
                (ResolvedEncoder::Cpu, c)
            }
            Err(e) => return Err(e),
        };

        let status = Arc::new(Mutex::new(StreamStatus::Connecting));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let rotation_code = Arc::new(AtomicU8::new(rotation_to_u8(config.rotation)));
        let v_accepted = Arc::new(AtomicBool::new(false));
        let a_accepted = Arc::new(AtomicBool::new(false));
        let v_writing = Arc::new(AtomicBool::new(false));
        let video_frames_sent = Arc::new(AtomicU64::new(0));
        let audio_chunks_sent = Arc::new(AtomicU64::new(0));
        let active_targets = Arc::new(AtomicU64::new(target_count as u64));
        let last_warning: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let bitrate_kbps = Arc::new(AtomicU32::new(0));
        let fps_x10 = Arc::new(AtomicU32::new(0));
        let ffmpeg_drops = Arc::new(AtomicU64::new(0));
        let fifo_drops = Arc::new(AtomicU64::new(0));
        let speed_x100 = Arc::new(AtomicU32::new(100));
        let target_health = Arc::new(Mutex::new(initial_target_health));

        // Redact ALL stream keys from FFmpeg stderr logs, parse `-progress pipe:2` telemetry,
        // and track per-platform health gracefully.
        let status_stderr = Arc::clone(&status);
        let active_stderr = Arc::clone(&active_targets);
        let warn_stderr = Arc::clone(&last_warning);
        let stop_stderr = Arc::clone(&stop_flag);
        let br_stderr = Arc::clone(&bitrate_kbps);
        let fps_stderr = Arc::clone(&fps_x10);
        let fdrop_stderr = Arc::clone(&ffmpeg_drops);
        let fifo_drop_stderr = Arc::clone(&fifo_drops);
        let spd_stderr = Arc::clone(&speed_x100);
        let th_stderr = Arc::clone(&target_health);
        let stderr_pipe = child.stderr.take();
        let stderr_thread = thread::spawn(move || {
            let mut first_fatal: Option<String> = None;
            let mut last_diag: Option<String> = None;
            let mut last_slow_at: Option<Instant> = None;
            if let Some(stderr) = stderr_pipe {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if parse_ffmpeg_progress_line(
                        &line,
                        &br_stderr,
                        &fps_stderr,
                        &fdrop_stderr,
                        &spd_stderr,
                    ) {
                        if line.trim() == "progress=continue"
                            && let Some(ts) = last_slow_at
                            && ts.elapsed() >= Duration::from_secs(4)
                            && spd_stderr.load(Ordering::Relaxed) >= 95
                        {
                            let mut th = th_stderr.lock();
                            for (_, state) in th.iter_mut() {
                                if *state == TargetHealth::Slow {
                                    *state = TargetHealth::Healthy;
                                }
                            }
                            last_slow_at = None;
                        }
                        continue;
                    }

                    let safe = redact_secrets(&line, &secrets);
                    if safe.trim().is_empty() {
                        continue;
                    }
                    warn!("[streamer ffmpeg] {safe}");
                    let low = safe.to_ascii_lowercase();

                    // Partial failure inside FFmpeg `tee` muxer (e.g. YouTube down while TikTok still live):
                    // keep StreamStatus::Live and mark only the failed target red.
                    if let Some(idx) = low.find("continuing with ") {
                        let rest = &low[idx + "continuing with ".len()..];
                        if let Some(num_str) = rest.split('/').next()
                            && let Ok(n) = num_str.trim().parse::<u64>()
                        {
                            active_stderr.store(n, Ordering::Relaxed);
                        }
                        let matched = match_target_indices(&low, &target_hints);
                        let mut th = th_stderr.lock();
                        for idx_t in matched {
                            if let Some((_, st)) = th.get_mut(idx_t) {
                                *st = TargetHealth::Failed;
                            }
                        }
                        *warn_stderr.lock() = Some(format!("1 target dropped — continuing {rest}"));
                        continue;
                    }

                    if low.contains("dropping packets") || low.contains("fifo queue overflow") {
                        fifo_drop_stderr.fetch_add(1, Ordering::Relaxed);
                        last_slow_at = Some(Instant::now());
                        let matched = match_target_indices(&low, &target_hints);
                        let mut th = th_stderr.lock();
                        if matched.is_empty() {
                            for (_, st) in th.iter_mut() {
                                if *st == TargetHealth::Healthy {
                                    *st = TargetHealth::Slow;
                                }
                            }
                        } else {
                            for idx_t in matched {
                                if let Some((_, st)) = th.get_mut(idx_t)
                                    && *st != TargetHealth::Failed
                                {
                                    *st = TargetHealth::Slow;
                                }
                            }
                        }
                        *warn_stderr.lock() =
                            Some("Slow upload — lower Bitrate (e.g. 2500–4500 kbps)".to_string());
                        continue;
                    }

                    // Mark an individual tee slave failed even if the error line arrives before "continuing with".
                    if low.contains("slave") && (low.contains("failed") || low.contains("error")) {
                        let matched = match_target_indices(&low, &target_hints);
                        if !matched.is_empty() {
                            let mut th = th_stderr.lock();
                            for idx_t in matched {
                                if let Some((_, st)) = th.get_mut(idx_t) {
                                    *st = TargetHealth::Failed;
                                }
                            }
                        }
                    }

                    if !low.contains("guessed channel layout") {
                        last_diag = Some(safe.clone());
                    }

                    if is_fatal_ffmpeg_line(&low) {
                        if first_fatal.is_none() {
                            first_fatal = Some(safe.clone());
                        }
                        let msg = first_fatal.clone().unwrap_or(safe);
                        let mut th = th_stderr.lock();
                        for (_, st) in th.iter_mut() {
                            *st = TargetHealth::Failed;
                        }
                        *status_stderr.lock() = StreamStatus::Error(msg);
                    }
                }
            }
            // If FFmpeg closed stderr while we did not request stop, the stream process died.
            if !stop_stderr.load(Ordering::Relaxed) {
                let mut st = status_stderr.lock();
                if !matches!(*st, StreamStatus::Error(_) | StreamStatus::Offline) {
                    let msg = first_fatal
                        .or(last_diag)
                        .unwrap_or_else(|| "Stream disconnected (FFmpeg exited).".to_string());
                    *st = StreamStatus::Error(msg);
                }
                let mut th = th_stderr.lock();
                for (_, tstate) in th.iter_mut() {
                    *tstate = TargetHealth::Failed;
                }
            }
        });

        let child_arc = Arc::new(Mutex::new(Some(child)));
        // Tight bounded queues keep live-streaming RAM overhead minimal (<= 2 video frames, <= 64 audio packets).
        let (v_tx, v_rx): (_, Receiver<Arc<YuvVideoFrame>>) = bounded(2);
        let (a_tx, a_rx): (_, Receiver<Vec<i16>>) = bounded(32);
        if let Some(ref first) = initial_frame {
            let _ = v_tx.try_send(Arc::clone(first));
        }
        frames.set_streamer_yuv_tap(Some(v_tx));
        audio.set_streamer_tap(Some(a_tx));

        let stop_v = Arc::clone(&stop_flag);
        let v_rot = Arc::clone(&rotation_code);
        let v_acc = Arc::clone(&v_accepted);
        let a_acc_for_v = Arc::clone(&a_accepted);
        let v_writing_v = Arc::clone(&v_writing);
        let v_sent = Arc::clone(&video_frames_sent);
        let status_v = Arc::clone(&status);
        let th_v = Arc::clone(&target_health);
        let v_thread = thread::spawn(move || {
            let Some(mut sock) = accept_with_stop(&v_listener, &stop_v) else {
                return;
            };
            let _ = sock.set_nodelay(true);
            let _ = sock.set_nonblocking(true);
            v_acc.store(true, Ordering::Release);

            let mut canvas = vec![0u8; out_w * out_h * 3 / 2];
            let init_full = initial_frame.as_ref().is_some_and(|f| f.full_range);
            fill_i420_bg(&mut canvas, out_w, out_h, init_full);

            let mut latest_cached: Option<Arc<YuvVideoFrame>> = initial_frame;
            let mut cached_rot: Option<Rotation> = None;
            let mut cached_box: Option<(usize, usize, usize, usize)> = None;

            let init_rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
            if let Some(ref f) = latest_cached {
                cached_box = Some(blit_yuv_to_i420_canvas(
                    f,
                    init_rot,
                    out_w,
                    out_h,
                    &mut canvas,
                    cached_box,
                ));
                cached_rot = Some(init_rot);
            }

            // Send initial frame so FFmpeg finishes probing video format right away.
            v_writing_v.store(true, Ordering::Release);
            let ok = write_all_interruptible(&mut sock, &canvas, &stop_v);
            v_writing_v.store(false, Ordering::Release);
            if !ok {
                let _ = sock.shutdown(Shutdown::Write);
                return;
            }
            let mut total_written: u64 = 1;
            v_sent.store(total_written, Ordering::Release);

            // Wait briefly for the audio TCP socket so video & audio lockstep clocks align.
            let audio_wait_deadline = Instant::now() + Duration::from_secs(4);
            let mut last_probe_push = Instant::now();
            while !a_acc_for_v.load(Ordering::Acquire) && !stop_v.load(Ordering::Relaxed) {
                if Instant::now() >= audio_wait_deadline {
                    break;
                }
                if last_probe_push.elapsed() >= Duration::from_millis(200) {
                    v_writing_v.store(true, Ordering::Release);
                    let ok = write_all_interruptible(&mut sock, &canvas, &stop_v);
                    v_writing_v.store(false, Ordering::Release);
                    if !ok {
                        let _ = sock.shutdown(Shutdown::Write);
                        return;
                    }
                    total_written += 1;
                    v_sent.store(total_written, Ordering::Release);
                    last_probe_push = Instant::now();
                } else {
                    thread::sleep(Duration::from_millis(5));
                }
            }

            let mut pace_origin = Instant::now();
            let mut paced_idx: u64 = 0;
            let frame_ns = 1_000_000_000u64 / fps as u64;

            // Lockstep CFR pacer (zero-backlog latest-frame): always sends the freshest frame
            // with minimal latency (duplicating latest only when iPhone delivers ~30 fps on a 60 fps stream).
            while !stop_v.load(Ordering::Relaxed) {
                let mut newest: Option<Arc<YuvVideoFrame>> = None;
                while let Ok(f) = v_rx.try_recv() {
                    newest = Some(f);
                }
                let got_new = if let Some(f) = newest {
                    latest_cached = Some(f);
                    true
                } else {
                    false
                };
                let rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
                if (got_new || cached_rot != Some(rot))
                    && let Some(ref f) = latest_cached
                {
                    cached_box = Some(blit_yuv_to_i420_canvas(
                        f,
                        rot,
                        out_w,
                        out_h,
                        &mut canvas,
                        cached_box,
                    ));
                    cached_rot = Some(rot);
                }

                let write_t0 = Instant::now();
                v_writing_v.store(true, Ordering::Release);
                let ok = write_all_interruptible(&mut sock, &canvas, &stop_v);
                v_writing_v.store(false, Ordering::Release);
                if !ok {
                    break;
                }
                let write_elapsed = write_t0.elapsed();
                total_written += 1;
                v_sent.store(total_written, Ordering::Release);
                // Only mark Live once FFmpeg has accepted both inputs, opened the RTMP output,
                // and started actively draining encoded frames without closing the pipe.
                if total_written >= 3 {
                    let mut st = status_v.lock();
                    if matches!(*st, StreamStatus::Connecting) {
                        *st = StreamStatus::Live;
                        let mut th = th_v.lock();
                        for (_, tstate) in th.iter_mut() {
                            if *tstate == TargetHealth::Connecting {
                                *tstate = TargetHealth::Healthy;
                            }
                        }
                    }
                }
                paced_idx += 1;
                let mut next_due = pace_origin + Duration::from_nanos(paced_idx * frame_ns);
                let now = Instant::now();
                if write_elapsed >= Duration::from_millis(80) {
                    // FFmpeg/RTMP pipe itself stalled (e.g. TLS connect or network pause):
                    // resync cleanly without bursting duplicates; a_thread paused in lockstep!
                    pace_origin = now;
                    paced_idx = 0;
                } else if now > next_due {
                    // Local blit/scheduler slip while FFmpeg is draining smoothly: emit up to 3
                    // CFR catch-up frames (pulling fresher frames if available so video stays smooth).
                    let mut dup_written = 0u32;
                    while Instant::now() > next_due && dup_written < 3 && !stop_v.load(Ordering::Relaxed)
                    {
                        let mut fresher: Option<Arc<YuvVideoFrame>> = None;
                        while let Ok(f) = v_rx.try_recv() {
                            fresher = Some(f);
                        }
                        if let Some(f) = fresher {
                            let rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
                            cached_box = Some(blit_yuv_to_i420_canvas(
                                &f,
                                rot,
                                out_w,
                                out_h,
                                &mut canvas,
                                cached_box,
                            ));
                            cached_rot = Some(rot);
                            latest_cached = Some(f);
                        }
                        let dup_t0 = Instant::now();
                        v_writing_v.store(true, Ordering::Release);
                        let ok = write_all_interruptible(&mut sock, &canvas, &stop_v);
                        v_writing_v.store(false, Ordering::Release);
                        if !ok {
                            break;
                        }
                        total_written += 1;
                        v_sent.store(total_written, Ordering::Release);
                        paced_idx += 1;
                        dup_written += 1;
                        next_due = pace_origin + Duration::from_nanos(paced_idx * frame_ns);
                        if dup_t0.elapsed() >= Duration::from_millis(80) {
                            pace_origin = Instant::now();
                            paced_idx = 0;
                            break;
                        }
                    }
                    if Instant::now() > next_due + Duration::from_millis(120) {
                        pace_origin = Instant::now();
                        paced_idx = 0;
                    }
                } else {
                    sleep_until_or_stop(next_due, &stop_v);
                }
            }
            let _ = sock.flush();
            let _ = sock.shutdown(Shutdown::Write);
        });

        let stop_a = Arc::clone(&stop_flag);
        let a_acc = Arc::clone(&a_accepted);
        let a_sent = Arc::clone(&audio_chunks_sent);
        let v_sent_for_a = Arc::clone(&video_frames_sent);
        let v_writing_a = Arc::clone(&v_writing);
        let mixer_a = frames.audio_mixer();
        let a_thread = thread::spawn(move || {
            let Some(mut sock) = accept_with_stop(&a_listener, &stop_a) else {
                return;
            };
            let _ = sock.set_nodelay(true);
            let _ = sock.set_nonblocking(true);
            a_acc.store(true, Ordering::Release);

            const CHUNK_STEREO_SAMPLES: usize = 960 * 2; // 20.0 ms @ 48 kHz stereo
            const PREROLL_SAMPLES: usize = (48_000 * 2 * 45) / 1000; // 45 ms USB/WASAPI jitter cushion
            const MAX_RING_SAMPLES: usize = (48_000 * 2 * 150) / 1000; // 150 ms cap prevents lag
            const TRIM_TARGET_SAMPLES: usize = (48_000 * 2 * 55) / 1000; // trim back to 55 ms fresh

            let mut phone_ring: VecDeque<i16> = VecDeque::with_capacity(24_000);
            let mut out_bytes = [0u8; CHUNK_STEREO_SAMPLES * 2];
            let mut mic_gate = MicNoiseGate::default();
            let mut prerolled = false;
            let mut chunk_idx: u64 = 0;
            let mut audio_pace_origin: Option<Instant> = None;
            let mut audio_paced_idx: u64 = 0;
            let mut lockstep_hold_since: Option<Instant> = None;
            let mut last_v_frames: u64 = 0;
            let mut last_v_progress = Instant::now();

            // Master-slave timeline ceiling + smooth 20 ms wall-clock pacer: prevents startup
            // preload & long stall drift while never burst-draining phone_ring/mic_ring dry!
            while !stop_a.load(Ordering::Relaxed) {
                while let Ok(pcm) = a_rx.try_recv() {
                    phone_ring.extend(pcm);
                }
                if phone_ring.len() > MAX_RING_SAMPLES {
                    let excess = (phone_ring.len() - TRIM_TARGET_SAMPLES) & !1;
                    phone_ring.drain(..excess);
                }

                let v_frames = v_sent_for_a.load(Ordering::Acquire);
                if v_frames > last_v_frames {
                    last_v_frames = v_frames;
                    last_v_progress = Instant::now();
                }
                let v_stalled = v_writing_a.load(Ordering::Acquire)
                    && last_v_progress.elapsed() >= Duration::from_millis(60);
                let lead_ms = if v_stalled { 110 } else { 25 };
                if audio_should_wait_for_video(v_frames, fps, chunk_idx, 20, lead_ms.max(40), lead_ms) {
                    // Also keep mic_ring trimmed while paused during RTMP connect / upload stalls
                    // so stale mic audio never builds up behind live video.
                    if let Some(ref m_ring) = active_mic_ring {
                        let mut m_buf = m_ring.lock();
                        if m_buf.len() > MAX_RING_SAMPLES {
                            let excess = (m_buf.len() - TRIM_TARGET_SAMPLES) & !1;
                            m_buf.drain(..excess);
                        }
                    }
                    let held = *lockstep_hold_since.get_or_insert_with(Instant::now);
                    if held.elapsed() >= Duration::from_millis(40) {
                        audio_pace_origin = None;
                        audio_paced_idx = 0;
                    }
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                lockstep_hold_since = None;

                let origin = *audio_pace_origin.get_or_insert_with(Instant::now);
                let target_due = origin + Duration::from_millis(audio_paced_idx * 20);
                let now = Instant::now();
                if now < target_due {
                    sleep_until_or_stop(target_due, &stop_a);
                    if stop_a.load(Ordering::Relaxed) {
                        break;
                    }
                } else if now > target_due + Duration::from_millis(60) {
                    audio_pace_origin = Some(now);
                    audio_paced_idx = 0;
                }
                while let Ok(pcm) = a_rx.try_recv() {
                    phone_ring.extend(pcm);
                }
                if phone_ring.len() > MAX_RING_SAMPLES {
                    let excess = (phone_ring.len() - TRIM_TARGET_SAMPLES) & !1;
                    phone_ring.drain(..excess);
                }
                if !prerolled && phone_ring.len() >= PREROLL_SAMPLES {
                    prerolled = true;
                }

                mix_phone_and_mic_chunk(
                    &mut phone_ring,
                    prerolled,
                    active_mic_ring.as_ref(),
                    &mixer_a,
                    &mut mic_gate,
                    &mut out_bytes,
                    CHUNK_STEREO_SAMPLES,
                    20,
                    MAX_RING_SAMPLES,
                );

                if !write_all_interruptible(&mut sock, &out_bytes, &stop_a) {
                    break;
                }
                chunk_idx += 1;
                audio_paced_idx += 1;
                a_sent.store(chunk_idx, Ordering::Relaxed);
            }
            let _ = sock.flush();
            let _ = sock.shutdown(Shutdown::Write);
        });

        info!(
            "Live stream dimulai ({target_count} tujuan): {summary_label} ({out_w}x{out_h} @ {fps}fps, {}kbps) menggunakan {}",
            config.video_bitrate_kbps,
            encoder.ffmpeg_name()
        );

        Ok(Self {
            stop_flag,
            rotation_code,
            started_at: Instant::now(),
            encoder_name: encoder.ffmpeg_name().to_string(),
            target_count,
            active_targets,
            last_warning,
            summary_label,
            status,
            video_frames_sent,
            audio_chunks_sent,
            bitrate_kbps,
            fps_x10,
            ffmpeg_drops,
            fifo_drops,
            speed_x100,
            target_health,
            frames,
            audio,
            _mic_handle: mic_handle,
            child: child_arc,
            workers: vec![v_thread, a_thread, stderr_thread],
        })
    }

    pub fn set_rotation(&self, rot: Rotation) {
        self.rotation_code
            .store(rotation_to_u8(rot), Ordering::Relaxed);
    }

    pub fn status(&self) -> StreamStatus {
        let current = self.status.lock().clone();
        if !self.stop_flag.load(Ordering::Relaxed)
            && !matches!(current, StreamStatus::Error(_) | StreamStatus::Offline)
            && let Some(c) = self.child.lock().as_mut()
            && let Ok(Some(exit)) = c.try_wait()
        {
            let mut st = self.status.lock();
            if !matches!(*st, StreamStatus::Error(_) | StreamStatus::Offline) {
                *st = StreamStatus::Error(format!("Stream disconnected (FFmpeg exited: {exit})."));
            }
            return st.clone();
        }
        current
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn target_count(&self) -> usize {
        self.target_count
    }

    pub fn active_target_count(&self) -> usize {
        self.active_targets.load(Ordering::Relaxed) as usize
    }

    pub fn last_warning(&self) -> Option<String> {
        self.last_warning.lock().clone()
    }

    pub fn summary_label(&self) -> &str {
        &self.summary_label
    }

    pub fn video_frames_sent(&self) -> u64 {
        self.video_frames_sent.load(Ordering::Relaxed)
    }

    pub fn audio_chunks_sent(&self) -> u64 {
        self.audio_chunks_sent.load(Ordering::Relaxed)
    }

    pub fn health(&self) -> LiveStreamHealthSnapshot {
        LiveStreamHealthSnapshot {
            bitrate_kbps: self.bitrate_kbps.load(Ordering::Relaxed),
            fps: self.fps_x10.load(Ordering::Relaxed) as f32 / 10.0,
            dropped_frames: self.ffmpeg_drops.load(Ordering::Relaxed)
                + self.fifo_drops.load(Ordering::Relaxed),
            speed: self.speed_x100.load(Ordering::Relaxed) as f32 / 100.0,
            targets: self.target_health.lock().clone(),
        }
    }

    /// Stops live streaming **non-blockingly** so the UI never freezes / shows "Not Responding".
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.frames.set_streamer_yuv_tap(None);
        self.audio.set_streamer_tap(None);
        self._mic_handle = None;
        *self.status.lock() = StreamStatus::Offline;

        let child = self.child.lock().take();
        let workers: Vec<JoinHandle<()>> = std::mem::take(&mut self.workers);
        let v_sent = Arc::clone(&self.video_frames_sent);
        let a_sent = Arc::clone(&self.audio_chunks_sent);

        // Gracefully close FFmpeg stdin (sends EOF/RTMP unpublish cleanly to YouTube/TikTok)
        // before falling back to hard kill in the background (0 ms UI stall).
        thread::spawn(move || {
            if let Some(mut c) = child {
                drop(c.stdin.take());
                let deadline = Instant::now() + Duration::from_millis(1200);
                while Instant::now() < deadline {
                    match c.try_wait() {
                        Ok(Some(_)) => break,
                        _ => thread::sleep(Duration::from_millis(60)),
                    }
                }
                let _ = c.kill();
                let _ = c.wait();
            }
            for handle in workers {
                let _ = handle.join();
            }
            info!(
                "Live stream dihentikan (video_frames={}, audio_chunks={})",
                v_sent.load(Ordering::Relaxed),
                a_sent.load(Ordering::Relaxed)
            );
        });
    }
}

impl Drop for LiveStreamer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.frames.set_streamer_yuv_tap(None);
        self.audio.set_streamer_tap(None);
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_target_url_valid_and_normalized() {
        let yt = build_target_url("rtmp://a.rtmp.youtube.com/live2/", "abcd-1234").unwrap();
        assert_eq!(yt, "rtmp://a.rtmp.youtube.com/live2/abcd-1234");

        // Auto-fix mismatched YouTube RTMPS hostname (`a.rtmp.` -> `a.rtmps.`).
        let yt_tls = build_target_url("rtmps://a.rtmp.youtube.com/live2/", "abcd-1234").unwrap();
        assert_eq!(yt_tls, "rtmps://a.rtmps.youtube.com/live2/abcd-1234");

        // Auto-append `/app` for Kick / Amazon IVS URLs copied without `/app`, without doubling.
        let kick_bare = build_target_url(
            "rtmps://fa723fc1b171.global-contribute.live-video.net:443",
            "sk_test_123",
        )
        .unwrap();
        assert_eq!(
            kick_bare,
            "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/sk_test_123"
        );
        let kick_app = build_target_url(
            "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/",
            "sk_test_123",
        )
        .unwrap();
        assert_eq!(
            kick_app,
            "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/sk_test_123"
        );
    }

    #[test]
    fn test_is_fatal_ffmpeg_line_detects_rtmp_output_and_tls_errors() {
        assert!(is_fatal_ffmpeg_line(
            "[tls @ 0x1] the certificate's owner does not match hostname a.rtmp.youtube.com"
        ));
        assert!(is_fatal_ffmpeg_line(
            "[out#0/flv @ 0x1] error opening output rtmps://host/app/***: i/o error"
        ));
        assert!(is_fatal_ffmpeg_line(
            "[rtmps @ 0x1] server error: failed to publish stream-test"
        ));
        assert!(is_fatal_ffmpeg_line(
            "[fifo @ 0x1] error opening rtmp://127.0.0.1:1/live/bad: error number -138 occurred"
        ));
        assert!(is_fatal_ffmpeg_line(
            "[fifo @ 0x1] maximal number of recovery attempts 3 reached"
        ));
        assert!(!is_fatal_ffmpeg_line(
            "[aist#1:0/pcm_s16le @ 0x1] guessed channel layout: stereo"
        ));
    }

    #[test]
    fn test_build_target_url_rejects_bad_scheme() {
        assert!(build_target_url("http://example.com/live", "key").is_err());
        assert!(build_target_url("file:///tmp/out.flv", "key").is_err());
        assert!(build_target_url("rtmp://a.b.c/live", "").is_err());
    }

    #[test]
    fn test_multi_target_tee_and_redact() {
        let targets = vec![
            StreamTarget {
                platform: StreamPlatform::YouTube,
                server_url: "rtmps://a.rtmp.youtube.com/live2".into(),
                stream_key: "yt-secret-111".into(),
                enabled: true,
            },
            StreamTarget {
                platform: StreamPlatform::TikTok,
                server_url: "rtmps://push-rtmp-l11.tiktokcdn.com/stage".into(),
                stream_key: "tt-secret-222".into(),
                enabled: true,
            },
        ];
        let (is_tee, spec, secrets, label) = build_multi_target_output(&targets).unwrap();
        assert!(is_tee);
        assert!(spec.contains("onfail=ignore"));
        assert!(spec.contains('|'));
        assert!(!label.contains("yt-secret-111"));
        assert!(!label.contains("tt-secret-222"));

        let safe = redact_secrets(&spec, &secrets);
        assert!(!safe.contains("yt-secret-111"));
        assert!(!safe.contains("tt-secret-222"));
    }

    #[test]
    fn test_chat_ring_buffer_capped() {
        let mut buf = LiveChatBuffer::new();
        for i in 0..(MAX_CHAT_MESSAGES + 10) {
            buf.push(ChatMessage {
                platform: StreamPlatform::YouTube,
                kind: ChatEventKind::Chat,
                author: "u".into(),
                text: format!("msg-{i}"),
                badge: None,
            });
        }
        assert_eq!(buf.len(), MAX_CHAT_MESSAGES);
        assert_eq!(buf.iter().next().unwrap().text, "msg-10");
        buf.set_viewers(StreamPlatform::YouTube, 120);
        buf.set_viewers(StreamPlatform::TikTok, 45);
        assert_eq!(buf.viewers(), (Some(120), Some(45)));
        buf.clear();
        assert_eq!(buf.viewers(), (None, None));
    }

    #[test]
    fn test_validate_chat_url() {
        assert!(validate_chat_url("https://www.youtube.com/live_chat").is_ok());
        assert!(validate_chat_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn test_parse_chat_json_line_and_handle() {
        let yt = parse_chat_json_line(r#"{"platform":"youtube","username":"budi","text":"halo bang"}"#)
            .unwrap();
        assert_eq!(yt.platform, StreamPlatform::YouTube);
        assert_eq!(yt.kind, ChatEventKind::Chat);
        assert_eq!(yt.author, "budi");
        assert_eq!(yt.text, "halo bang");

        let tt = parse_chat_json_line(r#"{"platform":"tiktok","author":"@sari","text":"mantap"}"#)
            .unwrap();
        assert_eq!(tt.platform, StreamPlatform::TikTok);
        assert_eq!(tt.author, "sari");
        assert_eq!(tt.text, "mantap");

        assert!(parse_chat_json_line(r#"{"platform":"tiktok","username":"a","text":"   "}"#).is_none());

        // Join, gift, SuperChat, and viewer events normalize cleanly
        let join = parse_chat_json_line(r#"{"platform":"tiktok","kind":"join","username":"@andi"}"#).unwrap();
        assert_eq!(join.kind, ChatEventKind::Join);
        assert_eq!(join.author, "andi");
        assert_eq!(join.text, "joined");

        let gift = parse_chat_json_line(
            r#"{"platform":"tiktok","kind":"gift","username":"rina","gift":"Rose","count":5}"#,
        )
        .unwrap();
        assert_eq!(gift.kind, ChatEventKind::Gift);
        assert_eq!(gift.badge.as_deref(), Some("Rose ×5"));

        let sc = parse_chat_json_line(
            r#"{"platform":"youtube","kind":"superchat","username":"doni","amount":"Rp 50.000","text":"semangat!"}"#,
        )
        .unwrap();
        assert_eq!(sc.kind, ChatEventKind::Gift);
        assert_eq!(sc.badge.as_deref(), Some("Rp 50.000"));
        assert_eq!(sc.text, "semangat!");

        match parse_chat_event_line(r#"{"platform":"tiktok","kind":"viewers","viewers":321}"#) {
            Some(IncomingChatEvent::Viewers {
                platform: StreamPlatform::TikTok,
                count: 321,
            }) => {}
            other => panic!("expected Viewers event, got {other:?}"),
        }
    }

    #[test]
    fn test_parse_ffmpeg_progress_line_updates_health() {
        let br = AtomicU32::new(0);
        let fps = AtomicU32::new(0);
        let drops = AtomicU64::new(0);
        let spd = AtomicU32::new(0);

        assert!(parse_ffmpeg_progress_line("bitrate=8942.6kbits/s", &br, &fps, &drops, &spd));
        assert!(parse_ffmpeg_progress_line("fps=59.8", &br, &fps, &drops, &spd));
        assert!(parse_ffmpeg_progress_line("drop_frames=3", &br, &fps, &drops, &spd));
        assert!(parse_ffmpeg_progress_line("speed=1.01x", &br, &fps, &drops, &spd));
        assert!(parse_ffmpeg_progress_line("progress=continue", &br, &fps, &drops, &spd));
        assert!(!parse_ffmpeg_progress_line("[rtmp @ 0x1] error opening", &br, &fps, &drops, &spd));

        assert_eq!(br.load(Ordering::Relaxed), 8943);
        assert_eq!(fps.load(Ordering::Relaxed), 598);
        assert_eq!(drops.load(Ordering::Relaxed), 3);
        assert_eq!(spd.load(Ordering::Relaxed), 101);
    }

    #[test]
    fn test_stream_canvas_dims_landscape_and_portrait() {
        assert_eq!(stream_canvas_dims(2556, 1179, StreamResolution::P720), (1280, 720));
        assert_eq!(stream_canvas_dims(2556, 1179, StreamResolution::P1080), (1920, 1080));
        assert_eq!(stream_canvas_dims(2556, 1179, StreamResolution::P1440), (2560, 1440));
        assert_eq!(stream_canvas_dims(2556, 1179, StreamResolution::Source), (2556, 1180));

        assert_eq!(stream_canvas_dims(1179, 2556, StreamResolution::P720), (720, 1280));
        assert_eq!(stream_canvas_dims(1179, 2556, StreamResolution::P1080), (1080, 1920));
        assert_eq!(stream_canvas_dims(1179, 2556, StreamResolution::P1440), (1440, 2560));
    }

    #[test]
    fn test_av_master_slave_lockstep_prevents_startup_preload_and_stall_drift() {
        // 1. During RTMP TLS handshake, v_frames stays at 1 (16 ms). Audio must allow >= 16,000 B
        // (> 83.33 ms = 1 FFmpeg s16le demuxer packet) so FFmpeg never deadlocks on large frames,
        // then HOLD cleanly (<= 140 ms) so TCP never preloads 800 ms of stale audio!
        let mut a_chunks = 0u64;
        while !audio_should_wait_for_video(1, 60, a_chunks, 20, 120, 120) {
            a_chunks += 1;
            assert!(a_chunks <= 10, "startup audio must halt cleanly");
        }
        let startup_bytes = a_chunks * 960 * 2 * 2;
        assert!(
            startup_bytes >= 16_000,
            "startup audio ({startup_bytes} B) must cover one 16,000 B FFmpeg s16le packet"
        );
        assert_eq!(a_chunks, 7); // 140 ms >= 16 + 120 ms

        // 2. Simulate 10,000 frames @ 60 fps: audio ceiling stays tightly bounded (no drift).
        for v_frames in 3u64..=10_000 {
            while !audio_should_wait_for_video(v_frames, 60, a_chunks, 20, 120, 120) {
                a_chunks += 1;
            }
            let v_ms = (v_frames * 1000) / 60;
            let a_ms = a_chunks * 20;
            let diff = a_ms as i64 - v_ms as i64;
            assert!(
                (0..=140).contains(&diff),
                "A/V ceiling out of bounds at frame {v_frames}: v={v_ms}ms a={a_ms}ms diff={diff}ms"
            );
        }
    }

    #[test]
    fn test_nonblocking_write_all_transfers_ipad_frame_without_duplication() {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        const IPAD_FRAME_BYTES: usize = 2360 * 1640 * 3 / 2; // 5,805,600 B
        let reader = thread::spawn(move || {
            let mut client = std::net::TcpStream::connect(addr).unwrap();
            let mut buf = vec![0u8; 65_536];
            let mut total = 0usize;
            // Pause briefly mid-frame to trigger WouldBlock backpressure
            while let Ok(n) = client.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n;
                if total == 65_536 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
            total
        });
        let (mut srv, _) = listener.accept().unwrap();
        srv.set_nodelay(true).unwrap();
        srv.set_nonblocking(true).unwrap();
        let frame = vec![0x5Au8; IPAD_FRAME_BYTES];
        let stop = AtomicBool::new(false);
        assert!(write_all_interruptible(&mut srv, &frame, &stop));
        let _ = srv.shutdown(Shutdown::Write);
        assert_eq!(reader.join().unwrap(), IPAD_FRAME_BYTES);
    }
}
