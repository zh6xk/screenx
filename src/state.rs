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
    #[allow(dead_code)]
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
/// Recycles `egui::ColorImage` buffers across frames so 60/120fps native Retina decoding performs
/// zero steady-state `VirtualAlloc`/page-fault allocations.
pub struct FrameStore {
    latest: Mutex<Option<Arc<VideoFrame>>>,
    image_pool: Mutex<Vec<egui::ColorImage>>,
    stats: Mutex<StreamStats>,
    repaint_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    vcam_tap: Mutex<Option<Sender<Arc<VideoFrame>>>>,
    recorder_tap: Mutex<Option<Sender<Arc<VideoFrame>>>>,
    auto_rot: Mutex<AutoRotationState>,
}

#[derive(Debug, Clone, Default)]
pub struct StreamStats {
    pub fps: f32,
    pub fps_frames_window: u32,
    pub fps_window_start: Option<Instant>,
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
    pub control_backend: String,
}

impl FrameStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(None),
            image_pool: Mutex::new(Vec::with_capacity(4)),
            stats: Mutex::new(StreamStats::default()),
            repaint_cb: Mutex::new(None),
            vcam_tap: Mutex::new(None),
            recorder_tap: Mutex::new(None),
            auto_rot: Mutex::new(AutoRotationState::default()),
        })
    }

    /// Reuses a hot, already page-faulted `egui::ColorImage` of exact `[width, height]` if available,
    /// avoiding 12+ MB per-frame `VirtualAlloc` page faults on Windows during 60/120fps native Retina capture.
    pub fn take_recycled_color_image(&self, width: usize, height: usize) -> Option<egui::ColorImage> {
        let mut pool = self.image_pool.lock();
        if let Some(pos) = pool.iter().position(|img| img.resolution() == [width, height]) {
            return Some(pool.swap_remove(pos));
        }
        None
    }

    fn recycle_frame(&self, old_frame: Arc<VideoFrame>) {
        if let Ok(vf) = Arc::try_unwrap(old_frame)
            && let Ok(img) = Arc::try_unwrap(vf.image)
        {
            let mut pool = self.image_pool.lock();
            if pool.len() < 4 {
                pool.push(img);
            }
        }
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
            match stats.fps_window_start {
                Some(win_start) => {
                    let dt = now.duration_since(win_start).as_secs_f32();
                    if dt > 2.0 {
                        stats.fps_window_start = Some(now);
                        stats.fps_frames_window = 0;
                    } else {
                        stats.fps_frames_window += 1;
                        if stats.fps == 0.0 && stats.fps_frames_window >= 4 && dt > 0.01 {
                            stats.fps = (stats.fps_frames_window as f32) / dt;
                        }
                        if dt >= 0.4 {
                            let win_fps = (stats.fps_frames_window as f32) / dt;
                            stats.fps = if stats.fps == 0.0 {
                                win_fps
                            } else {
                                stats.fps * 0.35 + win_fps * 0.65
                            };
                            stats.fps_frames_window = 0;
                            stats.fps_window_start = Some(now);
                        }
                    }
                }
                None => {
                    stats.fps_window_start = Some(now);
                    stats.fps_frames_window = 0;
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
        let prev = self.latest.lock().replace(arc_frame);
        if let Some(old_frame) = prev {
            self.recycle_frame(old_frame);
        }

        if let Some(cb) = self.repaint_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn latest(&self) -> Option<Arc<VideoFrame>> {
        self.latest.lock().clone()
    }

    pub fn clear(&self) {
        *self.latest.lock() = None;
        self.image_pool.lock().clear();
        *self.auto_rot.lock() = AutoRotationState::default();
        let mut stats = self.stats.lock();
        stats.fps = 0.0;
        stats.fps_frames_window = 0;
        stats.fps_window_start = None;
        stats.bitrate_mbps = 0.0;
        stats.bytes_window = 0;
        stats.bitrate_window_start = None;
        stats.width = 0;
        stats.height = 0;
        stats.last_frame_time = None;
    }

    /// Report hardware orientation (highest priority, immediate commit).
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

    /// Report visually detected orientation (2-hit hysteresis).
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

    pub fn set_control_status(&self, _capable: bool, backend: impl Into<String>) {
        self.stats.lock().control_backend = backend.into();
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
    #[serde(default)]
    pub needs_driver_install: bool,
    #[serde(default)]
    pub usb_pid: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionTransport {
    Usb,
    AirPlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlassStyle {
    FrostedAcrylic,
    FrostedMica,
    Solid,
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

const fn default_true() -> bool {
    true
}

/// Audio source mode for MP4 screen recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecordMicMode {
    /// Pure iPhone/iPad game & system audio only.
    #[default]
    PhoneOnly,
    /// Device audio mixed with Laptop Microphone.
    LaptopMic,
    /// Device audio mixed with Phone/Headset external mic.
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
            Self::PhoneOnly => "Audio Perangkat Saja",
            Self::LaptopMic => "+ Mic Laptop",
            Self::PhoneMic => "+ Mic Eksternal",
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
    pub always_on_top: bool,
    pub rotation: Rotation,
    pub audio_muted: bool,
    pub audio_volume: f32,
    pub airplay_name: String,
    pub airplay_enabled: bool,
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
            always_on_top: false,
            rotation: Rotation::Deg0,
            audio_muted: false,
            audio_volume: 0.90,
            airplay_name: "ScreenX".to_string(),
            airplay_enabled: true,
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
    SetAutoTrimBars(bool),
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    DevicesUpdated(Vec<DiscoveredDevice>),
    StatusMessage(String),
    ErrorMessage(String),
    DriverInstalling {
        device_name: String,
    },
    DriverInstallFinished {
        ok: bool,
        message: String,
    },
    Connected {
        device_name: String,
        transport: ConnectionTransport,
    },
    Disconnected,
    AirPlayReady {
        service_name: String,
        local_ip: String,
        port: u16,
    },
}

#[derive(Debug, Clone)]
pub enum BackendCommand {
    ConnectUsb(String),
    InstallUsbDriver { pid: u16, device_name: String },
    SetAutoTrimBars(bool),
    Disconnect,
    RestartAirPlay(String),
}

pub struct BackendChannels {
    pub cmd_tx: Sender<BackendCommand>,
    pub event_rx: Receiver<BackendEvent>,
}
