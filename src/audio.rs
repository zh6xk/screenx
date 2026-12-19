use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use tracing::{info, warn};

/// Fixed power-of-2 capacity for the lock-free SPSC WASAPI ring buffer:
/// 32,768 `f32` samples = 16,384 stereo frames (~341 ms @ 48 kHz, 128 KB fixed buffer).
const SPSC_CAP: usize = 32_768;
const SPSC_MASK: usize = SPSC_CAP - 1;

/// Strict Single-Producer / Single-Consumer lock-free audio ring buffer.
///
/// Ownership invariants (zero data races, zero mutexes & zero heap allocations on WASAPI thread):
/// - **Producer** exclusively writes `buf[w..w+n)` and advances `write_idx` (`Release`).
/// - **Consumer** (WASAPI callback) exclusively reads `buf[r..w)` and advances `read_idx` (`Release`).
/// - Overflow trimming & 64-frame crossfade run strictly on the **Consumer** side without mutating `buf`.
/// - `flush()` bumps `flush_gen` (`Release`); Consumer observes it (`Acquire`) and advances `read_idx = write_idx`.
struct SpscAudioRing {
    buf: Box<[UnsafeCell<f32>]>,
    write_idx: AtomicUsize,
    read_idx: AtomicUsize,
    flush_gen: AtomicU64,
    recent_pkt_samples: AtomicUsize,
}

// SAFETY: Strict SPSC protocol enforced via Acquire/Release ordering on `write_idx` and `read_idx`.
// Producer calls are serialized by `AudioPlayer::producer` mutex; only one live WASAPI stream consumes at a time.
unsafe impl Send for SpscAudioRing {}
unsafe impl Sync for SpscAudioRing {}

impl SpscAudioRing {
    fn new() -> Self {
        let mut v = Vec::with_capacity(SPSC_CAP);
        for _ in 0..SPSC_CAP {
            v.push(UnsafeCell::new(0.0f32));
        }
        Self {
            buf: v.into_boxed_slice(),
            write_idx: AtomicUsize::new(0),
            read_idx: AtomicUsize::new(0),
            flush_gen: AtomicU64::new(0),
            recent_pkt_samples: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    #[inline]
    fn available_samples(&self) -> usize {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Acquire);
        w.wrapping_sub(r) & !1
    }

    /// Producer-only write of interleaved stereo `f32` samples (`samples.len()` must be even).
    /// Returns the number of samples written (always even).
    fn push_stereo_f32(&self, samples: &[f32]) -> usize {
        let pair_len = samples.len() & !1;
        if pair_len < 2 {
            return 0;
        }
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = SPSC_CAP.saturating_sub(used) & !1;
        let to_write = pair_len.min(free);
        if to_write < 2 {
            return 0;
        }
        for (i, &val) in samples[..to_write].iter().enumerate() {
            let slot = w.wrapping_add(i) & SPSC_MASK;
            // SAFETY: `slot` lies strictly in `[w .. r + SPSC_CAP)`, exclusively owned by Producer.
            unsafe {
                *self.buf[slot].get() = val;
            }
        }
        self.write_idx
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Producer-only direct push of interleaved stereo `i16` samples (no resampling needed).
    fn push_stereo_i16_scaled(&self, samples: &[i16]) -> usize {
        let pair_len = samples.len() & !1;
        if pair_len < 2 {
            return 0;
        }
        let w = self.write_idx.load(Ordering::Relaxed);
        let r = self.read_idx.load(Ordering::Acquire);
        let used = w.wrapping_sub(r);
        let free = SPSC_CAP.saturating_sub(used) & !1;
        let to_write = pair_len.min(free);
        if to_write < 2 {
            return 0;
        }
        for (i, &s) in samples[..to_write].iter().enumerate() {
            let slot = w.wrapping_add(i) & SPSC_MASK;
            // SAFETY: `slot` lies strictly in `[w .. r + SPSC_CAP)`, exclusively owned by Producer.
            unsafe {
                *self.buf[slot].get() = s as f32 * (1.0 / 32768.0);
            }
        }
        self.write_idx
            .store(w.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Consumer-only unchecked read from an index guaranteed to be within `[read_idx .. write_idx)`.
    #[inline]
    unsafe fn read_at(&self, monotonic_idx: usize) -> f32 {
        unsafe { *self.buf[monotonic_idx & SPSC_MASK].get() }
    }
}

/// Real-time WASAPI consumer state (strictly owned by the single WASAPI callback thread).
/// Performs zero heap allocations and zero mutex acquisitions.
struct WasapiConsumerState {
    preroll_samples: usize,
    ms_18_samples: usize,
    ms_36_samples: usize,
    seen_flush_gen: u64,
    primed: bool,
    last_l: f32,
    last_r: f32,
    /// Fixed stack-sized overlap-blend buffer for up to 64 stereo frames (`64 * 2 = 128` floats).
    fade_tail: [f32; 128],
    fade_total_frames: usize,
    fade_idx: usize,
    /// Cached per-callback monotonic cursors so `read_idx` is published once per callback.
    local_r: usize,
    local_w: usize,
}

impl WasapiConsumerState {
    fn new(sample_rate: u32, initial_flush_gen: u64) -> Self {
        let rate = sample_rate.max(8_000) as usize;
        let ms_samples = |ms: usize| -> usize { ((rate * 2 * ms) / 1000) & !1 };
        Self {
            // 32 ms pre-roll guarantees a >= 10 ms WASAPI callback + jitter floor between discrete
            // 21.33 ms USB LPCM `EAT!` packets so phase-beats at t=20ms vs t=21.33ms never underrun.
            preroll_samples: ms_samples(32),
            ms_18_samples: ms_samples(18),
            ms_36_samples: ms_samples(36),
            seen_flush_gen: initial_flush_gen,
            primed: false,
            last_l: 0.0,
            last_r: 0.0,
            fade_tail: [0.0f32; 128],
            fade_total_frames: 0,
            fade_idx: 0,
            local_r: 0,
            local_w: 0,
        }
    }

    /// Snapshots producer `write_idx`, applies any pending atomic `flush()`, and runs
    /// consumer-side overflow trimming + 64-frame stack crossfade preparation before popping audio.
    #[inline]
    fn begin_callback(&mut self, ring: &SpscAudioRing) {
        let cur_flush = ring.flush_gen.load(Ordering::Acquire);
        let w = ring.write_idx.load(Ordering::Acquire);
        let mut r = ring.read_idx.load(Ordering::Relaxed);

        if cur_flush != self.seen_flush_gen {
            r = w;
            ring.read_idx.store(r, Ordering::Release);
            self.seen_flush_gen = cur_flush;
            self.primed = false;
            self.fade_total_frames = 0;
            self.fade_idx = 0;
            self.local_r = r;
            self.local_w = w;
            return;
        }

        let avail = w.wrapping_sub(r) & !1;
        let recent_pkt = ring.recent_pkt_samples.load(Ordering::Relaxed);
        if recent_pkt >= 2 {
            let target_samples = (recent_pkt + self.ms_18_samples) & !1;
            let max_samples = (recent_pkt + self.ms_36_samples) & !1;
            if avail > max_samples {
                let excess = avail.saturating_sub(target_samples);
                let drop_even = excess & !1;
                let kept = avail.saturating_sub(drop_even);
                let fade_frames = 64usize.min(drop_even / 2).min(kept / 2);
                if drop_even >= 4 && fade_frames >= 4 {
                    let tail_start = r.wrapping_add(drop_even - fade_frames * 2);
                    for i in 0..(fade_frames * 2) {
                        // SAFETY: `tail_start + i` is strictly inside `[r .. w)`.
                        self.fade_tail[i] = unsafe { ring.read_at(tail_start.wrapping_add(i)) };
                    }
                    self.fade_total_frames = fade_frames;
                    self.fade_idx = 0;
                } else {
                    self.fade_total_frames = 0;
                    self.fade_idx = 0;
                }
                if drop_even >= 2 && drop_even < avail {
                    r = r.wrapping_add(drop_even);
                    ring.read_idx.store(r, Ordering::Release);
                }
            }
        }

        self.local_r = r;
        self.local_w = w;
    }

    #[inline]
    fn pop_stereo(&mut self, ring: &SpscAudioRing) -> (f32, f32) {
        let avail = self.local_w.wrapping_sub(self.local_r);
        if !self.primed {
            if avail >= self.preroll_samples {
                self.primed = true;
            } else {
                // Smooth exponential decay to zero prevents pops on stream start/pause
                self.last_l *= 0.82;
                self.last_r *= 0.82;
                return (self.last_l, self.last_r);
            }
        }

        if avail >= 2 {
            // SAFETY: `local_r` and `local_r + 1` lie strictly inside `[r .. w)`.
            let mut l = unsafe { ring.read_at(self.local_r) };
            let mut r = unsafe { ring.read_at(self.local_r.wrapping_add(1)) };
            self.local_r = self.local_r.wrapping_add(2);

            if self.fade_idx < self.fade_total_frames {
                let f = self.fade_idx;
                let t = (f as f32 + 1.0) / (self.fade_total_frames as f32 + 1.0);
                l = self.fade_tail[f * 2] * (1.0 - t) + l * t;
                r = self.fade_tail[f * 2 + 1] * (1.0 - t) + r * t;
                self.fade_idx += 1;
                if self.fade_idx >= self.fade_total_frames {
                    self.fade_total_frames = 0;
                    self.fade_idx = 0;
                }
            }

            self.last_l = l;
            self.last_r = r;
            (l, r)
        } else {
            self.primed = false;
            self.fade_total_frames = 0;
            self.fade_idx = 0;
            self.last_l *= 0.82;
            self.last_r *= 0.82;
            (self.last_l, self.last_r)
        }
    }

    #[inline]
    fn end_callback(&self, ring: &SpscAudioRing) {
        ring.read_idx.store(self.local_r, Ordering::Release);
    }
}

/// Phase-continuous linear stereo resampler across packet boundaries.
/// Preserves exact fractional phase (`f64`) and the prior packet's final stereo frame
/// so 48 kHz -> 44.1 kHz (and arbitrary rate pairs) produce zero packet-boundary clicks or drift.
#[derive(Debug, Clone, Default)]
pub struct ContinuousStereoResampler {
    src_rate: u32,
    dst_rate: u32,
    /// Fractional frame position relative to the start of the NEXT input packet (`frame 0`).
    /// Lies in `[-1.0, 0.0)` when interpolating between the previous packet's last frame (`-1`)
    /// and the new packet's first frame (`0`).
    phase: f64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
}

impl ContinuousStereoResampler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.src_rate = 0;
        self.dst_rate = 0;
        self.phase = 0.0;
        self.prev_l = 0.0;
        self.prev_r = 0.0;
        self.has_prev = false;
    }

    fn ensure_rates(&mut self, src_rate: u32, dst_rate: u32) {
        if self.src_rate != src_rate || self.dst_rate != dst_rate {
            self.src_rate = src_rate;
            self.dst_rate = dst_rate;
            self.phase = 0.0;
            self.prev_l = 0.0;
            self.prev_r = 0.0;
            self.has_prev = false;
        }
    }

    /// Resamples interleaved stereo `i16` samples into normalized `f32` (`[-1.0, 1.0]`) inside `out`.
    pub fn resample_i16_into_f32(
        &mut self,
        input: &[i16],
        src_rate: u32,
        dst_rate: u32,
        out: &mut Vec<f32>,
    ) {
        out.clear();
        let pair_len = input.len() & !1;
        if pair_len < 2 || src_rate == 0 || dst_rate == 0 {
            return;
        }
        self.ensure_rates(src_rate, dst_rate);
        let in_frames = pair_len / 2;

        if src_rate == dst_rate {
            out.reserve(pair_len);
            for &s in &input[..pair_len] {
                out.push(s as f32 * (1.0 / 32768.0));
            }
            self.prev_l = input[(in_frames - 1) * 2] as f32;
            self.prev_r = input[(in_frames - 1) * 2 + 1] as f32;
            self.has_prev = true;
            self.phase = 0.0;
            return;
        }

        let step = src_rate as f64 / dst_rate as f64;
        if !self.has_prev {
            self.phase = 0.0;
        } else if self.phase < -1.0 {
            self.phase = -1.0;
        }

        let est_frames = ((in_frames as f64 / step).ceil() as usize).saturating_add(2);
        out.reserve(est_frames * 2);

        let last_idx = (in_frames - 1) as f64;
        while self.phase < last_idx {
            let (l, r) = if self.phase < 0.0 {
                let frac = (self.phase + 1.0).clamp(0.0, 1.0) as f32;
                let l = self.prev_l + (input[0] as f32 - self.prev_l) * frac;
                let r = self.prev_r + (input[1] as f32 - self.prev_r) * frac;
                (l, r)
            } else {
                let idx0 = (self.phase as usize).min(in_frames - 1);
                let idx1 = (idx0 + 1).min(in_frames - 1);
                let frac = (self.phase - idx0 as f64) as f32;
                let l0 = input[idx0 * 2] as f32;
                let r0 = input[idx0 * 2 + 1] as f32;
                let l1 = input[idx1 * 2] as f32;
                let r1 = input[idx1 * 2 + 1] as f32;
                (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
            };
            out.push(l * (1.0 / 32768.0));
            out.push(r * (1.0 / 32768.0));
            self.phase += step;
        }

        self.prev_l = input[(in_frames - 1) * 2] as f32;
        self.prev_r = input[(in_frames - 1) * 2 + 1] as f32;
        self.has_prev = true;
        self.phase -= in_frames as f64;
    }

    /// Resamples interleaved stereo `i16` samples into interleaved stereo `i16` while preserving phase.
    #[cfg(test)]
    pub fn resample_i16(&mut self, input: &[i16], src_rate: u32, dst_rate: u32) -> Vec<i16> {
        let mut scratch = Vec::new();
        self.resample_i16_into_f32(input, src_rate, dst_rate, &mut scratch);
        scratch
            .into_iter()
            .map(|s| (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }
}

struct ProducerState {
    resampler: ContinuousStereoResampler,
    scratch_f32: Vec<f32>,
    recent_pkt_samples: usize,
}

impl ProducerState {
    fn new() -> Self {
        Self {
            resampler: ContinuousStereoResampler::new(),
            scratch_f32: Vec::with_capacity(4_096),
            recent_pkt_samples: 0,
        }
    }
}

/// Low-latency, glitch-free Windows WASAPI audio output player + isolated iPhone-only audio hub.
/// - Uses a strict lock-free SPSC ring buffer (`SpscAudioRing`) so the real-time WASAPI callback
///   never acquires a mutex or allocates heap memory.
/// - Runs phase-continuous stereo resampling on the producer side (eliminating 44.1 kHz boundary clicks)
///   and overflow trim + 64-frame stack crossfade strictly on the consumer side.
/// - Taps pure pre-mute 48 kHz stereo iPhone PCM directly to Virtual Audio (OBS/Discord) and Recorder.
pub struct AudioPlayer {
    ring: Arc<SpscAudioRing>,
    producer: Mutex<ProducerState>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    vcam_tap: Mutex<Option<Sender<Vec<i16>>>>,
    recorder_tap: Mutex<Option<Sender<Vec<i16>>>>,
    replay_buffer: Mutex<Option<Arc<crate::recorder::ReplayBuffer>>>,
    stream: Mutex<Option<cpal::Stream>>,
    sample_rate: AtomicU32,
    active_device_name: Mutex<String>,
}

unsafe impl Send for AudioPlayer {}
unsafe impl Sync for AudioPlayer {}

fn output_device_name(d: &cpal::Device) -> String {
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| "Audio Output".to_string())
}

fn open_wasapi_output_stream(
    desired_name: &str,
    ring: &Arc<SpscAudioRing>,
    muted: &Arc<AtomicBool>,
    volume_bits: &Arc<AtomicU32>,
) -> Result<(cpal::Stream, u32, String), String> {
    let host = cpal::default_host();
    let trimmed = desired_name.trim();
    let device = if !trimmed.is_empty() {
        let found = host.output_devices().ok().and_then(|iter| {
            let list: Vec<cpal::Device> = iter.collect();
            list.iter()
                .position(|d| output_device_name(d) == trimmed)
                .or_else(|| {
                    let needle = trimmed.to_lowercase();
                    list.iter()
                        .position(|d| output_device_name(d).to_lowercase() == needle)
                })
                .and_then(|idx| list.into_iter().nth(idx))
        });
        match found {
            Some(d) => d,
            None => host
                .default_output_device()
                .ok_or_else(|| "No audio output device found".to_string())?,
        }
    } else {
        host.default_output_device()
            .ok_or_else(|| "No default audio output device found".to_string())?
    };

    let actual_name = output_device_name(&device);
    let supported = device
        .default_output_config()
        .map_err(|e| format!("Failed to query audio output config ({actual_name}): {e}"))?;

    let sample_rate = supported.sample_rate();
    let channels = (supported.channels() as usize).max(1);
    let sample_format = supported.sample_format();

    // Always use BufferSize::Default in WASAPI shared mode: BufferSize::Fixed(10ms) sets the total
    // endpoint buffer equal to a single 10ms period with zero double-buffer margin, causing underrun distortion.
    let mut stream_cfg: cpal::StreamConfig = supported.into();
    stream_cfg.buffer_size = BufferSize::Default;

    let ring_clone = Arc::clone(ring);
    let muted_clone = Arc::clone(muted);
    let vol_clone = Arc::clone(volume_bits);
    // Start seen_flush_gen one behind current generation so the fresh consumer flushes any stale
    // pre-open samples on its very first callback without Producer ever mutating `read_idx`.
    let initial_seen_gen = ring.flush_gen.load(Ordering::Acquire).wrapping_sub(1);
    let mut consumer = WasapiConsumerState::new(sample_rate, initial_seen_gen);

    let stream = match sample_format {
        SampleFormat::I16 => device.build_output_stream(
            stream_cfg,
            move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                consumer.begin_callback(&ring_clone);
                for frame in data.chunks_mut(channels) {
                    let (l, r) = consumer.pop_stereo(&ring_clone);
                    if is_muted {
                        frame.fill(0);
                    } else {
                        let sl = (l * vol * 32767.0).clamp(-32768.0, 32767.0) as i16;
                        let sr = (r * vol * 32767.0).clamp(-32768.0, 32767.0) as i16;
                        frame[0] = sl;
                        if channels >= 2 {
                            frame[1] = sr;
                        }
                        for extra in frame.iter_mut().skip(2) {
                            *extra = 0;
                        }
                    }
                }
                consumer.end_callback(&ring_clone);
            },
            |err| warn!("Audio output stream error: {err}"),
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            stream_cfg,
            move |data: &mut [u16], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                consumer.begin_callback(&ring_clone);
                for frame in data.chunks_mut(channels) {
                    let (l, r) = consumer.pop_stereo(&ring_clone);
                    if is_muted {
                        frame.fill(32768);
                    } else {
                        let sl = ((l * vol * 32767.0) + 32768.0).clamp(0.0, 65535.0) as u16;
                        let sr = ((r * vol * 32767.0) + 32768.0).clamp(0.0, 65535.0) as u16;
                        frame[0] = sl;
                        if channels >= 2 {
                            frame[1] = sr;
                        }
                        for extra in frame.iter_mut().skip(2) {
                            *extra = 32768;
                        }
                    }
                }
                consumer.end_callback(&ring_clone);
            },
            |err| warn!("Audio output stream error: {err}"),
            None,
        ),
        _ => device.build_output_stream(
            stream_cfg,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                consumer.begin_callback(&ring_clone);
                for frame in data.chunks_mut(channels) {
                    let (l, r) = consumer.pop_stereo(&ring_clone);
                    if is_muted {
                        frame.fill(0.0);
                    } else {
                        frame[0] = (l * vol).clamp(-1.0, 1.0);
                        if channels >= 2 {
                            frame[1] = (r * vol).clamp(-1.0, 1.0);
                        }
                        for extra in frame.iter_mut().skip(2) {
                            *extra = 0.0;
                        }
                    }
                }
                consumer.end_callback(&ring_clone);
            },
            |err| warn!("Audio output stream error: {err}"),
            None,
        ),
    }
    .map_err(|e| format!("Failed to build WASAPI stream ({actual_name}): {e}"))?;

    stream
        .play()
        .map_err(|e| format!("Failed to start WASAPI stream ({actual_name}): {e}"))?;

    info!(
        "WASAPI audio output active: '{actual_name}' ({sample_rate} Hz, {channels} ch, fmt={sample_format:?}, buf=Default, lock-free SPSC)"
    );
    Ok((stream, sample_rate, actual_name))
}

impl AudioPlayer {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::new_with_device("")
    }

    pub fn new_with_device(desired_name: &str) -> Self {
        let ring = Arc::new(SpscAudioRing::new());
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(0.90f32.to_bits()));

        match open_wasapi_output_stream(desired_name, &ring, &muted, &volume_bits) {
            Ok((stream, sample_rate, actual_name)) => Self {
                ring,
                producer: Mutex::new(ProducerState::new()),
                muted,
                volume_bits,
                vcam_tap: Mutex::new(None),
                recorder_tap: Mutex::new(None),
                replay_buffer: Mutex::new(None),
                stream: Mutex::new(Some(stream)),
                sample_rate: AtomicU32::new(sample_rate),
                active_device_name: Mutex::new(actual_name),
            },
            Err(e) => {
                warn!("{e}; audio playback disabled");
                Self {
                    ring,
                    producer: Mutex::new(ProducerState::new()),
                    muted,
                    volume_bits,
                    vcam_tap: Mutex::new(None),
                    recorder_tap: Mutex::new(None),
                    replay_buffer: Mutex::new(None),
                    stream: Mutex::new(None),
                    sample_rate: AtomicU32::new(48_000),
                    active_device_name: Mutex::new(String::new()),
                }
            }
        }
    }

    /// Enumerates currently available Windows WASAPI audio playback endpoints.
    pub fn list_output_devices() -> Vec<String> {
        let host = cpal::default_host();
        let mut out = Vec::new();
        if let Ok(devices) = host.output_devices() {
            for dev in devices {
                let name = output_device_name(&dev);
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Hot-swaps the active WASAPI audio playback endpoint live without interrupting USB mirroring.
    /// Pass `""` to bind to the Windows System Default output device.
    pub fn set_output_device(&self, desired_name: &str) -> Result<String, String> {
        // Drop old stream first so exclusive/shared endpoints cleanly release before re-opening
        *self.stream.lock() = None;
        self.flush();
        match open_wasapi_output_stream(desired_name, &self.ring, &self.muted, &self.volume_bits) {
            Ok((new_stream, new_rate, actual_name)) => {
                self.sample_rate.store(new_rate, Ordering::Relaxed);
                *self.active_device_name.lock() = actual_name.clone();
                *self.stream.lock() = Some(new_stream);
                Ok(actual_name)
            }
            Err(e) => {
                warn!("Failed switching audio output to '{desired_name}': {e}");
                Err(e)
            }
        }
    }

    #[allow(dead_code)]
    pub fn active_device_name(&self) -> String {
        self.active_device_name.lock().clone()
    }

    pub fn set_replay_buffer(&self, buf: Option<Arc<crate::recorder::ReplayBuffer>>) {
        *self.replay_buffer.lock() = buf;
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_vcam_tap(&self, tap: Option<Sender<Vec<i16>>>) {
        *self.vcam_tap.lock() = tap;
    }

    pub fn set_recorder_tap(&self, tap: Option<Sender<Vec<i16>>>) {
        *self.recorder_tap.lock() = tap;
    }

    /// Push interleaved stereo i16 PCM samples at `src_rate` Hz.
    /// Strictly enforces even L/R stereo sample pairs so channels never swap.
    pub fn push_pcm_i16_stereo_at_rate(&self, raw_samples: &[i16], src_rate: u32) {
        let pair_len = raw_samples.len() & !1;
        if pair_len < 2 {
            return;
        }
        let samples = &raw_samples[..pair_len];

        // 1. Tap pure pre-mute 48 kHz stereo iPhone audio to Virtual Camera, Recorder & Instant Replay
        let vcam_tx = self.vcam_tap.lock().clone();
        let rec_tx = self.recorder_tap.lock().clone();
        let replay_buf = self
            .replay_buffer
            .lock()
            .as_ref()
            .filter(|r| r.is_enabled())
            .cloned();
        if vcam_tx.is_some() || rec_tx.is_some() || replay_buf.is_some() {
            let pcm_48k = if src_rate == 48_000 {
                samples.to_vec()
            } else {
                resample_stereo_i16(samples, src_rate, 48_000)
            };
            if let Some(rb) = replay_buf {
                rb.push_audio_pcm_48k(&pcm_48k);
            }
            match (vcam_tx, rec_tx) {
                (Some(vtx), Some(rtx)) => {
                    let _ = vtx.try_send(pcm_48k.clone());
                    let _ = rtx.try_send(pcm_48k);
                }
                (Some(vtx), None) => {
                    let _ = vtx.try_send(pcm_48k);
                }
                (None, Some(rtx)) => {
                    let _ = rtx.try_send(pcm_48k);
                }
                (None, None) => {}
            }
        }

        // 2. Enqueue into strict lock-free SPSC WASAPI playback ring (zero contention with WASAPI thread)
        self.enqueue_wasapi(samples, src_rate);
    }

    fn enqueue_wasapi(&self, samples: &[i16], src_rate: u32) {
        let out_rate = self.sample_rate.load(Ordering::Relaxed).max(8_000);
        let ms_samples = |ms: usize| -> usize { (((out_rate as usize * 2) * ms) / 1000) & !1 };

        // `producer` mutex ONLY serializes producer calls & holds the continuous resampler scratch buffer;
        // the real-time WASAPI callback thread NEVER touches this mutex!
        let mut ps = self.producer.lock();
        let pushed_len = if src_rate == out_rate {
            ps.resampler.reset();
            self.ring.push_stereo_i16_scaled(samples)
        } else {
            let ProducerState {
                resampler,
                scratch_f32,
                ..
            } = &mut *ps;
            resampler.resample_i16_into_f32(samples, src_rate, out_rate, scratch_f32);
            self.ring.push_stereo_f32(scratch_f32)
        };

        if pushed_len >= 2 {
            // Publish smoothed incoming packet size (e.g. 1024 stereo frames = 21.33 ms on USB LPCM)
            // so the consumer can enforce the exact packet-safe trim ceiling (`recent_pkt + 36 ms`).
            let clamped_pkt = pushed_len.clamp(ms_samples(8), ms_samples(48)) & !1;
            ps.recent_pkt_samples =
                if ps.recent_pkt_samples == 0 || clamped_pkt >= ps.recent_pkt_samples {
                    clamped_pkt
                } else {
                    ((ps.recent_pkt_samples * 31 + clamped_pkt) / 32) & !1
                };
            self.ring
                .recent_pkt_samples
                .store(ps.recent_pkt_samples, Ordering::Relaxed);
        }
    }

    /// Signals the WASAPI consumer atomically to discard buffered audio & reset pre-roll state on disconnect.
    /// Strict SPSC: producer NEVER writes `read_idx`; consumer observes `flush_gen` and advances `read_idx = write_idx`.
    pub fn flush(&self) {
        let mut ps = self.producer.lock();
        ps.resampler.reset();
        ps.recent_pkt_samples = 0;
        self.ring.recent_pkt_samples.store(0, Ordering::Relaxed);
        self.ring.flush_gen.fetch_add(1, Ordering::Release);
    }
}

/// Fast linear stereo resampler between arbitrary PCM sample rates (always outputs even stereo pairs).
pub fn resample_stereo_i16(input: &[i16], src_rate: u32, dst_rate: u32) -> Vec<i16> {
    let pair_len = input.len() & !1;
    if pair_len < 4 || src_rate == dst_rate || src_rate == 0 || dst_rate == 0 {
        return input[..pair_len].to_vec();
    }
    let in_frames = pair_len / 2;
    let out_frames = ((in_frames as u64 * dst_rate as u64) / src_rate as u64).max(1) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    let step = src_rate as f32 / dst_rate as f32;

    for i in 0..out_frames {
        let pos = i as f32 * step;
        let idx0 = (pos as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = pos - idx0 as f32;

        let l0 = input[idx0 * 2] as f32;
        let r0 = input[idx0 * 2 + 1] as f32;
        let l1 = input[idx1 * 2] as f32;
        let r1 = input[idx1 * 2 + 1] as f32;

        let l = (l0 + (l1 - l0) * frac).clamp(-32768.0, 32767.0) as i16;
        let r = (r0 + (r1 - r0) * frac).clamp(-32768.0, 32767.0) as i16;
        out.push(l);
        out.push(r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_player(rate: u32) -> (AudioPlayer, WasapiConsumerState) {
        let ring = Arc::new(SpscAudioRing::new());
        let consumer = WasapiConsumerState::new(rate, 0);
        let player = AudioPlayer {
            ring,
            producer: Mutex::new(ProducerState::new()),
            muted: Arc::new(AtomicBool::new(false)),
            volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            vcam_tap: Mutex::new(None),
            recorder_tap: Mutex::new(None),
            replay_buffer: Mutex::new(None),
            stream: Mutex::new(None),
            sample_rate: AtomicU32::new(rate),
            active_device_name: Mutex::new(String::new()),
        };
        (player, consumer)
    }

    #[test]
    fn test_usb_21ms_lpcm_packets_never_underrun_or_chop_steady_state() {
        let (player, mut consumer) = make_test_player(48_000);
        // Exact iOS Dock Connector ASYN_EAT packet: 1024 stereo frames (21.333 ms @ 48 kHz)
        let usb_pkt = vec![8_000i16; 1024 * 2];

        // 1. Pre-roll waits for 2 discrete 21.33ms packets (42.6ms >= 32ms) so t=20ms WASAPI callback
        //    never starves right before Packet 2 arrives at t=21.33ms!
        player.enqueue_wasapi(&usb_pkt, 48_000);
        player.enqueue_wasapi(&usb_pkt, 48_000);
        consumer.begin_callback(&player.ring);
        let (l, r) = consumer.pop_stereo(&player.ring);
        consumer.end_callback(&player.ring);
        assert!(consumer.primed, "two 21.3ms USB packets must prime cleanly");
        assert!(l > 0.2 && r > 0.2);

        // 2. Simulate 10 seconds (1,000 x 10ms WASAPI callbacks vs 48kHz USB packets arriving every 1024 frames)
        //    Verify ZERO underruns (`consumer.primed` stays true 100% of the time) and bounded < 58ms peak latency!
        let mut sender_time_frames = 0usize; // Packet 1 @ t=0, Packet 2 @ t=0 pre-buffered, next @ t=1024
        let mut consumed_frames = 1usize;
        let mut underruns = 0usize;
        for step in 0..1_000 {
            consumed_frames += 480;
            // Feed USB 1024-frame packets whenever sender clock reaches real elapsed time (with ±3.3ms jitter)
            let jitter_frames = if step % 7 == 0 { 160 } else { 0 };
            while sender_time_frames + 1024 + jitter_frames <= consumed_frames {
                player.enqueue_wasapi(&usb_pkt, 48_000);
                sender_time_frames += 1024;
            }
            // Drain one 10ms WASAPI callback (480 stereo frames) using strict SPSC consumer path
            consumer.begin_callback(&player.ring);
            for _ in 0..480 {
                let _ = consumer.pop_stereo(&player.ring);
                if !consumer.primed {
                    underruns += 1;
                }
            }
            consumer.end_callback(&player.ring);

            let queued_ms = (player.ring.available_samples() as f32 / 2.0) / 48.0;
            assert!(
                queued_ms <= 58.0,
                "ring latency must stay tightly bounded (<58ms), got {queued_ms:.1}ms"
            );
        }
        assert_eq!(underruns, 0, "steady-state USB LPCM must have 0 underruns");

        // 3. Simulate a huge 150ms burst spike and verify consumer-side smooth 64-frame stack crossfade
        //    trims cleanly without heap allocations or underruns!
        for _ in 0..7 {
            player.enqueue_wasapi(&usb_pkt, 48_000);
        }
        consumer.begin_callback(&player.ring);
        assert_eq!(
            consumer.fade_total_frames, 64,
            "consumer-side burst trim must arm 64-frame overlap crossfade"
        );
        let post_trim_pre_pop_ms =
            ((consumer.local_w.wrapping_sub(consumer.local_r)) as f32 / 2.0) / 48.0;
        assert!(
            (38.0..=41.0).contains(&post_trim_pre_pop_ms),
            "burst trim must land at ~39.3ms (21.3ms pkt + 18ms floor), got {post_trim_pre_pop_ms:.1}ms"
        );
        for _ in 0..480 {
            let (sl, sr) = consumer.pop_stereo(&player.ring);
            assert!(consumer.primed);
            assert!(sl > 0.2 && sr > 0.2);
        }
        consumer.end_callback(&player.ring);
        assert_eq!(
            consumer.fade_total_frames, 0,
            "64-frame crossfade must complete within a single 10ms callback"
        );

        // 4. Verify atomic `flush()` generation discards queued samples on consumer side (strict SPSC)
        player.flush();
        consumer.begin_callback(&player.ring);
        assert_eq!(player.ring.available_samples(), 0);
        assert!(!consumer.primed);
        let (fl, fr) = consumer.pop_stereo(&player.ring);
        consumer.end_callback(&player.ring);
        assert!(fl.abs() < 0.25 && fr.abs() < 0.25);
    }

    #[test]
    fn test_continuous_resampler_48k_to_44k1_zero_phase_jump() {
        let src_rate = 48_000u32;
        let dst_rate = 44_100u32;
        let freq_hz = 440.0f64;
        let pkt_frames = 1024usize;
        let num_pkts = 20usize;
        let total_in_frames = pkt_frames * num_pkts;

        // Generate continuous 440 Hz stereo sine (L = sin, R = cos) at 48 kHz
        let mut all_in = Vec::with_capacity(total_in_frames * 2);
        for n in 0..total_in_frames {
            let t = n as f64 / src_rate as f64;
            let phase = 2.0 * std::f64::consts::PI * freq_hz * t;
            let l = (phase.sin() * 24_000.0).round() as i16;
            let r = (phase.cos() * 24_000.0).round() as i16;
            all_in.push(l);
            all_in.push(r);
        }

        let mut resampler = ContinuousStereoResampler::new();
        let mut streamed_out = Vec::new();
        let mut boundary_indices = Vec::new();
        for p in 0..num_pkts {
            let slice = &all_in[p * pkt_frames * 2..(p + 1) * pkt_frames * 2];
            let chunk = resampler.resample_i16(slice, src_rate, dst_rate);
            if p > 0 {
                boundary_indices.push(streamed_out.len() / 2);
            }
            streamed_out.extend_from_slice(&chunk);
        }

        let out_frames = streamed_out.len() / 2;
        let expected_frames = ((total_in_frames as f64) * (dst_rate as f64) / (src_rate as f64))
            .round() as usize;
        assert!(
            out_frames.abs_diff(expected_frames) <= 2,
            "continuous resampler drifted: got {out_frames} frames, expected ~{expected_frames}"
        );

        // Verify exact phase continuity against ground-truth 440 Hz @ 44.1 kHz at EVERY frame
        // including every packet boundary (zero 21.33 ms micro-clicks or phase resets!)
        let mut max_err = 0.0f64;
        for f in 0..out_frames {
            let t = f as f64 / dst_rate as f64;
            let phase = 2.0 * std::f64::consts::PI * freq_hz * t;
            let ref_l = phase.sin() * 24_000.0;
            let ref_r = phase.cos() * 24_000.0;
            let err_l = (streamed_out[f * 2] as f64 - ref_l).abs();
            let err_r = (streamed_out[f * 2 + 1] as f64 - ref_r).abs();
            max_err = max_err.max(err_l).max(err_r);
        }
        // Linear interpolation error of 440 Hz @ 48 kHz is bounded by ~0.04% (~10 counts out of 24000).
        // A phase-reset click would spike error to > 20,000 counts!
        assert!(
            max_err < 50.0,
            "continuous resampler had phase jump / error {max_err:.1} counts (expected < 50)"
        );

        // Also explicitly check max sample-to-sample delta right across packet boundaries
        let max_theoretical_step =
            24_000.0 * (2.0 * std::f64::consts::PI * freq_hz / dst_rate as f64) + 30.0;
        for &b in &boundary_indices {
            let dl = (streamed_out[b * 2] as f64 - streamed_out[(b - 1) * 2] as f64).abs();
            let dr = (streamed_out[b * 2 + 1] as f64 - streamed_out[(b - 1) * 2 + 1] as f64).abs();
            assert!(
                dl <= max_theoretical_step && dr <= max_theoretical_step,
                "click detected at packet boundary frame {b}: dl={dl:.1}, dr={dr:.1}, limit={max_theoretical_step:.1}"
            );
        }
    }
}
