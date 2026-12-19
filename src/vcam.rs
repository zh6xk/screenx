use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering, fence};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::bounded;
use parking_lot::{Condvar, Mutex};
use tracing::{info, warn};

use crate::audio::AudioPlayer;
use crate::state::{
    FrameStore, Rotation, VideoColorSpace, VideoFrame, YuvChromaLayout, YuvVideoFrame,
};

const SHM_VIDEO_NAME: &str = "Local\\ScreenX_VCam_Video_v2";
const SHM_VIDEO_EVENT_NAME: &str = "Local\\ScreenX_VCam_FrameReady_v2";
const SHM_AUDIO_NAME: &str = "Local\\ScreenX_VCam_Audio_v1";

const SHM_VIDEO_MAGIC: u32 = 0x5358_5632; // "SXV2" (triple-buffered seqlock SHM)
const SHM_AUDIO_MAGIC: u32 = 0x5358_5641; // "SXVA"
const VCAM_W: usize = 1920;
const VCAM_H: usize = 1080;
const SHM_SLOT_COUNT: usize = 3;
const SHM_SLOT_BYTES: usize = VCAM_W * VCAM_H * 3;
const SHM_VIDEO_TOTAL: usize = 64 + SHM_SLOT_BYTES * SHM_SLOT_COUNT;

const AUDIO_RING_FRAMES: usize = 48_000;
const SHM_AUDIO_TOTAL: usize = 64 + AUDIO_RING_FRAMES * 4;

#[repr(C)]
struct VideoShmHeader {
    magic: AtomicU32,
    active_slot: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    active: AtomicU32,
    seq: AtomicU32,
    last_tick_ms: AtomicU64,
    /// Per-slot lock-free seqlock: ODD while writer is filling that slot, EVEN when complete.
    slot_seq: [AtomicU32; 3],
    _reserved: [u32; 5],
}

const _: () = assert!(std::mem::size_of::<VideoShmHeader>() == 64);

#[repr(C)]
struct AudioShmHeader {
    magic: AtomicU32,
    write_frame: AtomicU32,
    active: AtomicU32,
    _pad: u32,
    last_tick_ms: AtomicU64,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(
        hFile: *mut c_void,
        lpFileMappingAttributes: *mut c_void,
        flProtect: u32,
        dwMaximumSizeHigh: u32,
        dwMaximumSizeLow: u32,
        lpName: *const u16,
    ) -> *mut c_void;
    fn MapViewOfFile(
        hFileMappingObject: *mut c_void,
        dwDesiredAccess: u32,
        dwFileOffsetHigh: u32,
        dwFileOffsetLow: u32,
        dwNumberOfBytesToMap: usize,
    ) -> *mut u8;
    fn UnmapViewOfFile(lpBaseAddress: *const c_void) -> i32;
    fn CloseHandle(hObject: *mut c_void) -> i32;
}

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegCreateKeyExW(
        hKey: usize,
        lpSubKey: *const u16,
        Reserved: u32,
        lpClass: *const u16,
        dwOptions: u32,
        samDesired: u32,
        lpSecurityAttributes: *mut c_void,
        phkResult: *mut usize,
        lpdwDisposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hKey: usize,
        lpValueName: *const u16,
        Reserved: u32,
        dwType: u32,
        lpData: *const u8,
        cbData: u32,
    ) -> i32;
    fn RegDeleteTreeW(hKey: usize, lpSubKey: *const u16) -> i32;
    fn RegCloseKey(hKey: usize) -> i32;
}

const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;
const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;
const HKEY_CURRENT_USER: usize = 0x8000_0001;
const KEY_WRITE: u32 = 0x0002_0006;
const REG_SZ: u32 = 1;

struct OwnedShm {
    handle: *mut c_void,
    ptr: *mut u8,
}

unsafe impl Send for OwnedShm {}
unsafe impl Sync for OwnedShm {}

impl OwnedShm {
    #[cfg(windows)]
    fn create(name: &str, size: usize) -> Result<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let h = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null_mut(),
                PAGE_READWRITE,
                0,
                size as u32,
                wide.as_ptr(),
            );
            if h.is_null() {
                anyhow::bail!("CreateFileMappingW failed for {name}");
            }
            let p = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, size);
            if p.is_null() {
                CloseHandle(h);
                anyhow::bail!("MapViewOfFile failed for {name}");
            }
            Ok(Self { handle: h, ptr: p })
        }
    }
}

impl Drop for OwnedShm {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.ptr.is_null() {
                UnmapViewOfFile(self.ptr as *const c_void);
            }
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

struct OwnedNamedEvent {
    handle: *mut c_void,
}

unsafe impl Send for OwnedNamedEvent {}
unsafe impl Sync for OwnedNamedEvent {}

impl OwnedNamedEvent {
    #[cfg(windows)]
    fn create_auto_reset(name: &str) -> Option<Self> {
        use windows::Win32::System::Threading::CreateEventW;
        use windows::core::PCWSTR;
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            CreateEventW(None, false, false, PCWSTR(wide.as_ptr()))
                .ok()
                .filter(|h| !h.is_invalid() && !h.0.is_null())
                .map(|h| Self { handle: h.0 })
        }
    }

    #[cfg(not(windows))]
    fn create_auto_reset(_name: &str) -> Option<Self> {
        None
    }

    #[inline]
    fn signal(&self) {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::Threading::SetEvent;
            if !self.handle.is_null() {
                let _ = SetEvent(HANDLE(self.handle));
            }
        }
    }
}

impl Drop for OwnedNamedEvent {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

fn find_vcam_dll() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("screenx_vcam.dll");
        if sibling.exists() {
            return Some(sibling);
        }
        if let Some(root) = dir.parent().and_then(|d| d.parent()) {
            for rel in [
                r"target\release\screenx_vcam.dll",
                r"vcam_dll\target\release\screenx_vcam.dll",
            ] {
                let cand = root.join(rel);
                if cand.exists() {
                    return Some(cand);
                }
            }
        }
    }
    let fallbacks = [
        PathBuf::from(r"target\release\screenx_vcam.dll"),
        PathBuf::from(r"vcam_dll\target\release\screenx_vcam.dll"),
        PathBuf::from("screenx_vcam.dll"),
    ];
    fallbacks.into_iter().find(|p| p.exists())
}

#[cfg(windows)]
fn reg_set_sz(subkey: &str, value_name: Option<&str>, data: &str) -> Result<()> {
    let sub_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Option<Vec<u16>> =
        value_name.map(|n| n.encode_utf16().chain(std::iter::once(0)).collect());
    let data_w: Vec<u16> = data.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let mut hkey: usize = 0;
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub_w.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_WRITE,
            ptr::null_mut(),
            &mut hkey,
            ptr::null_mut(),
        );
        if rc != 0 {
            anyhow::bail!("RegCreateKeyExW({subkey}) error {rc}");
        }
        let rc_set = RegSetValueExW(
            hkey,
            val_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            0,
            REG_SZ,
            data_w.as_ptr().cast::<u8>(),
            (data_w.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if rc_set != 0 {
            anyhow::bail!("RegSetValueExW({subkey}) error {rc_set}");
        }
    }
    Ok(())
}

/// Ensures `ScreenX Virtual Camera` and `ScreenX Virtual Audio` are registered in HKCU (no Admin needed).
pub fn ensure_vcam_registered() -> Result<PathBuf> {
    let dll_path = find_vcam_dll().context("screenx_vcam.dll tidak ditemukan di folder aplikasi")?;
    let dll_str = dll_path.to_string_lossy().to_string();

    #[cfg(windows)]
    {
        let entries = [
            (
                "{8E94A4D0-6D43-4F2C-9C8A-53585643414D}",
                "ScreenX Virtual Camera",
                "{860BB310-5D01-11D0-BD3B-00A0C911CE86}",
            ),
            (
                "{8E94A4D1-6D43-4F2C-9C8A-535856415544}",
                "ScreenX Virtual Audio",
                "{33D9A762-90C8-11D0-BD43-00A0C911CE86}",
            ),
        ];

        for (clsid, friendly, category) in entries {
            let clsid_key = format!(r"Software\Classes\CLSID\{clsid}");
            let inproc_key = format!(r"{clsid_key}\InprocServer32");
            let inst_key = format!(r"Software\Classes\CLSID\{category}\Instance\{clsid}");

            reg_set_sz(&clsid_key, None, friendly)?;
            reg_set_sz(&inproc_key, None, &dll_str)?;
            reg_set_sz(&inproc_key, Some("ThreadingModel"), "Both")?;
            reg_set_sz(&inst_key, Some("FriendlyName"), friendly)?;
            reg_set_sz(&inst_key, Some("CLSID"), clsid)?;
        }
    }

    Ok(dll_path)
}

/// Removes `ScreenX Virtual Camera` and `ScreenX Virtual Audio` COM keys from HKCU cleanly
/// so third-party apps (Discord, OBS, browsers) stop loading `screenx_vcam.dll` and uninstall never locks.
pub fn unregister_vcam() {
    #[cfg(windows)]
    {
        let keys = [
            r"Software\Classes\CLSID\{8E94A4D0-6D43-4F2C-9C8A-53585643414D}",
            r"Software\Classes\CLSID\{8E94A4D1-6D43-4F2C-9C8A-535856415544}",
            r"Software\Classes\CLSID\{860BB310-5D01-11D0-BD3B-00A0C911CE86}\Instance\{8E94A4D0-6D43-4F2C-9C8A-53585643414D}",
            r"Software\Classes\CLSID\{33D9A762-90C8-11D0-BD43-00A0C911CE86}\Instance\{8E94A4D1-6D43-4F2C-9C8A-535856415544}",
        ];
        for key in keys {
            let wide: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
            }
        }
    }
}

/// Live Virtual Camera (1080p60) + Virtual Audio (48kHz Stereo iPhone-only) bridge for OBS & Discord.
/// Uses zero-copy YUV latest-frame tap + lock-free triple-buffered seqlock shared memory +
/// Win32 auto-reset frame-ready event for tear-free, sub-frame-latency delivery.
pub struct VirtualCamBridge {
    stop: Arc<AtomicBool>,
    rotation_code: Arc<AtomicU8>,
    video_wake: Arc<(Mutex<u64>, Condvar)>,
    video_shm: Arc<OwnedShm>,
    video_evt: Option<Arc<OwnedNamedEvent>>,
    audio_shm: Arc<OwnedShm>,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    video_thread: Option<std::thread::JoinHandle<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
}

impl VirtualCamBridge {
    pub fn start(
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        initial_rotation: Rotation,
    ) -> Result<Self> {
        let dll = ensure_vcam_registered()?;
        info!("Virtual Camera registered ({})", Path::new(&dll).display());

        let video_shm = Arc::new(OwnedShm::create(SHM_VIDEO_NAME, SHM_VIDEO_TOTAL)?);
        let video_evt = OwnedNamedEvent::create_auto_reset(SHM_VIDEO_EVENT_NAME).map(Arc::new);
        let audio_shm = Arc::new(OwnedShm::create(SHM_AUDIO_NAME, SHM_AUDIO_TOTAL)?);

        // Initialize triple-buffered seqlock video header & audio ring header
        unsafe {
            ptr::write_bytes(video_shm.ptr, 10, SHM_VIDEO_TOTAL);
            ptr::write_bytes(video_shm.ptr, 0, 64);
            let vhdr = &*(video_shm.ptr as *const VideoShmHeader);
            vhdr.width.store(VCAM_W as u32, Ordering::Relaxed);
            vhdr.height.store(VCAM_H as u32, Ordering::Relaxed);
            vhdr.active_slot.store(0, Ordering::Relaxed);
            vhdr.seq.store(0, Ordering::Relaxed);
            for s in &vhdr.slot_seq {
                s.store(0, Ordering::Relaxed);
            }
            vhdr.active.store(1, Ordering::Release);
            vhdr.magic.store(SHM_VIDEO_MAGIC, Ordering::Release);

            ptr::write_bytes(audio_shm.ptr, 0, SHM_AUDIO_TOTAL);
            let ahdr = &*(audio_shm.ptr as *const AudioShmHeader);
            ahdr.write_frame.store(0, Ordering::Relaxed);
            ahdr.active.store(1, Ordering::Release);
            ahdr.magic.store(SHM_AUDIO_MAGIC, Ordering::Release);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let rotation_code = Arc::new(AtomicU8::new(rotation_to_u8(initial_rotation)));
        let video_wake = Arc::new((Mutex::new(1u64), Condvar::new()));

        let (a_tx, a_rx) = bounded::<Vec<i16>>(16);

        frames.set_vcam_wake(Some(Arc::clone(&video_wake)));
        audio.set_vcam_tap(Some(a_tx));

        let v_stop = Arc::clone(&stop);
        let v_shm = Arc::clone(&video_shm);
        let v_evt = video_evt.clone();
        let v_rot = Arc::clone(&rotation_code);
        let v_frames = Arc::clone(&frames);
        let v_wake = Arc::clone(&video_wake);
        let video_thread = std::thread::Builder::new()
            .name("vcam-shm-video".into())
            .spawn(move || {
                let epoch = Instant::now();
                let mut seq: u32 = 0;
                let mut seen_epoch: u64 = 0;
                let mut last_src_seq: u64 = 0;
                let mut last_src_is_yuv = true;
                let mut last_rot_code: u8 = u8::MAX;
                let mut last_cs = v_frames.color_space();
                let mut write_slot: usize = 0;

                while !v_stop.load(Ordering::Acquire) {
                    {
                        let (lock, cv) = &*v_wake;
                        let mut g = lock.lock();
                        if *g == seen_epoch {
                            let _ = cv.wait_for(&mut g, Duration::from_millis(80));
                        }
                        seen_epoch = *g;
                    }
                    if v_stop.load(Ordering::Acquire) {
                        break;
                    }

                    let rot_code = v_rot.load(Ordering::Relaxed);
                    let rot = u8_to_rotation(rot_code);
                    let cs = v_frames.color_space();

                    // Zero-copy latest YUV fast path (skips 12 MB CPU RGBA conversion on decoder thread!)
                    let yuv_opt = v_frames.latest_yuv();
                    let rgba_opt = if yuv_opt.is_none() {
                        v_frames.latest()
                    } else {
                        None
                    };

                    let should_draw = match (&yuv_opt, &rgba_opt) {
                        (Some(y), _) => {
                            !last_src_is_yuv
                                || y.seq != last_src_seq
                                || rot_code != last_rot_code
                                || cs != last_cs
                        }
                        (None, Some(r)) => {
                            last_src_is_yuv || r.seq != last_src_seq || rot_code != last_rot_code
                        }
                        (None, None) => false,
                    };
                    if !should_draw {
                        continue;
                    }

                    write_slot = (write_slot + 1) % SHM_SLOT_COUNT;
                    unsafe {
                        let hdr = &*(v_shm.ptr as *const VideoShmHeader);
                        let prev_even = hdr.slot_seq[write_slot].load(Ordering::Relaxed) & !1;
                        // Mark slot ODD (write in progress) before touching pixels
                        hdr.slot_seq[write_slot]
                            .store(prev_even.wrapping_add(1), Ordering::Release);
                        fence(Ordering::Release);

                        let dst_slot = std::slice::from_raw_parts_mut(
                            v_shm.ptr.add(64 + write_slot * SHM_SLOT_BYTES),
                            SHM_SLOT_BYTES,
                        );
                        if let Some(ref yuv) = yuv_opt {
                            blit_yuv_to_bgr24_bottom_up(yuv, cs, rot, dst_slot);
                            last_src_seq = yuv.seq;
                            last_src_is_yuv = true;
                        } else if let Some(ref frame) = rgba_opt {
                            blit_frame_to_bgr24_bottom_up(frame, rot, dst_slot);
                            last_src_seq = frame.seq;
                            last_src_is_yuv = false;
                        }
                        last_rot_code = rot_code;
                        last_cs = cs;

                        // Mark slot EVEN (stable snapshot) then publish active_slot & seq
                        fence(Ordering::Release);
                        hdr.slot_seq[write_slot]
                            .store(prev_even.wrapping_add(2), Ordering::Release);
                        seq = seq.wrapping_add(1);
                        hdr.seq.store(seq, Ordering::Release);
                        hdr.last_tick_ms
                            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                        hdr.active_slot.store(write_slot as u32, Ordering::Release);
                    }
                    if let Some(ref evt) = v_evt {
                        evt.signal();
                    }
                }
            })
            .ok();

        let a_stop = Arc::clone(&stop);
        let a_shm = Arc::clone(&audio_shm);
        let audio_thread = std::thread::Builder::new()
            .name("vcam-shm-audio".into())
            .spawn(move || {
                let epoch = Instant::now();
                let mut write_pos: u32 = 0;
                while !a_stop.load(Ordering::Relaxed) {
                    let Ok(pcm) = a_rx.recv_timeout(Duration::from_millis(100)) else {
                        continue;
                    };
                    let stereo_frames = pcm.len() / 2;
                    if stereo_frames == 0 {
                        continue;
                    }
                    unsafe {
                        let hdr = &*(a_shm.ptr as *const AudioShmHeader);
                        let ring_ptr = a_shm.ptr.add(64).cast::<u32>();
                        for i in 0..stereo_frames {
                            let l = pcm[i * 2] as u16 as u32;
                            let r = pcm[i * 2 + 1] as u16 as u32;
                            let packed = l | (r << 16);
                            let idx = (write_pos.wrapping_add(i as u32) as usize) % AUDIO_RING_FRAMES;
                            *ring_ptr.add(idx) = packed;
                        }
                        write_pos = write_pos.wrapping_add(stereo_frames as u32);
                        hdr.last_tick_ms
                            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                        hdr.write_frame.store(write_pos, Ordering::Release);
                    }
                }
            })
            .ok();

        Ok(Self {
            stop,
            rotation_code,
            video_wake,
            video_shm,
            video_evt,
            audio_shm,
            frames,
            audio,
            video_thread,
            audio_thread,
        })
    }

    pub fn set_rotation(&self, rot: Rotation) {
        self.rotation_code
            .store(rotation_to_u8(rot), Ordering::Relaxed);
        let (lock, cv) = &*self.video_wake;
        let mut g = lock.lock();
        *g = g.wrapping_add(1);
        cv.notify_one();
    }
}

impl Drop for VirtualCamBridge {
    fn drop(&mut self) {
        self.frames.set_vcam_wake(None);
        self.frames.set_vcam_tap(None);
        self.audio.set_vcam_tap(None);
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*self.video_wake;
            let mut g = lock.lock();
            *g = g.wrapping_add(1);
            cv.notify_all();
        }
        unsafe {
            let vhdr = &*(self.video_shm.ptr as *const VideoShmHeader);
            vhdr.active.store(0, Ordering::Release);
            let ahdr = &*(self.audio_shm.ptr as *const AudioShmHeader);
            ahdr.active.store(0, Ordering::Release);
        }
        if let Some(ref evt) = self.video_evt {
            evt.signal();
        }
        if let Some(jh) = self.video_thread.take() {
            let _ = jh.join();
        }
        if let Some(jh) = self.audio_thread.take() {
            let _ = jh.join();
        }
        warn!("Virtual Camera & Virtual Audio bridge stopped");
    }
}

fn rotation_to_u8(r: Rotation) -> u8 {
    match r {
        Rotation::Deg0 => 0,
        Rotation::Deg90 => 1,
        Rotation::Deg180 => 2,
        Rotation::Deg270 => 3,
    }
}

fn u8_to_rotation(v: u8) -> Rotation {
    match v {
        1 => Rotation::Deg90,
        2 => Rotation::Deg180,
        3 => Rotation::Deg270,
        _ => Rotation::Deg0,
    }
}

/// Clears ONLY the pillarbox / letterbox margins outside `[off_x..off_x+box_w, off_y..off_y+box_h]`
/// (avoids wasting 6.22 MB of memory bandwidth overwriting active pixels on every frame).
fn clear_bgr24_margins_bottom_up(dst: &mut [u8], off_x: usize, off_y: usize, box_w: usize, box_h: usize) {
    const ROW_BYTES: usize = VCAM_W * 3;
    const MARGIN_VAL: u8 = 10;

    // Top margin (bottom rows in bottom-up DIB) and bottom margin (top rows in bottom-up DIB)
    for out_y_top in 0..off_y {
        let dib_row = (VCAM_H - 1 - out_y_top) * ROW_BYTES;
        dst[dib_row..dib_row + ROW_BYTES].fill(MARGIN_VAL);
    }
    for out_y_top in (off_y + box_h)..VCAM_H {
        let dib_row = (VCAM_H - 1 - out_y_top) * ROW_BYTES;
        dst[dib_row..dib_row + ROW_BYTES].fill(MARGIN_VAL);
    }
    if off_x > 0 || off_x + box_w < VCAM_W {
        let left_bytes = off_x * 3;
        let right_start = (off_x + box_w) * 3;
        for out_y_top in off_y..(off_y + box_h) {
            let dib_row = (VCAM_H - 1 - out_y_top) * ROW_BYTES;
            if left_bytes > 0 {
                dst[dib_row..dib_row + left_bytes].fill(MARGIN_VAL);
            }
            if right_start < ROW_BYTES {
                dst[dib_row + right_start..dib_row + ROW_BYTES].fill(MARGIN_VAL);
            }
        }
    }
}

/// Single-pass zero-RGBA converter from strided planar/NV12 `YuvVideoFrame` directly into
/// a centered 1920x1080 bottom-up DirectShow BGR24 slot (`VCAM_W * VCAM_H * 3` bytes).
/// Uses fixed-point 10-bit BT.601 / BT.709 integer math with zero intermediate allocations.
fn blit_yuv_to_bgr24_bottom_up(
    yuv: &YuvVideoFrame,
    color_space: VideoColorSpace,
    rot: Rotation,
    dst: &mut [u8],
) {
    let src_w = yuv.width;
    let src_h = yuv.height;
    if src_w == 0 || src_h == 0 || !yuv.has_valid_storage() {
        dst.fill(10);
        return;
    }

    let (disp_w, disp_h) = match rot {
        Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
        Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
    };

    let scale = (VCAM_W as f32 / disp_w as f32).min(VCAM_H as f32 / disp_h as f32);
    let box_w = ((disp_w as f32 * scale).round() as usize).clamp(1, VCAM_W);
    let box_h = ((disp_h as f32 * scale).round() as usize).clamp(1, VCAM_H);
    let off_x = (VCAM_W - box_w) / 2;
    let off_y = (VCAM_H - box_h) / 2;

    if box_w < VCAM_W || box_h < VCAM_H {
        clear_bgr24_margins_bottom_up(dst, off_x, off_y, box_w, box_h);
    }

    let mut x_lut = [0usize; VCAM_W];
    for (bx, slot) in x_lut.iter_mut().enumerate().take(box_w) {
        *slot = ((bx * disp_w) / box_w).min(disp_w - 1);
    }

    let (y_off, cy, crv, cgu, cgv, cbu): (i32, i32, i32, i32, i32, i32) =
        match (yuv.full_range, color_space) {
            (true, VideoColorSpace::Bt601) => (0, 1024, 1436, 352, 731, 1815),
            (true, VideoColorSpace::Bt709) => (0, 1024, 1613, 192, 479, 1900),
            (false, VideoColorSpace::Bt601) => (16, 1192, 1634, 401, 832, 2066),
            (false, VideoColorSpace::Bt709) => (16, 1192, 1836, 218, 546, 2163),
        };

    let [py, pu, pv] = yuv.plane_views();
    let (cw, ch) = yuv.layout.chroma_dims(src_w, src_h);
    let cw_max = cw.saturating_sub(1);
    let ch_max = ch.saturating_sub(1);
    let (cx_shift, cy_shift): (u32, u32) = match yuv.layout {
        YuvChromaLayout::I444 => (0, 0),
        YuvChromaLayout::I422 => (1, 0),
        YuvChromaLayout::I420 | YuvChromaLayout::Nv12 => (1, 1),
    };
    let is_nv12 = yuv.layout == YuvChromaLayout::Nv12;

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn write_bgr(
        dst_px: &mut [u8],
        y: u8,
        u: u8,
        v: u8,
        y_off: i32,
        cy: i32,
        crv: i32,
        cgu: i32,
        cgv: i32,
        cbu: i32,
    ) {
        let yy = (y as i32 - y_off).max(0) * cy + 512;
        let uu = u as i32 - 128;
        let vv = v as i32 - 128;
        let b = ((yy + cbu * uu) >> 10).clamp(0, 255) as u8;
        let g = ((yy - cgu * uu - cgv * vv) >> 10).clamp(0, 255) as u8;
        let r = ((yy + crv * vv) >> 10).clamp(0, 255) as u8;
        dst_px[0] = b;
        dst_px[1] = g;
        dst_px[2] = r;
    }

    let y_ptr = py.ptr;
    let y_stride = py.stride;
    let u_ptr = pu.ptr;
    let u_stride = pu.stride;
    let v_ptr = pv.ptr;
    let v_stride = pv.stride;

    for by in 0..box_h {
        let dy = ((by * disp_h) / box_h).min(disp_h - 1);
        let out_y_top = off_y + by;
        let dib_row = (VCAM_H - 1 - out_y_top) * (VCAM_W * 3);
        let dst_row = &mut dst[dib_row + off_x * 3..dib_row + (off_x + box_w) * 3];

        unsafe {
            match rot {
                Rotation::Deg0 => {
                    let sy = dy;
                    let cy_row = (sy >> cy_shift).min(ch_max);
                    let y_row = y_ptr.offset((sy as isize) * y_stride);
                    let u_row = u_ptr.offset((cy_row as isize) * u_stride);
                    let v_row = if is_nv12 {
                        u_row
                    } else {
                        v_ptr.offset((cy_row as isize) * v_stride)
                    };
                    for bx in 0..box_w {
                        let sx = x_lut[bx];
                        let cx = (sx >> cx_shift).min(cw_max);
                        let y = *y_row.add(sx);
                        let (u, v) = if is_nv12 {
                            (*u_row.add(cx * 2), *u_row.add(cx * 2 + 1))
                        } else {
                            (*u_row.add(cx), *v_row.add(cx))
                        };
                        write_bgr(
                            &mut dst_row[bx * 3..bx * 3 + 3],
                            y,
                            u,
                            v,
                            y_off,
                            cy,
                            crv,
                            cgu,
                            cgv,
                            cbu,
                        );
                    }
                }
                Rotation::Deg90 => {
                    let sx = dy;
                    let cx = (sx >> cx_shift).min(cw_max);
                    let sy_max = src_h - 1;
                    for bx in 0..box_w {
                        let sy = sy_max - x_lut[bx];
                        let cy_row = (sy >> cy_shift).min(ch_max);
                        let y = *y_ptr.offset((sy as isize) * y_stride).add(sx);
                        let u_row = u_ptr.offset((cy_row as isize) * u_stride);
                        let (u, v) = if is_nv12 {
                            (*u_row.add(cx * 2), *u_row.add(cx * 2 + 1))
                        } else {
                            let v_row = v_ptr.offset((cy_row as isize) * v_stride);
                            (*u_row.add(cx), *v_row.add(cx))
                        };
                        write_bgr(
                            &mut dst_row[bx * 3..bx * 3 + 3],
                            y,
                            u,
                            v,
                            y_off,
                            cy,
                            crv,
                            cgu,
                            cgv,
                            cbu,
                        );
                    }
                }
                Rotation::Deg180 => {
                    let sy = src_h - 1 - dy;
                    let cy_row = (sy >> cy_shift).min(ch_max);
                    let y_row = y_ptr.offset((sy as isize) * y_stride);
                    let u_row = u_ptr.offset((cy_row as isize) * u_stride);
                    let v_row = if is_nv12 {
                        u_row
                    } else {
                        v_ptr.offset((cy_row as isize) * v_stride)
                    };
                    let sx_max = src_w - 1;
                    for bx in 0..box_w {
                        let sx = sx_max - x_lut[bx];
                        let cx = (sx >> cx_shift).min(cw_max);
                        let y = *y_row.add(sx);
                        let (u, v) = if is_nv12 {
                            (*u_row.add(cx * 2), *u_row.add(cx * 2 + 1))
                        } else {
                            (*u_row.add(cx), *v_row.add(cx))
                        };
                        write_bgr(
                            &mut dst_row[bx * 3..bx * 3 + 3],
                            y,
                            u,
                            v,
                            y_off,
                            cy,
                            crv,
                            cgu,
                            cgv,
                            cbu,
                        );
                    }
                }
                Rotation::Deg270 => {
                    let sx = src_w - 1 - dy;
                    let cx = (sx >> cx_shift).min(cw_max);
                    for bx in 0..box_w {
                        let sy = x_lut[bx];
                        let cy_row = (sy >> cy_shift).min(ch_max);
                        let y = *y_ptr.offset((sy as isize) * y_stride).add(sx);
                        let u_row = u_ptr.offset((cy_row as isize) * u_stride);
                        let (u, v) = if is_nv12 {
                            (*u_row.add(cx * 2), *u_row.add(cx * 2 + 1))
                        } else {
                            let v_row = v_ptr.offset((cy_row as isize) * v_stride);
                            (*u_row.add(cx), *v_row.add(cx))
                        };
                        write_bgr(
                            &mut dst_row[bx * 3..bx * 3 + 3],
                            y,
                            u,
                            v,
                            y_off,
                            cy,
                            crv,
                            cgu,
                            cgv,
                            cbu,
                        );
                    }
                }
            }
        }
    }
}

/// Blits an RGBA8888 top-down `VideoFrame` (with rotation applied) centered onto a 1920x1080
/// bottom-up DirectShow BGR24 buffer (`VCAM_W * VCAM_H * 3` bytes).
fn blit_frame_to_bgr24_bottom_up(frame: &VideoFrame, rot: Rotation, dst: &mut [u8]) {
    let src_w = frame.width;
    let src_h = frame.height;
    if src_w == 0 || src_h == 0 {
        dst.fill(10);
        return;
    }

    let (disp_w, disp_h) = match rot {
        Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
        Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
    };

    let scale = (VCAM_W as f32 / disp_w as f32).min(VCAM_H as f32 / disp_h as f32);
    let box_w = ((disp_w as f32 * scale).round() as usize).clamp(1, VCAM_W);
    let box_h = ((disp_h as f32 * scale).round() as usize).clamp(1, VCAM_H);
    let off_x = (VCAM_W - box_w) / 2;
    let off_y = (VCAM_H - box_h) / 2;

    if box_w < VCAM_W || box_h < VCAM_H {
        clear_bgr24_margins_bottom_up(dst, off_x, off_y, box_w, box_h);
    }

    // Precompute X lookup table once per frame (only 1920 entries)
    let mut x_lut = [0usize; VCAM_W];
    for (bx, slot) in x_lut.iter_mut().enumerate().take(box_w) {
        *slot = ((bx * disp_w) / box_w).min(disp_w - 1);
    }

    let rgba = frame.rgba_bytes();
    for by in 0..box_h {
        let dy = ((by * disp_h) / box_h).min(disp_h - 1);
        let out_y_top = off_y + by;
        let dib_row = (VCAM_H - 1 - out_y_top) * (VCAM_W * 3);
        let dst_row = &mut dst[dib_row + off_x * 3..dib_row + (off_x + box_w) * 3];

        match rot {
            Rotation::Deg0 => {
                let src_row_base = dy * src_w * 4;
                for (bx, &sx) in x_lut.iter().enumerate().take(box_w) {
                    let si = src_row_base + sx * 4;
                    let di = bx * 3;
                    dst_row[di] = rgba[si + 2];
                    dst_row[di + 1] = rgba[si + 1];
                    dst_row[di + 2] = rgba[si];
                }
            }
            Rotation::Deg90 => {
                let sy_const = src_h - 1;
                for (bx, &lx) in x_lut.iter().enumerate().take(box_w) {
                    let sx = dy;
                    let sy = sy_const - lx;
                    let si = (sy * src_w + sx) * 4;
                    let di = bx * 3;
                    dst_row[di] = rgba[si + 2];
                    dst_row[di + 1] = rgba[si + 1];
                    dst_row[di + 2] = rgba[si];
                }
            }
            Rotation::Deg180 => {
                let sy = src_h - 1 - dy;
                let src_row_base = sy * src_w * 4;
                let sx_max = src_w - 1;
                for (bx, &lx) in x_lut.iter().enumerate().take(box_w) {
                    let si = src_row_base + (sx_max - lx) * 4;
                    let di = bx * 3;
                    dst_row[di] = rgba[si + 2];
                    dst_row[di + 1] = rgba[si + 1];
                    dst_row[di + 2] = rgba[si];
                }
            }
            Rotation::Deg270 => {
                let sx = src_w - 1 - dy;
                for (bx, &sy) in x_lut.iter().enumerate().take(box_w) {
                    let si = (sy * src_w + sx) * 4;
                    let di = bx * 3;
                    dst_row[di] = rgba[si + 2];
                    dst_row[di + 1] = rgba[si + 1];
                    dst_row[di + 2] = rgba[si];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_direct_yuv_to_bgr24_bt601_and_bt709_accuracy_and_margins() {
        // Y=140, U=90, V=200 (full range):
        // BT.601 -> R~241, G~102, B~73
        // BT.709 -> R~253, G~113, B~69
        let w = 1179usize;
        let h = 2556usize;
        let plane = w * h;
        let mut data = vec![0u8; plane * 3];
        data[..plane].fill(140);
        data[plane..plane * 2].fill(90);
        data[plane * 2..].fill(200);
        let yuv = YuvVideoFrame::from_packed(w, h, YuvChromaLayout::I444, true, data, 1, None);

        let mut dst = vec![0xEEu8; SHM_SLOT_BYTES];
        blit_yuv_to_bgr24_bottom_up(&yuv, VideoColorSpace::Bt601, Rotation::Deg0, &mut dst);

        // Center pixel must match BT.601 BGR = (73, 102, 241)
        let center_off = (VCAM_H / 2) * (VCAM_W * 3) + (VCAM_W / 2) * 3;
        let (b, g, r) = (dst[center_off], dst[center_off + 1], dst[center_off + 2]);
        assert!(
            (r as i32 - 241).abs() <= 2
                && (g as i32 - 102).abs() <= 2
                && (b as i32 - 73).abs() <= 2,
            "VCam direct YUV BT.601 mismatch: got RGB=({r},{g},{b})"
        );
        // Left pillarbox margin (x=4) must be cleanly cleared to 10 (not stale 0xEE)
        let left_margin = (VCAM_H / 2) * (VCAM_W * 3) + 4 * 3;
        assert_eq!((dst[left_margin], dst[left_margin + 1], dst[left_margin + 2]), (10, 10, 10));

        // Rotated landscape (Deg270) with BT.709
        blit_yuv_to_bgr24_bottom_up(&yuv, VideoColorSpace::Bt709, Rotation::Deg270, &mut dst);
        let (b7, g7, r7) = (dst[center_off], dst[center_off + 1], dst[center_off + 2]);
        assert!(
            (r7 as i32 - 253).abs() <= 2
                && (g7 as i32 - 113).abs() <= 2
                && (b7 as i32 - 69).abs() <= 2,
            "VCam direct YUV BT.709 Deg270 mismatch: got RGB=({r7},{g7},{b7})"
        );
    }
}
