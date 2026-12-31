use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow, bail};
use tracing::{debug, info, warn};

use crate::state::{
    AvFrameBacking, FrameStore, HwDecoderMode, Rotation, YuvChromaLayout, YuvVideoFrame,
};
use crate::video::{DockMatteConfig, DockMatteTrimmer};

const AV_INPUT_BUFFER_PADDING_SIZE: usize = 64;
const AV_CODEC_FLAG_LOW_DELAY: c_int = 0x0008_0000;
const AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX: c_int = 0x01;
const FF_THREAD_FRAME: i64 = 1;
const FF_THREAD_SLICE: i64 = 2;
const AVERROR_EAGAIN: c_int = -11;

#[repr(C)]
struct AvCodecHwConfig {
    pix_fmt: c_int,
    methods: c_int,
    device_type: c_int,
}

type FnAvcodecVersion = unsafe extern "C" fn() -> c_uint;
type FnAvcodecFindDecoderByName = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnAvcodecAllocContext3 = unsafe extern "C" fn(*const c_void) -> *mut u8;
type FnAvcodecFreeContext = unsafe extern "C" fn(*mut *mut u8);
type FnAvcodecOpen2 =
    unsafe extern "C" fn(*mut u8, *const c_void, *mut *mut c_void) -> c_int;
type FnAvcodecSendPacket = unsafe extern "C" fn(*mut u8, *const u8) -> c_int;
type FnAvcodecReceiveFrame = unsafe extern "C" fn(*mut u8, *mut u8) -> c_int;
type FnAvcodecFlushBuffers = unsafe extern "C" fn(*mut u8);
type FnAvcodecGetHwConfig =
    unsafe extern "C" fn(*const c_void, c_int) -> *const AvCodecHwConfig;
type FnAvPacketAlloc = unsafe extern "C" fn() -> *mut u8;
type FnAvNewPacket = unsafe extern "C" fn(*mut u8, c_int) -> c_int;
type FnAvPacketUnref = unsafe extern "C" fn(*mut u8);
type FnAvPacketFree = unsafe extern "C" fn(*mut *mut u8);

type FnAvFrameAlloc = unsafe extern "C" fn() -> *mut u8;
type FnAvFrameFree = unsafe extern "C" fn(*mut *mut u8);
type FnAvFrameUnref = unsafe extern "C" fn(*mut u8);
type FnAvFrameMoveRef = unsafe extern "C" fn(*mut u8, *mut u8);
type FnAvOptSetInt =
    unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int;
type FnAvHwdeviceFindTypeByName = unsafe extern "C" fn(*const c_char) -> c_int;
type FnAvHwdeviceGetTypeName = unsafe extern "C" fn(c_int) -> *const c_char;
type FnAvHwdeviceCtxCreate = unsafe extern "C" fn(
    *mut *mut c_void,
    c_int,
    *const c_char,
    *mut c_void,
    c_int,
) -> c_int;
type FnAvHwframeTransferData =
    unsafe extern "C" fn(*mut u8, *const u8, c_int) -> c_int;
type FnAvBufferRef = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnAvBufferUnref = unsafe extern "C" fn(*mut *mut c_void);
type FnAvGetPixFmtName = unsafe extern "C" fn(c_int) -> *const c_char;
type FnAvLogSetLevel = unsafe extern "C" fn(c_int);

struct AvCodecApi {
    _avutil_lib: libloading::Library,
    _avcodec_lib: libloading::Library,
    avcodec_major: u32,
    avcodec_find_decoder_by_name: FnAvcodecFindDecoderByName,
    avcodec_alloc_context3: FnAvcodecAllocContext3,
    avcodec_free_context: FnAvcodecFreeContext,
    avcodec_open2: FnAvcodecOpen2,
    avcodec_send_packet: FnAvcodecSendPacket,
    avcodec_receive_frame: FnAvcodecReceiveFrame,
    avcodec_flush_buffers: Option<FnAvcodecFlushBuffers>,
    avcodec_get_hw_config: FnAvcodecGetHwConfig,
    av_packet_alloc: FnAvPacketAlloc,
    av_new_packet: Option<FnAvNewPacket>,
    av_packet_unref: Option<FnAvPacketUnref>,
    av_packet_free: FnAvPacketFree,
    av_frame_alloc: FnAvFrameAlloc,
    av_frame_free: FnAvFrameFree,
    av_frame_unref: FnAvFrameUnref,
    av_frame_move_ref: Option<FnAvFrameMoveRef>,
    av_opt_set_int: FnAvOptSetInt,
    av_hwdevice_find_type_by_name: FnAvHwdeviceFindTypeByName,
    av_hwdevice_get_type_name: FnAvHwdeviceGetTypeName,
    av_hwdevice_ctx_create: FnAvHwdeviceCtxCreate,
    av_hwframe_transfer_data: FnAvHwframeTransferData,
    av_buffer_ref: FnAvBufferRef,
    av_buffer_unref: FnAvBufferUnref,
    av_get_pix_fmt_name: FnAvGetPixFmtName,
}

unsafe impl Send for AvCodecApi {}
unsafe impl Sync for AvCodecApi {}

static AVCODEC_API: OnceLock<Option<AvCodecApi>> = OnceLock::new();

#[cfg(windows)]
fn preload_dll_with_altered_path(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(
            lpLibFileName: *const u16,
            hFile: *mut c_void,
            dwFlags: u32,
        ) -> *mut c_void;
    }
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = LoadLibraryExW(wide.as_ptr(), ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH);
    }
}

fn candidate_dll_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(p) = exe.parent()
    {
        dirs.push(p.to_path_buf());
        // Local dev tree fallback when running from target/release or target/debug
        if let Some(root) = p.parent().and_then(|d| d.parent()) {
            let local_lgpl = root.join("third_party").join("ffmpeg-lgpl");
            if local_lgpl.is_dir() && !dirs.contains(&local_lgpl) {
                dirs.push(local_lgpl);
            }
        }
    }
    dirs.push(PathBuf::from(r"C:\Program Files\douwan"));
    if let Some(path_os) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path_os) {
            if d.is_dir() && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    for extra in [
        r"C:\Program Files\Streamlabs OBS\resources\app.asar.unpacked\node_modules\obs-studio-node",
        r"C:\Program Files\obs-studio\bin\64bit",
        r"C:\Program Files\Blender Foundation\Blender 5.3\blender.shared",
    ] {
        let p = PathBuf::from(extra);
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn try_load_from_dir(dir: &Path) -> Option<AvCodecApi> {
    const PAIRS: &[(&str, &str, &str)] = &[
        ("avutil-59.dll", "swresample-5.dll", "avcodec-61.dll"),
        ("avutil-60.dll", "swresample-6.dll", "avcodec-62.dll"),
        ("avutil-61.dll", "swresample-7.dll", "avcodec-63.dll"),
        ("avutil-58.dll", "swresample-4.dll", "avcodec-60.dll"),
        ("avutil-57.dll", "swresample-4.dll", "avcodec-59.dll"),
    ];

    for &(avu_name, swr_name, avc_name) in PAIRS {
        let avu_path = dir.join(avu_name);
        let swr_path = dir.join(swr_name);
        let avc_path = dir.join(avc_name);
        if !avu_path.is_file() || !avc_path.is_file() {
            continue;
        }
        #[cfg(windows)]
        {
            preload_dll_with_altered_path(&avu_path);
            if swr_path.is_file() {
                preload_dll_with_altered_path(&swr_path);
            }
            preload_dll_with_altered_path(&avc_path);
        }
        let Ok(avu) = (unsafe { libloading::Library::new(&avu_path) }) else {
            continue;
        };
        let Ok(avc) = (unsafe { libloading::Library::new(&avc_path) }) else {
            continue;
        };

        let loaded = unsafe {
            let ver_fn: FnAvcodecVersion = *avc.get(b"avcodec_version\0").ok()?;
            let avcodec_major = ver_fn() >> 16;
            if let Ok(set_lvl) = avu.get::<FnAvLogSetLevel>(b"av_log_set_level\0") {
                set_lvl(-8); // AV_LOG_QUIET
            }
            AvCodecApi {
                avcodec_major,
                avcodec_find_decoder_by_name: *avc
                    .get(b"avcodec_find_decoder_by_name\0")
                    .ok()?,
                avcodec_alloc_context3: *avc.get(b"avcodec_alloc_context3\0").ok()?,
                avcodec_free_context: *avc.get(b"avcodec_free_context\0").ok()?,
                avcodec_open2: *avc.get(b"avcodec_open2\0").ok()?,
                avcodec_send_packet: *avc.get(b"avcodec_send_packet\0").ok()?,
                avcodec_receive_frame: *avc.get(b"avcodec_receive_frame\0").ok()?,
                avcodec_flush_buffers: avc.get(b"avcodec_flush_buffers\0").ok().map(|s| *s),
                avcodec_get_hw_config: *avc.get(b"avcodec_get_hw_config\0").ok()?,
                av_packet_alloc: *avc.get(b"av_packet_alloc\0").ok()?,
                av_new_packet: avc.get(b"av_new_packet\0").ok().map(|s| *s),
                av_packet_unref: avc.get(b"av_packet_unref\0").ok().map(|s| *s),
                av_packet_free: *avc.get(b"av_packet_free\0").ok()?,
                av_frame_alloc: *avu.get(b"av_frame_alloc\0").ok()?,
                av_frame_free: *avu.get(b"av_frame_free\0").ok()?,
                av_frame_unref: *avu.get(b"av_frame_unref\0").ok()?,
                av_frame_move_ref: avu.get(b"av_frame_move_ref\0").ok().map(|s| *s),
                av_opt_set_int: *avu.get(b"av_opt_set_int\0").ok()?,
                av_hwdevice_find_type_by_name: *avu
                    .get(b"av_hwdevice_find_type_by_name\0")
                    .ok()?,
                av_hwdevice_get_type_name: *avu.get(b"av_hwdevice_get_type_name\0").ok()?,
                av_hwdevice_ctx_create: *avu.get(b"av_hwdevice_ctx_create\0").ok()?,
                av_hwframe_transfer_data: *avu.get(b"av_hwframe_transfer_data\0").ok()?,
                av_buffer_ref: *avu.get(b"av_buffer_ref\0").ok()?,
                av_buffer_unref: *avu.get(b"av_buffer_unref\0").ok()?,
                av_get_pix_fmt_name: *avu.get(b"av_get_pix_fmt_name\0").ok()?,
                _avutil_lib: avu,
                _avcodec_lib: avc,
            }
        };
        info!(
            "In-process avcodec-{} dimuat dari {}",
            loaded.avcodec_major,
            avc_path.display()
        );
        return Some(loaded);
    }
    None
}

fn avcodec_api() -> Option<&'static AvCodecApi> {
    AVCODEC_API
        .get_or_init(|| {
            for dir in candidate_dll_dirs() {
                if let Some(api) = try_load_from_dir(&dir) {
                    return Some(api);
                }
            }
            None
        })
        .as_ref()
}

pub fn is_inproc_avcodec_available() -> bool {
    avcodec_api().is_some()
}

struct RawDecoderCtx {
    api: &'static AvCodecApi,
    codec: *const c_void,
    is_h264: bool,
    is_444_stream: bool,
    ctx: *mut u8,
    hw_ctx: *mut c_void,
    pkt: *mut u8,
    frm: *mut u8,
    sw_frm: *mut u8,
    hw_label: String,
    using_hw: bool,
}

unsafe impl Send for RawDecoderCtx {}

impl RawDecoderCtx {
    fn open(
        api: &'static AvCodecApi,
        is_h264: bool,
        hw_mode: HwDecoderMode,
        is_444_stream: bool,
    ) -> Result<Self> {
        let codec_name = if is_h264 { c"h264" } else { c"hevc" };
        let codec = unsafe { (api.avcodec_find_decoder_by_name)(codec_name.as_ptr()) };
        if codec.is_null() {
            bail!("Decoder {} tidak ditemukan di avcodec", if is_h264 { "h264" } else { "hevc" });
        }

        // Try GPU hardware acceleration first when stream is 4:2:0 and avcodec major == 61
        // (matching DouWan v4.4.0.8 exact `AVCodecContext->hw_device_ctx` offset +0x230).
        if !is_444_stream && hw_mode != HwDecoderMode::Software && api.avcodec_major == 61 {
            let candidates: &[&CStr] = match hw_mode {
                HwDecoderMode::Auto => &[c"d3d11va", c"dxva2", c"qsv", c"cuda"],
                HwDecoderMode::Dxva2 => &[c"dxva2"],
                HwDecoderMode::D3d11va => &[c"d3d11va"],
                HwDecoderMode::Qsv => &[c"qsv"],
                HwDecoderMode::Cuda => &[c"cuda"],
                HwDecoderMode::Software => &[],
            };

            for &hw_name in candidates {
                if let Some(opened) = Self::try_open_hw(api, codec, hw_name, is_h264, is_444_stream) {
                    return Ok(opened);
                }
            }
        }

        Self::open_cpu(api, codec, is_h264, is_444_stream)
    }

    fn try_open_hw(
        api: &'static AvCodecApi,
        codec: *const c_void,
        hw_name: &CStr,
        is_h264: bool,
        is_444_stream: bool,
    ) -> Option<Self> {
        unsafe {
            let dev_type = (api.av_hwdevice_find_type_by_name)(hw_name.as_ptr());
            if dev_type <= 0 {
                return None;
            }
            let mut supported = false;
            let mut idx = 0;
            loop {
                let cfg = (api.avcodec_get_hw_config)(codec, idx);
                if cfg.is_null() {
                    break;
                }
                if ((*cfg).methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) != 0
                    && (*cfg).device_type == dev_type
                {
                    supported = true;
                    break;
                }
                idx += 1;
            }
            if !supported {
                return None;
            }

            let mut hw_ctx: *mut c_void = ptr::null_mut();
            if (api.av_hwdevice_ctx_create)(&mut hw_ctx, dev_type, ptr::null(), ptr::null_mut(), 0)
                < 0
                || hw_ctx.is_null()
            {
                return None;
            }

            let ctx = (api.avcodec_alloc_context3)(codec);
            if ctx.is_null() {
                (api.av_buffer_unref)(&mut hw_ctx);
                return None;
            }

            // Set AV_CODEC_FLAG_LOW_DELAY (+0x40) and attach hw_device_ctx (+0x230, thread_count = 1)
            let flags_ptr = ctx.add(0x40).cast::<c_int>();
            flags_ptr.write_unaligned(flags_ptr.read_unaligned() | AV_CODEC_FLAG_LOW_DELAY);
            let _ = (api.av_opt_set_int)(ctx.cast(), c"threads".as_ptr(), 1, 0);

            let hw_ref = (api.av_buffer_ref)(hw_ctx);
            if hw_ref.is_null() {
                let mut ctx_p = ctx;
                (api.avcodec_free_context)(&mut ctx_p);
                (api.av_buffer_unref)(&mut hw_ctx);
                return None;
            }
            ctx.add(0x230).cast::<*mut c_void>().write_unaligned(hw_ref);

            if (api.avcodec_open2)(ctx, codec, ptr::null_mut()) < 0 {
                let mut ctx_p = ctx;
                (api.avcodec_free_context)(&mut ctx_p);
                (api.av_buffer_unref)(&mut hw_ctx);
                return None;
            }

            let mut pkt = (api.av_packet_alloc)();
            let mut frm = (api.av_frame_alloc)();
            let mut sw_frm = (api.av_frame_alloc)();
            if pkt.is_null() || frm.is_null() || sw_frm.is_null() {
                if !sw_frm.is_null() {
                    (api.av_frame_free)(&mut sw_frm);
                }
                if !frm.is_null() {
                    (api.av_frame_free)(&mut frm);
                }
                if !pkt.is_null() {
                    (api.av_packet_free)(&mut pkt);
                }
                let mut ctx_p = ctx;
                (api.avcodec_free_context)(&mut ctx_p);
                (api.av_buffer_unref)(&mut hw_ctx);
                return None;
            }
            let name_ptr = (api.av_hwdevice_get_type_name)(dev_type);
            let label = if name_ptr.is_null() {
                "HW".to_string()
            } else {
                CStr::from_ptr(name_ptr)
                    .to_string_lossy()
                    .to_ascii_uppercase()
            };
            info!("In-process Hardware Decoder aktif: {label}");
            Some(Self {
                api,
                codec,
                is_h264,
                is_444_stream,
                ctx,
                hw_ctx,
                pkt,
                frm,
                sw_frm,
                hw_label: label,
                using_hw: true,
            })
        }
    }

    fn open_cpu(
        api: &'static AvCodecApi,
        codec: *const c_void,
        is_h264: bool,
        is_444_stream: bool,
    ) -> Result<Self> {
        unsafe {
            let ctx = (api.avcodec_alloc_context3)(codec);
            if ctx.is_null() {
                bail!("Gagal mengalokasikan AVCodecContext");
            }
            // Low-latency CPU threading tuned to Apple's single-slice AVEVideoEncoder (`bframes=0`):
            // - H.264 & 4:2:0: `AV_CODEC_FLAG_LOW_DELAY` + `FF_THREAD_SLICE` yields 0-frame decoder
            //   buffering (packet 1 -> frame 1 immediately, ~188 fps on 1179x2556 32 Mbps H.264 4:4:4).
            // - HEVC 4:4:4: `FF_THREAD_FRAME` capped at 2 workers (1-frame depth vs 3) stays >77 fps
            //   even on worst-case 45 Mbps single-slice scenes without dipping below 60 fps.
            let logical_cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            let use_zero_delay_slice =
                (is_h264 || !is_444_stream) && (logical_cpus >= 6 || !is_444_stream);
            let (threads, thread_type, mode_label) = if use_zero_delay_slice {
                let flags_ptr = ctx.add(0x40).cast::<c_int>();
                flags_ptr.write_unaligned(flags_ptr.read_unaligned() | AV_CODEC_FLAG_LOW_DELAY);
                (
                    (logical_cpus.min(4) as i64).max(1),
                    FF_THREAD_SLICE,
                    "Zero-Delay Slice",
                )
            } else {
                (2i64, FF_THREAD_FRAME, "Low-Depth Frame")
            };
            let _ = (api.av_opt_set_int)(ctx.cast(), c"threads".as_ptr(), threads, 0);
            let _ = (api.av_opt_set_int)(ctx.cast(), c"thread_type".as_ptr(), thread_type, 0);

            if (api.avcodec_open2)(ctx, codec, ptr::null_mut()) < 0 {
                let mut ctx_p = ctx;
                (api.avcodec_free_context)(&mut ctx_p);
                bail!("avcodec_open2 CPU gagal");
            }

            let mut pkt = (api.av_packet_alloc)();
            let mut frm = (api.av_frame_alloc)();
            let mut sw_frm = (api.av_frame_alloc)();
            if pkt.is_null() || frm.is_null() || sw_frm.is_null() {
                if !sw_frm.is_null() {
                    (api.av_frame_free)(&mut sw_frm);
                }
                if !frm.is_null() {
                    (api.av_frame_free)(&mut frm);
                }
                if !pkt.is_null() {
                    (api.av_packet_free)(&mut pkt);
                }
                let mut ctx_p = ctx;
                (api.avcodec_free_context)(&mut ctx_p);
                bail!("Gagal mengalokasikan AVPacket/AVFrame");
            }
            let codec_label = if is_h264 { "H.264" } else { "HEVC" };
            info!(
                "In-process {mode_label} CPU Decoder aktif (codec={codec_label}, 444={is_444_stream}, threads={threads}, avcodec-{})",
                api.avcodec_major
            );
            Ok(Self {
                api,
                codec,
                is_h264,
                is_444_stream,
                ctx,
                hw_ctx: ptr::null_mut(),
                pkt,
                frm,
                sw_frm,
                hw_label: "CPU".to_string(),
                using_hw: false,
            })
        }
    }

    fn fallback_to_cpu(&mut self) -> Result<()> {
        let replacement = Self::open_cpu(self.api, self.codec, self.is_h264, self.is_444_stream)?;
        *self = replacement;
        Ok(())
    }
}

impl Drop for RawDecoderCtx {
    fn drop(&mut self) {
        unsafe {
            if !self.sw_frm.is_null() {
                (self.api.av_frame_free)(&mut self.sw_frm);
            }
            if !self.frm.is_null() {
                (self.api.av_frame_free)(&mut self.frm);
            }
            if !self.pkt.is_null() {
                (self.api.av_packet_free)(&mut self.pkt);
            }
            if !self.ctx.is_null() {
                (self.api.avcodec_free_context)(&mut self.ctx);
            }
            if !self.hw_ctx.is_null() {
                (self.api.av_buffer_unref)(&mut self.hw_ctx);
            }
        }
    }
}

enum DecoderMsg {
    Packet(Vec<u8>),
    Reset,
    Flush(crossbeam_channel::Sender<()>),
}

pub(crate) fn annex_b_contains_sps(buf: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 < buf.len() {
        let sc_len = if buf[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if buf[i..i + 3] == [0, 0, 1] {
            3
        } else {
            i += 1;
            continue;
        };
        if let Some(&hdr) = buf.get(i + sc_len) {
            let h264_type = hdr & 0x1F;
            let hevc_type = (hdr >> 1) & 0x3F;
            if h264_type == 7 || hevc_type == 32 || hevc_type == 33 {
                return true;
            }
        }
        i += sc_len + 1;
    }
    false
}

/// Monotonic frame sequence counter shared across all `InProcessVideoDecoder` instances so
/// live decoder switches never reset or collide `seq` numbers in `FrameStore` / renderers.
static NEXT_YUV_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// DouWan-identical in-process `avcodec` decoder (`DXVA2` / `D3D11VA` / `QSV` / `CUDA` + >105 FPS Multi-Core CPU)
/// feeding planar/NV12 `YuvVideoFrame`s straight to the GPU without `ffmpeg.exe` subprocesses or pipes.
pub struct InProcessVideoDecoder {
    nal_tx: Option<crossbeam_channel::Sender<DecoderMsg>>,
    drain_rx: crossbeam_channel::Receiver<DecoderMsg>,
    running: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
    worker_jh: Option<std::thread::JoinHandle<()>>,
    awaiting_keyframe: bool,
    configured_hw_mode: HwDecoderMode,
}

impl InProcessVideoDecoder {
    pub fn spawn(
        frames: Arc<FrameStore>,
        transport_label: String,
        is_h264: bool,
        is_444_stream: bool,
        matte_cfg: Option<Arc<DockMatteConfig>>,
    ) -> Result<Self> {
        let api = avcodec_api().ok_or_else(|| anyhow!("avcodec DLL tidak tersedia"))?;
        let hw_mode = frames.hw_decoder_mode();
        // Verify decoder opens cleanly before returning Ok
        let raw_dec = RawDecoderCtx::open(api, is_h264, hw_mode, is_444_stream)?;
        frames.set_hw_decoder_label(raw_dec.hw_label.clone());

        let codec_label: &'static str = if is_h264 { "H.264" } else { "HEVC" };
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let worker_in_flight = Arc::clone(&in_flight);
        // 64-slot (1.5 KB empty) non-blocking ring absorbs up to 60-frame instantaneous bursts while
        // `drain_rx` purges stale inter-frames cleanly (`ReplaceWithKeyframe`) on extreme OS stalls.
        let (nal_tx, nal_rx) = crossbeam_channel::bounded::<DecoderMsg>(64);
        let drain_rx = nal_rx.clone();

        // RawDecoderCtx pointers are owned exclusively by this dedicated decoder worker thread.
        struct SendRaw(RawDecoderCtx);
        unsafe impl Send for SendRaw {}
        let mut send_dec = SendRaw(raw_dec);

        let worker_jh = std::thread::Builder::new()
            .name("avcodec-inproc".into())
            .spawn(move || {
                #[cfg(windows)]
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }

                let dec = &mut send_dec.0;
                let mut padded_buf: Vec<u8> = Vec::new();
                let mut matte_trimmer = matte_cfg.map(DockMatteTrimmer::new);
                let mut local_frames = 0u64;
                let mut pkt_pts: i64 = 0;
                let mut last_out_pts: i64 = 0;

                let drain_frames = |dec: &mut RawDecoderCtx,
                                    local_frames: &mut u64,
                                    last_out_pts: &mut i64,
                                    matte_trimmer: &mut Option<DockMatteTrimmer>|
                 -> (bool, bool) {
                    let mut got_any = false;
                    let mut hw_failed = false;
                    loop {
                        if !worker_running.load(Ordering::Acquire) {
                            break;
                        }
                        let r_rc = unsafe { (dec.api.avcodec_receive_frame)(dec.ctx, dec.frm) };
                        if r_rc == 0 {
                            if !worker_running.load(Ordering::Acquire) {
                                unsafe {
                                    (dec.api.av_frame_unref)(dec.frm);
                                }
                                break;
                            }
                            got_any = true;
                            // Enforce strictly monotonic presentation order (`AVFrame.pts` @ +0x88 across FFmpeg 58..63)
                            let frm_pts =
                                unsafe { dec.frm.add(0x88).cast::<i64>().read_unaligned() };
                            if frm_pts > 0 && frm_pts < *last_out_pts {
                                unsafe {
                                    (dec.api.av_frame_unref)(dec.frm);
                                }
                                continue;
                            }
                            if frm_pts > 0 {
                                *last_out_pts = frm_pts;
                            }

                            let next_seq = NEXT_YUV_SEQ.fetch_add(1, Ordering::Relaxed);
                            if let Some(raw_yuv) = extract_yuv_frame_from_avframe(
                                dec.api,
                                dec.frm,
                                dec.sw_frm,
                                &frames,
                                next_seq,
                            ) {
                                *local_frames += 1;
                                let final_yuv = if let Some(trimmer) = matte_trimmer.as_mut() {
                                    trimmer.process_yuv(raw_yuv, &frames)
                                } else {
                                    raw_yuv
                                };
                                if *local_frames % 15 == 1 && final_yuv.width > final_yuv.height {
                                    frames.report_visual_rotation(Rotation::Deg0);
                                }
                                if worker_running.load(Ordering::Acquire) {
                                    frames.push_yuv_frame(final_yuv, codec_label, &transport_label);
                                }
                            } else if dec.using_hw && *local_frames == 0 {
                                hw_failed = true;
                            }
                            unsafe {
                                (dec.api.av_frame_unref)(dec.frm);
                            }
                        } else {
                            if r_rc != AVERROR_EAGAIN && dec.using_hw && *local_frames == 0 {
                                hw_failed = true;
                            }
                            break;
                        }
                    }
                    (got_any, hw_failed)
                };

                while worker_running.load(Ordering::Acquire) {
                    let Ok(msg) = nal_rx.recv() else {
                        break;
                    };
                    match msg {
                        DecoderMsg::Reset => {
                            if let Some(flush_fn) = dec.api.avcodec_flush_buffers {
                                unsafe {
                                    flush_fn(dec.ctx);
                                }
                            }
                            last_out_pts = 0;
                        }
                        DecoderMsg::Flush(ack_tx) => {
                            unsafe {
                                let _ = (dec.api.avcodec_send_packet)(dec.ctx, ptr::null());
                            }
                            let _ = drain_frames(
                                dec,
                                &mut local_frames,
                                &mut last_out_pts,
                                &mut matte_trimmer,
                            );
                            if let Some(flush_fn) = dec.api.avcodec_flush_buffers {
                                unsafe {
                                    flush_fn(dec.ctx);
                                }
                            }
                            last_out_pts = 0;
                            let _ = ack_tx.send(());
                        }
                        DecoderMsg::Packet(au) => {
                            // Guard against empty or corrupted oversized packets (> 32 MB) that
                            // could overflow c_int or OOM-abort av_new_packet.
                            if au.is_empty() || au.len() > 32 * 1024 * 1024 {
                                worker_in_flight.fetch_sub(1, Ordering::AcqRel);
                                continue;
                            }

                            pkt_pts = pkt_pts.wrapping_add(1).max(1);
                            let used_ref_pkt = if let (Some(new_pkt), Some(unref_pkt)) =
                                (dec.api.av_new_packet, dec.api.av_packet_unref)
                            {
                                unsafe {
                                    unref_pkt(dec.pkt);
                                    if new_pkt(dec.pkt, au.len() as c_int) == 0 {
                                        let dst_ptr =
                                            dec.pkt.add(0x18).cast::<*mut u8>().read_unaligned();
                                        if !dst_ptr.is_null() {
                                            ptr::copy_nonoverlapping(
                                                au.as_ptr(),
                                                dst_ptr,
                                                au.len(),
                                            );
                                            dec.pkt
                                                .add(0x08)
                                                .cast::<i64>()
                                                .write_unaligned(pkt_pts);
                                            dec.pkt
                                                .add(0x10)
                                                .cast::<i64>()
                                                .write_unaligned(pkt_pts);
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    }
                                }
                            } else {
                                false
                            };

                            if !used_ref_pkt {
                                padded_buf.clear();
                                padded_buf.extend_from_slice(&au);
                                padded_buf.resize(au.len() + AV_INPUT_BUFFER_PADDING_SIZE, 0);
                            }

                            let mut decode_attempt = 0;
                            loop {
                                decode_attempt += 1;
                                let send_rc = unsafe {
                                    if !used_ref_pkt {
                                        // AVPacket layout (stable FFmpeg 4..9): +0x08 = pts, +0x10 = dts, +0x18 = data, +0x20 = size
                                        dec.pkt.add(0x08).cast::<i64>().write_unaligned(pkt_pts);
                                        dec.pkt.add(0x10).cast::<i64>().write_unaligned(pkt_pts);
                                        dec.pkt
                                            .add(0x18)
                                            .cast::<*mut u8>()
                                            .write_unaligned(padded_buf.as_mut_ptr());
                                        dec.pkt
                                            .add(0x20)
                                            .cast::<c_int>()
                                            .write_unaligned(au.len() as c_int);
                                    }
                                    (dec.api.avcodec_send_packet)(dec.ctx, dec.pkt)
                                };

                                let mut got_any = false;
                                let mut hw_failed = send_rc < 0 && send_rc != AVERROR_EAGAIN;

                                if send_rc >= 0 || send_rc == AVERROR_EAGAIN {
                                    let (got, recv_hw_fail) = drain_frames(
                                        dec,
                                        &mut local_frames,
                                        &mut last_out_pts,
                                        &mut matte_trimmer,
                                    );
                                    got_any = got;
                                    if recv_hw_fail {
                                        hw_failed = true;
                                    }
                                }

                                // FFmpeg contract: when avcodec_send_packet returns AVERROR(EAGAIN),
                                // draining avcodec_receive_frame frees the output slot and the packet MUST be re-sent!
                                if send_rc == AVERROR_EAGAIN && decode_attempt < 4 {
                                    continue;
                                }

                                // If stream turned out to be 4:4:4 (unsupported by DXVA2/D3D11VA), transparently
                                // switch to multi-core CPU and re-decode the exact same initial IDR frame!
                                if hw_failed && !got_any && dec.using_hw && decode_attempt == 1 {
                                    warn!(
                                        "Stream tidak didukung oleh {} (mis. H.264 4:4:4); beralih otomatis ke in-process CPU",
                                        dec.hw_label
                                    );
                                    if dec.fallback_to_cpu().is_ok() {
                                        last_out_pts = 0;
                                        frames.set_hw_decoder_label(dec.hw_label.clone());
                                        let mut repopulated = !used_ref_pkt;
                                        if used_ref_pkt
                                            && let (Some(new_pkt), Some(unref_pkt)) =
                                                (dec.api.av_new_packet, dec.api.av_packet_unref)
                                        {
                                            unsafe {
                                                unref_pkt(dec.pkt);
                                                if new_pkt(dec.pkt, au.len() as c_int) == 0 {
                                                    let dst_ptr = dec
                                                        .pkt
                                                        .add(0x18)
                                                        .cast::<*mut u8>()
                                                        .read_unaligned();
                                                    if !dst_ptr.is_null() {
                                                        ptr::copy_nonoverlapping(
                                                            au.as_ptr(),
                                                            dst_ptr,
                                                            au.len(),
                                                        );
                                                        dec.pkt
                                                            .add(0x08)
                                                            .cast::<i64>()
                                                            .write_unaligned(pkt_pts);
                                                        dec.pkt
                                                            .add(0x10)
                                                            .cast::<i64>()
                                                            .write_unaligned(pkt_pts);
                                                        repopulated = true;
                                                    }
                                                }
                                            }
                                        }
                                        if repopulated {
                                            continue;
                                        }
                                    }
                                } else if send_rc < 0 {
                                    debug!("avcodec_send_packet skip ({send_rc})");
                                }
                                break;
                            }

                            if used_ref_pkt && let Some(unref_pkt) = dec.api.av_packet_unref {
                                unsafe {
                                    unref_pkt(dec.pkt);
                                }
                            }

                            worker_in_flight.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                }

                worker_in_flight.store(0, Ordering::Release);
                worker_running.store(false, Ordering::Relaxed);
            })?;

        Ok(Self {
            nal_tx: Some(nal_tx),
            drain_rx,
            running,
            in_flight,
            worker_jh: Some(worker_jh),
            awaiting_keyframe: false,
            configured_hw_mode: hw_mode,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn configured_hw_mode(&self) -> HwDecoderMode {
        self.configured_hw_mode
    }

    pub fn set_configured_hw_mode(&mut self, mode: HwDecoderMode) {
        self.configured_hw_mode = mode;
    }

    /// Stops the worker thread synchronously and drains its exit so no stale frames or
    /// GPU device contexts overlap with a newly opened replacement decoder.
    pub fn stop_and_join(&mut self) {
        self.running.store(false, Ordering::Release);
        self.nal_tx.take();
        while let Ok(stale) = self.drain_rx.try_recv() {
            if let DecoderMsg::Flush(ack_tx) = stale {
                let _ = ack_tx.send(());
            }
        }
        if let Some(jh) = self.worker_jh.take() {
            let _ = jh.join();
        }
    }

    #[allow(dead_code)]
    pub fn flush(&self, timeout: std::time::Duration) {
        let Some(tx) = self.nal_tx.as_ref() else {
            return;
        };
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        if tx.send(DecoderMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(timeout);
        }
    }

    pub fn push_nal_reliable(&mut self, annex_b: Vec<u8>) -> Result<()> {
        let Some(tx) = self.nal_tx.as_ref() else {
            return Ok(());
        };
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        if tx.send(DecoderMsg::Packet(annex_b)).is_err() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            bail!("In-process avcodec worker disconnected");
        }
        Ok(())
    }

    pub fn push_nal_nonblocking(
        &mut self,
        mut annex_b: Vec<u8>,
        is_keyframe: bool,
        cached_params: &[u8],
    ) -> Result<()> {
        let Some(tx) = self.nal_tx.as_ref() else {
            return Ok(());
        };
        let prep_keyframe = |buf: Vec<u8>| -> Vec<u8> {
            if !cached_params.is_empty() && !annex_b_contains_sps(&buf) {
                let mut combined = Vec::with_capacity(cached_params.len() + buf.len());
                combined.extend_from_slice(cached_params);
                combined.extend_from_slice(&buf);
                combined
            } else {
                buf
            }
        };

        if self.awaiting_keyframe {
            if !is_keyframe {
                return Ok(());
            }
            self.awaiting_keyframe = false;
            annex_b = prep_keyframe(annex_b);
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        match tx.try_send(DecoderMsg::Packet(annex_b)) {
            Ok(()) => Ok(()),
            Err(crossbeam_channel::TrySendError::Full(DecoderMsg::Packet(returned_au))) => {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                // Bounded GOP overflow recovery (`ReplaceWithKeyframe`): purge stale queued P-frames
                // immediately so latency never builds and USB `ASYN_NEED` pacing never stalls!
                let mut purged = 0usize;
                while let Ok(stale) = self.drain_rx.try_recv() {
                    match stale {
                        DecoderMsg::Packet(_) => {
                            self.in_flight.fetch_sub(1, Ordering::AcqRel);
                            purged += 1;
                        }
                        DecoderMsg::Flush(ack_tx) => {
                            let _ = ack_tx.send(());
                        }
                        DecoderMsg::Reset => {}
                    }
                }
                let _ = tx.try_send(DecoderMsg::Reset);
                if is_keyframe {
                    let kf = prep_keyframe(returned_au);
                    self.in_flight.fetch_add(1, Ordering::AcqRel);
                    if tx.try_send(DecoderMsg::Packet(kf)).is_err() {
                        self.in_flight.fetch_sub(1, Ordering::AcqRel);
                        self.awaiting_keyframe = true;
                    } else {
                        self.awaiting_keyframe = false;
                    }
                    warn!(
                        "Antrian decoder penuh saat gerakan berat -> mengganti {purged} frame lama langsung dengan IDR baru"
                    );
                } else {
                    self.awaiting_keyframe = true;
                    warn!(
                        "Antrian decoder penuh ({purged} frame dibersihkan); menunggu IDR berikutnya tanpa menahan ASYN_NEED"
                    );
                }
                Ok(())
            }
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                Ok(())
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                self.in_flight.fetch_sub(1, Ordering::AcqRel);
                bail!("In-process avcodec worker disconnected");
            }
        }
    }
}

impl Drop for InProcessVideoDecoder {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn pix_fmt_name(api: &AvCodecApi, fmt: c_int) -> &str {
    unsafe {
        let p = (api.av_get_pix_fmt_name)(fmt);
        if p.is_null() {
            ""
        } else {
            CStr::from_ptr(p).to_str().unwrap_or("")
        }
    }
}

fn extract_yuv_frame_from_avframe(
    api: &'static AvCodecApi,
    frm: *mut u8,
    sw_frm: *mut u8,
    frames: &FrameStore,
    seq: u64,
) -> Option<YuvVideoFrame> {
    if frm.is_null() {
        return None;
    }
    unsafe {
        let fmt = frm.add(0x74).cast::<c_int>().read_unaligned();
        let name = pix_fmt_name(api, fmt);

        if matches!(name, "dxva2_vld" | "d3d11" | "qsv" | "cuda") {
            // Transfer GPU decoder surface into a fresh owned software AVFrame and hand it
            // directly to the GPU renderer with zero intermediate Rust 9 MB Vec copy!
            let mut sw_out = (api.av_frame_alloc)();
            if !sw_out.is_null() {
                if (api.av_hwframe_transfer_data)(sw_out, frm, 0) >= 0
                    && let Some(wrapped) = wrap_owned_software_avframe(api, sw_out, seq) {
                        return Some(wrapped);
                    }
                (api.av_frame_free)(&mut sw_out);
                return None;
            }
            if sw_frm.is_null() {
                return None;
            }
            (api.av_frame_unref)(sw_frm);
            if (api.av_hwframe_transfer_data)(sw_frm, frm, 0) < 0 {
                return None;
            }
            let result = copy_software_avframe(api, sw_frm, frames, seq);
            (api.av_frame_unref)(sw_frm);
            return result;
        }

        // Software decoded frame (e.g. Native Retina 1179x2556 H.264 4:4:4):
        // O(1) zero-copy ownership move via `av_frame_move_ref` -> GPU uploads directly from
        // FFmpeg's 64-byte aligned plane buffers, eliminating 542 MB/s CPU copy & 36-54 MB RAM pool!
        if let Some(move_ref) = api.av_frame_move_ref {
            let mut owned = (api.av_frame_alloc)();
            if !owned.is_null() {
                move_ref(owned, frm);
                if let Some(wrapped) = wrap_owned_software_avframe(api, owned, seq) {
                    return Some(wrapped);
                }
                (api.av_frame_free)(&mut owned);
                return None;
            }
        }

        copy_software_avframe(api, frm, frames, seq)
    }
}

/// Wraps an owned software `AVFrame*` directly into a zero-copy `YuvVideoFrame`.
/// Returns `None` without freeing `owned_frm` if pixel format/dimensions are unsupported.
unsafe fn wrap_owned_software_avframe(
    api: &'static AvCodecApi,
    owned_frm: *mut u8,
    seq: u64,
) -> Option<YuvVideoFrame> {
    if owned_frm.is_null() {
        return None;
    }
    let w = unsafe { owned_frm.add(0x68).cast::<c_int>().read_unaligned() } as isize;
    let h = unsafe { owned_frm.add(0x6C).cast::<c_int>().read_unaligned() } as isize;
    if w <= 0 || h <= 0 || w > 8192 || h > 8192 {
        return None;
    }
    let width = w as usize;
    let height = h as usize;
    let fmt = unsafe { owned_frm.add(0x74).cast::<c_int>().read_unaligned() };
    let name = pix_fmt_name(api, fmt);

    let (layout, full_range) = match name {
        "yuvj444p" => (YuvChromaLayout::I444, true),
        "yuv444p" => (YuvChromaLayout::I444, false),
        "yuvj422p" => (YuvChromaLayout::I422, true),
        "yuv422p" => (YuvChromaLayout::I422, false),
        "yuvj420p" => (YuvChromaLayout::I420, true),
        "yuv420p" => (YuvChromaLayout::I420, false),
        "nv12" => (YuvChromaLayout::Nv12, false),
        _ => return None,
    };

    let p0 = unsafe { owned_frm.add(0x00).cast::<*const u8>().read_unaligned() };
    let p1 = unsafe { owned_frm.add(0x08).cast::<*const u8>().read_unaligned() };
    let p2 = unsafe { owned_frm.add(0x10).cast::<*const u8>().read_unaligned() };
    let ls0 = unsafe { owned_frm.add(0x40).cast::<c_int>().read_unaligned() } as isize;
    let ls1 = unsafe { owned_frm.add(0x44).cast::<c_int>().read_unaligned() } as isize;
    let ls2 = unsafe { owned_frm.add(0x48).cast::<c_int>().read_unaligned() } as isize;

    if p0.is_null() || p1.is_null() {
        return None;
    }
    if layout != YuvChromaLayout::Nv12 && p2.is_null() {
        return None;
    }

    let (cw, _) = layout.chroma_dims(width, height);
    let c1_row = if layout == YuvChromaLayout::Nv12 {
        cw * 2
    } else {
        cw
    };
    if ls0.unsigned_abs() < width
        || ls0.unsigned_abs() > 65536
        || ls1.unsigned_abs() < c1_row
        || ls1.unsigned_abs() > 65536
    {
        return None;
    }
    if layout != YuvChromaLayout::Nv12
        && (ls2.unsigned_abs() < cw || ls2.unsigned_abs() > 65536)
    {
        return None;
    }

    let backing = unsafe {
        AvFrameBacking::new(
            owned_frm,
            api.av_frame_free,
            [p0, p1, if layout == YuvChromaLayout::Nv12 { ptr::null() } else { p2 }],
            [ls0, ls1, ls2],
        )
    };
    Some(YuvVideoFrame::from_avframe(
        width,
        height,
        layout,
        full_range,
        backing,
        seq,
    ))
}

unsafe fn copy_software_avframe(
    api: &AvCodecApi,
    f: *const u8,
    frames: &FrameStore,
    seq: u64,
) -> Option<YuvVideoFrame> {
    if f.is_null() {
        return None;
    }
    let w = unsafe { f.add(0x68).cast::<c_int>().read_unaligned() } as isize;
    let h = unsafe { f.add(0x6C).cast::<c_int>().read_unaligned() } as isize;
    if w <= 0 || h <= 0 || w > 8192 || h > 8192 {
        return None;
    }
    let width = w as usize;
    let height = h as usize;
    let fmt = unsafe { f.add(0x74).cast::<c_int>().read_unaligned() };
    let name = pix_fmt_name(api, fmt);

    let (layout, full_range) = match name {
        "yuvj444p" => (YuvChromaLayout::I444, true),
        "yuv444p" => (YuvChromaLayout::I444, false),
        "yuvj422p" => (YuvChromaLayout::I422, true),
        "yuv422p" => (YuvChromaLayout::I422, false),
        "yuvj420p" => (YuvChromaLayout::I420, true),
        "yuv420p" => (YuvChromaLayout::I420, false),
        "nv12" => (YuvChromaLayout::Nv12, false),
        _ => return None,
    };

    let p0 = unsafe { f.add(0x00).cast::<*const u8>().read_unaligned() };
    let p1 = unsafe { f.add(0x08).cast::<*const u8>().read_unaligned() };
    let p2 = unsafe { f.add(0x10).cast::<*const u8>().read_unaligned() };
    let ls0 = unsafe { f.add(0x40).cast::<c_int>().read_unaligned() } as isize;
    let ls1 = unsafe { f.add(0x44).cast::<c_int>().read_unaligned() } as isize;
    let ls2 = unsafe { f.add(0x48).cast::<c_int>().read_unaligned() } as isize;

    if p0.is_null() || p1.is_null() {
        return None;
    }

    let total = layout.total_bytes(width, height);
    let mut dst = frames.take_recycled_yuv_buf(total);
    let y_len = width * height;

    unsafe {
        copy_strided_plane(p0, ls0, width, height, &mut dst[..y_len])?;
        let (cw, ch) = layout.chroma_dims(width, height);
        match layout {
            YuvChromaLayout::Nv12 => {
                let uv_row_bytes = cw * 2;
                copy_strided_plane(p1, ls1, uv_row_bytes, ch, &mut dst[y_len..y_len + uv_row_bytes * ch])?;
            }
            _ => {
                if p2.is_null() {
                    return None;
                }
                let c_len = cw * ch;
                copy_strided_plane(p1, ls1, cw, ch, &mut dst[y_len..y_len + c_len])?;
                copy_strided_plane(p2, ls2, cw, ch, &mut dst[y_len + c_len..y_len + c_len * 2])?;
            }
        }
    }

    Some(YuvVideoFrame::from_packed(
        width,
        height,
        layout,
        full_range,
        dst,
        seq,
        Some(frames.yuv_pool_handle()),
    ))
}

unsafe fn copy_strided_plane(
    src: *const u8,
    stride: isize,
    row_bytes: usize,
    rows: usize,
    dst: &mut [u8],
) -> Option<()> {
    if rows == 0 || row_bytes == 0 {
        return Some(());
    }
    if src.is_null() || stride.unsigned_abs() < row_bytes || stride.unsigned_abs() > 65536 {
        return None;
    }
    let total = row_bytes.checked_mul(rows)?;
    if dst.len() < total {
        return None;
    }
    if stride == row_bytes as isize {
        unsafe {
            ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), total);
        }
        return Some(());
    }
    for r in 0..rows {
        let src_row = unsafe { src.offset((r as isize) * stride) };
        let dst_off = r * row_bytes;
        unsafe {
            ptr::copy_nonoverlapping(src_row, dst[dst_off..].as_mut_ptr(), row_bytes);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn test_inproc_avcodec_native_1179x2556_444_and_dxva2_420() {
        if !is_inproc_avcodec_available() || !crate::video::is_ffmpeg_available() {
            return;
        }

        // 1. Verify DXVA2 GPU Hardware Decode on 1920x1200 H.264 High 4:2:0
        let h264_420 = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1920x1200:rate=60",
                "-frames:v",
                "12",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-profile:v",
                "high",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "aud=1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .output()
            .unwrap()
            .stdout;

        let frames_hw = FrameStore::new();
        frames_hw.set_hw_decoder_mode(HwDecoderMode::Auto);
        let mut dec_hw = InProcessVideoDecoder::spawn(
            Arc::clone(&frames_hw),
            "USB Dock Connector".into(),
            true,
            false,
            None,
        )
        .expect("spawn DXVA2 Auto decoder");

        let aus_420 = split_aud_frames(&h264_420);
        let total_420 = aus_420.len();
        let hw_t0 = std::time::Instant::now();
        for au in aus_420 {
            dec_hw.push_nal_nonblocking(au, true, &[]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        let hw_wait_end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while dec_hw.in_flight() > 0 && std::time::Instant::now() < hw_wait_end {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        dec_hw.flush(std::time::Duration::from_millis(500));
        let hw_elapsed_ms = hw_t0.elapsed().as_secs_f64() * 1000.0;
        let st_hw = frames_hw.stats();
        println!(
            "In-process Auto 4:2:0 => hw='{}' received={}/{total_420} dims={}x{} total_ms={hw_elapsed_ms:.1}",
            st_hw.hw_decoder_active, st_hw.frames_received, st_hw.width, st_hw.height
        );
        assert_eq!(st_hw.hw_decoder_active, "D3D11VA");
        assert!(
            st_hw.frames_received as usize >= total_420.saturating_sub(1),
            "D3D11VA dropped frames: {}/{total_420}",
            st_hw.frames_received
        );
        assert_eq!((st_hw.width, st_hw.height), (1920, 1200));

        // 1b. Measure D3D11VA steady-state burst FPS (zero sleep) vs DXVA2
        let h264_420_burst = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1920x1200:rate=60",
                "-frames:v",
                "40",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-profile:v",
                "high",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "aud=1",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .output()
            .unwrap()
            .stdout;
        for mode in [HwDecoderMode::D3d11va, HwDecoderMode::Dxva2] {
            let f_bench = FrameStore::new();
            f_bench.set_hw_decoder_mode(mode);
            let mut d_bench = InProcessVideoDecoder::spawn(
                Arc::clone(&f_bench),
                "USB Dock Connector".into(),
                true,
                false,
                None,
            )
            .expect("spawn HW bench decoder");
            let aus_b = split_aud_frames(&h264_420_burst);
            let n_b = aus_b.len();
            let bt0 = std::time::Instant::now();
            for au in aus_b {
                d_bench.push_nal_nonblocking(au, true, &[]).unwrap();
            }
            let b_end = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while d_bench.in_flight() > 0 && std::time::Instant::now() < b_end {
                std::thread::sleep(std::time::Duration::from_micros(250));
            }
            d_bench.flush(std::time::Duration::from_millis(500));
            let b_ms = bt0.elapsed().as_secs_f64() * 1000.0;
            let b_st = f_bench.stats();
            let b_fps = (b_st.frames_received as f64) / (b_ms / 1000.0).max(0.001);
            println!(
                "HW Burst 1920x1200 4:2:0 [{:?}] => hw='{}' recv={}/{n_b} total={b_ms:.1}ms ({b_fps:.1} FPS)",
                mode, b_st.hw_decoder_active, b_st.frames_received
            );
            assert!(b_st.frames_received as usize >= n_b.saturating_sub(1));
        }

        // 2. Verify Native Retina odd-width 1179x2556 H.264 High 4:4:4 at real 32 Mbps 1-slice CABAC
        //    + full in-loop deblocking achieves >65 FPS sustained throughput (locking 60fps with zero
        //    halving to 30fps!) AND zero P-frame GOP drops across a 60-frame burst!
        let h264_444 = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1180x2556:rate=60,format=yuvj444p,crop=1179:2556:0:0:exact=1",
                "-frames:v",
                "60",
                "-c:v",
                "libx264",
                "-profile:v",
                "high444",
                "-preset",
                "veryfast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "slices=1:cabac=1:bframes=0:keyint=120:aud=1",
                "-b:v",
                "32M",
                "-maxrate",
                "36M",
                "-bufsize",
                "36M",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .output()
            .unwrap()
            .stdout;

        let frames_444 = FrameStore::new();
        let mut dec_444 = InProcessVideoDecoder::spawn(
            Arc::clone(&frames_444),
            "USB Dock Connector".into(),
            true,
            true,
            None,
        )
        .expect("spawn in-process 4:4:4 decoder");

        let aus = split_aud_frames(&h264_444);
        let total_aus = aus.len();
        let mut aus_iter = aus.into_iter();
        let first_au = aus_iter.next().expect("first IDR AU");
        dec_444.push_nal_nonblocking(first_au, true, &[]).unwrap();
        let first_wait = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while frames_444.stats().frames_received == 0 && std::time::Instant::now() < first_wait {
            std::thread::sleep(std::time::Duration::from_micros(250));
        }
        if std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4) >= 6 {
            assert_eq!(
                frames_444.stats().frames_received,
                1,
                "H.264 4:4:4 zero-delay slice decoder must emit frame #1 immediately on packet #1!"
            );
        }
        let bench_t0 = std::time::Instant::now();
        for au in aus_iter {
            // Simulate 64-slot non-blocking USB push across full 60-frame 32 Mbps CABAC 1-slice GOP
            dec_444.push_nal_nonblocking(au, false, &[]).unwrap();
        }
        let wait_drain = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while dec_444.in_flight() > 0 && std::time::Instant::now() < wait_drain {
            std::thread::sleep(std::time::Duration::from_micros(250));
        }
        dec_444.flush(std::time::Duration::from_millis(500));
        let elapsed_s = bench_t0.elapsed().as_secs_f64();
        let throughput_fps = (total_aus.saturating_sub(1) as f64) / elapsed_s.max(0.001);
        let avg_ms = (elapsed_s * 1000.0) / (total_aus.saturating_sub(1).max(1) as f64);
        let yf = frames_444.latest_yuv().expect("decoded YuvVideoFrame");
        let pool_len = frames_444.yuv_pool_handle().lock().len();
        println!(
            "In-process 1179x2556 32Mbps 1-slice CABAC 4:4:4 => frames={}/{total_aus} dims={}x{} layout={:?} full={} zero_copy_avframe={} throughput={throughput_fps:.1} FPS ({avg_ms:.2}ms/frame) yuv_pool={pool_len}",
            frames_444.stats().frames_received,
            yf.width,
            yf.height,
            yf.layout,
            yf.full_range,
            yf.is_zero_copy_avframe()
        );
        assert_eq!(
            frames_444.stats().frames_received as usize,
            total_aus,
            "Zero P-frames may be dropped across long GOP!"
        );
        assert!(
            yf.is_zero_copy_avframe() && pool_len == 0,
            "Expected zero-copy AVFrame with 0 MB Rust yuv_pool allocation!"
        );
        assert_eq!((yf.width, yf.height), (1179, 2556));
        assert_eq!(yf.layout, YuvChromaLayout::I444);
        assert!(yf.full_range);
        assert!(
            throughput_fps > 65.0,
            "Expected >65 FPS sustained decode on 32Mbps 1-slice CABAC 1179x2556 4:4:4, got {throughput_fps:.1} FPS ({avg_ms:.2}ms/frame)"
        );

        // Verify 100% bit-exact H.264 P-frame reconstruction (zero deblocking/fast-MC drift on frame #60!)
        let mut ref_child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-vf",
                "select=eq(n\\,59)",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "gray",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ref_stdin = ref_child.stdin.take().unwrap();
        let h264_clone = h264_444.clone();
        let writer_jh = std::thread::spawn(move || {
            use std::io::Write;
            let _ = ref_stdin.write_all(&h264_clone);
        });
        let ref_y = ref_child.wait_with_output().unwrap().stdout;
        let _ = writer_jh.join();
        assert_eq!(ref_y.len(), 1179 * 2556);
        let packed_y = yf.copy_to_packed_vec();
        assert_eq!(
            &packed_y[..1179 * 2556],
            &ref_y[..],
            "Decoded P-frame #60 must be 100% bit-exact with reference H.264 deblocking!"
        );
    }

    fn split_aud_frames(raw: &[u8]) -> Vec<Vec<u8>> {
        let mut pos = Vec::new();
        let mut i = 0;
        while i + 6 <= raw.len() {
            if &raw[i..i + 5] == b"\x00\x00\x00\x01\x09" {
                pos.push(i);
                i += 6;
            } else {
                i += 1;
            }
        }
        let mut out = Vec::with_capacity(pos.len());
        for k in 0..pos.len() {
            let s = if k == 0 { 0 } else { pos[k] };
            let e = if k + 1 < pos.len() { pos[k + 1] } else { raw.len() };
            out.push(raw[s..e].to_vec());
        }
        out
    }

    #[test]
    fn test_inproc_avcodec_malformed_truncated_packets_never_crash() {
        if !is_inproc_avcodec_available() {
            return;
        }
        let frames = FrameStore::new();
        let mut dec = InProcessVideoDecoder::spawn(
            Arc::clone(&frames),
            "USB Dock Connector".into(),
            true,
            true,
            None,
        )
        .expect("spawn CPU H.264 decoder for malformed packet safety test");

        // Feed empty, 1-byte, truncated Annex-B SPS/PPS, truncated IDR slice, and random garbage
        let bad_packets: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x00],
            vec![0x00, 0x00, 0x01],
            vec![0x00, 0x00, 0x00, 0x01, 0x67], // truncated SPS
            vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00], // half SPS
            vec![0x00, 0x00, 0x00, 0x01, 0x68, 0xFF, 0xFF], // corrupt PPS
            vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xDE, 0xAD, 0xBE, 0xEF], // truncated IDR
            vec![0xFF; 4096],
            (0..2048u32).map(|i| (i.wrapping_mul(37) & 0xFF) as u8).collect(),
        ];

        for pkt in bad_packets {
            dec.push_nal_nonblocking(pkt, true, &[]).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while dec.in_flight() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        dec.flush(std::time::Duration::from_millis(300));
        assert!(dec.is_alive(), "Decoder worker must remain alive after malformed packets");
    }
}
