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

#[derive(Default)]
struct AutoRotationState {
    committed: Option<Rotation>,
    candidate: Option<Rotation>,
    streak: u8,
    pending_for_ui: Option<Rotation>,
    cvo_seen: bool,
}

/// Shared latest-frame slot so the UI always renders the freshest frame with zero queueing lag.
pub struct FrameStore {
    latest: Mutex<Option<Arc<VideoFrame>>>,
    stats: Mutex<StreamStats>,
    repaint_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    vcam_tap: Mutex<Option<Sender<Arc<VideoFrame>>>>,
    recorder_tap: Mutex<Option<Sender<Arc<VideoFrame>>>>,
    auto_rot: Mutex<AutoRotationState>,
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
            vcam_tap: Mutex::new(None),
            recorder_tap: Mutex::new(None),
            auto_rot: Mutex::new(AutoRotationState::default()),
        })
    }

    pub fn set_repaint_callback(&self, cb: impl Fn() + Send + Sync + 'static) {
        *self.repaint_cb.lock() = Some(Box::new(cb));
    }

    pub fn set_vcam_tap(&self, tap: Option<Sender<Arc<VideoFrame>>>) {
        *self.vcam_tap.lock() = tap;
    }

    pub fn set_recorder_tap(&self, tap: Option<Sender<Arc<VideoFrame>>>) {
        *self.recorder_tap.lock() = tap;
    }

    pub fn request_repaint(&self) {
        if let Some(cb) = self.repaint_cb.lock().as_ref() {
            cb();
        }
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
            if stats.codec != codec {
                stats.codec = codec.to_string();
            }
            if stats.transport != transport {
                stats.transport = transport.to_string();
            }
            stats.frames_received += 1;
            stats.last_frame_time = Some(now);
        }

        let arc_frame = Arc::new(frame);
        if let Some(tx) = self.vcam_tap.lock().as_ref() {
            let _ = tx.try_send(Arc::clone(&arc_frame));
        }
        if let Some(tx) = self.recorder_tap.lock().as_ref() {
            let _ = tx.try_send(Arc::clone(&arc_frame));
        }
        *self.latest.lock() = Some(arc_frame);

        if let Some(cb) = self.repaint_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn latest(&self) -> Option<Arc<VideoFrame>> {
        self.latest.lock().clone()
    }

    pub fn clear(&self) {
        *self.latest.lock() = None;
        *self.auto_rot.lock() = AutoRotationState::default();
        let mut stats = self.stats.lock();
        stats.fps = 0.0;
        stats.bitrate_mbps = 0.0;
        stats.bytes_window = 0;
        stats.bitrate_window_start = None;
        stats.last_frame_time = None;
    }

    /// Report hardware RTP CVO orientation (highest priority, immediate commit).
    pub fn report_cvo_rotation(&self, rot: Rotation) {
        let mut ar = self.auto_rot.lock();
        ar.cvo_seen = true;
        if ar.committed != Some(rot) {
            ar.committed = Some(rot);
            ar.candidate = Some(rot);
            ar.streak = 2;
            ar.pending_for_ui = Some(rot);
        }
    }

    /// Report visually detected orientation from iOS Home Indicator / aspect ratio (2-hit hysteresis).
    pub fn report_visual_rotation(&self, rot: Rotation) {
        let mut ar = self.auto_rot.lock();
        if ar.cvo_seen {
            return;
        }
        if ar.candidate == Some(rot) {
            ar.streak = ar.streak.saturating_add(1);
        } else {
            ar.candidate = Some(rot);
            ar.streak = 1;
        }
        if ar.streak >= 2 && ar.committed != Some(rot) {
            ar.committed = Some(rot);
            ar.pending_for_ui = Some(rot);
        }
    }

    /// Drain a newly committed auto-rotation transition so the UI updates Stage, VCam, and Recorder.
    pub fn take_pending_auto_rotation(&self) -> Option<Rotation> {
        self.auto_rot.lock().pending_for_ui.take()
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
    FrostedAcrylic,
    FrostedMica,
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

/// USB mirroring engine selection: DouWan-style `Dock Connector` vs Apple `CoreDevice`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum UsbMirrorMode {
    /// DouWan-style QuickTime/Valeria USB Bulk AV mode: iPhone displays **"Dock Connector"**,
    /// streams lossless 48 kHz LPCM audio + hardware video with zero DDI/Developer Mode required.
    #[default]
    DockConnector,
    /// iOS 17+ CoreDevice DisplayService tunnel: iPhone displays *Paired Computer*, supports USB HID control.
    CoreDevice,
}

impl UsbMirrorMode {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::DockConnector => "Dock Connector ★",
            Self::CoreDevice => "Computer (HID)",
        }
    }
}

/// Status bar & display profile for USB `Dock Connector` (`0xFF/0x2A`):
/// - `PureNative`: `"Valeria": false`, `DisplaySize: 1920.0 x 1200.0` — Pure hardware Dock Connector
///   (`SCREEN_MODE_DEVICE_BASE`) keeping the iPhone's **real clock & real battery** (`jam & baterai asli`).
/// - `Presentation941`: `"Valeria": true`, `DisplaySize: 1024.0 x 720.0` — Apple/DouWan `9:41`
///   presentation status bar override & full battery indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DockStatusBarMode {
    #[default]
    PureNative,
    Presentation941,
}

impl DockStatusBarMode {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::PureNative => "Asli (Murni) ★",
            Self::Presentation941 => "Demo 9:41",
        }
    }
}

const fn default_true() -> bool {
    true
}

/// Audio source mode for MP4 screen recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecordMicMode {
    /// Pure iPhone game/system audio only.
    #[default]
    PhoneOnly,
    /// iPhone audio mixed with Laptop Microphone.
    LaptopMic,
    /// iPhone audio mixed with Phone/Headset external mic (or pure iPhone audio if none attached).
    PhoneMic,
}

impl RecordMicMode {
    pub fn next(self) -> Self {
        match self {
            Self::PhoneOnly => Self::LaptopMic,
            Self::LaptopMic => Self::PhoneMic,
            Self::PhoneMic => Self::PhoneOnly,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::PhoneOnly => "Audio HP Saja",
            Self::LaptopMic => "+ Mic Laptop",
            Self::PhoneMic => "+ Mic HP",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::PhoneOnly => "Audio HP",
            Self::LaptopMic => "Mic Laptop",
            Self::PhoneMic => "Mic HP",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplaySettings {
    pub dark_mode: bool,
    pub glass_style: GlassStyle,
    pub glass_opacity: f32,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    pub show_bezel: bool,
    pub always_on_top: bool,
    pub show_stats_hud: bool,
    pub scale_mode: ScaleMode,
    pub rotation: Rotation,
    /// Sweet-spot 20 Mbps default keeps iOS ProMotion 120Hz cool during PUBG Mobile while staying sharp.
    pub video_bitrate_mbps: u32,
    pub remote_control_enabled: bool,
    pub audio_muted: bool,
    pub audio_volume: f32,
    pub airplay_name: String,
    pub airplay_enabled: bool,
    #[serde(default)]
    pub usb_mirror_mode: UsbMirrorMode,
    #[serde(default)]
    pub dock_status_bar_mode: DockStatusBarMode,
    #[serde(default = "default_true")]
    pub dock_auto_trim_bars: bool,
    #[serde(default)]
    pub record_mic_mode: RecordMicMode,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            dark_mode: true,
            glass_style: GlassStyle::FrostedMica,
            glass_opacity: 0.94,
            sidebar_collapsed: false,
            show_bezel: false,
            always_on_top: false,
            show_stats_hud: false,
            scale_mode: ScaleMode::Fit,
            rotation: Rotation::Deg0,
            video_bitrate_mbps: 20,
            remote_control_enabled: false,
            audio_muted: false,
            audio_volume: 0.90,
            airplay_name: "ScreenX".to_string(),
            airplay_enabled: true,
            usb_mirror_mode: UsbMirrorMode::DockConnector,
            dock_status_bar_mode: DockStatusBarMode::PureNative,
            dock_auto_trim_bars: true,
            record_mic_mode: RecordMicMode::PhoneOnly,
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

#[derive(Debug, Clone)]
pub enum InputCommand {
    PointerDown { x: f32, y: f32 },
    PointerMove { x: f32, y: f32 },
    PointerUp,
    Scroll { dx: f32, dy: f32 },
    TypeText(String),
    KeyPress(SystemKey),
    UnlockPin(String),
    SetDeviceClipboard(String),
    PullDeviceClipboard,
    SetDockOptions {
        status_bar_mode: DockStatusBarMode,
        auto_trim_bars: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemKey {
    Home,
    Lock,
    Backspace,
    Enter,
    Escape,
    Tab,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
}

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

#[derive(Debug, Clone)]
pub enum BackendCommand {
    ConnectUsb(String),
    SetUsbMirrorMode(UsbMirrorMode),
    SetDockOptions {
        status_bar_mode: DockStatusBarMode,
        auto_trim_bars: bool,
    },
    SetBitrateMbps(u32),
    SetRemoteControl(bool),
    Disconnect,
    StartDemo,
    RestartAirPlay(String),
    Input(InputCommand),
}

pub struct BackendChannels {
    pub cmd_tx: Sender<BackendCommand>,
    pub event_rx: Receiver<BackendEvent>,
}
