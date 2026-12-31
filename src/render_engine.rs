use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use crate::state::{
    FrameStore, Rotation, VSyncMode, VideoColorSpace, VideoFrame, VideoRenderEngine,
    YuvChromaLayout, YuvVideoFrame, qpc_frequency, qpc_now_ticks,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageConfig {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub parent_maximized_or_fullscreen: bool,
    pub pip_mode: bool,
    pub engine: VideoRenderEngine,
    pub color_space: VideoColorSpace,
    pub vsync_mode: VSyncMode,
    pub anti_aliasing: bool,
    pub rotation: Rotation,
    pub filter_sharpness_x100: i16,
    pub filter_brightness_x100: i16,
    pub filter_vibrance_x100: i16,
}

impl Default for StageConfig {
    fn default() -> Self {
        Self {
            visible: false,
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            parent_maximized_or_fullscreen: false,
            pip_mode: false,
            engine: VideoRenderEngine::Direct3D11,
            color_space: VideoColorSpace::Bt601,
            vsync_mode: VSyncMode::NativeSmooth,
            anti_aliasing: true,
            rotation: Rotation::Deg0,
            filter_sharpness_x100: 0,
            filter_brightness_x100: 0,
            filter_vibrance_x100: 0,
        }
    }
}

/// Hardware display VBlank grid snapshot queried from Windows DWM (`DwmGetCompositionTimingInfo`).
#[derive(Debug, Clone, Copy)]
pub struct VBlankClock {
    /// Last hardware VBlank timestamp in QPC ticks.
    pub qpc_vblank: i64,
    /// Exact hardware display refresh period in QPC ticks (e.g. `69_444` @ 10MHz = 144 Hz,
    /// `166_667` = 60 Hz, `83_333` = 120 Hz).
    pub qpc_refresh: i64,
}

/// Adaptive Phase-Locked Loop (PLL) + Hardware VBlank Quantizer for silky-smooth Native VSync.
///
/// Absorbs USB bulk & H.264 decode arrival jitter (~2–4 ms) with a sub-frame (~7.5 ms) cushion and
/// snaps every presentation strictly onto the monitor's real hardware VBlank grid:
/// - 60 Hz monitor + 60 fps iPhone  -> exact `1-1-1-1` VBlanks (zero 33 ms micro-freezes)
/// - 120 Hz monitor + 60 fps iPhone -> exact `2-2-2-2` VBlanks
/// - 144 Hz monitor + 60 fps iPhone -> exact `2-3-2-3-2` VBlanks (zero 1-tick / 4-tick judder)
pub struct NativeVSyncPacer {
    qpc_freq: i64,
    ema_interval_qpc: f64,
    last_arrival_qpc: i64,
    next_target_qpc: i64,
    last_scheduled_vblank: i64,
}

impl NativeVSyncPacer {
    pub fn new(qpc_freq: i64) -> Self {
        let f = qpc_freq.max(1);
        Self {
            qpc_freq: f,
            ema_interval_qpc: (f as f64) / 60.0,
            last_arrival_qpc: 0,
            next_target_qpc: 0,
            last_scheduled_vblank: 0,
        }
    }

    pub fn reset(&mut self) {
        self.last_arrival_qpc = 0;
        self.next_target_qpc = 0;
        self.last_scheduled_vblank = 0;
    }

    /// Computes `(wake_qpc, target_vblank_qpc)` for a frame that arrived at `arrival_qpc`.
    /// `wake_qpc` is placed `1.8 ms` before `target_vblank_qpc` so GPU YUV upload + Catmull-Rom
    /// draw finishes right before scanout and `Present(1)` flips cleanly on `target_vblank_qpc`.
    pub fn schedule_frame(
        &mut self,
        arrival_qpc: i64,
        now_qpc: i64,
        remaining_in_queue: usize,
        vblank: VBlankClock,
    ) -> (i64, i64) {
        let ticks_per_ms = (self.qpc_freq as f64) / 1000.0;
        let refresh = vblank.qpc_refresh.max((ticks_per_ms * 2.0) as i64);

        if self.last_arrival_qpc > 0 {
            let dt = arrival_qpc - self.last_arrival_qpc;
            let min_dt = (4.0 * ticks_per_ms) as i64;
            let max_dt = (50.0 * ticks_per_ms) as i64;
            // Ignore 2x drop-eviction gaps while a queue backlog is present so `q_drops`
            // cannot poison `ema_interval_qpc` upward into a permanent 59 fps lag trap.
            let is_drop_gap = remaining_in_queue > 0 && (dt as f64) > self.ema_interval_qpc * 1.35;
            if dt >= min_dt && dt <= max_dt && !is_drop_gap {
                self.ema_interval_qpc = self.ema_interval_qpc * 0.90 + (dt as f64) * 0.10;
                // Crystal-rate attraction toward canonical iOS cadences (120 / 60 / 30 Hz);
                // wider band when incoming `dt` already matches canon speeds 40->60 fps recovery.
                for hz in [120.0_f64, 60.0, 30.0] {
                    let canon = (self.qpc_freq as f64) / hz;
                    let ema_err = ((self.ema_interval_qpc - canon) / canon).abs();
                    let dt_near = (((dt as f64) - canon) / canon).abs() < 0.08;
                    if ema_err < 0.035
                        || (dt_near && (ema_err < 0.25 || self.ema_interval_qpc > canon))
                    {
                        self.ema_interval_qpc = self.ema_interval_qpc * 0.75 + canon * 0.25;
                        break;
                    }
                }
            }
        }
        self.last_arrival_qpc = arrival_qpc;

        let interval = self.ema_interval_qpc.max(4.0 * ticks_per_ms);
        // Cushion = half a monitor refresh (max round-down shift) + 3.2 ms USB/decode jitter margin.
        // At 144 Hz: ~6.7 ms; at 120 Hz: ~7.4 ms; at 60 Hz: ~11.5 ms (< 1 frame).
        let cushion = (0.5 * (refresh as f64) + 3.2 * ticks_per_ms)
            .clamp(5.0 * ticks_per_ms, 11.5 * ticks_per_ms);
        let max_gap = (2.5 * interval) as i64;

        let is_discontinuity = self.next_target_qpc == 0
            || self.last_scheduled_vblank == 0
            || (now_qpc - self.last_scheduled_vblank) > max_gap
            || (self.next_target_qpc - now_qpc).abs() > max_gap;

        if is_discontinuity {
            // Cold start or resume from static screen -> zero artificial delay on the very first frame!
            self.next_target_qpc = arrival_qpc.saturating_add(cushion.round() as i64);
            let k_f = (now_qpc.saturating_sub(vblank.qpc_vblank) as f64) / (refresh as f64);
            let first_vb = if k_f.is_finite() && k_f.abs() < 1e9 {
                vblank
                    .qpc_vblank
                    .saturating_add((k_f.ceil() as i64).saturating_mul(refresh))
            } else {
                now_qpc.saturating_add(refresh)
            };
            self.last_scheduled_vblank = first_vb;
            return (now_qpc, first_vb);
        }

        // Advance ideal continuous presentation clock by one exact source frame interval.
        self.next_target_qpc = self.next_target_qpc.saturating_add(interval.round() as i64);

        // PLL drift & queue-depth servo: eliminates iPhone-vs-PC crystal drift while preventing
        // USB arrival jitter from leaking into the VBlank cadence.
        let ideal_from_arrival = arrival_qpc.saturating_add(cushion.round() as i64);
        let err = ideal_from_arrival.saturating_sub(self.next_target_qpc);
        if remaining_in_queue >= 1 {
            let catchup = (err as f64 * 0.45).round() as i64;
            self.next_target_qpc = self.next_target_qpc.saturating_add(catchup).min(now_qpc);
        } else {
            let max_nudge = 0.35 * ticks_per_ms;
            let nudge = (err as f64 * 0.05).clamp(-max_nudge, max_nudge);
            self.next_target_qpc = self.next_target_qpc.saturating_add(nudge.round() as i64);
        }

        // Hard latency ceiling: never schedule more than 1.25 frames ahead of current time.
        let max_future = now_qpc.saturating_add((1.25 * interval) as i64);
        if self.next_target_qpc > max_future {
            self.next_target_qpc = max_future;
        }

        // Quantize continuous presentation target onto the exact hardware VBlank grid in O(1)
        // (immune to DWM QPC jumps after monitor sleep/resume).
        let k_f = (self.next_target_qpc.saturating_sub(vblank.qpc_vblank) as f64) / (refresh as f64);
        let mut target_vblank = if k_f.is_finite() && k_f.abs() < 1e9 {
            vblank
                .qpc_vblank
                .saturating_add((k_f.round() as i64).saturating_mul(refresh))
        } else {
            self.next_target_qpc
        };
        // Physical causality: never target a VBlank already in the past or <= previous frame's VBlank!
        let min_vb = now_qpc.max(self.last_scheduled_vblank.saturating_add(1));
        if target_vblank < min_vb {
            let deficit = min_vb.saturating_sub(target_vblank);
            let steps = deficit.saturating_add(refresh - 1) / refresh;
            target_vblank = target_vblank.saturating_add(steps.saturating_mul(refresh));
        }
        self.last_scheduled_vblank = target_vblank;

        // Wake 3.5 ms before target hardware VBlank (clamped to <=65% of refresh) so 9 MB YUV upload
        // + HLSL draw finishes reliably on Intel UHD iGPU before scanout and Present(1) hits `target_vblank`.
        let lead = (3.5 * ticks_per_ms).min(0.65 * (refresh as f64)) as i64;
        let wake_qpc = target_vblank
            .saturating_sub(lead)
            .max(now_qpc)
            .min(target_vblank);
        (wake_qpc, target_vblank)
    }
}

/// DouWan's exact YUV -> RGB shader constants extracted verbatim from `DouWan.exe` v4.4.0.8 (`0xE0C240`).
/// Returns `[cOffset, cR, cG, cB]` where `cOffset.w = 1.0` for `NV12` and `0.0` for planar `I444/I422/I420`.
#[inline]
pub fn douwan_yuv_shader_constants(
    color_space: VideoColorSpace,
    full_range: bool,
    is_nv12: bool,
) -> [[f32; 4]; 4] {
    let nv12_flag = if is_nv12 { 1.0 } else { 0.0 };
    match (full_range, color_space) {
        (true, VideoColorSpace::Bt601) => [
            [0.0, -0.501_960_8, -0.501_960_8, nv12_flag],
            [1.0, 0.0, 1.4020, 0.0],
            [1.0, -0.3441, -0.7141, 0.0],
            [1.0, 1.7720, 0.0, 0.0],
        ],
        (true, VideoColorSpace::Bt709) => [
            [0.0, -0.501_960_8, -0.501_960_8, nv12_flag],
            [1.0, 0.0, 1.5748, 0.0],
            [1.0, -0.1873, -0.4681, 0.0],
            [1.0, 1.8556, 0.0, 0.0],
        ],
        (false, VideoColorSpace::Bt601) => [
            [-0.062_745_1, -0.501_960_8, -0.501_960_8, nv12_flag],
            [1.1644, 0.0, 1.5960, 0.0],
            [1.1644, -0.3918, -0.8130, 0.0],
            [1.1644, 2.0172, 0.0, 0.0],
        ],
        (false, VideoColorSpace::Bt709) => [
            [-0.062_745_1, -0.501_960_8, -0.501_960_8, nv12_flag],
            [1.1644, 0.0, 1.7927, 0.0],
            [1.1644, -0.2132, -0.5329, 0.0],
            [1.1644, 2.1124, 0.0, 0.0],
        ],
    }
}

/// Computes `(dst_x0, dst_y0, dst_x1, dst_y1)` aspect-fitted inside `(vp_w, vp_h)`.
#[inline]
fn compute_aspect_fit_rect(
    src_w: usize,
    src_h: usize,
    rotation: Rotation,
    vp_w: u32,
    vp_h: u32,
) -> (f32, f32, f32, f32) {
    let (disp_w, disp_h) = match rotation {
        Rotation::Deg0 | Rotation::Deg180 => (src_w.max(1) as f32, src_h.max(1) as f32),
        Rotation::Deg90 | Rotation::Deg270 => (src_h.max(1) as f32, src_w.max(1) as f32),
    };
    let vw = vp_w.max(1) as f32;
    let vh = vp_h.max(1) as f32;
    let scale = (vw / disp_w).min(vh / disp_h);
    let dst_w = (disp_w * scale).round().clamp(1.0, vw);
    let dst_h = (disp_h * scale).round().clamp(1.0, vh);
    let x0 = ((vw - dst_w) * 0.5).floor();
    let y0 = ((vh - dst_h) * 0.5).floor();
    (x0, y0, x0 + dst_w, y0 + dst_h)
}

/// Returns `[uv_tl, uv_tr, uv_br, uv_bl]` matching `draw_rotated_texture` 1:1.
#[inline]
fn rotated_uvs(rot: Rotation) -> [[f32; 2]; 4] {
    match rot {
        Rotation::Deg0 => [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        Rotation::Deg90 => [[0.0, 1.0], [0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
        Rotation::Deg180 => [[1.0, 1.0], [0.0, 1.0], [0.0, 0.0], [1.0, 0.0]],
        Rotation::Deg270 => [[1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.0, 0.0]],
    }
}

struct StageShared {
    config: Mutex<StageConfig>,
    stop: AtomicBool,
    #[cfg(windows)]
    stop_event: AtomicIsize,
    fullscreen_toggle_req: AtomicBool,
    parent_max_or_fs: AtomicBool,
    pip_mode: AtomicBool,
    drag_armed: AtomicBool,
    drag_start_x: AtomicI32,
    drag_start_y: AtomicI32,
    pointer_epoch_ms: AtomicU64,
    last_cursor_screen_x: AtomicI32,
    last_cursor_screen_y: AtomicI32,
    cursor_near_top: AtomicBool,
    start_instant: Instant,
    child_hwnd: AtomicIsize,
    parent_hwnd: isize,
    frames: Arc<FrameStore>,
}

#[cfg(windows)]
impl Drop for StageShared {
    fn drop(&mut self) {
        let h = self.stop_event.swap(0, Ordering::AcqRel);
        if h != 0 {
            win32_stage::close_kernel_handle(h);
        }
    }
}

/// Controller held by `ScreenXApp` to drive the dedicated native `Direct3D 11` / `Direct3D 9` / `OpenGL` child-HWND thread.
pub struct VideoStageController {
    shared: Arc<StageShared>,
    last_sent: StageConfig,
    last_seen_pointer_ms: u64,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VideoStageController {
    #[cfg(windows)]
    pub fn new(parent_hwnd: isize, frames: Arc<FrameStore>) -> Self {
        win32_stage::ensure_parent_clip_children(parent_hwnd);

        let stop_event = win32_stage::create_manual_reset_event();
        let shared = Arc::new(StageShared {
            config: Mutex::new(StageConfig::default()),
            stop: AtomicBool::new(false),
            stop_event: AtomicIsize::new(stop_event),
            fullscreen_toggle_req: AtomicBool::new(false),
            parent_max_or_fs: AtomicBool::new(false),
            pip_mode: AtomicBool::new(false),
            drag_armed: AtomicBool::new(false),
            drag_start_x: AtomicI32::new(0),
            drag_start_y: AtomicI32::new(0),
            pointer_epoch_ms: AtomicU64::new(0),
            last_cursor_screen_x: AtomicI32::new(i32::MIN),
            last_cursor_screen_y: AtomicI32::new(i32::MIN),
            cursor_near_top: AtomicBool::new(false),
            start_instant: Instant::now(),
            child_hwnd: AtomicIsize::new(0),
            parent_hwnd,
            frames: Arc::clone(&frames),
        });

        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("screenx-video-stage".into())
            .spawn(move || {
                win32_stage::run_stage_thread(thread_shared);
            })
            .ok();

        Self {
            shared,
            last_sent: StageConfig::default(),
            last_seen_pointer_ms: 0,
            thread,
        }
    }

    pub fn sync(&mut self, mut cfg: StageConfig) {
        if self.shared.stop.load(Ordering::Acquire) {
            return;
        }
        cfg.w = cfg.w.clamp(1, 16384);
        cfg.h = cfg.h.clamp(1, 16384);
        self.shared
            .parent_max_or_fs
            .store(cfg.parent_maximized_or_fullscreen, Ordering::Relaxed);
        self.shared.pip_mode.store(cfg.pip_mode, Ordering::Relaxed);
        self.shared
            .frames
            .set_native_stage_active(cfg.visible);
        self.shared
            .frames
            .set_smooth_vsync_enabled(cfg.vsync_mode == VSyncMode::NativeSmooth);

        if cfg != self.last_sent {
            self.last_sent = cfg;
            *self.shared.config.lock() = cfg;
            self.shared.frames.notify_render_engine();
            #[cfg(windows)]
            {
                let chwnd = self.shared.child_hwnd.load(Ordering::Acquire);
                if chwnd != 0 {
                    win32_stage::wake_hwnd_queue(chwnd);
                }
            }
        }
    }

    /// Signals the dedicated video stage thread to tear down immediately without blocking the UI thread.
    /// Safe to call multiple times (e.g. from `on_exit` before `Drop`).
    #[allow(dead_code)]
    pub fn shutdown_nonblocking(&self) {
        self.shared.frames.set_native_stage_active(false);
        self.shared.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            let ev = self.shared.stop_event.load(Ordering::Acquire);
            if ev != 0 {
                win32_stage::signal_event(ev);
            }
        }
        self.shared.frames.notify_render_engine();
        #[cfg(windows)]
        {
            let chwnd = self.shared.child_hwnd.load(Ordering::Acquire);
            if chwnd != 0 {
                win32_stage::wake_hwnd_queue(chwnd);
            }
        }
    }

    pub fn take_fullscreen_toggle_request(&self) -> bool {
        self.shared
            .fullscreen_toggle_req
            .swap(false, Ordering::AcqRel)
    }

    /// Returns `true` if the user physically moved the mouse over the native video child `HWND` since the last check.
    pub fn poll_child_pointer_moved(&mut self) -> bool {
        let cur = self.shared.pointer_epoch_ms.load(Ordering::Relaxed);
        if cur != 0 && cur != self.last_seen_pointer_ms {
            self.last_seen_pointer_ms = cur;
            true
        } else {
            false
        }
    }

    /// Returns `true` when the physical cursor is within the top 48px reveal zone of the parent window.
    pub fn is_child_cursor_near_top(&self) -> bool {
        self.shared.cursor_near_top.load(Ordering::Relaxed)
    }
}

impl Drop for VideoStageController {
    fn drop(&mut self) {
        self.shutdown_nonblocking();
        if let Some(jh) = self.thread.take() {
            #[cfg(windows)]
            {
                // CRITICAL WIN32 DEADLOCK FIX:
                // `VideoStageController::drop()` runs on the UI main thread (owner of `parent_hwnd`).
                // Meanwhile `screenx-video-stage` destroys `child_hwnd` (WS_CHILD of `parent_hwnd`) and
                // drops its D3D11/D3D9/OpenGL swapchain, which synchronously sends inter-thread Win32
                // SendMessages (`WM_PARENTNOTIFY`, `WM_WINDOWPOSCHANGING`, `WM_SHOWWINDOW`) to `parent_hwnd`.
                // Calling raw `jh.join()` here deadlocks forever ("Not Responding" on every close)!
                // Instead, wait with `MsgWaitForMultipleObjectsEx(QS_SENDMESSAGE)` + `PeekMessageW(PM_NOREMOVE | PM_QS_SENDMESSAGE)`
                // under a strict 350 ms bound so inter-thread SendMessages are serviced instantly without
                // re-entrantly dispatching queued posted input/paint events.
                if !win32_stage::wait_thread_pumping_sendmessages(&jh, Duration::from_millis(750)) {
                    warn!(
                        "Video stage thread exceeded 750ms shutdown budget; detaching cleanly to prevent UI hang"
                    );
                    return;
                }
            }
            let _ = jh.join();
        }
    }
}

#[cfg(windows)]
mod win32_stage {
    use super::*;
    use std::sync::Once;

    const WS_EX_NOPARENTNOTIFY: u32 = 0x0000_0004;
    const WS_CHILD: u32 = 0x4000_0000;
    const WS_VISIBLE: u32 = 0x1000_0000;
    const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
    const WS_CLIPCHILDREN: u32 = 0x0200_0000;
    #[cfg(test)]
    const WS_POPUP: u32 = 0x8000_0000;

    const CS_VREDRAW: u32 = 0x0001;
    const CS_HREDRAW: u32 = 0x0002;
    const CS_DBLCLKS: u32 = 0x0008;
    const CS_OWNDC: u32 = 0x0020;

    const GWL_STYLE: c_int = -16;
    const GWLP_USERDATA: c_int = -21;

    const SW_HIDE: c_int = 0;
    const SW_SHOWNOACTIVATE: c_int = 4;

    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    const PM_NOREMOVE: u32 = 0x0000;
    const PM_REMOVE: u32 = 0x0001;
    const QS_SENDMESSAGE: u32 = 0x0040;
    const PM_QS_SENDMESSAGE: u32 = QS_SENDMESSAGE << 16;
    const MWMO_ALERTABLE: u32 = 0x0002;
    const MWMO_INPUTAVAILABLE: u32 = 0x0004;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;

    const WM_NULL: u32 = 0x0000;
    const WM_SETFOCUS: u32 = 0x0007;
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_NCHITTEST: u32 = 0x0084;
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const WM_KEYDOWN: u32 = 0x0100;
    const WM_KEYUP: u32 = 0x0101;
    const WM_SYSKEYDOWN: u32 = 0x0104;
    const WM_SYSKEYUP: u32 = 0x0105;
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;

    const HTTRANSPARENT: isize = -1;
    const HTCLIENT: isize = 1;
    const HTCAPTION: usize = 2;
    const IDC_ARROW: usize = 32512;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
        cb_cls_extra: c_int,
        cb_wnd_extra: c_int,
        h_instance: isize,
        h_icon: isize,
        h_cursor: isize,
        hbr_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: isize,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Msg {
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h_thread: isize, n_priority: c_int) -> i32;
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
        fn SetEvent(h_event: isize) -> i32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const isize,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        fn LoadCursorW(h_instance: isize, lp_cursor_name: *const u16) -> isize;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: c_int,
            y: c_int,
            n_width: c_int,
            n_height: c_int,
            h_wnd_parent: isize,
            h_menu: isize,
            h_instance: isize,
            lp_param: *const c_void,
        ) -> isize;
        fn DestroyWindow(h_wnd: isize) -> i32;
        fn ShowWindow(h_wnd: isize, n_cmd_show: c_int) -> i32;
        fn SetWindowPos(
            h_wnd: isize,
            h_wnd_insert_after: isize,
            x: c_int,
            y: c_int,
            cx: c_int,
            cy: c_int,
            u_flags: u32,
        ) -> i32;
        fn DefWindowProcW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn PeekMessageW(
            lp_msg: *mut Msg,
            h_wnd: isize,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
            w_remove_msg: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn PostMessageW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> i32;
        fn ReleaseCapture() -> i32;
        fn MsgWaitForMultipleObjectsEx(
            n_count: u32,
            p_handles: *const isize,
            dw_milliseconds: u32,
            dw_wake_mask: u32,
            dw_flags: u32,
        ) -> u32;
        fn GetWindowLongPtrW(h_wnd: isize, n_index: c_int) -> isize;
        fn SetWindowLongPtrW(h_wnd: isize, n_index: c_int, dw_new_long: isize) -> isize;
        fn GetClientRect(h_wnd: isize, lp_rect: *mut Rect) -> i32;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn ScreenToClient(h_wnd: isize, lp_point: *mut Point) -> i32;
        fn SetFocus(h_wnd: isize) -> isize;
        fn IsWindow(h_wnd: isize) -> i32;
        fn IsIconic(h_wnd: isize) -> i32;
        pub(super) fn GetDC(h_wnd: isize) -> isize;
        pub(super) fn ReleaseDC(h_wnd: isize, h_dc: isize) -> c_int;
    }

    pub fn create_manual_reset_event() -> isize {
        unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) }
    }

    pub fn signal_event(h: isize) {
        if h != 0 {
            unsafe {
                let _ = SetEvent(h);
            }
        }
    }

    pub fn close_kernel_handle(h: isize) {
        if h != 0 {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(
                    windows::Win32::Foundation::HANDLE(h as *mut c_void),
                );
            }
        }
    }

    /// Waits for `jh`'s OS thread handle to terminate up to `timeout` while servicing any
    /// synchronous cross-thread `SendMessage`s (such as `WM_PARENTNOTIFY`/`WM_WINDOWPOSCHANGING`
    /// sent by `DestroyWindow(child_hwnd)` or DXGI swapchain teardown) without re-entrantly
    /// dispatching posted UI input/paint messages.
    pub fn wait_thread_pumping_sendmessages(
        jh: &std::thread::JoinHandle<()>,
        timeout: Duration,
    ) -> bool {
        use std::os::windows::io::AsRawHandle;
        let thread_handle = jh.as_raw_handle() as isize;
        if thread_handle == 0 || thread_handle == -1 {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            unsafe {
                let mut msg = Msg::default();
                let _ = PeekMessageW(&mut msg, 0, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
            }
            let now = Instant::now();
            if now >= deadline {
                // One final non-blocking check in case thread finished right at deadline
                let rc = unsafe {
                    MsgWaitForMultipleObjectsEx(
                        1,
                        &thread_handle,
                        0,
                        QS_SENDMESSAGE,
                        MWMO_ALERTABLE | MWMO_INPUTAVAILABLE,
                    )
                };
                return rc == WAIT_OBJECT_0;
            }
            let rem_ms = (deadline - now).as_millis().clamp(1, u32::MAX as u128) as u32;
            let rc = unsafe {
                MsgWaitForMultipleObjectsEx(
                    1,
                    &thread_handle,
                    rem_ms,
                    QS_SENDMESSAGE,
                    MWMO_ALERTABLE | MWMO_INPUTAVAILABLE,
                )
            };
            if rc == WAIT_OBJECT_0 {
                return true;
            } else if rc == WAIT_OBJECT_0 + 1 {
                // Inter-thread SendMessage arrived; loop immediately to deliver via PeekMessageW!
                continue;
            } else if rc == WAIT_TIMEOUT {
                return false;
            } else {
                // Unexpected wait error -> fall back to quick finished check
                return jh.is_finished();
            }
        }
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn ensure_parent_clip_children(parent_hwnd: isize) {
        if parent_hwnd == 0 {
            return;
        }
        unsafe {
            let style = GetWindowLongPtrW(parent_hwnd, GWL_STYLE) as u32;
            if (style & WS_CLIPCHILDREN) == 0 {
                SetWindowLongPtrW(
                    parent_hwnd,
                    GWL_STYLE,
                    (style | WS_CLIPCHILDREN) as isize,
                );
                SetWindowPos(
                    parent_hwnd,
                    0,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }

    pub fn wake_hwnd_queue(hwnd: isize) {
        unsafe {
            let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
        }
    }

    static REGISTER_STAGE_CLASS: Once = Once::new();
    const STAGE_CLASS_NAME: &str = "ScreenXVideoStage";

    fn ensure_stage_window_class() {
        REGISTER_STAGE_CLASS.call_once(|| unsafe {
            let class_w = wide_nul(STAGE_CLASS_NAME);
            let h_inst = GetModuleHandleW(ptr::null());
            let h_cursor = LoadCursorW(0, IDC_ARROW as *const u16);
            let wc = WndClassExW {
                cb_size: std::mem::size_of::<WndClassExW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS | CS_OWNDC,
                lpfn_wnd_proc: stage_wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: h_inst,
                h_icon: 0,
                h_cursor,
                hbr_background: 0,
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_w.as_ptr(),
                h_icon_sm: 0,
            };
            let _ = RegisterClassExW(&wc);
        });
    }

    unsafe extern "system" fn stage_wnd_proc(
        hwnd: isize,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        let ptr_val = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
        let shared_opt = if ptr_val != 0 {
            Some(unsafe { &*(ptr_val as *const StageShared) })
        } else {
            None
        };

        match msg {
            WM_NCDESTROY => {
                if let Some(shared) = shared_opt {
                    shared.child_hwnd.store(0, Ordering::Release);
                }
                unsafe {
                    let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    DefWindowProcW(hwnd, msg, w_param, l_param)
                }
            }
            WM_ERASEBKGND => 1,
            WM_NCHITTEST => {
                if let Some(shared) = shared_opt
                    && !shared.stop.load(Ordering::Acquire)
                    && !shared.parent_max_or_fs.load(Ordering::Relaxed)
                    && shared.parent_hwnd != 0
                {
                    let sx = (l_param as i16) as i32;
                    let sy = ((l_param >> 16) as i16) as i32;
                    let mut pt = Point { x: sx, y: sy };
                    let mut pr = Rect::default();
                    unsafe {
                        if ScreenToClient(shared.parent_hwnd, &mut pt) != 0
                            && GetClientRect(shared.parent_hwnd, &mut pr) != 0
                        {
                            let grip = 6;
                            let is_pip = shared.pip_mode.load(Ordering::Relaxed);
                            if pt.x <= grip
                                || pt.x >= pr.right - grip
                                || pt.y >= pr.bottom - grip
                                || (is_pip && pt.y <= grip)
                            {
                                return HTTRANSPARENT;
                            }
                        }
                    }
                }
                HTCLIENT
            }
            WM_SETFOCUS => {
                // Keep keyboard focus on the parent eframe window so F11 / Esc / Ctrl+R always fire,
                // EXCEPT during shutdown so cross-thread SetFocus can never stall teardown.
                if let Some(shared) = shared_opt
                    && !shared.stop.load(Ordering::Acquire)
                    && shared.parent_hwnd != 0
                    && unsafe { IsWindow(shared.parent_hwnd) != 0 }
                {
                    unsafe {
                        let _ = SetFocus(shared.parent_hwnd);
                    }
                }
                0
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                if let Some(shared) = shared_opt
                    && !shared.stop.load(Ordering::Acquire)
                    && shared.parent_hwnd != 0
                {
                    unsafe {
                        let _ = PostMessageW(shared.parent_hwnd, msg, w_param, l_param);
                    }
                    return 0;
                }
                unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
            }
            WM_MOUSEMOVE => {
                if let Some(shared) = shared_opt
                    && !shared.stop.load(Ordering::Acquire)
                {
                    let mut screen_pt = Point::default();
                    if unsafe { GetCursorPos(&mut screen_pt) != 0 } {
                        // Compute top-edge reveal zone relative to `parent_hwnd` (100% invariant to
                        // `child_hwnd` SetWindowPos shifts, so moving `child_hwnd` can NEVER oscillate!).
                        let mut near_top_now = false;
                        if shared.parent_hwnd != 0 {
                            let mut parent_pt = screen_pt;
                            if unsafe { ScreenToClient(shared.parent_hwnd, &mut parent_pt) != 0 } {
                                let was_near = shared.cursor_near_top.load(Ordering::Relaxed);
                                let thresh = if was_near { 52 } else { 14 };
                                near_top_now = parent_pt.y >= 0 && parent_pt.y <= thresh;
                            }
                        }
                        let prev_near =
                            shared.cursor_near_top.swap(near_top_now, Ordering::Relaxed);
                        if near_top_now != prev_near {
                            shared.frames.request_repaint();
                        }

                        let prev_x = shared.last_cursor_screen_x.load(Ordering::Relaxed);
                        let prev_y = shared.last_cursor_screen_y.load(Ordering::Relaxed);
                        let physically_moved = prev_x == i32::MIN
                            || (screen_pt.x - prev_x).abs() >= 3
                            || (screen_pt.y - prev_y).abs() >= 3;

                        // Ignore synthetic WM_MOUSEMOVE generated by SetWindowPos when `child_hwnd`
                        // moves under a stationary cursor!
                        if physically_moved {
                            shared
                                .last_cursor_screen_x
                                .store(screen_pt.x, Ordering::Relaxed);
                            shared
                                .last_cursor_screen_y
                                .store(screen_pt.y, Ordering::Relaxed);

                            let ms = shared.start_instant.elapsed().as_millis() as u64 + 1;
                            let prev_ms = shared.pointer_epoch_ms.swap(ms, Ordering::Relaxed);
                            if near_top_now || ms.saturating_sub(prev_ms) >= 150 {
                                shared.frames.request_repaint();
                            }
                        }

                        // Allow smooth click-and-drag repositioning anywhere on the video stage
                        // in windowed mode (without interfering with double-click fullscreen!).
                        let lbtn_down = (w_param & 0x0001) != 0;
                        if !lbtn_down {
                            shared.drag_armed.store(false, Ordering::Relaxed);
                        } else if shared.drag_armed.load(Ordering::Relaxed)
                            && !shared.parent_max_or_fs.load(Ordering::Relaxed)
                            && shared.parent_hwnd != 0
                        {
                            let sx = shared.drag_start_x.load(Ordering::Relaxed);
                            let sy = shared.drag_start_y.load(Ordering::Relaxed);
                            if (screen_pt.x - sx).abs() >= 4 || (screen_pt.y - sy).abs() >= 4 {
                                shared.drag_armed.store(false, Ordering::Relaxed);
                                let packed = (((screen_pt.y as i16 as u16) as u32) << 16)
                                    | ((screen_pt.x as i16 as u16) as u32);
                                unsafe {
                                    let _ = ReleaseCapture();
                                    let _ = PostMessageW(
                                        shared.parent_hwnd,
                                        WM_NCLBUTTONDOWN,
                                        HTCAPTION,
                                        packed as isize,
                                    );
                                }
                            }
                        }
                    }
                }
                0
            }
            WM_LBUTTONDOWN => {
                if let Some(shared) = shared_opt
                    && !shared.stop.load(Ordering::Acquire)
                    && !shared.parent_max_or_fs.load(Ordering::Relaxed)
                    && shared.parent_hwnd != 0
                {
                    let mut screen_pt = Point::default();
                    unsafe {
                        let _ = GetCursorPos(&mut screen_pt);
                    }
                    shared.drag_start_x.store(screen_pt.x, Ordering::Relaxed);
                    shared.drag_start_y.store(screen_pt.y, Ordering::Relaxed);
                    shared.drag_armed.store(true, Ordering::Relaxed);
                    return 0;
                }
                unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
            }
            0x0202 /* WM_LBUTTONUP */ => {
                if let Some(shared) = shared_opt {
                    shared.drag_armed.store(false, Ordering::Relaxed);
                }
                0
            }
            WM_LBUTTONDBLCLK => {
                if let Some(shared) = shared_opt
                    && !shared.stop.load(Ordering::Acquire)
                {
                    shared.drag_armed.store(false, Ordering::Relaxed);
                    shared.fullscreen_toggle_req.store(true, Ordering::Release);
                    shared.frames.request_repaint();
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
        }
    }

    fn pump_messages() {
        unsafe {
            let mut msg = Msg::default();
            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    fn create_child_stage_hwnd(shared: &Arc<StageShared>, cfg: &StageConfig) -> Result<isize> {
        ensure_stage_window_class();
        let class_w = wide_nul(STAGE_CLASS_NAME);
        let title_w = wide_nul("ScreenXStage");
        let style = WS_CHILD
            | WS_CLIPSIBLINGS
            | WS_CLIPCHILDREN
            | if cfg.visible { WS_VISIBLE } else { 0 };
        let h_inst = unsafe { GetModuleHandleW(ptr::null()) };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                class_w.as_ptr(),
                title_w.as_ptr(),
                style,
                cfg.x,
                cfg.y,
                cfg.w.clamp(1, 16384),
                cfg.h.clamp(1, 16384),
                shared.parent_hwnd,
                0,
                h_inst,
                ptr::null(),
            )
        };
        if hwnd == 0 {
            bail!("CreateWindowExW for ScreenXVideoStage failed");
        }
        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                Arc::as_ptr(shared) as *const c_void as isize,
            );
        }
        shared.child_hwnd.store(hwnd, Ordering::Release);
        Ok(hwnd)
    }

    #[cfg(test)]
    pub(super) fn create_offscreen_test_hwnd(w: i32, h: i32) -> Result<isize> {
        ensure_stage_window_class();
        let class_w = wide_nul(STAGE_CLASS_NAME);
        let title_w = wide_nul("ScreenXStageTest");
        let h_inst = unsafe { GetModuleHandleW(ptr::null()) };
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_w.as_ptr(),
                title_w.as_ptr(),
                WS_POPUP,
                0,
                0,
                w.max(1),
                h.max(1),
                0,
                0,
                h_inst,
                ptr::null(),
            )
        };
        if hwnd == 0 {
            bail!("CreateWindowExW test popup failed");
        }
        Ok(hwnd)
    }

    #[cfg(test)]
    pub(super) fn destroy_test_hwnd(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }

    enum ActiveBackend {
        D3d11(d3d11_backend::D3d11Renderer),
        D3d9(d3d9_backend::D3d9Renderer),
        OpenGl(gl_backend::OpenGlRenderer),
    }

    impl ActiveBackend {
        fn engine(&self) -> VideoRenderEngine {
            match self {
                Self::D3d11(_) => VideoRenderEngine::Direct3D11,
                Self::D3d9(_) => VideoRenderEngine::Direct3D9,
                Self::OpenGl(_) => VideoRenderEngine::OpenGL,
            }
        }

        fn render_yuv_arc(
            &mut self,
            frame: Arc<YuvVideoFrame>,
            cfg: &StageConfig,
        ) -> Result<()> {
            match self {
                Self::D3d11(r) => r.render_yuv_arc(frame, cfg),
                Self::D3d9(r) => r.render_yuv_arc(frame, cfg),
                Self::OpenGl(r) => r.render_yuv_arc(frame, cfg),
            }
        }

        fn render_rgba(&mut self, frame: &VideoFrame, cfg: &StageConfig) -> Result<()> {
            match self {
                Self::D3d11(r) => r.render_rgba(frame, cfg),
                Self::D3d9(r) => r.render_rgba(frame, cfg),
                Self::OpenGl(r) => r.render_rgba(frame, cfg),
            }
        }
    }

    /// RAII guard enabling 1 ms Windows system timer resolution (`winmm!timeBeginPeriod`)
    /// and Windows MMCSS (`avrt!AvSetMmThreadCharacteristicsW("Games")`) so Windows DWM & CPU
    /// scheduling never preempt the Native VSync presentation thread.
    struct MmcssAndTimerGuard {
        _winmm: Option<libloading::Library>,
        time_end_period: Option<unsafe extern "system" fn(u32) -> u32>,
        _avrt: Option<libloading::Library>,
        av_revert: Option<unsafe extern "system" fn(isize) -> i32>,
        mmcss_handle: isize,
    }

    impl MmcssAndTimerGuard {
        fn enter() -> Self {
            let mut winmm_lib = None;
            let mut time_end = None;
            if let Ok(lib) = unsafe { libloading::Library::new("winmm.dll") } {
                unsafe {
                    if let (Ok(begin_fn), Ok(end_fn)) = (
                        lib.get::<unsafe extern "system" fn(u32) -> u32>(b"timeBeginPeriod\0"),
                        lib.get::<unsafe extern "system" fn(u32) -> u32>(b"timeEndPeriod\0"),
                    )
                        && begin_fn(1) == 0 {
                            time_end = Some(*end_fn);
                        }
                }
                winmm_lib = Some(lib);
            }

            let mut avrt_lib = None;
            let mut av_revert = None;
            let mut mmcss_handle: isize = 0;
            if let Ok(lib) = unsafe { libloading::Library::new("avrt.dll") } {
                unsafe {
                    if let (Ok(set_fn), Ok(rev_fn)) = (
                        lib.get::<unsafe extern "system" fn(*const u16, *mut u32) -> isize>(
                            b"AvSetMmThreadCharacteristicsW\0",
                        ),
                        lib.get::<unsafe extern "system" fn(isize) -> i32>(
                            b"AvRevertMmThreadCharacteristics\0",
                        ),
                    ) {
                        let task_name: Vec<u16> = "Games\0".encode_utf16().collect();
                        let mut task_idx: u32 = 0;
                        let h = set_fn(task_name.as_ptr(), &mut task_idx);
                        if h != 0 {
                            mmcss_handle = h;
                            av_revert = Some(*rev_fn);
                        }
                    }
                }
                avrt_lib = Some(lib);
            }

            Self {
                _winmm: winmm_lib,
                time_end_period: time_end,
                _avrt: avrt_lib,
                av_revert,
                mmcss_handle,
            }
        }
    }

    impl Drop for MmcssAndTimerGuard {
        fn drop(&mut self) {
            unsafe {
                if self.mmcss_handle != 0
                    && let Some(rev) = self.av_revert
                {
                    let _ = rev(self.mmcss_handle);
                }
                if let Some(end) = self.time_end_period {
                    let _ = end(1);
                }
            }
        }
    }

    /// Sub-millisecond Windows 10/11 High-Resolution Waitable Timer (`~0.5 ms` wakeup precision).
    struct HiResSleeper {
        handle: Option<windows::Win32::Foundation::HANDLE>,
        qpc_freq: i64,
    }

    impl HiResSleeper {
        fn new(qpc_freq: i64) -> Self {
            use windows::Win32::System::Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
            };
            use windows::core::PCWSTR;
            const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
            let handle = unsafe {
                CreateWaitableTimerExW(
                    None,
                    PCWSTR::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
                .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS))
                .ok()
            };
            Self {
                handle,
                qpc_freq: qpc_freq.max(1),
            }
        }

        fn sleep_until_qpc(&self, target_qpc: i64, stop: &AtomicBool, stop_event: isize) {
            use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
            if stop.load(Ordering::Acquire) {
                return;
            }
            let now = qpc_now_ticks();
            let rem_ticks = target_qpc.saturating_sub(now);
            if rem_ticks <= 0 {
                return;
            }
            // Convert QPC ticks to 100-ns relative units (clamped to <= 25 ms so we never stall)
            let wait_100ns = ((rem_ticks as i128 * 10_000_000) / self.qpc_freq as i128)
                .clamp(1, 250_000) as i64;
            if let Some(h) = self.handle {
                let due: i64 = -wait_100ns;
                unsafe {
                    if SetWaitableTimer(h, &due, 0, None, None, false).is_ok() {
                        if stop_event != 0 {
                            let handles = [h.0 as isize, stop_event];
                            let _ = WaitForMultipleObjects(2, handles.as_ptr(), 0, 30);
                        } else {
                            let _ = WaitForSingleObject(h, 30);
                        }
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_micros((wait_100ns / 10).max(100) as u64));
        }
    }

    impl Drop for HiResSleeper {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
            }
        }
    }

    /// Reads the live hardware display VBlank clock from Windows DWM (`DwmGetCompositionTimingInfo`).
    fn query_dwm_vblank_clock(qpc_freq: i64) -> VBlankClock {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
        let mut info = DWM_TIMING_INFO {
            cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        if unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info).is_ok() } {
            let mut period = info.qpcRefreshPeriod as i64;
            if period <= 0 && info.rateRefresh.uiNumerator > 0 {
                period = ((qpc_freq as i128 * info.rateRefresh.uiDenominator as i128)
                    / info.rateRefresh.uiNumerator as i128) as i64;
            }
            if period > 0 && info.qpcVBlank > 0 {
                return VBlankClock {
                    qpc_vblank: info.qpcVBlank as i64,
                    qpc_refresh: period,
                };
            }
        }
        VBlankClock {
            qpc_vblank: qpc_now_ticks(),
            qpc_refresh: (qpc_freq / 60).max(1),
        }
    }

    fn cleanup_child_hwnd(shared: &StageShared, child_hwnd: &mut isize) {
        if *child_hwnd != 0 {
            let h = *child_hwnd;
            *child_hwnd = 0;
            shared.child_hwnd.store(0, Ordering::Release);
            unsafe {
                if IsWindow(h) != 0 {
                    let _ = SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                    let _ = ShowWindow(h, SW_HIDE);
                    let _ = DestroyWindow(h);
                }
            }
            pump_messages();
        }
    }

    pub fn run_stage_thread(shared: Arc<StageShared>) {
        // THREAD_PRIORITY_ABOVE_NORMAL (1) + Windows MMCSS ("Games") + 1 ms system timer resolution
        // for rock-steady hardware VBlank pacing.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), 1);
        }
        let mut child_hwnd: isize = 0;
        let run_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_stage_thread_inner(&shared, &mut child_hwnd);
        }));
        if run_res.is_err() {
            warn!("ScreenX video stage thread caught unexpected panic; tearing down cleanly");
            shared.frames.set_native_stage_active(false);
        }
        cleanup_child_hwnd(&shared, &mut child_hwnd);
    }

    fn run_stage_thread_inner(shared: &Arc<StageShared>, child_hwnd: &mut isize) {
        let mut mmcss_guard: Option<MmcssAndTimerGuard> = None;
        let qpc_freq = qpc_frequency();
        let hi_res_sleeper = HiResSleeper::new(qpc_freq);
        let mut vsync_pacer = NativeVSyncPacer::new(qpc_freq);

        let wake = shared.frames.render_wake_handle();
        let mut seen_wake: u64 = 0;
        let stop_event = shared.stop_event.load(Ordering::Acquire);

        let mut backend: Option<ActiveBackend> = None;
        let mut applied_rect: (i32, i32, i32, i32) = (0, 0, 0, 0);
        let mut applied_vis = false;
        let mut last_rendered_seq: u64 = 0;
        let mut last_rendered_cfg: Option<StageConfig> = None;
        let mut consecutive_render_errs: u32 = 0;
        let mut present_win_start = Instant::now();
        let mut present_win_frames: u64 = 0;

        while !shared.stop.load(Ordering::Acquire) {
            if shared.parent_hwnd != 0 && unsafe { IsWindow(shared.parent_hwnd) == 0 } {
                break;
            }
            pump_messages();

            if *child_hwnd != 0 && unsafe { IsWindow(*child_hwnd) == 0 } {
                // Child HWND was externally destroyed (e.g. parent teardown); drop GPU backend cleanly.
                backend = None;
                *child_hwnd = 0;
                shared.child_hwnd.store(0, Ordering::Release);
                applied_vis = false;
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
            }

            let mut cfg = *shared.config.lock();
            cfg.w = cfg.w.clamp(1, 16384);
            cfg.h = cfg.h.clamp(1, 16384);

            // Detect minimized / 0x0 client rect parent window so we never ResizeBuffers(0x0),
            // spin-present on an occluded window, or crash during Win+D / monitor sleep!
            let mut parent_minimized = false;
            if shared.parent_hwnd != 0 {
                let mut pr = Rect::default();
                let iconic = unsafe { IsIconic(shared.parent_hwnd) != 0 };
                let got_rect = unsafe { GetClientRect(shared.parent_hwnd, &mut pr) != 0 };
                if iconic || !got_rect || pr.right <= 0 || pr.bottom <= 0 {
                    parent_minimized = true;
                } else {
                    cfg.x = cfg.x.clamp(0, (pr.right - 1).max(0));
                    cfg.y = cfg.y.clamp(0, (pr.bottom - 1).max(0));
                    cfg.w = cfg.w.clamp(1, (pr.right - cfg.x).max(1));
                    cfg.h = cfg.h.clamp(1, (pr.bottom - cfg.y).max(1));
                }
            }

            let effective_visible = cfg.visible && !parent_minimized;

            // Only hold Windows MMCSS ("Games") & 1 ms timer resolution while actively mirroring!
            if effective_visible {
                if mmcss_guard.is_none() {
                    mmcss_guard = Some(MmcssAndTimerGuard::enter());
                }
            } else if mmcss_guard.is_some() {
                mmcss_guard = None;
            }

            // Reclaim video SwapChain + YUV GPU textures immediately when disconnected (Home screen)
            if !cfg.visible && !shared.frames.has_any_frame() && backend.is_some() {
                backend = None;
                if *child_hwnd != 0 {
                    cleanup_child_hwnd(shared, child_hwnd);
                    applied_vis = false;
                }
            }

            // If Render Engine changed (Direct3D 11 <-> Direct3D 9 <-> OpenGL), recreate a clean child HWND
            // because Win32 SetPixelFormat can only be set once per HWND lifecycle.
            let need_recreate = backend
                .as_ref()
                .is_some_and(|b| b.engine() != cfg.engine)
                || (effective_visible && (*child_hwnd == 0 || backend.is_none()));

            if need_recreate {
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
                backend = None;
                if *child_hwnd != 0 {
                    cleanup_child_hwnd(shared, child_hwnd);
                    applied_vis = false;
                }

                if effective_visible && !shared.stop.load(Ordering::Acquire) {
                    match create_child_stage_hwnd(shared, &cfg) {
                        Ok(hwnd) => {
                            *child_hwnd = hwnd;
                            applied_rect = (cfg.x, cfg.y, cfg.w, cfg.h);
                            applied_vis = cfg.visible;

                            if shared.stop.load(Ordering::Acquire) {
                                break;
                            }

                            let created = match cfg.engine {
                                VideoRenderEngine::Direct3D11 => {
                                    d3d11_backend::D3d11Renderer::new(
                                        hwnd,
                                        cfg.w as u32,
                                        cfg.h as u32,
                                        cfg.vsync_mode == VSyncMode::NativeSmooth,
                                    )
                                    .map(ActiveBackend::D3d11)
                                    .or_else(|e| {
                                        warn!(
                                            "Direct3D 11 init failed ({e:#}), falling back to Direct3D 9"
                                        );
                                        d3d9_backend::D3d9Renderer::new(
                                            hwnd,
                                            cfg.w as u32,
                                            cfg.h as u32,
                                            cfg.color_space,
                                        )
                                        .map(ActiveBackend::D3d9)
                                    })
                                    .or_else(|e| {
                                        warn!(
                                            "Direct3D 9 fallback failed ({e:#}), falling back to OpenGL"
                                        );
                                        gl_backend::OpenGlRenderer::new(hwnd)
                                            .map(ActiveBackend::OpenGl)
                                    })
                                }
                                VideoRenderEngine::Direct3D9 => d3d9_backend::D3d9Renderer::new(
                                    hwnd,
                                    cfg.w as u32,
                                    cfg.h as u32,
                                    cfg.color_space,
                                )
                                .map(ActiveBackend::D3d9)
                                .or_else(|e| {
                                    warn!("Direct3D 9 init failed ({e:#}), falling back to Direct3D 11");
                                    d3d11_backend::D3d11Renderer::new(
                                        hwnd,
                                        cfg.w as u32,
                                        cfg.h as u32,
                                        cfg.vsync_mode == VSyncMode::NativeSmooth,
                                    )
                                    .map(ActiveBackend::D3d11)
                                })
                                .or_else(|e| {
                                    warn!("Direct3D 11 fallback failed ({e:#}), falling back to OpenGL");
                                    gl_backend::OpenGlRenderer::new(hwnd).map(ActiveBackend::OpenGl)
                                }),
                                VideoRenderEngine::OpenGL => gl_backend::OpenGlRenderer::new(hwnd)
                                    .map(ActiveBackend::OpenGl)
                                    .or_else(|e| {
                                        warn!(
                                            "OpenGL init failed ({e:#}), falling back to Direct3D 11"
                                        );
                                        d3d11_backend::D3d11Renderer::new(
                                            hwnd,
                                            cfg.w as u32,
                                            cfg.h as u32,
                                            cfg.vsync_mode == VSyncMode::NativeSmooth,
                                        )
                                        .map(ActiveBackend::D3d11)
                                    })
                                    .or_else(|e| {
                                        warn!(
                                            "Direct3D 11 fallback failed ({e:#}), falling back to Direct3D 9"
                                        );
                                        d3d9_backend::D3d9Renderer::new(
                                            hwnd,
                                            cfg.w as u32,
                                            cfg.h as u32,
                                            cfg.color_space,
                                        )
                                        .map(ActiveBackend::D3d9)
                                    }),
                            };

                            match created {
                                Ok(b) => {
                                    info!(
                                        "ScreenX native video stage active: {} ({}x{}, {}, {})",
                                        b.engine().label(),
                                        cfg.w,
                                        cfg.h,
                                        cfg.vsync_mode.label(),
                                        cfg.color_space.label()
                                    );
                                    backend = Some(b);
                                    last_rendered_seq = 0;
                                    last_rendered_cfg = None;
                                    consecutive_render_errs = 0;
                                    vsync_pacer.reset();
                                }
                                Err(e) => {
                                    warn!("Failed to create native video stage renderer: {e:#}");
                                    shared.frames.set_native_stage_active(false);
                                }
                            }
                        }
                        Err(e) => {
                            warn!("Failed to create video stage child HWND: {e:#}");
                        }
                    }
                }
            }

            if shared.stop.load(Ordering::Acquire) {
                break;
            }

            if *child_hwnd != 0 && !parent_minimized {
                let target_rect = (cfg.x, cfg.y, cfg.w, cfg.h);
                if target_rect != applied_rect {
                    unsafe {
                        let _ = SetWindowPos(
                            *child_hwnd,
                            0,
                            cfg.x,
                            cfg.y,
                            cfg.w,
                            cfg.h,
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    pump_messages();
                    applied_rect = target_rect;
                }
                if cfg.visible != applied_vis {
                    unsafe {
                        let _ = ShowWindow(
                            *child_hwnd,
                            if cfg.visible {
                                SW_SHOWNOACTIVATE
                            } else {
                                SW_HIDE
                            },
                        );
                    }
                    applied_vis = cfg.visible;
                }
            }

            let mut presented = false;
            let mut reset_backend = false;
            if effective_visible
                && !shared.stop.load(Ordering::Acquire)
                && let Some(ref mut b) = backend
            {
                let cfg_changed = last_rendered_cfg != Some(cfg);
                if cfg_changed
                    && last_rendered_cfg.is_some_and(|prev| prev.vsync_mode != cfg.vsync_mode)
                {
                    vsync_pacer.reset();
                }

                // In Native VSync (Smooth) mode, pull frames from the micro-jitter FIFO
                // and lock presentation onto the monitor's exact hardware VBlank grid.
                let next_yuv = if cfg.vsync_mode == VSyncMode::NativeSmooth {
                    if let Some((yf, arrival_qpc, remaining)) = shared.frames.pop_paced_yuv() {
                        Some((yf, Some((arrival_qpc, remaining))))
                    } else if cfg_changed {
                        shared.frames.latest_yuv().map(|yf| (yf, None))
                    } else {
                        None
                    }
                } else {
                    shared.frames.latest_yuv().map(|yf| (yf, None))
                };

                if let Some((yf, paced_meta)) = next_yuv {
                    let yseq = yf.seq;
                    if yseq != last_rendered_seq || cfg_changed {
                        if let Some((arrival_qpc, remaining)) = paced_meta {
                            let now_qpc = qpc_now_ticks();
                            let vblank = query_dwm_vblank_clock(qpc_freq);
                            let (wake_qpc, _target_vb) = vsync_pacer.schedule_frame(
                                arrival_qpc,
                                now_qpc,
                                remaining,
                                vblank,
                            );
                            if wake_qpc > now_qpc {
                                hi_res_sleeper.sleep_until_qpc(wake_qpc, &shared.stop, stop_event);
                                pump_messages();
                            }
                        }

                        if shared.stop.load(Ordering::Acquire) {
                            break;
                        }

                        match b.render_yuv_arc(yf, &cfg) {
                            Ok(()) => {
                                last_rendered_seq = yseq;
                                last_rendered_cfg = Some(cfg);
                                consecutive_render_errs = 0;
                                presented = true;
                            }
                            Err(e) => {
                                consecutive_render_errs = consecutive_render_errs.saturating_add(1);
                                debug!("Video stage YUV render transient error ({consecutive_render_errs}): {e:#}");
                                if consecutive_render_errs >= 3 {
                                    warn!("Video stage device lost/reset after 3 errors ({e:#}); recreating renderer");
                                    reset_backend = true;
                                }
                            }
                        }
                    }
                } else if let Some(rf) = shared.frames.latest()
                    && (rf.seq != last_rendered_seq || cfg_changed)
                {
                    match b.render_rgba(&rf, &cfg) {
                        Ok(()) => {
                            last_rendered_seq = rf.seq;
                            last_rendered_cfg = Some(cfg);
                            consecutive_render_errs = 0;
                            presented = true;
                        }
                        Err(e) => {
                            consecutive_render_errs = consecutive_render_errs.saturating_add(1);
                            debug!("Video stage RGBA render transient error ({consecutive_render_errs}): {e:#}");
                            if consecutive_render_errs >= 3 {
                                warn!("Video stage device lost/reset after 3 errors ({e:#}); recreating renderer");
                                reset_backend = true;
                            }
                        }
                    }
                }
            }
            if reset_backend {
                backend = None;
                consecutive_render_errs = 0;
                vsync_pacer.reset();
                present_win_start = Instant::now();
                present_win_frames = 0;
                // Brief interruptible backoff so a sleeping display or GPU TDR does not tight-loop recreate devices
                let (lock, cv) = &*wake;
                let mut g = lock.lock();
                if !shared.stop.load(Ordering::Acquire) {
                    let _ = cv.wait_for(&mut g, Duration::from_millis(50));
                }
            }

            if presented {
                present_win_frames += 1;
            }
            if !effective_visible || backend.is_none() {
                present_win_start = Instant::now();
                present_win_frames = 0;
            } else {
                let elapsed = present_win_start.elapsed();
                if elapsed >= Duration::from_secs(15) {
                    if present_win_frames > 0 {
                        let fps = present_win_frames as f64 / elapsed.as_secs_f64();
                        let q_drops = shared.frames.take_pacing_queue_drops();
                        info!(
                            "Stage present stats: fps={fps:.1}, q_drops={q_drops}, vsync={:?}, engine={:?}",
                            cfg.vsync_mode, cfg.engine
                        );
                    }
                    present_win_start = Instant::now();
                    present_win_frames = 0;
                }
            }

            pump_messages();

            let has_more_paced = effective_visible
                && cfg.vsync_mode == VSyncMode::NativeSmooth
                && shared.frames.paced_yuv_len() > 0;
            if !presented && !has_more_paced {
                let (lock, cv) = &*wake;
                let mut g = lock.lock();
                if *g == seen_wake && !shared.stop.load(Ordering::Acquire) {
                    let wait_ms = if effective_visible { 15 } else { 250 };
                    let _ = cv.wait_for(&mut g, Duration::from_millis(wait_ms));
                }
                seen_wake = *g;
            } else {
                seen_wake = *wake.0.lock();
            }
        }

        drop(backend);
        cleanup_child_hwnd(shared, child_hwnd);
    }
}

#[cfg(windows)]
pub mod d3d11_backend {
    use super::*;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
        D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_RASTERIZER_DESC,
        D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer, ID3D11Device,
        ID3D11DeviceContext, ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
        DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
        DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice1, IDXGIFactory2,
        IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2, IDXGISwapChainMedia,
    };
    use windows::Win32::System::Threading::WaitForSingleObject;
    use windows::core::{BOOL, Interface};

    /// Pre-compiled DXBC shaders from `src/shaders/stage_d3d11.hlsl` (vs_4_0 / ps_4_0).
    /// Eliminates runtime `d3dcompiler_47.dll` loading (~5-15 MB RAM + cold compile latency).
    const STAGE_VS_DXBC: &[u8] = include_bytes!("shaders/stage_vs.dxbc");
    const STAGE_PS_YUV_DXBC: &[u8] = include_bytes!("shaders/stage_ps_yuv.dxbc");
    const STAGE_PS_RGBA_DXBC: &[u8] = include_bytes!("shaders/stage_ps_rgba.dxbc");

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct StageParamsCb {
        verts: [[f32; 4]; 4],
        yuv_consts: [[f32; 4]; 4],
        luma_size: [f32; 4],
        flags: [f32; 4],
        filter_params: [f32; 4],
    }

    #[derive(Default)]
    struct D3d11PlaneTex {
        tex: Option<ID3D11Texture2D>,
        srv: Option<ID3D11ShaderResourceView>,
        w: u32,
        h: u32,
        fmt: DXGI_FORMAT,
    }

    pub struct D3d11Renderer {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        ctx_lock: Arc<parking_lot::Mutex<()>>,
        swap_chain: IDXGISwapChain1,
        rtv: Option<ID3D11RenderTargetView>,
        vs: ID3D11VertexShader,
        ps_yuv: ID3D11PixelShader,
        ps_rgba: ID3D11PixelShader,
        cb: ID3D11Buffer,
        samp_linear: ID3D11SamplerState,
        samp_point: ID3D11SamplerState,
        rast_state: ID3D11RasterizerState,
        waitable_obj: Option<HANDLE>,
        swap_flags: u32,
        buffer_count: u32,
        allow_tearing: bool,
        drr_applied_mode: Option<bool>,
        bb_w: u32,
        bb_h: u32,
        tex_y: D3d11PlaneTex,
        tex_u: D3d11PlaneTex,
        tex_v: D3d11PlaneTex,
        tex_rgba: D3d11PlaneTex,
    }

    impl D3d11Renderer {
        pub fn new(
            hwnd: isize,
            w: u32,
            h: u32,
            prefer_triple_buffer: bool,
        ) -> Result<Self> {
            let bw = w.max(1);
            let bh = h.max(1);
            unsafe {
                let (device, context, ctx_lock) =
                    if let Some(shared) = crate::d3d11_ui_host::shared_d3d11_device() {
                        shared
                    } else {
                        let feature_levels = [
                            D3D_FEATURE_LEVEL_11_1,
                            D3D_FEATURE_LEVEL_11_0,
                            D3D_FEATURE_LEVEL_10_1,
                            D3D_FEATURE_LEVEL_10_0,
                        ];
                        let mut device_opt: Option<ID3D11Device> = None;
                        let mut context_opt: Option<ID3D11DeviceContext> = None;
                        D3D11CreateDevice(
                            None,
                            D3D_DRIVER_TYPE_HARDWARE,
                            HMODULE::default(),
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            Some(&feature_levels),
                            D3D11_SDK_VERSION,
                            Some(&mut device_opt),
                            None,
                            Some(&mut context_opt),
                        )
                        .map_err(|e| anyhow!("D3D11CreateDevice failed: {e}"))?;

                        let device = device_opt.ok_or_else(|| anyhow!("D3D11 device null"))?;
                        let context = context_opt.ok_or_else(|| anyhow!("D3D11 context null"))?;
                        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                            let _ = mt.SetMultithreadProtected(true);
                        }
                        (device, context, Arc::new(parking_lot::Mutex::new(())))
                    };

                let dxgi_dev: IDXGIDevice1 = device
                    .cast()
                    .map_err(|e| anyhow!("Query IDXGIDevice1 failed: {e}"))?;
                let _ = dxgi_dev.SetMaximumFrameLatency(1);
                let adapter: IDXGIAdapter = dxgi_dev
                    .GetAdapter()
                    .map_err(|e| anyhow!("IDXGIDevice1::GetAdapter failed: {e}"))?;
                let factory: IDXGIFactory2 = adapter
                    .GetParent()
                    .map_err(|e| anyhow!("IDXGIAdapter::GetParent(IDXGIFactory2) failed: {e}"))?;

                // Query Windows 10/11 DXGI tearing support so VSync Off uses true zero-wait
                // `DXGI_PRESENT_ALLOW_TEARING` without ever recreating the swapchain!
                let mut allow_tearing = false;
                if let Ok(f5) = factory.cast::<IDXGIFactory5>() {
                    let mut tearing_flag: BOOL = BOOL(0);
                    if f5
                        .CheckFeatureSupport(
                            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                            (&mut tearing_flag as *mut BOOL).cast(),
                            std::mem::size_of::<BOOL>() as u32,
                        )
                        .is_ok()
                        && tearing_flag.as_bool()
                    {
                        allow_tearing = true;
                    }
                }

                let hwnd_w = HWND(hwnd as *mut c_void);
                let f_wait = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
                let f_tear = if allow_tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                };
                // Use 2 backbuffers in LowLatency/Off (~8-12 MB less Intel UMA VRAM/RAM) and
                // 3 backbuffers (fallback 2) in NativeSmooth to avoid 144 Hz flip contention.
                let mut try_configs = Vec::with_capacity(7);
                if prefer_triple_buffer {
                    try_configs.push((DXGI_SWAP_EFFECT_FLIP_DISCARD, 3u32, f_wait | f_tear));
                    try_configs.push((DXGI_SWAP_EFFECT_FLIP_DISCARD, 3u32, f_wait));
                }
                try_configs.extend_from_slice(&[
                    (DXGI_SWAP_EFFECT_FLIP_DISCARD, 2u32, f_wait | f_tear),
                    (DXGI_SWAP_EFFECT_FLIP_DISCARD, 2u32, f_wait),
                    (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 2u32, f_wait),
                    (DXGI_SWAP_EFFECT_FLIP_DISCARD, 2u32, 0u32),
                    (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 2u32, 0u32),
                ]);

                let mut swap_chain_opt: Option<(IDXGISwapChain1, u32, u32)> = None;
                let mut last_err = String::new();
                for (swap_effect, buf_count, flags) in try_configs {
                    let desc = DXGI_SWAP_CHAIN_DESC1 {
                        Width: bw,
                        Height: bh,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        Stereo: BOOL(0),
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                        BufferCount: buf_count,
                        Scaling: DXGI_SCALING_STRETCH,
                        SwapEffect: swap_effect,
                        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                        Flags: flags,
                    };
                    match factory.CreateSwapChainForHwnd(&device, hwnd_w, &desc, None, None) {
                        Ok(sc) => {
                            swap_chain_opt = Some((sc, buf_count, flags));
                            break;
                        }
                        Err(e) => {
                            last_err = format!("{e}");
                        }
                    }
                }
                let (swap_chain, buffer_count, swap_flags) = swap_chain_opt
                    .ok_or_else(|| anyhow!("CreateSwapChainForHwnd (Flip Model) failed: {last_err}"))?;
                let tearing_active =
                    (swap_flags & (DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32)) != 0;

                let _ = factory.MakeWindowAssociation(hwnd_w, DXGI_MWA_NO_ALT_ENTER);

                let waitable_obj = if (swap_flags
                    & (DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32))
                    != 0
                {
                    swap_chain.cast::<IDXGISwapChain2>().ok().and_then(|sc2| {
                        let _ = sc2.SetMaximumFrameLatency(1);
                        let h = sc2.GetFrameLatencyWaitableObject();
                        if !h.is_invalid() { Some(h) } else { None }
                    })
                } else {
                    None
                };

                let mut vs_opt: Option<ID3D11VertexShader> = None;
                device
                    .CreateVertexShader(STAGE_VS_DXBC, None, Some(&mut vs_opt))
                    .map_err(|e| anyhow!("CreateVertexShader failed: {e}"))?;
                let vs = vs_opt.ok_or_else(|| anyhow!("VertexShader null"))?;

                let mut ps_yuv_opt: Option<ID3D11PixelShader> = None;
                device
                    .CreatePixelShader(STAGE_PS_YUV_DXBC, None, Some(&mut ps_yuv_opt))
                    .map_err(|e| anyhow!("CreatePixelShader(yuv) failed: {e}"))?;
                let ps_yuv = ps_yuv_opt.ok_or_else(|| anyhow!("PixelShader(yuv) null"))?;

                let mut ps_rgba_opt: Option<ID3D11PixelShader> = None;
                device
                    .CreatePixelShader(STAGE_PS_RGBA_DXBC, None, Some(&mut ps_rgba_opt))
                    .map_err(|e| anyhow!("CreatePixelShader(rgba) failed: {e}"))?;
                let ps_rgba = ps_rgba_opt.ok_or_else(|| anyhow!("PixelShader(rgba) null"))?;

                let cb_desc = D3D11_BUFFER_DESC {
                    ByteWidth: std::mem::size_of::<StageParamsCb>() as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                    StructureByteStride: 0,
                };
                let mut cb_opt: Option<ID3D11Buffer> = None;
                device
                    .CreateBuffer(&cb_desc, None, Some(&mut cb_opt))
                    .map_err(|e| anyhow!("CreateBuffer(cb) failed: {e}"))?;
                let cb = cb_opt.ok_or_else(|| anyhow!("Constant buffer null"))?;

                let make_sampler = |filter| -> Result<ID3D11SamplerState> {
                    let sdesc = D3D11_SAMPLER_DESC {
                        Filter: filter,
                        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    };
                    let mut s_opt: Option<ID3D11SamplerState> = None;
                    device
                        .CreateSamplerState(&sdesc, Some(&mut s_opt))
                        .map_err(|e| anyhow!("CreateSamplerState failed: {e}"))?;
                    s_opt.ok_or_else(|| anyhow!("SamplerState null"))
                };
                let samp_linear = make_sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
                let samp_point = make_sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?;

                let rdesc = D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: BOOL(0),
                    ..Default::default()
                };
                let mut rs_opt: Option<ID3D11RasterizerState> = None;
                device
                    .CreateRasterizerState(&rdesc, Some(&mut rs_opt))
                    .map_err(|e| anyhow!("CreateRasterizerState failed: {e}"))?;
                let rast_state = rs_opt.ok_or_else(|| anyhow!("RasterizerState null"))?;

                let mut renderer = Self {
                    device,
                    context,
                    ctx_lock,
                    swap_chain,
                    rtv: None,
                    vs,
                    ps_yuv,
                    ps_rgba,
                    cb,
                    samp_linear,
                    samp_point,
                    rast_state,
                    waitable_obj,
                    swap_flags,
                    buffer_count,
                    allow_tearing: tearing_active,
                    drr_applied_mode: None,
                    bb_w: bw,
                    bb_h: bh,
                    tex_y: D3d11PlaneTex::default(),
                    tex_u: D3d11PlaneTex::default(),
                    tex_v: D3d11PlaneTex::default(),
                    tex_rgba: D3d11PlaneTex::default(),
                };
                renderer.create_rtv()?;
                Ok(renderer)
            }
        }

        fn create_rtv(&mut self) -> Result<()> {
            unsafe {
                let back_buf: ID3D11Texture2D = self
                    .swap_chain
                    .GetBuffer(0)
                    .map_err(|e| anyhow!("D3D11 SwapChain::GetBuffer(0) failed: {e}"))?;
                let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
                self.device
                    .CreateRenderTargetView(&back_buf, None, Some(&mut rtv_opt))
                    .map_err(|e| anyhow!("CreateRenderTargetView failed: {e}"))?;
                self.rtv = rtv_opt;
                Ok(())
            }
        }

        fn ensure_backbuffer(&mut self, w: u32, h: u32) -> Result<()> {
            let tw = w.max(1);
            let th = h.max(1);
            if self.bb_w == tw && self.bb_h == th && self.rtv.is_some() {
                return Ok(());
            }
            unsafe {
                self.context.OMSetRenderTargets(None, None);
                self.rtv = None;
                self.swap_chain
                    .ResizeBuffers(
                        self.buffer_count,
                        tw,
                        th,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(self.swap_flags as i32),
                    )
                    .map_err(|e| anyhow!("D3D11 ResizeBuffers({tw}x{th}) failed: {e}"))?;
            }
            self.bb_w = tw;
            self.bb_h = th;
            self.create_rtv()
        }

        #[allow(clippy::too_many_arguments)]
        fn upload_plane_strided(
            device: &ID3D11Device,
            context: &ID3D11DeviceContext,
            slot: &mut D3d11PlaneTex,
            w: u32,
            h: u32,
            fmt: DXGI_FORMAT,
            row_bytes: usize,
            src_ptr: *const u8,
            src_stride: isize,
        ) -> Result<()> {
            if w == 0 || h == 0 || w > 16384 || h > 16384 || row_bytes == 0 {
                bail!("D3D11 upload_plane_strided invalid dimensions {w}x{h} (row_bytes={row_bytes})");
            }
            if src_ptr.is_null() || src_stride.unsigned_abs() < row_bytes {
                bail!(
                    "D3D11 upload_plane_strided invalid source (null={}, stride={}, row_bytes={})",
                    src_ptr.is_null(),
                    src_stride,
                    row_bytes
                );
            }
            if slot.tex.is_none() || slot.w != w || slot.h != h || slot.fmt != fmt {
                slot.srv = None;
                slot.tex = None;
                let tdesc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: fmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                unsafe {
                    let mut tex_opt: Option<ID3D11Texture2D> = None;
                    device
                        .CreateTexture2D(&tdesc, None, Some(&mut tex_opt))
                        .map_err(|e| anyhow!("D3D11 CreateTexture2D({w}x{h}) failed: {e}"))?;
                    let tex = tex_opt.ok_or_else(|| anyhow!("D3D11 Texture2D null"))?;
                    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
                    device
                        .CreateShaderResourceView(&tex, None, Some(&mut srv_opt))
                        .map_err(|e| anyhow!("D3D11 CreateShaderResourceView failed: {e}"))?;
                    slot.tex = Some(tex);
                    slot.srv = srv_opt;
                    slot.w = w;
                    slot.h = h;
                    slot.fmt = fmt;
                }
            }

            let tex = slot.tex.as_ref().ok_or_else(|| anyhow!("D3D11 texture missing"))?;
            unsafe {
                // `D3D11_USAGE_DEFAULT` + `UpdateSubresource` eliminates the Intel UMA D3D11
                // driver's 3-6x `WRITE_DISCARD` shadow-renaming RAM pool (~25-35 MB saved!) and
                // passes FFmpeg's strided `AVFrame` plane straight to hardware DMA.
                if src_stride > 0 {
                    context.UpdateSubresource(
                        tex,
                        0,
                        None,
                        src_ptr.cast(),
                        src_stride as u32,
                        0,
                    );
                } else {
                    let rows = h as usize;
                    let mut packed = vec![0u8; row_bytes * rows];
                    for r in 0..rows {
                        ptr::copy_nonoverlapping(
                            src_ptr.offset((r as isize) * src_stride),
                            packed.as_mut_ptr().add(r * row_bytes),
                            row_bytes,
                        );
                    }
                    context.UpdateSubresource(
                        tex,
                        0,
                        None,
                        packed.as_ptr().cast(),
                        row_bytes as u32,
                        0,
                    );
                }
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn draw_quad(
            &mut self,
            src_w: usize,
            src_h: usize,
            cfg: &StageConfig,
            use_yuv: bool,
            consts: [[f32; 4]; 4],
            bicubic_chroma: bool,
            srvs: [Option<ID3D11ShaderResourceView>; 3],
            do_present: bool,
        ) -> Result<()> {
            let vp_w = self.bb_w;
            let vp_h = self.bb_h;
            let (x0, y0, x1, y1) =
                compute_aspect_fit_rect(src_w, src_h, cfg.rotation, vp_w, vp_h);
            let vw = vp_w as f32;
            let vh = vp_h as f32;
            let ndc_x0 = (x0 / vw) * 2.0 - 1.0;
            let ndc_x1 = (x1 / vw) * 2.0 - 1.0;
            let ndc_y_top = 1.0 - (y0 / vh) * 2.0;
            let ndc_y_bot = 1.0 - (y1 / vh) * 2.0;
            let [uv_tl, uv_tr, uv_br, uv_bl] = rotated_uvs(cfg.rotation);

            let fw = src_w.max(1) as f32;
            let fh = src_h.max(1) as f32;
            let cb_data = StageParamsCb {
                verts: [
                    [ndc_x0, ndc_y_top, uv_tl[0], uv_tl[1]],
                    [ndc_x1, ndc_y_top, uv_tr[0], uv_tr[1]],
                    [ndc_x0, ndc_y_bot, uv_bl[0], uv_bl[1]],
                    [ndc_x1, ndc_y_bot, uv_br[0], uv_br[1]],
                ],
                yuv_consts: consts,
                luma_size: [fw, fh, 1.0 / fw, 1.0 / fh],
                flags: [
                    if cfg.anti_aliasing { 1.0 } else { 0.0 },
                    if bicubic_chroma { 1.0 } else { 0.0 },
                    0.0,
                    0.0,
                ],
                filter_params: [
                    (cfg.filter_sharpness_x100 as f32 * 0.01).clamp(0.0, 1.0),
                    (cfg.filter_brightness_x100 as f32 * 0.01).clamp(-0.25, 0.25),
                    (cfg.filter_vibrance_x100 as f32 * 0.01).clamp(-0.50, 0.50),
                    0.0,
                ],
            };

            let rtv = self
                .rtv
                .clone()
                .ok_or_else(|| anyhow!("D3D11 RTV unavailable"))?;
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: vw,
                Height: vh,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let clear_col = [5.0 / 255.0, 7.0 / 255.0, 10.0 / 255.0, 1.0];

            unsafe {
                self.context.UpdateSubresource(
                    &self.cb,
                    0,
                    None,
                    (&cb_data as *const StageParamsCb).cast(),
                    0,
                    0,
                );
                // Required before every Flip-Model draw because Present() unbinds RTVs, and
                // reset blend state because the immediate context is shared with the egui UI host!
                self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
                self.context.RSSetViewports(Some(&[vp]));
                self.context.RSSetState(&self.rast_state);
                self.context.ClearRenderTargetView(&rtv, &clear_col);

                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                self.context.IASetInputLayout(None);
                self.context.VSSetShader(&self.vs, None);
                self.context
                    .VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                if use_yuv {
                    self.context.PSSetShader(&self.ps_yuv, None);
                } else {
                    self.context.PSSetShader(&self.ps_rgba, None);
                }
                self.context
                    .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.context.PSSetSamplers(
                    0,
                    Some(&[Some(self.samp_linear.clone()), Some(self.samp_point.clone())]),
                );
                self.context.PSSetShaderResources(0, Some(&srvs));
                self.context.Draw(4, 0);

                // Unbind SRVs cleanly before next Map(WRITE_DISCARD)
                self.context.PSSetShaderResources(0, Some(&[None, None, None]));

                if do_present {
                    self.present_frame(cfg)?;
                }
            }
            Ok(())
        }

        fn present_frame(&mut self, cfg: &StageConfig) -> Result<()> {
            self.sync_drr_present_duration(cfg.vsync_mode == VSyncMode::NativeSmooth);
            unsafe {
                let hr = if cfg.vsync_mode == VSyncMode::Off {
                    if self.allow_tearing {
                        let r = self.swap_chain.Present(0, DXGI_PRESENT_ALLOW_TEARING);
                        if r.is_err() {
                            self.swap_chain.Present(0, DXGI_PRESENT(0))
                        } else {
                            r
                        }
                    } else {
                        self.swap_chain.Present(0, DXGI_PRESENT(0))
                    }
                } else {
                    self.swap_chain.Present(1, DXGI_PRESENT(0))
                };
                if hr.is_err() {
                    bail!("D3D11 Present failed: 0x{:08X}", hr.0 as u32);
                }
            }
            Ok(())
        }

        /// Requests exact integer 60 Hz / 120 Hz custom present duration on Windows 11 DRR/VRR
        /// displays via `IDXGISwapChainMedia::SetPresentDuration` (safe no-op if panel doesn't support it).
        fn sync_drr_present_duration(&mut self, enable_native_smooth: bool) {
            if self.drr_applied_mode == Some(enable_native_smooth) {
                return;
            }
            self.drr_applied_mode = Some(enable_native_smooth);
            let Ok(media) = self.swap_chain.cast::<IDXGISwapChainMedia>() else {
                return;
            };
            unsafe {
                if !enable_native_smooth {
                    let _ = media.SetPresentDuration(0);
                    return;
                }
                // Try exact 120 Hz (83,333 * 100ns) first, then exact 60 Hz (166,667 * 100ns).
                for desired in [83_333u32, 166_667u32] {
                    let mut smaller: u32 = 0;
                    let mut larger: u32 = 0;
                    if media
                        .CheckPresentDurationSupport(desired, &mut smaller, &mut larger)
                        .is_ok()
                    {
                        let matched = if smaller > 0 && smaller.abs_diff(desired) <= 200 {
                            Some(smaller)
                        } else if larger > 0 && larger.abs_diff(desired) <= 200 {
                            Some(larger)
                        } else {
                            None
                        };
                        if let Some(dur) = matched {
                            let _ = media.SetPresentDuration(dur);
                            debug!("DXGI DRR custom present duration active: {dur} (100ns)");
                            return;
                        }
                    }
                }
            }
        }

        fn wait_frame_latency(&self) {
            if let Some(h) = self.waitable_obj {
                unsafe {
                    let _ = WaitForSingleObject(h, 20);
                }
            }
        }

        pub fn render_yuv_arc(
            &mut self,
            frame: Arc<YuvVideoFrame>,
            cfg: &StageConfig,
        ) -> Result<()> {
            if frame.width == 0
                || frame.height == 0
                || frame.width > 16384
                || frame.height > 16384
                || !frame.has_valid_storage()
            {
                bail!(
                    "D3D11 render_yuv_arc invalid frame {}x{}",
                    frame.width,
                    frame.height
                );
            }
            self.wait_frame_latency();
            let lock = Arc::clone(&self.ctx_lock);
            let fw = frame.width;
            let fh = frame.height;
            {
                let _ctx_guard = lock.lock();
                self.ensure_backbuffer(cfg.w.clamp(1, 16384) as u32, cfg.h.clamp(1, 16384) as u32)?;
                let full_range = frame.full_range;
                let is_nv12 = frame.layout == YuvChromaLayout::Nv12;
                {
                    let [py, pu, pv] = frame.plane_views();
                    let (cw, ch) = frame.layout.chroma_dims(fw, fh);

                    Self::upload_plane_strided(
                        &self.device,
                        &self.context,
                        &mut self.tex_y,
                        fw as u32,
                        fh as u32,
                        DXGI_FORMAT_R8_UNORM,
                        py.row_bytes,
                        py.ptr,
                        py.stride,
                    )?;
                    if is_nv12 {
                        Self::upload_plane_strided(
                            &self.device,
                            &self.context,
                            &mut self.tex_u,
                            cw as u32,
                            ch as u32,
                            DXGI_FORMAT_R8G8_UNORM,
                            pu.row_bytes,
                            pu.ptr,
                            pu.stride,
                        )?;
                    } else {
                        Self::upload_plane_strided(
                            &self.device,
                            &self.context,
                            &mut self.tex_u,
                            cw as u32,
                            ch as u32,
                            DXGI_FORMAT_R8_UNORM,
                            pu.row_bytes,
                            pu.ptr,
                            pu.stride,
                        )?;
                        Self::upload_plane_strided(
                            &self.device,
                            &self.context,
                            &mut self.tex_v,
                            cw as u32,
                            ch as u32,
                            DXGI_FORMAT_R8_UNORM,
                            pv.row_bytes,
                            pv.ptr,
                            pv.stride,
                        )?;
                    }
                }
                // Drop Arc<YuvVideoFrame> BEFORE Draw/Present so AVFrame / buffer returns immediately!
                drop(frame);

                let consts = douwan_yuv_shader_constants(cfg.color_space, full_range, is_nv12);
                let srvs = [
                    self.tex_y.srv.clone(),
                    self.tex_u.srv.clone(),
                    if is_nv12 {
                        None
                    } else {
                        self.tex_v.srv.clone()
                    },
                ];
                // Keep full 5-tap Catmull-Rom sharpness on luma while sampling chroma linearly:
                // cuts 4:4:4 texture taps from 15 -> 7 per pixel with zero DXBC recompile!
                self.draw_quad(fw, fh, cfg, true, consts, false, srvs, false)?;
            }
            // Release `ctx_lock` BEFORE blocking VSync Present(1) so egui UI repaints never stall video flips.
            self.present_frame(cfg)
        }

        pub fn render_rgba(&mut self, frame: &VideoFrame, cfg: &StageConfig) -> Result<()> {
            let rgba = frame.rgba_bytes();
            let expected = frame
                .width
                .saturating_mul(frame.height)
                .saturating_mul(4);
            if frame.width == 0
                || frame.height == 0
                || frame.width > 16384
                || frame.height > 16384
                || rgba.len() < expected
            {
                bail!(
                    "D3D11 render_rgba invalid frame {}x{} (bytes={})",
                    frame.width,
                    frame.height,
                    rgba.len()
                );
            }
            self.wait_frame_latency();
            let lock = Arc::clone(&self.ctx_lock);
            {
                let _ctx_guard = lock.lock();
                self.ensure_backbuffer(cfg.w.clamp(1, 16384) as u32, cfg.h.clamp(1, 16384) as u32)?;
                Self::upload_plane_strided(
                    &self.device,
                    &self.context,
                    &mut self.tex_rgba,
                    frame.width as u32,
                    frame.height as u32,
                    DXGI_FORMAT_R8G8B8A8_UNORM,
                    frame.width * 4,
                    rgba.as_ptr(),
                    (frame.width * 4) as isize,
                )?;
                let srvs = [self.tex_rgba.srv.clone(), None, None];
                self.draw_quad(
                    frame.width,
                    frame.height,
                    cfg,
                    false,
                    [[0.0; 4]; 4],
                    false,
                    srvs,
                    false,
                )?;
            }
            self.present_frame(cfg)
        }

        #[cfg(test)]
        pub fn render_yuv_and_read_pixel(
            &mut self,
            frame: &YuvVideoFrame,
            cfg: &StageConfig,
            px_x: u32,
            px_y: u32,
        ) -> Result<[u8; 3]> {
            use windows::Win32::Graphics::Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_USAGE_STAGING,
            };

            self.wait_frame_latency();
            let lock = Arc::clone(&self.ctx_lock);
            let _ctx_guard = lock.lock();
            self.ensure_backbuffer(cfg.w.max(1) as u32, cfg.h.max(1) as u32)?;
            let fw = frame.width;
            let fh = frame.height;
            let is_nv12 = frame.layout == YuvChromaLayout::Nv12;
            let is_i444 = frame.layout == YuvChromaLayout::I444;
            let [py, pu, pv] = frame.plane_views();
            let (cw, ch) = frame.layout.chroma_dims(fw, fh);

            Self::upload_plane_strided(
                &self.device,
                &self.context,
                &mut self.tex_y,
                fw as u32,
                fh as u32,
                DXGI_FORMAT_R8_UNORM,
                py.row_bytes,
                py.ptr,
                py.stride,
            )?;
            if is_nv12 {
                Self::upload_plane_strided(
                    &self.device,
                    &self.context,
                    &mut self.tex_u,
                    cw as u32,
                    ch as u32,
                    DXGI_FORMAT_R8G8_UNORM,
                    pu.row_bytes,
                    pu.ptr,
                    pu.stride,
                )?;
            } else {
                Self::upload_plane_strided(
                    &self.device,
                    &self.context,
                    &mut self.tex_u,
                    cw as u32,
                    ch as u32,
                    DXGI_FORMAT_R8_UNORM,
                    pu.row_bytes,
                    pu.ptr,
                    pu.stride,
                )?;
                Self::upload_plane_strided(
                    &self.device,
                    &self.context,
                    &mut self.tex_v,
                    cw as u32,
                    ch as u32,
                    DXGI_FORMAT_R8_UNORM,
                    pv.row_bytes,
                    pv.ptr,
                    pv.stride,
                )?;
            }

            let consts = douwan_yuv_shader_constants(cfg.color_space, frame.full_range, is_nv12);
            let srvs = [
                self.tex_y.srv.clone(),
                self.tex_u.srv.clone(),
                if is_nv12 {
                    None
                } else {
                    self.tex_v.srv.clone()
                },
            ];
            self.draw_quad(fw, fh, cfg, true, consts, is_i444, srvs, false)?;

            let rgb = unsafe {
                let back_buf: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: self.bb_w,
                    Height: self.bb_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut st_opt: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&st_desc, None, Some(&mut st_opt))?;
                let staging = st_opt.ok_or_else(|| anyhow!("staging texture null"))?;
                self.context.CopyResource(&staging, &back_buf);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let off = (px_y as usize) * (mapped.RowPitch as usize) + (px_x as usize) * 4;
                let base = mapped.pData.cast::<u8>();
                let b = *base.add(off);
                let g = *base.add(off + 1);
                let r = *base.add(off + 2);
                self.context.Unmap(&staging, 0);
                let hr = if cfg.vsync_mode == VSyncMode::Off && self.allow_tearing {
                    let r = self.swap_chain.Present(0, DXGI_PRESENT_ALLOW_TEARING);
                    if r.is_err() {
                        self.swap_chain.Present(0, DXGI_PRESENT(0))
                    } else {
                        r
                    }
                } else if cfg.vsync_mode == VSyncMode::Off {
                    self.swap_chain.Present(0, DXGI_PRESENT(0))
                } else {
                    self.swap_chain.Present(1, DXGI_PRESENT(0))
                };
                if hr.is_err() {
                    bail!("D3D11 test Present failed: 0x{:08X}", hr.0 as u32);
                }
                [r, g, b]
            };
            Ok(rgb)
        }
    }

    impl Drop for D3d11Renderer {
        fn drop(&mut self) {
            {
                let _ctx_guard = self.ctx_lock.lock();
                unsafe {
                    self.context.OMSetRenderTargets(None, None);
                    self.context.Flush();
                }
            }
            if let Some(h) = self.waitable_obj.take() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

#[cfg(windows)]
pub mod d3d9_backend {
    use super::*;

    const D3D_SDK_VERSION: u32 = 32;
    const D3DADAPTER_DEFAULT: u32 = 0;
    const D3DDEVTYPE_HAL: u32 = 1;
    const D3DCREATE_FPU_PRESERVE: u32 = 0x0000_0002;
    const D3DCREATE_MULTITHREADED: u32 = 0x0000_0004;
    const D3DCREATE_SOFTWARE_VERTEXPROCESSING: u32 = 0x0000_0020;
    const D3DCREATE_HARDWARE_VERTEXPROCESSING: u32 = 0x0000_0040;

    const D3DFMT_A8R8G8B8: u32 = 21;
    const D3DFMT_X8R8G8B8: u32 = 22;
    const D3DFMT_L8: u32 = 50;
    const D3DFMT_A8L8: u32 = 51;

    const D3DSWAPEFFECT_DISCARD: u32 = 1;
    const D3DPOOL_DEFAULT: u32 = 0;
    #[cfg(test)]
    const D3DPOOL_SYSTEMMEM: u32 = 2;
    const D3DUSAGE_DYNAMIC: u32 = 0x0000_0200;
    const D3DLOCK_DISCARD: u32 = 0x0000_2000;
    #[cfg(test)]
    const D3DLOCK_READONLY: u32 = 0x0000_0010;

    // Exact DouWan D3DPRESENTFLAGs (`0x10` VIDEO | `0x80` BT.601 / `0x100` BT.709)
    const D3DPRESENTFLAG_VIDEO: u32 = 0x0000_0010;
    const D3DPRESENTFLAG_YUV_BT601: u32 = 0x0000_0080;
    const D3DPRESENTFLAG_YUV_BT709: u32 = 0x0000_0100;
    const D3DPRESENT_INTERVAL_ONE: u32 = 1;
    const D3DPRESENT_INTERVAL_IMMEDIATE: u32 = 0x8000_0000;

    const D3DCLEAR_TARGET: u32 = 1;
    const D3DPT_TRIANGLESTRIP: u32 = 5;
    const D3DFVF_XYZRHW_TEX1: u32 = 0x004 | 0x100;

    const D3DRS_ZENABLE: u32 = 7;
    const D3DRS_CULLMODE: u32 = 22;
    const D3DRS_ALPHABLENDENABLE: u32 = 27;
    const D3DRS_LIGHTING: u32 = 137;
    const D3DRS_SRGBWRITEENABLE: u32 = 194;

    const D3DSAMP_ADDRESSU: u32 = 1;
    const D3DSAMP_ADDRESSV: u32 = 2;
    const D3DSAMP_MAGFILTER: u32 = 5;
    const D3DSAMP_MINFILTER: u32 = 6;
    const D3DTADDRESS_CLAMP: u32 = 3;
    const D3DTEXF_POINT: u32 = 1;
    const D3DTEXF_LINEAR: u32 = 2;

    const HLSL_YUV_PS: &[u8] = b"
sampler2D texY : register(s0);
sampler2D texU : register(s1);
sampler2D texV : register(s2);
float4 cOffset : register(c0);
float4 cR      : register(c1);
float4 cG      : register(c2);
float4 cB      : register(c3);
float4 main(float2 uv : TEXCOORD0) : COLOR0 {
    float y = tex2D(texY, uv).r;
    float4 us = tex2D(texU, uv);
    float u = us.r;
    float v = (cOffset.w > 0.5) ? us.a : tex2D(texV, uv).r;
    float3 yuv = float3(y, u, v) + cOffset.xyz;
    float3 rgb = float3(dot(yuv, cR.xyz), dot(yuv, cG.xyz), dot(yuv, cB.xyz));
    return float4(saturate(rgb), 1.0);
}
";

    const HLSL_RGBA_PS: &[u8] = b"
sampler2D texRgba : register(s0);
float4 main(float2 uv : TEXCOORD0) : COLOR0 {
    float4 c = tex2D(texRgba, uv);
    return float4(c.b, c.g, c.r, 1.0);
}
";

    #[repr(C)]
    struct D3dPresentParameters {
        back_buffer_width: u32,
        back_buffer_height: u32,
        back_buffer_format: u32,
        back_buffer_count: u32,
        multi_sample_type: u32,
        multi_sample_quality: u32,
        swap_effect: u32,
        h_device_window: isize,
        windowed: i32,
        enable_auto_depth_stencil: i32,
        auto_depth_stencil_format: u32,
        flags: u32,
        full_screen_refresh_rate_in_hz: u32,
        presentation_interval: u32,
    }

    #[repr(C)]
    struct D3dViewport9 {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        min_z: f32,
        max_z: f32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct D3dLockedRect {
        pitch: c_int,
        p_bits: *mut u8,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct StageVertex {
        x: f32,
        y: f32,
        z: f32,
        rhw: f32,
        u: f32,
        v: f32,
    }

    type FnDirect3DCreate9Ex = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;
    type FnD3DCompile = unsafe extern "system" fn(
        *const c_void,
        usize,
        *const u8,
        *const c_void,
        *const c_void,
        *const u8,
        *const u8,
        u32,
        u32,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> i32;

    #[inline]
    unsafe fn vtable_slot(obj: *mut c_void, slot: usize) -> *const c_void {
        let vtbl = unsafe { *(obj as *const *const *const c_void) };
        unsafe { *vtbl.add(slot) }
    }

    #[inline]
    unsafe fn com_release(obj: &mut *mut c_void) {
        if !obj.is_null() {
            type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
            let f: FnRelease = unsafe { std::mem::transmute(vtable_slot(*obj, 2)) };
            unsafe {
                let _ = f(*obj);
            }
            *obj = ptr::null_mut();
        }
    }

    struct DynamicTex {
        ptr: *mut c_void,
        w: u32,
        h: u32,
        fmt: u32,
    }

    impl Default for DynamicTex {
        fn default() -> Self {
            Self {
                ptr: ptr::null_mut(),
                w: 0,
                h: 0,
                fmt: 0,
            }
        }
    }

    impl DynamicTex {
        fn release(&mut self) {
            unsafe {
                com_release(&mut self.ptr);
            }
            self.w = 0;
            self.h = 0;
            self.fmt = 0;
        }
    }

    pub struct D3d9Renderer {
        _d3d9_lib: libloading::Library,
        _d3dc_lib: libloading::Library,
        d3d9: *mut c_void,
        dev: *mut c_void,
        ps_yuv: *mut c_void,
        ps_rgba: *mut c_void,
        hwnd: isize,
        bb_w: u32,
        bb_h: u32,
        bb_cs: VideoColorSpace,
        bb_vsync: bool,
        tex_y: DynamicTex,
        tex_u: DynamicTex,
        tex_v: DynamicTex,
        tex_rgba: DynamicTex,
    }

    impl D3d9Renderer {
        fn make_present_params(
            hwnd: isize,
            w: u32,
            h: u32,
            cs: VideoColorSpace,
            vsync_on: bool,
        ) -> D3dPresentParameters {
            let cs_flag = match cs {
                VideoColorSpace::Bt601 => D3DPRESENTFLAG_YUV_BT601,
                VideoColorSpace::Bt709 => D3DPRESENTFLAG_YUV_BT709,
            };
            D3dPresentParameters {
                back_buffer_width: w.max(1),
                back_buffer_height: h.max(1),
                back_buffer_format: D3DFMT_X8R8G8B8,
                back_buffer_count: 1,
                multi_sample_type: 0,
                multi_sample_quality: 0,
                swap_effect: D3DSWAPEFFECT_DISCARD,
                h_device_window: hwnd,
                windowed: 1,
                enable_auto_depth_stencil: 0,
                auto_depth_stencil_format: 0,
                flags: D3DPRESENTFLAG_VIDEO | cs_flag,
                full_screen_refresh_rate_in_hz: 0,
                presentation_interval: if vsync_on {
                    D3DPRESENT_INTERVAL_ONE
                } else {
                    D3DPRESENT_INTERVAL_IMMEDIATE
                },
            }
        }

        pub fn new(hwnd: isize, w: u32, h: u32, cs: VideoColorSpace) -> Result<Self> {
            unsafe {
                let d3d9_lib = libloading::Library::new("d3d9.dll")
                    .map_err(|e| anyhow!("load d3d9.dll failed: {e}"))?;
                let d3dc_lib = libloading::Library::new("d3dcompiler_47.dll")
                    .map_err(|e| anyhow!("load d3dcompiler_47.dll failed: {e}"))?;

                let create9ex: FnDirect3DCreate9Ex = *d3d9_lib
                    .get(b"Direct3DCreate9Ex\0")
                    .map_err(|e| anyhow!("Direct3DCreate9Ex missing: {e}"))?;
                let d3d_compile: FnD3DCompile = *d3dc_lib
                    .get(b"D3DCompile\0")
                    .map_err(|e| anyhow!("D3DCompile missing: {e}"))?;

                let mut d3d9: *mut c_void = ptr::null_mut();
                let hr = create9ex(D3D_SDK_VERSION, &mut d3d9);
                if hr < 0 || d3d9.is_null() {
                    bail!("Direct3DCreate9Ex failed: 0x{:08X}", hr as u32);
                }

                type FnCreateDeviceEx = unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    u32,
                    isize,
                    u32,
                    *mut D3dPresentParameters,
                    *mut c_void,
                    *mut *mut c_void,
                ) -> i32;
                let create_dev: FnCreateDeviceEx = std::mem::transmute(vtable_slot(d3d9, 20));

                let mut pp = Self::make_present_params(hwnd, w, h, cs, true);
                let mut dev: *mut c_void = ptr::null_mut();
                let mut hr_dev = create_dev(
                    d3d9,
                    D3DADAPTER_DEFAULT,
                    D3DDEVTYPE_HAL,
                    hwnd,
                    D3DCREATE_HARDWARE_VERTEXPROCESSING
                        | D3DCREATE_MULTITHREADED
                        | D3DCREATE_FPU_PRESERVE,
                    &mut pp,
                    ptr::null_mut(),
                    &mut dev,
                );
                if hr_dev < 0 || dev.is_null() {
                    pp = Self::make_present_params(hwnd, w, h, cs, true);
                    hr_dev = create_dev(
                        d3d9,
                        D3DADAPTER_DEFAULT,
                        D3DDEVTYPE_HAL,
                        hwnd,
                        D3DCREATE_SOFTWARE_VERTEXPROCESSING
                            | D3DCREATE_MULTITHREADED
                            | D3DCREATE_FPU_PRESERVE,
                        &mut pp,
                        ptr::null_mut(),
                        &mut dev,
                    );
                }
                if hr_dev < 0 || dev.is_null() {
                    com_release(&mut d3d9);
                    bail!("CreateDeviceEx failed: 0x{:08X}", hr_dev as u32);
                }

                let ps_yuv = match Self::compile_ps(dev, d3d_compile, HLSL_YUV_PS) {
                    Ok(p) => p,
                    Err(e) => {
                        com_release(&mut dev);
                        com_release(&mut d3d9);
                        return Err(e);
                    }
                };
                let ps_rgba = match Self::compile_ps(dev, d3d_compile, HLSL_RGBA_PS) {
                    Ok(p) => p,
                    Err(e) => {
                        let mut psy = ps_yuv;
                        com_release(&mut psy);
                        com_release(&mut dev);
                        com_release(&mut d3d9);
                        return Err(e);
                    }
                };

                let mut renderer = Self {
                    _d3d9_lib: d3d9_lib,
                    _d3dc_lib: d3dc_lib,
                    d3d9,
                    dev,
                    ps_yuv,
                    ps_rgba,
                    hwnd,
                    bb_w: w.max(1),
                    bb_h: h.max(1),
                    bb_cs: cs,
                    bb_vsync: true,
                    tex_y: DynamicTex::default(),
                    tex_u: DynamicTex::default(),
                    tex_v: DynamicTex::default(),
                    tex_rgba: DynamicTex::default(),
                };
                renderer.apply_fixed_render_states();
                Ok(renderer)
            }
        }

        unsafe fn compile_ps(
            dev: *mut c_void,
            d3d_compile: FnD3DCompile,
            hlsl: &[u8],
        ) -> Result<*mut c_void> {
            let mut blob: *mut c_void = ptr::null_mut();
            let mut err_blob: *mut c_void = ptr::null_mut();
            let mut hr = unsafe {
                d3d_compile(
                    hlsl.as_ptr().cast(),
                    hlsl.len(),
                    c"screenx_ps".as_ptr().cast(),
                    ptr::null(),
                    ptr::null(),
                    c"main".as_ptr().cast(),
                    c"ps_3_0".as_ptr().cast(),
                    0,
                    0,
                    &mut blob,
                    &mut err_blob,
                )
            };
            unsafe {
                com_release(&mut err_blob);
            }
            if hr < 0 || blob.is_null() {
                hr = unsafe {
                    d3d_compile(
                        hlsl.as_ptr().cast(),
                        hlsl.len(),
                        c"screenx_ps".as_ptr().cast(),
                        ptr::null(),
                        ptr::null(),
                        c"main".as_ptr().cast(),
                        c"ps_2_0".as_ptr().cast(),
                        0,
                        0,
                        &mut blob,
                        &mut err_blob,
                    )
                };
                unsafe {
                    com_release(&mut err_blob);
                }
            }
            if hr < 0 || blob.is_null() {
                bail!("D3DCompile ps_3_0/ps_2_0 failed: 0x{:08X}", hr as u32);
            }

            type FnGetBufferPtr = unsafe extern "system" fn(*mut c_void) -> *const c_void;
            type FnCreatePs =
                unsafe extern "system" fn(*mut c_void, *const c_void, *mut *mut c_void) -> i32;
            let get_ptr: FnGetBufferPtr = unsafe { std::mem::transmute(vtable_slot(blob, 3)) };
            let create_ps: FnCreatePs = unsafe { std::mem::transmute(vtable_slot(dev, 106)) };

            let code_ptr = unsafe { get_ptr(blob) };
            let mut ps: *mut c_void = ptr::null_mut();
            let hr_ps = unsafe { create_ps(dev, code_ptr, &mut ps) };
            unsafe {
                com_release(&mut blob);
            }
            if hr_ps < 0 || ps.is_null() {
                bail!("CreatePixelShader failed: 0x{:08X}", hr_ps as u32);
            }
            Ok(ps)
        }

        fn apply_fixed_render_states(&mut self) {
            type FnSetRs = unsafe extern "system" fn(*mut c_void, u32, u32) -> i32;
            type FnSetGpuPrio = unsafe extern "system" fn(*mut c_void, i32) -> i32;
            type FnSetMaxLat = unsafe extern "system" fn(*mut c_void, u32) -> i32;
            unsafe {
                let set_rs: FnSetRs = std::mem::transmute(vtable_slot(self.dev, 57));
                let set_gpu_prio: FnSetGpuPrio = std::mem::transmute(vtable_slot(self.dev, 123));
                let set_max_lat: FnSetMaxLat = std::mem::transmute(vtable_slot(self.dev, 126));
                let _ = set_rs(self.dev, D3DRS_ZENABLE, 0);
                let _ = set_rs(self.dev, D3DRS_CULLMODE, 1);
                let _ = set_rs(self.dev, D3DRS_LIGHTING, 0);
                let _ = set_rs(self.dev, D3DRS_ALPHABLENDENABLE, 0);
                let _ = set_rs(self.dev, D3DRS_SRGBWRITEENABLE, 0);
                let _ = set_max_lat(self.dev, 1);
                let _ = set_gpu_prio(self.dev, 7);
            }
        }

        fn release_dynamic_textures(&mut self) {
            self.tex_y.release();
            self.tex_u.release();
            self.tex_v.release();
            self.tex_rgba.release();
        }

        fn ensure_backbuffer(
            &mut self,
            w: u32,
            h: u32,
            cs: VideoColorSpace,
            vsync_on: bool,
        ) -> Result<()> {
            let tw = w.max(1);
            let th = h.max(1);
            if self.bb_w == tw && self.bb_h == th && self.bb_cs == cs && self.bb_vsync == vsync_on {
                return Ok(());
            }
            self.reset_device(tw, th, cs, vsync_on)
        }

        fn reset_device(
            &mut self,
            w: u32,
            h: u32,
            cs: VideoColorSpace,
            vsync_on: bool,
        ) -> Result<()> {
            self.release_dynamic_textures();
            type FnResetEx = unsafe extern "system" fn(
                *mut c_void,
                *mut D3dPresentParameters,
                *mut c_void,
            ) -> i32;
            unsafe {
                let reset_ex: FnResetEx = std::mem::transmute(vtable_slot(self.dev, 132));
                let mut pp = Self::make_present_params(self.hwnd, w, h, cs, vsync_on);
                let hr = reset_ex(self.dev, &mut pp, ptr::null_mut());
                if hr < 0 {
                    bail!("IDirect3DDevice9Ex::ResetEx failed: 0x{:08X}", hr as u32);
                }
            }
            self.bb_w = w.max(1);
            self.bb_h = h.max(1);
            self.bb_cs = cs;
            self.bb_vsync = vsync_on;
            self.apply_fixed_render_states();
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn upload_plane_strided(
            dev: *mut c_void,
            slot: &mut DynamicTex,
            w: u32,
            h: u32,
            fmt: u32,
            row_bytes: usize,
            src_ptr: *const u8,
            src_stride: isize,
        ) -> Result<()> {
            if w == 0 || h == 0 || w > 16384 || h > 16384 || row_bytes == 0 {
                bail!("D3D9 upload_plane_strided invalid dims {w}x{h} (row_bytes={row_bytes})");
            }
            if src_ptr.is_null() || src_stride.unsigned_abs() < row_bytes {
                bail!(
                    "D3D9 upload_plane_strided invalid source (null={}, stride={}, row_bytes={})",
                    src_ptr.is_null(),
                    src_stride,
                    row_bytes
                );
            }
            if slot.ptr.is_null() || slot.w != w || slot.h != h || slot.fmt != fmt {
                slot.release();
                type FnCreateTex = unsafe extern "system" fn(
                    *mut c_void,
                    u32,
                    u32,
                    u32,
                    u32,
                    u32,
                    u32,
                    *mut *mut c_void,
                    *mut c_void,
                ) -> i32;
                let mut tex: *mut c_void = ptr::null_mut();
                let hr = unsafe {
                    let create_tex: FnCreateTex = std::mem::transmute(vtable_slot(dev, 23));
                    create_tex(
                        dev,
                        w,
                        h,
                        1,
                        D3DUSAGE_DYNAMIC,
                        fmt,
                        D3DPOOL_DEFAULT,
                        &mut tex,
                        ptr::null_mut(),
                    )
                };
                if hr < 0 || tex.is_null() {
                    bail!(
                        "CreateTexture({w}x{h}, fmt={fmt}) failed: 0x{:08X}",
                        hr as u32
                    );
                }
                slot.ptr = tex;
                slot.w = w;
                slot.h = h;
                slot.fmt = fmt;
            }

            type FnLockRect = unsafe extern "system" fn(
                *mut c_void,
                u32,
                *mut D3dLockedRect,
                *const c_void,
                u32,
            ) -> i32;
            type FnUnlockRect = unsafe extern "system" fn(*mut c_void, u32) -> i32;

            unsafe {
                let lock_rect: FnLockRect = std::mem::transmute(vtable_slot(slot.ptr, 19));
                let unlock_rect: FnUnlockRect = std::mem::transmute(vtable_slot(slot.ptr, 20));
                let mut lr = D3dLockedRect::default();
                let hr = lock_rect(slot.ptr, 0, &mut lr, ptr::null(), D3DLOCK_DISCARD);
                if hr < 0 || lr.p_bits.is_null() || lr.pitch <= 0 {
                    bail!("IDirect3DTexture9::LockRect failed: 0x{:08X}", hr as u32);
                }

                let dst_pitch = lr.pitch as usize;
                let rows = h as usize;
                if dst_pitch < row_bytes {
                    let _ = unlock_rect(slot.ptr, 0);
                    bail!("IDirect3DTexture9::LockRect pitch ({dst_pitch}) < row_bytes ({row_bytes})");
                }
                if src_stride > 0 && src_stride as usize == dst_pitch {
                    let copy_bytes = if dst_pitch == row_bytes {
                        dst_pitch * rows
                    } else {
                        (rows - 1) * dst_pitch + row_bytes
                    };
                    ptr::copy_nonoverlapping(src_ptr, lr.p_bits, copy_bytes);
                } else {
                    for r in 0..rows {
                        ptr::copy_nonoverlapping(
                            src_ptr.offset((r as isize) * src_stride),
                            lr.p_bits.add(r * dst_pitch),
                            row_bytes,
                        );
                    }
                }
                let _ = unlock_rect(slot.ptr, 0);
            }
            Ok(())
        }

        fn draw_quad_and_present(
            &mut self,
            src_w: usize,
            src_h: usize,
            cfg: &StageConfig,
            shader: *mut c_void,
            consts: Option<&[[f32; 4]; 4]>,
            stages: &[*mut c_void],
        ) -> Result<()> {
            let vp_w = self.bb_w;
            let vp_h = self.bb_h;
            let (x0, y0, x1, y1) =
                compute_aspect_fit_rect(src_w, src_h, cfg.rotation, vp_w, vp_h);
            let [uv_tl, uv_tr, uv_br, uv_bl] = rotated_uvs(cfg.rotation);

            // D3D9 half-pixel texel center alignment (-0.5f on screen-space XYZRHW)
            let verts = [
                StageVertex {
                    x: x0 - 0.5,
                    y: y0 - 0.5,
                    z: 0.0,
                    rhw: 1.0,
                    u: uv_tl[0],
                    v: uv_tl[1],
                },
                StageVertex {
                    x: x1 - 0.5,
                    y: y0 - 0.5,
                    z: 0.0,
                    rhw: 1.0,
                    u: uv_tr[0],
                    v: uv_tr[1],
                },
                StageVertex {
                    x: x0 - 0.5,
                    y: y1 - 0.5,
                    z: 0.0,
                    rhw: 1.0,
                    u: uv_bl[0],
                    v: uv_bl[1],
                },
                StageVertex {
                    x: x1 - 0.5,
                    y: y1 - 0.5,
                    z: 0.0,
                    rhw: 1.0,
                    u: uv_br[0],
                    v: uv_br[1],
                },
            ];

            let filter = if cfg.anti_aliasing {
                D3DTEXF_LINEAR
            } else {
                D3DTEXF_POINT
            };

            type FnSetVp = unsafe extern "system" fn(*mut c_void, *const D3dViewport9) -> i32;
            type FnClear =
                unsafe extern "system" fn(*mut c_void, u32, *const c_void, u32, u32, f32, u32) -> i32;
            type FnBeginEnd = unsafe extern "system" fn(*mut c_void) -> i32;
            type FnSetPs = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
            type FnSetPsConst =
                unsafe extern "system" fn(*mut c_void, u32, *const f32, u32) -> i32;
            type FnSetTex = unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32;
            type FnSetSamp = unsafe extern "system" fn(*mut c_void, u32, u32, u32) -> i32;
            type FnSetFvf = unsafe extern "system" fn(*mut c_void, u32) -> i32;
            type FnDrawUp =
                unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void, u32) -> i32;
            type FnPresentEx = unsafe extern "system" fn(
                *mut c_void,
                *const c_void,
                *const c_void,
                isize,
                *const c_void,
                u32,
            ) -> i32;

            unsafe {
                let set_vp: FnSetVp = std::mem::transmute(vtable_slot(self.dev, 47));
                let clear: FnClear = std::mem::transmute(vtable_slot(self.dev, 43));
                let begin_scene: FnBeginEnd = std::mem::transmute(vtable_slot(self.dev, 41));
                let end_scene: FnBeginEnd = std::mem::transmute(vtable_slot(self.dev, 42));
                let set_ps: FnSetPs = std::mem::transmute(vtable_slot(self.dev, 107));
                let set_ps_const: FnSetPsConst = std::mem::transmute(vtable_slot(self.dev, 109));
                let set_tex: FnSetTex = std::mem::transmute(vtable_slot(self.dev, 65));
                let set_samp: FnSetSamp = std::mem::transmute(vtable_slot(self.dev, 69));
                let set_fvf: FnSetFvf = std::mem::transmute(vtable_slot(self.dev, 89));
                let draw_up: FnDrawUp = std::mem::transmute(vtable_slot(self.dev, 83));
                let present_ex: FnPresentEx = std::mem::transmute(vtable_slot(self.dev, 121));

                let vp = D3dViewport9 {
                    x: 0,
                    y: 0,
                    width: vp_w,
                    height: vp_h,
                    min_z: 0.0,
                    max_z: 1.0,
                };
                let _ = set_vp(self.dev, &vp);
                let _ = clear(self.dev, 0, ptr::null(), D3DCLEAR_TARGET, 0xFF05_070A, 1.0, 0);

                if begin_scene(self.dev) >= 0 {
                    let _ = set_ps(self.dev, shader);
                    if let Some(c) = consts {
                        let _ = set_ps_const(self.dev, 0, c.as_ptr().cast(), 4);
                    }
                    for (idx, &tex) in stages.iter().enumerate() {
                        let s = idx as u32;
                        let _ = set_tex(self.dev, s, tex);
                        let _ = set_samp(self.dev, s, D3DSAMP_ADDRESSU, D3DTADDRESS_CLAMP);
                        let _ = set_samp(self.dev, s, D3DSAMP_ADDRESSV, D3DTADDRESS_CLAMP);
                        let _ = set_samp(self.dev, s, D3DSAMP_MAGFILTER, filter);
                        let _ = set_samp(self.dev, s, D3DSAMP_MINFILTER, filter);
                    }
                    let _ = set_fvf(self.dev, D3DFVF_XYZRHW_TEX1);
                    let _ = draw_up(
                        self.dev,
                        D3DPT_TRIANGLESTRIP,
                        2,
                        verts.as_ptr().cast(),
                        std::mem::size_of::<StageVertex>() as u32,
                    );
                    let _ = end_scene(self.dev);
                }

                let hr = present_ex(self.dev, ptr::null(), ptr::null(), 0, ptr::null(), 0);
                if hr < 0 {
                    let _ = self.reset_device(
                        vp_w,
                        vp_h,
                        cfg.color_space,
                        cfg.vsync_mode != VSyncMode::Off,
                    );
                    bail!("PresentEx returned 0x{:08X} (device reset)", hr as u32);
                }
            }
            Ok(())
        }

        pub fn render_yuv_arc(
            &mut self,
            frame: Arc<YuvVideoFrame>,
            cfg: &StageConfig,
        ) -> Result<()> {
            if frame.width == 0
                || frame.height == 0
                || frame.width > 16384
                || frame.height > 16384
                || !frame.has_valid_storage()
            {
                bail!(
                    "D3D9 render_yuv_arc invalid frame {}x{}",
                    frame.width,
                    frame.height
                );
            }
            self.ensure_backbuffer(
                cfg.w.clamp(1, 16384) as u32,
                cfg.h.clamp(1, 16384) as u32,
                cfg.color_space,
                cfg.vsync_mode != VSyncMode::Off,
            )?;
            let fw = frame.width;
            let fh = frame.height;
            let full_range = frame.full_range;
            let is_nv12 = frame.layout == YuvChromaLayout::Nv12;
            {
                let [py, pu, pv] = frame.plane_views();
                let (cw, ch) = frame.layout.chroma_dims(fw, fh);

                Self::upload_plane_strided(
                    self.dev,
                    &mut self.tex_y,
                    fw as u32,
                    fh as u32,
                    D3DFMT_L8,
                    py.row_bytes,
                    py.ptr,
                    py.stride,
                )?;

                if is_nv12 {
                    Self::upload_plane_strided(
                        self.dev,
                        &mut self.tex_u,
                        cw as u32,
                        ch as u32,
                        D3DFMT_A8L8,
                        pu.row_bytes,
                        pu.ptr,
                        pu.stride,
                    )?;
                } else {
                    Self::upload_plane_strided(
                        self.dev,
                        &mut self.tex_u,
                        cw as u32,
                        ch as u32,
                        D3DFMT_L8,
                        pu.row_bytes,
                        pu.ptr,
                        pu.stride,
                    )?;
                    Self::upload_plane_strided(
                        self.dev,
                        &mut self.tex_v,
                        cw as u32,
                        ch as u32,
                        D3DFMT_L8,
                        pv.row_bytes,
                        pv.ptr,
                        pv.stride,
                    )?;
                }
            }
            // Drop Arc<YuvVideoFrame> BEFORE blocking on VSync inside PresentEx so AVFrame / buffer returns immediately!
            drop(frame);

            let consts = douwan_yuv_shader_constants(cfg.color_space, full_range, is_nv12);
            let stages = [
                self.tex_y.ptr,
                self.tex_u.ptr,
                if is_nv12 {
                    self.tex_u.ptr
                } else {
                    self.tex_v.ptr
                },
            ];
            self.draw_quad_and_present(fw, fh, cfg, self.ps_yuv, Some(&consts), &stages)
        }

        #[cfg(test)]
        pub fn render_yuv(&mut self, frame: &YuvVideoFrame, cfg: &StageConfig) -> Result<()> {
            self.ensure_backbuffer(
                cfg.w.max(1) as u32,
                cfg.h.max(1) as u32,
                cfg.color_space,
                cfg.vsync_mode != VSyncMode::Off,
            )?;

            let [py, pu, pv] = frame.plane_views();
            let (cw, ch) = frame.layout.chroma_dims(frame.width, frame.height);
            let is_nv12 = frame.layout == YuvChromaLayout::Nv12;

            Self::upload_plane_strided(
                self.dev,
                &mut self.tex_y,
                frame.width as u32,
                frame.height as u32,
                D3DFMT_L8,
                py.row_bytes,
                py.ptr,
                py.stride,
            )?;

            if is_nv12 {
                Self::upload_plane_strided(
                    self.dev,
                    &mut self.tex_u,
                    cw as u32,
                    ch as u32,
                    D3DFMT_A8L8,
                    pu.row_bytes,
                    pu.ptr,
                    pu.stride,
                )?;
            } else {
                Self::upload_plane_strided(
                    self.dev,
                    &mut self.tex_u,
                    cw as u32,
                    ch as u32,
                    D3DFMT_L8,
                    pu.row_bytes,
                    pu.ptr,
                    pu.stride,
                )?;
                Self::upload_plane_strided(
                    self.dev,
                    &mut self.tex_v,
                    cw as u32,
                    ch as u32,
                    D3DFMT_L8,
                    pv.row_bytes,
                    pv.ptr,
                    pv.stride,
                )?;
            }

            let consts =
                douwan_yuv_shader_constants(cfg.color_space, frame.full_range, is_nv12);
            let stages = [
                self.tex_y.ptr,
                self.tex_u.ptr,
                if is_nv12 {
                    self.tex_u.ptr
                } else {
                    self.tex_v.ptr
                },
            ];
            self.draw_quad_and_present(
                frame.width,
                frame.height,
                cfg,
                self.ps_yuv,
                Some(&consts),
                &stages,
            )
        }

        pub fn render_rgba(&mut self, frame: &VideoFrame, cfg: &StageConfig) -> Result<()> {
            let rgba = frame.rgba_bytes();
            let expected = frame
                .width
                .saturating_mul(frame.height)
                .saturating_mul(4);
            if frame.width == 0
                || frame.height == 0
                || frame.width > 16384
                || frame.height > 16384
                || rgba.len() < expected
            {
                bail!(
                    "D3D9 render_rgba invalid frame {}x{} (bytes={})",
                    frame.width,
                    frame.height,
                    rgba.len()
                );
            }
            self.ensure_backbuffer(
                cfg.w.clamp(1, 16384) as u32,
                cfg.h.clamp(1, 16384) as u32,
                cfg.color_space,
                cfg.vsync_mode != VSyncMode::Off,
            )?;
            Self::upload_plane_strided(
                self.dev,
                &mut self.tex_rgba,
                frame.width as u32,
                frame.height as u32,
                D3DFMT_A8R8G8B8,
                frame.width * 4,
                rgba.as_ptr(),
                (frame.width * 4) as isize,
            )?;
            let stages = [self.tex_rgba.ptr];
            self.draw_quad_and_present(
                frame.width,
                frame.height,
                cfg,
                self.ps_rgba,
                None,
                &stages,
            )
        }

        /// Reads back the center `[R, G, B]` pixel from backbuffer #0 (for offscreen unit tests).
        #[cfg(test)]
        pub fn read_backbuffer_pixel(&self, x: u32, y: u32) -> Result<[u8; 3]> {
            type FnGetBackBuffer =
                unsafe extern "system" fn(*mut c_void, u32, u32, u32, *mut *mut c_void) -> i32;
            type FnCreateOffscreen = unsafe extern "system" fn(
                *mut c_void,
                u32,
                u32,
                u32,
                u32,
                *mut *mut c_void,
                *mut c_void,
            ) -> i32;
            type FnGetRtData =
                unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;
            type FnSurfLock = unsafe extern "system" fn(
                *mut c_void,
                *mut D3dLockedRect,
                *const c_void,
                u32,
            ) -> i32;
            type FnSurfUnlock = unsafe extern "system" fn(*mut c_void) -> i32;

            unsafe {
                let get_bb: FnGetBackBuffer = std::mem::transmute(vtable_slot(self.dev, 18));
                let create_off: FnCreateOffscreen = std::mem::transmute(vtable_slot(self.dev, 36));
                let get_rt_data: FnGetRtData = std::mem::transmute(vtable_slot(self.dev, 32));

                let mut bb: *mut c_void = ptr::null_mut();
                if get_bb(self.dev, 0, 0, 0, &mut bb) < 0 || bb.is_null() {
                    bail!("GetBackBuffer failed");
                }
                let mut sys: *mut c_void = ptr::null_mut();
                if create_off(
                    self.dev,
                    self.bb_w,
                    self.bb_h,
                    D3DFMT_X8R8G8B8,
                    D3DPOOL_SYSTEMMEM,
                    &mut sys,
                    ptr::null_mut(),
                ) < 0
                    || sys.is_null()
                {
                    com_release(&mut bb);
                    bail!("CreateOffscreenPlainSurface failed");
                }
                let hr = get_rt_data(self.dev, bb, sys);
                com_release(&mut bb);
                if hr < 0 {
                    com_release(&mut sys);
                    bail!("GetRenderTargetData failed: 0x{:08X}", hr as u32);
                }

                let lock_s: FnSurfLock = std::mem::transmute(vtable_slot(sys, 13));
                let unlock_s: FnSurfUnlock = std::mem::transmute(vtable_slot(sys, 14));
                let mut lr = D3dLockedRect::default();
                if lock_s(sys, &mut lr, ptr::null(), D3DLOCK_READONLY) < 0 || lr.p_bits.is_null() {
                    com_release(&mut sys);
                    bail!("Surface LockRect failed");
                }
                let off = (y as usize) * (lr.pitch as usize) + (x as usize) * 4;
                let b = *lr.p_bits.add(off);
                let g = *lr.p_bits.add(off + 1);
                let r = *lr.p_bits.add(off + 2);
                let _ = unlock_s(sys);
                com_release(&mut sys);
                Ok([r, g, b])
            }
        }
    }

    impl Drop for D3d9Renderer {
        fn drop(&mut self) {
            self.release_dynamic_textures();
            unsafe {
                com_release(&mut self.ps_yuv);
                com_release(&mut self.ps_rgba);
                com_release(&mut self.dev);
                com_release(&mut self.d3d9);
            }
        }
    }
}

#[cfg(windows)]
pub mod gl_backend {
    use super::*;

    const PFD_DOUBLEBUFFER: u32 = 0x0000_0001;
    const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
    const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;

    const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
    const GL_TRIANGLES: u32 = 0x0004;
    const GL_TRIANGLE_STRIP: u32 = 0x0005;
    const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
    #[cfg(test)]
    const GL_PACK_ALIGNMENT: u32 = 0x0D05;
    const GL_TEXTURE_2D: u32 = 0x0DE1;
    const GL_UNSIGNED_BYTE: u32 = 0x1401;
    const GL_FLOAT: u32 = 0x1406;
    const GL_RGBA: u32 = 0x1908;
    const GL_LUMINANCE: u32 = 0x1909;
    const GL_LUMINANCE_ALPHA: u32 = 0x190A;
    const GL_NEAREST: c_int = 0x2600;
    const GL_LINEAR: c_int = 0x2601;
    const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
    const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
    const GL_TEXTURE_WRAP_S: u32 = 0x2802;
    const GL_TEXTURE_WRAP_T: u32 = 0x2803;
    const GL_CLAMP_TO_EDGE: c_int = 0x812F;
    const GL_TEXTURE0: u32 = 0x84C0;
    const GL_ARRAY_BUFFER: u32 = 0x8892;
    const GL_DYNAMIC_DRAW: u32 = 0x88E8;
    const GL_FRAGMENT_SHADER: u32 = 0x8B30;
    const GL_VERTEX_SHADER: u32 = 0x8B31;
    const GL_COMPILE_STATUS: u32 = 0x8B81;
    const GL_LINK_STATUS: u32 = 0x8B82;

    const GLSL_VS: &[u8] = b"
attribute vec2 vertexIn;
attribute vec2 textureIn;
varying vec2 textureOut;
void main(void) {
    gl_Position = vec4(vertexIn, 0.0, 1.0);
    textureOut = textureIn;
}
";

    // DouWan v4.4.0.8's verbatim GLSL YUV -> RGB fragment shader (`DouWan.exe` @ `0xE0C240`)
    const DOUWAN_GLSL_YUV_FS: &[u8] = b"
uniform bool isFullRange;
uniform bool isNV12;
uniform bool isBT709;
varying vec2 textureOut;
uniform sampler2D textureY;
uniform sampler2D textureU;
uniform sampler2D textureV;
void main(void)
{
    vec3 offset;
    vec3 Rcoeff;
    vec3 Gcoeff;
    vec3 Bcoeff;
    vec3 yuv;
    vec3 rgb;
    if (isFullRange) {
        if (isBT709) {
            offset = vec3(0.0, -0.501960814, -0.501960814);
            Rcoeff = vec3(1.0,  0.0000,  1.5748);
            Gcoeff = vec3(1.0, -0.1873, -0.4681);
            Bcoeff = vec3(1.0,  1.8556,  0.0000);
        } else {
            offset = vec3(0.0, -0.501960814, -0.501960814);
            Rcoeff = vec3(1.0,  0.0000,  1.4020);
            Gcoeff = vec3(1.0, -0.3441, -0.7141);
            Bcoeff = vec3(1.0,  1.7720,  0.0000);
        }
    } else {
        if (isBT709) {
            offset = vec3(-0.0627451017, -0.501960814, -0.501960814);
            Rcoeff = vec3(1.1644,  0.0000,  1.7927);
            Gcoeff = vec3(1.1644, -0.2132, -0.5329);
            Bcoeff = vec3(1.1644,  2.1124,  0.0000);
        } else {
            offset = vec3(-0.0627451017, -0.501960814, -0.501960814);
            Rcoeff = vec3(1.1644,  0.0000,  1.5960);
            Gcoeff = vec3(1.1644, -0.3918, -0.8130);
            Bcoeff = vec3(1.1644,  2.0172,  0.0000);
        }
    }
    yuv.x = texture2D(textureY, textureOut).r;
    if (isNV12) {
        vec4 uv = texture2D(textureU, textureOut);
        yuv.y = uv.r;
        yuv.z = uv.a;
    } else {
        yuv.y = texture2D(textureU, textureOut).r;
        yuv.z = texture2D(textureV, textureOut).r;
    }
    yuv += offset;
    rgb.r = dot(yuv, Rcoeff);
    rgb.g = dot(yuv, Gcoeff);
    rgb.b = dot(yuv, Bcoeff);
    gl_FragColor = vec4(clamp(rgb, 0.0, 1.0), 1.0);
}
";

    const GLSL_RGBA_FS: &[u8] = b"
varying vec2 textureOut;
uniform sampler2D textureRgba;
void main(void) {
    gl_FragColor = vec4(texture2D(textureRgba, textureOut).rgb, 1.0);
}
";

    #[repr(C)]
    struct PixelFormatDescriptor {
        n_size: u16,
        n_version: u16,
        dw_flags: u32,
        i_pixel_type: u8,
        c_color_bits: u8,
        c_red_bits: u8,
        c_red_shift: u8,
        c_green_bits: u8,
        c_green_shift: u8,
        c_blue_bits: u8,
        c_blue_shift: u8,
        c_alpha_bits: u8,
        c_alpha_shift: u8,
        c_accum_bits: u8,
        c_accum_red_bits: u8,
        c_accum_green_bits: u8,
        c_accum_blue_bits: u8,
        c_accum_alpha_bits: u8,
        c_depth_bits: u8,
        c_stencil_bits: u8,
        c_aux_buffers: u8,
        i_layer_type: u8,
        b_reserved: u8,
        dw_layer_mask: u32,
        dw_visible_mask: u32,
        dw_damage_mask: u32,
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn ChoosePixelFormat(hdc: isize, ppfd: *const PixelFormatDescriptor) -> c_int;
        fn SetPixelFormat(hdc: isize, format: c_int, ppfd: *const PixelFormatDescriptor) -> i32;
        fn SwapBuffers(hdc: isize) -> i32;
    }

    type FnWglCreateContext = unsafe extern "system" fn(isize) -> isize;
    type FnWglDeleteContext = unsafe extern "system" fn(isize) -> i32;
    type FnWglMakeCurrent = unsafe extern "system" fn(isize, isize) -> i32;
    type FnWglGetProcAddress = unsafe extern "system" fn(*const c_char) -> *const c_void;
    type FnWglSwapIntervalEXT = unsafe extern "system" fn(c_int) -> i32;

    type FnGlViewport = unsafe extern "system" fn(c_int, c_int, c_int, c_int);
    type FnGlClearColor = unsafe extern "system" fn(f32, f32, f32, f32);
    type FnGlClear = unsafe extern "system" fn(u32);
    type FnGlGenTextures = unsafe extern "system" fn(c_int, *mut u32);
    type FnGlDeleteTextures = unsafe extern "system" fn(c_int, *const u32);
    type FnGlBindTexture = unsafe extern "system" fn(u32, u32);
    type FnGlTexParameteri = unsafe extern "system" fn(u32, u32, c_int);
    type FnGlPixelStorei = unsafe extern "system" fn(u32, c_int);
    type FnGlTexImage2D = unsafe extern "system" fn(
        u32,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        u32,
        u32,
        *const c_void,
    );
    type FnGlTexSubImage2D =
        unsafe extern "system" fn(u32, c_int, c_int, c_int, c_int, c_int, u32, u32, *const c_void);
    type FnGlDrawArrays = unsafe extern "system" fn(u32, c_int, c_int);
    #[cfg(test)]
    type FnGlReadPixels =
        unsafe extern "system" fn(c_int, c_int, c_int, c_int, u32, u32, *mut c_void);

    type FnGlActiveTexture = unsafe extern "system" fn(u32);
    type FnGlCreateShader = unsafe extern "system" fn(u32) -> u32;
    type FnGlDeleteShader = unsafe extern "system" fn(u32);
    type FnGlShaderSource =
        unsafe extern "system" fn(u32, c_int, *const *const c_char, *const c_int);
    type FnGlCompileShader = unsafe extern "system" fn(u32);
    type FnGlGetShaderiv = unsafe extern "system" fn(u32, u32, *mut c_int);
    type FnGlCreateProgram = unsafe extern "system" fn() -> u32;
    type FnGlDeleteProgram = unsafe extern "system" fn(u32);
    type FnGlAttachShader = unsafe extern "system" fn(u32, u32);
    type FnGlBindAttribLocation = unsafe extern "system" fn(u32, u32, *const c_char);
    type FnGlLinkProgram = unsafe extern "system" fn(u32);
    type FnGlGetProgramiv = unsafe extern "system" fn(u32, u32, *mut c_int);
    type FnGlUseProgram = unsafe extern "system" fn(u32);
    type FnGlGetUniformLocation = unsafe extern "system" fn(u32, *const c_char) -> c_int;
    type FnGlUniform1i = unsafe extern "system" fn(c_int, c_int);
    type FnGlGenBuffers = unsafe extern "system" fn(c_int, *mut u32);
    type FnGlDeleteBuffers = unsafe extern "system" fn(c_int, *const u32);
    type FnGlBindBuffer = unsafe extern "system" fn(u32, u32);
    type FnGlBufferData = unsafe extern "system" fn(u32, isize, *const c_void, u32);
    type FnGlEnableVertexAttribArray = unsafe extern "system" fn(u32);
    type FnGlVertexAttribPointer =
        unsafe extern "system" fn(u32, c_int, u32, u8, c_int, *const c_void);

    #[derive(Default)]
    struct GlPlaneTex {
        id: u32,
        w: usize,
        h: usize,
        fmt: u32,
    }

    pub struct OpenGlRenderer {
        _gl_lib: libloading::Library,
        hwnd: isize,
        hdc: isize,
        hglrc: isize,
        wgl_make_current: FnWglMakeCurrent,
        wgl_delete_context: FnWglDeleteContext,
        wgl_swap_interval: Option<FnWglSwapIntervalEXT>,
        last_vsync_on: bool,
        gl_viewport: FnGlViewport,
        gl_clear_color: FnGlClearColor,
        gl_clear: FnGlClear,
        gl_gen_textures: FnGlGenTextures,
        gl_delete_textures: FnGlDeleteTextures,
        gl_bind_texture: FnGlBindTexture,
        gl_tex_parameteri: FnGlTexParameteri,
        gl_pixel_storei: FnGlPixelStorei,
        gl_tex_image_2d: FnGlTexImage2D,
        gl_tex_sub_image_2d: FnGlTexSubImage2D,
        gl_draw_arrays: FnGlDrawArrays,
        #[cfg(test)]
        gl_read_pixels: FnGlReadPixels,
        gl_active_texture: FnGlActiveTexture,
        gl_delete_program: FnGlDeleteProgram,
        gl_use_program: FnGlUseProgram,
        gl_uniform_1i: FnGlUniform1i,
        gl_delete_buffers: FnGlDeleteBuffers,
        gl_bind_buffer: FnGlBindBuffer,
        gl_buffer_data: FnGlBufferData,
        gl_enable_vertex_attrib_array: FnGlEnableVertexAttribArray,
        gl_vertex_attrib_pointer: FnGlVertexAttribPointer,

        vbo: u32,
        prog_yuv: u32,
        u_is_full_range: c_int,
        u_is_nv12: c_int,
        u_is_bt709: c_int,
        u_tex_y: c_int,
        u_tex_u: c_int,
        u_tex_v: c_int,

        prog_rgba: u32,
        u_tex_rgba: c_int,

        tex_y: GlPlaneTex,
        tex_u: GlPlaneTex,
        tex_v: GlPlaneTex,
        tex_rgba: GlPlaneTex,
    }

    impl OpenGlRenderer {
        pub fn new(hwnd: isize) -> Result<Self> {
            let _ = GL_TRIANGLES;
            unsafe {
                let gl_lib = libloading::Library::new("opengl32.dll")
                    .map_err(|e| anyhow!("load opengl32.dll failed: {e}"))?;

                let wgl_create_context: FnWglCreateContext = *gl_lib.get(b"wglCreateContext\0")?;
                let wgl_delete_context: FnWglDeleteContext = *gl_lib.get(b"wglDeleteContext\0")?;
                let wgl_make_current: FnWglMakeCurrent = *gl_lib.get(b"wglMakeCurrent\0")?;
                let wgl_get_proc: FnWglGetProcAddress = *gl_lib.get(b"wglGetProcAddress\0")?;

                let hdc = win32_stage::GetDC(hwnd);
                if hdc == 0 {
                    bail!("GetDC failed for OpenGL stage");
                }

                let mut pfd: PixelFormatDescriptor = std::mem::zeroed();
                pfd.n_size = std::mem::size_of::<PixelFormatDescriptor>() as u16;
                pfd.n_version = 1;
                pfd.dw_flags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
                pfd.i_pixel_type = 0;
                pfd.c_color_bits = 32;

                let pf = ChoosePixelFormat(hdc, &pfd);
                if pf == 0 || SetPixelFormat(hdc, pf, &pfd) == 0 {
                    let _ = win32_stage::ReleaseDC(hwnd, hdc);
                    bail!("ChoosePixelFormat / SetPixelFormat failed");
                }

                let hglrc = wgl_create_context(hdc);
                if hglrc == 0 || wgl_make_current(hdc, hglrc) == 0 {
                    if hglrc != 0 {
                        let _ = wgl_delete_context(hglrc);
                    }
                    let _ = win32_stage::ReleaseDC(hwnd, hdc);
                    bail!("wglCreateContext / wglMakeCurrent failed");
                }

                macro_rules! gl_ext {
                    ($name:literal, $ty:ty) => {{
                        let p = wgl_get_proc(concat!($name, "\0").as_ptr().cast());
                        if p.is_null() {
                            let _ = wgl_make_current(0, 0);
                            let _ = wgl_delete_context(hglrc);
                            let _ = win32_stage::ReleaseDC(hwnd, hdc);
                            bail!("Missing OpenGL extension symbol {}", $name);
                        }
                        std::mem::transmute::<*const c_void, $ty>(p)
                    }};
                }

                // Hardware VSync lock (`wglSwapIntervalEXT(1)`), toggleable live with VSyncMode
                let swap_ext = wgl_get_proc(c"wglSwapIntervalEXT".as_ptr());
                let wgl_swap_interval: Option<FnWglSwapIntervalEXT> = if !swap_ext.is_null() {
                    let f: FnWglSwapIntervalEXT = std::mem::transmute(swap_ext);
                    let _ = f(1);
                    Some(f)
                } else {
                    None
                };

                let gl_viewport: FnGlViewport = *gl_lib.get(b"glViewport\0")?;
                let gl_clear_color: FnGlClearColor = *gl_lib.get(b"glClearColor\0")?;
                let gl_clear: FnGlClear = *gl_lib.get(b"glClear\0")?;
                let gl_gen_textures: FnGlGenTextures = *gl_lib.get(b"glGenTextures\0")?;
                let gl_delete_textures: FnGlDeleteTextures = *gl_lib.get(b"glDeleteTextures\0")?;
                let gl_bind_texture: FnGlBindTexture = *gl_lib.get(b"glBindTexture\0")?;
                let gl_tex_parameteri: FnGlTexParameteri = *gl_lib.get(b"glTexParameteri\0")?;
                let gl_pixel_storei: FnGlPixelStorei = *gl_lib.get(b"glPixelStorei\0")?;
                let gl_tex_image_2d: FnGlTexImage2D = *gl_lib.get(b"glTexImage2D\0")?;
                let gl_tex_sub_image_2d: FnGlTexSubImage2D = *gl_lib.get(b"glTexSubImage2D\0")?;
                let gl_draw_arrays: FnGlDrawArrays = *gl_lib.get(b"glDrawArrays\0")?;
                #[cfg(test)]
                let gl_read_pixels: FnGlReadPixels = *gl_lib.get(b"glReadPixels\0")?;

                let gl_active_texture = gl_ext!("glActiveTexture", FnGlActiveTexture);
                let gl_create_shader = gl_ext!("glCreateShader", FnGlCreateShader);
                let gl_delete_shader = gl_ext!("glDeleteShader", FnGlDeleteShader);
                let gl_shader_source = gl_ext!("glShaderSource", FnGlShaderSource);
                let gl_compile_shader = gl_ext!("glCompileShader", FnGlCompileShader);
                let gl_get_shaderiv = gl_ext!("glGetShaderiv", FnGlGetShaderiv);
                let gl_create_program = gl_ext!("glCreateProgram", FnGlCreateProgram);
                let gl_delete_program = gl_ext!("glDeleteProgram", FnGlDeleteProgram);
                let gl_attach_shader = gl_ext!("glAttachShader", FnGlAttachShader);
                let gl_bind_attrib_location =
                    gl_ext!("glBindAttribLocation", FnGlBindAttribLocation);
                let gl_link_program = gl_ext!("glLinkProgram", FnGlLinkProgram);
                let gl_get_programiv = gl_ext!("glGetProgramiv", FnGlGetProgramiv);
                let gl_use_program = gl_ext!("glUseProgram", FnGlUseProgram);
                let gl_get_uniform_location =
                    gl_ext!("glGetUniformLocation", FnGlGetUniformLocation);
                let gl_uniform_1i = gl_ext!("glUniform1i", FnGlUniform1i);
                let gl_gen_buffers = gl_ext!("glGenBuffers", FnGlGenBuffers);
                let gl_delete_buffers = gl_ext!("glDeleteBuffers", FnGlDeleteBuffers);
                let gl_bind_buffer = gl_ext!("glBindBuffer", FnGlBindBuffer);
                let gl_buffer_data = gl_ext!("glBufferData", FnGlBufferData);
                let gl_enable_vertex_attrib_array =
                    gl_ext!("glEnableVertexAttribArray", FnGlEnableVertexAttribArray);
                let gl_vertex_attrib_pointer =
                    gl_ext!("glVertexAttribPointer", FnGlVertexAttribPointer);

                let build_prog = |fs_src: &[u8]| -> Result<u32> {
                    let vs = gl_create_shader(GL_VERTEX_SHADER);
                    let vs_ptr = GLSL_VS.as_ptr().cast::<c_char>();
                    let vs_len = GLSL_VS.len() as c_int;
                    gl_shader_source(vs, 1, &vs_ptr, &vs_len);
                    gl_compile_shader(vs);
                    let mut ok: c_int = 0;
                    gl_get_shaderiv(vs, GL_COMPILE_STATUS, &mut ok);
                    if ok == 0 {
                        gl_delete_shader(vs);
                        bail!("OpenGL vertex shader compile failed");
                    }

                    let fs = gl_create_shader(GL_FRAGMENT_SHADER);
                    let fs_ptr = fs_src.as_ptr().cast::<c_char>();
                    let fs_len = fs_src.len() as c_int;
                    gl_shader_source(fs, 1, &fs_ptr, &fs_len);
                    gl_compile_shader(fs);
                    ok = 0;
                    gl_get_shaderiv(fs, GL_COMPILE_STATUS, &mut ok);
                    if ok == 0 {
                        gl_delete_shader(vs);
                        gl_delete_shader(fs);
                        bail!("OpenGL fragment shader compile failed");
                    }

                    let prog = gl_create_program();
                    gl_attach_shader(prog, vs);
                    gl_attach_shader(prog, fs);
                    gl_bind_attrib_location(prog, 0, c"vertexIn".as_ptr());
                    gl_bind_attrib_location(prog, 1, c"textureIn".as_ptr());
                    gl_link_program(prog);
                    gl_delete_shader(vs);
                    gl_delete_shader(fs);

                    ok = 0;
                    gl_get_programiv(prog, GL_LINK_STATUS, &mut ok);
                    if ok == 0 {
                        gl_delete_program(prog);
                        bail!("OpenGL shader program link failed");
                    }
                    Ok(prog)
                };

                let prog_yuv = match build_prog(DOUWAN_GLSL_YUV_FS) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = wgl_make_current(0, 0);
                        let _ = wgl_delete_context(hglrc);
                        let _ = win32_stage::ReleaseDC(hwnd, hdc);
                        return Err(e);
                    }
                };
                let prog_rgba = match build_prog(GLSL_RGBA_FS) {
                    Ok(p) => p,
                    Err(e) => {
                        gl_delete_program(prog_yuv);
                        let _ = wgl_make_current(0, 0);
                        let _ = wgl_delete_context(hglrc);
                        let _ = win32_stage::ReleaseDC(hwnd, hdc);
                        return Err(e);
                    }
                };

                let u_is_full_range = gl_get_uniform_location(prog_yuv, c"isFullRange".as_ptr());
                let u_is_nv12 = gl_get_uniform_location(prog_yuv, c"isNV12".as_ptr());
                let u_is_bt709 = gl_get_uniform_location(prog_yuv, c"isBT709".as_ptr());
                let u_tex_y = gl_get_uniform_location(prog_yuv, c"textureY".as_ptr());
                let u_tex_u = gl_get_uniform_location(prog_yuv, c"textureU".as_ptr());
                let u_tex_v = gl_get_uniform_location(prog_yuv, c"textureV".as_ptr());
                let u_tex_rgba = gl_get_uniform_location(prog_rgba, c"textureRgba".as_ptr());

                let mut vbo: u32 = 0;
                gl_gen_buffers(1, &mut vbo);

                // Critical for odd widths such as 1179x2556!
                gl_pixel_storei(GL_UNPACK_ALIGNMENT, 1);
                #[cfg(test)]
                gl_pixel_storei(GL_PACK_ALIGNMENT, 1);

                Ok(Self {
                    _gl_lib: gl_lib,
                    hwnd,
                    hdc,
                    hglrc,
                    wgl_make_current,
                    wgl_delete_context,
                    wgl_swap_interval,
                    last_vsync_on: true,
                    gl_viewport,
                    gl_clear_color,
                    gl_clear,
                    gl_gen_textures,
                    gl_delete_textures,
                    gl_bind_texture,
                    gl_tex_parameteri,
                    gl_pixel_storei,
                    gl_tex_image_2d,
                    gl_tex_sub_image_2d,
                    gl_draw_arrays,
                    #[cfg(test)]
                    gl_read_pixels,
                    gl_active_texture,
                    gl_delete_program,
                    gl_use_program,
                    gl_uniform_1i,
                    gl_delete_buffers,
                    gl_bind_buffer,
                    gl_buffer_data,
                    gl_enable_vertex_attrib_array,
                    gl_vertex_attrib_pointer,
                    vbo,
                    prog_yuv,
                    u_is_full_range,
                    u_is_nv12,
                    u_is_bt709,
                    u_tex_y,
                    u_tex_u,
                    u_tex_v,
                    prog_rgba,
                    u_tex_rgba,
                    tex_y: GlPlaneTex::default(),
                    tex_u: GlPlaneTex::default(),
                    tex_v: GlPlaneTex::default(),
                    tex_rgba: GlPlaneTex::default(),
                })
            }
        }

        #[allow(clippy::too_many_arguments)]
        unsafe fn upload_gl_tex_strided(
            &self,
            unit: u32,
            slot: &mut GlPlaneTex,
            w: usize,
            h: usize,
            fmt: u32,
            filter: c_int,
            bpp: usize,
            src_ptr: *const u8,
            src_stride: isize,
        ) {
            const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
            if w == 0 || h == 0 || w > 16384 || h > 16384 || bpp == 0 || src_ptr.is_null() {
                return;
            }
            let Some(row_bytes) = w.checked_mul(bpp) else {
                return;
            };
            if src_stride.unsigned_abs() < row_bytes {
                return;
            }
            let Some(packed_total) = row_bytes.checked_mul(h) else {
                return;
            };
            unsafe {
                (self.gl_active_texture)(GL_TEXTURE0 + unit);
                if slot.id == 0 {
                    (self.gl_gen_textures)(1, &mut slot.id);
                }
                (self.gl_bind_texture)(GL_TEXTURE_2D, slot.id);
                (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
                (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
                (self.gl_pixel_storei)(GL_UNPACK_ALIGNMENT, 1);

                let mut fallback_packed: Vec<u8> = Vec::new();
                let (upload_ptr, unpack_row_len) =
                    if src_stride > 0 && (src_stride as usize).is_multiple_of(bpp) {
                        let px_stride = (src_stride as usize) / bpp;
                        (src_ptr, if px_stride == w { 0 } else { px_stride as c_int })
                    } else {
                        fallback_packed.resize(packed_total, 0);
                        for r in 0..h {
                            ptr::copy_nonoverlapping(
                                src_ptr.offset((r as isize) * src_stride),
                                fallback_packed.as_mut_ptr().add(r * row_bytes),
                                row_bytes,
                            );
                        }
                        (fallback_packed.as_ptr(), 0)
                    };
                (self.gl_pixel_storei)(GL_UNPACK_ROW_LENGTH, unpack_row_len);

                if slot.w != w || slot.h != h || slot.fmt != fmt {
                    (self.gl_tex_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        fmt as c_int,
                        w as c_int,
                        h as c_int,
                        0,
                        fmt,
                        GL_UNSIGNED_BYTE,
                        upload_ptr.cast(),
                    );
                    slot.w = w;
                    slot.h = h;
                    slot.fmt = fmt;
                } else {
                    (self.gl_tex_sub_image_2d)(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        w as c_int,
                        h as c_int,
                        fmt,
                        GL_UNSIGNED_BYTE,
                        upload_ptr.cast(),
                    );
                }
                if unpack_row_len != 0 {
                    (self.gl_pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
                }
            }
        }

        unsafe fn draw_ndc_quad_and_swap(
            &mut self,
            src_w: usize,
            src_h: usize,
            cfg: &StageConfig,
        ) -> Result<()> {
            let vp_w = cfg.w.max(1) as u32;
            let vp_h = cfg.h.max(1) as u32;
            let (x0, y0, x1, y1) =
                compute_aspect_fit_rect(src_w, src_h, cfg.rotation, vp_w, vp_h);
            let vw = vp_w as f32;
            let vh = vp_h as f32;

            let ndc_x0 = (x0 / vw) * 2.0 - 1.0;
            let ndc_x1 = (x1 / vw) * 2.0 - 1.0;
            let ndc_y_top = 1.0 - (y0 / vh) * 2.0;
            let ndc_y_bot = 1.0 - (y1 / vh) * 2.0;

            let [uv_tl, uv_tr, uv_br, uv_bl] = rotated_uvs(cfg.rotation);
            let verts: [f32; 16] = [
                ndc_x0, ndc_y_top, uv_tl[0], uv_tl[1], // TL
                ndc_x1, ndc_y_top, uv_tr[0], uv_tr[1], // TR
                ndc_x0, ndc_y_bot, uv_bl[0], uv_bl[1], // BL
                ndc_x1, ndc_y_bot, uv_br[0], uv_br[1], // BR
            ];

            unsafe {
                (self.gl_bind_buffer)(GL_ARRAY_BUFFER, self.vbo);
                (self.gl_buffer_data)(
                    GL_ARRAY_BUFFER,
                    std::mem::size_of_val(&verts) as isize,
                    verts.as_ptr().cast(),
                    GL_DYNAMIC_DRAW,
                );
                (self.gl_enable_vertex_attrib_array)(0);
                (self.gl_enable_vertex_attrib_array)(1);
                let stride = (4 * std::mem::size_of::<f32>()) as c_int;
                (self.gl_vertex_attrib_pointer)(0, 2, GL_FLOAT, 0, stride, ptr::null());
                (self.gl_vertex_attrib_pointer)(
                    1,
                    2,
                    GL_FLOAT,
                    0,
                    stride,
                    (2 * std::mem::size_of::<f32>()) as *const c_void,
                );
                if let Some(swap_fn) = self.wgl_swap_interval {
                    let vsync_on = cfg.vsync_mode != VSyncMode::Off;
                    if vsync_on != self.last_vsync_on {
                        let _ = swap_fn(if vsync_on { 1 } else { 0 });
                        self.last_vsync_on = vsync_on;
                    }
                }
                (self.gl_draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);
                let _ = SwapBuffers(self.hdc);
            }
            Ok(())
        }

        pub fn render_yuv_arc(
            &mut self,
            frame: Arc<YuvVideoFrame>,
            cfg: &StageConfig,
        ) -> Result<()> {
            if frame.width == 0
                || frame.height == 0
                || frame.width > 16384
                || frame.height > 16384
                || !frame.has_valid_storage()
            {
                bail!(
                    "OpenGL render_yuv_arc invalid frame {}x{}",
                    frame.width,
                    frame.height
                );
            }
            let vp_w = cfg.w.clamp(1, 16384);
            let vp_h = cfg.h.clamp(1, 16384);
            let filter = if cfg.anti_aliasing {
                GL_LINEAR
            } else {
                GL_NEAREST
            };
            let fw = frame.width;
            let fh = frame.height;
            let full_range = frame.full_range;
            let is_nv12 = frame.layout == YuvChromaLayout::Nv12;

            unsafe {
                if (self.wgl_make_current)(self.hdc, self.hglrc) == 0 {
                    bail!("wglMakeCurrent failed");
                }
                (self.gl_viewport)(0, 0, vp_w, vp_h);
                (self.gl_clear_color)(5.0 / 255.0, 7.0 / 255.0, 10.0 / 255.0, 1.0);
                (self.gl_clear)(GL_COLOR_BUFFER_BIT);

                let [py, pu, pv] = frame.plane_views();
                let (cw, ch) = frame.layout.chroma_dims(fw, fh);

                let mut ty = std::mem::take(&mut self.tex_y);
                let mut tu = std::mem::take(&mut self.tex_u);
                let mut tv = std::mem::take(&mut self.tex_v);

                self.upload_gl_tex_strided(0, &mut ty, fw, fh, GL_LUMINANCE, filter, 1, py.ptr, py.stride);
                if is_nv12 {
                    self.upload_gl_tex_strided(
                        1,
                        &mut tu,
                        cw,
                        ch,
                        GL_LUMINANCE_ALPHA,
                        filter,
                        2,
                        pu.ptr,
                        pu.stride,
                    );
                } else {
                    self.upload_gl_tex_strided(1, &mut tu, cw, ch, GL_LUMINANCE, filter, 1, pu.ptr, pu.stride);
                    self.upload_gl_tex_strided(2, &mut tv, cw, ch, GL_LUMINANCE, filter, 1, pv.ptr, pv.stride);
                }

                self.tex_y = ty;
                self.tex_u = tu;
                self.tex_v = tv;
            }
            // Drop Arc<YuvVideoFrame> BEFORE SwapBuffers VSync wait so buffer recycles immediately!
            drop(frame);

            unsafe {
                (self.gl_use_program)(self.prog_yuv);
                (self.gl_uniform_1i)(self.u_is_full_range, if full_range { 1 } else { 0 });
                (self.gl_uniform_1i)(self.u_is_nv12, if is_nv12 { 1 } else { 0 });
                (self.gl_uniform_1i)(
                    self.u_is_bt709,
                    if cfg.color_space == VideoColorSpace::Bt709 {
                        1
                    } else {
                        0
                    },
                );
                (self.gl_uniform_1i)(self.u_tex_y, 0);
                (self.gl_uniform_1i)(self.u_tex_u, 1);
                (self.gl_uniform_1i)(self.u_tex_v, if is_nv12 { 1 } else { 2 });

                self.draw_ndc_quad_and_swap(fw, fh, cfg)
            }
        }

        #[cfg(test)]
        pub fn render_yuv(&mut self, frame: &YuvVideoFrame, cfg: &StageConfig) -> Result<()> {
            let vp_w = cfg.w.max(1);
            let vp_h = cfg.h.max(1);
            let filter = if cfg.anti_aliasing {
                GL_LINEAR
            } else {
                GL_NEAREST
            };
            let [py, pu, pv] = frame.plane_views();
            let (cw, ch) = frame.layout.chroma_dims(frame.width, frame.height);
            let is_nv12 = frame.layout == YuvChromaLayout::Nv12;

            unsafe {
                if (self.wgl_make_current)(self.hdc, self.hglrc) == 0 {
                    bail!("wglMakeCurrent failed");
                }
                (self.gl_viewport)(0, 0, vp_w, vp_h);
                (self.gl_clear_color)(5.0 / 255.0, 7.0 / 255.0, 10.0 / 255.0, 1.0);
                (self.gl_clear)(GL_COLOR_BUFFER_BIT);

                let mut ty = std::mem::take(&mut self.tex_y);
                let mut tu = std::mem::take(&mut self.tex_u);
                let mut tv = std::mem::take(&mut self.tex_v);

                self.upload_gl_tex_strided(
                    0,
                    &mut ty,
                    frame.width,
                    frame.height,
                    GL_LUMINANCE,
                    filter,
                    1,
                    py.ptr,
                    py.stride,
                );
                if is_nv12 {
                    self.upload_gl_tex_strided(
                        1,
                        &mut tu,
                        cw,
                        ch,
                        GL_LUMINANCE_ALPHA,
                        filter,
                        2,
                        pu.ptr,
                        pu.stride,
                    );
                } else {
                    self.upload_gl_tex_strided(1, &mut tu, cw, ch, GL_LUMINANCE, filter, 1, pu.ptr, pu.stride);
                    self.upload_gl_tex_strided(2, &mut tv, cw, ch, GL_LUMINANCE, filter, 1, pv.ptr, pv.stride);
                }

                self.tex_y = ty;
                self.tex_u = tu;
                self.tex_v = tv;

                (self.gl_use_program)(self.prog_yuv);
                (self.gl_uniform_1i)(
                    self.u_is_full_range,
                    if frame.full_range { 1 } else { 0 },
                );
                (self.gl_uniform_1i)(self.u_is_nv12, if is_nv12 { 1 } else { 0 });
                (self.gl_uniform_1i)(
                    self.u_is_bt709,
                    if cfg.color_space == VideoColorSpace::Bt709 {
                        1
                    } else {
                        0
                    },
                );
                (self.gl_uniform_1i)(self.u_tex_y, 0);
                (self.gl_uniform_1i)(self.u_tex_u, 1);
                (self.gl_uniform_1i)(self.u_tex_v, if is_nv12 { 1 } else { 2 });

                self.draw_ndc_quad_and_swap(frame.width, frame.height, cfg)
            }
        }

        pub fn render_rgba(&mut self, frame: &VideoFrame, cfg: &StageConfig) -> Result<()> {
            let rgba = frame.rgba_bytes();
            let expected = frame
                .width
                .saturating_mul(frame.height)
                .saturating_mul(4);
            if frame.width == 0
                || frame.height == 0
                || frame.width > 16384
                || frame.height > 16384
                || rgba.len() < expected
            {
                bail!(
                    "OpenGL render_rgba invalid frame {}x{} (bytes={})",
                    frame.width,
                    frame.height,
                    rgba.len()
                );
            }
            let vp_w = cfg.w.clamp(1, 16384);
            let vp_h = cfg.h.clamp(1, 16384);
            let filter = if cfg.anti_aliasing {
                GL_LINEAR
            } else {
                GL_NEAREST
            };
            unsafe {
                if (self.wgl_make_current)(self.hdc, self.hglrc) == 0 {
                    bail!("wglMakeCurrent failed");
                }
                (self.gl_viewport)(0, 0, vp_w, vp_h);
                (self.gl_clear_color)(5.0 / 255.0, 7.0 / 255.0, 10.0 / 255.0, 1.0);
                (self.gl_clear)(GL_COLOR_BUFFER_BIT);

                let mut trgba = std::mem::take(&mut self.tex_rgba);
                self.upload_gl_tex_strided(
                    0,
                    &mut trgba,
                    frame.width,
                    frame.height,
                    GL_RGBA,
                    filter,
                    4,
                    rgba.as_ptr(),
                    (frame.width * 4) as isize,
                );
                self.tex_rgba = trgba;

                (self.gl_use_program)(self.prog_rgba);
                (self.gl_uniform_1i)(self.u_tex_rgba, 0);

                self.draw_ndc_quad_and_swap(frame.width, frame.height, cfg)
            }
        }

        #[cfg(test)]
        pub fn read_pixel(&self, x: i32, y_from_top: i32, vp_h: i32) -> [u8; 3] {
            let mut px = [0u8; 4];
            let gl_y = (vp_h - 1 - y_from_top).max(0);
            unsafe {
                let _ = (self.wgl_make_current)(self.hdc, self.hglrc);
                (self.gl_read_pixels)(
                    x,
                    gl_y,
                    1,
                    1,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    px.as_mut_ptr().cast(),
                );
            }
            [px[0], px[1], px[2]]
        }
    }

    impl Drop for OpenGlRenderer {
        fn drop(&mut self) {
            unsafe {
                let _ = (self.wgl_make_current)(self.hdc, self.hglrc);
                for id in [
                    self.tex_y.id,
                    self.tex_u.id,
                    self.tex_v.id,
                    self.tex_rgba.id,
                ] {
                    if id != 0 {
                        (self.gl_delete_textures)(1, &id);
                    }
                }
                if self.vbo != 0 {
                    (self.gl_delete_buffers)(1, &self.vbo);
                }
                if self.prog_yuv != 0 {
                    (self.gl_delete_program)(self.prog_yuv);
                }
                if self.prog_rgba != 0 {
                    (self.gl_delete_program)(self.prog_rgba);
                }
                let _ = (self.wgl_make_current)(0, 0);
                if self.hglrc != 0 {
                    let _ = (self.wgl_delete_context)(self.hglrc);
                }
                if self.hdc != 0 {
                    let _ = win32_stage::ReleaseDC(self.hwnd, self.hdc);
                }
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn make_solid_yuv(
        width: usize,
        height: usize,
        layout: YuvChromaLayout,
        full_range: bool,
        y_val: u8,
        u_val: u8,
        v_val: u8,
    ) -> YuvVideoFrame {
        let y_len = width * height;
        let (cw, ch) = layout.chroma_dims(width, height);
        let mut data = vec![0u8; layout.total_bytes(width, height)];
        data[..y_len].fill(y_val);
        match layout {
            YuvChromaLayout::Nv12 => {
                for pair in data[y_len..].as_chunks_mut::<2>().0 {
                    pair[0] = u_val;
                    pair[1] = v_val;
                }
            }
            _ => {
                let c_len = cw * ch;
                data[y_len..y_len + c_len].fill(u_val);
                data[y_len + c_len..y_len + c_len * 2].fill(v_val);
            }
        }
        YuvVideoFrame::from_packed(width, height, layout, full_range, data, 1, None)
    }

    #[test]
    fn test_d3d9_and_opengl_odd_width_1179x2556_bt601_and_bt709() {
        // Test sample: Y=140, U=90, V=200 (Full Range)
        // DouWan BT.601 Full:
        //   y = 140/255 = 0.54902, u = 90/255 - 0.50196 = -0.14902, v = 200/255 - 0.50196 = +0.28235
        //   R = 0.54902 + 1.4020 * 0.28235 = 0.94488 -> ~241
        //   G = 0.54902 - 0.3441 * (-0.14902) - 0.7141 * 0.28235 = 0.39867 -> ~102
        //   B = 0.54902 + 1.7720 * (-0.14902) = 0.28496 -> ~73
        // DouWan BT.709 Full:
        //   R = 0.54902 + 1.5748 * 0.28235 = 0.99367 -> ~253
        //   G = 0.54902 - 0.1873 * (-0.14902) - 0.4681 * 0.28235 = 0.44476 -> ~113
        //   B = 0.54902 + 1.8556 * (-0.14902) = 0.27250 -> ~69
        let yuv_444 = make_solid_yuv(1179, 2556, YuvChromaLayout::I444, true, 140, 90, 200);
        let yuv_nv12 = make_solid_yuv(1920, 1200, YuvChromaLayout::Nv12, true, 140, 90, 200);

        // 0. Direct3D 11 (DXGI Flip Model + Waitable SwapChain + HLSL 5.0 5-Tap Catmull-Rom Bicubic)
        let hwnd_d3d11 = win32_stage::create_offscreen_test_hwnd(320, 180).unwrap();
        {
            let mut d3d11 =
                d3d11_backend::D3d11Renderer::new(hwnd_d3d11, 320, 180, true).unwrap();
            let mut cfg11 = StageConfig {
                visible: true,
                x: 0,
                y: 0,
                w: 320,
                h: 180,
                parent_maximized_or_fullscreen: false,
                engine: VideoRenderEngine::Direct3D11,
                color_space: VideoColorSpace::Bt601,
                vsync_mode: VSyncMode::NativeSmooth,
                anti_aliasing: true,
                rotation: Rotation::Deg270,
                ..StageConfig::default()
            };
            let px11_601 = d3d11
                .render_yuv_and_read_pixel(&yuv_444, &cfg11, 160, 90)
                .unwrap();
            assert!(
                (px11_601[0] as i32 - 241).abs() <= 3
                    && (px11_601[1] as i32 - 102).abs() <= 3
                    && (px11_601[2] as i32 - 73).abs() <= 3,
                "D3D11 BT.601 Bicubic mismatch: got {px11_601:?}"
            );

            // Live ResizeBuffers + switch to BT.709 + NV12 + Point filter + VSync Off (ALLOW_TEARING)
            cfg11.w = 640;
            cfg11.h = 360;
            cfg11.color_space = VideoColorSpace::Bt709;
            cfg11.vsync_mode = VSyncMode::Off;
            cfg11.anti_aliasing = false;
            cfg11.rotation = Rotation::Deg0;
            let px11_709 = d3d11
                .render_yuv_and_read_pixel(&yuv_nv12, &cfg11, 320, 180)
                .unwrap();
            assert!(
                (px11_709[0] as i32 - 253).abs() <= 3
                    && (px11_709[1] as i32 - 113).abs() <= 3
                    && (px11_709[2] as i32 - 69).abs() <= 3,
                "D3D11 BT.709 NV12 ResizeBuffers mismatch: got {px11_709:?}"
            );

            // Verify GPU Brightness & Vibrance pixel shader filter modifies output cleanly on GPU
            cfg11.filter_brightness_x100 = 15; // +0.15 (~+38/255)
            cfg11.filter_vibrance_x100 = 25;
            let px11_filtered = d3d11
                .render_yuv_and_read_pixel(&yuv_nv12, &cfg11, 320, 180)
                .unwrap();
            assert!(
                px11_filtered[1] > px11_709[1] + 20,
                "D3D11 GPU Brightness+Vibrance filter must lift midtone channels: base={px11_709:?}, filtered={px11_filtered:?}"
            );
        }
        win32_stage::destroy_test_hwnd(hwnd_d3d11);

        // 1. Direct3D 9Ex Renderer verification
        let hwnd_d3d = win32_stage::create_offscreen_test_hwnd(320, 180).unwrap();
        {
            let mut d3d =
                d3d9_backend::D3d9Renderer::new(hwnd_d3d, 320, 180, VideoColorSpace::Bt601)
                    .unwrap();
            let mut cfg = StageConfig {
                visible: true,
                x: 0,
                y: 0,
                w: 320,
                h: 180,
                parent_maximized_or_fullscreen: false,
                engine: VideoRenderEngine::Direct3D9,
                color_space: VideoColorSpace::Bt601,
                vsync_mode: VSyncMode::NativeSmooth,
                anti_aliasing: false,
                rotation: Rotation::Deg270,
                ..StageConfig::default()
            };
            // Render twice so we inspect the current backbuffer or verify prior to swap if needed;
            // note PresentEx with BackBufferCount=1 swaps front/back, so 2 renders fills both buffers!
            d3d.render_yuv(&yuv_444, &cfg).unwrap();
            d3d.render_yuv(&yuv_444, &cfg).unwrap();
            let px601 = d3d.read_backbuffer_pixel(160, 90).unwrap();
            assert!(
                (px601[0] as i32 - 241).abs() <= 3
                    && (px601[1] as i32 - 102).abs() <= 3
                    && (px601[2] as i32 - 73).abs() <= 3,
                "D3D9 BT.601 mismatch: got {px601:?}"
            );

            // Switch live to BT.709 + Anti-Aliasing + NV12
            cfg.color_space = VideoColorSpace::Bt709;
            cfg.anti_aliasing = true;
            cfg.rotation = Rotation::Deg0;
            d3d.render_yuv(&yuv_nv12, &cfg).unwrap();
            d3d.render_yuv(&yuv_nv12, &cfg).unwrap();
            let px709 = d3d.read_backbuffer_pixel(160, 90).unwrap();
            assert!(
                (px709[0] as i32 - 253).abs() <= 3
                    && (px709[1] as i32 - 113).abs() <= 3
                    && (px709[2] as i32 - 69).abs() <= 3,
                "D3D9 BT.709 NV12 mismatch: got {px709:?}"
            );
        }
        win32_stage::destroy_test_hwnd(hwnd_d3d);

        // 2. OpenGL Renderer verification (DouWan verbatim GLSL shader)
        let hwnd_gl = win32_stage::create_offscreen_test_hwnd(320, 180).unwrap();
        {
            let mut gl = gl_backend::OpenGlRenderer::new(hwnd_gl).unwrap();
            let mut cfg = StageConfig {
                visible: true,
                x: 0,
                y: 0,
                w: 320,
                h: 180,
                parent_maximized_or_fullscreen: false,
                engine: VideoRenderEngine::OpenGL,
                color_space: VideoColorSpace::Bt601,
                vsync_mode: VSyncMode::NativeSmooth,
                anti_aliasing: false,
                rotation: Rotation::Deg270,
                ..StageConfig::default()
            };
            gl.render_yuv(&yuv_444, &cfg).unwrap();
            gl.render_yuv(&yuv_444, &cfg).unwrap();
            let gl601 = gl.read_pixel(160, 90, 180);
            assert!(
                (gl601[0] as i32 - 241).abs() <= 3
                    && (gl601[1] as i32 - 102).abs() <= 3
                    && (gl601[2] as i32 - 73).abs() <= 3,
                "OpenGL BT.601 mismatch: got {gl601:?}"
            );

            cfg.color_space = VideoColorSpace::Bt709;
            cfg.anti_aliasing = true;
            cfg.rotation = Rotation::Deg0;
            gl.render_yuv(&yuv_nv12, &cfg).unwrap();
            gl.render_yuv(&yuv_nv12, &cfg).unwrap();
            let gl709 = gl.read_pixel(160, 90, 180);
            assert!(
                (gl709[0] as i32 - 253).abs() <= 3
                    && (gl709[1] as i32 - 113).abs() <= 3
                    && (gl709[2] as i32 - 69).abs() <= 3,
                "OpenGL BT.709 NV12 mismatch: got {gl709:?}"
            );
        }
        win32_stage::destroy_test_hwnd(hwnd_gl);
    }

    #[test]
    fn test_native_vsync_pacer_60hz_120hz_144hz_jitter_cadence() {
        let qpc_freq: i64 = 10_000_000;
        let ticks_per_ms = 10_000i64;
        let src_period = (qpc_freq as f64) / 60.0; // 16.6667 ms iPhone 60 fps

        // Deterministic ±3.0 ms synthetic USB bulk + decode jitter pattern
        let jitter_ms: [f64; 10] = [0.0, 2.8, -2.5, 3.0, -2.9, 1.7, -1.9, 2.4, -2.6, 0.9];

        for (refresh_hz, min_ticks, max_ticks) in [(60.0_f64, 1i64, 1i64), (120.0, 2, 2), (144.0, 2, 3)] {
            let mut pacer = NativeVSyncPacer::new(qpc_freq);
            let refresh_qpc = ((qpc_freq as f64) / refresh_hz).round() as i64;
            let vblank_origin = 1_000_000i64;
            let mut prev_vb = 0i64;
            let mut deltas = Vec::new();

            for i in 0..90usize {
                let ideal = vblank_origin + ((i as f64) * src_period).round() as i64;
                let jit = (jitter_ms[i % jitter_ms.len()] * ticks_per_ms as f64).round() as i64;
                let arrival = ideal + jit;
                let k_now = (arrival - vblank_origin).div_euclid(refresh_qpc);
                let vb = VBlankClock {
                    qpc_vblank: vblank_origin + k_now * refresh_qpc,
                    qpc_refresh: refresh_qpc,
                };
                let (wake, target_vb) = pacer.schedule_frame(arrival, arrival, 0, vb);
                // Lead time ensures we never wake past the target VBlank!
                assert!(
                    wake <= target_vb,
                    "Refresh {refresh_hz}Hz frame {i}: wake ({wake}) > target_vb ({target_vb})"
                );
                if i >= 10 {
                    let ticks = ((target_vb - prev_vb) as f64 / refresh_qpc as f64).round() as i64;
                    deltas.push(ticks);
                }
                prev_vb = target_vb;
            }

            for (idx, &d) in deltas.iter().enumerate() {
                assert!(
                    (min_ticks..=max_ticks).contains(&d),
                    "NativeVSyncPacer @ {refresh_hz}Hz broke cadence at sample {idx}: delta={d} VBlanks (expected {min_ticks}..={max_ticks}), sequence={:?}",
                    &deltas[..deltas.len().min(20)]
                );
            }

            // Verify static-screen resume hits 0 ms artificial wait on the very first new frame
            let resume_now = prev_vb + 500 * ticks_per_ms;
            let vb_resume = VBlankClock {
                qpc_vblank: resume_now - refresh_qpc / 2,
                qpc_refresh: refresh_qpc,
            };
            let (resume_wake, _) = pacer.schedule_frame(resume_now, resume_now, 0, vb_resume);
            assert_eq!(
                resume_wake, resume_now,
                "Static screen resume must present immediately with 0 ms pacer wait!"
            );
        }
    }

    #[test]
    fn test_native_vsync_pacer_recovers_from_drop_gap_and_40_to_60fps_ramp() {
        let qpc_freq: i64 = 10_000_000;
        let refresh_144 = ((qpc_freq as f64) / 144.0).round() as i64;
        let period_60 = ((qpc_freq as f64) / 60.0).round() as i64;
        let period_40 = ((qpc_freq as f64) / 40.0).round() as i64;
        let mut pacer = NativeVSyncPacer::new(qpc_freq);
        let mut t = 1_000_000i64;
        let make_vb = |now: i64| VBlankClock {
            qpc_vblank: now - (now % refresh_144),
            qpc_refresh: refresh_144,
        };

        // Ramp from 40 fps (iOS unlocking/loading) into steady 60 fps + one dropped-frame 33.3 ms gap.
        for _ in 0..15 {
            t += period_40;
            let _ = pacer.schedule_frame(t, t, 0, make_vb(t));
        }
        // Dropped-frame gap while a newer frame is already waiting in queue must NOT poison EMA.
        t += period_60 * 2;
        let (wake_catchup, _) = pacer.schedule_frame(t, t + 50_000, 1, make_vb(t + 50_000));
        assert_eq!(
            wake_catchup,
            t + 50_000,
            "Backlogged frame with remaining_in_queue=1 must wake immediately without sleeping"
        );
        // Steady 60 fps frames must re-lock onto 60 Hz cadence (2-3 VBlanks @ 144 Hz, never stuck at 59 fps).
        let mut prev_vb = 0i64;
        let mut deltas = Vec::new();
        for i in 0..60 {
            t += period_60;
            let (_, vb) = pacer.schedule_frame(t, t, 0, make_vb(t));
            if i >= 30 {
                deltas.push(((vb - prev_vb) as f64 / refresh_144 as f64).round() as i64);
            }
            prev_vb = vb;
        }
        assert!(
            deltas.iter().all(|&d| (2..=3).contains(&d)),
            "Expected clean 2-3 VBlank cadence @ 144Hz after recovery, got {deltas:?}"
        );
        let avg_fps = 144.0 / (deltas.iter().sum::<i64>() as f64 / deltas.len() as f64);
        assert!(
            (59.5..=60.5).contains(&avg_fps),
            "Pacer failed to re-lock 60 fps after 40->60 ramp + drop gap: avg_fps={avg_fps:.2}, deltas={deltas:?}"
        );
    }

    #[test]
    fn test_video_stage_controller_drop_with_live_child_hwnd_no_deadlock() {
        // Reproduces the exact Win32 cross-thread DestroyWindow(child_hwnd) deadlock:
        // Parent HWND lives on this thread; VideoStageController spawns a worker thread
        // creating WS_CHILD + D3D11/D3D9/OpenGL SwapChain on `parent_hwnd`; dropping
        // VideoStageController on the parent thread MUST complete quickly without deadlocking!
        for engine in [
            VideoRenderEngine::Direct3D11,
            VideoRenderEngine::Direct3D9,
            VideoRenderEngine::OpenGL,
        ] {
            for hide_before_drop in [false, true] {
                let parent_hwnd = win32_stage::create_offscreen_test_hwnd(320, 180).unwrap();
                let frames = FrameStore::new();
                let mut ctrl = VideoStageController::new(parent_hwnd, Arc::clone(&frames));
                let yuv = make_solid_yuv(320, 180, YuvChromaLayout::I420, true, 128, 128, 128);
                frames.push_yuv_frame(yuv, "H.264", "test");

                let mut cfg = StageConfig {
                    visible: true,
                    x: 0,
                    y: 0,
                    w: 320,
                    h: 180,
                    parent_maximized_or_fullscreen: false,
                    engine,
                    color_space: VideoColorSpace::Bt601,
                    vsync_mode: VSyncMode::Off,
                    anti_aliasing: true,
                    rotation: Rotation::Deg0,
                    ..StageConfig::default()
                };
                ctrl.sync(cfg);

                // Pump parent message queue until the child stage HWND is created & live
                let wait_create = Instant::now() + Duration::from_secs(3);
                while ctrl.shared.child_hwnd.load(Ordering::Acquire) == 0
                    && Instant::now() < wait_create
                {
                    let _ = win32_stage::wait_thread_pumping_sendmessages(
                        ctrl.thread.as_ref().unwrap(),
                        Duration::from_millis(10),
                    );
                }
                assert_ne!(
                    ctrl.shared.child_hwnd.load(Ordering::Acquire),
                    0,
                    "child_hwnd must be created for {engine:?}"
                );
                // Let cold D3DCompile/SwapChain init & at least one frame render finish on the live child HWND
                let _ = win32_stage::wait_thread_pumping_sendmessages(
                    ctrl.thread.as_ref().unwrap(),
                    Duration::from_millis(180),
                );

                if hide_before_drop {
                    cfg.visible = false;
                    ctrl.sync(cfg);
                    let _ = win32_stage::wait_thread_pumping_sendmessages(
                        ctrl.thread.as_ref().unwrap(),
                        Duration::from_millis(25),
                    );
                }

                let shared_ref = Arc::clone(&ctrl.shared);
                let t0 = Instant::now();
                drop(ctrl);
                let drop_ms = t0.elapsed().as_millis();
                println!(
                    "VideoStageController::drop({engine:?}, hide_before_drop={hide_before_drop}) => {drop_ms} ms"
                );
                assert!(
                    drop_ms < 850,
                    "VideoStageController::drop({engine:?}) stalled for {drop_ms} ms!"
                );
                assert_eq!(
                    shared_ref.child_hwnd.load(Ordering::Acquire),
                    0,
                    "child_hwnd must be cleared after drop"
                );
                win32_stage::destroy_test_hwnd(parent_hwnd);
            }
        }
    }

    #[test]
    fn test_render_engine_invalid_frames_and_extreme_vblank_safety() {
        // 1. NativeVSyncPacer must survive garbage/post-sleep DWM VBlank values in O(1)
        let mut pacer = NativeVSyncPacer::new(10_000_000);
        let now = 500_000_000_000i64;
        let _ = pacer.schedule_frame(
            now,
            now,
            0,
            VBlankClock {
                qpc_vblank: 0,
                qpc_refresh: 0,
            },
        );
        let (wake, vb) = pacer.schedule_frame(
            now + 166_667,
            now + 166_667,
            0,
            VBlankClock {
                qpc_vblank: i64::MIN / 4,
                qpc_refresh: 166_667,
            },
        );
        assert!(wake <= vb);

        // 2. D3D11 / D3D9 / OpenGL must cleanly reject 0x0 and truncated YUV frames without panicking or UB
        let empty_yuv = Arc::new(YuvVideoFrame::from_packed(
            0,
            0,
            YuvChromaLayout::I420,
            true,
            Vec::new(),
            1,
            None,
        ));
        let truncated_yuv = Arc::new(YuvVideoFrame::from_packed(
            1920,
            1080,
            YuvChromaLayout::I420,
            true,
            vec![0u8; 16],
            2,
            None,
        ));
        let cfg = StageConfig {
            visible: true,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            ..StageConfig::default()
        };

        let hwnd11 = win32_stage::create_offscreen_test_hwnd(64, 64).unwrap();
        let mut d3d11 = d3d11_backend::D3d11Renderer::new(hwnd11, 64, 64, false).unwrap();
        assert!(d3d11.render_yuv_arc(Arc::clone(&empty_yuv), &cfg).is_err());
        assert!(d3d11.render_yuv_arc(Arc::clone(&truncated_yuv), &cfg).is_err());
        drop(d3d11);
        win32_stage::destroy_test_hwnd(hwnd11);

        let hwnd9 = win32_stage::create_offscreen_test_hwnd(64, 64).unwrap();
        let mut d3d9 =
            d3d9_backend::D3d9Renderer::new(hwnd9, 64, 64, VideoColorSpace::Bt601).unwrap();
        assert!(d3d9.render_yuv_arc(Arc::clone(&empty_yuv), &cfg).is_err());
        assert!(d3d9.render_yuv_arc(Arc::clone(&truncated_yuv), &cfg).is_err());
        drop(d3d9);
        win32_stage::destroy_test_hwnd(hwnd9);

        let hwnd_gl = win32_stage::create_offscreen_test_hwnd(64, 64).unwrap();
        let mut gl = gl_backend::OpenGlRenderer::new(hwnd_gl).unwrap();
        assert!(gl.render_yuv_arc(empty_yuv, &cfg).is_err());
        assert!(gl.render_yuv_arc(truncated_yuv, &cfg).is_err());
        drop(gl);
        win32_stage::destroy_test_hwnd(hwnd_gl);
    }
}
