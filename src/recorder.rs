use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::audio::{AudioPlayer, resample_stereo_i16};
use crate::state::{
    AudioMixerParams, FrameStore, LatestFrameRing, RecordEncoderMode, RecordMicMode,
    RecordQualityPreset, Rotation, VideoColorSpace, VideoFrame, YuvChromaLayout, YuvPlaneView,
    YuvVideoFrame, mic_gate_threshold_db,
};

const MIN_VALID_MP4_BYTES: u64 = 1024;
const STDERR_CAPTURE_MAX_BYTES: usize = 16 * 1024;
const FINALIZE_WAIT_BUDGET: Duration = Duration::from_secs(30);
const DROP_FINALIZE_WAIT_BUDGET: Duration = Duration::from_secs(12);

pub struct ScreenRecorder {
    output_path: PathBuf,
    started_at: Instant,
    mic_label: String,
    encoder_name: String,
    stop: Arc<AtomicBool>,
    rotation_code: Arc<AtomicU8>,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    _mic_handle: Option<MicCaptureHandle>,
    video_thread: Option<std::thread::JoinHandle<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    stderr_log: Arc<Mutex<String>>,
    video_frames_written: Arc<AtomicU64>,
    audio_chunks_written: Arc<AtomicU64>,
    child: Option<Child>,
}

pub(crate) struct MicCaptureHandle {
    _stream: cpal::Stream,
    pub device_name: String,
}

unsafe impl Send for MicCaptureHandle {}

/// Lightweight peak + hysteresis + smooth-hold noise gate for PC microphone input (zero extra crates).
#[derive(Debug, Clone, Default)]
pub(crate) struct MicNoiseGate {
    hold_remaining_ms: u16,
    envelope: f32,
}

impl MicNoiseGate {
    /// Evaluates one stereo chunk of mic samples against `slider_val` (`0.0..=0.20`, mapped to
    /// `-60 dB .. -28 dB` peak) and returns smooth gate gain (`0.0..=1.0`).
    /// When `slider_val <= 0.001`, the gate is bypassed (`1.0`).
    pub fn process_chunk(&mut self, samples: &[i16], slider_val: f32, chunk_ms: u16) -> f32 {
        let Some(open_db) = mic_gate_threshold_db(slider_val) else {
            self.envelope = 1.0;
            return 1.0;
        };
        if samples.is_empty() {
            if self.hold_remaining_ms > 0 {
                self.hold_remaining_ms = self.hold_remaining_ms.saturating_sub(chunk_ms);
                self.envelope = 1.0;
            } else {
                self.envelope = (self.envelope * 0.65).max(0.0);
                if self.envelope < 0.02 {
                    self.envelope = 0.0;
                }
            }
            return self.envelope;
        }
        let open_peak = 10.0f32.powf(open_db / 20.0);
        let close_peak = open_peak * 0.65; // ~3.7 dB hysteresis prevents chatter on word tails
        let mut peak_abs: i32 = 0;
        for &s in samples {
            let a = (s as i32).abs();
            if a > peak_abs {
                peak_abs = a;
            }
        }
        let peak = peak_abs as f32 / 32768.0;
        if peak >= open_peak || (self.envelope > 0.5 && peak >= close_peak) {
            self.hold_remaining_ms = 220;
            self.envelope = 1.0;
        } else if self.hold_remaining_ms > 0 {
            self.hold_remaining_ms = self.hold_remaining_ms.saturating_sub(chunk_ms);
            self.envelope = 1.0;
        } else {
            self.envelope = (self.envelope * 0.65).max(0.0);
            if self.envelope < 0.02 {
                self.envelope = 0.0;
            }
        }
        self.envelope
    }
}

/// Transparent linear pass-through up to `-2.5 dBFS` (`0.75`), with smooth `tanh` soft-knee
/// limiting above so high mic boost (`300%–600%`) stays loud and clear without harsh clipping.
#[inline]
pub(crate) fn soft_limit_i16(sample: f32) -> i16 {
    const KNEE: f32 = 24_576.0;
    const HEADROOM: f32 = 8_191.0;
    let abs = sample.abs();
    if abs <= KNEE {
        sample.round() as i16
    } else {
        let limited = KNEE + HEADROOM * ((abs - KNEE) / HEADROOM).tanh();
        limited.copysign(sample).round().clamp(-32768.0, 32767.0) as i16
    }
}

/// Smoothly trims an interleaved stereo `i16` PCM ring when it exceeds `max_samples`,
/// applying a 64-frame stereo overlap-crossfade to `target_samples` so stalls never click.
pub(crate) fn trim_pcm_ring_smooth(
    ring: &mut VecDeque<i16>,
    max_samples: usize,
    target_samples: usize,
) {
    if ring.len() <= max_samples {
        return;
    }
    let drop_even = ring.len().saturating_sub(target_samples) & !1;
    let fade_frames = 64usize
        .min(drop_even / 2)
        .min(ring.len().saturating_sub(drop_even) / 2);
    if drop_even >= 4 && fade_frames >= 4 {
        let mut tail = [0i16; 128];
        let tail_start = drop_even - fade_frames * 2;
        for (i, slot) in tail[..(fade_frames * 2)].iter_mut().enumerate() {
            *slot = ring[tail_start + i];
        }
        ring.drain(..drop_even);
        for f in 0..fade_frames {
            let t = (f as f32 + 1.0) / (fade_frames as f32 + 1.0);
            let l = tail[f * 2] as f32 * (1.0 - t) + ring[f * 2] as f32 * t;
            let r = tail[f * 2 + 1] as f32 * (1.0 - t) + ring[f * 2 + 1] as f32 * t;
            ring[f * 2] = l.round().clamp(-32768.0, 32767.0) as i16;
            ring[f * 2 + 1] = r.round().clamp(-32768.0, 32767.0) as i16;
        }
    } else if drop_even >= 2 && drop_even < ring.len() {
        ring.drain(..drop_even);
    }
}

/// Mixes phone PCM (`phone_ring`) and optional PC mic PCM (`mic_ring`) into `out_bytes` (`s16le`)
/// using real-time `AudioMixerParams` (independent phone/mic volume, mute, and noise gate).
#[allow(clippy::too_many_arguments)]
pub(crate) fn mix_phone_and_mic_chunk(
    phone_ring: &mut VecDeque<i16>,
    phone_ready: bool,
    mic_ring: Option<&Arc<Mutex<VecDeque<i16>>>>,
    mixer: &AudioMixerParams,
    gate: &mut MicNoiseGate,
    out_bytes: &mut [u8],
    chunk_samples: usize,
    chunk_ms: u16,
    max_mic_ring_samples: usize,
) {
    let phone_gain = mixer.phone_gain();
    let mic_gain = mixer.mic_gain();
    let gate_slider = mixer.mic_gate_threshold();

    let mut mic_tmp = [0i16; 1920];
    let n = chunk_samples.min(mic_tmp.len()).min(out_bytes.len() / 2);
    let mut popped: usize = 0;
    if let Some(m_ring) = mic_ring {
        let mut m_buf = m_ring.lock();
        let trim_target = (max_mic_ring_samples / 2).max(n * 2) & !1;
        trim_pcm_ring_smooth(&mut m_buf, max_mic_ring_samples, trim_target);
        // Only pop a full `n`-sample chunk so 10 ms WASAPI callbacks never leave a 10 ms
        // trailing zero-silence half-chunk (50 Hz chopper distortion) in `mic_tmp`.
        if m_buf.len() >= n {
            for dst in &mut mic_tmp[..n] {
                *dst = m_buf.pop_front().unwrap_or(0);
            }
            popped = n;
        }
    }

    let mic_effective_gain = if popped > 0 && mic_gain > 0.0 {
        mic_gain * gate.process_chunk(&mic_tmp[..popped], gate_slider, chunk_ms)
    } else {
        let _ = gate.process_chunk(&[], gate_slider, chunk_ms);
        0.0
    };

    for i in 0..n {
        let p = if phone_ready {
            phone_ring.pop_front().unwrap_or(0) as f32 * phone_gain
        } else {
            0.0
        };
        let m = soft_limit_i16(mic_tmp[i] as f32 * mic_effective_gain) as f32;
        let mixed = soft_limit_i16(p + m);
        let b = mixed.to_le_bytes();
        out_bytes[i * 2] = b[0];
        out_bytes[i * 2 + 1] = b[1];
    }
}

struct RunningFfmpegSession {
    encoder_name: String,
    stop: Arc<AtomicBool>,
    rotation_code: Arc<AtomicU8>,
    video_thread: std::thread::JoinHandle<()>,
    audio_thread: std::thread::JoinHandle<()>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
    stderr_log: Arc<Mutex<String>>,
    video_frames_written: Arc<AtomicU64>,
    audio_chunks_written: Arc<AtomicU64>,
    child: Child,
}

enum RecorderVideoSource {
    Yuv {
        first: Arc<YuvVideoFrame>,
        color_space: VideoColorSpace,
    },
    Rgba(Arc<VideoFrame>),
}

impl RecorderVideoSource {
    fn dims(&self) -> (usize, usize) {
        match self {
            Self::Yuv { first, .. } => (first.width, first.height),
            Self::Rgba(f) => (f.width, f.height),
        }
    }
}

impl ScreenRecorder {
    #[allow(dead_code)]
    pub fn start(
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        mic_mode: RecordMicMode,
        initial_rotation: Rotation,
        custom_dir: Option<&Path>,
    ) -> Result<Self> {
        Self::start_with_profile(
            frames,
            audio,
            mic_mode,
            initial_rotation,
            custom_dir,
            RecordQualityPreset::High,
            RecordEncoderMode::Auto,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_profile(
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        mic_mode: RecordMicMode,
        initial_rotation: Rotation,
        custom_dir: Option<&Path>,
        quality: RecordQualityPreset,
        encoder_mode: RecordEncoderMode,
    ) -> Result<Self> {
        let rec_dir = match custom_dir {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => default_recordings_dir(),
        };
        std::fs::create_dir_all(&rec_dir).with_context(|| {
            format!(
                "Gagal membuat folder rekaman ScreenX di {}",
                rec_dir.display()
            )
        })?;
        let output_path = unique_recording_path(&rec_dir);
        Self::start_with_options(
            frames,
            audio,
            mic_mode,
            initial_rotation,
            output_path,
            quality,
            encoder_mode,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_options(
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        mic_mode: RecordMicMode,
        initial_rotation: Rotation,
        output_path: PathBuf,
        quality: RecordQualityPreset,
        encoder_mode: RecordEncoderMode,
        force_encoder: Option<ResolvedEncoder>,
    ) -> Result<Self> {
        // Prefer zero-copy YUV recording whenever YUV frames exist (100% of USB Dock Connector streams):
        // eliminates 4-core CPU YUV->RGBA conversion on the live decoder thread, cuts TCP bandwidth 2.67x
        // (271 MB/s yuv420p vs 723 MB/s rgba), and removes FFmpeg swscale RGBA->YUV CPU overhead!
        let video_source = if let Some(first_yuv) = frames.latest_yuv() {
            RecorderVideoSource::Yuv {
                first: first_yuv,
                color_space: frames.color_space(),
            }
        } else if let Some(first_rgba) = frames.latest() {
            RecorderVideoSource::Rgba(first_rgba)
        } else {
            bail!("Tunggu gambar layar iPhone tampil terlebih dahulu sebelum merekam");
        };

        let (src_w, src_h) = video_source.dims();
        let (raw_w, raw_h) = match initial_rotation {
            Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
            Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
        };
        let (out_w, out_h) = compute_even_record_dims(raw_w, raw_h, 2560);

        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Gagal membuat folder rekaman ScreenX di {}",
                    parent.display()
                )
            })?;
        }

        let ffmpeg_exe = resolve_ffmpeg_exe()?;

        // Optional microphone capture ring (48 kHz interleaved stereo i16).
        // Kept on `ScreenRecorder` so a fallback respawn to libx264 reuses it cleanly.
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

        let active_mic_ring = mic_handle.as_ref().map(|_| Arc::clone(&mic_ring));
        let chosen_encoder = match force_encoder {
            Some(enc) => enc,
            None => resolve_encoder(&ffmpeg_exe, encoder_mode, out_w, out_h),
        };

        let session = match spawn_and_verify_session(
            &ffmpeg_exe,
            &output_path,
            out_w,
            out_h,
            chosen_encoder,
            quality,
            &video_source,
            initial_rotation,
            Arc::clone(&frames),
            Arc::clone(&audio),
            active_mic_ring.clone(),
        ) {
            Ok(s) => s,
            Err(hw_err) if chosen_encoder != ResolvedEncoder::Cpu && force_encoder.is_none() => {
                warn!(
                    "{} recorder startup failed ({hw_err:#}); falling back to CPU libx264",
                    chosen_encoder.ffmpeg_name()
                );
                let _ = std::fs::remove_file(&output_path);
                spawn_and_verify_session(
                    &ffmpeg_exe,
                    &output_path,
                    out_w,
                    out_h,
                    ResolvedEncoder::Cpu,
                    quality,
                    &video_source,
                    initial_rotation,
                    Arc::clone(&frames),
                    Arc::clone(&audio),
                    active_mic_ring,
                )
                .with_context(|| {
                    format!(
                        "Fallback libx264 gagal setelah {} error ({hw_err})",
                        chosen_encoder.ffmpeg_name()
                    )
                })?
            }
            Err(e) => return Err(e),
        };

        let started_at = Instant::now();
        info!(
            "ScreenX recording started -> {} ({}x{} @ 60fps, encoder={}, quality={:?}, mic={})",
            output_path.display(),
            out_w,
            out_h,
            session.encoder_name,
            quality,
            mic_label
        );

        Ok(Self {
            output_path,
            started_at,
            mic_label,
            encoder_name: session.encoder_name,
            stop: session.stop,
            rotation_code: session.rotation_code,
            frames,
            audio,
            _mic_handle: mic_handle,
            video_thread: Some(session.video_thread),
            audio_thread: Some(session.audio_thread),
            stderr_thread: session.stderr_thread,
            stderr_log: session.stderr_log,
            video_frames_written: session.video_frames_written,
            audio_chunks_written: session.audio_chunks_written,
            child: Some(session.child),
        })
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    #[allow(dead_code)]
    pub fn mic_label(&self) -> &str {
        &self.mic_label
    }

    #[allow(dead_code)]
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    #[allow(dead_code)]
    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn set_rotation(&self, rot: Rotation) {
        self.rotation_code
            .store(rotation_to_u8(rot), Ordering::Relaxed);
    }

    /// Stops recording, flushes both TCP streams cleanly (`Shutdown::Write`), waits for FFmpeg
    /// to finalize the MP4 `moov` atom (`+faststart`), and verifies the resulting `.mp4` file
    /// exists on disk, exceeds 1024 bytes, and has valid `ftyp` + `moov` MP4 boxes.
    pub fn stop_and_save(mut self) -> Result<(PathBuf, Duration)> {
        let dur = self.started_at.elapsed();
        let out_path = self.output_path.clone();
        let encoder = self.encoder_name.clone();

        self.frames.set_recorder_yuv_tap(None);
        self.frames.set_recorder_tap(None);
        self.audio.set_recorder_tap(None);
        self.stop.store(true, Ordering::Release);
        self._mic_handle = None;

        let v_jh = self.video_thread.take();
        let a_jh = self.audio_thread.take();
        let stderr_jh = self.stderr_thread.take();
        let child_opt = self.child.take();
        let stderr_log = Arc::clone(&self.stderr_log);
        let v_written = self.video_frames_written.load(Ordering::Relaxed);
        let a_written = self.audio_chunks_written.load(Ordering::Relaxed);

        let finalize = finalize_recorder_handles(
            v_jh,
            a_jh,
            stderr_jh,
            child_opt,
            &stderr_log,
            FINALIZE_WAIT_BUDGET,
        );

        let stderr_summary = compact_stderr(&finalize.stderr);

        if finalize.timed_out {
            cleanup_invalid_mp4(&out_path);
            bail!(
                "FFmpeg ({encoder}) timeout saat menyimpan MP4 (video_frames={v_written}, audio_chunks={a_written}){}",
                format_stderr_suffix(&stderr_summary)
            );
        }

        if let Some(code) = finalize.exit_code
            && code != 0
        {
            cleanup_invalid_mp4(&out_path);
            bail!(
                "FFmpeg ({encoder}) gagal dengan exit code {code} (video_frames={v_written}, audio_chunks={a_written}){}",
                format_stderr_suffix(&stderr_summary)
            );
        }

        let file_len = match verify_mp4_file(&out_path) {
            Ok(len) => len,
            Err(verify_err) => {
                cleanup_invalid_mp4(&out_path);
                bail!(
                    "File rekaman MP4 tidak valid di {} ({verify_err}; encoder={encoder}, video_frames={v_written}, audio_chunks={a_written}){}",
                    out_path.display(),
                    format_stderr_suffix(&stderr_summary)
                );
            }
        };

        info!(
            "ScreenX recording saved -> {} ({} bytes, {:.2}s, encoder={}, v_frames={}, a_chunks={})",
            out_path.display(),
            file_len,
            dur.as_secs_f32(),
            encoder,
            v_written,
            a_written
        );

        Ok((out_path, dur))
    }

    /// Stops recording without blocking the UI thread and delivers a verified `Result`
    /// so the UI can distinguish successful saves from FFmpeg failures.
    pub fn stop_async_result(self, done_tx: Sender<Result<(PathBuf, Duration), String>>) {
        std::thread::Builder::new()
            .name("screenx-rec-finalize".into())
            .spawn(move || {
                let res = self.stop_and_save().map_err(|e| format!("{e:#}"));
                let _ = done_tx.send(res);
            })
            .ok();
    }

    /// Stops recording IMMEDIATELY without blocking the UI thread (0.0 ms freeze!).
    /// Spawns a background finalizer thread that flushes FFmpeg's MP4 trailer, verifies the
    /// `.mp4` on disk, and sends the saved path (or empty `PathBuf` on error) to `done_tx`.
    #[allow(dead_code)]
    pub fn stop_async(self, done_tx: Sender<(PathBuf, Duration)>) {
        let started_at = self.started_at;
        std::thread::Builder::new()
            .name("screenx-rec-finalize".into())
            .spawn(move || match self.stop_and_save() {
                Ok((out_path, dur)) => {
                    let _ = done_tx.send((out_path, dur));
                }
                Err(err) => {
                    warn!("ScreenX recording failed to save: {err:#}");
                    let _ = done_tx.send((PathBuf::new(), started_at.elapsed()));
                }
            })
            .ok();
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        self.frames.set_recorder_yuv_tap(None);
        self.frames.set_recorder_tap(None);
        self.audio.set_recorder_tap(None);
        self.stop.store(true, Ordering::Release);
        self._mic_handle = None;

        let v_jh = self.video_thread.take();
        let a_jh = self.audio_thread.take();
        let stderr_jh = self.stderr_thread.take();
        let child_opt = self.child.take();
        let stderr_log = Arc::clone(&self.stderr_log);

        if v_jh.is_some() || a_jh.is_some() || stderr_jh.is_some() || child_opt.is_some() {
            // Never block UI/drop caller; finalize asynchronously with enough time for MP4 moov flush.
            std::thread::Builder::new()
                .name("screenx-rec-drop".into())
                .spawn(move || {
                    let _ = finalize_recorder_handles(
                        v_jh,
                        a_jh,
                        stderr_jh,
                        child_opt,
                        &stderr_log,
                        DROP_FINALIZE_WAIT_BUDGET,
                    );
                })
                .ok();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_and_verify_session(
    ffmpeg_exe: &Path,
    output_path: &Path,
    out_w: usize,
    out_h: usize,
    encoder: ResolvedEncoder,
    quality: RecordQualityPreset,
    video_source: &RecorderVideoSource,
    initial_rotation: Rotation,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    mic_ring: Option<Arc<Mutex<VecDeque<i16>>>>,
) -> Result<RunningFfmpegSession> {
    // Non-blocking localhost TCP listeners with bounded write timeouts for BOTH video and audio
    // so writer threads can NEVER deadlock on Win32 pipes when stopping a recording.
    let video_listener =
        TcpListener::bind("127.0.0.1:0").context("Gagal membuka port video rekaman lokal")?;
    video_listener.set_nonblocking(true).ok();
    let video_port = video_listener.local_addr()?.port();

    let audio_listener =
        TcpListener::bind("127.0.0.1:0").context("Gagal membuka port audio rekaman lokal")?;
    audio_listener.set_nonblocking(true).ok();
    let audio_port = audio_listener.local_addr()?.port();

    let encoder_name = encoder.ffmpeg_name().to_string();

    let (input_yuv, full_range, color_space) = match video_source {
        RecorderVideoSource::Yuv { first, color_space } => (true, first.full_range, *color_space),
        RecorderVideoSource::Rgba(_) => (false, true, VideoColorSpace::Bt709),
    };

    let mut child = spawn_ffmpeg_recorder(
        ffmpeg_exe,
        output_path,
        out_w,
        out_h,
        video_port,
        audio_port,
        encoder,
        quality,
        input_yuv,
        full_range,
        color_space,
    )?;

    let stderr_log = Arc::new(Mutex::new(String::new()));
    let stderr_thread = child.stderr.take().map(|stderr| {
        let buf = Arc::clone(&stderr_log);
        let enc_label = encoder_name.clone();
        std::thread::Builder::new()
            .name("screenx-rec-stderr".into())
            .spawn(move || {
                drain_stderr_stream(stderr, &buf, &enc_label);
            })
            .expect("spawn screenx-rec-stderr")
    });

    let stop = Arc::new(AtomicBool::new(false));
    let rotation_code = Arc::new(AtomicU8::new(rotation_to_u8(initial_rotation)));
    let v_accepted = Arc::new(AtomicBool::new(false));
    let a_accepted = Arc::new(AtomicBool::new(false));
    let v_writing = Arc::new(AtomicBool::new(false));
    let video_frames_written = Arc::new(AtomicU64::new(0));
    let audio_chunks_written = Arc::new(AtomicU64::new(0));

    let (a_tx, a_rx) = bounded::<Vec<i16>>(32);
    audio.set_recorder_tap(Some(a_tx));

    // 1. Audio Mixer + Master-Slave Lockstep Thread (locked 1:1 to video_frames_written)
    let audio_thread = spawn_audio_writer_thread(
        audio_listener,
        a_rx,
        mic_ring,
        frames.audio_mixer(),
        Arc::clone(&stop),
        Arc::clone(&a_accepted),
        Arc::clone(&video_frames_written),
        Arc::clone(&v_writing),
        Arc::clone(&audio_chunks_written),
    )?;

    // 2. Video 60fps Lockstep CFR Pacer Thread (Zero-Copy YUV420p preferred; RGBA fallback)
    let video_thread = match video_source {
        RecorderVideoSource::Yuv { first, .. } => {
            let v_ring = Arc::new(LatestFrameRing::new(2));
            v_ring.push_overwrite(Arc::clone(first));
            frames.set_recorder_yuv_tap(Some(Arc::clone(&v_ring)));
            spawn_yuv_video_writer_thread(
                video_listener,
                v_ring,
                Arc::clone(first),
                out_w,
                out_h,
                Arc::clone(&stop),
                Arc::clone(&rotation_code),
                Arc::clone(&v_accepted),
                Arc::clone(&a_accepted),
                Arc::clone(&video_frames_written),
                Arc::clone(&v_writing),
            )?
        }
        RecorderVideoSource::Rgba(first_frame) => {
            let (v_tx, v_rx) = bounded::<Arc<VideoFrame>>(2);
            let _ = v_tx.try_send(Arc::clone(first_frame));
            frames.set_recorder_tap(Some(v_tx));
            spawn_video_writer_thread(
                video_listener,
                v_rx,
                Arc::clone(first_frame),
                out_w,
                out_h,
                Arc::clone(&stop),
                Arc::clone(&rotation_code),
                Arc::clone(&v_accepted),
                Arc::clone(&a_accepted),
                Arc::clone(&video_frames_written),
                Arc::clone(&v_writing),
            )?
        }
    };

    // Verify FFmpeg actually starts, accepts both TCP inputs, and initializes encoders without exiting!
    let startup_deadline = Instant::now() + Duration::from_secs(6);
    let mut both_connected_at: Option<Instant> = None;

    loop {
        if let Ok(Some(status)) = child.try_wait() {
            frames.set_recorder_yuv_tap(None);
            frames.set_recorder_tap(None);
            audio.set_recorder_tap(None);
            stop.store(true, Ordering::Release);
            let _ = video_thread.join();
            let _ = audio_thread.join();
            if let Some(jh) = stderr_thread {
                let _ = jh.join();
            }
            let err_text = compact_stderr(&stderr_log.lock());
            bail!(
                "FFmpeg ({encoder_name}) berhenti saat startup (exit code {:?}){}",
                status.code(),
                format_stderr_suffix(&err_text)
            );
        }

        let both_connected =
            v_accepted.load(Ordering::Acquire) && a_accepted.load(Ordering::Acquire);
        if both_connected {
            let connected_since = *both_connected_at.get_or_insert_with(Instant::now);
            // Once FFmpeg has created the MP4 file (meaning avformat_write_header + both encoders succeeded),
            // wait a brief beat to ensure encoder doesn't crash on frame #1, then hand off live recording!
            if output_path.is_file() {
                if connected_since.elapsed() >= Duration::from_millis(60) {
                    if let Ok(Some(status)) = child.try_wait() {
                        frames.set_recorder_yuv_tap(None);
                        frames.set_recorder_tap(None);
                        audio.set_recorder_tap(None);
                        stop.store(true, Ordering::Release);
                        let _ = video_thread.join();
                        let _ = audio_thread.join();
                        if let Some(jh) = stderr_thread {
                            let _ = jh.join();
                        }
                        let err_text = compact_stderr(&stderr_log.lock());
                        bail!(
                            "FFmpeg ({encoder_name}) gagal saat inisialisasi encoder (exit code {:?}){}",
                            status.code(),
                            format_stderr_suffix(&err_text)
                        );
                    }
                    break;
                }
            } else if connected_since.elapsed() >= Duration::from_millis(1200) {
                // Both inputs are connected and FFmpeg is still alive (e.g. cold GPU driver init); proceed.
                break;
            }
        }

        if Instant::now() >= startup_deadline {
            frames.set_recorder_yuv_tap(None);
            frames.set_recorder_tap(None);
            audio.set_recorder_tap(None);
            stop.store(true, Ordering::Release);
            let _ = child.kill();
            let _ = child.wait();
            let _ = video_thread.join();
            let _ = audio_thread.join();
            if let Some(jh) = stderr_thread {
                let _ = jh.join();
            }
            let err_text = compact_stderr(&stderr_log.lock());
            bail!(
                "FFmpeg ({encoder_name}) timeout saat membuka stream video/audio (video_connected={}, audio_connected={}){}",
                v_accepted.load(Ordering::Acquire),
                a_accepted.load(Ordering::Acquire),
                format_stderr_suffix(&err_text)
            );
        }

        std::thread::sleep(Duration::from_millis(15));
    }

    Ok(RunningFfmpegSession {
        encoder_name,
        stop,
        rotation_code,
        video_thread,
        audio_thread,
        stderr_thread,
        stderr_log,
        video_frames_written,
        audio_chunks_written,
        child,
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_audio_writer_thread(
    audio_listener: TcpListener,
    a_rx: Receiver<Vec<i16>>,
    mic_ring: Option<Arc<Mutex<VecDeque<i16>>>>,
    mixer: Arc<AudioMixerParams>,
    a_stop: Arc<AtomicBool>,
    a_accepted: Arc<AtomicBool>,
    video_frames_written: Arc<AtomicU64>,
    v_writing: Arc<AtomicBool>,
    audio_chunks_written: Arc<AtomicU64>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("screenx-rec-audio".into())
        .spawn(move || {
            let Some(mut tcp_stream) =
                accept_with_stop(&audio_listener, &a_stop, Duration::from_secs(10))
            else {
                return;
            };
            a_accepted.store(true, Ordering::Release);
            let _ = tcp_stream.set_nodelay(true);
            let _ = tcp_stream.set_nonblocking(true);

            const CHUNK_STEREO_SAMPLES: usize = 960 * 2; // 20.0 ms @ 48 kHz stereo (aligned to 21.33 ms USB & 2x10 ms WASAPI)
            const PREROLL_SAMPLES: usize = (48_000 * 2 * 45) / 1000; // 45 ms USB/WASAPI jitter cushion
            const MAX_RING_SAMPLES: usize = (48_000 * 2 * 110) / 1000; // 110 ms cap keeps A/V tightly synced
            const TRIM_TARGET_SAMPLES: usize = (48_000 * 2 * 50) / 1000; // 50 ms fresh target

            let mut phone_ring: VecDeque<i16> = VecDeque::with_capacity(24_000);
            let mut out_bytes = [0u8; CHUNK_STEREO_SAMPLES * 2];
            let mut mic_gate = MicNoiseGate::default();
            let mut prerolled = false;
            let mut chunk_idx: u64 = 0;
            let mut audio_pace_origin: Option<Instant> = None;
            let mut audio_paced_idx: u64 = 0;
            let mut lockstep_hold_since: Option<Instant> = None;
            let mut last_v_frames: u64 = 0;
            let mut last_v_progress = Instant::now();

            while !a_stop.load(Ordering::Acquire) {
                while let Ok(pcm) = a_rx.try_recv() {
                    for s in pcm {
                        phone_ring.push_back(s);
                    }
                }
                trim_pcm_ring_smooth(&mut phone_ring, MAX_RING_SAMPLES, TRIM_TARGET_SAMPLES);

                // Master-slave timeline ceiling + smooth 20 ms wall-clock pacer: prevents startup
                // preload & long stall drift while never burst-draining phone_ring/mic_ring dry!
                let v_frames = video_frames_written.load(Ordering::Acquire);
                if v_frames > last_v_frames {
                    last_v_frames = v_frames;
                    last_v_progress = Instant::now();
                }
                let v_stalled = v_writing.load(Ordering::Acquire)
                    && last_v_progress.elapsed() >= Duration::from_millis(60);
                let lead_ms = if v_stalled { 110 } else { 20 };
                if crate::streamer::audio_should_wait_for_video(
                    v_frames,
                    60,
                    chunk_idx,
                    20,
                    lead_ms.max(40),
                    lead_ms,
                ) {
                    if let Some(ref m_ring) = mic_ring {
                        let mut m_buf = m_ring.lock();
                        trim_pcm_ring_smooth(&mut m_buf, MAX_RING_SAMPLES, TRIM_TARGET_SAMPLES);
                    }
                    let held = *lockstep_hold_since.get_or_insert_with(Instant::now);
                    if held.elapsed() >= Duration::from_millis(40) {
                        audio_pace_origin = None;
                        audio_paced_idx = 0;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                lockstep_hold_since = None;

                let origin = *audio_pace_origin.get_or_insert_with(Instant::now);
                let target_due = origin + Duration::from_millis(audio_paced_idx * 20);
                let now = Instant::now();
                if now < target_due {
                    sleep_until_or_stop(target_due, &a_stop);
                    if a_stop.load(Ordering::Acquire) {
                        break;
                    }
                } else if now > target_due + Duration::from_millis(60) {
                    // Resync pace clock after an OS hiccup so we never burst-drain the ring buffer.
                    audio_pace_origin = Some(now);
                    audio_paced_idx = 0;
                }
                while let Ok(pcm) = a_rx.try_recv() {
                    for s in pcm {
                        phone_ring.push_back(s);
                    }
                }
                trim_pcm_ring_smooth(&mut phone_ring, MAX_RING_SAMPLES, TRIM_TARGET_SAMPLES);
                if !prerolled && phone_ring.len() >= PREROLL_SAMPLES {
                    prerolled = true;
                }

                mix_phone_and_mic_chunk(
                    &mut phone_ring,
                    prerolled,
                    mic_ring.as_ref(),
                    &mixer,
                    &mut mic_gate,
                    &mut out_bytes,
                    CHUNK_STEREO_SAMPLES,
                    20,
                    MAX_RING_SAMPLES,
                );

                if !write_frame_interruptible(&mut tcp_stream, &out_bytes, &a_stop) {
                    break;
                }

                chunk_idx += 1;
                audio_paced_idx += 1;
                audio_chunks_written.store(chunk_idx, Ordering::Relaxed);
            }
            let _ = tcp_stream.flush();
            let _ = tcp_stream.shutdown(Shutdown::Write);
        })
        .context("Gagal membuat thread perekam audio")
}

#[allow(clippy::too_many_arguments)]
fn spawn_yuv_video_writer_thread(
    video_listener: TcpListener,
    v_ring: Arc<LatestFrameRing<Arc<YuvVideoFrame>>>,
    initial_frame: Arc<YuvVideoFrame>,
    out_w: usize,
    out_h: usize,
    v_stop: Arc<AtomicBool>,
    v_rot: Arc<AtomicU8>,
    v_accepted: Arc<AtomicBool>,
    a_accepted: Arc<AtomicBool>,
    video_frames_written: Arc<AtomicU64>,
    v_writing: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("screenx-rec-yuv".into())
        .spawn(move || {
            let Some(mut video_stream) =
                accept_with_stop(&video_listener, &v_stop, Duration::from_secs(10))
            else {
                return;
            };
            v_accepted.store(true, Ordering::Release);
            configure_loopback_video_socket(&video_stream);

            let mut canvas = vec![0u8; out_w * out_h * 3 / 2];
            fill_i420_bg(&mut canvas, out_w, out_h, initial_frame.full_range);

            let mut latest_cached: Option<Arc<YuvVideoFrame>> = Some(initial_frame);
            let mut cached_rot: Option<Rotation> = None;
            let mut cached_box: Option<(usize, usize, usize, usize)> = None;

            let init_rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
            if let Some(ref f) = latest_cached {
                cached_box = Some(blit_yuv_to_i420_canvas(
                    f,
                    init_rot,
                    out_w,
                    out_h,
                    &mut canvas,
                    cached_box,
                ));
                cached_rot = Some(init_rot);
            }

            v_writing.store(true, Ordering::Release);
            let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
            v_writing.store(false, Ordering::Release);
            if !ok {
                let _ = video_stream.flush();
                let _ = video_stream.shutdown(Shutdown::Write);
                return;
            }
            let mut total_written: u64 = 1;
            video_frames_written.store(total_written, Ordering::Release);

            let audio_wait_deadline = Instant::now() + Duration::from_secs(4);
            let mut last_probe_push = Instant::now();
            while !a_accepted.load(Ordering::Acquire) && !v_stop.load(Ordering::Acquire) {
                if Instant::now() >= audio_wait_deadline {
                    break;
                }
                if last_probe_push.elapsed() >= Duration::from_millis(200) {
                    v_writing.store(true, Ordering::Release);
                    let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
                    v_writing.store(false, Ordering::Release);
                    if !ok {
                        let _ = video_stream.flush();
                        let _ = video_stream.shutdown(Shutdown::Write);
                        return;
                    }
                    total_written += 1;
                    video_frames_written.store(total_written, Ordering::Release);
                    last_probe_push = Instant::now();
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }

            if let Some(fresh) = v_ring.drain_to_latest() {
                latest_cached = Some(fresh);
            }
            let mut pace_origin = Instant::now();
            let mut paced_idx: u64 = 0;

            while !v_stop.load(Ordering::Acquire) {
                let got_new = if let Some(f) = v_ring.pop_oldest() {
                    latest_cached = Some(f);
                    true
                } else {
                    false
                };
                let rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
                if (got_new || cached_rot != Some(rot))
                    && let Some(ref f) = latest_cached
                {
                    cached_box = Some(blit_yuv_to_i420_canvas(
                        f,
                        rot,
                        out_w,
                        out_h,
                        &mut canvas,
                        cached_box,
                    ));
                    cached_rot = Some(rot);
                }

                let write_t0 = Instant::now();
                v_writing.store(true, Ordering::Release);
                let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
                v_writing.store(false, Ordering::Release);
                if !ok {
                    break;
                }
                let write_elapsed = write_t0.elapsed();

                total_written += 1;
                paced_idx += 1;
                video_frames_written.store(total_written, Ordering::Release);

                let frame_dur = Duration::from_nanos(16_666_667);
                let mut next_due = pace_origin + Duration::from_nanos(paced_idx * 16_666_667);
                let now = Instant::now();
                if write_elapsed >= Duration::from_millis(80) {
                    // Encoder init or disk/GPU pipe stall: snap to freshest live frame without bursting duplicates.
                    if let Some(fresh) = v_ring.drain_to_latest() {
                        latest_cached = Some(fresh);
                    }
                    pace_origin = now;
                    paced_idx = 0;
                } else if now >= next_due + frame_dur {
                    // Truly >= 1 full frame behind while FFmpeg is draining fast (e.g. slow CPU blit):
                    // emit up to 3 fast (~1 ms, 0-blit) CFR fill frames so video stays 1.000x real-time.
                    let mut dup_written = 0u32;
                    while Instant::now() >= next_due + frame_dur
                        && dup_written < 3
                        && !v_stop.load(Ordering::Acquire)
                    {
                        let dup_t0 = Instant::now();
                        v_writing.store(true, Ordering::Release);
                        let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
                        v_writing.store(false, Ordering::Release);
                        if !ok {
                            break;
                        }
                        total_written += 1;
                        paced_idx += 1;
                        dup_written += 1;
                        video_frames_written.store(total_written, Ordering::Release);
                        next_due = pace_origin + Duration::from_nanos(paced_idx * 16_666_667);
                        if dup_t0.elapsed() >= Duration::from_millis(80) {
                            if let Some(fresh) = v_ring.drain_to_latest() {
                                latest_cached = Some(fresh);
                            }
                            pace_origin = Instant::now();
                            paced_idx = 0;
                            break;
                        }
                    }
                    if Instant::now() > next_due + Duration::from_millis(200) {
                        if let Some(fresh) = v_ring.drain_to_latest() {
                            latest_cached = Some(fresh);
                        }
                        pace_origin = Instant::now();
                        paced_idx = 0;
                    }
                } else if now < next_due {
                    sleep_until_or_stop(next_due, &v_stop);
                }
                // Brief slip (0 <= slip < 16.67 ms): loop immediately without sleeping or duplicating
                // so the next frame pulls fresh pixels from `v_ring`.
            }

            let _ = video_stream.flush();
            let _ = video_stream.shutdown(Shutdown::Write);
        })
        .context("Gagal membuat thread perekam YUV")
}

#[allow(clippy::too_many_arguments)]
fn spawn_video_writer_thread(
    video_listener: TcpListener,
    v_rx: Receiver<Arc<VideoFrame>>,
    initial_frame: Arc<VideoFrame>,
    out_w: usize,
    out_h: usize,
    v_stop: Arc<AtomicBool>,
    v_rot: Arc<AtomicU8>,
    v_accepted: Arc<AtomicBool>,
    a_accepted: Arc<AtomicBool>,
    video_frames_written: Arc<AtomicU64>,
    v_writing: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("screenx-rec-video".into())
        .spawn(move || {
            let Some(mut video_stream) =
                accept_with_stop(&video_listener, &v_stop, Duration::from_secs(10))
            else {
                return;
            };
            v_accepted.store(true, Ordering::Release);
            configure_loopback_video_socket(&video_stream);

            let mut canvas = vec![0u8; out_w * out_h * 4];
            fill_canvas_bg(&mut canvas);

            let mut latest_cached: Option<Arc<VideoFrame>> = Some(initial_frame);
            let mut cached_rot: Option<Rotation> = None;
            let mut cached_box: Option<(usize, usize, usize, usize)> = None;

            // Blit and send Frame #0 immediately so FFmpeg completes `avformat_find_stream_info`
            // on Input #0 (`rawvideo`) and immediately opens Input #1 (`s16le` audio TCP)!
            let init_rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
            if let Some(ref f) = latest_cached {
                cached_box = Some(blit_frame_to_rgba_canvas(
                    f,
                    init_rot,
                    out_w,
                    out_h,
                    &mut canvas,
                    cached_box,
                ));
                cached_rot = Some(init_rot);
            }

            v_writing.store(true, Ordering::Release);
            let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
            v_writing.store(false, Ordering::Release);
            if !ok {
                let _ = video_stream.flush();
                let _ = video_stream.shutdown(Shutdown::Write);
                return;
            }
            let mut total_written: u64 = 1;
            video_frames_written.store(total_written, Ordering::Release);

            // Wait briefly for FFmpeg to connect to the audio TCP input before starting 60fps pacing,
            // so video and audio timelines stay tightly synchronized from the start.
            let audio_wait_deadline = Instant::now() + Duration::from_secs(4);
            let mut last_probe_push = Instant::now();
            while !a_accepted.load(Ordering::Acquire) && !v_stop.load(Ordering::Acquire) {
                if Instant::now() >= audio_wait_deadline {
                    break;
                }
                if last_probe_push.elapsed() >= Duration::from_millis(200) {
                    // Safeguard in case an FFmpeg build requires >1 rawvideo frame during stream probe.
                    v_writing.store(true, Ordering::Release);
                    let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
                    v_writing.store(false, Ordering::Release);
                    if !ok {
                        let _ = video_stream.flush();
                        let _ = video_stream.shutdown(Shutdown::Write);
                        return;
                    }
                    total_written += 1;
                    video_frames_written.store(total_written, Ordering::Release);
                    last_probe_push = Instant::now();
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }

            let mut pace_origin = Instant::now();
            let mut paced_idx: u64 = 0;

            while !v_stop.load(Ordering::Acquire) {
                let mut got_new = false;
                while let Ok(f) = v_rx.try_recv() {
                    latest_cached = Some(f);
                    got_new = true;
                }
                let rot = u8_to_rotation(v_rot.load(Ordering::Relaxed));
                if (got_new || cached_rot != Some(rot))
                    && let Some(ref f) = latest_cached
                {
                    cached_box = Some(blit_frame_to_rgba_canvas(
                        f,
                        rot,
                        out_w,
                        out_h,
                        &mut canvas,
                        cached_box,
                    ));
                    cached_rot = Some(rot);
                }

                let write_t0 = Instant::now();
                v_writing.store(true, Ordering::Release);
                let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
                v_writing.store(false, Ordering::Release);
                if !ok {
                    break;
                }
                let write_elapsed = write_t0.elapsed();

                total_written += 1;
                paced_idx += 1;
                video_frames_written.store(total_written, Ordering::Release);

                let frame_dur = Duration::from_nanos(16_666_667);
                let mut next_due = pace_origin + Duration::from_nanos(paced_idx * 16_666_667);
                let now = Instant::now();
                if write_elapsed >= Duration::from_millis(80) {
                    pace_origin = now;
                    paced_idx = 0;
                } else if now >= next_due + frame_dur {
                    let mut dup_written = 0u32;
                    while Instant::now() >= next_due + frame_dur
                        && dup_written < 3
                        && !v_stop.load(Ordering::Acquire)
                    {
                        let dup_t0 = Instant::now();
                        v_writing.store(true, Ordering::Release);
                        let ok = write_frame_interruptible(&mut video_stream, &canvas, &v_stop);
                        v_writing.store(false, Ordering::Release);
                        if !ok {
                            break;
                        }
                        total_written += 1;
                        paced_idx += 1;
                        dup_written += 1;
                        video_frames_written.store(total_written, Ordering::Release);
                        next_due = pace_origin + Duration::from_nanos(paced_idx * 16_666_667);
                        if dup_t0.elapsed() >= Duration::from_millis(80) {
                            pace_origin = Instant::now();
                            paced_idx = 0;
                            break;
                        }
                    }
                    if Instant::now() > next_due + Duration::from_millis(200) {
                        pace_origin = Instant::now();
                        paced_idx = 0;
                    }
                } else if now < next_due {
                    sleep_until_or_stop(next_due, &v_stop);
                }
            }

            let _ = video_stream.flush();
            let _ = video_stream.shutdown(Shutdown::Write);
        })
        .context("Gagal membuat thread perekam video")
}

struct FinalizeOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    stderr: String,
}

fn finalize_recorder_handles(
    v_jh: Option<std::thread::JoinHandle<()>>,
    a_jh: Option<std::thread::JoinHandle<()>>,
    stderr_jh: Option<std::thread::JoinHandle<()>>,
    mut child_opt: Option<Child>,
    stderr_log: &Arc<Mutex<String>>,
    wait_budget: Duration,
) -> FinalizeOutcome {
    if let Some(jh) = v_jh {
        let _ = jh.join();
    }
    if let Some(jh) = a_jh {
        let _ = jh.join();
    }

    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;

    if let Some(mut child) = child_opt.take() {
        let deadline = Instant::now() + wait_budget;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_code = status.code();
                    break;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(None) => {
                    timed_out = true;
                    let _ = child.kill();
                    if let Ok(status) = child.wait() {
                        exit_code = status.code();
                    }
                    break;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }

    if let Some(jh) = stderr_jh {
        let _ = jh.join();
    }

    let stderr = stderr_log.lock().clone();
    FinalizeOutcome {
        exit_code,
        timed_out,
        stderr,
    }
}

fn drain_stderr_stream<R: Read>(mut reader: R, buf: &Arc<Mutex<String>>, encoder_name: &str) {
    let mut chunk = [0u8; 2048];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let text = String::from_utf8_lossy(&chunk[..n]);
                let mut g = buf.lock();
                if g.len() + text.len() > STDERR_CAPTURE_MAX_BYTES {
                    let keep_from = (g.len() + text.len()).saturating_sub(STDERR_CAPTURE_MAX_BYTES);
                    let drain_to = keep_from.min(g.len());
                    if drain_to > 0 {
                        let safe_boundary = g
                            .char_indices()
                            .map(|(i, _)| i)
                            .find(|&i| i >= drain_to)
                            .unwrap_or(g.len());
                        g.drain(..safe_boundary);
                    }
                }
                g.push_str(&text);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let captured = compact_stderr(&buf.lock());
    if !captured.is_empty() {
        warn!("FFmpeg recorder ({encoder_name}) stderr: {captured}");
    }
}

fn compact_stderr(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let joined = lines.join(" | ");
    if joined.len() > 600 {
        let start = joined.len() - 600;
        let boundary = joined
            .char_indices()
            .map(|(i, _)| i)
            .find(|&i| i >= start)
            .unwrap_or(0);
        format!("...{}", &joined[boundary..])
    } else {
        joined
    }
}

fn format_stderr_suffix(stderr_summary: &str) -> String {
    if stderr_summary.is_empty() {
        String::new()
    } else {
        format!(" — FFmpeg: {stderr_summary}")
    }
}

fn sleep_until_or_stop(deadline: Instant, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline - now;
        if rem > Duration::from_millis(2) {
            std::thread::sleep((rem - Duration::from_millis(1)).min(Duration::from_millis(10)));
        } else {
            std::thread::yield_now();
        }
    }
}

fn accept_with_stop(
    listener: &TcpListener,
    stop: &AtomicBool,
    timeout: Duration,
) -> Option<TcpStream> {
    let deadline = Instant::now() + timeout;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    None
}

/// Configures a loopback rawvideo `TcpStream` with an 8 MB `SO_SNDBUF` (exceeding 1440p/iPad
/// 5.8 MB frames) + `TCP_NODELAY` + non-blocking mode so Windows AFD completes each frame in
/// ~1 ms instead of stalling 30–46 ms across dozens of 64 KB `WouldBlock`/`WSAPoll` round-trips.
pub(crate) fn configure_loopback_video_socket(sock: &TcpStream) {
    let _ = sock.set_nodelay(true);
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        const SOL_SOCKET: i32 = 0xFFFF;
        const SO_SNDBUF: i32 = 0x1001;
        #[link(name = "ws2_32")]
        unsafe extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const u8,
                optlen: i32,
            ) -> i32;
        }
        let buf_bytes: i32 = 8 * 1024 * 1024;
        unsafe {
            let _ = setsockopt(
                sock.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_SNDBUF,
                (&buf_bytes as *const i32).cast::<u8>(),
                std::mem::size_of::<i32>() as i32,
            );
        }
    }
    let _ = sock.set_nonblocking(true);
}

/// Waits in the kernel for a non-blocking `TcpStream` to become writable (wakes in microseconds
/// when FFmpeg drains loopback TCP — zero 15.6 ms sleep stalls, zero CPU spin, zero `SO_SNDTIMEO`
/// Winsock byte-duplication). Returns `false` if the socket reports `POLLERR`/`POLLHUP`/`POLLNVAL`.
#[cfg(windows)]
pub(crate) fn wait_socket_writable(sock: &TcpStream, timeout_ms: u32) -> bool {
    use std::os::windows::io::AsRawSocket;
    #[repr(C)]
    struct WsaPollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }
    const POLLWRNORM: i16 = 0x0010;
    const POLL_BAD: i16 = 0x0001 | 0x0002 | 0x0004; // POLLERR | POLLHUP | POLLNVAL
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fdarray: *mut WsaPollFd, nfds: u32, timeout: i32) -> i32;
    }
    let mut pfd = WsaPollFd {
        fd: sock.as_raw_socket() as usize,
        events: POLLWRNORM,
        revents: 0,
    };
    let rc = unsafe { WSAPoll(&mut pfd, 1, timeout_ms as i32) };
    !(rc < 0 || (rc > 0 && (pfd.revents & POLL_BAD) != 0 && (pfd.revents & POLLWRNORM) == 0))
}

#[cfg(not(windows))]
pub(crate) fn wait_socket_writable(_sock: &TcpStream, _timeout_ms: u32) -> bool {
    std::thread::sleep(Duration::from_millis(1));
    true
}

/// Writes one complete video frame or audio chunk to FFmpeg's TCP input.
/// - If `stop` is already set BEFORE writing byte 0, returns `false` cleanly at the frame boundary.
/// - If we already wrote partial bytes of the current frame and `stop` becomes `true`, finishes
///   writing the rest of this frame (with a tight 500ms stall cap) so FFmpeg never receives a
///   truncated raw frame or split stereo sample at EOF.
fn write_frame_interruptible(stream: &mut TcpStream, frame: &[u8], stop: &AtomicBool) -> bool {
    // Non-blocking full-slice writes paired with 8 MB `SO_SNDBUF` + WSAPoll complete 4.5–5.8 MB
    // loopback frames in ~1 ms without Windows SO_SNDTIMEO byte duplication.
    let mut offset = 0usize;
    let mut stall_started: Option<Instant> = None;
    while offset < frame.len() {
        if offset == 0 && stop.load(Ordering::Acquire) {
            return false;
        }
        match stream.write(&frame[offset..]) {
            Ok(0) => return false,
            Ok(n) => {
                offset += n;
                stall_started = None;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                let start = *stall_started.get_or_insert_with(Instant::now);
                // While recording normally, tolerate up to 10s of backpressure (e.g. cold GPU NVENC init);
                // once stopping, abort after 500ms so shutdown can never stall.
                let max_stall = if stop.load(Ordering::Acquire) {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(10)
                };
                if start.elapsed() >= max_stall {
                    return false;
                }
                if !wait_socket_writable(stream, 100) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

fn verify_mp4_file(path: &Path) -> Result<u64> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("file tidak ditemukan di {}", path.display()))?;
    if !meta.is_file() {
        bail!("path bukan file reguler");
    }
    let len = meta.len();
    if len <= MIN_VALID_MP4_BYTES {
        bail!("ukuran file terlalu kecil ({len} bytes <= {MIN_VALID_MP4_BYTES} bytes)");
    }

    let mut file = std::fs::File::open(path).context("gagal membuka file MP4 untuk validasi")?;
    let mut pos: u64 = 0;
    let mut has_ftyp = false;
    let mut has_moov = false;
    let mut header = [0u8; 8];
    let mut ext_size = [0u8; 8];

    // Walk top-level ISO-BMFF boxes (`ftyp`, `moov`, `mdat`, `free`, ...).
    let mut boxes_checked = 0u32;
    while pos + 8 <= len && boxes_checked < 64 {
        file.seek(SeekFrom::Start(pos))
            .context("gagal membaca atom MP4")?;
        file.read_exact(&mut header)
            .context("header atom MP4 terpotong")?;
        let raw_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let box_type = &header[4..8];

        if box_type == b"ftyp" {
            has_ftyp = true;
        } else if box_type == b"moov" {
            has_moov = true;
        }

        let box_size = if raw_size == 0 {
            len - pos
        } else if raw_size == 1 {
            if pos + 16 > len {
                bail!("ukuran 64-bit atom MP4 terpotong");
            }
            file.read_exact(&mut ext_size)
                .context("gagal membaca ukuran 64-bit atom MP4")?;
            u64::from_be_bytes(ext_size)
        } else {
            raw_size
        };

        if box_size < 8 || pos.saturating_add(box_size) > len {
            break;
        }
        pos += box_size;
        boxes_checked += 1;
        if has_ftyp && has_moov {
            break;
        }
    }

    if !has_ftyp || !has_moov {
        bail!("struktur atom MP4 tidak lengkap (ftyp={has_ftyp}, moov={has_moov})");
    }

    Ok(len)
}

fn cleanup_invalid_mp4(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path)
        && meta.is_file()
    {
        let _ = std::fs::remove_file(path);
    }
}

pub fn default_recordings_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.video_dir().map(|v| v.join("ScreenX")))
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("Videos").join("ScreenX"))
        })
        .unwrap_or_else(|| std::env::temp_dir().join("ScreenX"))
}

pub fn resolve_recordings_dir(custom_dir: &str) -> PathBuf {
    let trimmed = custom_dir.trim();
    if !trimmed.is_empty() {
        PathBuf::from(trimmed)
    } else {
        default_recordings_dir()
    }
}

/// Opens the modern native Windows Explorer Folder Picker (`IFileOpenDialog` + `FOS_PICKFOLDERS`)
/// with zero external crate dependencies.
pub fn pick_recordings_folder_dialog(initial_dir: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Guid {
            data1: u32,
            data2: u16,
            data3: u16,
            data4: [u8; 8],
        }

        const CLSID_FILE_OPEN_DIALOG: Guid = Guid {
            data1: 0xDC1C_5A9C,
            data2: 0xE88A,
            data3: 0x4DDE,
            data4: [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7],
        };
        const IID_IFILE_OPEN_DIALOG: Guid = Guid {
            data1: 0xD57C_7288,
            data2: 0xD4AD,
            data3: 0x4768,
            data4: [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60],
        };
        const IID_ISHELL_ITEM: Guid = Guid {
            data1: 0x4382_6D1E,
            data2: 0xE718,
            data3: 0x42EE,
            data4: [0xBC, 0x55, 0xA1, 0xE2, 0x61, 0xC3, 0x7B, 0xFE],
        };

        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
        const CLSCTX_INPROC_SERVER: u32 = 0x1;
        const FOS_PICKFOLDERS: u32 = 0x0000_0020;
        const FOS_FORCEFILESYSTEM: u32 = 0x0000_0040;
        const FOS_PATHMUSTEXIST: u32 = 0x0000_0800;
        const SIGDN_FILESYSPATH: u32 = 0x8005_8000;

        #[link(name = "ole32")]
        unsafe extern "system" {
            fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
            fn CoUninitialize();
            fn CoCreateInstance(
                rclsid: *const Guid,
                p_unk_outer: *mut c_void,
                dw_cls_context: u32,
                riid: *const Guid,
                ppv: *mut *mut c_void,
            ) -> i32;
            fn CoTaskMemFree(pv: *mut c_void);
        }

        #[link(name = "shell32")]
        unsafe extern "system" {
            fn SHCreateItemFromParsingName(
                psz_path: *const u16,
                pbc: *mut c_void,
                riid: *const Guid,
                ppv: *mut *mut c_void,
            ) -> i32;
        }

        unsafe fn vt(obj: *mut c_void, idx: usize) -> *const c_void {
            let vtable = unsafe { *(obj as *const *const *const c_void) };
            unsafe { *vtable.add(idx) }
        }

        unsafe {
            let hr_init = CoInitializeEx(
                std::ptr::null_mut(),
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            );
            let did_init = hr_init >= 0;

            let mut dlg: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_FILE_OPEN_DIALOG,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IFILE_OPEN_DIALOG,
                &mut dlg,
            );
            if hr < 0 || dlg.is_null() {
                if did_init {
                    CoUninitialize();
                }
                return None;
            }

            type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
            type FnShow = unsafe extern "system" fn(*mut c_void, isize) -> i32;
            type FnSetOptions = unsafe extern "system" fn(*mut c_void, u32) -> i32;
            type FnGetOptions = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
            type FnSetFolder = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
            type FnSetTitle = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
            type FnGetResult = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
            type FnGetDisplayName =
                unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32;

            let release: FnRelease = std::mem::transmute(vt(dlg, 2));
            let show: FnShow = std::mem::transmute(vt(dlg, 3));
            let set_opts: FnSetOptions = std::mem::transmute(vt(dlg, 9));
            let get_opts: FnGetOptions = std::mem::transmute(vt(dlg, 10));
            let set_folder: FnSetFolder = std::mem::transmute(vt(dlg, 12));
            let set_title: FnSetTitle = std::mem::transmute(vt(dlg, 17));
            let get_result: FnGetResult = std::mem::transmute(vt(dlg, 20));

            let mut opts: u32 = 0;
            let _ = get_opts(dlg, &mut opts);
            let _ = set_opts(dlg, opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);

            let title_w: Vec<u16> = "Pilih Folder Penyimpanan Rekaman ScreenX\0"
                .encode_utf16()
                .collect();
            let _ = set_title(dlg, title_w.as_ptr());

            if initial_dir.is_dir() {
                let init_w: Vec<u16> = initial_dir
                    .as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let mut init_item: *mut c_void = std::ptr::null_mut();
                if SHCreateItemFromParsingName(
                    init_w.as_ptr(),
                    std::ptr::null_mut(),
                    &IID_ISHELL_ITEM,
                    &mut init_item,
                ) >= 0
                    && !init_item.is_null()
                {
                    let _ = set_folder(dlg, init_item);
                    let item_rel: FnRelease = std::mem::transmute(vt(init_item, 2));
                    let _ = item_rel(init_item);
                }
            }

            let mut picked: Option<PathBuf> = None;
            if show(dlg, 0) >= 0 {
                let mut item: *mut c_void = std::ptr::null_mut();
                if get_result(dlg, &mut item) >= 0 && !item.is_null() {
                    let get_name: FnGetDisplayName = std::mem::transmute(vt(item, 5));
                    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
                    if get_name(item, SIGDN_FILESYSPATH, &mut raw_ptr) >= 0 && !raw_ptr.is_null() {
                        let mut len = 0usize;
                        while *raw_ptr.add(len) != 0 {
                            len += 1;
                        }
                        let slice = std::slice::from_raw_parts(raw_ptr, len);
                        let os = std::ffi::OsString::from_wide(slice);
                        picked = Some(PathBuf::from(os));
                        CoTaskMemFree(raw_ptr.cast());
                    }
                    let item_rel: FnRelease = std::mem::transmute(vt(item, 2));
                    let _ = item_rel(item);
                }
            }

            let _ = release(dlg);
            if did_init {
                CoUninitialize();
            }
            picked
        }
    }
    #[cfg(not(windows))]
    {
        let _ = initial_dir;
        None
    }
}

fn unique_recording_path(rec_dir: &Path) -> PathBuf {
    let base = format!("ScreenX_{}", timestamp_slug());
    let first = rec_dir.join(format!("{base}.mp4"));
    if !first.exists() {
        return first;
    }
    for idx in 2..=999u32 {
        let candidate = rec_dir.join(format!("{base}_{idx}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    rec_dir.join(format!("{base}_{nanos}.mp4"))
}

pub(crate) fn resolve_ffmpeg_exe() -> Result<PathBuf> {
    static CACHED: OnceLock<PathBuf> = OnceLock::new();
    if let Some(p) = CACHED.get()
        && p.is_file()
    {
        return Ok(p.clone());
    }

    let found = find_ffmpeg_binary().ok_or_else(|| {
        anyhow!(
            "FFmpeg tidak ditemukan. Pastikan ffmpeg.exe tersedia di PATH atau di folder aplikasi ScreenX."
        )
    })?;

    let _ = CACHED.set(found.clone());
    Ok(found)
}

fn find_ffmpeg_binary() -> Option<PathBuf> {
    #[cfg(windows)]
    const EXE_NAME: &str = "ffmpeg.exe";
    #[cfg(not(windows))]
    const EXE_NAME: &str = "ffmpeg";

    // 1. Bundled next to screenx.exe (highest priority for standalone/installer builds)
    if let Ok(curr_exe) = std::env::current_exe()
        && let Some(dir) = curr_exe.parent()
    {
        for rel in [EXE_NAME, "bin/ffmpeg.exe", "ffmpeg/bin/ffmpeg.exe"] {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 2. Search PATH environment variable directly
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(EXE_NAME);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 3. Common Windows installation paths (WinGet, Scoop, Chocolatey, C:\ffmpeg)
    #[cfg(windows)]
    {
        if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
            let local_app = PathBuf::from(local_app);
            let winget_link = local_app
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join(EXE_NAME);
            if winget_link.is_file() {
                return Some(winget_link);
            }
            let packages_dir = local_app.join("Microsoft").join("WinGet").join("Packages");
            if let Ok(entries) = std::fs::read_dir(&packages_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if !name.contains("ffmpeg") {
                        continue;
                    }
                    let direct = entry.path().join("bin").join(EXE_NAME);
                    if direct.is_file() {
                        return Some(direct);
                    }
                    if let Ok(sub_entries) = std::fs::read_dir(entry.path()) {
                        for sub in sub_entries.flatten() {
                            let nested = sub.path().join("bin").join(EXE_NAME);
                            if nested.is_file() {
                                return Some(nested);
                            }
                        }
                    }
                }
            }
        }

        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let scoop = PathBuf::from(profile)
                .join("scoop")
                .join("shims")
                .join(EXE_NAME);
            if scoop.is_file() {
                return Some(scoop);
            }
        }

        for fixed in [
            r"C:\ffmpeg\bin\ffmpeg.exe",
            r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
            r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
        ] {
            let p = PathBuf::from(fixed);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedEncoder {
    Nvenc,
    Qsv,
    Amf,
    Cpu,
}

impl ResolvedEncoder {
    pub(crate) fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Qsv => "h264_qsv",
            Self::Amf => "h264_amf",
            Self::Cpu => "libx264",
        }
    }
}

fn encoder_video_args(encoder: ResolvedEncoder, quality: RecordQualityPreset) -> Vec<&'static str> {
    match encoder {
        ResolvedEncoder::Nvenc => {
            // Bounded VBR caps prevent 50-60+ Mbps gameplay spikes from exhausting SSD SLC write cache.
            let (preset, cq, maxrate, bufsize) = match quality {
                RecordQualityPreset::Balanced => ("p2", "26", "12M", "24M"),
                RecordQualityPreset::High => ("p3", "22", "22M", "44M"),
                RecordQualityPreset::Ultra => ("p4", "15", "36M", "72M"),
            };
            vec![
                "-c:v", "h264_nvenc", "-preset", preset, "-rc", "vbr", "-cq", cq, "-b:v", "0",
                "-maxrate", maxrate, "-bufsize", bufsize, "-bf", "0", "-g", "120", "-pix_fmt",
                "yuv420p",
            ]
        }
        ResolvedEncoder::Qsv => {
            let (q, maxrate, bufsize) = match quality {
                RecordQualityPreset::Balanced => ("26", "12M", "24M"),
                RecordQualityPreset::High => ("22", "22M", "44M"),
                RecordQualityPreset::Ultra => ("15", "36M", "72M"),
            };
            vec![
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-global_quality",
                q,
                "-maxrate",
                maxrate,
                "-bufsize",
                bufsize,
                "-g",
                "120",
                "-pix_fmt",
                "yuv420p",
            ]
        }
        ResolvedEncoder::Amf => {
            let (mode, qp) = match quality {
                RecordQualityPreset::Balanced => ("speed", "26"),
                RecordQualityPreset::High => ("balanced", "22"),
                RecordQualityPreset::Ultra => ("quality", "15"),
            };
            vec![
                "-c:v", "h264_amf", "-quality", mode, "-rc", "cqp", "-qp_i", qp, "-qp_p", qp,
                "-g", "120", "-pix_fmt", "yuv420p",
            ]
        }
        ResolvedEncoder::Cpu => {
            let (preset, crf, maxrate, bufsize) = match quality {
                RecordQualityPreset::Balanced => ("ultrafast", "25", "12M", "24M"),
                RecordQualityPreset::High => ("ultrafast", "22", "22M", "44M"),
                RecordQualityPreset::Ultra => ("veryfast", "16", "36M", "72M"),
            };
            vec![
                "-c:v", "libx264", "-preset", preset, "-crf", crf, "-maxrate", maxrate,
                "-bufsize", bufsize, "-g", "120", "-pix_fmt", "yuv420p",
            ]
        }
    }
}

fn has_nvidia_cuda() -> bool {
    #[cfg(windows)]
    {
        Path::new(r"C:\Windows\System32\nvcuda.dll").exists()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Runs a cached 1-frame hardware encoder probe (`h264_nvenc`, `h264_qsv`, or `h264_amf`) so
/// incompatible drivers fail fast and cleanly fall back without corrupting recordings.
fn probe_hw_encoder(ffmpeg_exe: &Path, encoder: ResolvedEncoder) -> bool {
    if encoder == ResolvedEncoder::Cpu {
        return true;
    }
    if encoder == ResolvedEncoder::Nvenc && !has_nvidia_cuda() {
        return false;
    }

    static PROBE_CACHE: OnceLock<Mutex<HashMap<&'static str, bool>>> = OnceLock::new();
    let cache = PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let enc_name = encoder.ffmpeg_name();
    if let Some(&cached) = cache.lock().get(enc_name) {
        return cached;
    }

    const W: usize = 256;
    const H: usize = 256;
    let frame_bytes = vec![128u8; W * H * 3 / 2];

    let mut cmd = Command::new(ffmpeg_exe);
    configure_hidden_command(&mut cmd);
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
        "256x256",
        "-r",
        "30",
        "-i",
        "pipe:0",
        "-frames:v",
        "1",
    ]);
    cmd.args(encoder_video_args(encoder, RecordQualityPreset::High));
    cmd.args(["-f", "null", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!("{enc_name} probe spawn failed: {e}");
            cache.lock().insert(enc_name, false);
            return false;
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&frame_bytes);
        drop(stdin);
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };

    if !success {
        let mut err_buf = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err_buf);
        }
        warn!(
            "{enc_name} hardware probe unavailable{}",
            format_stderr_suffix(&compact_stderr(&err_buf))
        );
    } else {
        info!("{enc_name} hardware encoder verified via 1-frame probe");
    }
    cache.lock().insert(enc_name, success);
    success
}

pub(crate) fn resolve_encoder(
    ffmpeg_exe: &Path,
    mode: RecordEncoderMode,
    out_w: usize,
    out_h: usize,
) -> ResolvedEncoder {
    let hw_dims_ok = out_w <= 4096 && out_h <= 4096;
    match mode {
        RecordEncoderMode::Cpu => ResolvedEncoder::Cpu,
        RecordEncoderMode::Nvenc => {
            if hw_dims_ok && probe_hw_encoder(ffmpeg_exe, ResolvedEncoder::Nvenc) {
                ResolvedEncoder::Nvenc
            } else {
                ResolvedEncoder::Cpu
            }
        }
        RecordEncoderMode::Qsv => {
            if hw_dims_ok && probe_hw_encoder(ffmpeg_exe, ResolvedEncoder::Qsv) {
                ResolvedEncoder::Qsv
            } else {
                ResolvedEncoder::Cpu
            }
        }
        RecordEncoderMode::Amf => {
            if hw_dims_ok && probe_hw_encoder(ffmpeg_exe, ResolvedEncoder::Amf) {
                ResolvedEncoder::Amf
            } else {
                ResolvedEncoder::Cpu
            }
        }
        RecordEncoderMode::Auto => {
            if hw_dims_ok {
                for cand in [
                    ResolvedEncoder::Nvenc,
                    ResolvedEncoder::Qsv,
                    ResolvedEncoder::Amf,
                ] {
                    if probe_hw_encoder(ffmpeg_exe, cand) {
                        return cand;
                    }
                }
            }
            ResolvedEncoder::Cpu
        }
    }
}

fn configure_hidden_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn configure_recorder_command(cmd: &mut Command) {
    // Normal priority keeps 271 MB/s loopback TCP & NVENC fed without 30-80 ms scheduler stalls;
    // live mirroring decode already runs at ABOVE_NORMAL so display stays 0 ms delay.
    configure_hidden_command(cmd);
}

#[allow(clippy::too_many_arguments)]
fn spawn_ffmpeg_recorder(
    ffmpeg_exe: &Path,
    output_path: &Path,
    out_w: usize,
    out_h: usize,
    video_port: u16,
    audio_port: u16,
    encoder: ResolvedEncoder,
    quality: RecordQualityPreset,
    input_yuv: bool,
    full_range: bool,
    color_space: VideoColorSpace,
) -> Result<Child> {
    let size_arg = format!("{out_w}x{out_h}");
    let video_tcp = format!("tcp://127.0.0.1:{video_port}");
    let audio_tcp = format!("tcp://127.0.0.1:{audio_port}");
    let in_pix_fmt = if input_yuv { "yuv420p" } else { "rgba" };
    let cs_name = match color_space {
        VideoColorSpace::Bt709 => "bt709",
        VideoColorSpace::Bt601 => "smpte170m",
    };
    let range_name = if full_range { "pc" } else { "tv" };

    let mut cmd = Command::new(ffmpeg_exe);
    configure_recorder_command(&mut cmd);

    // CRITICAL:
    // 1. `-probesize 32 -analyzeduration 0` BEFORE both rawvideo and s16le inputs so FFmpeg does
    //    not buffer 5 MB (~26s) of PCM audio before reading frame #1.
    // 2. Do NOT pass `-thread_queue_size` before `-i`: FFmpeg 9+ changed `-thread_queue_size` to
    //    a muxer-only output option and aborts with `Invalid argument` if placed on an input URL!
    // 3. Exact CFR `-r 60` rawvideo paired with master-slave `video_frames_written` audio lockstep
    //    guarantees 1:1 identical start time and zero cumulative A/V drift even across GPU/disk stalls.
    // 4. Feeding `yuv420p` directly skips CPU YUV->RGBA & FFmpeg swscale RGBA->YUV, cutting
    //    TCP bandwidth 2.67x (271 MB/s vs 723 MB/s) so live mirroring stays 0 ms delay!
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "warning",
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-f",
        "rawvideo",
        "-pix_fmt",
        in_pix_fmt,
        "-s",
        &size_arg,
        "-r",
        "60",
    ]);
    if input_yuv {
        cmd.args(["-color_range", range_name, "-colorspace", cs_name]);
    }
    cmd.args([
        "-i",
        &video_tcp,
        "-probesize",
        "32",
        "-analyzeduration",
        "0",
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-i",
        &audio_tcp,
        "-map",
        "0:v:0",
        "-map",
        "1:a:0",
    ]);

    cmd.args(encoder_video_args(encoder, quality));

    cmd.args([
        "-c:a",
        "aac",
        "-b:a",
        "192k",
        "-ar",
        "48000",
        "-ac",
        "2",
    ])
    .arg(output_path)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .with_context(|| {
        format!(
            "Gagal menjalankan FFmpeg ({}) untuk merekam MP4",
            ffmpeg_exe.display()
        )
    })
}

pub(crate) fn start_mic_capture(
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

pub(crate) fn compute_even_record_dims(w: usize, h: usize, max_long_edge: usize) -> (usize, usize) {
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
    if !ow.is_multiple_of(2) {
        ow += 1;
    }
    if !oh.is_multiple_of(2) {
        oh += 1;
    }
    (ow, oh)
}

pub(crate) fn fill_i420_bg(dst: &mut [u8], out_w: usize, out_h: usize, full_range: bool) {
    let y_len = out_w * out_h;
    if dst.len() < y_len + (y_len / 2) {
        return;
    }
    dst[..y_len].fill(if full_range { 8 } else { 16 });
    dst[y_len..y_len + (y_len / 2)].fill(128);
}

#[allow(clippy::too_many_arguments)]
fn blit_u8_plane(
    src: YuvPlaneView<'_>,
    src_w: usize,
    src_h: usize,
    rot: Rotation,
    dst: &mut [u8],
    dst_w: usize,
    off_x: usize,
    off_y: usize,
    box_w: usize,
    box_h: usize,
) {
    if src.ptr.is_null() || src_w == 0 || src_h == 0 || box_w == 0 || box_h == 0 {
        return;
    }

    // Ultra-fast 1:1 unrotated row memcpy (0.2 ms for 1179x2556!)
    if rot == Rotation::Deg0 && box_w == src_w && box_h == src_h {
        for by in 0..src_h {
            let srow = src.row(by);
            let dbase = (off_y + by) * dst_w + off_x;
            dst[dbase..dbase + src_w].copy_from_slice(&srow[..src_w]);
        }
        return;
    }

    // Cache-blocked 32x32 tile transpose for 1:1 Deg270 / Deg90
    if rot == Rotation::Deg270 && box_w == src_h && box_h == src_w {
        const TILE: usize = 32;
        for by0 in (0..box_h).step_by(TILE) {
            let by_end = (by0 + TILE).min(box_h);
            for bx0 in (0..box_w).step_by(TILE) {
                let bx_end = (bx0 + TILE).min(box_w);
                for bx in bx0..bx_end {
                    let srow = src.row(bx);
                    for by in by0..by_end {
                        let sx = src_w - 1 - by;
                        dst[(off_y + by) * dst_w + off_x + bx] = srow[sx];
                    }
                }
            }
        }
        return;
    }
    if rot == Rotation::Deg90 && box_w == src_h && box_h == src_w {
        const TILE: usize = 32;
        let sy_max = src_h - 1;
        for by0 in (0..box_h).step_by(TILE) {
            let by_end = (by0 + TILE).min(box_h);
            for bx0 in (0..box_w).step_by(TILE) {
                let bx_end = (bx0 + TILE).min(box_w);
                for bx in bx0..bx_end {
                    let srow = src.row(sy_max - bx);
                    for by in by0..by_end {
                        dst[(off_y + by) * dst_w + off_x + bx] = srow[by];
                    }
                }
            }
        }
        return;
    }

    let (disp_w, disp_h) = match rot {
        Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
        Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
    };
    let mut x_lut = vec![0usize; box_w];
    for (bx, slot) in x_lut.iter_mut().enumerate() {
        *slot = ((bx * disp_w) / box_w).min(disp_w - 1);
    }

    match rot {
        Rotation::Deg0 => {
            for by in 0..box_h {
                let dy = ((by * disp_h) / box_h).min(disp_h - 1);
                let srow = src.row(dy);
                let dbase = (off_y + by) * dst_w + off_x;
                for bx in 0..box_w {
                    dst[dbase + bx] = srow[x_lut[bx]];
                }
            }
        }
        Rotation::Deg180 => {
            let sx_max = src_w - 1;
            for by in 0..box_h {
                let dy = ((by * disp_h) / box_h).min(disp_h - 1);
                let srow = src.row(src_h - 1 - dy);
                let dbase = (off_y + by) * dst_w + off_x;
                for bx in 0..box_w {
                    dst[dbase + bx] = srow[sx_max - x_lut[bx]];
                }
            }
        }
        Rotation::Deg90 => {
            let sy_max = src_h - 1;
            let mut y_lut = vec![0usize; box_h];
            for (by, slot) in y_lut.iter_mut().enumerate() {
                *slot = ((by * disp_h) / box_h).min(src_w - 1);
            }
            // Cache-blocked 32x32 tiling avoids millions of random-column L1/TLB misses on scaled/chroma blits.
            const TILE: usize = 32;
            for by0 in (0..box_h).step_by(TILE) {
                let by_end = (by0 + TILE).min(box_h);
                for bx0 in (0..box_w).step_by(TILE) {
                    let bx_end = (bx0 + TILE).min(box_w);
                    for bx in bx0..bx_end {
                        let srow = src.row(sy_max - x_lut[bx]);
                        for by in by0..by_end {
                            dst[(off_y + by) * dst_w + off_x + bx] = srow[y_lut[by]];
                        }
                    }
                }
            }
        }
        Rotation::Deg270 => {
            let sx_max = src_w - 1;
            let mut y_lut = vec![0usize; box_h];
            for (by, slot) in y_lut.iter_mut().enumerate() {
                *slot = sx_max - ((by * disp_h) / box_h).min(sx_max);
            }
            const TILE: usize = 32;
            for by0 in (0..box_h).step_by(TILE) {
                let by_end = (by0 + TILE).min(box_h);
                for bx0 in (0..box_w).step_by(TILE) {
                    let bx_end = (bx0 + TILE).min(box_w);
                    for bx in bx0..bx_end {
                        let srow = src.row(x_lut[bx]);
                        for by in by0..by_end {
                            dst[(off_y + by) * dst_w + off_x + bx] = srow[y_lut[by]];
                        }
                    }
                }
            }
        }
    }
}

/// Blits any zero-copy `YuvVideoFrame` (`I444`/`I422`/`I420`/`Nv12`, `AvFrame` or `Packed`) directly
/// into an even-sized `yuv420p` canvas with zero RGBA conversion and zero heap allocation on 1:1 paths!
pub(crate) fn blit_yuv_to_i420_canvas(
    frame: &YuvVideoFrame,
    rot: Rotation,
    out_w: usize,
    out_h: usize,
    dst: &mut [u8],
    prev_box: Option<(usize, usize, usize, usize)>,
) -> (usize, usize, usize, usize) {
    let src_w = frame.width;
    let src_h = frame.height;
    let y_len = out_w * out_h;
    let cw_out = out_w / 2;
    let ch_out = out_h / 2;
    let uv_len = cw_out * ch_out;
    if src_w == 0
        || src_h == 0
        || out_w == 0
        || out_h == 0
        || !frame.has_valid_storage()
        || dst.len() < y_len + uv_len * 2
    {
        return prev_box.unwrap_or((0, 0, 0, 0));
    }

    let (disp_w, disp_h) = match rot {
        Rotation::Deg0 | Rotation::Deg180 => (src_w, src_h),
        Rotation::Deg90 | Rotation::Deg270 => (src_h, src_w),
    };
    let scale = (out_w as f32 / disp_w as f32).min(out_h as f32 / disp_h as f32);
    let box_w = ((disp_w as f32 * scale).round() as usize).clamp(2, out_w);
    let box_h = ((disp_h as f32 * scale).round() as usize).clamp(2, out_h);
    let off_x = ((out_w - box_w) / 2) & !1;
    let off_y = ((out_h - box_h) / 2) & !1;
    let current_box = (off_x, off_y, box_w, box_h);

    if (box_w < out_w || box_h < out_h) && prev_box != Some(current_box) {
        fill_i420_bg(dst, out_w, out_h, frame.full_range);
    }

    let [py, pu, pv] = frame.plane_views();
    let (src_cw, src_ch) = frame.layout.chroma_dims(src_w, src_h);
    let (dst_y, rest) = dst.split_at_mut(y_len);
    let (dst_u, dst_v) = rest.split_at_mut(uv_len);

    // 1. Luma (Y) plane at full resolution
    blit_u8_plane(py, src_w, src_h, rot, dst_y, out_w, off_x, off_y, box_w, box_h);

    // 2. Chroma (U & V) planes at half resolution (box_cw x box_ch)
    let off_cx = off_x / 2;
    let off_cy = off_y / 2;
    let box_cw = (box_w / 2).clamp(1, cw_out - off_cx);
    let box_ch = (box_h / 2).clamp(1, ch_out - off_cy);

    match frame.layout {
        YuvChromaLayout::Nv12 => {
            let (c_disp_w, c_disp_h) = match rot {
                Rotation::Deg0 | Rotation::Deg180 => (src_cw, src_ch),
                Rotation::Deg90 | Rotation::Deg270 => (src_ch, src_cw),
            };
            let mut x_lut = vec![0usize; box_cw];
            for (bx, slot) in x_lut.iter_mut().enumerate() {
                *slot = ((bx * c_disp_w) / box_cw).min(c_disp_w.saturating_sub(1));
            }
            for by in 0..box_ch {
                let dy = ((by * c_disp_h) / box_ch).min(c_disp_h.saturating_sub(1));
                let dbase = (off_cy + by) * cw_out + off_cx;
                match rot {
                    Rotation::Deg0 => {
                        let srow = pu.row(dy);
                        for bx in 0..box_cw {
                            let sx = x_lut[bx] * 2;
                            dst_u[dbase + bx] = srow[sx];
                            dst_v[dbase + bx] = srow[sx + 1];
                        }
                    }
                    Rotation::Deg180 => {
                        let srow = pu.row(src_ch - 1 - dy);
                        let sx_max = src_cw - 1;
                        for bx in 0..box_cw {
                            let sx = (sx_max - x_lut[bx]) * 2;
                            dst_u[dbase + bx] = srow[sx];
                            dst_v[dbase + bx] = srow[sx + 1];
                        }
                    }
                    Rotation::Deg90 => {
                        let sx = dy * 2;
                        let sy_max = src_ch - 1;
                        for bx in 0..box_cw {
                            let srow = pu.row(sy_max - x_lut[bx]);
                            dst_u[dbase + bx] = srow[sx];
                            dst_v[dbase + bx] = srow[sx + 1];
                        }
                    }
                    Rotation::Deg270 => {
                        let sx = (src_cw - 1 - dy) * 2;
                        for bx in 0..box_cw {
                            let srow = pu.row(x_lut[bx]);
                            dst_u[dbase + bx] = srow[sx];
                            dst_v[dbase + bx] = srow[sx + 1];
                        }
                    }
                }
            }
        }
        _ => {
            blit_u8_plane(pu, src_cw, src_ch, rot, dst_u, cw_out, off_cx, off_cy, box_cw, box_ch);
            blit_u8_plane(pv, src_cw, src_ch, rot, dst_v, cw_out, off_cx, off_cy, box_cw, box_ch);
        }
    }

    current_box
}

fn fill_canvas_bg(dst: &mut [u8]) {
    for px in dst.as_chunks_mut::<4>().0 {
        px[0] = 8;
        px[1] = 10;
        px[2] = 14;
        px[3] = 255;
    }
}

fn blit_frame_to_rgba_canvas(
    frame: &VideoFrame,
    rot: Rotation,
    out_w: usize,
    out_h: usize,
    dst: &mut [u8],
    prev_box: Option<(usize, usize, usize, usize)>,
) -> (usize, usize, usize, usize) {
    let src_w = frame.width;
    let src_h = frame.height;
    let rgba = frame.rgba_bytes();
    if src_w == 0
        || src_h == 0
        || out_w == 0
        || out_h == 0
        || rgba.len() < src_w.saturating_mul(src_h).saturating_mul(4)
        || dst.len() < out_w.saturating_mul(out_h).saturating_mul(4)
    {
        return prev_box.unwrap_or((0, 0, 0, 0));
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
    let current_box = (off_x, off_y, box_w, box_h);

    if (box_w < out_w || box_h < out_h) && prev_box != Some(current_box) {
        fill_canvas_bg(dst);
    }

    // Fast path for 1:1 unrotated scanline copy (avoids 3M scalar pixel copies on 1179x2556 -> 1180x2556).
    if rot == Rotation::Deg0 && box_w == src_w && box_h == src_h {
        let row_bytes = src_w * 4;
        for by in 0..src_h {
            let src_base = by * row_bytes;
            let dst_base = ((off_y + by) * out_w + off_x) * 4;
            dst[dst_base..dst_base + row_bytes]
                .copy_from_slice(&rgba[src_base..src_base + row_bytes]);
        }
        return current_box;
    }

    // SAFETY: `[u8; 4]` has alignment 1; lengths were validated above against `src_w*src_h*4` and `out_w*out_h*4`.
    let src_px: &[[u8; 4]] =
        unsafe { std::slice::from_raw_parts(rgba.as_ptr().cast::<[u8; 4]>(), src_w * src_h) };
    let dst_px: &mut [[u8; 4]] =
        unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<[u8; 4]>(), out_w * out_h) };

    // Cache-blocked 32x32 tile transpose fast paths for 1:1 90° and 270° rotations (avoids L1 thrashing).
    if rot == Rotation::Deg270 && box_w == src_h && box_h == src_w {
        const TILE: usize = 32;
        for by0 in (0..box_h).step_by(TILE) {
            let by_end = (by0 + TILE).min(box_h);
            for bx0 in (0..box_w).step_by(TILE) {
                let bx_end = (bx0 + TILE).min(box_w);
                for by in by0..by_end {
                    let sx = src_w - 1 - by;
                    let dst_row = (off_y + by) * out_w + off_x;
                    for bx in bx0..bx_end {
                        dst_px[dst_row + bx] = src_px[bx * src_w + sx];
                    }
                }
            }
        }
        return current_box;
    }
    if rot == Rotation::Deg90 && box_w == src_h && box_h == src_w {
        const TILE: usize = 32;
        let sy_max = src_h - 1;
        for by0 in (0..box_h).step_by(TILE) {
            let by_end = (by0 + TILE).min(box_h);
            for bx0 in (0..box_w).step_by(TILE) {
                let bx_end = (bx0 + TILE).min(box_w);
                for by in by0..by_end {
                    let sx = by;
                    let dst_row = (off_y + by) * out_w + off_x;
                    for bx in bx0..bx_end {
                        dst_px[dst_row + bx] = src_px[(sy_max - bx) * src_w + sx];
                    }
                }
            }
        }
        return current_box;
    }

    let mut x_lut = vec![0usize; box_w];
    for (bx, slot) in x_lut.iter_mut().enumerate() {
        *slot = ((bx * disp_w) / box_w).min(disp_w - 1);
    }

    for by in 0..box_h {
        let dy = ((by * disp_h) / box_h).min(disp_h - 1);
        let dst_row_base = (off_y + by) * out_w + off_x;
        let dst_row = &mut dst_px[dst_row_base..dst_row_base + box_w];

        match rot {
            Rotation::Deg0 => {
                let src_row_base = dy * src_w;
                for bx in 0..box_w {
                    dst_row[bx] = src_px[src_row_base + x_lut[bx]];
                }
            }
            Rotation::Deg90 => {
                let sy_const = src_h - 1;
                for bx in 0..box_w {
                    let sx = dy;
                    let sy = sy_const - x_lut[bx];
                    dst_row[bx] = src_px[sy * src_w + sx];
                }
            }
            Rotation::Deg180 => {
                let sy = src_h - 1 - dy;
                let src_row_base = sy * src_w;
                let sx_max = src_w - 1;
                for bx in 0..box_w {
                    dst_row[bx] = src_px[src_row_base + (sx_max - x_lut[bx])];
                }
            }
            Rotation::Deg270 => {
                let sx = src_w - 1 - dy;
                for bx in 0..box_w {
                    let sy = x_lut[bx];
                    dst_row[bx] = src_px[sy * src_w + sx];
                }
            }
        }
    }

    current_box
}

pub(crate) fn rotation_to_u8(r: Rotation) -> u8 {
    match r {
        Rotation::Deg0 => 0,
        Rotation::Deg90 => 1,
        Rotation::Deg180 => 2,
        Rotation::Deg270 => 3,
    }
}

pub(crate) fn u8_to_rotation(v: u8) -> Rotation {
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

// ============================================================================
// Zero-CPU Compressed Instant Replay Ring Buffer (15s / 30s / 60s on-demand)
// ============================================================================

const REPLAY_MAX_BYTES: usize = 256 * 1024 * 1024;
const REPLAY_SLACK_SECS: u64 = 6;

struct ReplayVideoPacket {
    arrived: Instant,
    data: Vec<u8>,
    is_keyframe: bool,
}

struct ReplayAudioPacket {
    arrived: Instant,
    pcm: Vec<i16>,
}

#[derive(Default)]
struct ReplayBufferInner {
    video: VecDeque<ReplayVideoPacket>,
    audio: VecDeque<ReplayAudioPacket>,
    param_sets: Vec<u8>,
    is_hevc: bool,
    video_bytes: usize,
    audio_bytes: usize,
}

pub struct ReplaySnapshot {
    pub is_hevc: bool,
    pub param_sets: Vec<u8>,
    pub video_chunks: Vec<Vec<u8>>,
    pub audio_pcm: Vec<i16>,
    pub duration: Duration,
    pub measured_fps: f32,
}

/// Zero-overhead compressed H.264/HEVC + 48 kHz LPCM ring buffer for Instant Replay.
/// Uses 0 heap bytes and 0% CPU when disabled; when armed, keeps raw compressed NAL units
/// in RAM (no continuous re-encoding!) and encodes an MP4 clip only when the user presses Save.
pub struct ReplayBuffer {
    enabled: AtomicBool,
    duration_secs: AtomicU16,
    inner: Mutex<ReplayBufferInner>,
}

impl ReplayBuffer {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            duration_secs: AtomicU16::new(30),
            inner: Mutex::new(ReplayBufferInner::default()),
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        let prev = self.enabled.swap(enabled, Ordering::SeqCst);
        if prev && !enabled {
            self.clear();
        }
    }

    #[allow(dead_code)]
    pub fn duration_secs(&self) -> u16 {
        self.duration_secs.load(Ordering::Relaxed)
    }

    pub fn set_duration_secs(&self, secs: u16) {
        let clamped = secs.clamp(10, 120);
        self.duration_secs.store(clamped, Ordering::Relaxed);
        if self.is_enabled() {
            let mut st = self.inner.lock();
            Self::trim_locked(&mut st, Instant::now(), clamped as u64);
        }
    }

    pub fn clear(&self) {
        let mut st = self.inner.lock();
        st.video.clear();
        st.video.shrink_to_fit();
        st.audio.clear();
        st.audio.shrink_to_fit();
        st.param_sets.clear();
        st.param_sets.shrink_to_fit();
        st.video_bytes = 0;
        st.audio_bytes = 0;
    }

    /// Pushes one already-compressed Annex-B video access unit (called directly from USB/AirPlay ingest).
    #[inline]
    pub fn push_video_au(
        &self,
        annex_b: &[u8],
        is_keyframe: bool,
        is_hevc: bool,
        param_sets: &[u8],
    ) {
        if !self.enabled.load(Ordering::Relaxed) || annex_b.is_empty() {
            return;
        }
        self.push_video_au_at(annex_b, is_keyframe, is_hevc, param_sets, Instant::now());
    }

    fn push_video_au_at(
        &self,
        annex_b: &[u8],
        is_keyframe: bool,
        is_hevc: bool,
        param_sets: &[u8],
        now: Instant,
    ) {
        let dur_secs = self.duration_secs.load(Ordering::Relaxed) as u64;
        let mut st = self.inner.lock();
        if st.is_hevc != is_hevc {
            st.video.clear();
            st.video_bytes = 0;
            st.param_sets.clear();
            st.is_hevc = is_hevc;
        }
        if !param_sets.is_empty() && st.param_sets.as_slice() != param_sets {
            st.param_sets.clear();
            st.param_sets.extend_from_slice(param_sets);
        }
        st.video_bytes = st.video_bytes.saturating_add(annex_b.len());
        st.video.push_back(ReplayVideoPacket {
            arrived: now,
            data: annex_b.to_vec(),
            is_keyframe,
        });
        Self::trim_locked(&mut st, now, dur_secs);
    }

    /// Pushes pre-mute 48 kHz stereo i16 PCM into the Instant Replay audio ring.
    #[inline]
    pub fn push_audio_pcm_48k(&self, pcm: &[i16]) {
        if !self.enabled.load(Ordering::Relaxed) || pcm.is_empty() {
            return;
        }
        let now = Instant::now();
        let dur_secs = self.duration_secs.load(Ordering::Relaxed) as u64;
        let mut st = self.inner.lock();
        st.audio_bytes = st.audio_bytes.saturating_add(pcm.len() * 2);
        st.audio.push_back(ReplayAudioPacket {
            arrived: now,
            pcm: pcm.to_vec(),
        });
        Self::trim_locked(&mut st, now, dur_secs);
    }

    fn trim_locked(st: &mut ReplayBufferInner, now: Instant, target_secs: u64) {
        let keep_window = Duration::from_secs(target_secs + REPLAY_SLACK_SECS);
        let max_cutoff = now.checked_sub(keep_window);

        if let Some(cutoff) = max_cutoff {
            // Trim old video packets while trying to preserve a leading keyframe right before cutoff
            while st.video.len() > 2 {
                let oldest = &st.video[0];
                if oldest.arrived >= cutoff {
                    break;
                }
                let next_is_kf = st.video.get(1).is_some_and(|p| p.is_keyframe);
                let has_later_kf = next_is_kf
                    || st.video.iter().skip(1).any(|p| p.is_keyframe && p.arrived <= cutoff);
                // Always drop if way past slack (> +12s) or if another keyframe exists before cutoff
                let way_too_old = now.saturating_duration_since(oldest.arrived)
                    > Duration::from_secs(target_secs + REPLAY_SLACK_SECS * 2);
                if has_later_kf || !oldest.is_keyframe || way_too_old {
                    if let Some(popped) = st.video.pop_front() {
                        st.video_bytes = st.video_bytes.saturating_sub(popped.data.len());
                    }
                } else {
                    break;
                }
            }

            while let Some(front) = st.audio.front() {
                if front.arrived < cutoff {
                    if let Some(popped) = st.audio.pop_front() {
                        st.audio_bytes = st.audio_bytes.saturating_sub(popped.pcm.len() * 2);
                    }
                } else {
                    break;
                }
            }
        }

        // Enforce strict 256 MB hard RAM cap
        while st.video_bytes + st.audio_bytes > REPLAY_MAX_BYTES && st.video.len() > 2 {
            if let Some(popped) = st.video.pop_front() {
                st.video_bytes = st.video_bytes.saturating_sub(popped.data.len());
            }
        }
    }

    /// Approximate duration of video currently buffered in seconds.
    pub fn buffered_secs(&self) -> f32 {
        if !self.is_enabled() {
            return 0.0;
        }
        let st = self.inner.lock();
        let (Some(first), Some(last)) = (st.video.front(), st.video.back()) else {
            return 0.0;
        };
        last.arrived
            .saturating_duration_since(first.arrived)
            .as_secs_f32()
            .min(self.duration_secs.load(Ordering::Relaxed) as f32)
    }

    /// Snapshots the last `duration_secs` starting from the nearest IDR keyframe so playback is 100% glitch-free.
    pub fn snapshot(&self) -> Result<ReplaySnapshot> {
        let dur_secs = self.duration_secs.load(Ordering::Relaxed) as u64;
        let st = self.inner.lock();
        if st.video.len() < 4 {
            bail!("Instant Replay buffer is still filling — wait a second and try again");
        }
        let last_ts = st.video.back().unwrap().arrived;
        let target_start = last_ts
            .checked_sub(Duration::from_secs(dur_secs))
            .unwrap_or_else(|| st.video.front().unwrap().arrived);

        // Anchor on the latest IDR keyframe at or before target_start; fallback to earliest IDR keyframe.
        let start_idx = st
            .video
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| p.is_keyframe && p.arrived <= target_start)
            .map(|(i, _)| i)
            .or_else(|| st.video.iter().position(|p| p.is_keyframe))
            .unwrap_or(0);

        let first_ts = st.video[start_idx].arrived;
        let clip_dur = last_ts
            .saturating_duration_since(first_ts)
            .max(Duration::from_millis(250));
        let frame_count = st.video.len() - start_idx;
        let raw_fps = (frame_count as f32 / clip_dur.as_secs_f32()).clamp(15.0, 120.0);
        let measured_fps = if (55.0..=65.0).contains(&raw_fps) {
            60.0
        } else if (27.0..=33.0).contains(&raw_fps) {
            30.0
        } else {
            raw_fps
        };

        let mut video_chunks = Vec::with_capacity(frame_count);
        for pkt in st.video.iter().skip(start_idx) {
            video_chunks.push(pkt.data.clone());
        }

        let mut audio_pcm = Vec::new();
        for ap in &st.audio {
            if ap.arrived >= first_ts {
                audio_pcm.extend_from_slice(&ap.pcm);
            }
        }

        Ok(ReplaySnapshot {
            is_hevc: st.is_hevc,
            param_sets: st.param_sets.clone(),
            video_chunks,
            audio_pcm,
            duration: clip_dur,
            measured_fps,
        })
    }

    /// Exports an Instant Replay `.mp4` clip on a background thread (0 ms UI freeze).
    pub fn save_replay_async(
        self: &Arc<Self>,
        rec_dir: PathBuf,
        rotation: Rotation,
        quality: RecordQualityPreset,
        encoder_mode: RecordEncoderMode,
        done_tx: Sender<Result<(PathBuf, Duration), String>>,
    ) {
        let this = Arc::clone(self);
        std::thread::Builder::new()
            .name("screenx-replay-save".into())
            .spawn(move || {
                let res = this
                    .save_replay_sync(&rec_dir, rotation, quality, encoder_mode)
                    .map_err(|e| format!("{e:#}"));
                let _ = done_tx.send(res);
            })
            .ok();
    }

    fn save_replay_sync(
        &self,
        rec_dir: &Path,
        rotation: Rotation,
        quality: RecordQualityPreset,
        encoder_mode: RecordEncoderMode,
    ) -> Result<(PathBuf, Duration)> {
        let snap = self.snapshot()?;
        std::fs::create_dir_all(rec_dir).with_context(|| {
            format!(
                "Failed to create recordings folder at {}",
                rec_dir.display()
            )
        })?;
        let out_path = unique_replay_path(rec_dir);
        let ffmpeg_exe = resolve_ffmpeg_exe()?;

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir();
        let ext = if snap.is_hevc { "h265" } else { "h264" };
        let tmp_vid = tmp_dir.join(format!("screenx_replay_{}_{stamp}.{ext}", std::process::id()));
        let tmp_aud = tmp_dir.join(format!("screenx_replay_{}_{stamp}.pcm", std::process::id()));

        struct TempCleanup(PathBuf, PathBuf);
        impl Drop for TempCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                let _ = std::fs::remove_file(&self.1);
            }
        }
        let _cleanup = TempCleanup(tmp_vid.clone(), tmp_aud.clone());

        {
            let mut vf = std::fs::File::create(&tmp_vid)
                .context("Failed to write temporary replay video bitstream")?;
            let first_has_params = !snap.param_sets.is_empty()
                && snap
                    .video_chunks
                    .first()
                    .is_some_and(|c| c.starts_with(&snap.param_sets));
            if !snap.param_sets.is_empty() && !first_has_params {
                vf.write_all(&snap.param_sets)?;
            }
            for chunk in &snap.video_chunks {
                vf.write_all(chunk)?;
            }
            vf.flush()?;
        }

        let has_audio = !snap.audio_pcm.is_empty();
        if has_audio {
            let mut af = std::fs::File::create(&tmp_aud)
                .context("Failed to write temporary replay PCM audio")?;
            let raw_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    snap.audio_pcm.as_ptr().cast::<u8>(),
                    snap.audio_pcm.len() * 2,
                )
            };
            af.write_all(raw_bytes)?;
            af.flush()?;
        }

        let chosen_encoder = resolve_encoder(&ffmpeg_exe, encoder_mode, 2560, 2560);
        let run_export = |enc: ResolvedEncoder| -> Result<()> {
            let vf_filter = match rotation {
                Rotation::Deg0 => "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
                Rotation::Deg90 => "transpose=1,scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
                Rotation::Deg180 => {
                    "transpose=1,transpose=1,scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p"
                }
                Rotation::Deg270 => "transpose=2,scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
            };
            let fps_str = format!("{:.2}", snap.measured_fps);
            let in_fmt = if snap.is_hevc { "hevc" } else { "h264" };

            let mut cmd = Command::new(&ffmpeg_exe);
            configure_recorder_command(&mut cmd);
            cmd.args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-r",
                &fps_str,
                "-f",
                in_fmt,
                "-i",
            ])
            .arg(&tmp_vid);

            if has_audio {
                cmd.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
                    .arg(&tmp_aud)
                    .args(["-map", "0:v:0", "-map", "1:a:0"]);
            } else {
                cmd.args(["-map", "0:v:0"]);
            }

            cmd.args(["-vf", vf_filter]);
            cmd.args(encoder_video_args(enc, quality));
            if has_audio {
                cmd.args([
                    "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2", "-shortest",
                ]);
            }
            cmd.args(["-movflags", "+faststart"])
                .arg(&out_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            let out = cmd.output().context("Failed to execute FFmpeg for Instant Replay")?;
            if !out.status.success() {
                let err_txt = compact_stderr(&String::from_utf8_lossy(&out.stderr));
                cleanup_invalid_mp4(&out_path);
                bail!(
                    "FFmpeg ({}) failed saving replay{}",
                    enc.ffmpeg_name(),
                    format_stderr_suffix(&err_txt)
                );
            }
            verify_mp4_file(&out_path)?;
            Ok(())
        };

        if let Err(hw_err) = run_export(chosen_encoder) {
            if chosen_encoder != ResolvedEncoder::Cpu {
                warn!(
                    "Instant Replay export with {} failed ({hw_err:#}); retrying with libx264",
                    chosen_encoder.ffmpeg_name()
                );
                run_export(ResolvedEncoder::Cpu)?;
            } else {
                return Err(hw_err);
            }
        }

        info!(
            "Instant Replay saved -> {} ({:.1}s, {} video packets, audio={})",
            out_path.display(),
            snap.duration.as_secs_f32(),
            snap.video_chunks.len(),
            has_audio
        );
        Ok((out_path, snap.duration))
    }
}

fn unique_replay_path(rec_dir: &Path) -> PathBuf {
    let base = format!("ScreenX_Replay_{}", timestamp_slug());
    let first = rec_dir.join(format!("{base}.mp4"));
    if !first.exists() {
        return first;
    }
    for idx in 2..=999u32 {
        let candidate = rec_dir.join(format!("{base}_{idx}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    rec_dir.join(format!("{base}_{nanos}.mp4"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{YuvChromaLayout, YuvVideoFrame};

    struct CleanupFile(Option<PathBuf>);

    impl Drop for CleanupFile {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn make_synthetic_i420_frame(width: usize, height: usize, seq: u64) -> YuvVideoFrame {
        let y_len = width * height;
        let (cw, ch) = YuvChromaLayout::I420.chroma_dims(width, height);
        let c_len = cw * ch;
        let mut data = vec![0u8; y_len + c_len * 2];

        let luma_shift = ((seq * 11) % 180) as u8;
        for row in 0..height {
            let base = row * width;
            let row_val = ((row * 255) / height.max(1)) as u8;
            let val = row_val.wrapping_add(luma_shift);
            data[base..base + width].fill(val);
        }

        let u_val = 90u8.wrapping_add(((seq * 7) % 80) as u8);
        let v_val = 170u8.wrapping_sub(((seq * 5) % 80) as u8);
        data[y_len..y_len + c_len].fill(u_val);
        data[y_len + c_len..].fill(v_val);

        YuvVideoFrame::from_packed(width, height, YuvChromaLayout::I420, false, data, seq, None)
    }

    fn make_stereo_sine_pcm(phase_frames: &mut u64, stereo_frames: usize) -> Vec<i16> {
        let mut out = Vec::with_capacity(stereo_frames * 2);
        for _ in 0..stereo_frames {
            let t = (*phase_frames as f32) / 48_000.0;
            let l = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 14_000.0) as i16;
            let r = ((2.0 * std::f32::consts::PI * 880.0 * t).sin() * 14_000.0) as i16;
            out.push(l);
            out.push(r);
            *phase_frames += 1;
        }
        out
    }

    fn resolve_ffprobe_for_test(ffmpeg_exe: &Path) -> Option<PathBuf> {
        #[cfg(windows)]
        const PROBE_NAME: &str = "ffprobe.exe";
        #[cfg(not(windows))]
        const PROBE_NAME: &str = "ffprobe";

        if let Some(dir) = ffmpeg_exe.parent() {
            let sibling = dir.join(PROBE_NAME);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(PROBE_NAME);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn assert_mp4_has_h264_and_aac(
        path: &Path,
        expected_w: usize,
        expected_h: usize,
        ffmpeg_exe: &Path,
    ) {
        let meta = std::fs::metadata(path).expect("output MP4 metadata must exist");
        assert!(meta.is_file(), "output MP4 must be a regular file");
        assert!(
            meta.len() > 10_240,
            "output MP4 must be > 10 KB, got {} bytes",
            meta.len()
        );

        let atom_bytes = verify_mp4_file(path).expect("output MP4 must have valid ftyp+moov atoms");
        assert_eq!(atom_bytes, meta.len());

        if let Some(ffprobe_exe) = resolve_ffprobe_for_test(ffmpeg_exe) {
            let out = Command::new(&ffprobe_exe)
                .args([
                    "-hide_banner",
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_type,codec_name,width,height,sample_rate,channels,nb_frames,duration",
                    "-of",
                    "compact=p=0",
                ])
                .arg(path)
                .output()
                .expect("ffprobe must execute");
            assert!(
                out.status.success(),
                "ffprobe failed on {}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            println!("ffprobe ({}):\n{}", path.display(), stdout.trim());

            let parse_field = |line: &str, key: &str| -> Option<String> {
                line.split('|').find_map(|part| {
                    part.trim()
                        .strip_prefix(&format!("{key}="))
                        .map(|v| v.trim().to_string())
                })
            };

            let video_line = stdout
                .lines()
                .find(|l| {
                    l.contains("codec_type=video")
                        && l.contains("codec_name=h264")
                        && l.contains(&format!("width={expected_w}"))
                        && l.contains(&format!("height={expected_h}"))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "MP4 missing expected H.264 {expected_w}x{expected_h} video stream:\n{stdout}"
                    )
                });
            let audio_line = stdout
                .lines()
                .find(|l| {
                    l.contains("codec_type=audio")
                        && l.contains("codec_name=aac")
                        && l.contains("sample_rate=48000")
                        && l.contains("channels=2")
                })
                .unwrap_or_else(|| {
                    panic!("MP4 missing expected 48kHz stereo AAC audio stream:\n{stdout}")
                });

            let v_frames: u64 = parse_field(video_line, "nb_frames")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let v_dur: f64 = parse_field(video_line, "duration")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            let a_dur: f64 = parse_field(audio_line, "duration")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);

            assert!(
                v_frames >= 25,
                "expected >= 25 encoded H.264 frames (~60fps), got {v_frames} ({video_line})"
            );
            assert!(
                v_dur >= 0.45 && a_dur >= 0.45,
                "expected both video ({v_dur:.2}s) and audio ({a_dur:.2}s) >= 0.45s"
            );
            assert!(
                (v_dur - a_dur).abs() <= 0.06,
                "video ({v_dur:.3}s) and audio ({a_dur:.3}s) durations drifted apart"
            );
        }
    }

    #[test]
    fn test_screen_recorder_writes_playable_mp4_with_audio() {
        let ffmpeg_exe = resolve_ffmpeg_exe().expect("ffmpeg.exe must be available for E2E test");
        let rec_dir = default_recordings_dir();
        assert_eq!(
            rec_dir.file_name().and_then(|n| n.to_str()),
            Some("ScreenX"),
            "default_recordings_dir must end with ScreenX, got {}",
            rec_dir.display()
        );

        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        audio.set_muted(true); // Keep speakers silent while tapping pre-mute 48 kHz PCM to recorder.

        // === Case 1: Real production ScreenRecorder::start() into Videos\ScreenX ===
        // Starts with 1179x2556 portrait YuvVideoFrame (Deg0), rotates mid-recording to Deg270,
        // and switches to 2556x1179 landscape YuvVideoFrame while feeding 48 kHz stereo PCM.
        frames.push_yuv_frame(
            make_synthetic_i420_frame(1179, 2556, 1),
            "H.264",
            "USB Dock Connector",
        );

        let recorder = ScreenRecorder::start(
            Arc::clone(&frames),
            Arc::clone(&audio),
            RecordMicMode::PhoneOnly,
            Rotation::Deg0,
            None,
        )
        .expect("ScreenRecorder::start must succeed");
        assert_eq!(resolve_recordings_dir(""), rec_dir);
        assert_eq!(
            resolve_recordings_dir(r"C:\CustomRecs"),
            PathBuf::from(r"C:\CustomRecs")
        );
        let encoder_used = recorder.encoder_name().to_string();
        let mut guard1 = CleanupFile(Some(recorder.output_path().to_path_buf()));

        let mut phase = 0u64;
        let run_start = Instant::now();
        let mut seq = 2u64;
        let mut rotated = false;
        while run_start.elapsed() < Duration::from_millis(1300) {
            if !rotated && run_start.elapsed() >= Duration::from_millis(600) {
                recorder.set_rotation(Rotation::Deg270);
                rotated = true;
            }
            if seq.is_multiple_of(2) {
                let (w, h) = if rotated {
                    (2556, 1179)
                } else {
                    (1179, 2556)
                };
                frames.push_yuv_frame(
                    make_synthetic_i420_frame(w, h, seq),
                    "H.264",
                    "USB Dock Connector",
                );
            }
            let pcm = make_stereo_sine_pcm(&mut phase, 1024);
            audio.push_pcm_i16_stereo_at_rate(&pcm, 48_000);
            seq += 1;
            std::thread::sleep(Duration::from_millis(20));
        }

        let (saved_path, dur) = recorder
            .stop_and_save()
            .expect("stop_and_save must produce valid portrait MP4");
        guard1.0 = Some(saved_path.clone());
        assert_eq!(
            saved_path.parent(),
            Some(rec_dir.as_path()),
            "saved MP4 must be inside Videos\\ScreenX"
        );
        let size1 = std::fs::metadata(&saved_path).unwrap().len();
        println!(
            "Case 1 (Portrait 1180x2556 + Deg270/landscape transition): path={} size={} bytes dur={:.2}s encoder={}",
            saved_path.display(),
            size1,
            dur.as_secs_f32(),
            encoder_used
        );
        assert_mp4_has_h264_and_aac(&saved_path, 1180, 2556, &ffmpeg_exe);
        drop(guard1);

        // === Case 2: Initial Deg270 rotated (2556x1180 landscape) + forced libx264 fallback ===
        frames.push_yuv_frame(
            make_synthetic_i420_frame(1179, 2556, 100),
            "H.264",
            "USB Dock Connector",
        );
        let temp_landscape = std::env::temp_dir().join(format!(
            "screenx_test_landscape_x264_{}.mp4",
            std::process::id()
        ));
        let mut guard2 = CleanupFile(Some(temp_landscape.clone()));

        let rec_x264 = ScreenRecorder::start_with_options(
            Arc::clone(&frames),
            Arc::clone(&audio),
            RecordMicMode::PhoneOnly,
            Rotation::Deg270,
            temp_landscape,
            RecordQualityPreset::High,
            RecordEncoderMode::Cpu,
            Some(ResolvedEncoder::Cpu),
        )
        .expect("libx264 fallback recorder start must succeed");
        assert_eq!(rec_x264.encoder_name(), "libx264");

        let run_start2 = Instant::now();
        let mut seq2 = 101u64;
        while run_start2.elapsed() < Duration::from_millis(800) {
            if seq2.is_multiple_of(2) {
                frames.push_yuv_frame(
                    make_synthetic_i420_frame(1179, 2556, seq2),
                    "H.264",
                    "USB Dock Connector",
                );
            }
            let pcm = make_stereo_sine_pcm(&mut phase, 1024);
            audio.push_pcm_i16_stereo_at_rate(&pcm, 48_000);
            seq2 += 1;
            std::thread::sleep(Duration::from_millis(20));
        }

        let (saved_x264, dur2) = rec_x264
            .stop_and_save()
            .expect("stop_and_save must produce valid libx264 landscape MP4");
        guard2.0 = Some(saved_x264.clone());
        let size2 = std::fs::metadata(&saved_x264).unwrap().len();
        println!(
            "Case 2 (Deg270 Landscape 2556x1180, libx264): path={} size={} bytes dur={:.2}s",
            saved_x264.display(),
            size2,
            dur2.as_secs_f32()
        );
        assert_mp4_has_h264_and_aac(&saved_x264, 2556, 1180, &ffmpeg_exe);
        drop(guard2);
    }

    #[test]
    fn test_verify_mp4_rejects_missing_tiny_or_corrupt_files() {
        let missing = std::env::temp_dir().join("screenx_definitely_missing_file.mp4");
        let _ = std::fs::remove_file(&missing);
        assert!(verify_mp4_file(&missing).is_err());

        let tiny = std::env::temp_dir().join(format!("screenx_tiny_{}.mp4", std::process::id()));
        let _guard_tiny = CleanupFile(Some(tiny.clone()));
        std::fs::write(&tiny, vec![0u8; 512]).unwrap();
        assert!(verify_mp4_file(&tiny).is_err());

        let corrupt =
            std::env::temp_dir().join(format!("screenx_corrupt_{}.mp4", std::process::id()));
        let _guard_corrupt = CleanupFile(Some(corrupt.clone()));
        std::fs::write(&corrupt, vec![0xAAu8; 4096]).unwrap();
        assert!(verify_mp4_file(&corrupt).is_err());
    }

    #[test]
    fn test_recorder_surfaces_ffmpeg_stderr_on_unwritable_output_path() {
        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        audio.set_muted(true);
        frames.push_yuv_frame(
            make_synthetic_i420_frame(320, 240, 1),
            "H.264",
            "USB Dock Connector",
        );

        // Passing an existing directory as the output `.mp4` path forces FFmpeg to fail opening the muxer.
        let bad_dir =
            std::env::temp_dir().join(format!("screenx_bad_out_dir_{}", std::process::id()));
        std::fs::create_dir_all(&bad_dir).unwrap();

        let err = match ScreenRecorder::start_with_options(
            Arc::clone(&frames),
            Arc::clone(&audio),
            RecordMicMode::PhoneOnly,
            Rotation::Deg0,
            bad_dir.clone(),
            RecordQualityPreset::High,
            RecordEncoderMode::Cpu,
            Some(ResolvedEncoder::Cpu),
        ) {
            Ok(rec) => rec
                .stop_and_save()
                .expect_err("recording to a directory path must return an error"),
            Err(e) => e,
        };
        let _ = std::fs::remove_dir_all(&bad_dir);
        let msg = format!("{err:#}");
        println!("Captured FFmpeg failure diagnostic: {msg}");
        assert!(
            msg.contains("FFmpeg"),
            "error must include FFmpeg diagnostics, got: {msg}"
        );
    }

    #[test]
    fn test_zero_copy_i444_recording_to_custom_folder_skips_rgba() {
        let ffmpeg_exe = resolve_ffmpeg_exe().expect("ffmpeg.exe must be available");
        let custom_dir = std::env::temp_dir().join(format!(
            "screenx_custom_rec_dir_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&custom_dir);

        let make_i444 = |seq: u64| -> YuvVideoFrame {
            let w = 1179usize;
            let h = 2556usize;
            let plane_len = w * h;
            let mut data = vec![0u8; plane_len * 3];
            data[..plane_len].fill(64u8.wrapping_add((seq * 9) as u8));
            data[plane_len..plane_len * 2].fill(110u8);
            data[plane_len * 2..].fill(150u8);
            YuvVideoFrame::from_packed(w, h, YuvChromaLayout::I444, true, data, seq, None)
        };

        let frames = FrameStore::new();
        let audio = Arc::new(AudioPlayer::new());
        audio.set_muted(true);
        frames.push_yuv_frame(make_i444(1), "H.264", "USB Dock Connector");
        assert!(
            !frames.has_cached_rgba(),
            "push_yuv_frame must not perform CPU RGBA conversion when idle"
        );

        let recorder = ScreenRecorder::start(
            Arc::clone(&frames),
            Arc::clone(&audio),
            RecordMicMode::PhoneOnly,
            Rotation::Deg0,
            Some(&custom_dir),
        )
        .expect("custom-dir I444 ScreenRecorder::start must succeed");

        let mut phase = 0u64;
        let run_start = Instant::now();
        let mut seq = 2u64;
        while run_start.elapsed() < Duration::from_millis(1000) {
            if seq.is_multiple_of(2) {
                frames.push_yuv_frame(make_i444(seq), "H.264", "USB Dock Connector");
            }
            let pcm = make_stereo_sine_pcm(&mut phase, 1024);
            audio.push_pcm_i16_stereo_at_rate(&pcm, 48_000);
            seq += 1;
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            !frames.has_cached_rgba(),
            "zero-copy YUV recording must NEVER trigger CPU YUV->RGBA conversion on decoder thread"
        );

        let (saved_path, dur) = recorder
            .stop_and_save()
            .expect("custom-dir I444 stop_and_save must succeed");
        assert_eq!(
            saved_path.parent(),
            Some(custom_dir.as_path()),
            "saved MP4 must be inside custom_dir"
        );
        println!(
            "Custom-dir Native I444 (1179x2556 -> 1180x2556): path={} dur={:.2}s zero_rgba=true",
            saved_path.display(),
            dur.as_secs_f32()
        );
        assert_mp4_has_h264_and_aac(&saved_path, 1180, 2556, &ffmpeg_exe);
        // Verify smooth audio continuity: continuous 21.33 ms USB-style sine feed must have 0 mid-audio silence holes!
        let pcm_out = Command::new(&ffmpeg_exe)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                &saved_path.to_string_lossy(),
                "-vn",
                "-f",
                "s16le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "pipe:1",
            ])
            .output()
            .expect("ffmpeg decode audio for continuity check");
        assert!(pcm_out.status.success());
        let samples: Vec<i16> = pcm_out
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c))
            .collect();
        // Skip first 160 ms (preroll + AAC priming) and last 60 ms (EOF drain); check 10 ms blocks (960 stereo samples).
        let start_blk = 16usize;
        let total_blks = samples.len() / 960;
        let end_blk = total_blks.saturating_sub(6);
        assert!(end_blk > start_blk + 20, "expected >= 200 ms active audio blocks, got {total_blks}");
        let mut silence_holes = 0usize;
        for b in start_blk..end_blk {
            let peak = samples[b * 960..(b + 1) * 960]
                .iter()
                .map(|&s| (s as i32).abs())
                .max()
                .unwrap_or(0);
            if peak < 200 {
                silence_holes += 1;
            }
        }
        assert_eq!(
            silence_holes, 0,
            "recorded audio must have 0 mid-stream silence dropouts, got {silence_holes} x 10ms blocks"
        );
        let _ = std::fs::remove_dir_all(&custom_dir);
    }

    #[test]
    fn test_encoder_quality_preset_args() {
        for enc in [
            ResolvedEncoder::Nvenc,
            ResolvedEncoder::Qsv,
            ResolvedEncoder::Amf,
            ResolvedEncoder::Cpu,
        ] {
            for q in RecordQualityPreset::ALL {
                let args = encoder_video_args(enc, q);
                assert!(args.contains(&"-c:v"));
                assert!(args.contains(&enc.ffmpeg_name()));
                assert!(args.contains(&"yuv420p"));
            }
        }
        assert!(encoder_video_args(ResolvedEncoder::Nvenc, RecordQualityPreset::Ultra).contains(&"15"));
        assert!(encoder_video_args(ResolvedEncoder::Cpu, RecordQualityPreset::Balanced).contains(&"25"));
    }

    #[test]
    fn test_replay_buffer_zero_memory_when_off_and_keyframe_anchor() {
        let rb = ReplayBuffer::new();
        assert!(!rb.is_enabled());

        // Pushing while disabled must be a 0-allocation no-op
        rb.push_video_au(&[0, 0, 0, 1, 0x65, 1, 2], true, false, &[0, 0, 0, 1, 0x67]);
        rb.push_audio_pcm_48k(&[100, -100, 200, -200]);
        assert!(rb.snapshot().is_err());

        // Arm for 15s and push 20s of synthetic GOPs (1 keyframe every 2s)
        rb.set_duration_secs(15);
        rb.set_enabled(true);
        let base = Instant::now() - Duration::from_secs(20);
        for sec in 0..20u64 {
            let ts = base + Duration::from_secs(sec);
            let is_kf = sec % 2 == 0;
            rb.push_video_au_at(
                &[0, 0, 0, 1, if is_kf { 0x65 } else { 0x41 }, sec as u8],
                is_kf,
                false,
                &[0, 0, 0, 1, 0x67, 0x42],
                ts,
            );
        }

        let snap = rb.snapshot().expect("replay snapshot must succeed");
        assert_eq!(snap.param_sets, vec![0, 0, 0, 1, 0x67, 0x42]);
        // First packet in snapshot MUST be an IDR keyframe (0x65)
        assert_eq!(snap.video_chunks[0][4], 0x65);
        assert!(snap.video_chunks.len() >= 15);

        // Disabling immediately reclaims all buffered memory
        rb.set_enabled(false);
        assert_eq!(rb.buffered_secs(), 0.0);
        assert!(rb.snapshot().is_err());
    }

    #[test]
    fn test_mic_noise_gate_and_mixer_mute_and_hold() {
        let mut gate = MicNoiseGate::default();
        // Gate Off (0.0) always passes even quiet hum cleanly
        let hum = vec![60i16; 960]; // peak ~0.0018 (-54.7 dBFS)
        assert_eq!(gate.process_chunk(&hum, 0.0, 10), 1.0);

        // Reset gate; slider 0.10 maps to -44 dB peak (~0.0063 -> amp ~207)
        let mut gate = MicNoiseGate::default();
        assert_eq!(gate.process_chunk(&hum, 0.10, 10), 0.0);

        // Normal speech peak (amp 1800 -> ~-25 dBFS) opens gate immediately even at mid slider!
        let voice = vec![1800i16; 960];
        assert_eq!(gate.process_chunk(&voice, 0.10, 10), 1.0);

        // Brief pause (and even an empty callback tick) inside 220ms hold keeps gate open
        assert_eq!(gate.process_chunk(&[], 0.10, 10), 1.0);
        for _ in 0..10 {
            assert_eq!(gate.process_chunk(&hum, 0.10, 10), 1.0);
        }
        // After hold expires, gate smoothly closes back to 0.0
        for _ in 0..30 {
            gate.process_chunk(&hum, 0.10, 10);
        }
        assert_eq!(gate.process_chunk(&hum, 0.10, 10), 0.0);

        // Mixer independent mute checks: phone muted + loud mic -> only mic audible
        let mixer = AudioMixerParams::default();
        mixer.update(1.0, true, 0.5, false, 0.0);
        let mut phone_ring: VecDeque<i16> = vec![10_000i16; 960].into();
        let mic_ring = Arc::new(Mutex::new(VecDeque::from(vec![4_000i16; 960])));
        let mut out = [0u8; 960 * 2];
        mix_phone_and_mic_chunk(
            &mut phone_ring,
            true,
            Some(&mic_ring),
            &mixer,
            &mut gate,
            &mut out,
            960,
            10,
            5760,
        );
        let first = i16::from_le_bytes([out[0], out[1]]);
        assert_eq!(first, 2_000);

        // High mic boost (up to 600% = +15.6 dB) with soft-knee limiter avoids harsh digital clipping
        mixer.update(0.0, true, 6.0, false, 0.0);
        assert!((mixer.mic_gain() - 6.0).abs() < 0.01);
        assert_eq!(soft_limit_i16(12_000.0), 12_000);
        let limited_hi = soft_limit_i16(60_000.0);
        assert!(limited_hi > 30_000 && limited_hi < 32_767);
        assert_eq!(soft_limit_i16(-60_000.0), -limited_hi);

        // Partial mic buffer (< full chunk) must NOT be popped with trailing zeros (prevents 50 Hz chopper)
        mixer.update(0.0, true, 1.0, false, 0.0);
        let partial_mic = Arc::new(Mutex::new(VecDeque::from(vec![3_000i16; 960])));
        let mut phone_empty = VecDeque::new();
        let mut out20 = [0u8; 1920 * 2];
        mix_phone_and_mic_chunk(
            &mut phone_empty,
            false,
            Some(&partial_mic),
            &mixer,
            &mut gate,
            &mut out20,
            1920,
            20,
            10_560,
        );
        assert_eq!(
            partial_mic.lock().len(),
            960,
            "partial 10 ms mic samples must remain queued until a full 20 ms chunk is ready"
        );

        // Smooth PCM trim keeps stereo alignment and blends cleanly across the cut boundary (index 3000)
        let mut ring = VecDeque::from([vec![10_000i16; 3000], vec![-10_000i16; 1000]].concat());
        trim_pcm_ring_smooth(&mut ring, 3000, 1000);
        assert_eq!(ring.len(), 1000);
        assert!(
            ring[0] > 0 && ring[0] < 10_000 && ring[126] < 0,
            "trim boundary must crossfade smoothly from +10000 to -10000 (got {} -> {})",
            ring[0],
            ring[126]
        );
    }

    #[test]
    fn test_latest_frame_ring_overwrites_stale_frames() {
        let ring = LatestFrameRing::new(2);
        ring.push_overwrite(1u32);
        ring.push_overwrite(2u32);
        ring.push_overwrite(3u32);
        ring.push_overwrite(4u32);
        assert_eq!(ring.pop_oldest(), Some(3));
        assert_eq!(ring.pop_oldest(), Some(4));
        assert_eq!(ring.pop_oldest(), None);
        ring.push_overwrite(10);
        ring.push_overwrite(11);
        assert_eq!(ring.drain_to_latest(), Some(11));
        assert_eq!(ring.pop_oldest(), None);
    }

    #[test]
    fn test_tiled_scaled_deg90_and_deg270_blit_matches_reference() {
        let (src_w, src_h) = (97usize, 131usize);
        let (dst_w, dst_h) = (64usize, 48usize);
        let src_buf: Vec<u8> = (0..src_w * src_h)
            .map(|i| ((i * 37 + 11) & 0xFF) as u8)
            .collect();
        let view = YuvPlaneView {
            ptr: src_buf.as_ptr(),
            stride: src_w as isize,
            row_bytes: src_w,
            rows: src_h,
            _marker: std::marker::PhantomData,
        };
        for rot in [Rotation::Deg90, Rotation::Deg270] {
            let mut got = vec![0u8; dst_w * dst_h];
            blit_u8_plane(view, src_w, src_h, rot, &mut got, dst_w, 0, 0, dst_w, dst_h);
            for by in 0..dst_h {
                for bx in 0..dst_w {
                    let dy = ((by * src_w) / dst_h).min(src_w - 1);
                    let dx = ((bx * src_h) / dst_w).min(src_h - 1);
                    let (sx, sy) = match rot {
                        Rotation::Deg90 => (dy, src_h - 1 - dx),
                        Rotation::Deg270 => (src_w - 1 - dy, dx),
                        _ => unreachable!(),
                    };
                    assert_eq!(got[by * dst_w + bx], src_buf[sy * src_w + sx]);
                }
            }
        }
    }
}
