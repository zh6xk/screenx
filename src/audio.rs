use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::Mutex;
use tracing::{info, warn};

/// Native Windows WASAPI audio output player backed by `cpal`.
/// Accepts interleaved stereo f32 PCM samples (44.1 kHz / 48 kHz) from AirPlay or USB streams.
pub struct AudioPlayer {
    ring: Arc<Mutex<VecDeque<f32>>>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    _stream: Option<cpal::Stream>,
    pub sample_rate: u32,
}

// cpal::Stream on Windows (WASAPI) is held on the main/audio owner thread.
// We wrap it carefully or keep AudioPlayer in an Arc<Mutex<...>> on the audio thread.
unsafe impl Send for AudioPlayer {}
unsafe impl Sync for AudioPlayer {}

impl AudioPlayer {
    pub fn new() -> Self {
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(48_000 * 2)));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(0.85f32.to_bits()));

        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            warn!("No default audio output device found; audio playback disabled");
            return Self {
                ring,
                muted,
                volume_bits,
                _stream: None,
                sample_rate: 44_100,
            };
        };

        let config = match device.default_output_config() {
            Ok(cfg) => cfg,
            Err(e) => {
                warn!("Failed to query default audio output config: {e}");
                return Self {
                    ring,
                    muted,
                    volume_bits,
                    _stream: None,
                    sample_rate: 44_100,
                };
            }
        };

        let sample_rate = config.sample_rate();
        let channels = config.channels() as usize;
        let ring_clone = Arc::clone(&ring);
        let muted_clone = Arc::clone(&muted);
        let vol_clone = Arc::clone(&volume_bits);

        let stream_result = device.build_output_stream(
            config.into(),
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let is_muted = muted_clone.load(Ordering::Relaxed);
                let vol = f32::from_bits(vol_clone.load(Ordering::Relaxed));
                let mut buf = ring_clone.lock();
                for frame in data.chunks_mut(channels) {
                    let l = buf.pop_front().unwrap_or(0.0);
                    let r = buf.pop_front().unwrap_or(l);
                    if is_muted {
                        for s in frame.iter_mut() {
                            *s = 0.0;
                        }
                    } else {
                        if let Some(s0) = frame.get_mut(0) {
                            *s0 = l * vol;
                        }
                        if let Some(s1) = frame.get_mut(1) {
                            *s1 = r * vol;
                        }
                        for extra in frame.iter_mut().skip(2) {
                            *extra = 0.0;
                        }
                    }
                }
            },
            move |err| {
                warn!("Audio output stream error: {err}");
            },
            None,
        );

        let stream = match stream_result {
            Ok(s) => {
                if let Err(e) = s.play() {
                    warn!("Failed to start audio playback stream: {e}");
                    None
                } else {
                    info!("WASAPI audio output ready ({sample_rate} Hz, {channels} ch)");
                    Some(s)
                }
            }
            Err(e) => {
                warn!("Failed to build audio output stream: {e}");
                None
            }
        };

        Self {
            ring,
            muted,
            volume_bits,
            _stream: stream,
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

    /// Push interleaved stereo i16 PCM samples into the playback buffer.
    pub fn push_pcm_i16_stereo(&self, samples: &[i16]) {
        let mut buf = self.ring.lock();
        // Ultra-low latency cap (~55ms) so live game audio stays tightly synced with 60fps video
        let max_samples = (self.sample_rate as usize * 2) / 18;
        if buf.len() > max_samples {
            let drop_count = buf.len() - (max_samples * 2) / 3;
            buf.drain(..drop_count);
        }
        for &s in samples {
            buf.push_back(s as f32 / 32768.0);
        }
    }

    /// Clear buffered audio (e.g., on AirPlay FLUSH or disconnect).
    pub fn flush(&self) {
        self.ring.lock().clear();
    }
}
