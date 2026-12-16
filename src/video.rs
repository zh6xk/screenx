use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use tracing::{debug, info, warn};

use crate::state::{FrameStore, Rotation, VideoFrame};

/// Zero-dependency native H.264 Annex-B decoder powered by bundled Cisco OpenH264.
pub struct H264Decoder {
    decoder: Decoder,
    seq: u64,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        let decoder = Decoder::new().context("Failed to initialize OpenH264 decoder")?;
        Ok(Self { decoder, seq: 0 })
    }

    /// Decode an Annex-B H.264 NAL buffer directly into a zero-copy `egui::ColorImage` buffer.
    pub fn decode_annex_b(&mut self, annex_b: &[u8]) -> Option<VideoFrame> {
        match self.decoder.decode(annex_b) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                if w == 0 || h == 0 {
                    return None;
                }
                let mut pixels = alloc_zeroed_pixels(w * h);
                const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);
                let raw_dst = unsafe {
                    std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), pixels.len() * 4)
                };
                yuv.write_rgba8(raw_dst);
                clean_idle_dynamic_island(&mut pixels, w, h);
                self.seq += 1;
                Some(VideoFrame::from_color_image(
                    egui::ColorImage::new([w, h], pixels),
                    self.seq,
                ))
            }
            Ok(None) => None,
            Err(e) => {
                debug!("OpenH264 decode skip: {e:?}");
                None
            }
        }
    }
}

/// Converts AVCC length-prefixed NAL units (4-byte big-endian length prefix) to Annex-B (`00 00 00 01`).
pub fn avcc_to_annex_b(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    let mut i = 0;
    while i + 4 <= data.len() {
        let len = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        i += 4;
        if len == 0 || i + len > data.len() {
            break;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&data[i..i + len]);
        i += len;
    }
    out
}

/// Parses an AVCDecoderConfigurationRecord (AirPlay mirroring payload type 1) into Annex-B SPS/PPS NALs.
pub fn parse_avcc_config_to_annex_b(cfg: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if cfg.len() < 7 {
        return out;
    }
    let num_sps = (cfg[5] & 0x1F) as usize;
    let mut pos = 6;
    for _ in 0..num_sps {
        if pos + 2 > cfg.len() {
            return out;
        }
        let len = u16::from_be_bytes([cfg[pos], cfg[pos + 1]]) as usize;
        pos += 2;
        if pos + len > cfg.len() {
            return out;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&cfg[pos..pos + len]);
        pos += len;
    }
    if pos >= cfg.len() {
        return out;
    }
    let num_pps = cfg[pos] as usize;
    pos += 1;
    for _ in 0..num_pps {
        if pos + 2 > cfg.len() {
            return out;
        }
        let len = u16::from_be_bytes([cfg[pos], cfg[pos + 1]]) as usize;
        pos += 2;
        if pos + len > cfg.len() {
            return out;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&cfg[pos..pos + len]);
        pos += len;
    }
    out
}

/// Ultra-low-latency FFmpeg subprocess decoder for HEVC/H.265 (iOS 17+ CoreDevice `display_stream`).
/// - Uses Windows D3D11VA GPU hardware decoding (`-hwaccel d3d11va`, auto-falling back to slice-threaded CPU)
///   with `-fflags +nobuffer -flags +low_delay`.
/// - Appends an HEVC Access Unit Delimiter (AUD) after each frame so FFmpeg flushes frame N immediately
///   without waiting 16.67 ms for frame N+1.
/// - Primes the first IDR once so `avformat_find_stream_info` under `+nobuffer` never eats the reference frame.
/// - Uses a 16 MB Win32 kernel pipe buffer for stdout so a 12 MB native Retina RGBA frame transfers in
///   a single I/O operation instead of ~3,000 4 KB pipe context switches.
/// - Reads pixels directly into `egui::ColorImage` for zero-copy upload to wgpu on the UI thread.
pub struct HevcPipeDecoder {
    child: Child,
    nal_tx: Option<crossbeam_channel::Sender<Vec<u8>>>,
    running: Arc<AtomicBool>,
}

/// HEVC Access Unit Delimiter (NAL type 35 = 0x46>>1) to immediately flush the raw HEVC parser.
const HEVC_AUD_NAL: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50];
/// H.264 Access Unit Delimiter (NAL type 9 = 0x09) to immediately flush the raw H.264 parser.
const H264_AUD_NAL: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x09, 0xF0];

#[cfg(windows)]
fn create_large_pipe(buffer_bytes: u32, child_reads: bool) -> Result<(std::fs::File, Stdio)> {
    use std::os::windows::io::FromRawHandle;
    use windows::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
    };
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::Pipes::CreatePipe;

    let mut read_h = HANDLE::default();
    let mut write_h = HANDLE::default();
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: true.into(),
    };
    unsafe {
        CreatePipe(&mut read_h, &mut write_h, Some(&sa), buffer_bytes)
            .context("Win32 CreatePipe failed")?;
        // Ensure parent handle is NOT inherited by child process so EOF/close works cleanly.
        if child_reads {
            let _ = SetHandleInformation(write_h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            let parent_file = std::fs::File::from_raw_handle(write_h.0);
            let child_stdio = Stdio::from_raw_handle(read_h.0);
            Ok((parent_file, child_stdio))
        } else {
            let _ = SetHandleInformation(read_h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            let parent_file = std::fs::File::from_raw_handle(read_h.0);
            let child_stdio = Stdio::from_raw_handle(write_h.0);
            Ok((parent_file, child_stdio))
        }
    }
}

/// Allocates a zeroed `Vec<egui::Color32>` using the OS zero-page allocator (`alloc_zeroed`)
/// instead of a per-element fill loop, saving ~20ms in debug and avoiding unnecessary writes.
fn alloc_zeroed_pixels(len: usize) -> Vec<egui::Color32> {
    if len == 0 {
        return Vec::new();
    }
    let layout = std::alloc::Layout::array::<egui::Color32>(len).expect("pixel layout overflow");
    let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    unsafe { Vec::from_raw_parts(ptr.cast::<egui::Color32>(), len, len) }
}

/// Fast, zero-process check for NVIDIA CUDA runtime on Windows.
fn has_nvidia_cuda() -> bool {
    #[cfg(windows)]
    {
        std::path::Path::new(r"C:\Windows\System32\nvcuda.dll").exists()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

impl HevcPipeDecoder {
    pub fn spawn(
        frames: Arc<FrameStore>,
        transport_label: String,
    ) -> Result<Self> {
        Self::spawn_codec(frames, transport_label, false, false)
    }

    #[allow(dead_code)]
    pub fn spawn_h264(
        frames: Arc<FrameStore>,
        transport_label: String,
        force_cpu: bool,
    ) -> Result<Self> {
        Self::spawn_codec(frames, transport_label, true, force_cpu)
    }

    pub fn spawn_codec(
        frames: Arc<FrameStore>,
        transport_label: String,
        is_h264: bool,
        force_cpu: bool,
    ) -> Result<Self> {
        let fmt_arg = if is_h264 { "h264" } else { "hevc" };
        let codec_label = if is_h264 { "H.264" } else { "HEVC" };
        let aud_nal: &'static [u8] = if is_h264 { H264_AUD_NAL } else { HEVC_AUD_NAL };
        let queue_cap = if is_h264 { 24 } else { 8 };

        let args: Vec<&str> = if !force_cpu && has_nvidia_cuda() {
            info!("Using NVIDIA CUDA hardware {codec_label} decoder (low-latency mode)");
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-fflags",
                "+nobuffer",
                "-hwaccel",
                "cuda",
                "-threads",
                "1",
                "-flags",
                "+low_delay",
                "-probesize",
                "4096",
                "-analyzeduration",
                "0",
                "-avioflags",
                "direct",
                "-f",
                fmt_arg,
                "-i",
                "pipe:0",
                "-sws_flags",
                "fast_bilinear",
                "-pix_fmt",
                "rgba",
                "-fps_mode",
                "passthrough",
                "-flush_packets",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "pam",
                "pipe:1",
            ]
        } else {
            info!("Using multi-threaded slice CPU {codec_label} decoder (low-latency mode)");
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-fflags",
                "+nobuffer",
                "-threads",
                "8",
                "-thread_type",
                "slice",
                "-flags",
                "+low_delay",
                "-flags2",
                "+fast",
                "-probesize",
                "4096",
                "-analyzeduration",
                "0",
                "-avioflags",
                "direct",
                "-f",
                fmt_arg,
                "-i",
                "pipe:0",
                "-sws_flags",
                "fast_bilinear",
                "-pix_fmt",
                "rgba",
                "-fps_mode",
                "passthrough",
                "-flush_packets",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "pam",
                "pipe:1",
            ]
        };
        Self::spawn_with_options(frames, transport_label, &args, aud_nal, codec_label, queue_cap)
    }

    #[allow(dead_code)]
    pub fn spawn_with_args(
        frames: Arc<FrameStore>,
        transport_label: String,
        ffmpeg_args: &[&str],
    ) -> Result<Self> {
        Self::spawn_with_options(frames, transport_label, ffmpeg_args, HEVC_AUD_NAL, "HEVC", 8)
    }

    fn spawn_with_options(
        frames: Arc<FrameStore>,
        transport_label: String,
        ffmpeg_args: &[&str],
        aud_nal: &'static [u8],
        codec_label: &'static str,
        queue_cap: usize,
    ) -> Result<Self> {
        let mut cmd = Command::new("ffmpeg");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        #[cfg(windows)]
        let (mut stdin_writer, stdin_stdio, stdout_reader, stdout_stdio) = {
            let (in_w, in_child) = create_large_pipe(1024 * 1024, true)?;
            let (out_r, out_child) = create_large_pipe(16 * 1024 * 1024, false)?;
            (in_w, in_child, out_r, out_child)
        };

        #[cfg(not(windows))]
        let (stdin_stdio, stdout_stdio) = (Stdio::piped(), Stdio::piped());

        #[allow(unused_mut)]
        let mut child = cmd
            .args(ffmpeg_args)
            .stdin(stdin_stdio)
            .stdout(stdout_stdio)
            .stderr(Stdio::null())
            .spawn()
            .context("ffmpeg not found in PATH (needed for USB hardware video decoding)")?;

        #[cfg(not(windows))]
        let mut stdin_writer = child
            .stdin
            .take()
            .context("Failed to capture ffmpeg stdin")?;
        #[cfg(not(windows))]
        let stdout_reader = child
            .stdout
            .take()
            .context("Failed to capture ffmpeg stdout")?;

        let running = Arc::new(AtomicBool::new(true));

        let (nal_tx, nal_rx) = crossbeam_channel::bounded::<Vec<u8>>(queue_cap);
        let writer_running = Arc::clone(&running);
        std::thread::Builder::new()
            .name("video-pam-writer".into())
            .spawn(move || {
                let mut primed = false;
                let mut write_buf = Vec::with_capacity(128 * 1024);
                while writer_running.load(Ordering::Relaxed) {
                    let Ok(buf) = nal_rx.recv() else {
                        break;
                    };
                    write_buf.clear();
                    write_buf.extend_from_slice(&buf);
                    write_buf.extend_from_slice(aud_nal);
                    if !primed {
                        // Prime once so avformat_find_stream_info under +nobuffer probes cleanly
                        // without consuming the sole initial IDR reference picture.
                        write_buf.extend_from_slice(&buf);
                        write_buf.extend_from_slice(aud_nal);
                        primed = true;
                    }
                    if stdin_writer.write_all(&write_buf).is_err() {
                        break;
                    }
                }
            })?;

        let reader_running = Arc::clone(&running);
        std::thread::Builder::new()
            .name("video-pam-reader".into())
            .spawn(move || {
                let mut reader = std::io::BufReader::with_capacity(256 * 1024, stdout_reader);
                let mut seq = 0u64;

                while reader_running.load(Ordering::Relaxed) {
                    let Some((w, h, depth)) = read_pam_header(&mut reader) else {
                        break;
                    };
                    if depth != 4 {
                        break;
                    }
                    let mut pixels = alloc_zeroed_pixels(w * h);
                    const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);
                    let raw_dst = unsafe {
                        std::slice::from_raw_parts_mut(
                            pixels.as_mut_ptr().cast::<u8>(),
                            pixels.len() * 4,
                        )
                    };
                    if reader.read_exact(raw_dst).is_err() {
                        break;
                    }

                    clean_idle_dynamic_island(&mut pixels, w, h);

                    seq += 1;
                    if seq % 15 == 1 {
                        if let Some(rot) = detect_visual_orientation(&pixels, w, h) {
                            frames.report_visual_rotation(rot);
                        }
                    }
                    let image = egui::ColorImage::new([w, h], pixels);
                    frames.push_frame(
                        VideoFrame::from_color_image(image, seq),
                        codec_label,
                        &transport_label,
                    );
                }
                reader_running.store(false, Ordering::Relaxed);
                info!("{codec_label} PAM pipe reader exited");
            })?;

        Ok(Self {
            child,
            nal_tx: Some(nal_tx),
            running,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn push_nal(&mut self, annex_b: Vec<u8>) -> Result<()> {
        if let Some(tx) = self.nal_tx.as_ref() {
            match tx.try_send(annex_b) {
                Ok(()) | Err(crossbeam_channel::TrySendError::Full(_)) => {}
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    anyhow::bail!("Video writer channel closed");
                }
            }
        }
        Ok(())
    }

    /// Reliable push for lossless USB Bulk streams (Dock Connector) so inter-coded P-frames are never dropped.
    pub fn push_nal_reliable(&mut self, annex_b: Vec<u8>) -> Result<()> {
        if let Some(tx) = self.nal_tx.as_ref() {
            tx.send_timeout(annex_b, std::time::Duration::from_millis(250))
                .map_err(|e| anyhow::anyhow!("Video writer channel stalled or closed: {e}"))?;
        }
        Ok(())
    }
}

/// Reads a binary PAM (`P7`) header produced by `ffmpeg -vcodec pam -pix_fmt rgba`:
/// `P7\nWIDTH <w>\nHEIGHT <h>\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n`
fn read_pam_header<R: std::io::BufRead>(r: &mut R) -> Option<(usize, usize, usize)> {
    let mut line = String::with_capacity(64);
    if r.read_line(&mut line).ok()? == 0 {
        return None;
    }
    if line.trim() != "P7" {
        return None;
    }

    let mut width = 0usize;
    let mut height = 0usize;
    let mut depth = 0usize;

    loop {
        line.clear();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim();
        if trimmed == "ENDHDR" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("WIDTH ") {
            width = rest.trim().parse().ok()?;
        } else if let Some(rest) = trimmed.strip_prefix("HEIGHT ") {
            height = rest.trim().parse().ok()?;
        } else if let Some(rest) = trimmed.strip_prefix("DEPTH ") {
            depth = rest.trim().parse().ok()?;
        }
    }

    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    Some((width, height, depth))
}

impl Drop for HevcPipeDecoder {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.nal_tx.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Interactive 60fps synthetic iOS preview renderer so the user can immediately test
/// the macOS frosted window, dark/light themes, WinRT OCR copy-paste, and PIN unlock
/// even before connecting a physical iPhone/iPad.
pub fn spawn_demo_stream(frames: Arc<FrameStore>, stop_flag: Arc<AtomicBool>) {
    std::thread::Builder::new()
        .name("demo-60fps".into())
        .spawn(move || {
            let w: usize = 390;
            let h: usize = 844;
            let start = Instant::now();
            let mut seq = 0u64;
            let frame_interval = Duration::from_micros(16_667); // 60 fps

            frames.set_control_status(true, "Interactive Preview");
            while !stop_flag.load(Ordering::Relaxed) {
                let tick_start = Instant::now();
                let t = start.elapsed().as_secs_f32();
                let mut pixels = alloc_zeroed_pixels(w * h);
                const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);
                let rgba = unsafe {
                    std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), pixels.len() * 4)
                };

                // Rich iOS-style animated gradient wallpaper
                for y in 0..h {
                    let fy = y as f32 / h as f32;
                    for x in 0..w {
                        let fx = x as f32 / w as f32;
                        let wave = ((fx * 3.2 + t * 0.65).sin() * 0.5 + 0.5)
                            * ((fy * 2.5 - t * 0.45).cos() * 0.5 + 0.5);
                        let r = (18.0 + 48.0 * wave + 32.0 * (1.0 - fy)).clamp(0.0, 255.0) as u8;
                        let g = (28.0 + 75.0 * fy + 45.0 * wave).clamp(0.0, 255.0) as u8;
                        let b = (68.0 + 135.0 * (1.0 - fy * 0.4) + 30.0 * wave).clamp(0.0, 255.0) as u8;
                        let idx = (y * w + x) * 4;
                        rgba[idx] = r;
                        rgba[idx + 1] = g;
                        rgba[idx + 2] = b;
                        rgba[idx + 3] = 255;
                    }
                }

                // Dynamic Island pill
                fill_rounded_rect(rgba, w, h, 132, 14, 126, 34, 17, [10, 10, 14, 245]);

                // Frosted notification card with crisp bitmap text for real Windows OCR testing!
                fill_rounded_rect(rgba, w, h, 24, 210, 342, 152, 22, [245, 248, 255, 232]);
                draw_bitmap_text(rgba, w, h, 44, 234, 2, "SCREENX LIVE PREVIEW", [20, 24, 34, 255]);
                draw_bitmap_text(rgba, w, h, 44, 268, 2, "SMOOTH 60FPS MIRROR", [45, 58, 82, 255]);
                draw_bitmap_text(rgba, w, h, 44, 300, 2, "CODE: 482910", [16, 110, 220, 255]);
                draw_bitmap_text(rgba, w, h, 44, 332, 2, "TRY OCR COPY NOW", [70, 82, 104, 255]);

                // Clock text at top
                draw_bitmap_text(rgba, w, h, 122, 92, 5, "09:41", [255, 255, 255, 245]);

                // Second glass card (status widget)
                fill_rounded_rect(rgba, w, h, 24, 386, 342, 110, 22, [22, 28, 44, 195]);
                draw_bitmap_text(rgba, w, h, 44, 410, 2, "USB + AIRPLAY READY", [235, 242, 255, 255]);
                draw_bitmap_text(rgba, w, h, 44, 446, 2, "WIN10/11 FROSTED UI", [140, 200, 255, 255]);

                // Bottom iOS dock
                fill_rounded_rect(rgba, w, h, 20, 728, 350, 86, 28, [255, 255, 255, 52]);
                let icon_colors = [
                    [52, 199, 89, 255],
                    [10, 132, 255, 255],
                    [255, 159, 10, 255],
                    [255, 55, 95, 255],
                ];
                for (i, col) in icon_colors.iter().enumerate() {
                    let ix = 42 + i * 82;
                    let bob = ((t * 2.2 + i as f32 * 0.9).sin() * 2.0) as i32;
                    fill_rounded_rect(
                        rgba,
                        w,
                        h,
                        ix,
                        (742 + bob) as usize,
                        58,
                        58,
                        14,
                        *col,
                    );
                }

                // Home indicator
                fill_rounded_rect(rgba, w, h, 126, 828, 138, 5, 2, [255, 255, 255, 220]);

                seq += 1;
                frames.push_frame(
                    VideoFrame::from_color_image(egui::ColorImage::new([w, h], pixels), seq),
                    "RGBA",
                    "Preview",
                );

                let elapsed = tick_start.elapsed();
                if elapsed < frame_interval {
                    std::thread::sleep(frame_interval - elapsed);
                }
            }
            warn!("Demo preview stream stopped");
        })
        .ok();
}

fn fill_rounded_rect(
    rgba: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    rw: usize,
    rh: usize,
    r: usize,
    color: [u8; 4],
) {
    let alpha = color[3] as f32 / 255.0;
    let inv = 1.0 - alpha;
    let x1 = (x0 + rw).min(w);
    let y1 = (y0 + rh).min(h);
    let rf = r as f32;
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = if x < x0 + r {
                (x0 + r - x) as f32
            } else if x >= x1.saturating_sub(r) {
                (x + 1 - x1.saturating_sub(r)) as f32
            } else {
                0.0
            };
            let dy = if y < y0 + r {
                (y0 + r - y) as f32
            } else if y >= y1.saturating_sub(r) {
                (y + 1 - y1.saturating_sub(r)) as f32
            } else {
                0.0
            };
            if dx * dx + dy * dy > rf * rf {
                continue;
            }
            let idx = (y * w + x) * 4;
            rgba[idx] = (color[0] as f32 * alpha + rgba[idx] as f32 * inv) as u8;
            rgba[idx + 1] = (color[1] as f32 * alpha + rgba[idx + 1] as f32 * inv) as u8;
            rgba[idx + 2] = (color[2] as f32 * alpha + rgba[idx + 2] as f32 * inv) as u8;
            rgba[idx + 3] = 255;
        }
    }
}

/// Tiny crisp 5x7 uppercase/digit bitmap font for legible demo OCR text.
fn draw_bitmap_text(
    rgba: &mut [u8],
    w: usize,
    h: usize,
    x0: usize,
    y0: usize,
    scale: usize,
    text: &str,
    color: [u8; 4],
) {
    let mut cx = x0;
    for ch in text.chars() {
        let glyph = glyph_5x7(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if (bits >> (4 - col)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + col * scale + sx;
                            let py = y0 + row * scale + sy;
                            if px < w && py < h {
                                let idx = (py * w + px) * 4;
                                rgba[idx] = color[0];
                                rgba[idx + 1] = color[1];
                                rgba[idx + 2] = color[2];
                                rgba[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        _ => [0x00; 7],
    }
}

/// Seamlessly removes the idle black Dynamic Island cutout pill baked by iOS CoreDevice
/// when NO microphone/camera privacy dot or Live Activity content is active inside it.
pub fn clean_idle_dynamic_island(pixels: &mut [egui::Color32], w: usize, h: usize) {
    if w < 240 || h < 240 || pixels.len() != w * h {
        return;
    }

    // CoreDevice always delivers native portrait dimensions (h > w), even during Landscape games.
    if h > w {
        clean_idle_island_portrait(pixels, w, h);
    }
}

fn clean_idle_island_portrait(pixels: &mut [egui::Color32], w: usize, h: usize) {
    // Dynamic Island sits centered horizontally (~0.31..0.69 * w) near the top (~0.008..0.066 * h).
    let x_scan_min = ((w as f32 * 0.30) as usize).min(w - 1);
    let x_scan_max = ((w as f32 * 0.70) as usize).min(w - 1);
    let y_scan_min = ((h as f32 * 0.007) as usize).max(3).min(h - 4);
    let y_scan_max = ((h as f32 * 0.068) as usize).min(h - 4);
    if x_scan_min >= x_scan_max || y_scan_min + 12 >= y_scan_max {
        return;
    }

    #[inline]
    fn is_pill_black(c: egui::Color32) -> bool {
        c.r() <= 20 && c.g() <= 20 && c.b() <= 20
    }

    #[inline]
    fn is_active_indicator_pixel(c: egui::Color32) -> bool {
        let max_ch = c.r().max(c.g()).max(c.b());
        max_ch > 40
    }

    // Quick reject: center of Dynamic Island (x = 0.50*w, y = 0.033*h) must be pure pill black,
    // and must NOT be an expanded Live Activity wider than standard idle pill (check x = 0.25*w & 0.75*w).
    let mid_y = ((h as f32 * 0.033) as usize).clamp(y_scan_min, y_scan_max);
    if !is_pill_black(pixels[mid_y * w + w / 2]) {
        return;
    }
    let left_probe_x = (w as f32 * 0.24) as usize;
    let right_probe_x = (w as f32 * 0.76) as usize;
    if is_pill_black(pixels[mid_y * w + left_probe_x])
        && is_pill_black(pixels[mid_y * w + right_probe_x])
    {
        // Either full-screen black background or wide expanded Live Activity -> no-op needed.
        return;
    }

    let min_core_h = ((h as f32 * 0.022) as usize).max(6);
    let max_core_h = ((h as f32 * 0.054) as usize).max(min_core_h + 4);

    let span_len = x_scan_max - x_scan_min + 1;
    let mut col_bounds: Vec<Option<(usize, usize)>> = vec![None; span_len];
    let mut sandwiched_active_cols = 0usize;
    let mut valid_pill_cols = 0usize;

    for (idx, x) in (x_scan_min..=x_scan_max).enumerate() {
        let mut first_dark: Option<usize> = None;
        let mut last_dark: usize = 0;
        for y in y_scan_min..=y_scan_max {
            if is_pill_black(pixels[y * w + x]) {
                if first_dark.is_none() {
                    first_dark = Some(y);
                }
                last_dark = y;
            }
        }

        let Some(y0) = first_dark else {
            continue;
        };
        let y1 = last_dark;

        // Must detach cleanly from scan ceiling/floor (otherwise background itself is black there)
        if y0 <= y_scan_min + 1 || y1 >= y_scan_max - 1 {
            continue;
        }
        let run_h = y1 - y0 + 1;
        if run_h > max_core_h {
            // Expanded Dynamic Island vertically -> abort without touching
            return;
        }

        // Check if ANY bright pixel (orange mic dot, green cam dot, text/icon) sits inside [y0..=y1]
        let mut has_inner_activity = false;
        for y in y0..=y1 {
            if is_active_indicator_pixel(pixels[y * w + x]) {
                has_inner_activity = true;
                break;
            }
        }
        if has_inner_activity {
            sandwiched_active_cols += 1;
            if sandwiched_active_cols >= 3 {
                // Active microphone/camera indicator or Live Activity detected -> preserve Dynamic Island!
                return;
            }
        }

        if run_h >= 4 {
            col_bounds[idx] = Some((y0, y1));
            if run_h >= min_core_h {
                valid_pill_cols += 1;
            }
        }
    }

    // Require a genuine Dynamic Island capsule width (~0.18..0.38 of portrait width)
    let min_expected_cols = (w as f32 * 0.16) as usize;
    let max_expected_cols = (w as f32 * 0.39) as usize;
    if valid_pill_cols < min_expected_cols || valid_pill_cols > max_expected_cols {
        return;
    }

    // Seamless vertical (portrait-Y) + anti-aliased 3px rim inpainting across each detected capsule column.
    // Because Landscape UI dividers lie along constant portrait-X, interpolating along portrait-Y
    // preserves horizontal banners, lines, and gradients across the former pill region!
    for (idx, bounds) in col_bounds.iter().copied().enumerate() {
        let Some((y0, y1)) = bounds else {
            continue;
        };
        let x = x_scan_min + idx;
        let top_anchor = y0.saturating_sub(3).max(1);
        let bot_anchor = (y1 + 3).min(h - 2);
        if bot_anchor <= top_anchor {
            continue;
        }

        // Light 3-tap horizontal average on anchors to avoid single-pixel noise streaks
        let xl = x.saturating_sub(1);
        let xr = (x + 1).min(w - 1);
        let top_c = avg3_color(
            pixels[top_anchor * w + xl],
            pixels[top_anchor * w + x],
            pixels[top_anchor * w + xr],
        );
        let bot_c = avg3_color(
            pixels[bot_anchor * w + xl],
            pixels[bot_anchor * w + x],
            pixels[bot_anchor * w + xr],
        );

        let span = (bot_anchor - top_anchor) as f32;
        for y in (top_anchor + 1)..bot_anchor {
            let t = (y - top_anchor) as f32 / span;
            let r = (top_c[0] * (1.0 - t) + bot_c[0] * t).round() as u8;
            let g = (top_c[1] * (1.0 - t) + bot_c[1] * t).round() as u8;
            let b = (top_c[2] * (1.0 - t) + bot_c[2] * t).round() as u8;
            pixels[y * w + x] = egui::Color32::from_rgba_unmultiplied(r, g, b, 255);
        }
    }
}

#[inline]
fn avg3_color(a: egui::Color32, b: egui::Color32, c: egui::Color32) -> [f32; 3] {
    [
        (a.r() as f32 + b.r() as f32 * 2.0 + c.r() as f32) * 0.25,
        (a.g() as f32 + b.g() as f32 * 2.0 + c.g() as f32) * 0.25,
        (a.b() as f32 + b.b() as f32 * 2.0 + c.b() as f32) * 0.25,
    ]
}

/// Fallback visual orientation detector when SpringBoardServices is not active (e.g. Wi-Fi AirPlay).
fn detect_visual_orientation(_pixels: &[egui::Color32], w: usize, h: usize) -> Option<Rotation> {
    if w > h {
        return Some(Rotation::Deg0);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_avcc_to_annex_b() {
        let avcc = [
            0x00, 0x00, 0x00, 0x03, 0x65, 0x88, 0x84, // NAL 1 (3 bytes)
            0x00, 0x00, 0x00, 0x02, 0x41, 0x9A, // NAL 2 (2 bytes)
        ];
        let annex = avcc_to_annex_b(&avcc);
        assert_eq!(
            annex,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x00, 0x00, 0x01, 0x41, 0x9A
            ]
        );
    }

    #[test]
    fn test_parse_avcc_config() {
        // Minimal AVCDecoderConfigurationRecord with 1 SPS (2 bytes) and 1 PPS (2 bytes)
        let cfg = [
            0x01, 0x64, 0x00, 0x28, 0xFF, // header
            0xE1, // 1 SPS
            0x00, 0x02, 0x67, 0x64, // SPS
            0x01, // 1 PPS
            0x00, 0x02, 0x68, 0xEE, // PPS
        ];
        let out = parse_avcc_config_to_annex_b(&cfg);
        assert_eq!(
            out,
            vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE]
        );
    }

    #[test]
    fn test_openh264_initializes() {
        assert!(H264Decoder::new().is_ok());
    }
}

