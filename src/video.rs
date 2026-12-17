use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use tracing::{debug, info};

use crate::state::{FrameStore, Rotation, VideoFrame};

/// Maps an Apple `ProductType` (e.g. `"iPhone15,2"`, `"iPad13,4"`, `"iPad16,5"`) to its exact
/// physical native screen pixel resolution `(short_edge, long_edge)` (even-aligned).
pub fn native_resolution_for_product_type(product_type: &str) -> Option<(u32, u32)> {
    let pt = product_type.trim();
    if pt.is_empty() {
        return None;
    }
    let raw = match pt {
        // iPhone 16 Pro Max / 17 Pro Max
        "iPhone17,2" | "iPhone18,2" => Some((1320, 2868)),
        // iPhone 16 Pro / 17 Pro
        "iPhone17,1" | "iPhone18,1" => Some((1206, 2622)),
        // iPhone 14 Pro Max / 15 Plus / 15 Pro Max / 16 Plus
        "iPhone15,3" | "iPhone15,5" | "iPhone16,2" | "iPhone17,4" => Some((1290, 2796)),
        // iPhone 14 Pro / 15 / 15 Pro / 16
        "iPhone15,2" | "iPhone15,4" | "iPhone16,1" | "iPhone17,3" => Some((1179, 2556)),
        // iPhone 12 Pro Max / 13 Pro Max / 14 Plus
        "iPhone13,4" | "iPhone14,3" | "iPhone14,8" => Some((1284, 2778)),
        // iPhone 12 / 12 Pro / 13 / 13 Pro / 14 / 16e
        "iPhone13,2" | "iPhone13,3" | "iPhone14,2" | "iPhone14,5" | "iPhone14,7" | "iPhone17,5" => {
            Some((1170, 2532))
        }
        // iPhone XS Max / 11 Pro Max
        "iPhone11,4" | "iPhone11,6" | "iPhone12,5" => Some((1242, 2688)),
        // iPhone XR / 11
        "iPhone11,8" | "iPhone12,1" => Some((828, 1792)),
        // iPhone X / XS / 11 Pro / 12 mini / 13 mini
        "iPhone10,3" | "iPhone10,6" | "iPhone11,2" | "iPhone12,3" | "iPhone13,1" | "iPhone14,4" => {
            Some((1125, 2436))
        }
        // iPhone 6 Plus / 6s Plus / 7 Plus / 8 Plus
        "iPhone7,1" | "iPhone8,2" | "iPhone9,2" | "iPhone9,4" | "iPhone10,2" | "iPhone10,5" => {
            Some((1080, 1920))
        }
        // iPhone 6 / 6s / 7 / 8 / SE (2nd & 3rd gen)
        "iPhone7,2" | "iPhone8,1" | "iPhone9,1" | "iPhone9,3" | "iPhone10,1" | "iPhone10,4"
        | "iPhone12,8" | "iPhone14,6" => Some((750, 1334)),
        // iPad Pro 13" M4
        "iPad16,5" | "iPad16,6" => Some((2064, 2752)),
        // iPad Pro 11" M4
        "iPad16,3" | "iPad16,4" => Some((1668, 2420)),
        // iPad Pro 12.9" (3rd-6th gen) & iPad Air 13" (M2/M3)
        "iPad8,5" | "iPad8,6" | "iPad8,7" | "iPad8,8" | "iPad8,11" | "iPad8,12"
        | "iPad13,8" | "iPad13,9" | "iPad13,10" | "iPad13,11"
        | "iPad14,5" | "iPad14,6" | "iPad14,10" | "iPad14,11"
        | "iPad15,5" | "iPad15,6" => Some((2048, 2732)),
        // iPad Pro 11" (1st-4th gen)
        "iPad8,1" | "iPad8,2" | "iPad8,3" | "iPad8,4" | "iPad8,9" | "iPad8,10"
        | "iPad13,4" | "iPad13,5" | "iPad13,6" | "iPad13,7"
        | "iPad14,3" | "iPad14,4" => Some((1668, 2388)),
        // iPad Air 4/5/11" (M2/M3) & iPad 10th/11th gen
        "iPad13,1" | "iPad13,2" | "iPad13,16" | "iPad13,17" | "iPad13,18" | "iPad13,19"
        | "iPad14,8" | "iPad14,9" | "iPad15,3" | "iPad15,4" | "iPad15,7" | "iPad15,8" => {
            Some((1640, 2360))
        }
        // iPad mini 6 / 7
        "iPad14,1" | "iPad14,2" | "iPad16,1" | "iPad16,2" => Some((1488, 2266)),
        // iPad Pro 10.5" & iPad Air 3
        "iPad7,3" | "iPad7,4" | "iPad11,3" | "iPad11,4" => Some((1668, 2224)),
        // iPad 7th / 8th / 9th gen
        "iPad7,11" | "iPad7,12" | "iPad11,6" | "iPad11,7" | "iPad12,1" | "iPad12,2" => {
            Some((1620, 2160))
        }
        // Classic Retina iPads (4:3 1536x2048)
        "iPad4,1" | "iPad4,2" | "iPad4,3" | "iPad4,4" | "iPad4,5" | "iPad4,6"
        | "iPad5,1" | "iPad5,2" | "iPad5,3" | "iPad5,4"
        | "iPad6,3" | "iPad6,4" | "iPad6,11" | "iPad6,12"
        | "iPad7,5" | "iPad7,6" | "iPad11,1" | "iPad11,2" => Some((1536, 2048)),
        // Classic iPad Pro 12.9" 1st/2nd gen
        "iPad6,7" | "iPad6,8" | "iPad7,1" | "iPad7,2" => Some((2048, 2732)),
        // Future unknown iPhones default to modern 19.5:9 Retina
        s if s.starts_with("iPhone") => {
            if let Some((maj_s, _)) = s["iPhone".len()..].split_once(',')
                && let Ok(maj) = maj_s.parse::<u32>()
                && maj <= 10
            {
                Some((1080, 1920))
            } else {
                Some((1179, 2556))
            }
        }
        // Future unknown iPads default to modern 11" Pro class
        s if s.starts_with("iPad") => Some((1668, 2388)),
        _ => None,
    };
    raw
}

/// Maps an Apple `ProductType` to its exact physical `short_edge / long_edge` screen aspect ratio
/// (`0.0` if unknown so dynamic outer-matte detection runs).
pub fn native_short_over_long_for_product_type(product_type: &str) -> f32 {
    native_resolution_for_product_type(product_type)
        .map(|(s, l)| (s as f32) / (l as f32))
        .unwrap_or(0.0)
}

/// Lock-free runtime configuration for Pure USB Dock Connector (`"Valeria": false`) HDMI matte trimming.
pub struct DockMatteConfig {
    enabled: AtomicBool,
    short_over_long_bits: AtomicU32,
    reset_epoch: AtomicU32,
}

impl DockMatteConfig {
    #[cfg(test)]
    pub fn new(enabled: bool, product_type: &str) -> Arc<Self> {
        let ratio = native_short_over_long_for_product_type(product_type);
        Self::with_ratio(enabled, ratio)
    }

    pub fn with_native_dims(enabled: bool, native_dims: Option<(u32, u32)>, product_type: &str) -> Arc<Self> {
        let ratio = native_dims
            .filter(|&(s, l)| s >= 320 && l >= 320)
            .map(|(s, l)| (s.min(l) as f32) / (s.max(l) as f32))
            .unwrap_or_else(|| native_short_over_long_for_product_type(product_type));
        Self::with_ratio(enabled, ratio)
    }

    fn with_ratio(enabled: bool, ratio: f32) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            short_over_long_bits: AtomicU32::new(ratio.to_bits()),
            reset_epoch: AtomicU32::new(1),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        let prev = self.enabled.swap(enabled, Ordering::Relaxed);
        if prev != enabled {
            self.bump_reset();
        }
    }

    #[allow(dead_code)]
    pub fn set_product_type(&self, product_type: &str) {
        let ratio = native_short_over_long_for_product_type(product_type);
        let prev = self
            .short_over_long_bits
            .swap(ratio.to_bits(), Ordering::Relaxed);
        if prev != ratio.to_bits() {
            self.bump_reset();
        }
    }

    pub fn short_over_long(&self) -> f32 {
        f32::from_bits(self.short_over_long_bits.load(Ordering::Relaxed))
    }

    pub fn bump_reset(&self) {
        self.reset_epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn epoch(&self) -> u32 {
        self.reset_epoch.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CropRect {
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    is_portrait: bool,
}

/// Hysteresis-stabilized canonical `IOAV` external-display matte trimmer for Pure USB Dock Connector
/// (`"Valeria": false`, `DisplaySize: 1920x1200`).
///
/// Why canonical geometry + outer-wing verification beats naive black-border scanning:
/// - In Dark Mode apps (e.g. iOS Settings `#000000` background), the phone's 16pt side margins are also
///   pure black; snapping strictly to the device's canonical physical aspect ratio prevents dark apps
///   from ever shrinking or shifting the screen margins.
/// - During 100% black game loading screens, the trimmer holds its previously committed geometry so the
///   viewport never jumps.
/// - Portrait -> Landscape expansion commits in 2 frames (~33 ms) as soon as any UI/game pixels light up
///   in the outer wings, so wide games like PUBG Mobile are never clipped.
pub struct DockMatteTrimmer {
    cfg: Arc<DockMatteConfig>,
    seen_epoch: u32,
    frame_dims: (usize, usize),
    committed: Option<CropRect>,
    candidate: Option<CropRect>,
    streak: u8,
}

impl DockMatteTrimmer {
    pub fn new(cfg: Arc<DockMatteConfig>) -> Self {
        let seen_epoch = cfg.epoch();
        Self {
            cfg,
            seen_epoch,
            frame_dims: (0, 0),
            committed: None,
            candidate: None,
            streak: 0,
        }
    }

    pub fn is_passthrough_for(&self, w: usize, h: usize) -> bool {
        if !self.cfg.is_enabled() || w < 320 || h < 320 {
            return true;
        }
        let known_r = self.cfg.short_over_long();
        let frame_short_over_long = (w.min(h) as f32) / (w.max(h) as f32);
        known_r > 0.35 && (frame_short_over_long - known_r).abs() <= 0.022
    }

    pub fn process(
        &mut self,
        pixels: Vec<egui::Color32>,
        w: usize,
        h: usize,
    ) -> (Vec<egui::Color32>, usize, usize) {
        let cur_epoch = self.cfg.epoch();
        if cur_epoch != self.seen_epoch || self.frame_dims != (w, h) {
            self.seen_epoch = cur_epoch;
            self.frame_dims = (w, h);
            self.committed = None;
            self.candidate = None;
            self.streak = 0;
        }

        if self.is_passthrough_for(w, h) || pixels.len() != w * h {
            return (pixels, w, h);
        }

        let known_r = self.cfg.short_over_long();

        let full_rect = CropRect {
            x0: 0,
            y0: 0,
            w,
            h,
            is_portrait: h > w,
        };

        if let Some(detected) = classify_dock_matte_frame(&pixels, w, h, known_r) {
            if self.candidate == Some(detected) {
                self.streak = self.streak.saturating_add(1);
            } else {
                self.candidate = Some(detected);
                self.streak = 1;
            }

            // Expand out of Portrait in 2 frames (33ms) so Landscape games are never clipped;
            // enter Portrait in 4 frames (66ms) for rock-solid transition stability.
            let needed = match (self.committed, detected.is_portrait) {
                (None, _) => 1,
                (Some(prev), false) if prev.is_portrait => 2,
                (Some(prev), _) if detected.w > prev.w || detected.h > prev.h => 2,
                _ => 4,
            };
            if self.streak >= needed {
                self.committed = Some(detected);
            }
        }

        let active = self.committed.unwrap_or(full_rect);
        if active.x0 == 0 && active.y0 == 0 && active.w == w && active.h == h {
            return (pixels, w, h);
        }

        let mut cropped = Vec::with_capacity(active.w * active.h);
        for row in 0..active.h {
            let start = (active.y0 + row) * w + active.x0;
            cropped.extend_from_slice(&pixels[start..start + active.w]);
        }
        (cropped, active.w, active.h)
    }
}

#[inline]
fn is_non_matte_pixel(c: egui::Color32) -> bool {
    c.r() > 10 || c.g() > 10 || c.b() > 10
}

fn canonical_portrait_rect(w: usize, h: usize, r: f32) -> CropRect {
    let (pw, ph) = if (h as f32 * r) <= w as f32 {
        let mut pw = ((h as f32 * r).round() as usize).clamp(64, w) & !1;
        if (w - pw) % 2 != 0 && pw + 2 <= w {
            pw += 2;
        }
        (pw, h & !1)
    } else {
        let mut ph = ((w as f32 / r).round() as usize).clamp(64, h) & !1;
        if (h - ph) % 2 != 0 && ph + 2 <= h {
            ph += 2;
        }
        (w & !1, ph)
    };
    CropRect {
        x0: (w - pw) / 2,
        y0: (h - ph) / 2,
        w: pw,
        h: ph,
        is_portrait: true,
    }
}

fn canonical_landscape_rect(w: usize, h: usize, r: f32) -> CropRect {
    let (lw, lh) = if (w as f32 * r) <= h as f32 {
        let mut lh = ((w as f32 * r).round() as usize).clamp(64, h) & !1;
        if (h - lh) % 2 != 0 && lh + 2 <= h {
            lh += 2;
        }
        (w & !1, lh)
    } else {
        let mut lw = ((h as f32 / r).round() as usize).clamp(64, w) & !1;
        if (w - lw) % 2 != 0 && lw + 2 <= w {
            lw += 2;
        }
        (lw, h & !1)
    };
    CropRect {
        x0: (w - lw) / 2,
        y0: (h - lh) / 2,
        w: lw,
        h: lh,
        is_portrait: false,
    }
}

fn count_signal_inside(pixels: &[egui::Color32], w: usize, rect: CropRect) -> usize {
    if rect.w < 16 || rect.h < 16 {
        return 0;
    }
    let step_x = (rect.w / 24).max(2);
    let step_y = (rect.h / 32).max(2);
    let mut hits = 0usize;
    let mut y = rect.y0 + (step_y / 2);
    let y_end = rect.y0 + rect.h;
    let x_end = rect.x0 + rect.w;
    while y < y_end {
        let row_off = y * w;
        let mut x = rect.x0 + (step_x / 2);
        while x < x_end {
            if is_non_matte_pixel(pixels[row_off + x]) {
                hits += 1;
            }
            x += step_x;
        }
        y += step_y;
    }
    hits
}

fn count_signal_outside(pixels: &[egui::Color32], w: usize, h: usize, rect: CropRect, guard: usize) -> usize {
    let gx0 = rect.x0.saturating_sub(guard);
    let gx1 = (rect.x0 + rect.w + guard).min(w);
    let gy0 = rect.y0.saturating_sub(guard);
    let gy1 = (rect.y0 + rect.h + guard).min(h);

    let mut hits = 0usize;

    // Left & right outer wings
    if gx0 > 4 {
        let step_x = (gx0 / 16).max(2);
        let step_y = (h / 32).max(2);
        let mut y = step_y / 2;
        while y < h {
            let row_off = y * w;
            let mut x = step_x / 2;
            while x < gx0 {
                if is_non_matte_pixel(pixels[row_off + x]) {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }
    if gx1 + 4 < w {
        let span = w - gx1;
        let step_x = (span / 16).max(2);
        let step_y = (h / 32).max(2);
        let mut y = step_y / 2;
        while y < h {
            let row_off = y * w;
            let mut x = gx1 + (step_x / 2);
            while x < w {
                if is_non_matte_pixel(pixels[row_off + x]) {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }

    // Top & bottom outer strips
    if gy0 > 4 {
        let step_x = (w / 32).max(2);
        let step_y = (gy0 / 12).max(2);
        let mut y = step_y / 2;
        while y < gy0 {
            let row_off = y * w;
            let mut x = step_x / 2;
            while x < w {
                if is_non_matte_pixel(pixels[row_off + x]) {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }
    if gy1 + 4 < h {
        let span = h - gy1;
        let step_x = (w / 32).max(2);
        let step_y = (span / 12).max(2);
        let mut y = gy1 + (step_y / 2);
        while y < h {
            let row_off = y * w;
            let mut x = step_x / 2;
            while x < w {
                if is_non_matte_pixel(pixels[row_off + x]) {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }

    hits
}

/// Returns `Some(CropRect)` for confident canonical `Portrait`, `LandscapeFit`, or `FullFrame` content,
/// or `None` on pure-black transition/loading frames so the caller holds its previous geometry.
fn classify_dock_matte_frame(
    pixels: &[egui::Color32],
    w: usize,
    h: usize,
    known_r: f32,
) -> Option<CropRect> {
    const GUARD_PX: usize = 6;
    let ratios: &[f32] = if known_r > 0.35 {
        std::slice::from_ref(&known_r)
    } else {
        // Ordered tightest-to-widest so outer-wing signal prevents clipping wider 16:9 / iPad models
        &[1179.0 / 2556.0, 9.0 / 16.0, 1668.0 / 2388.0, 3.0 / 4.0]
    };

    // 1. Check canonical Portrait candidates (outer left/right wings must be 100% pure matte black)
    let mut any_inner_signal = false;
    for &r in ratios {
        let prect = canonical_portrait_rect(w, h, r);
        let has_portrait_matte = (w - prect.w) >= 24 || (h - prect.h) >= 24;
        let inner_hits = count_signal_inside(pixels, w, prect);
        if inner_hits >= 5 {
            any_inner_signal = true;
        }
        if has_portrait_matte && inner_hits >= 5 {
            let outer_hits = count_signal_outside(pixels, w, h, prect, GUARD_PX);
            if outer_hits <= 1 {
                return Some(prect);
            }
        }
    }

    // 2. Check canonical Landscape candidates (outer top/bottom letterbox strips must be pure matte black)
    for &r in ratios {
        let lrect = canonical_landscape_rect(w, h, r);
        let has_landscape_matte = (h - lrect.h) >= 24 || (w - lrect.w) >= 24;
        let inner_hits = count_signal_inside(pixels, w, lrect);
        if inner_hits >= 5 {
            any_inner_signal = true;
        }
        if has_landscape_matte && inner_hits >= 5 {
            let outer_hits = count_signal_outside(pixels, w, h, lrect, GUARD_PX);
            if outer_hits <= 1 {
                return Some(lrect);
            }
        }
    }

    // 3. Distinguish full-bleed 16:9 / 16:10 video vs pure-black loading screen
    let full_rect = CropRect {
        x0: 0,
        y0: 0,
        w: w & !1,
        h: h & !1,
        is_portrait: h > w,
    };
    if any_inner_signal || count_signal_inside(pixels, w, full_rect) >= 5 {
        Some(full_rect)
    } else {
        None
    }
}

/// Zero-dependency native H.264 Annex-B decoder powered by bundled Cisco OpenH264.
pub struct H264Decoder {
    decoder: Decoder,
    seq: u64,
    matte_trimmer: Option<DockMatteTrimmer>,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        Self::with_matte(None)
    }

    pub fn with_matte(matte_cfg: Option<Arc<DockMatteConfig>>) -> Result<Self> {
        let decoder = Decoder::new().context("Failed to initialize OpenH264 decoder")?;
        Ok(Self {
            decoder,
            seq: 0,
            matte_trimmer: matte_cfg.map(DockMatteTrimmer::new),
        })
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
                let (final_pixels, fw, fh) = if let Some(ref mut trimmer) = self.matte_trimmer {
                    trimmer.process(pixels, w, h)
                } else {
                    (pixels, w, h)
                };
                self.seq += 1;
                Some(VideoFrame::from_color_image(
                    egui::ColorImage::new([fw, fh], final_pixels),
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
    in_flight: Arc<AtomicUsize>,
    awaiting_keyframe: bool,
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

/// Cached check for `ffmpeg` in PATH so Pure Dock Connector can negotiate Native Stevenote
/// H.264 High 4:4:4 Predictive only when FFmpeg is available (and fall back cleanly to 4:2:0 for OpenH264).
pub fn is_ffmpeg_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let mut cmd = Command::new("ffmpeg");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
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
        Self::spawn_codec_with_matte(frames, transport_label, is_h264, force_cpu, None)
    }

    pub fn spawn_codec_with_matte(
        frames: Arc<FrameStore>,
        transport_label: String,
        is_h264: bool,
        force_cpu: bool,
        matte_cfg: Option<Arc<DockMatteConfig>>,
    ) -> Result<Self> {
        let fmt_arg = if is_h264 { "h264" } else { "hevc" };
        let codec_label = if is_h264 { "H.264" } else { "HEVC" };
        let aud_nal: &'static [u8] = if is_h264 { H264_AUD_NAL } else { HEVC_AUD_NAL };
        // Non-blocking 8-slot slack ring paired with credit-paced `ASYN_NEED` (`in_flight < 2`)
        // so the USB read thread NEVER blocks on video decoding!
        let queue_cap = 8;

        // Multi-threaded slice CPU is empirically 3+ ms faster than CUDA/D3D11VA on H.264 (zero PCIe download)
        // AND natively decodes Stevenote H.264 High 4:4:4 Predictive (which NVDEC rejects).
        let use_cuda = !force_cpu && !is_h264 && has_nvidia_cuda();
        let sws_mode = if is_h264 {
            "neighbor+bitexact"
        } else {
            "fast_bilinear"
        };
        let args: Vec<&str> = if use_cuda {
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
                sws_mode,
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
                sws_mode,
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
        Self::spawn_with_options(
            frames,
            transport_label,
            &args,
            aud_nal,
            codec_label,
            queue_cap,
            matte_cfg,
        )
    }

    #[allow(dead_code)]
    pub fn spawn_with_args(
        frames: Arc<FrameStore>,
        transport_label: String,
        ffmpeg_args: &[&str],
    ) -> Result<Self> {
        Self::spawn_with_options(
            frames,
            transport_label,
            ffmpeg_args,
            HEVC_AUD_NAL,
            "HEVC",
            8,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_options(
        frames: Arc<FrameStore>,
        transport_label: String,
        ffmpeg_args: &[&str],
        aud_nal: &'static [u8],
        codec_label: &'static str,
        queue_cap: usize,
        matte_cfg: Option<Arc<DockMatteConfig>>,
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
            // Tight 256 KB stdin pipe prevents 30+ compressed frames from silently queueing in kernel RAM!
            let (in_w, in_child) = create_large_pipe(256 * 1024, true)?;
            // 16 MB stdout pipe transfers one full Native Retina RGBA frame (~12 MB) in a single WriteFile
            // without letting multiple uncompressed frames accumulate lag.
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
        let in_flight = Arc::new(AtomicUsize::new(0));

        let (nal_tx, nal_rx) = crossbeam_channel::bounded::<Vec<u8>>(queue_cap);
        let writer_running = Arc::clone(&running);
        let writer_in_flight = Arc::clone(&in_flight);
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
                        writer_in_flight.store(0, Ordering::Relaxed);
                        break;
                    }
                }
            })?;

        let reader_running = Arc::clone(&running);
        let reader_in_flight = Arc::clone(&in_flight);
        std::thread::Builder::new()
            .name("video-pam-reader".into())
            .spawn(move || {
                // Small 4 KB BufReader parses the ~60-byte PAM header while letting the 12 MB RGBA
                // `read_exact` bypass directly from the 32 MB Win32 kernel pipe into hot recycled RAM.
                let mut reader = std::io::BufReader::with_capacity(4 * 1024, stdout_reader);
                let mut seq = 0u64;
                let mut matte_trimmer = matte_cfg.map(DockMatteTrimmer::new);

                while reader_running.load(Ordering::Relaxed) {
                    let Some((w, h, depth)) = read_pam_header(&mut reader) else {
                        break;
                    };
                    if depth != 4 {
                        break;
                    }
                    const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);

                    let passthrough = matte_trimmer
                        .as_ref()
                        .is_none_or(|t| t.is_passthrough_for(w, h));

                    let image = if passthrough {
                        // Zero-allocation hot path for Native Stevenote Retina & full-bleed frames!
                        let mut img = frames
                            .take_recycled_color_image(w, h)
                            .unwrap_or_else(|| egui::ColorImage::new([w, h], alloc_zeroed_pixels(w * h)));
                        let raw_dst = unsafe {
                            let px = img.pixels_mut();
                            std::slice::from_raw_parts_mut(
                                px.as_mut_ptr().cast::<u8>(),
                                px.len() * 4,
                            )
                        };
                        if reader.read_exact(raw_dst).is_err() {
                            break;
                        }
                        img
                    } else {
                        let mut pixels = alloc_zeroed_pixels(w * h);
                        let raw_dst = unsafe {
                            std::slice::from_raw_parts_mut(
                                pixels.as_mut_ptr().cast::<u8>(),
                                pixels.len() * 4,
                            )
                        };
                        if reader.read_exact(raw_dst).is_err() {
                            break;
                        }
                        let (final_pixels, fw, fh) = matte_trimmer
                            .as_mut()
                            .unwrap()
                            .process(pixels, w, h);
                        egui::ColorImage::new([fw, fh], final_pixels)
                    };

                    seq += 1;
                    if seq % 15 == 1 {
                        let [fw, fh] = image.resolution();
                        if let Some(rot) = detect_visual_orientation(image.pixels(), fw, fh) {
                            frames.report_visual_rotation(rot);
                        }
                    }
                    frames.push_frame(
                        VideoFrame::from_color_image(image, seq),
                        codec_label,
                        &transport_label,
                    );
                    let mut cur = reader_in_flight.load(Ordering::Relaxed);
                    while cur > 0 {
                        match reader_in_flight.compare_exchange_weak(
                            cur,
                            cur - 1,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break,
                            Err(actual) => cur = actual,
                        }
                    }
                }
                reader_in_flight.store(0, Ordering::Relaxed);
                reader_running.store(false, Ordering::Relaxed);
                info!("{codec_label} PAM pipe reader exited");
            })?;

        Ok(Self {
            child,
            nal_tx: Some(nal_tx),
            running,
            in_flight,
            awaiting_keyframe: false,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Number of compressed video frames currently in-flight between USB receipt and decoded presentation.
    pub fn in_flight_frames(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Zero-blocking push for USB Bulk / AirPlay video streams:
    /// - NEVER blocks the caller thread (so USB `ASYN_EAT` audio and `SYNC` clock replies never stall!).
    /// - Tracks exact `in_flight` decode count for credit-paced `ASYN_NEED` flow control.
    /// - If the slack queue ever fills during an extreme OS spike, cleanly drops inter-frames until the
    ///   next IDR/IRAP keyframe arrives (zero macroblock smearing, zero session crash).
    pub fn push_nal_nonblocking(
        &mut self,
        annex_b: Vec<u8>,
        is_keyframe: bool,
        cached_params: &[u8],
    ) -> Result<()> {
        let Some(tx) = self.nal_tx.as_ref() else {
            return Ok(());
        };
        if self.awaiting_keyframe {
            if !is_keyframe {
                return Ok(());
            }
            self.awaiting_keyframe = false;
            let mut recovery = Vec::with_capacity(cached_params.len() + annex_b.len());
            if !cached_params.is_empty() {
                recovery.extend_from_slice(cached_params);
            }
            recovery.extend_from_slice(&annex_b);
            self.in_flight.fetch_add(1, Ordering::Relaxed);
            match tx.try_send(recovery) {
                Ok(()) => return Ok(()),
                Err(crossbeam_channel::TrySendError::Full(_)) => {
                    self.in_flight.fetch_sub(1, Ordering::Relaxed);
                    self.awaiting_keyframe = true;
                    return Ok(());
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    self.in_flight.store(0, Ordering::Relaxed);
                    anyhow::bail!("Video decoder pipe disconnected");
                }
            }
        }

        self.in_flight.fetch_add(1, Ordering::Relaxed);
        match tx.try_send(annex_b) {
            Ok(()) => Ok(()),
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.in_flight.fetch_sub(1, Ordering::Relaxed);
                self.awaiting_keyframe = true;
                Ok(())
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                self.in_flight.store(0, Ordering::Relaxed);
                anyhow::bail!("Video decoder pipe disconnected");
            }
        }
    }

    #[allow(dead_code)]
    pub fn push_nal_reliable(&mut self, annex_b: Vec<u8>) -> Result<()> {
        self.push_nal_nonblocking(annex_b, true, &[])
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

    #[test]
    fn test_dock_matte_trimmer_portrait_dark_mode_landscape_and_loading_hold() {
        let cfg = DockMatteConfig::new(true, "iPhone15,2"); // 1179 / 2556 = 9:19.5
        let mut trimmer = DockMatteTrimmer::new(Arc::clone(&cfg));

        let w = 1920usize;
        let h = 1200usize;
        let black = egui::Color32::from_rgba_unmultiplied(0, 0, 0, 255);
        let ui_card = egui::Color32::from_rgba_unmultiplied(44, 44, 46, 255);
        let bright = egui::Color32::from_rgba_unmultiplied(240, 244, 255, 255);

        // 1. Portrait Dark Mode Settings: pure #000000 OLED background including 24px left/right margins,
        //    with only inset #2C2C2E cards + real clock/battery at top. Must crop to canonical 554x1200
        //    without chopping off the dark 24px phone margins!
        let mut dark_portrait = vec![black; w * h];
        let expected_pw = 554usize;
        let px0 = (w - expected_pw) / 2; // 683
        for y in 40..1140 {
            for x in (px0 + 28)..(px0 + expected_pw - 28) {
                dark_portrait[y * w + x] = ui_card;
            }
        }
        // Real clock & real battery in top status bar
        for y in 16..36 {
            for x in (px0 + 34)..(px0 + 96) {
                dark_portrait[y * w + x] = bright;
            }
            for x in (px0 + expected_pw - 96)..(px0 + expected_pw - 34) {
                dark_portrait[y * w + x] = bright;
            }
        }
        let (out1, ow1, oh1) = trimmer.process(dark_portrait.clone(), w, h);
        assert_eq!((ow1, oh1), (expected_pw, h));
        assert_eq!(out1.len(), expected_pw * h);

        // 2. Rotate to Landscape PUBG Mobile (19.5:9 = 1920 x 886 centered inside 1920 x 1200):
        //    Must stay Portrait on frame 1 (hysteresis) and commit to 1920 x 886 on frame 2 (33ms)!
        let expected_lh = 886usize;
        let ly0 = (h - expected_lh) / 2; // 157
        let mut pubg_landscape = vec![black; w * h];
        for y in ly0..(ly0 + expected_lh) {
            for x in 0..w {
                pubg_landscape[y * w + x] = egui::Color32::from_rgba_unmultiplied(90, 140, 190, 255);
            }
        }
        let (_, ow_l1, oh_l1) = trimmer.process(pubg_landscape.clone(), w, h);
        assert_eq!((ow_l1, oh_l1), (expected_pw, h));
        let (_, ow_l2, oh_l2) = trimmer.process(pubg_landscape, w, h);
        assert_eq!((ow_l2, oh_l2), (w, expected_lh));

        // 3. Pure-black game loading screen (100% black 1920x1200): must HOLD 1920x886 with zero jump!
        let pure_black = vec![black; w * h];
        let (_, ow_blk, oh_blk) = trimmer.process(pure_black, w, h);
        assert_eq!((ow_blk, oh_blk), (w, expected_lh));

        // 4. Full-bleed 16:10 / 16:9 external TV-Out video: commits to full 1920x1200 in 2 frames
        let full_video = vec![egui::Color32::from_rgba_unmultiplied(40, 80, 160, 255); w * h];
        let _ = trimmer.process(full_video.clone(), w, h);
        let (_, ow_full, oh_full) = trimmer.process(full_video, w, h);
        assert_eq!((ow_full, oh_full), (w, h));

        // 5. Native Retina frame (1179x2556 -> even 1178x2556) passes through untouched in O(1)
        let native_p = vec![bright; 1178 * 2556];
        let (_, nw, nh) = trimmer.process(native_p, 1178, 2556);
        assert_eq!((nw, nh), (1178, 2556));
    }
}

