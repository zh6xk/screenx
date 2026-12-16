use std::collections::VecDeque;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::audio::{AudioPlayer, resample_stereo_i16};
use crate::state::{FrameStore, RecordMicMode, Rotation, VideoFrame};

pub struct ScreenRecorder {
    output_path: PathBuf,
    started_at: Instant,
    mic_label: String,
    stop: Arc<AtomicBool>,
    rotation_code: Arc<AtomicU8>,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    video_thread: Option<std::thread::JoinHandle<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
    child: Option<Child>,
}

struct MicCaptureHandle {
    _stream: cpal::Stream,
    pub device_name: String,
}

unsafe impl Send for MicCaptureHandle {}

impl ScreenRecorder {
    pub fn start(
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        mic_mode: RecordMicMode,
        initial_rotation: Rotation,
    ) -> Result<Self> {
        let first_frame = frames
            .latest()
            .context("Tunggu gambar layar iPhone tampil terlebih dahulu sebelum merekam")?;

        let (raw_w, raw_h) = match initial_rotation {
            Rotation::Deg0 | Rotation::Deg180 => (first_frame.width, first_frame.height),
            Rotation::Deg90 | Rotation::Deg270 => (first_frame.height, first_frame.width),
        };
        let (out_w, out_h) = compute_even_record_dims(raw_w, raw_h, 1920);

        let rec_dir = default_recordings_dir();
        std::fs::create_dir_all(&rec_dir).context("Gagal membuat folder rekaman ScreenX")?;
        let output_path = rec_dir.join(format!("ScreenX_{}.mp4", timestamp_slug()));

        // Use non-blocking localhost TCP listeners with 250ms write timeouts for BOTH video and audio
        // so writer threads can NEVER deadlock on Win32 pipes when stopping a recording!
        let video_listener =
            TcpListener::bind("127.0.0.1:0").context("Gagal membuka port video rekaman lokal")?;
        video_listener.set_nonblocking(true).ok();
        let video_port = video_listener.local_addr()?.port();

        let audio_listener =
            TcpListener::bind("127.0.0.1:0").context("Gagal membuka port audio rekaman lokal")?;
        audio_listener.set_nonblocking(true).ok();
        let audio_port = audio_listener.local_addr()?.port();

        let use_nvenc = has_nvidia_cuda();
        let child = spawn_ffmpeg_recorder(
            &output_path,
            out_w,
            out_h,
            video_port,
            audio_port,
            use_nvenc,
        )
        .or_else(|e| {
            if use_nvenc {
                warn!("NVENC recorder spawn fallback to CPU x264: {e}");
                spawn_ffmpeg_recorder(&output_path, out_w, out_h, video_port, audio_port, false)
            } else {
                Err(e)
            }
        })?;

        // Optional microphone capture ring (48 kHz interleaved stereo i16)
        let mic_ring = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(9_600)));
        let (mic_handle, mic_label) = match mic_mode {
            RecordMicMode::PhoneOnly => (None, "Audio HP Saja".to_string()),
            RecordMicMode::LaptopMic | RecordMicMode::PhoneMic => {
                match start_mic_capture(mic_mode, Arc::clone(&mic_ring)) {
                    Some(h) => {
                        let name = h.device_name.clone();
                        (Some(h), name)
                    }
                    None => {
                        warn!("Microphone device unavailable; recording pure iPhone audio");
                        (None, "Audio HP (Mic tidak terdeteksi)".to_string())
                    }
                }
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let rotation_code = Arc::new(AtomicU8::new(rotation_to_u8(initial_rotation)));
        let started_at = Instant::now();

        let (v_tx, v_rx) = bounded::<Arc<VideoFrame>>(4);
        let (a_tx, a_rx) = bounded::<Vec<i16>>(32);
        let _ = v_tx.try_send(first_frame);

        frames.set_recorder_tap(Some(v_tx));
        audio.set_recorder_tap(Some(a_tx));

        // 1. Audio Mixer + 10ms Lockstep Pacer Thread
        let a_stop = Arc::clone(&stop);
        let audio_thread = std::thread::Builder::new()
            .name("screenx-rec-audio".into())
            .spawn(move || {
                let _keep_mic_alive = mic_handle;
                let Some(mut tcp_stream) =
                    accept_with_stop(&audio_listener, &a_stop, Duration::from_secs(4))
                else {
                    return;
                };
                let _ = tcp_stream.set_nodelay(true);
                let _ = tcp_stream.set_write_timeout(Some(Duration::from_millis(250)));

                const CHUNK_STEREO_SAMPLES: usize = 480 * 2; // 10.0 ms @ 48 kHz stereo
                const MAX_RING_SAMPLES: usize = (48_000 * 2 * 60) / 1000; // 60 ms cap

                let mut phone_ring: VecDeque<i16> = VecDeque::with_capacity(9_600);
                let mut out_bytes = [0u8; CHUNK_STEREO_SAMPLES * 2];
                let pace_origin = Instant::now();
                let mut chunk_idx: u64 = 0;

                while !a_stop.load(Ordering::Relaxed) {
                    while let Ok(pcm) = a_rx.try_recv() {
                        for s in pcm {
                            phone_ring.push_back(s);
                        }
                    }
                    if phone_ring.len() > MAX_RING_SAMPLES {
                        let excess = (phone_ring.len() - (MAX_RING_SAMPLES / 2)) & !1;
                        phone_ring.drain(..excess);
                    }

                    {
                        let mut m_buf = mic_ring.lock();
                        if m_buf.len() > MAX_RING_SAMPLES {
                            let excess = (m_buf.len() - (MAX_RING_SAMPLES / 2)) & !1;
                            m_buf.drain(..excess);
                        }

                        for i in 0..CHUNK_STEREO_SAMPLES {
                            let p = phone_ring.pop_front().unwrap_or(0) as f32;
                            let m = m_buf.pop_front().unwrap_or(0) as f32;
                            let mixed = (p * 0.92 + m * 0.95).clamp(-32768.0, 32767.0) as i16;
                            let b = mixed.to_le_bytes();
                            out_bytes[i * 2] = b[0];
                            out_bytes[i * 2 + 1] = b[1];
                        }
                    }

                    if !write_all_interruptible(&mut tcp_stream, &out_bytes, &a_stop) {
                        break;
                    }

                    chunk_idx += 1;
                    let next_due = pace_origin + Duration::from_millis(chunk_idx * 10);
                    let now = Instant::now();
                    if next_due > now {
                        std::thread::sleep(next_due - now);
                    }
                }
                let _ = tcp_stream.shutdown(std::net::Shutdown::Both);
            })
            .ok();

        // 2. Video 60fps Lockstep CFR Pacer Thread
        let v_stop = Arc::clone(&stop);
        let v_rot = Arc::clone(&rotation_code);
        let video_thread = std::thread::Builder::new()
            .name("screenx-rec-video".into())
            .spawn(move || {
                let Some(mut video_stream) =
                    accept_with_stop(&video_listener, &v_stop, Duration::from_secs(4))
                else {
                    return;
                };
                let _ = video_stream.set_nodelay(true);
                let _ = video_stream.set_write_timeout(Some(Duration::from_millis(250)));

                let mut canvas = vec![0u8; out_w * out_h * 4];
                for px in canvas.chunks_exact_mut(4) {
                    px[0] = 8;
                    px[1] = 10;
                    px[2] = 14;
                    px[3] = 255;
                }
                let mut latest_cached: Option<Arc<VideoFrame>> = None;
                let mut cached_rot: Option<Rotation> = None;
                let pace_origin = Instant::now();
                let mut frame_idx: u64 = 0;

                while !v_stop.load(Ordering::Relaxed) {
                    let mut got_new = false;
                    while let Ok(f) = v_rx.try_recv() {
                        latest_cached = Some(f);
                        got_new = true;
                    }
                    let rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
                    if got_new || cached_rot != Some(rot) {
                        if let Some(ref f) = latest_cached {
                            blit_frame_to_rgba_canvas(f, rot, out_w, out_h, &mut canvas);
                            cached_rot = Some(rot);
                        }
                    }

                    if !write_all_interruptible(&mut video_stream, &canvas, &v_stop) {
                        break;
                    }

                    frame_idx += 1;
                    let next_due = pace_origin + Duration::from_nanos(frame_idx * 16_666_667);
                    let now = Instant::now();
                    if next_due > now {
                        std::thread::sleep(next_due - now);
                    }
                }
                let _ = video_stream.shutdown(std::net::Shutdown::Both);
            })
            .ok();

        info!(
            "ScreenX recording started -> {} ({}x{} @ 60fps, mic={})",
            output_path.display(),
            out_w,
            out_h,
            mic_label
        );

        Ok(Self {
            output_path,
            started_at,
            mic_label,
            stop,
            rotation_code,
            frames,
            audio,
            video_thread,
            audio_thread,
            child: Some(child),
        })
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn mic_label(&self) -> &str {
        &self.mic_label
    }

    pub fn set_rotation(&self, rot: Rotation) {
        self.rotation_code
            .store(rotation_to_u8(rot), Ordering::Relaxed);
    }

    /// Stops recording IMMEDIATELY without blocking the UI thread (0.0 ms freeze!).
    /// Spawns a background finalizer thread that flushes FFmpeg's MP4 trailer and sends the saved path.
    pub fn stop_async(mut self, done_tx: Sender<(PathBuf, Duration)>) {
        let dur = self.started_at.elapsed();
        let out_path = self.output_path.clone();

        self.frames.set_recorder_tap(None);
        self.audio.set_recorder_tap(None);
        self.stop.store(true, Ordering::Relaxed);

        let v_jh = self.video_thread.take();
        let a_jh = self.audio_thread.take();
        let child_opt = self.child.take();

        std::thread::Builder::new()
            .name("screenx-rec-finalize".into())
            .spawn(move || {
                finalize_recorder_handles(v_jh, a_jh, child_opt, Duration::from_secs(4));
                let _ = done_tx.send((out_path, dur));
            })
            .ok();
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        self.frames.set_recorder_tap(None);
        self.audio.set_recorder_tap(None);
        self.stop.store(true, Ordering::Relaxed);

        let v_jh = self.video_thread.take();
        let a_jh = self.audio_thread.take();
        let child_opt = self.child.take();

        if v_jh.is_some() || a_jh.is_some() || child_opt.is_some() {
            // Never block UI/drop caller; finalize asynchronously
            std::thread::Builder::new()
                .name("screenx-rec-drop".into())
                .spawn(move || {
                    finalize_recorder_handles(v_jh, a_jh, child_opt, Duration::from_millis(1500));
                })
                .ok();
        }
    }
}

fn finalize_recorder_handles(
    v_jh: Option<std::thread::JoinHandle<()>>,
    a_jh: Option<std::thread::JoinHandle<()>>,
    mut child_opt: Option<Child>,
    wait_budget: Duration,
) {
    if let Some(jh) = v_jh {
        let _ = jh.join();
    }
    if let Some(jh) = a_jh {
        let _ = jh.join();
    }
    if let Some(mut child) = child_opt.take() {
        let deadline = Instant::now() + wait_budget;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
}

fn accept_with_stop(
    listener: &TcpListener,
    stop: &AtomicBool,
    timeout: Duration,
) -> Option<TcpStream> {
    let deadline = Instant::now() + timeout;
    while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
    None
}

fn write_all_interruptible(stream: &mut TcpStream, mut buf: &[u8], stop: &AtomicBool) -> bool {
    let mut retries = 0u8;
    while !buf.is_empty() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        match stream.write(buf) {
            Ok(0) => return false,
            Ok(n) => {
                buf = &buf[n..];
                retries = 0;
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                retries = retries.saturating_add(1);
                if retries > 8 {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

pub fn default_recordings_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.video_dir().map(|v| v.join("ScreenX")))
        .unwrap_or_else(|| PathBuf::from(r"E:\AI\screenX\recordings"))
}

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

fn spawn_ffmpeg_recorder(
    output_path: &PathBuf,
    out_w: usize,
    out_h: usize,
    video_port: u16,
    audio_port: u16,
    use_nvenc: bool,
) -> Result<Child> {
    let size_arg = format!("{out_w}x{out_h}");
    let video_tcp = format!("tcp://127.0.0.1:{video_port}");
    let audio_tcp = format!("tcp://127.0.0.1:{audio_port}");

    let mut cmd = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    // CRITICAL: `-probesize 32 -analyzeduration 0` BEFORE BOTH rawvideo and s16le inputs!
    // Without it, FFmpeg buffers 5 MB (26 seconds!) of s16le audio before reading frame #1 of video.
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-thread_queue_size",
        "64",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-s",
        &size_arg,
        "-r",
        "60",
        "-i",
        &video_tcp,
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-thread_queue_size",
        "256",
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-i",
        &audio_tcp,
    ]);

    if use_nvenc {
        cmd.args([
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p3",
            "-cq",
            "20",
            "-pix_fmt",
            "yuv420p",
        ]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "21",
            "-pix_fmt",
            "yuv420p",
        ]);
    }

    cmd.args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .arg(output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Gagal menjalankan FFmpeg untuk merekam MP4")
}

fn start_mic_capture(
    mode: RecordMicMode,
    mic_ring: Arc<Mutex<VecDeque<i16>>>,
) -> Option<MicCaptureHandle> {
    let host = cpal::default_host();
    let selected = match mode {
        RecordMicMode::PhoneOnly => return None,
        RecordMicMode::LaptopMic => pick_input_device(&host, true),
        RecordMicMode::PhoneMic => pick_input_device(&host, false),
    }?;

    let dev_name = cpal_device_name(&selected);
    let supported = selected.default_input_config().ok()?;
    let src_rate = supported.sample_rate();
    let channels = supported.channels() as usize;
    let sample_fmt = supported.sample_format();
    let cfg: cpal::StreamConfig = supported.into();

    let stream = match sample_fmt {
        SampleFormat::F32 => selected
            .build_input_stream(
                cfg,
                move |data: &[f32], _| {
                    push_raw_mic_to_ring_f32(data, channels, src_rate, &mic_ring);
                },
                |err| warn!("Mic capture error: {err}"),
                None,
            )
            .ok()?,
        SampleFormat::I16 => selected
            .build_input_stream(
                cfg,
                move |data: &[i16], _| {
                    push_raw_mic_to_ring_i16(data, channels, src_rate, &mic_ring);
                },
                |err| warn!("Mic capture error: {err}"),
                None,
            )
            .ok()?,
        SampleFormat::U16 => selected
            .build_input_stream(
                cfg,
                move |data: &[u16], _| {
                    let converted: Vec<i16> = data
                        .iter()
                        .map(|&u| (u as i32 - 32768) as i16)
                        .collect();
                    push_raw_mic_to_ring_i16(&converted, channels, src_rate, &mic_ring);
                },
                |err| warn!("Mic capture error: {err}"),
                None,
            )
            .ok()?,
        _ => return None,
    };

    stream.play().ok()?;
    info!("Recording microphone active: {dev_name} ({src_rate} Hz, {channels} ch)");
    Some(MicCaptureHandle {
        _stream: stream,
        device_name: dev_name,
    })
}

fn cpal_device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| "Microphone".to_string())
}

fn pick_input_device(host: &cpal::Host, prefer_internal_laptop: bool) -> Option<cpal::Device> {
    if let Ok(devices) = host.input_devices() {
        let list: Vec<cpal::Device> = devices.collect();
        if prefer_internal_laptop {
            if let Some(idx) = list.iter().position(|d| {
                let n = cpal_device_name(d).to_lowercase();
                !n.contains("screenx")
                    && (n.contains("array")
                        || n.contains("internal")
                        || n.contains("realtek")
                        || n.contains("smart sound"))
            }) {
                return list.into_iter().nth(idx);
            }
        } else if let Some(idx) = list.iter().position(|d| {
            let n = cpal_device_name(d).to_lowercase();
            !n.contains("screenx")
                && (n.contains("iphone")
                    || n.contains("jade")
                    || n.contains("headset")
                    || n.contains("usb")
                    || n.contains("external")
                    || n.contains("earphone"))
        }) {
            return list.into_iter().nth(idx);
        }
    }
    host.default_input_device()
}

fn push_raw_mic_to_ring_f32(
    data: &[f32],
    channels: usize,
    src_rate: u32,
    mic_ring: &Arc<Mutex<VecDeque<i16>>>,
) {
    if channels == 0 || data.is_empty() {
        return;
    }
    let mut stereo = Vec::with_capacity((data.len() / channels) * 2);
    for frame in data.chunks(channels) {
        let l = (frame[0].clamp(-1.0, 1.0) * 32767.0) as i16;
        let r = if channels >= 2 {
            (frame[1].clamp(-1.0, 1.0) * 32767.0) as i16
        } else {
            l
        };
        stereo.push(l);
        stereo.push(r);
    }
    let pcm_48k = resample_stereo_i16(&stereo, src_rate, 48_000);
    let mut buf = mic_ring.lock();
    for s in pcm_48k {
        buf.push_back(s);
    }
}

fn push_raw_mic_to_ring_i16(
    data: &[i16],
    channels: usize,
    src_rate: u32,
    mic_ring: &Arc<Mutex<VecDeque<i16>>>,
) {
    if channels == 0 || data.is_empty() {
        return;
    }
    let mut stereo = Vec::with_capacity((data.len() / channels) * 2);
    for frame in data.chunks(channels) {
        let l = frame[0];
        let r = if channels >= 2 { frame[1] } else { l };
        stereo.push(l);
        stereo.push(r);
    }
    let pcm_48k = resample_stereo_i16(&stereo, src_rate, 48_000);
    let mut buf = mic_ring.lock();
    for s in pcm_48k {
        buf.push_back(s);
    }
}

fn compute_even_record_dims(w: usize, h: usize, max_long_edge: usize) -> (usize, usize) {
    let w = w.max(64) as f32;
    let h = h.max(64) as f32;
    let long = w.max(h);
    let scale = if long > max_long_edge as f32 {
        max_long_edge as f32 / long
    } else {
        1.0
    };
    let mut ow = ((w * scale).round() as usize).max(64);
    let mut oh = ((h * scale).round() as usize).max(64);
    if ow % 2 != 0 {
        ow += 1;
    }
    if oh % 2 != 0 {
        oh += 1;
    }
    (ow, oh)
}

fn blit_frame_to_rgba_canvas(
    frame: &VideoFrame,
    rot: Rotation,
    out_w: usize,
    out_h: usize,
    dst: &mut [u8],
) {
    let src_w = frame.width;
    let src_h = frame.height;
    if src_w == 0 || src_h == 0 {
        return;
    }

    let (disp_w, disp_h) = match rot {
        Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
        Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
    };

    let scale = (out_w as f32 / disp_w as f32).min(out_h as f32 / disp_h as f32);
    let box_w = ((disp_w as f32 * scale).round() as usize).clamp(1, out_w);
    let box_h = ((disp_h as f32 * scale).round() as usize).clamp(1, out_h);
    let off_x = (out_w - box_w) / 2;
    let off_y = (out_h - box_h) / 2;

    if box_w < out_w || box_h < out_h {
        for px in dst.chunks_exact_mut(4) {
            px[0] = 8;
            px[1] = 10;
            px[2] = 14;
            px[3] = 255;
        }
    }

    let mut x_lut = vec![0usize; box_w];
    for (bx, slot) in x_lut.iter_mut().enumerate() {
        *slot = ((bx * disp_w) / box_w).min(disp_w - 1);
    }

    let rgba = frame.rgba_bytes();
    for by in 0..box_h {
        let dy = ((by * disp_h) / box_h).min(disp_h - 1);
        let dst_row_base = ((off_y + by) * out_w + off_x) * 4;
        let dst_row = &mut dst[dst_row_base..dst_row_base + box_w * 4];

        match rot {
            Rotation::Deg0 => {
                let src_row_base = dy * src_w * 4;
                for bx in 0..box_w {
                    let si = src_row_base + x_lut[bx] * 4;
                    let di = bx * 4;
                    dst_row[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
                }
            }
            Rotation::Deg90 => {
                let sy_const = src_h - 1;
                for bx in 0..box_w {
                    let sx = dy;
                    let sy = sy_const - x_lut[bx];
                    let si = (sy * src_w + sx) * 4;
                    let di = bx * 4;
                    dst_row[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
                }
            }
            Rotation::Deg180 => {
                let sy = src_h - 1 - dy;
                let src_row_base = sy * src_w * 4;
                let sx_max = src_w - 1;
                for bx in 0..box_w {
                    let si = src_row_base + (sx_max - x_lut[bx]) * 4;
                    let di = bx * 4;
                    dst_row[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
                }
            }
            Rotation::Deg270 => {
                let sx = src_w - 1 - dy;
                for bx in 0..box_w {
                    let sy = x_lut[bx];
                    let si = (sy * src_w + sx) * 4;
                    let di = bx * 4;
                    dst_row[di..di + 4].copy_from_slice(&rgba[si..si + 4]);
                }
            }
        }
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

fn timestamp_slug() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let local = secs + 7 * 3600;
    let days = (local / 86_400) as i64;
    let sod = local % 86_400;
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}{m:02}{d:02}_{hh:02}{mm:02}{ss:02}")
}
