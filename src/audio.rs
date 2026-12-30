use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cpal::{BufferSize, SampleFormat};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use tracing::{info, warn};

struct PlaybackRing {
    samples: VecDeque<f32>,
    primed: bool,
    last_l: f32,
    last_r: f32,
    recent_pkt_samples: usize,
}

impl PlaybackRing {
    fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            primed: false,
            last_l: 0.0,
            last_r: 0.0,
            recent_pkt_samples: 0,
        }
    }

    #[inline]
    fn pop_stereo(&mut self, preroll_samples: usize) -> (f32, f32) {
        if !self.primed {
            if self.samples.len() >= preroll_samples {
                self.primed = true;
            } else {
                // Smooth exponential decay to zero prevents pops on stream start/pause
                self.last_l *= 0.82;
                self.last_r *= 0.82;
                return (self.last_l, self.last_r);
            }
        }

        if self.samples.len() >= 2 {
            let l = self.samples.pop_front().unwrap_or(0.0);
            let r = self.samples.pop_front().unwrap_or(l);
            self.last_l = l;
            self.last_r = r;
            (l, r)
        } else {
            self.primed = false;
            self.last_l *= 0.82;
            self.last_r *= 0.82;
            (self.last_l, self.last_r)
        }
    }
}

/// Low-latency, glitch-free Windows WASAPI audio output player + isolated iPhone-only audio hub.
/// - Uses WASAPI's native shared-mode double-buffered engine period (`BufferSize::Default`, ~10 ms period)
///   across F32/I16/U16 formats so Realtek speakers, USB DACs, and headsets never suffer single-period
///   WASAPI buffer-underrun distortion.
/// - Uses a 32 ms pre-roll (ensuring a >= 18 ms pre-packet floor so 10 ms WASAPI callbacks never underrun
///   between 21.33 ms discrete USB LPCM `EAT!` packets) and a packet-safe post-push ceiling
///   (`recent_pkt + 36 ms` -> crossfading cleanly to `recent_pkt + 18 ms`, keeping average latency ~28 ms
///   with zero underruns and zero periodic chopping).
/// - Taps pure pre-mute 48 kHz stereo iPhone PCM directly to Virtual Audio (OBS/Discord) and Recorder.
pub struct AudioPlayer {
    ring: Arc<Mutex<PlaybackRing>>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    vcam_tap: Mutex<Option<Sender<Vec<i16>>>>,
    recorder_tap: Mutex<Option<Sender<Vec<i16>>>>,
    streamer_tap: Mutex<Option<Sender<Vec<i16>>>>,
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
    ring: &Arc<Mutex<PlaybackRing>>,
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
    // 32 ms pre-roll guarantees a >= 10 ms WASAPI callback + jitter floor between discrete 21.33 ms
    // USB LPCM `EAT!` packets so phase-beats at t=20ms vs t=21.33ms never underrun!
    let preroll_samples = (((sample_rate as usize * 2) * 32) / 1000) & !1;

    // Always use BufferSize::Default in WASAPI shared mode: BufferSize::Fixed(10ms) sets the total
    // endpoint buffer equal to a single 10ms period with zero double-buffer margin, causing underrun distortion.
    let mut stream_cfg: cpal::StreamConfig = supported.into();
    stream_cfg.buffer_size = BufferSize::Default;

    let ring_clone = Arc::clone(ring);
    let muted_clone = Arc::clone(muted);
    let vol_clone = Arc::clone(volume_bits);

    let stream = match sample_format {
        SampleFormat::I16 => device.build_output_stream(
            stream_cfg,
            move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                let mut rb = ring_clone.lock();
                for frame in data.chunks_mut(channels) {
                    let (l, r) = rb.pop_stereo(preroll_samples);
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
            },
            |err| warn!("Audio output stream error: {err}"),
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            stream_cfg,
            move |data: &mut [u16], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                let mut rb = ring_clone.lock();
                for frame in data.chunks_mut(channels) {
                    let (l, r) = rb.pop_stereo(preroll_samples);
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
            },
            |err| warn!("Audio output stream error: {err}"),
            None,
        ),
        _ => device.build_output_stream(
            stream_cfg,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                let mut rb = ring_clone.lock();
                for frame in data.chunks_mut(channels) {
                    let (l, r) = rb.pop_stereo(preroll_samples);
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
        "WASAPI audio output active: '{actual_name}' ({sample_rate} Hz, {channels} ch, fmt={sample_format:?}, buf=Default)"
    );
    Ok((stream, sample_rate, actual_name))
}

impl AudioPlayer {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::new_with_device("")
    }

    pub fn new_with_device(desired_name: &str) -> Self {
        let ring = Arc::new(Mutex::new(PlaybackRing::new(8_192)));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(0.90f32.to_bits()));

        match open_wasapi_output_stream(desired_name, &ring, &muted, &volume_bits) {
            Ok((stream, sample_rate, actual_name)) => Self {
                ring,
                muted,
                volume_bits,
                vcam_tap: Mutex::new(None),
                recorder_tap: Mutex::new(None),
                streamer_tap: Mutex::new(None),
                replay_buffer: Mutex::new(None),
                stream: Mutex::new(Some(stream)),
                sample_rate: AtomicU32::new(sample_rate),
                active_device_name: Mutex::new(actual_name),
            },
            Err(e) => {
                warn!("{e}; audio playback disabled");
                Self {
                    ring,
                    muted,
                    volume_bits,
                    vcam_tap: Mutex::new(None),
                    recorder_tap: Mutex::new(None),
                    streamer_tap: Mutex::new(None),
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

    pub fn set_streamer_tap(&self, tap: Option<Sender<Vec<i16>>>) {
        *self.streamer_tap.lock() = tap;
    }

    /// Push interleaved stereo i16 PCM samples at `src_rate` Hz.
    /// Strictly enforces even L/R stereo sample pairs so channels never swap.
    pub fn push_pcm_i16_stereo_at_rate(&self, raw_samples: &[i16], src_rate: u32) {
        let pair_len = raw_samples.len() & !1;
        if pair_len < 2 {
            return;
        }
        let samples = &raw_samples[..pair_len];

        // 1. Tap pure pre-mute 48 kHz stereo iPhone audio to Virtual Camera, Recorder, Streamer & Instant Replay
        let vcam_tx = self.vcam_tap.lock().clone();
        let rec_tx = self.recorder_tap.lock().clone();
        let stream_tx = self.streamer_tap.lock().clone();
        let replay_buf = self
            .replay_buffer
            .lock()
            .as_ref()
            .filter(|r| r.is_enabled())
            .cloned();
        if vcam_tx.is_some() || rec_tx.is_some() || stream_tx.is_some() || replay_buf.is_some() {
            let pcm_48k = if src_rate == 48_000 {
                samples.to_vec()
            } else {
                resample_stereo_i16(samples, src_rate, 48_000)
            };
            if let Some(rb) = replay_buf {
                rb.push_audio_pcm_48k(&pcm_48k);
            }
            if let Some(stx) = stream_tx {
                let _ = stx.try_send(pcm_48k.clone());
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

        // 2. Enqueue into glitch-free low-latency WASAPI playback ring
        self.enqueue_wasapi(samples, src_rate);
    }

    fn enqueue_wasapi(&self, samples: &[i16], src_rate: u32) {
        let out_rate = self.sample_rate.load(Ordering::Relaxed).max(8_000);
        let ms_samples = |ms: usize| -> usize { (((out_rate as usize * 2) * ms) / 1000) & !1 };

        // Resample BEFORE taking `self.ring.lock()` so the real-time WASAPI callback is never stalled.
        let owned_resampled;
        let to_push: &[i16] = if src_rate == out_rate {
            samples
        } else {
            owned_resampled = resample_stereo_i16(samples, src_rate, out_rate);
            &owned_resampled
        };
        let pushed_len = to_push.len();

        let mut rb = self.ring.lock();
        for &s in to_push {
            rb.samples.push_back(s as f32 * (1.0 / 32768.0));
        }

        // Track incoming packet size (e.g. 1024 stereo frames = 21.33 ms on USB LPCM, 2048 = 42.67 ms).
        // Because trimming happens AFTER `push_back`, keeping `recent_pkt_samples + 10 ms` post-push
        // guarantees >= 10 ms remains in the ring right before the next packet arrives (zero underrun!).
        let clamped_pkt = pushed_len.clamp(ms_samples(8), ms_samples(48)) & !1;
        rb.recent_pkt_samples = if rb.recent_pkt_samples == 0 || clamped_pkt >= rb.recent_pkt_samples {
            clamped_pkt
        } else {
            ((rb.recent_pkt_samples * 31 + clamped_pkt) / 32) & !1
        };

        let target_samples = (rb.recent_pkt_samples + ms_samples(18)) & !1;
        let max_samples = (rb.recent_pkt_samples + ms_samples(36)) & !1;

        if rb.samples.len() > max_samples {
            let excess = rb.samples.len().saturating_sub(target_samples);
            let drop_even = excess & !1;
            let fade_frames = 64usize
                .min(drop_even / 2)
                .min(rb.samples.len().saturating_sub(drop_even) / 2);
            if drop_even >= 4 && fade_frames >= 4 {
                // Smooth 64-frame stereo overlap-blend using a fixed stack buffer (zero heap alloc under lock).
                let mut tail_fade = [0.0f32; 128];
                let tail_start = drop_even - fade_frames * 2;
                for (i, slot) in tail_fade[..(fade_frames * 2)].iter_mut().enumerate() {
                    *slot = rb.samples[tail_start + i];
                }
                rb.samples.drain(..drop_even);
                for f in 0..fade_frames {
                    let t = (f as f32 + 1.0) / (fade_frames as f32 + 1.0);
                    rb.samples[f * 2] = tail_fade[f * 2] * (1.0 - t) + rb.samples[f * 2] * t;
                    rb.samples[f * 2 + 1] =
                        tail_fade[f * 2 + 1] * (1.0 - t) + rb.samples[f * 2 + 1] * t;
                }
            } else if drop_even >= 2 && drop_even < rb.samples.len() {
                rb.samples.drain(..drop_even);
            }
        }
    }

    /// Clear buffered audio and reset pre-roll state on disconnect.
    pub fn flush(&self) {
        let mut rb = self.ring.lock();
        rb.samples.clear();
        rb.samples.shrink_to(8_192);
        rb.primed = false;
        rb.last_l = 0.0;
        rb.last_r = 0.0;
        rb.recent_pkt_samples = 0;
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

    #[test]
    fn test_usb_21ms_lpcm_packets_never_underrun_or_chop_steady_state() {
        let player = AudioPlayer {
            ring: Arc::new(Mutex::new(PlaybackRing::new(16_384))),
            muted: Arc::new(AtomicBool::new(false)),
            volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            vcam_tap: Mutex::new(None),
            recorder_tap: Mutex::new(None),
            streamer_tap: Mutex::new(None),
            replay_buffer: Mutex::new(None),
            stream: Mutex::new(None),
            sample_rate: AtomicU32::new(48_000),
            active_device_name: Mutex::new(String::new()),
        };
        let preroll_samples = (((48_000usize * 2) * 32) / 1000) & !1;
        // Exact iOS Dock Connector ASYN_EAT packet: 1024 stereo frames (21.333 ms @ 48 kHz)
        let usb_pkt = vec![8_000i16; 1024 * 2];

        // 1. Pre-roll waits for 2 discrete 21.33ms packets (42.6ms >= 32ms) so t=20ms WASAPI callback
        //    never starves right before Packet 2 arrives at t=21.33ms!
        player.enqueue_wasapi(&usb_pkt, 48_000);
        player.enqueue_wasapi(&usb_pkt, 48_000);
        {
            let mut rb = player.ring.lock();
            let (l, r) = rb.pop_stereo(preroll_samples);
            assert!(rb.primed, "two 21.3ms USB packets must prime cleanly");
            assert!(l > 0.2 && r > 0.2);
        }

        // 2. Simulate 10 seconds (1,000 x 10ms WASAPI callbacks vs 48kHz USB packets arriving every 1024 frames)
        //    Verify ZERO underruns (`rb.primed` stays true 100% of the time) and bounded < 58ms peak latency!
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
            // Drain one 10ms WASAPI callback (480 stereo frames)
            {
                let mut rb = player.ring.lock();
                for _ in 0..480 {
                    let _ = rb.pop_stereo(preroll_samples);
                    if !rb.primed {
                        underruns += 1;
                    }
                }
            }
            let queued_ms = (player.ring.lock().samples.len() as f32 / 2.0) / 48.0;
            assert!(
                queued_ms <= 58.0,
                "ring latency must stay tightly bounded (<58ms), got {queued_ms:.1}ms"
            );
        }
        assert_eq!(underruns, 0, "steady-state USB LPCM must have 0 underruns");

        // 3. Simulate a huge 150ms burst spike and verify instant smooth crossfade recovery without underrun
        for _ in 0..7 {
            player.enqueue_wasapi(&usb_pkt, 48_000);
        }
        let post_trim_ms = (player.ring.lock().samples.len() as f32 / 2.0) / 48.0;
        assert!(
            (38.0..=41.0).contains(&post_trim_ms),
            "burst trim must land at ~39.3ms (21.3ms pkt + 18ms floor), got {post_trim_ms:.1}ms"
        );
    }
}
