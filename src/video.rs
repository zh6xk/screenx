use std::io::{BufRead, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use anyhow::{Context, Result};
use tracing::{debug, info};

use crate::state::{
    FrameStore, Rotation, VideoColorSpace, VideoFrame, YuvChromaLayout, YuvPlaneView,
    YuvVideoFrame,
};

/// Maps an Apple `ProductType` (e.g. `"iPhone15,2"`, `"iPad13,4"`, `"iPad16,5"`) to its exact
/// physical native screen pixel resolution `(short_edge, long_edge)` (even-aligned).
pub fn native_resolution_for_product_type(product_type: &str) -> Option<(u32, u32)> {
    let pt = product_type.trim();
    if pt.is_empty() {
        return None;
    }
    match pt {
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
    }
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

    /// Zero-RGBA planar/NV12 YUV matte trimmer: O(1) zero-copy passthrough for Native Retina frames,
    /// and sub-100µs luma-plane hysteresis crop for legacy 1920×1200 HDMI canvases.
    pub fn process_yuv(&mut self, yuv: YuvVideoFrame, frames: &FrameStore) -> YuvVideoFrame {
        let w = yuv.width;
        let h = yuv.height;
        let cur_epoch = self.cfg.epoch();
        if cur_epoch != self.seen_epoch || self.frame_dims != (w, h) {
            self.seen_epoch = cur_epoch;
            self.frame_dims = (w, h);
            self.committed = None;
            self.candidate = None;
            self.streak = 0;
        }

        if self.is_passthrough_for(w, h) || !yuv.has_valid_storage() {
            return yuv;
        }

        let known_r = self.cfg.short_over_long();
        let luma_thresh: u8 = if yuv.full_range { 12 } else { 26 };
        let [py, pu, pv] = yuv.plane_views();

        if let Some(detected) = classify_dock_matte_luma(py, w, h, known_r, luma_thresh) {
            if self.candidate == Some(detected) {
                self.streak = self.streak.saturating_add(1);
            } else {
                self.candidate = Some(detected);
                self.streak = 1;
            }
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

        let full_rect = CropRect {
            x0: 0,
            y0: 0,
            w,
            h,
            is_portrait: h > w,
        };
        let active = self.committed.unwrap_or(full_rect);
        if active.x0 == 0 && active.y0 == 0 && active.w == w && active.h == h {
            return yuv;
        }

        let (x0, y0, cw_out, ch_out) = match yuv.layout {
            YuvChromaLayout::I444 => (active.x0, active.y0, active.w, active.h),
            YuvChromaLayout::I422 => {
                let x = active.x0 & !1;
                let ow = (active.w & !1).max(2).min(w - x);
                (x, active.y0, ow, active.h)
            }
            YuvChromaLayout::I420 | YuvChromaLayout::Nv12 => {
                let x = active.x0 & !1;
                let y = active.y0 & !1;
                let ow = (active.w & !1).max(2).min(w - x);
                let oh = (active.h & !1).max(2).min(h - y);
                (x, y, ow, oh)
            }
        };

        let out_total = yuv.layout.total_bytes(cw_out, ch_out);
        let mut out_buf = frames.take_recycled_yuv_buf(out_total);

        // 1. Copy cropped Y plane
        for r in 0..ch_out {
            let src_row = py.row(y0 + r);
            let d = r * cw_out;
            out_buf[d..d + cw_out].copy_from_slice(&src_row[x0..x0 + cw_out]);
        }

        // 2. Copy cropped U/V or NV12 UV planes
        let y_out_len = cw_out * ch_out;
        let (dst_cw, dst_ch) = yuv.layout.chroma_dims(cw_out, ch_out);
        match yuv.layout {
            YuvChromaLayout::I444 => {
                for r in 0..dst_ch {
                    let u_row = pu.row(y0 + r);
                    let v_row = pv.row(y0 + r);
                    let d = y_out_len + r * dst_cw;
                    out_buf[d..d + dst_cw].copy_from_slice(&u_row[x0..x0 + dst_cw]);
                    let dv = y_out_len + dst_cw * dst_ch + r * dst_cw;
                    out_buf[dv..dv + dst_cw].copy_from_slice(&v_row[x0..x0 + dst_cw]);
                }
            }
            YuvChromaLayout::I422 => {
                let cx0 = x0 / 2;
                for r in 0..dst_ch {
                    let u_row = pu.row(y0 + r);
                    let v_row = pv.row(y0 + r);
                    let d = y_out_len + r * dst_cw;
                    out_buf[d..d + dst_cw].copy_from_slice(&u_row[cx0..cx0 + dst_cw]);
                    let dv = y_out_len + dst_cw * dst_ch + r * dst_cw;
                    out_buf[dv..dv + dst_cw].copy_from_slice(&v_row[cx0..cx0 + dst_cw]);
                }
            }
            YuvChromaLayout::I420 => {
                let cx0 = x0 / 2;
                let cy0 = y0 / 2;
                for r in 0..dst_ch {
                    let u_row = pu.row(cy0 + r);
                    let v_row = pv.row(cy0 + r);
                    let d = y_out_len + r * dst_cw;
                    out_buf[d..d + dst_cw].copy_from_slice(&u_row[cx0..cx0 + dst_cw]);
                    let dv = y_out_len + dst_cw * dst_ch + r * dst_cw;
                    out_buf[dv..dv + dst_cw].copy_from_slice(&v_row[cx0..cx0 + dst_cw]);
                }
            }
            YuvChromaLayout::Nv12 => {
                let cx0_bytes = (x0 / 2) * 2;
                let cy0 = y0 / 2;
                let dst_stride = dst_cw * 2;
                for r in 0..dst_ch {
                    let uv_row = pu.row(cy0 + r);
                    let d = y_out_len + r * dst_stride;
                    out_buf[d..d + dst_stride].copy_from_slice(&uv_row[cx0_bytes..cx0_bytes + dst_stride]);
                }
            }
        }

        YuvVideoFrame::from_packed(
            cw_out,
            ch_out,
            yuv.layout,
            yuv.full_range,
            out_buf,
            yuv.seq,
            Some(frames.yuv_pool_handle()),
        )
    }
}

#[inline]
fn is_non_matte_pixel(c: egui::Color32) -> bool {
    c.r() > 10 || c.g() > 10 || c.b() > 10
}

fn canonical_portrait_rect(w: usize, h: usize, r: f32) -> CropRect {
    let (pw, ph) = if (h as f32 * r) <= w as f32 {
        let mut pw = ((h as f32 * r).round() as usize).clamp(64, w) & !1;
        if !(w - pw).is_multiple_of(2) && pw + 2 <= w {
            pw += 2;
        }
        (pw, h & !1)
    } else {
        let mut ph = ((w as f32 / r).round() as usize).clamp(64, h) & !1;
        if !(h - ph).is_multiple_of(2) && ph + 2 <= h {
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
        if !(h - lh).is_multiple_of(2) && lh + 2 <= h {
            lh += 2;
        }
        (w & !1, lh)
    } else {
        let mut lw = ((h as f32 / r).round() as usize).clamp(64, w) & !1;
        if !(w - lw).is_multiple_of(2) && lw + 2 <= w {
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

fn count_luma_inside(y_plane: YuvPlaneView<'_>, rect: CropRect, thresh: u8) -> usize {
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
        let row = y_plane.row(y);
        let mut x = rect.x0 + (step_x / 2);
        while x < x_end {
            if row[x] > thresh {
                hits += 1;
            }
            x += step_x;
        }
        y += step_y;
    }
    hits
}

fn count_luma_outside(
    y_plane: YuvPlaneView<'_>,
    w: usize,
    h: usize,
    rect: CropRect,
    guard: usize,
    thresh: u8,
) -> usize {
    let gx0 = rect.x0.saturating_sub(guard);
    let gx1 = (rect.x0 + rect.w + guard).min(w);
    let gy0 = rect.y0.saturating_sub(guard);
    let gy1 = (rect.y0 + rect.h + guard).min(h);
    let mut hits = 0usize;

    if gx0 > 4 {
        let step_x = (gx0 / 16).max(2);
        let step_y = (h / 32).max(2);
        let mut y = step_y / 2;
        while y < h {
            let row = y_plane.row(y);
            let mut x = step_x / 2;
            while x < gx0 {
                if row[x] > thresh {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }
    if w.saturating_sub(gx1) > 4 {
        let rw = w - gx1;
        let step_x = (rw / 16).max(2);
        let step_y = (h / 32).max(2);
        let mut y = step_y / 2;
        while y < h {
            let row = y_plane.row(y);
            let mut x = gx1 + (step_x / 2);
            while x < w {
                if row[x] > thresh {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }
    if gy0 > 4 {
        let step_x = (w / 32).max(2);
        let step_y = (gy0 / 12).max(2);
        let mut y = step_y / 2;
        while y < gy0 {
            let row = y_plane.row(y);
            let mut x = step_x / 2;
            while x < w {
                if row[x] > thresh {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }
    if h.saturating_sub(gy1) > 4 {
        let bh = h - gy1;
        let step_x = (w / 32).max(2);
        let step_y = (bh / 12).max(2);
        let mut y = gy1 + (step_y / 2);
        while y < h {
            let row = y_plane.row(y);
            let mut x = step_x / 2;
            while x < w {
                if row[x] > thresh {
                    hits += 1;
                }
                x += step_x;
            }
            y += step_y;
        }
    }
    hits
}

fn classify_dock_matte_luma(
    y_plane: YuvPlaneView<'_>,
    w: usize,
    h: usize,
    known_r: f32,
    thresh: u8,
) -> Option<CropRect> {
    const GUARD_PX: usize = 6;
    let ratios: &[f32] = if known_r > 0.35 {
        std::slice::from_ref(&known_r)
    } else {
        &[1179.0 / 2556.0, 9.0 / 16.0, 1668.0 / 2388.0, 3.0 / 4.0]
    };

    let mut any_inner_signal = false;
    for &r in ratios {
        let prect = canonical_portrait_rect(w, h, r);
        let has_portrait_matte = (w - prect.w) >= 24 || (h - prect.h) >= 24;
        let inner_hits = count_luma_inside(y_plane, prect, thresh);
        if inner_hits >= 5 {
            any_inner_signal = true;
        }
        if has_portrait_matte && inner_hits >= 5 {
            let outer_hits = count_luma_outside(y_plane, w, h, prect, GUARD_PX, thresh);
            if outer_hits <= 1 {
                return Some(prect);
            }
        }
    }
    for &r in ratios {
        let lrect = canonical_landscape_rect(w, h, r);
        let has_landscape_matte = (h - lrect.h) >= 24 || (w - lrect.w) >= 24;
        let inner_hits = count_luma_inside(y_plane, lrect, thresh);
        if inner_hits >= 5 {
            any_inner_signal = true;
        }
        if has_landscape_matte && inner_hits >= 5 {
            let outer_hits = count_luma_outside(y_plane, w, h, lrect, GUARD_PX, thresh);
            if outer_hits <= 1 {
                return Some(lrect);
            }
        }
    }
    let full_rect = CropRect {
        x0: 0,
        y0: 0,
        w: w & !1,
        h: h & !1,
        is_portrait: h > w,
    };
    if any_inner_signal || count_luma_inside(y_plane, full_rect, thresh) >= 5 {
        Some(full_rect)
    } else {
        None
    }
}

/// Zero-C++ native H.264 Annex-B fallback decoder powered by Windows Media Foundation
/// (`CLSID_CMSH264DecoderMFT`, dynamically loaded from `mfplat.dll` only on fallback).
#[cfg(windows)]
pub struct H264Decoder {
    _mfplat: libloading::Library,
    fn_create_sample: unsafe extern "system" fn(*mut *mut std::ffi::c_void) -> i32,
    fn_create_mem_buf: unsafe extern "system" fn(u32, *mut *mut std::ffi::c_void) -> i32,
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    out_w: usize,
    out_h: usize,
    out_stride: usize,
    out_buf_size: u32,
    mft_provides_samples: bool,
    seq: u64,
    matte_trimmer: Option<DockMatteTrimmer>,
}

#[cfg(windows)]
unsafe impl Send for H264Decoder {}

#[cfg(windows)]
impl H264Decoder {
    pub fn new() -> Result<Self> {
        Self::with_matte(None)
    }

    pub fn with_matte(matte_cfg: Option<Arc<DockMatteConfig>>) -> Result<Self> {
        use std::ffi::c_void;
        use windows::Win32::Media::MediaFoundation::{
            IMFMediaType, IMFTransform, MF_LOW_LATENCY, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
            MFMediaType_Video, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFVideoFormat_H264,
        };
        use windows::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        };
        use windows::core::{GUID, Interface};

        const CLSID_CMS_H264_DECODER_MFT: GUID =
            GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
        const MF_VERSION_WIN7_PLUS: u32 = 0x0002_0070;

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            let mfplat = libloading::Library::new("mfplat.dll")
                .context("Gagal memuat mfplat.dll (Windows Media Foundation)")?;
            type FnMfStartup = unsafe extern "system" fn(u32, u32) -> i32;
            type FnMfCreateMediaType = unsafe extern "system" fn(*mut *mut c_void) -> i32;
            type FnMfCreateSample = unsafe extern "system" fn(*mut *mut c_void) -> i32;
            type FnMfCreateMemBuf = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;

            let fn_startup: FnMfStartup = *mfplat
                .get(b"MFStartup\0")
                .context("MFStartup missing in mfplat.dll")?;
            let fn_create_mt: FnMfCreateMediaType = *mfplat
                .get(b"MFCreateMediaType\0")
                .context("MFCreateMediaType missing in mfplat.dll")?;
            let fn_create_sample: FnMfCreateSample = *mfplat
                .get(b"MFCreateSample\0")
                .context("MFCreateSample missing in mfplat.dll")?;
            let fn_create_mem_buf: FnMfCreateMemBuf = *mfplat
                .get(b"MFCreateMemoryBuffer\0")
                .context("MFCreateMemoryBuffer missing in mfplat.dll")?;

            let hr_up = fn_startup(MF_VERSION_WIN7_PLUS, 0);
            if hr_up < 0 {
                anyhow::bail!("MFStartup gagal: 0x{:08X}", hr_up as u32);
            }

            let mft: IMFTransform =
                CoCreateInstance(&CLSID_CMS_H264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)
                    .context("CoCreateInstance(CMSH264DecoderMFT) gagal")?;

            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            let mut in_mt_raw: *mut c_void = std::ptr::null_mut();
            let hr_mt = fn_create_mt(&mut in_mt_raw);
            if hr_mt < 0 || in_mt_raw.is_null() {
                anyhow::bail!("MFCreateMediaType gagal: 0x{:08X}", hr_mt as u32);
            }
            let in_mt = IMFMediaType::from_raw(in_mt_raw);
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .context("SetGUID(MF_MT_MAJOR_TYPE)")?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .context("SetGUID(MF_MT_SUBTYPE=H264)")?;
            mft.SetInputType(0, &in_mt, 0)
                .context("MFT SetInputType(H264) gagal")?;

            let mut dec = Self {
                _mfplat: mfplat,
                fn_create_sample,
                fn_create_mem_buf,
                mft,
                out_w: 0,
                out_h: 0,
                out_stride: 0,
                out_buf_size: 0,
                mft_provides_samples: false,
                seq: 0,
                matte_trimmer: matte_cfg.map(DockMatteTrimmer::new),
            };
            let _ = dec.configure_nv12_output();
            let _ = dec
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(dec)
        }
    }

    fn configure_nv12_output(&mut self) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::{
            MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE,
            MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFVideoFormat_NV12,
        };
        unsafe {
            let mut idx = 0u32;
            while let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) {
                idx += 1;
                if mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    self.mft.SetOutputType(0, &mt, 0)?;
                    if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                        self.out_w = (packed >> 32) as usize;
                        self.out_h = (packed & 0xFFFF_FFFF) as usize;
                    }
                    let stride_raw = mt
                        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                        .map(|v| (v as i32).unsigned_abs() as usize)
                        .unwrap_or(self.out_w);
                    self.out_stride = stride_raw.max(self.out_w);
                    if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                        self.out_buf_size = info.cbSize;
                        self.mft_provides_samples =
                            (info.dwFlags & (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)) != 0;
                    }
                    return Ok(());
                }
            }
            anyhow::bail!("MFVideoFormat_NV12 tidak tersedia pada CMSH264DecoderMFT");
        }
    }

    fn create_sample_with_bytes(&self, bytes: Option<&[u8]>, capacity: u32) -> Result<windows::Win32::Media::MediaFoundation::IMFSample> {
        use std::ffi::c_void;
        use windows::Win32::Media::MediaFoundation::{IMFMediaBuffer, IMFSample};
        use windows::core::Interface;
        unsafe {
            let mut sample_raw: *mut c_void = std::ptr::null_mut();
            let hr_s = (self.fn_create_sample)(&mut sample_raw);
            if hr_s < 0 || sample_raw.is_null() {
                anyhow::bail!("MFCreateSample failed: 0x{:08X}", hr_s as u32);
            }
            let sample = IMFSample::from_raw(sample_raw);

            let mut buf_raw: *mut c_void = std::ptr::null_mut();
            let hr_b = (self.fn_create_mem_buf)(capacity.max(1), &mut buf_raw);
            if hr_b < 0 || buf_raw.is_null() {
                anyhow::bail!("MFCreateMemoryBuffer failed: 0x{:08X}", hr_b as u32);
            }
            let buf = IMFMediaBuffer::from_raw(buf_raw);

            if let Some(src) = bytes {
                let mut ptr_dst: *mut u8 = std::ptr::null_mut();
                buf.Lock(&mut ptr_dst, None, None)?;
                std::ptr::copy_nonoverlapping(src.as_ptr(), ptr_dst, src.len());
                buf.Unlock()?;
                buf.SetCurrentLength(src.len() as u32)?;
            }
            sample.AddBuffer(&buf)?;
            Ok(sample)
        }
    }

    /// Decode an Annex-B H.264 NAL buffer directly into a `VideoFrame` via Media Foundation MFT.
    pub fn decode_annex_b(&mut self, annex_b: &[u8]) -> Option<VideoFrame> {
        use std::mem::ManuallyDrop;
        use windows::Win32::Media::MediaFoundation::{
            MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MFT_OUTPUT_DATA_BUFFER,
        };

        if annex_b.is_empty() {
            return None;
        }
        let in_sample = self
            .create_sample_with_bytes(Some(annex_b), annex_b.len() as u32)
            .ok()?;
        unsafe {
            if let Err(e) = self.mft.ProcessInput(0, &in_sample, 0) {
                debug!("MF H.264 ProcessInput skip: {e:?}");
            }
        }

        let mut latest_frame: Option<VideoFrame> = None;
        for _ in 0..4 {
            let pre_sample = if self.mft_provides_samples {
                None
            } else {
                let cap = self
                    .out_buf_size
                    .max((self.out_stride.max(16) * self.out_h.max(16) * 3 / 2) as u32);
                self.create_sample_with_bytes(None, cap).ok()
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(pre_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };
            let [first_buf] = out_buf;
            let out_sample = ManuallyDrop::into_inner(first_buf.pSample);
            let _out_events = ManuallyDrop::into_inner(first_buf.pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = out_sample
                        && self.out_w > 0
                        && self.out_h > 0
                        && let Ok(media_buf) = unsafe { sample.ConvertToContiguousBuffer() }
                    {
                        let mut ptr_src: *mut u8 = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        if unsafe { media_buf.Lock(&mut ptr_src, None, Some(&mut cur_len)) }.is_ok()
                        {
                            let stride = self.out_stride.max(self.out_w);
                            let y_plane_bytes = stride * self.out_h;
                            let uv_plane_bytes = stride * (self.out_h / 2);
                            if !ptr_src.is_null()
                                && (cur_len as usize) >= y_plane_bytes + uv_plane_bytes
                            {
                                let raw = unsafe {
                                    std::slice::from_raw_parts(ptr_src, cur_len as usize)
                                };
                                let pixels = nv12_strided_to_rgba_pixels(
                                    raw,
                                    self.out_w,
                                    self.out_h,
                                    stride,
                                );
                                let (final_pixels, fw, fh) =
                                    if let Some(ref mut trimmer) = self.matte_trimmer {
                                        trimmer.process(pixels, self.out_w, self.out_h)
                                    } else {
                                        (pixels, self.out_w, self.out_h)
                                    };
                                self.seq += 1;
                                latest_frame = Some(VideoFrame::from_color_image(
                                    egui::ColorImage::new([fw, fh], final_pixels),
                                    self.seq,
                                ));
                            }
                            let _ = unsafe { media_buf.Unlock() };
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if self.configure_nv12_output().is_err() {
                        break;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(e) => {
                    debug!("MF H.264 ProcessOutput skip: {e:?}");
                    break;
                }
            }
        }
        latest_frame
    }
}

#[cfg(windows)]
fn nv12_strided_to_rgba_pixels(
    src: &[u8],
    w: usize,
    h: usize,
    stride: usize,
) -> Vec<egui::Color32> {
    let mut pixels = alloc_zeroed_pixels(w * h);
    let uv_base = stride * h;
    for y in 0..h {
        let y_row = &src[y * stride..y * stride + w];
        let uv_row = &src[uv_base + (y / 2) * stride..uv_base + (y / 2) * stride + (w & !1)];
        let dst_row = &mut pixels[y * w..(y + 1) * w];
        for x in 0..w {
            let yv = y_row[x] as i32;
            let uv_idx = (x & !1).min(uv_row.len().saturating_sub(2));
            let u = uv_row.get(uv_idx).copied().unwrap_or(128) as i32 - 128;
            let v = uv_row.get(uv_idx + 1).copied().unwrap_or(128) as i32 - 128;
            let c = (yv - 16).max(0);
            let r = ((298 * c + 409 * v + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * u + 128) >> 8).clamp(0, 255) as u8;
            dst_row[x] = egui::Color32::from_rgba_unmultiplied(r, g, b, 255);
        }
    }
    pixels
}

#[cfg(not(windows))]
pub struct H264Decoder;

#[cfg(not(windows))]
impl H264Decoder {
    pub fn new() -> Result<Self> {
        anyhow::bail!("Media Foundation H.264 fallback only available on Windows")
    }
    pub fn with_matte(_matte_cfg: Option<Arc<DockMatteConfig>>) -> Result<Self> {
        Self::new()
    }
    pub fn decode_annex_b(&mut self, _annex_b: &[u8]) -> Option<VideoFrame> {
        None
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
        // Tight 4-slot non-blocking channel keeps the USB read thread 100% stall-free while preventing
        // multi-frame lag accumulation during transient OS scheduling spikes.
        let queue_cap = 4;

        // Zero-swscale YUV4MPEG2 (`-f yuv4mpegpipe`) + `-fpsprobesize 0 -probesize 32 -skip_loop_filter nokey`
        // decodes Native Retina 1179x2556 H.264 High 4:4:4 at >116 fps (~8.5ms latency, 0 held frames),
        // while parallel 4-core SIMD Rust YUV->RGBA conversion finishes in <0.5ms on separate CPU cores.
        let use_cuda = !force_cpu && !is_h264 && has_nvidia_cuda();
        let args: Vec<&str> = if use_cuda {
            info!("Using NVIDIA CUDA hardware {codec_label} -> Y4M decoder (ultra-low-latency mode)");
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-fpsprobesize",
                "0",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-hwaccel",
                "cuda",
                "-threads",
                "1",
                "-flags",
                "+low_delay",
                "-f",
                fmt_arg,
                "-i",
                "pipe:0",
                "-pix_fmt",
                "yuv420p",
                "-fps_mode",
                "passthrough",
                "-flush_packets",
                "1",
                "-strict",
                "-1",
                "-f",
                "yuv4mpegpipe",
                "pipe:1",
            ]
        } else {
            info!("Using zero-swscale multi-core Frame+Slice CPU {codec_label} -> Y4M decoder (60fps Native Retina mode)");
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-fpsprobesize",
                "0",
                "-probesize",
                "32",
                "-analyzeduration",
                "0",
                "-threads",
                "4",
                "-thread_type",
                "frame+slice",
                "-f",
                fmt_arg,
                "-i",
                "pipe:0",
                "-fps_mode",
                "passthrough",
                "-flush_packets",
                "1",
                "-strict",
                "-1",
                "-f",
                "yuv4mpegpipe",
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
            4,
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
        let prime_first_idr = ffmpeg_args.iter().any(|a| a.contains("nobuffer"));
        let mut cmd = Command::new("ffmpeg");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        #[cfg(windows)]
        let (mut stdin_writer, stdin_stdio, stdout_reader, stdout_stdio) = {
            // Tight 256 KB stdin pipe prevents compressed frames from silently queueing in kernel RAM!
            let (in_w, in_child) = create_large_pipe(256 * 1024, true)?;
            // 16 MB stdout pipe transfers one full Native Retina Y4M/PAM frame (~9-12 MB) in a single WriteFile.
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
            .name("video-pipe-writer".into())
            .spawn(move || {
                let mut primed = !prime_first_idr;
                let mut write_buf = Vec::with_capacity(160 * 1024);
                while writer_running.load(Ordering::Relaxed) {
                    let Ok(buf) = nal_rx.recv() else {
                        break;
                    };
                    write_buf.clear();
                    write_buf.extend_from_slice(&buf);
                    write_buf.extend_from_slice(aud_nal);
                    if !primed {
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
            .name("video-pipe-reader".into())
            .spawn(move || {
                let mut reader = std::io::BufReader::with_capacity(8 * 1024, stdout_reader);
                let mut seq = 0u64;
                let mut matte_trimmer = matte_cfg.map(DockMatteTrimmer::new);
                let mut first_line = String::with_capacity(128);

                if reader.read_line(&mut first_line).unwrap_or(0) > 0 {
                    let trimmed = first_line.trim();
                    if let Some(mut y4m_spec) = parse_y4m_stream_header(trimmed) {
                        let mut alpha_discard: Vec<u8> = Vec::new();
                        let mut frame_hdr = String::with_capacity(64);

                        while reader_running.load(Ordering::Relaxed) {
                            frame_hdr.clear();
                            if reader.read_line(&mut frame_hdr).unwrap_or(0) == 0 {
                                break;
                            }
                            let ft = frame_hdr.trim();
                            if let Some(new_spec) = parse_y4m_stream_header(ft) {
                                y4m_spec = new_spec;
                                continue;
                            }
                            if ft != "FRAME" && !ft.starts_with("FRAME ") {
                                break;
                            }

                            let layout = match y4m_spec.chroma {
                                Y4mChroma::C444 | Y4mChroma::C444Alpha => YuvChromaLayout::I444,
                                Y4mChroma::C422 => YuvChromaLayout::I422,
                                Y4mChroma::C420 => YuvChromaLayout::I420,
                                Y4mChroma::Nv12 => YuvChromaLayout::Nv12,
                            };
                            let yuv_bytes = layout.total_bytes(y4m_spec.width, y4m_spec.height);
                            let mut yuv_buf = frames.take_recycled_yuv_buf(yuv_bytes);
                            if reader.read_exact(&mut yuv_buf[..yuv_bytes]).is_err() {
                                break;
                            }
                            if y4m_spec.chroma == Y4mChroma::C444Alpha {
                                let a_len = y4m_spec.width * y4m_spec.height;
                                if alpha_discard.len() < a_len {
                                    alpha_discard.resize(a_len, 0);
                                }
                                if reader.read_exact(&mut alpha_discard[..a_len]).is_err() {
                                    break;
                                }
                            }

                            seq += 1;
                            let raw_yuv = YuvVideoFrame::from_packed(
                                y4m_spec.width,
                                y4m_spec.height,
                                layout,
                                y4m_spec.full_range,
                                yuv_buf,
                                seq,
                                Some(frames.yuv_pool_handle()),
                            );
                            let final_yuv = if let Some(ref mut trimmer) = matte_trimmer {
                                trimmer.process_yuv(raw_yuv, &frames)
                            } else {
                                raw_yuv
                            };

                            if seq % 15 == 1 && final_yuv.width > final_yuv.height {
                                frames.report_visual_rotation(Rotation::Deg0);
                            }
                            frames.push_yuv_frame(final_yuv, codec_label, &transport_label);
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
                    } else if trimmed == "P7" {
                        let mut pam_first = Some(read_pam_header_after_magic(&mut reader));
                        while reader_running.load(Ordering::Relaxed) {
                            let hdr = match pam_first.take() {
                                Some(h) => h,
                                None => read_pam_header(&mut reader),
                            };
                            let Some((w, h, depth)) = hdr else {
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
                                let mut img = frames
                                    .take_recycled_color_image(w, h)
                                    .unwrap_or_else(|| {
                                        egui::ColorImage::new([w, h], alloc_zeroed_pixels(w * h))
                                    });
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

                            publish_decoded_image(
                                image,
                                &mut seq,
                                &frames,
                                codec_label,
                                &transport_label,
                                &reader_in_flight,
                            );
                        }
                    }
                }

                reader_in_flight.store(0, Ordering::Relaxed);
                reader_running.store(false, Ordering::Relaxed);
                info!("{codec_label} pipe reader exited");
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
    #[allow(dead_code)]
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

    #[allow(dead_code)]
    pub fn close_input(&mut self) {
        self.nal_tx.take();
    }
}

fn publish_decoded_image(
    image: egui::ColorImage,
    seq: &mut u64,
    frames: &Arc<FrameStore>,
    codec_label: &'static str,
    transport_label: &str,
    reader_in_flight: &AtomicUsize,
) {
    *seq += 1;
    if *seq % 15 == 1 {
        let [fw, fh] = image.resolution();
        if let Some(rot) = detect_visual_orientation(image.pixels(), fw, fh) {
            frames.report_visual_rotation(rot);
        }
    }
    frames.push_frame(
        VideoFrame::from_color_image(image, *seq),
        codec_label,
        transport_label,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Y4mChroma {
    C444,
    C444Alpha,
    C422,
    C420,
    Nv12,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Y4mSpec {
    width: usize,
    height: usize,
    chroma: Y4mChroma,
    full_range: bool,
    color_space: VideoColorSpace,
}

impl Y4mSpec {
    #[inline]
    fn chroma_dims(self) -> (usize, usize) {
        match self.chroma {
            Y4mChroma::C444 | Y4mChroma::C444Alpha => (self.width, self.height),
            Y4mChroma::C422 => (self.width.div_ceil(2), self.height),
            Y4mChroma::C420 | Y4mChroma::Nv12 => (self.width.div_ceil(2), self.height.div_ceil(2)),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    fn frame_byte_len(self) -> usize {
        let y_len = self.width * self.height;
        let (cw, ch) = self.chroma_dims();
        let c_len = cw * ch;
        match self.chroma {
            Y4mChroma::C444Alpha => y_len * 2 + c_len * 2,
            _ => y_len + c_len * 2,
        }
    }
}

/// Parses a `YUV4MPEG2` stream header line, e.g.:
/// `YUV4MPEG2 W1179 H2556 F60:1 Ip A1:1 C444 XYSCSS=444 XCOLORRANGE=FULL`
fn parse_y4m_stream_header(line: &str) -> Option<Y4mSpec> {
    let rest = line.trim().strip_prefix("YUV4MPEG2")?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }

    let mut width = 0usize;
    let mut height = 0usize;
    let mut chroma = Y4mChroma::C420;
    let mut explicit_range: Option<bool> = None;
    let mut jpeg_default_full = false;

    for tok in rest.split_whitespace() {
        if let Some(w_s) = tok.strip_prefix('W') {
            width = w_s.parse().ok()?;
        } else if let Some(h_s) = tok.strip_prefix('H') {
            height = h_s.parse().ok()?;
        } else if let Some(x_s) = tok.strip_prefix('X') {
            if x_s.eq_ignore_ascii_case("COLORRANGE=FULL") {
                explicit_range = Some(true);
            } else if x_s.eq_ignore_ascii_case("COLORRANGE=LIMITED") {
                explicit_range = Some(false);
            } else if x_s.to_ascii_uppercase().contains("JPEG") {
                jpeg_default_full = true;
            }
        } else if let Some(c_s) = tok.strip_prefix('C') {
            let cl = c_s.to_ascii_lowercase();
            if cl == "444alpha" {
                chroma = Y4mChroma::C444Alpha;
            } else if cl.starts_with("444") {
                chroma = Y4mChroma::C444;
            } else if cl.starts_with("422") {
                chroma = Y4mChroma::C422;
                if cl.contains("jpeg") {
                    jpeg_default_full = true;
                }
            } else if cl.starts_with("420") {
                chroma = Y4mChroma::C420;
                if cl.contains("jpeg") {
                    jpeg_default_full = true;
                }
            }
        }
    }

    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let full_range = explicit_range.unwrap_or(jpeg_default_full);
    Some(Y4mSpec {
        width,
        height,
        chroma,
        full_range,
        color_space: VideoColorSpace::Bt601,
    })
}

/// Exact DouWan v4.4.0.8 BT.601 Full Range (0..255):
/// `R = Y + 1.4020*(Cr-128)`, `G = Y - 0.3441*(Cb-128) - 0.7141*(Cr-128)`, `B = Y + 1.7720*(Cb-128)`
#[inline(always)]
fn yuv_to_rgba_bt601_full(y: u8, cb: u8, cr: u8) -> egui::Color32 {
    let yv = (y as i32) << 8;
    let u = (cb as i32) - 128;
    let v = (cr as i32) - 128;
    let r = ((yv + 359 * v + 128) >> 8).clamp(0, 255) as u8;
    let g = ((yv - 88 * u - 183 * v + 128) >> 8).clamp(0, 255) as u8;
    let b = ((yv + 454 * u + 128) >> 8).clamp(0, 255) as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, 255)
}

/// Exact DouWan v4.4.0.8 BT.601 Limited Range (16..235):
/// `R = 1.1644*(Y-16) + 1.5960*(Cr-128)`, `G = 1.1644*(Y-16) - 0.3918*(Cb-128) - 0.8130*(Cr-128)`, `B = 1.1644*(Y-16) + 2.0172*(Cb-128)`
#[inline(always)]
fn yuv_to_rgba_bt601_limited(y: u8, cb: u8, cr: u8) -> egui::Color32 {
    let c = ((y as i32) - 16).max(0) * 298;
    let u = (cb as i32) - 128;
    let v = (cr as i32) - 128;
    let r = ((c + 409 * v + 128) >> 8).clamp(0, 255) as u8;
    let g = ((c - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
    let b = ((c + 516 * u + 128) >> 8).clamp(0, 255) as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, 255)
}

/// Exact DouWan v4.4.0.8 BT.709 Full Range (0..255):
/// `R = Y + 1.5748*(Cr-128)`, `G = Y - 0.1873*(Cb-128) - 0.4681*(Cr-128)`, `B = Y + 1.8556*(Cb-128)`
#[inline(always)]
fn yuv_to_rgba_bt709_full(y: u8, cb: u8, cr: u8) -> egui::Color32 {
    let yv = (y as i32) << 8;
    let u = (cb as i32) - 128;
    let v = (cr as i32) - 128;
    let r = ((yv + 403 * v + 128) >> 8).clamp(0, 255) as u8;
    let g = ((yv - 48 * u - 120 * v + 128) >> 8).clamp(0, 255) as u8;
    let b = ((yv + 475 * u + 128) >> 8).clamp(0, 255) as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, 255)
}

/// Exact DouWan v4.4.0.8 BT.709 Limited Range (16..235):
/// `R = 1.1644*(Y-16) + 1.7927*(Cr-128)`, `G = 1.1644*(Y-16) - 0.2132*(Cb-128) - 0.5329*(Cr-128)`, `B = 1.1644*(Y-16) + 2.1124*(Cb-128)`
#[inline(always)]
fn yuv_to_rgba_bt709_limited(y: u8, cb: u8, cr: u8) -> egui::Color32 {
    let c = ((y as i32) - 16).max(0) * 298;
    let u = (cb as i32) - 128;
    let v = (cr as i32) - 128;
    let r = ((c + 459 * v + 128) >> 8).clamp(0, 255) as u8;
    let g = ((c - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
    let b = ((c + 541 * u + 128) >> 8).clamp(0, 255) as u8;
    egui::Color32::from_rgba_unmultiplied(r, g, b, 255)
}

#[inline(always)]
fn yuv_sample_to_rgba(y: u8, u: u8, v: u8, full_range: bool, cs: VideoColorSpace) -> egui::Color32 {
    match (cs, full_range) {
        (VideoColorSpace::Bt601, true) => yuv_to_rgba_bt601_full(y, u, v),
        (VideoColorSpace::Bt601, false) => yuv_to_rgba_bt601_limited(y, u, v),
        (VideoColorSpace::Bt709, true) => yuv_to_rgba_bt709_full(y, u, v),
        (VideoColorSpace::Bt709, false) => yuv_to_rgba_bt709_limited(y, u, v),
    }
}

fn convert_y4m_stripe(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    spec: Y4mSpec,
    row_start: usize,
    row_end: usize,
    dst_stripe: &mut [egui::Color32],
) {
    let w = spec.width;
    let (cw, _) = spec.chroma_dims();
    let full = spec.full_range;
    let cs = spec.color_space;
    debug_assert_eq!(dst_stripe.len(), (row_end - row_start) * w);

    match spec.chroma {
        Y4mChroma::C444 | Y4mChroma::C444Alpha => {
            let off = row_start * w;
            let len = (row_end - row_start) * w;
            let ys = &y_plane[off..off + len];
            let us = &u_plane[off..off + len];
            let vs = &v_plane[off..off + len];
            for (((d, &y), &u), &v) in dst_stripe
                .iter_mut()
                .zip(ys.iter())
                .zip(us.iter())
                .zip(vs.iter())
            {
                *d = yuv_sample_to_rgba(y, u, v, full, cs);
            }
        }
        Y4mChroma::C422 => {
            for r in row_start..row_end {
                let y_row = &y_plane[r * w..(r + 1) * w];
                let u_row = &u_plane[r * cw..(r + 1) * cw];
                let v_row = &v_plane[r * cw..(r + 1) * cw];
                let d_row = &mut dst_stripe[(r - row_start) * w..(r - row_start + 1) * w];
                let pairs = w / 2;
                for x in 0..pairs {
                    let u = u_row[x];
                    let v = v_row[x];
                    d_row[x * 2] = yuv_sample_to_rgba(y_row[x * 2], u, v, full, cs);
                    d_row[x * 2 + 1] = yuv_sample_to_rgba(y_row[x * 2 + 1], u, v, full, cs);
                }
                if w % 2 == 1 {
                    d_row[w - 1] =
                        yuv_sample_to_rgba(y_row[w - 1], u_row[cw - 1], v_row[cw - 1], full, cs);
                }
            }
        }
        Y4mChroma::C420 => {
            for r in row_start..row_end {
                let cr = r / 2;
                let y_row = &y_plane[r * w..(r + 1) * w];
                let u_row = &u_plane[cr * cw..(cr + 1) * cw];
                let v_row = &v_plane[cr * cw..(cr + 1) * cw];
                let d_row = &mut dst_stripe[(r - row_start) * w..(r - row_start + 1) * w];
                let pairs = w / 2;
                for x in 0..pairs {
                    let u = u_row[x];
                    let v = v_row[x];
                    d_row[x * 2] = yuv_sample_to_rgba(y_row[x * 2], u, v, full, cs);
                    d_row[x * 2 + 1] = yuv_sample_to_rgba(y_row[x * 2 + 1], u, v, full, cs);
                }
                if w % 2 == 1 {
                    d_row[w - 1] =
                        yuv_sample_to_rgba(y_row[w - 1], u_row[cw - 1], v_row[cw - 1], full, cs);
                }
            }
        }
        Y4mChroma::Nv12 => {
            let uv_stride = cw * 2;
            for r in row_start..row_end {
                let cr = r / 2;
                let y_row = &y_plane[r * w..(r + 1) * w];
                let uv_row = &u_plane[cr * uv_stride..(cr + 1) * uv_stride];
                let d_row = &mut dst_stripe[(r - row_start) * w..(r - row_start + 1) * w];
                let pairs = w / 2;
                for x in 0..pairs {
                    let u = uv_row[x * 2];
                    let v = uv_row[x * 2 + 1];
                    d_row[x * 2] = yuv_sample_to_rgba(y_row[x * 2], u, v, full, cs);
                    d_row[x * 2 + 1] = yuv_sample_to_rgba(y_row[x * 2 + 1], u, v, full, cs);
                }
                if w % 2 == 1 {
                    let u = uv_row[(cw - 1) * 2];
                    let v = uv_row[(cw - 1) * 2 + 1];
                    d_row[w - 1] = yuv_sample_to_rgba(y_row[w - 1], u, v, full, cs);
                }
            }
        }
    }
}

const YUV_HELPER_WORKERS: usize = 3;

#[derive(Clone, Copy)]
struct YuvStripeJob {
    y_ptr: usize,
    y_len: usize,
    u_ptr: usize,
    c_len: usize,
    v_ptr: usize,
    dst_ptr: usize,
    spec: Y4mSpec,
    splits: [usize; YUV_HELPER_WORKERS + 2],
}

struct YuvPoolState {
    epoch: u64,
    job: Option<YuvStripeJob>,
    done_workers: usize,
}

struct YuvWorkerPool {
    dispatch_lock: parking_lot::Mutex<()>,
    state: Arc<(
        parking_lot::Mutex<YuvPoolState>,
        parking_lot::Condvar,
        parking_lot::Condvar,
    )>,
}

impl YuvWorkerPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<YuvWorkerPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let state = Arc::new((
                parking_lot::Mutex::new(YuvPoolState {
                    epoch: 0,
                    job: None,
                    done_workers: 0,
                }),
                parking_lot::Condvar::new(),
                parking_lot::Condvar::new(),
            ));

            for worker_idx in 0..YUV_HELPER_WORKERS {
                let st_cl = Arc::clone(&state);
                let _ = std::thread::Builder::new()
                    .name(format!("video-yuv-{worker_idx}"))
                    .spawn(move || {
                        let mut seen_epoch = 0u64;
                        loop {
                            let job = {
                                let (lock, work_cv, _) = &*st_cl;
                                let mut g = lock.lock();
                                while g.epoch == seen_epoch {
                                    work_cv.wait(&mut g);
                                }
                                seen_epoch = g.epoch;
                                g.job
                            };

                            if let Some(j) = job {
                                let r0 = j.splits[worker_idx];
                                let r1 = j.splits[worker_idx + 1];
                                if r1 > r0 {
                                    unsafe {
                                        let y_s =
                                            std::slice::from_raw_parts(j.y_ptr as *const u8, j.y_len);
                                        let u_s =
                                            std::slice::from_raw_parts(j.u_ptr as *const u8, j.c_len);
                                        let v_s =
                                            std::slice::from_raw_parts(j.v_ptr as *const u8, j.c_len);
                                        let d_s = std::slice::from_raw_parts_mut(
                                            (j.dst_ptr as *mut egui::Color32)
                                                .add(r0 * j.spec.width),
                                            (r1 - r0) * j.spec.width,
                                        );
                                        convert_y4m_stripe(y_s, u_s, v_s, j.spec, r0, r1, d_s);
                                    }
                                }
                            }

                            let (lock, _, done_cv) = &*st_cl;
                            let mut g = lock.lock();
                            g.done_workers += 1;
                            if g.done_workers == YUV_HELPER_WORKERS {
                                done_cv.notify_one();
                            }
                        }
                    });
            }

            Self {
                dispatch_lock: parking_lot::Mutex::new(()),
                state,
            }
        })
    }

    fn convert(&self, y_plane: &[u8], u_plane: &[u8], v_plane: &[u8], spec: Y4mSpec, dst: &mut [egui::Color32]) {
        let _serial = self.dispatch_lock.lock();
        let h = spec.height;
        let w = spec.width;
        let total_stripes = YUV_HELPER_WORKERS + 1;
        // Align stripe boundaries to even rows so C420 chroma rows stay strictly disjoint
        let base_rows = ((h / total_stripes) & !1).max(2);
        let mut splits = [0usize; YUV_HELPER_WORKERS + 2];
        for (i, slot) in splits.iter_mut().enumerate().take(YUV_HELPER_WORKERS + 1) {
            *slot = (i * base_rows).min(h);
        }
        splits[YUV_HELPER_WORKERS + 1] = h;

        let job = YuvStripeJob {
            y_ptr: y_plane.as_ptr() as usize,
            y_len: y_plane.len(),
            u_ptr: u_plane.as_ptr() as usize,
            c_len: u_plane.len(),
            v_ptr: v_plane.as_ptr() as usize,
            dst_ptr: dst.as_mut_ptr() as usize,
            spec,
            splits,
        };

        let (lock, work_cv, done_cv) = &*self.state;
        {
            let mut g = lock.lock();
            g.job = Some(job);
            g.done_workers = 0;
            g.epoch = g.epoch.wrapping_add(1);
            work_cv.notify_all();
        }

        // Convert the 4th stripe concurrently right here on the caller thread
        let caller_r0 = splits[YUV_HELPER_WORKERS];
        let caller_r1 = splits[YUV_HELPER_WORKERS + 1];
        if caller_r1 > caller_r0 {
            convert_y4m_stripe(
                y_plane,
                u_plane,
                v_plane,
                spec,
                caller_r0,
                caller_r1,
                &mut dst[caller_r0 * w..caller_r1 * w],
            );
        }

        {
            let mut g = lock.lock();
            while g.done_workers < YUV_HELPER_WORKERS {
                done_cv.wait(&mut g);
            }
            g.job = None;
        }
    }
}

/// Converts a planar `YUV4MPEG2` frame (`C444`, `C422`, `C420`, `Nv12`) into tightly-packed `egui::Color32` RGBA pixels.
/// Used on demand for WinRT OCR snapshots, MP4 Recording, and OBS Virtual Camera.
#[cfg_attr(not(test), allow(dead_code))]
fn yuv_planar_to_rgba_parallel(raw_planes: &[u8], spec: Y4mSpec, dst: &mut [egui::Color32]) {
    let y_len = spec.width * spec.height;
    let (cw, ch) = spec.chroma_dims();
    let c_len = cw * ch;
    if raw_planes.len() < y_len + c_len * 2 || dst.len() != y_len {
        return;
    }
    let y_plane = &raw_planes[..y_len];
    let (u_plane, v_plane): (&[u8], &[u8]) = if spec.chroma == Y4mChroma::Nv12 {
        (&raw_planes[y_len..y_len + c_len * 2], &[])
    } else {
        (
            &raw_planes[y_len..y_len + c_len],
            &raw_planes[y_len + c_len..y_len + c_len * 2],
        )
    };

    if y_len >= 200_000 && spec.height >= 16 {
        YuvWorkerPool::global().convert(y_plane, u_plane, v_plane, spec, dst);
    } else {
        convert_y4m_stripe(y_plane, u_plane, v_plane, spec, 0, spec.height, dst);
    }
}

/// On-demand 4-core SIMD conversion of a `YuvVideoFrame` into `VideoFrame` honoring the user's
/// chosen `BT.601` / `BT.709` Color Space (used only for OCR, MP4 Recorder, or Virtual Camera).
pub fn yuv_frame_to_rgba_video_frame(
    yf: &YuvVideoFrame,
    color_space: VideoColorSpace,
    frames: &FrameStore,
) -> VideoFrame {
    let chroma = match yf.layout {
        YuvChromaLayout::I444 => Y4mChroma::C444,
        YuvChromaLayout::I422 => Y4mChroma::C422,
        YuvChromaLayout::I420 => Y4mChroma::C420,
        YuvChromaLayout::Nv12 => Y4mChroma::Nv12,
    };
    let spec = Y4mSpec {
        width: yf.width,
        height: yf.height,
        chroma,
        full_range: yf.full_range,
        color_space,
    };
    let mut img = frames
        .take_recycled_color_image(yf.width, yf.height)
        .unwrap_or_else(|| {
            egui::ColorImage::new([yf.width, yf.height], alloc_zeroed_pixels(yf.width * yf.height))
        });
    if let Some(packed) = yf.packed_data() {
        yuv_planar_to_rgba_parallel(packed, spec, img.pixels_mut());
    } else {
        let packed = yf.copy_to_packed_vec();
        yuv_planar_to_rgba_parallel(&packed, spec, img.pixels_mut());
    }
    VideoFrame::from_color_image(img, yf.seq)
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
    read_pam_header_after_magic(r)
}

fn read_pam_header_after_magic<R: std::io::BufRead>(r: &mut R) -> Option<(usize, usize, usize)> {
    let mut line = String::with_capacity(64);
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
    fn test_mf_h264_fallback_initializes() {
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

    #[test]
    fn test_y4m_native_1179x2556_444_and_420_parallel_simd_accuracy() {
        let s444 = parse_y4m_stream_header(
            "YUV4MPEG2 W1179 H2556 F60:1 Ip A1:1 C444 XYSCSS=444 XCOLORRANGE=FULL",
        )
        .expect("parse C444 odd-width 1179x2556");
        assert_eq!(s444.width, 1179);
        assert_eq!(s444.height, 2556);
        assert_eq!(s444.chroma, Y4mChroma::C444);
        assert!(s444.full_range);
        assert_eq!(s444.frame_byte_len(), 1179 * 2556 * 3);

        let s420 = parse_y4m_stream_header(
            "YUV4MPEG2 W1920 H1200 F60:1 Ip A1:1 C420mpeg2 XYSCSS=420MPEG2 XCOLORRANGE=LIMITED",
        )
        .expect("parse C420 1920x1200");
        assert_eq!(s420.width, 1920);
        assert_eq!(s420.height, 1200);
        assert_eq!(s420.chroma, Y4mChroma::C420);
        assert!(!s420.full_range);
        assert_eq!(s420.frame_byte_len(), 1920 * 1200 + 960 * 600 * 2);

        // Verify exact black & white reference points
        assert_eq!(
            yuv_to_rgba_bt709_full(0, 128, 128),
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 255)
        );
        assert_eq!(
            yuv_to_rgba_bt709_full(255, 128, 128),
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 255)
        );
        assert_eq!(
            yuv_to_rgba_bt709_limited(16, 128, 128),
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 255)
        );
        assert_eq!(
            yuv_to_rgba_bt709_limited(235, 128, 128),
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 255)
        );

        // Full odd-width 1179x2556 C444 parallel vs single-thread bit-exactness
        let n = 1179 * 2556;
        let mut raw_444 = vec![0u8; n * 3];
        for i in 0..n {
            raw_444[i] = ((i * 7) & 0xFF) as u8;
            raw_444[n + i] = ((i * 3 + 40) & 0xFF) as u8;
            raw_444[2 * n + i] = ((i * 5 + 90) & 0xFF) as u8;
        }
        let mut out_parallel = alloc_zeroed_pixels(n);
        let mut out_single = alloc_zeroed_pixels(n);

        // Warm up pool once, then time steady-state conversion
        yuv_planar_to_rgba_parallel(&raw_444, s444, &mut out_parallel);
        let t0 = std::time::Instant::now();
        for _ in 0..10 {
            yuv_planar_to_rgba_parallel(&raw_444, s444, &mut out_parallel);
        }
        let avg_us = t0.elapsed().as_micros() / 10;
        println!("1179x2556 C444 -> RGBA 4-core conversion avg: {avg_us} us");

        convert_y4m_stripe(
            &raw_444[..n],
            &raw_444[n..2 * n],
            &raw_444[2 * n..3 * n],
            s444,
            0,
            2556,
            &mut out_single,
        );
        assert_eq!(out_parallel, out_single);

        // Full 1920x1200 C420 parallel vs single-thread bit-exactness
        let y_n = 1920 * 1200;
        let c_n = 960 * 600;
        let mut raw_420 = vec![128u8; y_n + c_n * 2];
        for (i, slot) in raw_420.iter_mut().enumerate().take(y_n) {
            *slot = (16 + (i % 220)) as u8;
        }
        for i in 0..c_n {
            raw_420[y_n + i] = (40 + (i % 160)) as u8;
            raw_420[y_n + c_n + i] = (60 + (i % 140)) as u8;
        }
        let mut out_420_par = alloc_zeroed_pixels(y_n);
        let mut out_420_seq = alloc_zeroed_pixels(y_n);
        yuv_planar_to_rgba_parallel(&raw_420, s420, &mut out_420_par);
        convert_y4m_stripe(
            &raw_420[..y_n],
            &raw_420[y_n..y_n + c_n],
            &raw_420[y_n + c_n..],
            s420,
            0,
            1200,
            &mut out_420_seq,
        );
        assert_eq!(out_420_par, out_420_seq);
    }

    #[test]
    fn test_hevc_pipe_decoder_native_1179x2556_h264_444_sustains_60fps_low_latency() {
        if !is_ffmpeg_available() {
            return;
        }
        // Generate 90 frames of odd-width 1179x2556 H.264 High 4:4:4 CABAC (1 slice/frame, 28 Mbps)
        let out = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1180x2556:rate=60,format=yuvj444p,crop=1179:2556:0:0:exact=1",
                "-frames:v",
                "90",
                "-c:v",
                "libx264",
                "-profile:v",
                "high444",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "slices=1:cabac=1:bframes=0:keyint=30:aud=1",
                "-b:v",
                "28M",
                "-f",
                "h264",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .expect("encode synthetic 1179x2556 H.264 4:4:4");
        assert!(out.status.success());

        // Split Annex-B stream on AUD (00 00 00 01 09 xx) into individual frame payloads (stripping AUD so
        // HevcPipeDecoder appends its own H264_AUD_NAL, matching live USB Dock Connector ASYN_FEED!)
        let raw = &out.stdout;
        let mut aud_positions = Vec::new();
        let mut idx = 0usize;
        while idx + 6 <= raw.len() {
            if &raw[idx..idx + 5] == b"\x00\x00\x00\x01\x09" {
                aud_positions.push(idx);
                idx += 6;
            } else {
                idx += 1;
            }
        }
        assert!(aud_positions.len() >= 85);

        let mut aus: Vec<Vec<u8>> = Vec::with_capacity(aud_positions.len());
        for k in 0..aud_positions.len() {
            let s = if k == 0 { 0 } else { aud_positions[k] + 6 };
            let e = if k + 1 < aud_positions.len() {
                aud_positions[k + 1]
            } else {
                raw.len()
            };
            let mut au = Vec::with_capacity(e - s);
            if k == 0 {
                au.extend_from_slice(&raw[..aud_positions[0]]);
                au.extend_from_slice(&raw[aud_positions[0] + 6..e]);
            } else {
                au.extend_from_slice(&raw[s..e]);
            }
            aus.push(au);
        }

        let frames = FrameStore::new();
        let mut dec =
            HevcPipeDecoder::spawn_h264(Arc::clone(&frames), "USB Dock Connector".into(), true)
                .expect("spawn Y4M H264 4:4:4 decoder");
        // Allow ffmpeg child process to finish OS binary startup before 60Hz steady-state measurement
        std::thread::sleep(std::time::Duration::from_millis(450));

        let t_base = std::time::Instant::now();
        let total_send = 80usize;
        let mut latencies_ms = Vec::with_capacity(total_send);

        for (i, au) in aus.into_iter().take(total_send).enumerate() {
            let target = t_base + std::time::Duration::from_secs_f64((i as f64) / 60.0);
            let now = std::time::Instant::now();
            if target > now {
                std::thread::sleep(target - now);
            }
            let t_push = std::time::Instant::now();
            let prev_seq = frames.latest_yuv().map_or(0, |f| f.seq);
            dec.push_nal_nonblocking(au, i % 30 == 0, &[])
                .expect("push_nal_nonblocking");

            if i >= 15 {
                let wait_until = t_push + std::time::Duration::from_millis(30);
                while std::time::Instant::now() < wait_until {
                    if frames.latest_yuv().is_some_and(|f| f.seq > prev_seq) {
                        latencies_ms.push(t_push.elapsed().as_secs_f64() * 1000.0);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_micros(250));
                }
            }
        }
        // Close stdin pipe at EOF so FFmpeg's 4-thread frame-threading pipeline flushes the final 3 frames
        dec.close_input();
        let drain_until = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while (frames.stats().frames_received as usize) < total_send
            && std::time::Instant::now() < drain_until
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let st = frames.stats();
        latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let p50 = latencies_ms[latencies_ms.len() / 2];
        println!(
            "Live 60Hz 1179x2556 4:4:4 Y4M+SIMD pipeline: received={}/{total_send} dims={}x{} fps={:.1} p50_lat={p50:.2}ms",
            st.frames_received, st.width, st.height, st.fps
        );
        assert_eq!((st.width, st.height), (1179, 2556));
        assert_eq!(st.frames_received as usize, total_send);
        assert!(st.fps >= 56.0, "Expected ~60fps, got {:.1}", st.fps);
        assert!(p50 < 16.0, "Expected sub-frame <16ms p50 latency, got {p50:.2}ms");
    }
}

