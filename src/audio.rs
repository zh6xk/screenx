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
}

impl PlaybackRing {
    fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity),
            primed: false,
            last_l: 0.0,
            last_r: 0.0,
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
/// - Uses WASAPI's native engine buffer period (`BufferSize::Default`, ~10 ms) across F32/I16/U16
///   formats so USB DACs, headsets, and laptop speakers never suffer driver buffer-mismatch crackling.
/// - Uses a 20 ms pre-roll and 60 ms drift ceiling (smoothly crossfading to 28 ms only on burst spikes)
///   so 10 ms CoreDevice AAC-ELD packets play continuously with zero chopping and tight lip/gunshot sync.
/// - Taps pure pre-mute 48 kHz stereo iPhone PCM directly to Virtual Audio (OBS/Discord) and Recorder.
pub struct AudioPlayer {
    ring: Arc<Mutex<PlaybackRing>>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    vcam_tap: Mutex<Option<Sender<Vec<i16>>>>,
    recorder_tap: Mutex<Option<Sender<Vec<i16>>>>,
    _stream: Option<cpal::Stream>,
    pub sample_rate: u32,
}

unsafe impl Send for AudioPlayer {}
unsafe impl Sync for AudioPlayer {}

impl AudioPlayer {
    pub fn new() -> Self {
        let ring = Arc::new(Mutex::new(PlaybackRing::new(8_192)));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(0.90f32.to_bits()));

        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            warn!("No default audio output device found; audio playback disabled");
            return Self {
                ring,
                muted,
                volume_bits,
                vcam_tap: Mutex::new(None),
                recorder_tap: Mutex::new(None),
                _stream: None,
                sample_rate: 48_000,
            };
        };

        let supported = match device.default_output_config() {
            Ok(cfg) => cfg,
            Err(e) => {
                warn!("Failed to query default audio output config: {e}");
                return Self {
                    ring,
                    muted,
                    volume_bits,
                    vcam_tap: Mutex::new(None),
                    recorder_tap: Mutex::new(None),
                    _stream: None,
                    sample_rate: 48_000,
                };
            }
        };

        let sample_rate = supported.sample_rate();
        let channels = (supported.channels() as usize).max(1);
        let sample_format = supported.sample_format();
        // 20 ms pre-roll (2 x 10ms AAC-ELD packets) guarantees continuous WASAPI callback feed
        let preroll_samples = ((sample_rate as usize * 2) * 20) / 1000;

        let mut stream_cfg: cpal::StreamConfig = supported.into();
        stream_cfg.buffer_size = BufferSize::Default;

        let ring_clone = Arc::clone(&ring);
        let muted_clone = Arc::clone(&muted);
        let vol_clone = Arc::clone(&volume_bits);

        let stream_res = match sample_format {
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
        };

        let built_stream = match stream_res {
            Ok(s) => match s.play() {
                Ok(()) => {
                    info!(
                        "WASAPI audio output active ({sample_rate} Hz, {channels} ch, fmt={sample_format:?})"
                    );
                    Some(s)
                }
                Err(e) => {
                    warn!("Failed to start WASAPI audio stream: {e}");
                    None
                }
            },
            Err(e) => {
                warn!("Failed to build WASAPI audio output stream: {e}");
                None
            }
        };

        Self {
            ring,
            muted,
            volume_bits,
            vcam_tap: Mutex::new(None),
            recorder_tap: Mutex::new(None),
            _stream: built_stream,
            sample_rate,
        }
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

        // 1. Tap pure pre-mute 48 kHz stereo iPhone audio to Virtual Camera & Recorder
        let vcam_tx = self.vcam_tap.lock().clone();
        let rec_tx = self.recorder_tap.lock().clone();
        if vcam_tx.is_some() || rec_tx.is_some() {
            let pcm_48k = if src_rate == 48_000 {
                samples.to_vec()
            } else {
                resample_stereo_i16(samples, src_rate, 48_000)
            };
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
        let out_rate = self.sample_rate.max(8_000);
        // 60 ms ceiling -> smoothly crossfades back to 28 ms only on burst spikes (zero periodic chopping!)
        let max_samples = (((out_rate as usize * 2) * 60) / 1000) & !1;
        let target_samples = (((out_rate as usize * 2) * 28) / 1000) & !1;

        let mut rb = self.ring.lock();
        if src_rate == out_rate {
            for &s in samples {
                rb.samples.push_back(s as f32 * (1.0 / 32768.0));
            }
        } else {
            let resampled = resample_stereo_i16(samples, src_rate, out_rate);
            for s in resampled {
                rb.samples.push_back(s as f32 * (1.0 / 32768.0));
            }
        }

        if rb.samples.len() > max_samples {
            let excess = rb.samples.len().saturating_sub(target_samples);
            let drop_even = excess & !1;
            let fade_frames = 64usize.min(drop_even / 2).min((rb.samples.len() - drop_even) / 2);
            if drop_even >= 4 && fade_frames >= 4 {
                // Smooth 64-frame stereo overlap-blend between tail of dropped region and kept audio
                let mut tail_fade = Vec::with_capacity(fade_frames * 2);
                let tail_start = drop_even - fade_frames * 2;
                for i in 0..(fade_frames * 2) {
                    tail_fade.push(rb.samples[tail_start + i]);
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
