use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::bounded;
use tracing::{info, warn};

use crate::audio::AudioPlayer;
use crate::state::{FrameStore, Rotation, VideoFrame};

const SHM_VIDEO_MAGIC: u32 = 0x5358_5643; // "SXVC"
const SHM_AUDIO_MAGIC: u32 = 0x5358_5641; // "SXVA"
const VCAM_W: usize = 1920;
const VCAM_H: usize = 1080;
const SHM_SLOT_BYTES: usize = VCAM_W * VCAM_H * 3;
const SHM_VIDEO_TOTAL: usize = 64 + SHM_SLOT_BYTES * 2;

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
}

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

fn find_vcam_dll() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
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
pub struct VirtualCamBridge {
    stop: Arc<AtomicBool>,
    rotation_code: Arc<AtomicU8>,
    video_shm: Arc<OwnedShm>,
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

        let video_shm = Arc::new(OwnedShm::create(
            "Local\\ScreenX_VCam_Video_v1",
            SHM_VIDEO_TOTAL,
        )?);
        let audio_shm = Arc::new(OwnedShm::create(
            "Local\\ScreenX_VCam_Audio_v1",
            SHM_AUDIO_TOTAL,
        )?);

        // Initialize headers
        unsafe {
            ptr::write_bytes(video_shm.ptr, 12, SHM_VIDEO_TOTAL);
            let vhdr = &*(video_shm.ptr as *const VideoShmHeader);
            vhdr.width.store(VCAM_W as u32, Ordering::Relaxed);
            vhdr.height.store(VCAM_H as u32, Ordering::Relaxed);
            vhdr.active_slot.store(0, Ordering::Relaxed);
            vhdr.seq.store(0, Ordering::Relaxed);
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

        let (v_tx, v_rx) = bounded::<Arc<VideoFrame>>(2);
        let (a_tx, a_rx) = bounded::<Vec<i16>>(16);

        // Seed immediately if a frame is already visible on screen
        if let Some(cur) = frames.latest() {
            let _ = v_tx.try_send(cur);
        }

        frames.set_vcam_tap(Some(v_tx));
        audio.set_vcam_tap(Some(a_tx));

        let v_stop = Arc::clone(&stop);
        let v_shm = Arc::clone(&video_shm);
        let v_rot = Arc::clone(&rotation_code);
        let video_thread = std::thread::Builder::new()
            .name("vcam-shm-video".into())
            .spawn(move || {
                let epoch = Instant::now();
                let mut seq: u32 = 0;
                while !v_stop.load(Ordering::Relaxed) {
                    let Ok(frame) = v_rx.recv_timeout(Duration::from_millis(100)) else {
                        continue;
                    };
                    let rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
                    unsafe {
                        let hdr = &*(v_shm.ptr as *const VideoShmHeader);
                        let next_slot = ((hdr.active_slot.load(Ordering::Relaxed) as usize) ^ 1) & 1;
                        let dst_slot = std::slice::from_raw_parts_mut(
                            v_shm.ptr.add(64 + next_slot * SHM_SLOT_BYTES),
                            SHM_SLOT_BYTES,
                        );
                        blit_frame_to_bgr24_bottom_up(&frame, rot, dst_slot);
                        seq = seq.wrapping_add(1);
                        hdr.seq.store(seq, Ordering::Relaxed);
                        hdr.last_tick_ms
                            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                        hdr.active_slot.store(next_slot as u32, Ordering::Release);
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
            video_shm,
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
    }
}

impl Drop for VirtualCamBridge {
    fn drop(&mut self) {
        self.frames.set_vcam_tap(None);
        self.audio.set_vcam_tap(None);
        self.stop.store(true, Ordering::Relaxed);
        unsafe {
            let vhdr = &*(self.video_shm.ptr as *const VideoShmHeader);
            vhdr.active.store(0, Ordering::Release);
            let ahdr = &*(self.audio_shm.ptr as *const AudioShmHeader);
            ahdr.active.store(0, Ordering::Release);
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

    // Clear pillarbox/letterbox margins to clean dark obsidian (#0A0C10)
    if box_w < VCAM_W || box_h < VCAM_H {
        dst.fill(10);
    }

    // Precompute X lookup table once per frame (only 1920 entries)
    let mut x_lut = [0usize; VCAM_W];
    for bx in 0..box_w {
        x_lut[bx] = ((bx * disp_w) / box_w).min(disp_w - 1);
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
                for bx in 0..box_w {
                    let si = src_row_base + x_lut[bx] * 4;
                    let di = bx * 3;
                    dst_row[di] = rgba[si + 2];
                    dst_row[di + 1] = rgba[si + 1];
                    dst_row[di + 2] = rgba[si];
                }
            }
            Rotation::Deg90 => {
                let sy_const = src_h - 1;
                for bx in 0..box_w {
                    let sx = dy;
                    let sy = sy_const - x_lut[bx];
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
                for bx in 0..box_w {
                    let si = src_row_base + (sx_max - x_lut[bx]) * 4;
                    let di = bx * 3;
                    dst_row[di] = rgba[si + 2];
                    dst_row[di + 1] = rgba[si + 1];
                    dst_row[di + 2] = rgba[si];
                }
            }
            Rotation::Deg270 => {
                let sx = src_w - 1 - dy;
                for bx in 0..box_w {
                    let sy = x_lut[bx];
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
