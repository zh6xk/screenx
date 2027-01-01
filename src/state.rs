use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::time::Instant;
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

/// Monotonic Windows QPC tick timestamp (10 MHz on Windows 10/11) used for sub-millisecond
/// hardware VBlank synchronization and jitter-free frame pacing.
#[inline]
pub fn qpc_now_ticks() -> i64 {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
        }
        let mut t: i64 = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut t);
        }
        t
    }
    #[cfg(not(windows))]
    {
        use std::sync::OnceLock;
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let o = ORIGIN.get_or_init(Instant::now);
        o.elapsed().as_nanos() as i64 / 100
    }
}

/// Windows QPC frequency in ticks per second.
#[inline]
pub fn qpc_frequency() -> i64 {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        static FREQ: OnceLock<i64> = OnceLock::new();
        *FREQ.get_or_init(|| {
            unsafe extern "system" {
                fn QueryPerformanceFrequency(lp_frequency: *mut i64) -> i32;
            }
            let mut f: i64 = 10_000_000;
            unsafe {
                let _ = QueryPerformanceFrequency(&mut f);
            }
            f.max(1)
        })
    }
    #[cfg(not(windows))]
    {
        10_000_000
    }
}

/// Planar / Semi-Planar YUV chroma layout uploaded directly to the Direct3D 9 / OpenGL GPU shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvChromaLayout {
    /// Planar 4:4:4 (`Y`: `w*h`, `U`: `w*h`, `V`: `w*h`).
    I444,
    /// Planar 4:2:2 (`Y`: `w*h`, `U`: `ceil(w/2)*h`, `V`: `ceil(w/2)*h`).
    I422,
    /// Planar 4:2:0 (`Y`: `w*h`, `U`: `ceil(w/2)*ceil(h/2)`, `V`: `ceil(w/2)*ceil(h/2)`).
    I420,
    /// Semi-Planar 4:2:0 (`Y`: `w*h`, interleaved `UV`: `ceil(w/2)*2 * ceil(h/2)`).
    Nv12,
}

impl YuvChromaLayout {
    #[inline]
    pub fn chroma_dims(self, width: usize, height: usize) -> (usize, usize) {
        match self {
            Self::I444 => (width, height),
            Self::I422 => (width.div_ceil(2), height),
            Self::I420 | Self::Nv12 => (width.div_ceil(2), height.div_ceil(2)),
        }
    }

    #[inline]
    pub fn total_bytes(self, width: usize, height: usize) -> usize {
        let y_len = width * height;
        let (cw, ch) = self.chroma_dims(width, height);
        y_len + cw * ch * 2
    }
}

/// Zero-copy strided plane descriptor shared across `AvFrame` and `Packed` YUV storage.
#[derive(Clone, Copy)]
pub struct YuvPlaneView<'a> {
    pub ptr: *const u8,
    pub stride: isize,
    pub row_bytes: usize,
    pub rows: usize,
    pub _marker: std::marker::PhantomData<&'a [u8]>,
}

impl<'a> YuvPlaneView<'a> {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            ptr: std::ptr::null(),
            stride: 0,
            row_bytes: 0,
            rows: 0,
            _marker: std::marker::PhantomData,
        }
    }

    #[inline]
    pub fn row(&self, r: usize) -> &'a [u8] {
        debug_assert!(r < self.rows && !self.ptr.is_null());
        unsafe {
            std::slice::from_raw_parts(self.ptr.offset((r as isize) * self.stride), self.row_bytes)
        }
    }
}

/// Zero-copy FFmpeg `AVFrame` backing (`av_frame_move_ref` -> GPU upload -> `av_frame_free`).
/// Eliminates the 9 MB/frame (`542 MB/s` @ 60fps) CPU copy and 36–54 MB Rust `yuv_pool` heap!
pub struct AvFrameBacking {
    frame_ptr: *mut u8,
    free_fn: unsafe extern "C" fn(*mut *mut u8),
    planes: [*const u8; 3],
    strides: [isize; 3],
}

// SAFETY: Decoded FFmpeg AVFrame buffers are immutable once handed off by `avcodec_receive_frame`
// and reference-counted with C11 atomics (`AVBufferRef`). `free_fn` lives in a `'static` OnceLock DLL.
unsafe impl Send for AvFrameBacking {}
unsafe impl Sync for AvFrameBacking {}

impl AvFrameBacking {
    /// # Safety
    /// `frame_ptr` must be an owned `AVFrame*` allocated by `av_frame_alloc` whose plane pointers
    /// remain valid until `free_fn(&mut frame_ptr)` is called.
    pub unsafe fn new(
        frame_ptr: *mut u8,
        free_fn: unsafe extern "C" fn(*mut *mut u8),
        planes: [*const u8; 3],
        strides: [isize; 3],
    ) -> Self {
        Self {
            frame_ptr,
            free_fn,
            planes,
            strides,
        }
    }
}

impl Drop for AvFrameBacking {
    fn drop(&mut self) {
        if !self.frame_ptr.is_null() {
            unsafe {
                (self.free_fn)(&mut self.frame_ptr);
            }
        }
    }
}

pub enum YuvFrameStorage {
    Packed {
        data: Vec<u8>,
        recycle_pool: Option<Arc<Mutex<Vec<Vec<u8>>>>>,
    },
    AvFrame(AvFrameBacking),
}

/// Zero-RGBA planar/semi-planar YUV video frame sent directly from decoder (`avcodec` / `Y4M`)
/// to `Direct3D 11`, `Direct3D 9`, or `OpenGL`.
pub struct YuvVideoFrame {
    pub width: usize,
    pub height: usize,
    pub layout: YuvChromaLayout,
    pub full_range: bool,
    pub seq: u64,
    pub storage: YuvFrameStorage,
}

impl Drop for YuvVideoFrame {
    fn drop(&mut self) {
        if let YuvFrameStorage::Packed {
            data,
            recycle_pool: Some(pool_arc),
        } = &mut self.storage
            && data.capacity() >= 64 * 1024
        {
            let mut buf = std::mem::take(data);
            buf.clear();
            let mut pool = pool_arc.lock();
            if pool.len() < 2 {
                pool.push(buf);
            }
        }
    }
}

impl YuvVideoFrame {
    pub fn from_packed(
        width: usize,
        height: usize,
        layout: YuvChromaLayout,
        full_range: bool,
        data: Vec<u8>,
        seq: u64,
        recycle_pool: Option<Arc<Mutex<Vec<Vec<u8>>>>>,
    ) -> Self {
        Self {
            width,
            height,
            layout,
            full_range,
            seq,
            storage: YuvFrameStorage::Packed { data, recycle_pool },
        }
    }

    pub fn from_avframe(
        width: usize,
        height: usize,
        layout: YuvChromaLayout,
        full_range: bool,
        backing: AvFrameBacking,
        seq: u64,
    ) -> Self {
        Self {
            width,
            height,
            layout,
            full_range,
            seq,
            storage: YuvFrameStorage::AvFrame(backing),
        }
    }

    #[cfg(test)]
    #[inline]
    pub fn is_zero_copy_avframe(&self) -> bool {
        matches!(self.storage, YuvFrameStorage::AvFrame(_))
    }

    #[inline]
    pub fn has_valid_storage(&self) -> bool {
        match &self.storage {
            YuvFrameStorage::Packed { data, .. } => {
                data.len() >= self.layout.total_bytes(self.width, self.height)
            }
            YuvFrameStorage::AvFrame(b) => {
                !b.planes[0].is_null()
                    && !b.planes[1].is_null()
                    && (self.layout == YuvChromaLayout::Nv12 || !b.planes[2].is_null())
            }
        }
    }

    /// Returns zero-copy strided views for `[Y, U/UV, V]` usable by D3D11, D3D9, OpenGL, and matte trimmer.
    #[inline]
    pub fn plane_views(&self) -> [YuvPlaneView<'_>; 3] {
        let (cw, ch) = self.layout.chroma_dims(self.width, self.height);
        let c1_row_bytes = if self.layout == YuvChromaLayout::Nv12 {
            cw * 2
        } else {
            cw
        };
        match &self.storage {
            YuvFrameStorage::Packed { data, .. } => {
                let y_len = self.width * self.height;
                let yv = YuvPlaneView {
                    ptr: data.as_ptr(),
                    stride: self.width as isize,
                    row_bytes: self.width,
                    rows: self.height,
                    _marker: std::marker::PhantomData,
                };
                match self.layout {
                    YuvChromaLayout::Nv12 => [
                        yv,
                        YuvPlaneView {
                            ptr: unsafe { data.as_ptr().add(y_len) },
                            stride: c1_row_bytes as isize,
                            row_bytes: c1_row_bytes,
                            rows: ch,
                            _marker: std::marker::PhantomData,
                        },
                        YuvPlaneView::empty(),
                    ],
                    _ => {
                        let c_len = cw * ch;
                        [
                            yv,
                            YuvPlaneView {
                                ptr: unsafe { data.as_ptr().add(y_len) },
                                stride: cw as isize,
                                row_bytes: cw,
                                rows: ch,
                                _marker: std::marker::PhantomData,
                            },
                            YuvPlaneView {
                                ptr: unsafe { data.as_ptr().add(y_len + c_len) },
                                stride: cw as isize,
                                row_bytes: cw,
                                rows: ch,
                                _marker: std::marker::PhantomData,
                            },
                        ]
                    }
                }
            }
            YuvFrameStorage::AvFrame(b) => {
                let yv = YuvPlaneView {
                    ptr: b.planes[0],
                    stride: b.strides[0],
                    row_bytes: self.width,
                    rows: self.height,
                    _marker: std::marker::PhantomData,
                };
                let uv = YuvPlaneView {
                    ptr: b.planes[1],
                    stride: b.strides[1],
                    row_bytes: c1_row_bytes,
                    rows: ch,
                    _marker: std::marker::PhantomData,
                };
                let vv = if self.layout == YuvChromaLayout::Nv12 {
                    YuvPlaneView::empty()
                } else {
                    YuvPlaneView {
                        ptr: b.planes[2],
                        stride: b.strides[2],
                        row_bytes: cw,
                        rows: ch,
                        _marker: std::marker::PhantomData,
                    }
                };
                [yv, uv, vv]
            }
        }
    }

    #[inline]
    pub fn packed_data(&self) -> Option<&[u8]> {
        match &self.storage {
            YuvFrameStorage::Packed { data, .. } => Some(data.as_slice()),
            YuvFrameStorage::AvFrame(_) => None,
        }
    }

    /// Materializes a tightly-packed byte vector on demand (only for OCR / VCam / Recording / tests).
    pub fn copy_to_packed_vec(&self) -> Vec<u8> {
        if let Some(packed) = self.packed_data() {
            return packed.to_vec();
        }
        let total = self.layout.total_bytes(self.width, self.height);
        let mut out = vec![0u8; total];
        let [py, pu, pv] = self.plane_views();
        let mut off = 0usize;
        for plane in [py, pu, pv] {
            if plane.ptr.is_null() || plane.rows == 0 || plane.row_bytes == 0 {
                continue;
            }
            for r in 0..plane.rows {
                let row = plane.row(r);
                out[off..off + row.len()].copy_from_slice(row);
                off += row.len();
            }
        }
        out
    }
}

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

/// Lock-free real-time Audio Mixer state shared between UI, Recorder, and Live Streamer.
pub struct AudioMixerParams {
    phone_gain_x100: AtomicU16,
    phone_muted: AtomicBool,
    mic_gain_x100: AtomicU16,
    mic_muted: AtomicBool,
    mic_gate_x1000: AtomicU16,
}

impl Default for AudioMixerParams {
    fn default() -> Self {
        Self {
            phone_gain_x100: AtomicU16::new(90),
            phone_muted: AtomicBool::new(false),
            mic_gain_x100: AtomicU16::new(100),
            mic_muted: AtomicBool::new(false),
            mic_gate_x1000: AtomicU16::new(0),
        }
    }
}

impl AudioMixerParams {
    pub fn update(
        &self,
        phone_vol: f32,
        phone_muted: bool,
        mic_vol: f32,
        mic_muted: bool,
        mic_gate: f32,
    ) {
        self.phone_gain_x100.store(
            (phone_vol.clamp(0.0, 1.5) * 100.0).round() as u16,
            Ordering::Relaxed,
        );
        self.phone_muted.store(phone_muted, Ordering::Relaxed);
        self.mic_gain_x100.store(
            (mic_vol.clamp(0.0, 6.0) * 100.0).round() as u16,
            Ordering::Relaxed,
        );
        self.mic_muted.store(mic_muted, Ordering::Relaxed);
        self.mic_gate_x1000.store(
            (mic_gate.clamp(0.0, 0.25) * 1000.0).round() as u16,
            Ordering::Relaxed,
        );
    }

    pub fn phone_gain(&self) -> f32 {
        if self.phone_muted.load(Ordering::Relaxed) {
            0.0
        } else {
            self.phone_gain_x100.load(Ordering::Relaxed) as f32 / 100.0
        }
    }

    pub fn mic_gain(&self) -> f32 {
        if self.mic_muted.load(Ordering::Relaxed) {
            0.0
        } else {
            self.mic_gain_x100.load(Ordering::Relaxed) as f32 / 100.0
        }
    }

    pub fn mic_gate_threshold(&self) -> f32 {
        self.mic_gate_x1000.load(Ordering::Relaxed) as f32 / 1000.0
    }
}

/// Maps the Noise Gate slider value (`0.0..=0.20`) onto a perceptual peak dBFS threshold
/// (`None` when Off, otherwise `-60 dB .. -24 dB`) so normal laptop/headset speech is never muted.
pub fn mic_gate_threshold_db(slider_val: f32) -> Option<f32> {
    if slider_val <= 0.001 {
        None
    } else {
        let t = (slider_val / 0.20).clamp(0.0, 1.0);
        Some(-60.0 + t * 36.0)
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

/// Bounded overwrite-oldest frame ring (`cap = 2`) for zero-copy recorder/streamer video taps:
/// absorbs 60 Hz USB phase-beat jitter (zero 2-0-2-0 judder) while evicting stale frames
/// during encoder init or stalls so live video never lags behind audio.
pub(crate) struct LatestFrameRing<T> {
    buf: Mutex<VecDeque<T>>,
    cap: usize,
}

impl<T> LatestFrameRing<T> {
    pub(crate) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            buf: Mutex::new(VecDeque::with_capacity(cap)),
            cap,
        }
    }

    #[inline]
    pub(crate) fn push_overwrite(&self, item: T) {
        let mut q = self.buf.lock();
        while q.len() >= self.cap {
            q.pop_front();
        }
        q.push_back(item);
    }

    #[inline]
    pub(crate) fn pop_oldest(&self) -> Option<T> {
        self.buf.lock().pop_front()
    }

    #[inline]
    pub(crate) fn drain_to_latest(&self) -> Option<T> {
        let mut q = self.buf.lock();
        let latest = q.pop_back();
        q.clear();
        latest
    }
}

/// Shared latest-frame slot so the dedicated Direct3D 9 / OpenGL render engine always presents
/// the freshest YUV frame at hardware VSync with zero CPU RGBA conversion and zero queueing lag.
pub struct FrameStore {
    latest: Mutex<Option<Arc<VideoFrame>>>,
    latest_yuv: Mutex<Option<Arc<YuvVideoFrame>>>,
    yuv_pacing_queue: Mutex<VecDeque<(Arc<YuvVideoFrame>, i64)>>,
    pacing_queue_drops: AtomicU64,
    smooth_vsync_enabled: AtomicBool,
    image_pool: Mutex<Vec<egui::ColorImage>>,
    yuv_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    render_wake: Arc<(Mutex<u64>, Condvar)>,
    native_stage_active: AtomicBool,
    hw_decoder_mode: AtomicU8,
    color_space_mode: AtomicU8,
    prefer_hevc_444: AtomicBool,
    stats: Mutex<StreamStats>,
    repaint_cb: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    vcam_tap: Mutex<Option<Sender<Arc<VideoFrame>>>>,
    #[allow(clippy::type_complexity)]
    vcam_wake: Mutex<Option<Arc<(Mutex<u64>, Condvar)>>>,
    recorder_tap: Mutex<Option<Sender<Arc<VideoFrame>>>>,
    recorder_yuv_tap: Mutex<Option<Arc<LatestFrameRing<Arc<YuvVideoFrame>>>>>,
    streamer_yuv_tap: Mutex<Option<Arc<LatestFrameRing<Arc<YuvVideoFrame>>>>>,
    replay_buffer: Arc<crate::recorder::ReplayBuffer>,
    audio_mixer: Arc<AudioMixerParams>,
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
    pub hw_decoder_active: String,
    pub frames_received: u64,
    pub last_frame_time: Option<Instant>,
    pub audio_active: bool,
    pub control_backend: String,
}

impl FrameStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(None),
            latest_yuv: Mutex::new(None),
            yuv_pacing_queue: Mutex::new(VecDeque::with_capacity(2)),
            pacing_queue_drops: AtomicU64::new(0),
            smooth_vsync_enabled: AtomicBool::new(true),
            image_pool: Mutex::new(Vec::with_capacity(2)),
            yuv_pool: Arc::new(Mutex::new(Vec::with_capacity(2))),
            render_wake: Arc::new((Mutex::new(0u64), Condvar::new())),
            native_stage_active: AtomicBool::new(false),
            hw_decoder_mode: AtomicU8::new(HwDecoderMode::Auto as u8),
            color_space_mode: AtomicU8::new(VideoColorSpace::Bt601 as u8),
            prefer_hevc_444: AtomicBool::new(false),
            stats: Mutex::new(StreamStats::default()),
            repaint_cb: Mutex::new(None),
            vcam_tap: Mutex::new(None),
            vcam_wake: Mutex::new(None),
            recorder_tap: Mutex::new(None),
            recorder_yuv_tap: Mutex::new(None),
            streamer_yuv_tap: Mutex::new(None),
            replay_buffer: Arc::new(crate::recorder::ReplayBuffer::new()),
            audio_mixer: Arc::new(AudioMixerParams::default()),
            auto_rot: Mutex::new(AutoRotationState::default()),
        })
    }

    pub fn replay_buffer(&self) -> &Arc<crate::recorder::ReplayBuffer> {
        &self.replay_buffer
    }

    pub fn audio_mixer(&self) -> Arc<AudioMixerParams> {
        Arc::clone(&self.audio_mixer)
    }

    pub fn sync_audio_mixer(
        &self,
        phone_vol: f32,
        phone_muted: bool,
        mic_vol: f32,
        mic_muted: bool,
        mic_gate: f32,
    ) {
        self.audio_mixer
            .update(phone_vol, phone_muted, mic_vol, mic_muted, mic_gate);
    }

    pub fn render_wake_handle(&self) -> Arc<(Mutex<u64>, Condvar)> {
        Arc::clone(&self.render_wake)
    }

    pub fn notify_render_engine(&self) {
        let (lock, cv) = &*self.render_wake;
        let mut g = lock.lock();
        *g = g.wrapping_add(1);
        cv.notify_all();
    }

    pub fn set_native_stage_active(&self, active: bool) {
        self.native_stage_active.store(active, Ordering::Relaxed);
    }

    pub fn set_smooth_vsync_enabled(&self, enabled: bool) {
        let prev = self.smooth_vsync_enabled.swap(enabled, Ordering::Relaxed);
        if prev && !enabled {
            self.yuv_pacing_queue.lock().clear();
        }
    }

    /// Pops the next queued YUV frame for Native VSync pacing along with its arrival QPC tick
    /// and the number of frames still waiting behind it.
    pub fn pop_paced_yuv(&self) -> Option<(Arc<YuvVideoFrame>, i64, usize)> {
        let mut q = self.yuv_pacing_queue.lock();
        let (frame, arrival_qpc) = q.pop_front()?;
        let remaining = q.len();
        Some((frame, arrival_qpc, remaining))
    }

    /// Returns how many frames are currently buffered in the Native VSync micro-jitter queue.
    pub fn paced_yuv_len(&self) -> usize {
        self.yuv_pacing_queue.lock().len()
    }

    /// Returns and resets the count of frames evicted from `yuv_pacing_queue` because the queue
    /// was already full (for periodic decode-vs-present telemetry in `session.log`).
    pub fn take_pacing_queue_drops(&self) -> u64 {
        self.pacing_queue_drops.swap(0, Ordering::Relaxed)
    }

    pub fn is_native_stage_active(&self) -> bool {
        self.native_stage_active.load(Ordering::Relaxed)
    }

    pub fn hw_decoder_mode(&self) -> HwDecoderMode {
        HwDecoderMode::from_u8(self.hw_decoder_mode.load(Ordering::Relaxed))
    }

    pub fn set_hw_decoder_mode(&self, mode: HwDecoderMode) {
        self.hw_decoder_mode.store(mode as u8, Ordering::Relaxed);
    }

    pub fn color_space(&self) -> VideoColorSpace {
        VideoColorSpace::from_u8(self.color_space_mode.load(Ordering::Relaxed))
    }

    pub fn set_color_space(&self, cs: VideoColorSpace) {
        if self.color_space_mode.swap(cs as u8, Ordering::Relaxed) != cs as u8 {
            self.notify_render_engine();
        }
    }

    pub fn set_hw_decoder_label(&self, label: impl Into<String>) {
        self.stats.lock().hw_decoder_active = label.into();
    }

    pub fn prefer_hevc_444(&self) -> bool {
        self.prefer_hevc_444.load(Ordering::Relaxed)
    }

    pub fn set_prefer_hevc_444(&self, enabled: bool) {
        self.prefer_hevc_444.store(enabled, Ordering::Relaxed);
    }

    pub fn yuv_pool_handle(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
        Arc::clone(&self.yuv_pool)
    }

    /// Reuses a pre-faulted planar YUV byte buffer of at least `needed_len` bytes without zero-page-faulting 9 MB.
    #[allow(clippy::uninit_vec)]
    pub fn take_recycled_yuv_buf(&self, needed_len: usize) -> Vec<u8> {
        let mut pool = self.yuv_pool.lock();
        if let Some(pos) = pool.iter().position(|b| b.capacity() >= needed_len) {
            let mut buf = pool.swap_remove(pos);
            // SAFETY: `buf.capacity() >= needed_len` and `u8` has no drop glue; callers immediately overwrite `..needed_len`.
            unsafe {
                buf.set_len(needed_len);
            }
            return buf;
        }
        vec![0u8; needed_len]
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
            if pool.is_empty() {
                pool.push(img);
            }
        }
    }

    pub fn set_repaint_callback(&self, cb: impl Fn() + Send + Sync + 'static) {
        *self.repaint_cb.lock() = Some(Box::new(cb));
    }

    #[allow(dead_code)]
    pub fn set_vcam_tap(&self, tap: Option<Sender<Arc<VideoFrame>>>) {
        *self.vcam_tap.lock() = tap;
    }

    /// Zero-copy latest-frame wake handle for Virtual Camera: avoids CPU YUV->RGBA conversion
    /// on the live decoder thread and eliminates FIFO queue lag completely.
    pub fn set_vcam_wake(&self, wake: Option<Arc<(Mutex<u64>, Condvar)>>) {
        *self.vcam_wake.lock() = wake;
    }

    fn notify_vcam(&self) {
        if let Some(wake) = self.vcam_wake.lock().as_ref() {
            let (lock, cv) = &**wake;
            let mut g = lock.lock();
            *g = g.wrapping_add(1);
            cv.notify_one();
        }
    }

    pub fn set_recorder_tap(&self, tap: Option<Sender<Arc<VideoFrame>>>) {
        *self.recorder_tap.lock() = tap;
    }

    /// Zero-copy planar YUV tap for screen recording: avoids CPU YUV->RGBA conversion on the
    /// live decoder thread and uses an overwrite-oldest ring so stalls never trap stale frames.
    pub(crate) fn set_recorder_yuv_tap(
        &self,
        tap: Option<Arc<LatestFrameRing<Arc<YuvVideoFrame>>>>,
    ) {
        *self.recorder_yuv_tap.lock() = tap;
    }

    /// Zero-copy planar YUV tap for live streaming: O(1) atomic Arc clone independent from recorder.
    pub(crate) fn set_streamer_yuv_tap(
        &self,
        tap: Option<Arc<LatestFrameRing<Arc<YuvVideoFrame>>>>,
    ) {
        *self.streamer_yuv_tap.lock() = tap;
    }

    pub fn request_repaint(&self) {
        if let Some(cb) = self.repaint_cb.lock().as_ref() {
            cb();
        }
    }

    fn record_frame_arrival_stats(&self, width: usize, height: usize, codec: &str, transport: &str) -> u64 {
        let now = Instant::now();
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
        stats.width = width;
        stats.height = height;
        if stats.codec != codec {
            stats.codec = codec.to_string();
        }
        if stats.transport != transport {
            stats.transport = transport.to_string();
        }
        stats.frames_received += 1;
        stats.last_frame_time = Some(now);
        stats.frames_received
    }

    /// Zero-RGBA fast path: publishes a planar/NV12 YUV frame directly to the Direct3D 9 / OpenGL
    /// render engine thread without touching `egui` textures or doing CPU color conversion.
    pub fn push_yuv_frame(&self, yuv: YuvVideoFrame, codec: &str, transport: &str) {
        let count = self.record_frame_arrival_stats(yuv.width, yuv.height, codec, transport);
        let mut yuv = yuv;
        if let YuvFrameStorage::Packed {
            recycle_pool: rp @ None,
            ..
        } = &mut yuv.storage
        {
            *rp = Some(self.yuv_pool_handle());
        }
        let arc_yuv = Arc::new(yuv);

        // 1. ALWAYS publish to GPU display FIRST (0 ms display delay even while recording or using VCam!)
        if self.smooth_vsync_enabled.load(Ordering::Relaxed) {
            let now_qpc = qpc_now_ticks();
            let mut q = self.yuv_pacing_queue.lock();
            // 2-slot micro-jitter pacing buffer: prevents frame overwrites while `screenx-video-stage`
            // sleeps until hardware VBlank while bounding worst-case queue lag to 1 extra frame.
            let mut dropped = 0u64;
            while q.len() >= 2 {
                q.pop_front();
                dropped += 1;
            }
            if dropped > 0 {
                self.pacing_queue_drops.fetch_add(dropped, Ordering::Relaxed);
            }
            q.push_back((Arc::clone(&arc_yuv), now_qpc));
        }

        let _prev_yuv = self.latest_yuv.lock().replace(Arc::clone(&arc_yuv));

        // Wake the dedicated Direct3D 11 / Direct3D 9 / OpenGL render thread IMMEDIATELY!
        self.notify_render_engine();
        self.notify_vcam();

        // 2. Zero-copy YUV recorder & streamer taps: O(1) atomic Arc clone (0 bytes copied, 0 CPU on decoder thread!)
        if let Some(ring) = self.recorder_yuv_tap.lock().as_ref() {
            ring.push_overwrite(Arc::clone(&arc_yuv));
        }
        if let Some(ring) = self.streamer_yuv_tap.lock().as_ref() {
            ring.push_overwrite(Arc::clone(&arc_yuv));
        }

        // 3. Only convert YUV -> RGBA when a legacy RGBA tap is explicitly registered
        let need_rgba_tap =
            self.vcam_tap.lock().is_some() || self.recorder_tap.lock().is_some();
        if need_rgba_tap {
            let cs = self.color_space();
            let vf = Arc::new(crate::video::yuv_frame_to_rgba_video_frame(
                &arc_yuv,
                cs,
                self,
            ));
            if let Some(tx) = self.vcam_tap.lock().as_ref() {
                let _ = tx.try_send(Arc::clone(&vf));
            }
            if let Some(tx) = self.recorder_tap.lock().as_ref() {
                let _ = tx.try_send(Arc::clone(&vf));
            }
            let prev_rgba = self.latest.lock().replace(vf);
            if let Some(old_rgba) = prev_rgba {
                self.recycle_frame(old_rgba);
            }
        }

        // Keep `egui` UI thread near 0% CPU when native D3D11/D3D9/OpenGL stage is active:
        // only wake `egui` on frame #1-2 (to dismiss loading state) or every 60 frames (~1 Hz HUD stats refresh).
        if (!self.is_native_stage_active() || count <= 2 || count.is_multiple_of(60))
            && let Some(cb) = self.repaint_cb.lock().as_ref() {
                cb();
            }
    }

    pub fn push_frame(&self, frame: VideoFrame, codec: &str, transport: &str) {
        let _ = self.record_frame_arrival_stats(frame.width, frame.height, codec, transport);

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

        self.notify_render_engine();
        self.notify_vcam();
        if let Some(cb) = self.repaint_cb.lock().as_ref() {
            cb();
        }
    }

    pub fn latest_yuv(&self) -> Option<Arc<YuvVideoFrame>> {
        self.latest_yuv.lock().clone()
    }

    pub fn has_any_frame(&self) -> bool {
        self.latest_yuv.lock().is_some() || self.latest.lock().is_some()
    }

    #[cfg(test)]
    pub fn has_cached_rgba(&self) -> bool {
        self.latest.lock().is_some()
    }

    pub fn latest(&self) -> Option<Arc<VideoFrame>> {
        let yuv_opt = self.latest_yuv.lock().clone();
        let rgba_opt = self.latest.lock().clone();
        match (yuv_opt, rgba_opt) {
            (Some(yf), Some(rf)) if rf.seq >= yf.seq => Some(rf),
            (Some(yf), _) => {
                let cs = self.color_space();
                let converted = Arc::new(crate::video::yuv_frame_to_rgba_video_frame(&yf, cs, self));
                let prev = self.latest.lock().replace(Arc::clone(&converted));
                if let Some(old) = prev {
                    self.recycle_frame(old);
                }
                Some(converted)
            }
            (None, rgba) => rgba,
        }
    }

    /// Drops any queued pacing frames (e.g. during a live decoder switch) while keeping the
    /// last displayed frame visible so there is zero black blink.
    pub fn clear_pacing_queue(&self) {
        self.yuv_pacing_queue.lock().clear();
    }

    /// Reclaims temporary CPU-side RGBA OCR/fallback buffers (`latest` + `image_pool`) without
    /// touching the active zero-copy YUV stream (`latest_yuv`).
    pub fn clear_rgba_cache(&self) {
        *self.latest.lock() = None;
        let mut p = self.image_pool.lock();
        p.clear();
        p.shrink_to_fit();
    }

    pub fn clear(&self) {
        *self.latest.lock() = None;
        *self.latest_yuv.lock() = None;
        {
            let mut q = self.yuv_pacing_queue.lock();
            q.clear();
            q.shrink_to_fit();
        }
        {
            let mut p = self.image_pool.lock();
            p.clear();
            p.shrink_to_fit();
        }
        {
            let mut p = self.yuv_pool.lock();
            p.clear();
            p.shrink_to_fit();
        }
        *self.auto_rot.lock() = AutoRotationState::default();
        self.replay_buffer.clear();
        let mut stats = self.stats.lock();
        stats.fps = 0.0;
        stats.fps_frames_window = 0;
        stats.fps_window_start = None;
        stats.bitrate_mbps = 0.0;
        stats.bytes_window = 0;
        stats.bitrate_window_start = None;
        stats.width = 0;
        stats.height = 0;
        stats.hw_decoder_active.clear();
        stats.last_frame_time = None;
        drop(stats);
        self.notify_render_engine();
        // On disconnect, politely hint Windows to reclaim freed session pages so idle RAM drops immediately.
        #[cfg(windows)]
        {
            unsafe extern "system" {
                fn GetCurrentProcess() -> *mut std::ffi::c_void;
                fn SetProcessWorkingSetSize(h: *mut std::ffi::c_void, min: usize, max: usize) -> i32;
            }
            unsafe {
                let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
            }
        }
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
    #[serde(default)]
    pub usb_vid: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionTransport {
    Usb,
    AndroidUsb,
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

const fn default_one() -> f32 {
    1.0
}

const fn default_noise_gate() -> f32 {
    0.0
}

const fn default_replay_duration_secs() -> u16 {
    30
}

/// Recording video quality preset (CQ / CRF target for NVENC, QSV, AMF, and x264).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecordQualityPreset {
    /// Compact MP4 file size with crisp 60fps clarity.
    Balanced,
    /// Recommended high-clarity quality (default).
    #[default]
    High,
    /// Near-lossless archival quality for editing and gaming highlights.
    Ultra,
}

impl RecordQualityPreset {
    pub const ALL: [Self; 3] = [Self::Balanced, Self::High, Self::Ultra];

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced",
            Self::High => "High",
            Self::Ultra => "Ultra",
        }
    }
}

/// Preferred H.264 encoder for Screen Recording & Instant Replay export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecordEncoderMode {
    /// Automatically probes GPU encoders (`NVENC -> QSV -> AMF`), falling back to CPU `libx264`.
    #[default]
    Auto,
    Nvenc,
    Qsv,
    Amf,
    Cpu,
}

impl RecordEncoderMode {
    pub const ALL: [Self; 5] = [Self::Auto, Self::Nvenc, Self::Qsv, Self::Amf, Self::Cpu];

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (GPU)",
            Self::Nvenc => "NVIDIA NVENC",
            Self::Qsv => "Intel QSV",
            Self::Amf => "AMD AMF",
            Self::Cpu => "CPU (x264)",
        }
    }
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
    #[allow(dead_code)]
    pub fn next(self) -> Self {
        match self {
            Self::PhoneOnly => Self::LaptopMic,
            Self::LaptopMic => Self::PhoneMic,
            Self::PhoneMic => Self::PhoneOnly,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::PhoneOnly => "Device Audio Only",
            Self::LaptopMic => "+ PC Microphone",
            Self::PhoneMic => "+ External Microphone",
        }
    }

    #[allow(dead_code)]
    pub fn short_label(self) -> &'static str {
        match self {
            Self::PhoneOnly => "Device",
            Self::LaptopMic => "PC Mic",
            Self::PhoneMic => "Ext Mic",
        }
    }
}

/// Hardware video decoder preference matching DouWan's `Video -> Hardware decoder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum HwDecoderMode {
    /// Automatic GPU priority (`DXVA2 -> D3D11VA -> QSV -> CUDA`), falling back cleanly to multi-core CPU for 4:4:4.
    #[default]
    Auto = 0,
    Dxva2 = 1,
    D3d11va = 2,
    Qsv = 3,
    Cuda = 4,
    Software = 5,
}

impl HwDecoderMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Dxva2,
            2 => Self::D3d11va,
            3 => Self::Qsv,
            4 => Self::Cuda,
            5 => Self::Software,
            _ => Self::Auto,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::D3d11va => "D3D11VA (Direct3D 11)",
            Self::Dxva2 => "DXVA2 (Direct3D 9)",
            Self::Qsv => "Intel QuickSync",
            Self::Cuda => "NVIDIA CUDA",
            Self::Software => "Disable (Software CPU)",
        }
    }

    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::D3d11va,
        Self::Dxva2,
        Self::Qsv,
        Self::Cuda,
        Self::Software,
    ];
}

/// GPU Video Render Engine (`Direct3D 11 Flip Model`, `Direct3D 9`, or `OpenGL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VideoRenderEngine {
    #[default]
    Direct3D11,
    Direct3D9,
    OpenGL,
}

impl VideoRenderEngine {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct3D11 => "Direct3D 11 (Flip)",
            Self::Direct3D9 => "Direct3D 9",
            Self::OpenGL => "OpenGL",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Direct3D11 => "D3D11",
            Self::Direct3D9 => "D3D9",
            Self::OpenGL => "OpenGL",
        }
    }

    pub const ALL: [Self; 3] = [Self::Direct3D11, Self::Direct3D9, Self::OpenGL];
}

/// YUV -> RGB Color Space matrix matching DouWan's `Video -> Color Space` (`BT.601` / `BT.709`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum VideoColorSpace {
    #[default]
    Bt601 = 0,
    Bt709 = 1,
}

impl VideoColorSpace {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Bt709,
            _ => Self::Bt601,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Bt601 => "BT.601",
            Self::Bt709 => "BT.709",
        }
    }

    pub const ALL: [Self; 2] = [Self::Bt601, Self::Bt709];
}

/// Native Hardware VSync & frame pacing mode for the GPU video stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VSyncMode {
    /// Hardware VBlank Clock (`DwmGetCompositionTimingInfo`) + Adaptive PLL micro-jitter pacer
    /// + Triple-Buffered Flip Model `Present(1)` for silk-smooth cadence (exact 2-3-2-3 on 144Hz,
    ///   1-1-1-1 on 60Hz, 2-2-2-2 on 120Hz).
    #[default]
    NativeSmooth,
    /// Immediate latest-frame presentation synced directly to hardware VSync (`Present(1)`).
    LowLatency,
    /// Zero VSync wait (`DXGI_PRESENT_ALLOW_TEARING` / `INTERVAL_IMMEDIATE` / `wglSwapIntervalEXT(0)`).
    Off,
}

impl VSyncMode {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::NativeSmooth => "Native VSync",
            Self::LowLatency => "VSync (Low Lat)",
            Self::Off => "Off (Zero Wait)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::NativeSmooth => "VSync",
            Self::LowLatency => "VSync-LL",
            Self::Off => "NoVSync",
        }
    }

    pub const ALL: [Self; 3] = [Self::NativeSmooth, Self::LowLatency, Self::Off];
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplaySettings {
    pub dark_mode: bool,
    pub glass_style: GlassStyle,
    pub glass_opacity: f32,
    pub always_on_top: bool,
    pub rotation: Rotation,
    pub audio_muted: bool,
    pub audio_volume: f32,
    #[serde(default)]
    pub airplay_name: String,
    #[serde(default)]
    pub airplay_enabled: bool,
    #[serde(default = "default_true")]
    pub dock_auto_trim_bars: bool,
    #[serde(default = "default_true")]
    pub usb_fast_charge: bool,
    #[serde(default)]
    pub record_mic_mode: RecordMicMode,
    #[serde(default)]
    pub record_output_dir: String,
    #[serde(default)]
    pub record_quality: RecordQualityPreset,
    #[serde(default)]
    pub record_encoder: RecordEncoderMode,
    #[serde(default)]
    pub audio_output_device: String,
    #[serde(default)]
    pub replay_enabled: bool,
    #[serde(default = "default_replay_duration_secs")]
    pub replay_duration_secs: u16,
    #[serde(default)]
    pub filter_sharpness: f32,
    #[serde(default)]
    pub filter_brightness: f32,
    #[serde(default)]
    pub filter_vibrance: f32,
    #[serde(default)]
    pub minimize_to_tray: bool,
    #[serde(default = "default_true")]
    pub auto_popup_on_usb: bool,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub hw_decoder: HwDecoderMode,
    #[serde(default)]
    pub render_engine: VideoRenderEngine,
    #[serde(default)]
    pub color_space: VideoColorSpace,
    #[serde(default)]
    pub vsync_mode: VSyncMode,
    #[serde(default = "default_true")]
    pub anti_aliasing: bool,
    #[serde(default)]
    pub prefer_hevc_444: bool,
    #[serde(default)]
    pub show_stream_info: bool,
    #[serde(default)]
    pub language: crate::i18n::AppLanguage,
    #[serde(default = "default_one")]
    pub mic_volume: f32,
    #[serde(default)]
    pub mic_muted: bool,
    #[serde(default = "default_noise_gate")]
    pub mic_noise_gate: f32,
    #[serde(default = "default_true")]
    pub auto_live_chat: bool,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            dark_mode: true,
            glass_style: GlassStyle::Solid,
            glass_opacity: 0.96,
            always_on_top: false,
            rotation: Rotation::Deg0,
            audio_muted: false,
            audio_volume: 0.90,
            airplay_name: "ScreenX".to_string(),
            airplay_enabled: false,
            dock_auto_trim_bars: true,
            usb_fast_charge: true,
            record_mic_mode: RecordMicMode::PhoneOnly,
            record_output_dir: String::new(),
            record_quality: RecordQualityPreset::High,
            record_encoder: RecordEncoderMode::Auto,
            audio_output_device: String::new(),
            replay_enabled: false,
            replay_duration_secs: 30,
            filter_sharpness: 0.0,
            filter_brightness: 0.0,
            filter_vibrance: 0.0,
            minimize_to_tray: false,
            auto_popup_on_usb: true,
            auto_check_updates: true,
            hw_decoder: HwDecoderMode::Auto,
            render_engine: VideoRenderEngine::Direct3D11,
            color_space: VideoColorSpace::Bt601,
            vsync_mode: VSyncMode::NativeSmooth,
            anti_aliasing: true,
            prefer_hevc_444: false,
            show_stream_info: false,
            language: crate::i18n::AppLanguage::English,
            mic_volume: 1.0,
            mic_muted: false,
            mic_noise_gate: 0.0,
            auto_live_chat: true,
        }
    }
}

impl DisplaySettings {
    fn settings_file_path() -> Option<std::path::PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(|p| std::path::PathBuf::from(p).join("ScreenX").join("settings.json"))
            .or_else(|| {
                directories::BaseDirs::new()
                    .map(|b| b.config_local_dir().join("ScreenX").join("settings.json"))
            })
    }

    pub fn load_or_default() -> Self {
        let Some(path) = Self::settings_file_path() else {
            return Self::default();
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str::<Self>(&raw).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::settings_file_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(&path, json);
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
    SetFastCharge(bool),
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
}

#[derive(Debug, Clone)]
pub enum BackendCommand {
    ConnectUsb(String),
    ConnectAndroidUsb(String),
    ReconnectUsb(String),
    ReconnectAndroidUsb(String),
    InstallUsbDriver { pid: u16, device_name: String },
    InstallAndroidDriver { vid: u16, pid: u16, device_name: String },
    SetAutoTrimBars(bool),
    SetFastCharge(bool),
    Disconnect,
}

pub struct BackendChannels {
    pub cmd_tx: tokio::sync::mpsc::UnboundedSender<BackendCommand>,
    pub event_rx: Receiver<BackendEvent>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_v007_settings_json_deserializes_with_v008_defaults() {
        let legacy_json = r#"{
            "dark_mode": true,
            "glass_style": "Solid",
            "glass_opacity": 0.96,
            "always_on_top": false,
            "rotation": "Deg0",
            "audio_muted": false,
            "audio_volume": 0.9,
            "airplay_name": "ScreenX",
            "airplay_enabled": true
        }"#;
        let s: DisplaySettings =
            serde_json::from_str(legacy_json).expect("v0.0.7 settings.json must deserialize cleanly");
        assert_eq!(s.record_quality, RecordQualityPreset::High);
        assert_eq!(s.record_encoder, RecordEncoderMode::Auto);
        assert_eq!(s.audio_output_device, "");
        assert!(!s.replay_enabled);
        assert_eq!(s.replay_duration_secs, 30);
        assert_eq!(s.filter_sharpness, 0.0);
        assert_eq!(s.filter_brightness, 0.0);
        assert_eq!(s.filter_vibrance, 0.0);
        assert!(!s.minimize_to_tray);
        assert!(s.auto_popup_on_usb);
        assert!(s.auto_check_updates);
        assert!(!s.prefer_hevc_444);
        assert_eq!(s.mic_volume, 1.0);
        assert!(!s.mic_muted);
        assert_eq!(s.mic_noise_gate, 0.0);
        assert!(s.auto_live_chat);
    }

    #[test]
    fn test_clear_rgba_cache_preserves_latest_yuv() {
        let frames = FrameStore::new();
        let data = vec![128u8; 4 * 4 + 2 * 2 * 2];
        let yuv = YuvVideoFrame::from_packed(4, 4, YuvChromaLayout::I420, true, data, 1, None);
        frames.push_yuv_frame(yuv, "H.264", "test");
        assert!(frames.latest().is_some());
        assert!(frames.has_cached_rgba());

        frames.clear_rgba_cache();
        assert!(!frames.has_cached_rgba());
        assert!(frames.latest_yuv().is_some());
    }

    #[test]
    fn test_yuv_pacing_queue_buffers_up_to_2_frames_without_overwriting_first() {
        let store = FrameStore::new();
        let make_frame = |seq: u64| {
            YuvVideoFrame::from_packed(
                4,
                4,
                YuvChromaLayout::I420,
                true,
                vec![seq as u8; YuvChromaLayout::I420.total_bytes(4, 4)],
                seq,
                None,
            )
        };

        // NativeSmooth mode (default): pushing 2 frames preserves frame #1 and #2 in FIFO order.
        store.set_smooth_vsync_enabled(true);
        store.push_yuv_frame(make_frame(1), "H.264", "USB");
        store.push_yuv_frame(make_frame(2), "H.264", "USB");
        assert_eq!(store.paced_yuv_len(), 2);
        assert_eq!(store.take_pacing_queue_drops(), 0);

        let (f1, _, rem1) = store.pop_paced_yuv().expect("frame 1");
        assert_eq!(f1.seq, 1);
        assert_eq!(rem1, 1); // Enables NativeVSyncPacer `remaining_in_queue >= 1` catch-up servo

        let (f2, _, rem2) = store.pop_paced_yuv().expect("frame 2");
        assert_eq!(f2.seq, 2);
        assert_eq!(rem2, 0);
        assert!(store.pop_paced_yuv().is_none());

        // Pushing 3 frames caps queue at 2 by evicting only the oldest (#10), keeping #11..#12.
        for seq in 10..=12 {
            store.push_yuv_frame(make_frame(seq), "H.264", "USB");
        }
        assert_eq!(store.paced_yuv_len(), 2);
        assert_eq!(store.take_pacing_queue_drops(), 1);
        assert_eq!(store.pop_paced_yuv().unwrap().0.seq, 11);
        assert_eq!(store.pop_paced_yuv().unwrap().0.seq, 12);

        // LowLatency / Off mode (`smooth_vsync_enabled = false`): bypasses pacing queue cleanly.
        store.set_smooth_vsync_enabled(false);
        store.push_yuv_frame(make_frame(20), "H.264", "USB");
        store.push_yuv_frame(make_frame(21), "H.264", "USB");
        assert_eq!(store.paced_yuv_len(), 0);
        assert_eq!(store.latest_yuv().expect("mailbox latest").seq, 21);
    }
}
