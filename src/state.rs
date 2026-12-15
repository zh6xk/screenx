use std::sync::Arc;
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// A decoded RGBA8888 video frame ready for zero-copy GPU upload.
#[derive(Clone)]
pub struct VideoFrame {
    pub width: usize,
    pub height: usize,
    /// Shared GPU-ready RGBA8888 image buffer (`width * height * 4` bytes).
    pub image: Arc<egui::ColorImage>,
    pub seq: u64,
}

impl VideoFrame {
    pub fn from_rgba(width: usize, height: usize, rgba: &[u8], seq: u64) -> Self {
        let image = Arc::new(egui::ColorImage::from_rgba_unmultiplied([width, height], rgba));
        Self {
            width,
            height,
            image,
            seq,
        }
    }

    pub fn from_color_image(image: egui::ColorImage, seq: u64) -> Self {
        let [width, height] = image.resolution();
        Self {
            width,
            height,
            image: Arc::new(image),
            seq,
        }
    }

    /// Raw tightly-packed RGBA8888 byte slice (`width * height * 4`).
    pub fn rgba_bytes(&self) -> &[u8] {
        const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);
        let pixels = self.image.pixels();
        unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast::<u8>(), pixels.len() * 4) }
    }
}

/// Shared latest-frame slot so the UI always renders the freshest frame with zero queueing lag.
pub struct FrameStore {
    latest: Mutex<Option<Arc<VideoFrame>>>,
    stats: Mutex<StreamStats>,
    repaint_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

#[derive(Debug, Clone, Default)]
pub struct StreamStats {
    pub fps: f32,
    pub bitrate_mbps: f32,
    pub bytes_window: u64,
    pub bitrate_window_start: Option<Instant>,
    pub width: usize,
    pub height: usize,
    pub codec: String,
    pub transport: String,
    pub frames_received: u64,
    pub last_frame_time: Option<Instant>,
    pub audio_active: bool,
    pub control_capable: bool,
    pub control_backend: String,
}

impl FrameStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(None),
            stats: Mutex::new(StreamStats::default()),
            repaint_cb: Mutex::new(None),
        })
    }

    pub fn set_repaint_callback(&self, cb: impl Fn() + Send + Sync + 'static) {
        *self.repaint_cb.lock() = Some(Box::new(cb));
    }

    pub fn push_frame(&self, frame: VideoFrame, codec: &str, transport: &str) {
        let now = Instant::now();
        {
            let mut stats = self.stats.lock();
            if let Some(prev) = stats.last_frame_time {
                let dt = now.duration_since(prev).as_secs_f32();
                if dt > 0.0001 && dt < 2.0 {
                    let inst_fps = 1.0 / dt;
                    stats.fps = if stats.fps == 0.0 {
                        inst_fps
                    } else {
                        stats.fps * 0.85 + inst_fps * 0.15
                    };
                }
            }
            stats.width = frame.width;
            stats.height = frame.height;
            stats.codec = codec.to_string();
            stats.transport = transport.to_string();
            stats.frames_received += 1;
            stats.last_frame_time = Some(now);
        }
        *self.latest.lock() = Some(Arc::new(frame));
        if let Some(cb) = self.repaint_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn latest(&self) -> Option<Arc<VideoFrame>> {
        self.latest.lock().clone()
    }

    pub fn clear(&self) {
        *self.latest.lock() = None;
        let mut stats = self.stats.lock();
        stats.fps = 0.0;
        stats.bitrate_mbps = 0.0;
        stats.bytes_window = 0;
        stats.bitrate_window_start = None;
        stats.last_frame_time = None;
    }

    pub fn record_received_bytes(&self, bytes: usize) {
        let now = Instant::now();
        let mut stats = self.stats.lock();
        stats.bytes_window += bytes as u64;
        match stats.bitrate_window_start {
            Some(start) => {
                let dt = now.duration_since(start).as_secs_f32();
                if dt >= 0.5 {
                    let inst_mbps = (stats.bytes_window as f32 * 8.0) / (dt * 1_000_000.0);
                    stats.bitrate_mbps = if stats.bitrate_mbps == 0.0 {
                        inst_mbps
                    } else {
                        stats.bitrate_mbps * 0.5 + inst_mbps * 0.5
                    };
                    stats.bytes_window = 0;
                    stats.bitrate_window_start = Some(now);
                }
            }
            None => {
                stats.bitrate_window_start = Some(now);
            }
        }
    }

    pub fn stats(&self) -> StreamStats {
        self.stats.lock().clone()
    }

    pub fn set_control_status(&self, capable: bool, backend: impl Into<String>) {
        let mut stats = self.stats.lock();
        stats.control_capable = capable;
        stats.control_backend = backend.into();
    }

    pub fn set_audio_active(&self, active: bool) {
        self.stats.lock().audio_active = active;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    pub id: String,
    pub name: String,
    pub model: String,
    pub ios_version: String,
    pub transport: ConnectionTransport,
    pub paired: bool,
    pub supports_control: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionTransport {
    Usb,
    AirPlay,
    Demo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlassStyle {
    /// Windows 10 & 11 frosted Acrylic blur
    FrostedAcrylic,
    /// Windows 11 Mica desktop-tinted backdrop
    FrostedMica,
    /// Crisp opaque macOS surface
    Solid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScaleMode {
    Fit,
    Fill,
    ActualSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rotation {
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub fn next(self) -> Self {
        match self {
            Rotation::Deg0 => Rotation::Deg90,
            Rotation::Deg90 => Rotation::Deg180,
            Rotation::Deg180 => Rotation::Deg270,
            Rotation::Deg270 => Rotation::Deg0,
        }
    }

    pub fn degrees(self) -> u16 {
        match self {
            Rotation::Deg0 => 0,
            Rotation::Deg90 => 90,
            Rotation::Deg180 => 180,
            Rotation::Deg270 => 270,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplaySettings {
    pub dark_mode: bool,
    pub glass_style: GlassStyle,
    /// Background tint alpha (0.25..=1.0)
    pub glass_opacity: f32,
    pub show_bezel: bool,
    pub always_on_top: bool,
    pub show_stats_hud: bool,
    pub scale_mode: ScaleMode,
    pub rotation: Rotation,
    /// Target USB CoreDevice HEVC bitrate in Mbps (6..=60, default 40 Mbps).
    pub video_bitrate_mbps: u32,
    /// Attach CoreDevice Universal HID for PC mouse/keyboard control.
    /// Off by default so iOS does not switch AssistiveTouch into virtual pointer mode.
    pub remote_control_enabled: bool,
    pub audio_muted: bool,
    pub audio_volume: f32,
    pub airplay_name: String,
    pub airplay_enabled: bool,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            dark_mode: true,
            glass_style: GlassStyle::FrostedAcrylic,
            glass_opacity: 0.78,
            show_bezel: true,
            always_on_top: false,
            show_stats_hud: false,
            scale_mode: ScaleMode::Fit,
            rotation: Rotation::Deg0,
            video_bitrate_mbps: 40,
            remote_control_enabled: false,
            audio_muted: false,
            audio_volume: 0.85,
            airplay_name: "ScreenX".to_string(),
            airplay_enabled: true,
        }
    }
}

/// Normalized [0.0..1.0] bounding box on the mirrored screen.
#[derive(Debug, Clone)]
pub struct OcrRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone)]
pub struct OcrLine {
    pub text: String,
    pub bounds: OcrRect,
}

#[derive(Debug, Clone, Default)]
pub struct OcrResult {
    pub lines: Vec<OcrLine>,
    pub full_text: String,
    pub language: String,
    pub duration_ms: u64,
}

/// Commands sent from UI to the active iOS input/control backend.
#[derive(Debug, Clone)]
pub enum InputCommand {
    /// Pointer down at normalized screen coordinates (0.0..=1.0).
    PointerDown { x: f32, y: f32 },
    /// Pointer drag/move at normalized screen coordinates (0.0..=1.0).
    PointerMove { x: f32, y: f32 },
    /// Pointer up at normalized screen coordinates (0.0..=1.0).
    PointerUp { x: f32, y: f32 },
    /// Trackpad/mouse wheel scroll delta.
    Scroll { dx: f32, dy: f32 },
    /// Type UTF-8 text string (also used for Paste and alphanumeric PINs).
    TypeText(String),
    /// Press a hardware/system key.
    KeyPress(SystemKey),
    /// Send a numeric PIN unlock sequence (taps lock screen keypad or types digits).
    UnlockPin(String),
    /// Push text to the iOS device clipboard (CoreDevice Pasteboard or WDA).
    SetDeviceClipboard(String),
    /// Pull text from the iOS device clipboard.
    PullDeviceClipboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemKey {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    Backspace,
    Enter,
    Escape,
    Tab,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
}

/// Backend status events sent to the UI.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    DevicesUpdated(Vec<DiscoveredDevice>),
    StatusMessage(String),
    ErrorMessage(String),
    Connected {
        device_name: String,
        transport: ConnectionTransport,
        control_capable: bool,
    },
    Disconnected,
    AirPlayReady {
        service_name: String,
        local_ip: String,
        port: u16,
    },
    DeviceClipboardReceived(String),
}

/// Control messages from UI to the backend orchestrator.
#[derive(Debug, Clone)]
pub enum BackendCommand {
    ConnectUsb(String),
    SetBitrateMbps(u32),
    SetRemoteControl(bool),
    Disconnect,
    StartDemo,
    StopDemo,
    RestartAirPlay(String),
    Input(InputCommand),
}

pub struct BackendChannels {
    pub cmd_tx: Sender<BackendCommand>,
    pub event_rx: Receiver<BackendEvent>,
}
