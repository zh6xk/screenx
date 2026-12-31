#![allow(dead_code)]

use std::f32::consts::TAU;
use std::sync::Arc;

use egui::{
    Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Layout,
    Margin, Mesh, Pos2, Rect, Response, RichText, Sense, Shadow, Shape, Stroke, StrokeKind, Ui,
    Vec2, Visuals,
};

use crate::state::{DisplaySettings, GlassStyle};

/// Layer 1: Primitive Design Tokens (4/8px spatial rhythm, squircle radii, desktop typography).
pub mod tokens {
    pub mod space {
        pub const XS: f32 = 4.0;
        pub const SM: f32 = 8.0;
        pub const MD: f32 = 12.0;
        pub const LG: f32 = 16.0;
        pub const XL: f32 = 22.0;
    }

    pub mod radius {
        pub const SM: u8 = 6;
        pub const MD: u8 = 8;
        pub const LG: u8 = 10;
        pub const CARD: u8 = 12;
        pub const HERO: u8 = 16;
        pub const PILL: u8 = 18;
    }

    pub mod text {
        pub const MICRO: f32 = 10.5;
        pub const CAPTION: f32 = 11.5;
        pub const BODY: f32 = 12.5;
        pub const LABEL: f32 = 13.0;
        pub const SECTION: f32 = 14.0;
        pub const TITLE: f32 = 15.5;
        pub const HEADING: f32 = 17.5;
        pub const KPI: f32 = 22.0;
    }

    pub mod layout {
        pub const SIDEBAR_W: f32 = 238.0;
        pub const SIDEBAR_RAIL_W: f32 = 74.0;
        pub const TOPBAR_H: f32 = 38.0;
        pub const INSPECTOR_W: f32 = 312.0;
        pub const DOCK_H: f32 = 44.0;
        pub const DOCK_CLEARANCE: f32 = 66.0;
    }
}

/// Installs native Windows geometric UI fonts (Segoe UI Regular + Semibold) with zero bundled font bloat.
/// Reuses the single loaded Regular font for Monospace fallback so no extra font atlas is allocated in RAM.
pub fn install_system_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::empty();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let fonts_dir = std::path::Path::new(&windir).join("Fonts");

    let regular_bytes = ["segoeui.ttf", "arial.ttf", "tahoma.ttf"]
        .into_iter()
        .find_map(|name| std::fs::read(fonts_dir.join(name)).ok());

    if let Some(bytes) = regular_bytes {
        fonts.font_data.insert(
            "segoe_regular".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
    }

    let semibold_bytes = ["seguisb.ttf", "segoeuib.ttf", "arialbd.ttf"]
        .into_iter()
        .find_map(|name| std::fs::read(fonts_dir.join(name)).ok());

    let mut semibold_chain = Vec::with_capacity(2);
    if let Some(bytes) = semibold_bytes {
        fonts.font_data.insert(
            "segoe_semibold".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        semibold_chain.push("segoe_semibold".to_owned());
    }

    if fonts.font_data.contains_key("segoe_regular") {
        fonts.families.insert(
            FontFamily::Proportional,
            vec!["segoe_regular".to_owned()],
        );
        fonts
            .families
            .insert(FontFamily::Monospace, vec!["segoe_regular".to_owned()]);
        semibold_chain.push("segoe_regular".to_owned());
    } else if !semibold_chain.is_empty() {
        fonts
            .families
            .insert(FontFamily::Proportional, semibold_chain.clone());
        fonts
            .families
            .insert(FontFamily::Monospace, semibold_chain.clone());
    }

    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), semibold_chain);

    ctx.set_fonts(fonts);
}

pub fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn semibold(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, semibold_family()))
        .color(color)
}

/// Layer 2: Semantic Ceramic & Frosted Bento Palette (Light default + Dark counterpart).
#[derive(Clone, Copy)]
pub struct MacPalette {
    pub dark_mode: bool,

    // Layered surfaces
    pub window_bg: Color32,
    pub sidebar_bg: Color32,
    pub sidebar_border: Color32,
    pub topbar_bg: Color32,
    pub surface_bg: Color32,
    pub card_bg: Color32,
    pub subcard_bg: Color32,
    pub control_bg: Color32,
    pub control_hover: Color32,
    pub pill_bg: Color32,

    // Soft pastel & hero gradient tokens
    pub hero_grad_start: Color32,
    pub hero_grad_end: Color32,
    pub hero_wave_a: Color32,
    pub hero_wave_b: Color32,
    pub pastel_mint_top: Color32,
    pub pastel_mint_bottom: Color32,
    pub pastel_lavender_tl: Color32,
    pub pastel_lavender_br: Color32,

    // High-contrast tactile obsidian ink pills & sliders
    pub ink_bg: Color32,
    pub ink_fg: Color32,

    // Hairlines & shadows
    pub border: Color32,
    pub border_strong: Color32,
    pub shadow_color: Color32,

    // Typography
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,

    // Royal Blue, Indigo, Mint-Teal & Coral accents
    pub accent: Color32,
    pub accent_soft: Color32,
    pub accent_indigo: Color32,
    pub accent_indigo_soft: Color32,
    pub accent_teal: Color32,
    pub focus_ring: Color32,
    pub badge_coral: Color32,
    pub amber_highlight: Color32,

    // Semantic status tokens
    pub success: Color32,
    pub success_soft: Color32,
    pub warning: Color32,
    pub warning_soft: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,

    // Stage / overlay tokens
    pub bezel_fill: Color32,
    pub bezel_stroke: Color32,
    pub hud_bg: Color32,
    pub hud_fg: Color32,
    pub toast_bg: Color32,
    pub toast_fg: Color32,
    pub ocr_fill: Color32,
    pub ocr_fill_hover: Color32,
}

impl MacPalette {
    pub fn from_settings(s: &DisplaySettings) -> Self {
        let alpha_scale = match s.glass_style {
            GlassStyle::Solid => 1.0,
            GlassStyle::FrostedAcrylic => s.glass_opacity.clamp(0.35, 0.98),
            GlassStyle::FrostedMica => (s.glass_opacity * 0.92).clamp(0.32, 0.96),
        };
        let a = |base: u8| -> u8 { ((base as f32) * alpha_scale).clamp(48.0, 255.0) as u8 };

        if s.dark_mode {
            // Fresh Midnight Sapphire & Vivid Azure Blue Dark Palette
            Self {
                dark_mode: true,
                window_bg: Color32::from_rgba_unmultiplied(10, 16, 28, a(255)),
                sidebar_bg: Color32::from_rgba_unmultiplied(12, 20, 35, a(255)),
                sidebar_border: Color32::from_rgba_unmultiplied(147, 197, 253, 24),
                topbar_bg: Color32::from_rgba_unmultiplied(11, 18, 32, a(255)),
                surface_bg: Color32::from_rgba_unmultiplied(13, 21, 37, a(255)),
                card_bg: Color32::from_rgba_unmultiplied(19, 30, 52, 255),
                subcard_bg: Color32::from_rgba_unmultiplied(24, 38, 65, 255),
                control_bg: Color32::from_rgba_unmultiplied(28, 44, 75, 255),
                control_hover: Color32::from_rgba_unmultiplied(39, 60, 100, 255),
                pill_bg: Color32::from_rgba_unmultiplied(26, 41, 70, 255),

                hero_grad_start: Color32::from_rgb(16, 38, 74),
                hero_grad_end: Color32::from_rgb(20, 54, 102),
                hero_wave_a: Color32::from_rgba_unmultiplied(56, 189, 248, 38),
                hero_wave_b: Color32::from_rgba_unmultiplied(37, 140, 255, 34),
                pastel_mint_top: Color32::from_rgb(16, 52, 74),
                pastel_mint_bottom: Color32::from_rgb(19, 32, 54),
                pastel_lavender_tl: Color32::from_rgb(18, 48, 82),
                pastel_lavender_br: Color32::from_rgb(26, 42, 86),

                ink_bg: Color32::from_rgb(239, 246, 255),
                ink_fg: Color32::from_rgb(12, 27, 51),

                border: Color32::from_rgba_unmultiplied(147, 197, 253, 24),
                border_strong: Color32::from_rgba_unmultiplied(96, 165, 250, 52),
                shadow_color: Color32::from_rgba_unmultiplied(3, 10, 24, 72),

                text_primary: Color32::from_rgb(240, 246, 255),
                text_secondary: Color32::from_rgb(158, 184, 222),
                text_muted: Color32::from_rgb(104, 134, 178),

                accent: Color32::from_rgb(37, 140, 255),
                accent_soft: Color32::from_rgba_unmultiplied(37, 140, 255, 42),
                accent_indigo: Color32::from_rgb(56, 189, 248),
                accent_indigo_soft: Color32::from_rgba_unmultiplied(56, 189, 248, 40),
                accent_teal: Color32::from_rgb(14, 165, 233),
                focus_ring: Color32::from_rgb(96, 165, 250),
                badge_coral: Color32::from_rgb(244, 63, 94),
                amber_highlight: Color32::from_rgb(251, 191, 36),

                success: Color32::from_rgb(52, 211, 153),
                success_soft: Color32::from_rgba_unmultiplied(16, 185, 129, 34),
                warning: Color32::from_rgb(251, 191, 36),
                warning_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 32),
                danger: Color32::from_rgb(248, 113, 113),
                danger_soft: Color32::from_rgba_unmultiplied(239, 68, 68, 34),

                bezel_fill: Color32::from_rgb(9, 14, 24),
                bezel_stroke: Color32::from_rgba_unmultiplied(147, 197, 253, 44),
                hud_bg: Color32::from_rgba_unmultiplied(12, 21, 38, 234),
                hud_fg: Color32::from_rgb(240, 246, 255),
                toast_bg: Color32::from_rgba_unmultiplied(19, 31, 54, 250),
                toast_fg: Color32::from_rgb(240, 246, 255),
                ocr_fill: Color32::from_rgba_unmultiplied(37, 140, 255, 42),
                ocr_fill_hover: Color32::from_rgba_unmultiplied(56, 189, 248, 96),
            }
        } else {
            // Crisp Ice-Blue & Electric Royal Blue Light Palette
            Self {
                dark_mode: false,
                window_bg: Color32::from_rgba_unmultiplied(236, 244, 253, a(255)),
                sidebar_bg: Color32::from_rgba_unmultiplied(230, 240, 252, a(255)),
                sidebar_border: Color32::from_rgba_unmultiplied(30, 64, 175, 22),
                topbar_bg: Color32::from_rgba_unmultiplied(244, 249, 255, a(255)),
                surface_bg: Color32::from_rgba_unmultiplied(241, 247, 254, a(255)),
                card_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 255),
                subcard_bg: Color32::from_rgba_unmultiplied(238, 245, 255, 255),
                control_bg: Color32::from_rgba_unmultiplied(226, 237, 252, 255),
                control_hover: Color32::from_rgba_unmultiplied(207, 226, 250, 255),
                pill_bg: Color32::from_rgba_unmultiplied(229, 239, 253, 255),

                hero_grad_start: Color32::from_rgb(219, 234, 254),
                hero_grad_end: Color32::from_rgb(198, 222, 254),
                hero_wave_a: Color32::from_rgba_unmultiplied(14, 165, 233, 40),
                hero_wave_b: Color32::from_rgba_unmultiplied(29, 116, 245, 38),
                pastel_mint_top: Color32::from_rgb(214, 238, 255),
                pastel_mint_bottom: Color32::from_rgb(242, 249, 255),
                pastel_lavender_tl: Color32::from_rgb(216, 240, 255),
                pastel_lavender_br: Color32::from_rgb(206, 225, 254),

                ink_bg: Color32::from_rgb(12, 27, 51),
                ink_fg: Color32::WHITE,

                border: Color32::from_rgba_unmultiplied(30, 64, 175, 24),
                border_strong: Color32::from_rgba_unmultiplied(29, 116, 245, 52),
                shadow_color: Color32::from_rgba_unmultiplied(29, 78, 216, 18),

                text_primary: Color32::from_rgb(12, 27, 51),
                text_secondary: Color32::from_rgb(56, 84, 126),
                text_muted: Color32::from_rgb(98, 126, 168),

                accent: Color32::from_rgb(29, 116, 245),
                accent_soft: Color32::from_rgba_unmultiplied(29, 116, 245, 28),
                accent_indigo: Color32::from_rgb(14, 165, 233),
                accent_indigo_soft: Color32::from_rgba_unmultiplied(14, 165, 233, 30),
                accent_teal: Color32::from_rgb(6, 182, 212),
                focus_ring: Color32::from_rgb(59, 130, 246),
                badge_coral: Color32::from_rgb(244, 63, 94),
                amber_highlight: Color32::from_rgb(217, 119, 6),

                success: Color32::from_rgb(16, 163, 108),
                success_soft: Color32::from_rgba_unmultiplied(16, 185, 129, 24),
                warning: Color32::from_rgb(202, 120, 4),
                warning_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 26),
                danger: Color32::from_rgb(225, 45, 57),
                danger_soft: Color32::from_rgba_unmultiplied(239, 68, 68, 22),

                bezel_fill: Color32::from_rgb(15, 23, 42),
                bezel_stroke: Color32::from_rgba_unmultiplied(29, 116, 245, 46),
                hud_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 242),
                hud_fg: Color32::from_rgb(12, 27, 51),
                toast_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 252),
                toast_fg: Color32::from_rgb(12, 27, 51),
                ocr_fill: Color32::from_rgba_unmultiplied(29, 116, 245, 30),
                ocr_fill_hover: Color32::from_rgba_unmultiplied(14, 165, 233, 82),
            }
        }
    }

    pub fn card_shadow(&self) -> Shadow {
        Shadow {
            offset: [0, 5],
            blur: 16,
            spread: 0,
            color: self.shadow_color,
        }
    }

    pub fn soft_tile_shadow(&self) -> Shadow {
        Shadow {
            offset: [0, 2],
            blur: 8,
            spread: 0,
            color: self.shadow_color,
        }
    }

    pub fn apply_to_egui(&self, ctx: &egui::Context, dark_mode: bool) {
        let mut visuals = if dark_mode {
            Visuals::dark()
        } else {
            Visuals::light()
        };

        visuals.panel_fill = Color32::TRANSPARENT;
        visuals.window_fill = self.card_bg;
        visuals.window_stroke = Stroke::new(1.0, self.border);
        visuals.window_corner_radius = CornerRadius::same(tokens::radius::CARD);
        visuals.window_shadow = self.card_shadow();
        visuals.extreme_bg_color = self.card_bg;
        visuals.faint_bg_color = self.control_bg;

        visuals.widgets.noninteractive.bg_fill = self.card_bg;
        visuals.widgets.noninteractive.weak_bg_fill = self.surface_bg;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(tokens::radius::MD);

        visuals.widgets.inactive.bg_fill = self.control_bg;
        visuals.widgets.inactive.weak_bg_fill = self.control_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, self.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(tokens::radius::MD);

        visuals.widgets.hovered.bg_fill = self.control_hover;
        visuals.widgets.hovered.weak_bg_fill = self.control_hover;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(tokens::radius::MD);
        visuals.widgets.hovered.expansion = 0.0;

        visuals.widgets.active.bg_fill = self.accent;
        visuals.widgets.active.weak_bg_fill = self.accent;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, self.focus_ring);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        visuals.widgets.active.corner_radius = CornerRadius::same(tokens::radius::MD);
        visuals.widgets.active.expansion = 0.0;

        visuals.widgets.open.bg_fill = self.accent_soft;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, self.accent);
        visuals.widgets.open.corner_radius = CornerRadius::same(tokens::radius::MD);

        visuals.selection.bg_fill = self.accent;
        visuals.selection.stroke = Stroke::new(1.5, self.focus_ring);

        ctx.set_visuals(visuals);

        let active_theme = if dark_mode {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        ctx.style_mut_of(active_theme, |style| {
            style.spacing.item_spacing = Vec2::new(tokens::space::SM, tokens::space::SM);
            style.spacing.button_padding = Vec2::new(10.0, 5.0);
            style.spacing.interact_size = Vec2::new(36.0, 28.0);
            style.spacing.slider_width = 160.0;
            style.interaction.tooltip_delay = 0.22;
        });
    }
}

/// Crisp geometric vector icon set drawn natively with `egui::Painter` (zero emoji reliance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiIcon {
    Dashboard,
    PhoneStage,
    Usb,
    AirPlay,
    Ocr,
    Keypad,
    Sliders,
    Sun,
    Moon,
    Sparkle,
    Play,
    Stop,
    Home,
    Lock,
    Rotate,
    AudioOn,
    AudioMute,
    PinTop,
    Search,
    ChevronLeft,
    ChevronRight,
    Plus,
    Record,
    Camera,
    Mic,
    Fullscreen,
    Disconnect,
    Reconnect,
    Bolt,
    Pip,
    Replay,
    NewWindow,
}

pub fn paint_icon(painter: &egui::Painter, rect: Rect, icon: UiIcon, color: Color32) {
    let c = rect.center();
    let s = rect.width().min(rect.height());
    let sw = (s * 0.11).clamp(1.35, 2.0);
    let stroke = Stroke::new(sw, color);

    match icon {
        UiIcon::Dashboard => {
            let gap = s * 0.08;
            let cell = (s * 0.68 - gap) * 0.5;
            let start = c - Vec2::splat(s * 0.34);
            for row in 0..2 {
                for col in 0..2 {
                    let min = start + Vec2::new(col as f32 * (cell + gap), row as f32 * (cell + gap));
                    let r = Rect::from_min_size(min, Vec2::splat(cell));
                    if row == 0 && col == 0 {
                        painter.rect_filled(r, CornerRadius::same(2), color);
                    } else {
                        painter.rect_stroke(r, CornerRadius::same(2), stroke, StrokeKind::Inside);
                    }
                }
            }
        }
        UiIcon::PhoneStage => {
            let r = Rect::from_center_size(c, Vec2::new(s * 0.48, s * 0.76));
            painter.rect_stroke(r, CornerRadius::same(3), stroke, StrokeKind::Inside);
            painter.line_segment(
                [
                    Pos2::new(c.x - s * 0.10, r.top() + s * 0.11),
                    Pos2::new(c.x + s * 0.10, r.top() + s * 0.11),
                ],
                Stroke::new(sw * 0.9, color),
            );
            painter.circle_filled(Pos2::new(c.x, r.bottom() - s * 0.12), sw * 0.75, color);
        }
        UiIcon::Usb => {
            let top = Pos2::new(c.x, c.y - s * 0.34);
            let bot = Pos2::new(c.x, c.y + s * 0.34);
            painter.line_segment([top, bot], stroke);
            painter.circle_filled(bot, sw * 1.15, color);
            // Trident branches
            let mid = Pos2::new(c.x, c.y + s * 0.08);
            let left = Pos2::new(c.x - s * 0.22, c.y - s * 0.10);
            let right = Pos2::new(c.x + s * 0.22, c.y - s * 0.04);
            painter.line_segment([mid, left], stroke);
            painter.circle_filled(left, sw * 0.95, color);
            painter.line_segment([Pos2::new(c.x, c.y + s * 0.16), right], stroke);
            painter.rect_filled(
                Rect::from_center_size(right, Vec2::splat(sw * 1.8)),
                CornerRadius::same(1),
                color,
            );
        }
        UiIcon::AirPlay => {
            let r = Rect::from_center_size(
                Pos2::new(c.x, c.y - s * 0.05),
                Vec2::new(s * 0.74, s * 0.52),
            );
            painter.rect_stroke(r, CornerRadius::same(3), stroke, StrokeKind::Inside);
            let tri = vec![
                Pos2::new(c.x, c.y + s * 0.10),
                Pos2::new(c.x + s * 0.19, c.y + s * 0.35),
                Pos2::new(c.x - s * 0.19, c.y + s * 0.35),
            ];
            painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
        }
        UiIcon::Ocr => {
            let ext = s * 0.33;
            let arm = s * 0.15;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = Pos2::new(c.x + sx * ext, c.y + sy * ext);
                painter.line_segment([corner, Pos2::new(corner.x - sx * arm, corner.y)], stroke);
                painter.line_segment([corner, Pos2::new(corner.x, corner.y - sy * arm)], stroke);
            }
            painter.line_segment(
                [Pos2::new(c.x - s * 0.18, c.y - s * 0.07), Pos2::new(c.x + s * 0.18, c.y - s * 0.07)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - s * 0.18, c.y + s * 0.09), Pos2::new(c.x + s * 0.10, c.y + s * 0.09)],
                stroke,
            );
        }
        UiIcon::Keypad => {
            let step = s * 0.22;
            for row in -1..=1 {
                for col in -1..=1 {
                    painter.circle_filled(
                        Pos2::new(c.x + col as f32 * step, c.y + row as f32 * step),
                        (sw * 0.95).max(1.5),
                        color,
                    );
                }
            }
        }
        UiIcon::Sliders => {
            for (idx, knob_t) in [(-1.0f32, 0.28f32), (0.0, 0.72), (1.0, 0.42)] {
                let y = c.y + idx * s * 0.22;
                let x0 = c.x - s * 0.32;
                let x1 = c.x + s * 0.32;
                painter.line_segment([Pos2::new(x0, y), Pos2::new(x1, y)], stroke);
                let kx = x0 + (x1 - x0) * knob_t;
                painter.circle_filled(Pos2::new(kx, y), sw * 1.25, color);
            }
        }
        UiIcon::Sun => {
            painter.circle_stroke(c, s * 0.18, stroke);
            for i in 0..8 {
                let ang = (i as f32 / 8.0) * TAU;
                let p0 = c + Vec2::angled(ang) * (s * 0.26);
                let p1 = c + Vec2::angled(ang) * (s * 0.36);
                painter.line_segment([p0, p1], stroke);
            }
        }
        UiIcon::Moon => {
            let mut pts = Vec::with_capacity(18);
            let r = s * 0.30;
            for i in 0..=14 {
                let ang = 0.65 + (i as f32 / 14.0) * 4.3;
                pts.push(c + Vec2::angled(ang) * r);
            }
            painter.add(Shape::line(pts, stroke));
        }
        UiIcon::Sparkle => {
            let outer = s * 0.34;
            let inner = s * 0.11;
            let mut pts = Vec::with_capacity(8);
            for i in 0..8 {
                let ang = (i as f32 / 8.0) * TAU - std::f32::consts::FRAC_PI_2;
                let rad = if i % 2 == 0 { outer } else { inner };
                pts.push(c + Vec2::angled(ang) * rad);
            }
            painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        UiIcon::Play => {
            let pts = vec![
                Pos2::new(c.x - s * 0.18, c.y - s * 0.26),
                Pos2::new(c.x + s * 0.26, c.y),
                Pos2::new(c.x - s * 0.18, c.y + s * 0.26),
            ];
            painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        UiIcon::Stop => {
            let r = Rect::from_center_size(c, Vec2::splat(s * 0.44));
            painter.rect_filled(r, CornerRadius::same(3), color);
        }
        UiIcon::Home => {
            let roof = vec![
                Pos2::new(c.x - s * 0.32, c.y - s * 0.02),
                Pos2::new(c.x, c.y - s * 0.30),
                Pos2::new(c.x + s * 0.32, c.y - s * 0.02),
            ];
            painter.add(Shape::line(roof, stroke));
            let body = Rect::from_min_max(
                Pos2::new(c.x - s * 0.22, c.y - s * 0.04),
                Pos2::new(c.x + s * 0.22, c.y + s * 0.30),
            );
            painter.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Inside);
        }
        UiIcon::Lock => {
            let body = Rect::from_min_max(
                Pos2::new(c.x - s * 0.24, c.y - s * 0.02),
                Pos2::new(c.x + s * 0.24, c.y + s * 0.32),
            );
            painter.rect_stroke(body, CornerRadius::same(3), stroke, StrokeKind::Inside);
            let mut shackle = Vec::with_capacity(11);
            let sc = Pos2::new(c.x, c.y - s * 0.02);
            for i in 0..=10 {
                let ang = std::f32::consts::PI + (i as f32 / 10.0) * std::f32::consts::PI;
                shackle.push(sc + Vec2::angled(ang) * (s * 0.15));
            }
            painter.add(Shape::line(shackle, stroke));
        }
        UiIcon::Rotate => {
            let mut arc = Vec::with_capacity(15);
            let r = s * 0.28;
            for i in 0..=14 {
                let ang = -1.2 + (i as f32 / 14.0) * 4.5;
                arc.push(c + Vec2::angled(ang) * r);
            }
            if let Some(&tip) = arc.last() {
                painter.line_segment([tip, tip + Vec2::new(-s * 0.13, -s * 0.05)], stroke);
                painter.line_segment([tip, tip + Vec2::new(s * 0.03, -s * 0.14)], stroke);
            }
            painter.add(Shape::line(arc, stroke));
        }
        UiIcon::AudioOn | UiIcon::AudioMute => {
            let cone = vec![
                Pos2::new(c.x - s * 0.28, c.y - s * 0.10),
                Pos2::new(c.x - s * 0.14, c.y - s * 0.10),
                Pos2::new(c.x + s * 0.04, c.y - s * 0.26),
                Pos2::new(c.x + s * 0.04, c.y + s * 0.26),
                Pos2::new(c.x - s * 0.14, c.y + s * 0.10),
                Pos2::new(c.x - s * 0.28, c.y + s * 0.10),
            ];
            painter.add(Shape::convex_polygon(cone, color, Stroke::NONE));
            if icon == UiIcon::AudioOn {
                let mut wave = Vec::with_capacity(9);
                for i in 0..=8 {
                    let ang = -0.75 + (i as f32 / 8.0) * 1.5;
                    wave.push(Pos2::new(c.x + s * 0.06, c.y) + Vec2::angled(ang) * (s * 0.22));
                }
                painter.add(Shape::line(wave, stroke));
            } else {
                painter.line_segment(
                    [Pos2::new(c.x + s * 0.13, c.y - s * 0.12), Pos2::new(c.x + s * 0.31, c.y + s * 0.12)],
                    stroke,
                );
                painter.line_segment(
                    [Pos2::new(c.x + s * 0.31, c.y - s * 0.12), Pos2::new(c.x + s * 0.13, c.y + s * 0.12)],
                    stroke,
                );
            }
        }
        UiIcon::PinTop => {
            painter.circle_stroke(Pos2::new(c.x, c.y - s * 0.10), s * 0.16, stroke);
            painter.line_segment(
                [Pos2::new(c.x, c.y + s * 0.06), Pos2::new(c.x, c.y + s * 0.34)],
                stroke,
            );
        }
        UiIcon::Search => {
            let sc = Pos2::new(c.x - s * 0.05, c.y - s * 0.05);
            painter.circle_stroke(sc, s * 0.22, stroke);
            painter.line_segment(
                [sc + Vec2::splat(s * 0.16), Pos2::new(c.x + s * 0.30, c.y + s * 0.30)],
                stroke,
            );
        }
        UiIcon::ChevronLeft => {
            let pts = vec![
                Pos2::new(c.x + s * 0.12, c.y - s * 0.24),
                Pos2::new(c.x - s * 0.14, c.y),
                Pos2::new(c.x + s * 0.12, c.y + s * 0.24),
            ];
            painter.add(Shape::line(pts, stroke));
        }
        UiIcon::ChevronRight => {
            let pts = vec![
                Pos2::new(c.x - s * 0.12, c.y - s * 0.24),
                Pos2::new(c.x + s * 0.14, c.y),
                Pos2::new(c.x - s * 0.12, c.y + s * 0.24),
            ];
            painter.add(Shape::line(pts, stroke));
        }
        UiIcon::Plus => {
            painter.line_segment(
                [Pos2::new(c.x - s * 0.24, c.y), Pos2::new(c.x + s * 0.24, c.y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x, c.y - s * 0.24), Pos2::new(c.x, c.y + s * 0.24)],
                stroke,
            );
        }
        UiIcon::Record => {
            painter.circle_stroke(c, s * 0.33, stroke);
            painter.circle_filled(c, s * 0.18, color);
        }
        UiIcon::Camera => {
            let body = Rect::from_min_max(
                Pos2::new(c.x - s * 0.34, c.y - s * 0.20),
                Pos2::new(c.x + s * 0.12, c.y + s * 0.20),
            );
            painter.rect_stroke(body, CornerRadius::same(3), stroke, StrokeKind::Inside);
            let lens = vec![
                Pos2::new(c.x + s * 0.13, c.y - s * 0.08),
                Pos2::new(c.x + s * 0.34, c.y - s * 0.20),
                Pos2::new(c.x + s * 0.34, c.y + s * 0.20),
                Pos2::new(c.x + s * 0.13, c.y + s * 0.08),
            ];
            painter.add(Shape::closed_line(lens, stroke));
        }
        UiIcon::Mic => {
            let cap = Rect::from_center_size(
                Pos2::new(c.x, c.y - s * 0.10),
                Vec2::new(s * 0.24, s * 0.40),
            );
            painter.rect_stroke(cap, CornerRadius::same(4), stroke, StrokeKind::Inside);
            let mut stand = Vec::with_capacity(11);
            let sc = Pos2::new(c.x, c.y - s * 0.02);
            for i in 0..=10 {
                let ang = (i as f32 / 10.0) * std::f32::consts::PI;
                stand.push(sc + Vec2::angled(ang) * (s * 0.23));
            }
            painter.add(Shape::line(stand, stroke));
            painter.line_segment(
                [Pos2::new(c.x, c.y + s * 0.21), Pos2::new(c.x, c.y + s * 0.34)],
                stroke,
            );
        }
        UiIcon::Fullscreen => {
            let ext = s * 0.32;
            let arm = s * 0.15;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = Pos2::new(c.x + sx * ext, c.y + sy * ext);
                painter.line_segment([corner, Pos2::new(corner.x - sx * arm, corner.y)], stroke);
                painter.line_segment([corner, Pos2::new(corner.x, corner.y - sy * arm)], stroke);
            }
        }
        UiIcon::Disconnect => {
            // Crisp power / disconnect arc with vertical stem at top
            let r = s * 0.29;
            let mut arc = Vec::with_capacity(17);
            let start = -std::f32::consts::FRAC_PI_2 + 0.58;
            let sweep = TAU - 1.16;
            for i in 0..=16 {
                let ang = start + (i as f32 / 16.0) * sweep;
                arc.push(c + Vec2::angled(ang) * r);
            }
            painter.add(Shape::line(arc, stroke));
            painter.line_segment(
                [Pos2::new(c.x, c.y - s * 0.36), Pos2::new(c.x, c.y - s * 0.04)],
                stroke,
            );
        }
        UiIcon::Reconnect => {
            // Two opposing circular refresh arrows for 1-click clean USB reconnect
            let r = s * 0.29;
            for base_ang in [-std::f32::consts::FRAC_PI_2 - 0.15, std::f32::consts::FRAC_PI_2 - 0.15] {
                let sweep = 2.15;
                let mut arc = Vec::with_capacity(11);
                for i in 0..=10 {
                    let ang = base_ang + (i as f32 / 10.0) * sweep;
                    arc.push(c + Vec2::angled(ang) * r);
                }
                painter.add(Shape::line(arc, stroke));
                let end_ang = base_ang + sweep;
                let tip = c + Vec2::angled(end_ang) * r;
                let tang = Vec2::angled(end_ang + std::f32::consts::FRAC_PI_2);
                let rad = Vec2::angled(end_ang);
                let head = vec![
                    tip + tang * (s * 0.06),
                    tip - tang * (s * 0.15) - rad * (s * 0.11),
                    tip - tang * (s * 0.15) + rad * (s * 0.11),
                ];
                painter.add(Shape::convex_polygon(head, color, Stroke::NONE));
            }
        }
        UiIcon::Bolt => {
            // Crisp geometric lightning bolt (two convex triangles, 0 texture allocations)
            let top_tri = vec![
                Pos2::new(c.x + s * 0.08, c.y - s * 0.38),
                Pos2::new(c.x - s * 0.24, c.y + s * 0.04),
                Pos2::new(c.x + s * 0.04, c.y + s * 0.04),
            ];
            let bot_tri = vec![
                Pos2::new(c.x - s * 0.04, c.y - s * 0.04),
                Pos2::new(c.x + s * 0.24, c.y - s * 0.04),
                Pos2::new(c.x - s * 0.08, c.y + s * 0.38),
            ];
            painter.add(Shape::convex_polygon(top_tri, color, Stroke::NONE));
            painter.add(Shape::convex_polygon(bot_tri, color, Stroke::NONE));
        }
        UiIcon::Pip => {
            // Outer rounded window frame + solid inner PiP floating rectangle in bottom-right
            let outer = Rect::from_center_size(c, Vec2::new(s * 0.78, s * 0.62));
            painter.rect_stroke(outer, CornerRadius::same(2), stroke, StrokeKind::Inside);
            let pip_rect = Rect::from_min_max(
                Pos2::new(c.x - s * 0.02, c.y - s * 0.02),
                Pos2::new(outer.right() - s * 0.10, outer.bottom() - s * 0.10),
            );
            painter.rect_filled(pip_rect, CornerRadius::same(1), color);
        }
        UiIcon::Replay => {
            // Crisp counter-clockwise circular arrow (Instant Replay clip symbol)
            let r = s * 0.30;
            let mut arc = Vec::with_capacity(18);
            let start = -std::f32::consts::FRAC_PI_2 - 0.35;
            let sweep = -(TAU - 1.15);
            for i in 0..=16 {
                let ang = start + (i as f32 / 16.0) * sweep;
                arc.push(c + Vec2::angled(ang) * r);
            }
            painter.add(Shape::line(arc, stroke));
            let tip = c + Vec2::angled(start) * r;
            let head = vec![
                tip + Vec2::new(-s * 0.04, -s * 0.02),
                tip + Vec2::new(-s * 0.22, -s * 0.06),
                tip + Vec2::new(-s * 0.08, s * 0.16),
            ];
            painter.add(Shape::convex_polygon(head, color, Stroke::NONE));
        }
        UiIcon::NewWindow => {
            // Compact pop-out square with top-right launch arrow
            let box_r = Rect::from_center_size(c + Vec2::new(-s * 0.06, s * 0.06), Vec2::splat(s * 0.56));
            painter.rect_stroke(box_r, CornerRadius::same(2), stroke, StrokeKind::Inside);
            let p0 = Pos2::new(c.x - s * 0.02, c.y + s * 0.02);
            let p1 = Pos2::new(c.x + s * 0.34, c.y - s * 0.34);
            painter.line_segment([p0, p1], stroke);
            painter.line_segment([p1, Pos2::new(p1.x - s * 0.20, p1.y)], stroke);
            painter.line_segment([p1, Pos2::new(p1.x, p1.y + s * 0.20)], stroke);
        }
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    Color32::from_rgba_unmultiplied(
        (a.r() as f32 * inv + b.r() as f32 * t).round() as u8,
        (a.g() as f32 * inv + b.g() as f32 * t).round() as u8,
        (a.b() as f32 * inv + b.b() as f32 * t).round() as u8,
        (a.a() as f32 * inv + b.a() as f32 * t).round() as u8,
    )
}

/// Paints a smooth 4-corner bilinear gradient rounded rectangle on the GPU (`wgpu` triangle fan).
pub fn paint_gradient_rounded_rect(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    tl: Color32,
    tr: Color32,
    bl: Color32,
    br: Color32,
) {
    if rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let corners = [
        (
            Pos2::new(rect.right() - r, rect.top() + r),
            -std::f32::consts::FRAC_PI_2,
            0.0,
        ),
        (
            Pos2::new(rect.right() - r, rect.bottom() - r),
            0.0,
            std::f32::consts::FRAC_PI_2,
        ),
        (
            Pos2::new(rect.left() + r, rect.bottom() - r),
            std::f32::consts::FRAC_PI_2,
            std::f32::consts::PI,
        ),
        (
            Pos2::new(rect.left() + r, rect.top() + r),
            std::f32::consts::PI,
            1.5 * std::f32::consts::PI,
        ),
    ];

    let sample_color = |p: Pos2| -> Color32 {
        let u = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        let v = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
        let top = lerp_color(tl, tr, u);
        let bot = lerp_color(bl, br, u);
        lerp_color(top, bot, v)
    };

    let mut mesh = Mesh::default();
    let center = rect.center();
    mesh.colored_vertex(center, sample_color(center));

    const STEPS: usize = 6;
    let mut ring_count = 0u32;
    for (cc, a0, a1) in corners {
        for i in 0..=STEPS {
            let t = i as f32 / STEPS as f32;
            let ang = a0 + (a1 - a0) * t;
            let p = cc + Vec2::angled(ang) * r;
            mesh.colored_vertex(p, sample_color(p));
            ring_count += 1;
        }
    }

    for i in 0..ring_count {
        let v1 = 1 + i;
        let v2 = 1 + ((i + 1) % ring_count);
        mesh.add_triangle(0, v1, v2);
    }
    painter.add(Shape::mesh(mesh));
}

/// Decorative concentric periwinkle/sky arcs inside the top Dashboard Hero Banner.
pub fn paint_hero_waves(painter: &egui::Painter, rect: Rect, wave_a: Color32, wave_b: Color32) {
    let clipped = painter.with_clip_rect(rect);
    let origin_a = Pos2::new(rect.right() - rect.width() * 0.22, rect.bottom() + 18.0);
    let origin_b = Pos2::new(rect.right() - 28.0, rect.top() + 16.0);

    for i in 0..7 {
        let rad = 52.0 + i as f32 * 22.0;
        clipped.circle_stroke(origin_a, rad, Stroke::new(1.6, wave_a));
    }
    for i in 0..5 {
        let rad = 36.0 + i as f32 * 20.0;
        clipped.circle_stroke(origin_b, rad, Stroke::new(1.5, wave_b));
    }
}

/// Smooth spline curve + soft vertical gradient area fill (Framer / Bento analytics aesthetic).
pub fn paint_area_sparkline(
    painter: &egui::Painter,
    rect: Rect,
    samples: &[f32],
    max_val: f32,
    line_col: Color32,
    fill_top: Color32,
) {
    if samples.len() < 2 || rect.width() < 12.0 || rect.height() < 12.0 {
        return;
    }
    let max_v = max_val.max(1.0);
    let pad_y = 6.0;
    let top_y = rect.top() + pad_y;
    let bot_y = rect.bottom() - 2.0;
    let usable_h = (bot_y - top_y).max(8.0);

    // Subtle horizontal grid hairlines
    for frac in [0.25f32, 0.60, 0.95] {
        let gy = top_y + usable_h * frac;
        painter.line_segment(
            [Pos2::new(rect.left(), gy), Pos2::new(rect.right(), gy)],
            Stroke::new(0.8, Color32::from_rgba_unmultiplied(148, 163, 184, 34)),
        );
    }

    let raw_pts: Vec<Pos2> = samples
        .iter()
        .enumerate()
        .map(|(idx, &v)| {
            let t = idx as f32 / (samples.len() - 1) as f32;
            let norm = (v / max_v).clamp(0.04, 1.0);
            Pos2::new(rect.left() + t * rect.width(), bot_y - norm * usable_h)
        })
        .collect();

    // Smooth Catmull-Rom / cosine subdivision between consecutive samples
    let mut smooth = Vec::with_capacity(raw_pts.len() * 4);
    for pair in raw_pts.windows(2) {
        let p0 = pair[0];
        let p1 = pair[1];
        for step in 0..4 {
            let t = step as f32 / 4.0;
            let st = (1.0 - (t * std::f32::consts::PI).cos()) * 0.5;
            smooth.push(Pos2::new(
                p0.x + (p1.x - p0.x) * t,
                p0.y + (p1.y - p0.y) * st,
            ));
        }
    }
    if let Some(&last) = raw_pts.last() {
        smooth.push(last);
    }

    // Vertical gradient mesh fill under the curve
    let mut mesh = Mesh::default();
    let clear = Color32::from_rgba_unmultiplied(fill_top.r(), fill_top.g(), fill_top.b(), 0);
    for (i, &p) in smooth.iter().enumerate() {
        let top_idx = (i * 2) as u32;
        mesh.colored_vertex(p, fill_top);
        mesh.colored_vertex(Pos2::new(p.x, bot_y), clear);
        if i > 0 {
            let prev_top = top_idx - 2;
            let prev_bot = top_idx - 1;
            mesh.add_triangle(prev_top, top_idx, prev_bot);
            mesh.add_triangle(top_idx, top_idx + 1, prev_bot);
        }
    }
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::line(smooth.clone(), Stroke::new(2.2, line_col)));

    if let Some(&tip) = smooth.last() {
        painter.circle_filled(tip, 4.2, Color32::WHITE);
        painter.circle_stroke(tip, 4.2, Stroke::new(2.0, line_col));
    }
}

/// Multi-segment rounded-cap donut chart (Royal Blue + Mint Teal on soft track).
#[allow(clippy::too_many_arguments)]
pub fn paint_donut_ring(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    thickness: f32,
    primary_frac: f32,
    secondary_frac: f32,
    primary_col: Color32,
    secondary_col: Color32,
    track_col: Color32,
) {
    painter.circle_stroke(center, radius, Stroke::new(thickness, track_col));

    let draw_arc = |start_frac: f32, sweep_frac: f32, col: Color32| {
        let sweep = sweep_frac.clamp(0.0, 1.0);
        if sweep <= 0.01 {
            return;
        }
        let steps = ((sweep * 44.0).ceil() as usize).max(6);
        let a0 = -std::f32::consts::FRAC_PI_2 + start_frac * TAU;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let ang = a0 + (i as f32 / steps as f32) * sweep * TAU;
            pts.push(center + Vec2::angled(ang) * radius);
        }
        if let (Some(&first), Some(&last)) = (pts.first(), pts.last()) {
            painter.circle_filled(first, thickness * 0.5, col);
            painter.circle_filled(last, thickness * 0.5, col);
        }
        painter.add(Shape::line(pts, Stroke::new(thickness, col)));
    };

    let p = primary_frac.clamp(0.0, 0.92);
    let s = secondary_frac.clamp(0.0, (0.94 - p).max(0.0));
    draw_arc(0.0, p, primary_col);
    if s > 0.02 {
        draw_arc(p + 0.03, s, secondary_col);
    }
}

/// Paints an elevated Ceramic card background with soft ambient drop shadow + crisp 1px border.
pub fn paint_card_surface(
    painter: &egui::Painter,
    rect: Rect,
    radius: u8,
    fill: Color32,
    border: Color32,
    shadow: Shadow,
) {
    let cr = CornerRadius::same(radius);
    painter.add(shadow.as_shape(rect, cr));
    painter.rect_filled(rect, cr, fill);
    painter.rect_stroke(rect, cr, Stroke::new(1.0, border), StrokeKind::Inside);
}

/// Paints an elevated Pastel/Hero Gradient card background with soft ambient drop shadow + crisp 1px border.
#[allow(clippy::too_many_arguments)]
pub fn paint_gradient_card_surface(
    painter: &egui::Painter,
    rect: Rect,
    radius: u8,
    tl: Color32,
    tr: Color32,
    bl: Color32,
    br: Color32,
    border: Color32,
    shadow: Shadow,
) {
    let cr = CornerRadius::same(radius);
    painter.add(shadow.as_shape(rect, cr));
    paint_gradient_rounded_rect(painter, rect, radius as f32, tl, tr, bl, br);
    painter.rect_stroke(rect, cr, Stroke::new(1.0, border), StrokeKind::Inside);
}

/// Collapsible single-open accordion section card with fresh azure-blue header indicator.
pub fn accordion_section_card(
    ui: &mut Ui,
    palette: &MacPalette,
    id_salt: &str,
    title: &str,
    expanded: bool,
    on_toggle: impl FnOnce(),
    add_contents: impl FnOnce(&mut Ui),
) {
    let outer_w = ui.available_width().max(80.0);
    let pad_x = 12.0_f32;
    let pad_y = 9.0_f32;
    let inner_w = (outer_w - pad_x * 2.0 - 2.0).max(40.0);
    let border_col = if expanded {
        palette.border_strong
    } else {
        palette.border
    };
    let card_fill = if expanded {
        palette.card_bg
    } else {
        palette.subcard_bg
    };

    Frame::new()
        .fill(card_fill)
        .stroke(Stroke::new(1.0, border_col))
        .shadow(palette.soft_tile_shadow())
        .corner_radius(CornerRadius::same(tokens::radius::CARD))
        .inner_margin(Margin::symmetric(pad_x as i8, pad_y as i8))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);

            // Full-width clickable accordion header row
            let (hdr_rect, hdr_resp) =
                ui.allocate_exact_size(Vec2::new(inner_w, 24.0), Sense::click());
            let hdr_resp = hdr_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            if hdr_resp.hovered() {
                ui.painter().rect_filled(
                    hdr_rect.expand2(Vec2::new(4.0, 2.0)),
                    CornerRadius::same(tokens::radius::MD),
                    palette.accent_soft,
                );
            }

            // Crisp blue pill indicator dot when expanded
            let dot_col = if expanded {
                palette.accent
            } else {
                palette.text_muted
            };
            let dot_rect = Rect::from_center_size(
                Pos2::new(hdr_rect.left() + 3.0, hdr_rect.center().y),
                Vec2::new(3.5, if expanded { 12.0 } else { 6.0 }),
            );
            ui.painter()
                .rect_filled(dot_rect, CornerRadius::same(2), dot_col);

            let text_col = if expanded || hdr_resp.hovered() {
                palette.text_primary
            } else {
                palette.text_secondary
            };
            let label_rect = Rect::from_min_max(
                Pos2::new(hdr_rect.left() + 12.0, hdr_rect.top()),
                Pos2::new(hdr_rect.right() - 20.0, hdr_rect.bottom()),
            );
            let title_font = egui::FontId::new(tokens::text::CAPTION, egui::FontFamily::Proportional);
            let title_galley = ui.painter().layout(
                title.to_string(),
                title_font,
                text_col,
                label_rect.width().max(20.0),
            );
            let text_y = label_rect.center().y - title_galley.size().y * 0.5;
            ui.painter()
                .galley(Pos2::new(label_rect.left(), text_y), title_galley, text_col);

            // Crisp geometric vector chevron (right when collapsed, down when expanded)
            let c = Pos2::new(hdr_rect.right() - 8.0, hdr_rect.center().y);
            let chev_col = if expanded {
                palette.accent
            } else {
                palette.text_muted
            };
            let chev_stroke = Stroke::new(1.6, chev_col);
            if expanded {
                ui.painter().line_segment(
                    [Pos2::new(c.x - 4.0, c.y - 2.0), Pos2::new(c.x, c.y + 2.5)],
                    chev_stroke,
                );
                ui.painter().line_segment(
                    [Pos2::new(c.x, c.y + 2.5), Pos2::new(c.x + 4.0, c.y - 2.0)],
                    chev_stroke,
                );
            } else {
                ui.painter().line_segment(
                    [Pos2::new(c.x - 2.0, c.y - 4.0), Pos2::new(c.x + 2.5, c.y)],
                    chev_stroke,
                );
                ui.painter().line_segment(
                    [Pos2::new(c.x + 2.5, c.y), Pos2::new(c.x - 2.0, c.y + 4.0)],
                    chev_stroke,
                );
            }

            if hdr_resp.clicked() {
                on_toggle();
            }

            let _ = id_salt;
            if expanded {
                ui.add_space(6.0);
                let line_y = ui.cursor().top();
                ui.painter().line_segment(
                    [
                        Pos2::new(hdr_rect.left(), line_y),
                        Pos2::new(hdr_rect.right(), line_y),
                    ],
                    Stroke::new(1.0, palette.border),
                );
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(inner_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(inner_w);
                        ui.set_max_width(inner_w);
                        add_contents(ui);
                    },
                );
            }
        });
}

/// Layer 3: Ceramic elevated card with soft ambient drop shadow, guaranteed top-down vertical flow,
/// and optional eyebrow heading.
pub fn section_card(
    ui: &mut Ui,
    palette: &MacPalette,
    title: Option<&str>,
    add_contents: impl FnOnce(&mut Ui),
) {
    let pad = tokens::space::MD;
    let outer_w = ui.available_width().max(80.0);
    // Reserve padding on both sides plus 1px left/right border stroke so cards never overflow parents.
    let inner_w = (outer_w - pad * 2.0 - 2.0).max(40.0);
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0, palette.border))
        .shadow(palette.soft_tile_shadow())
        .corner_radius(CornerRadius::same(tokens::radius::CARD))
        .inner_margin(Margin::same(pad as i8))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 0.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    if let Some(heading) = title {
                        ui.add(
                            egui::Label::new(semibold(
                                heading,
                                tokens::text::MICRO,
                                palette.text_muted,
                            ))
                            .truncate(),
                        );
                        ui.add_space(tokens::space::SM);
                    }
                    add_contents(ui);
                },
            );
        });
}

/// Consistent panel header with optional close button (used when shown as a side inspector).
pub fn drawer_header(
    ui: &mut Ui,
    palette: &MacPalette,
    title: &str,
    subtitle: &str,
    show_close: bool,
    on_close: &mut bool,
) {
    let total_w = ui.available_width().max(60.0);
    let close_reserve = if show_close { 32.0 } else { 0.0 };
    let text_w = (total_w - close_reserve).max(40.0);
    ui.horizontal(|ui| {
        ui.set_max_width(total_w);
        ui.allocate_ui_with_layout(
            Vec2::new(text_w, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.add(
                    egui::Label::new(semibold(title, tokens::text::TITLE, palette.text_primary))
                        .truncate(),
                );
                if !subtitle.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(subtitle)
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        )
                        .truncate(),
                    );
                }
            },
        );
        if show_close {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let close_btn = ui
                    .add(
                        egui::Button::new(semibold("×", 14.0, palette.text_secondary))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(tokens::radius::SM))
                            .min_size(Vec2::new(26.0, 26.0)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Esc");
                if close_btn.clicked() {
                    *on_close = true;
                }
            });
        }
    });
    ui.add_space(tokens::space::SM);
}

/// Segmented option pill with Royal Blue active state.
pub fn segment_button(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    palette: &MacPalette,
    min_w: f32,
) -> Response {
    let (fill, stroke, text_col) = if selected {
        (
            palette.accent,
            Stroke::new(1.0, palette.accent),
            Color32::WHITE,
        )
    } else {
        (
            palette.control_bg,
            Stroke::new(1.0, palette.border),
            palette.text_secondary,
        )
    };
    ui.add_sized(
        Vec2::new(min_w.max(24.0), 26.0),
        egui::Button::new(semibold(label, tokens::text::CAPTION, text_col))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(tokens::radius::MD))
            .truncate(),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// High-contrast Obsidian Ink pill CTA button (inspired by Framer black action pills).
pub fn ink_pill_button(ui: &mut Ui, label: &str, palette: &MacPalette, min_size: Vec2) -> Response {
    ui.add(
        egui::Button::new(semibold(label, tokens::text::BODY, palette.ink_fg))
            .fill(palette.ink_bg)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(tokens::radius::PILL))
            .min_size(min_size),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Clean macOS-inspired rounded-square icon tile button.
pub fn icon_tile_button(
    ui: &mut Ui,
    icon: UiIcon,
    active: bool,
    enabled: bool,
    palette: &MacPalette,
    size: f32,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::splat(size),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );

    let fill = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        palette.accent
    } else if resp.hovered() {
        palette.control_hover
    } else {
        Color32::TRANSPARENT
    };

    let icon_col = if !enabled {
        palette.text_muted
    } else if active {
        Color32::WHITE
    } else if resp.hovered() {
        palette.text_primary
    } else {
        palette.text_secondary
    };

    if fill != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(tokens::radius::SM), fill);
    }
    paint_icon(ui.painter(), rect.shrink(size * 0.24), icon, icon_col);

    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp.on_hover_cursor(egui::CursorIcon::NotAllowed)
    }
}

/// Slim macOS-style capsule slider: sleek track + accent progress fill + crisp white knob.
pub fn tactile_pill_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    enabled: bool,
    palette: &MacPalette,
) -> bool {
    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(0.0001);

    let desired = Vec2::new(ui.available_width().max(110.0), 22.0);
    let (rect, resp) = ui.allocate_exact_size(
        desired,
        if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        },
    );

    let pad = 8.0;
    let mut changed = false;
    if enabled
        && (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let t = ((pos.x - (rect.left() + pad)) / (rect.width() - pad * 2.0).max(1.0))
            .clamp(0.0, 1.0);
        let next = min + t * span;
        if (next - *value).abs() > 0.001 {
            *value = next;
            changed = true;
        }
    }

    let t = ((*value - min) / span).clamp(0.0, 1.0);
    let track_h = 5.0;
    let track_rect = Rect::from_center_size(
        rect.center(),
        Vec2::new((rect.width() - pad * 0.5).max(16.0), track_h),
    );
    let track_col = if palette.dark_mode {
        Color32::from_rgba_unmultiplied(255, 255, 255, 28)
    } else {
        Color32::from_rgba_unmultiplied(15, 23, 42, 26)
    };

    ui.painter()
        .rect_filled(track_rect, CornerRadius::same(3), track_col);

    let knob_x = track_rect.left() + t * track_rect.width();

    let fill_col = if !enabled {
        palette.text_muted
    } else {
        palette.accent
    };
    let fill_rect = Rect::from_min_max(
        track_rect.left_top(),
        Pos2::new(knob_x.max(track_rect.left() + 4.0), track_rect.bottom()),
    );
    ui.painter()
        .rect_filled(fill_rect, CornerRadius::same(3), fill_col);

    let knob_center = Pos2::new(knob_x, track_rect.center().y);
    let knob_r = if resp.hovered() || resp.dragged() {
        7.5
    } else {
        6.5
    };
    ui.painter().circle_filled(
        knob_center + Vec2::new(0.0, 1.0),
        knob_r + 0.5,
        Color32::from_black_alpha(45),
    );
    ui.painter()
        .circle_filled(knob_center, knob_r, Color32::WHITE);
    ui.painter().circle_stroke(
        knob_center,
        knob_r,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(15, 23, 42, 42)),
    );

    if enabled {
        let _ = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    changed
}

/// Status pill badge combining left-aligned colored indicator dot + semibold caption text.
/// Drawn atomically so `right_to_left` parent headers never invert the dot/label order.
pub fn status_badge(
    ui: &mut Ui,
    label: &str,
    dot_color: Color32,
    bg_color: Color32,
    border_color: Color32,
) {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::new(tokens::text::MICRO, semibold_family()),
        dot_color,
    );
    let desired = Vec2::new(galley.size().x + 28.0, 24.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let cr = CornerRadius::same(tokens::radius::PILL);
    ui.painter().rect_filled(rect, cr, bg_color);
    ui.painter()
        .rect_stroke(rect, cr, Stroke::new(1.0, border_color), StrokeKind::Inside);
    ui.painter().circle_filled(
        Pos2::new(rect.left() + 10.5, rect.center().y),
        3.4,
        dot_color,
    );
    ui.painter().galley(
        Pos2::new(
            rect.left() + 18.5,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        dot_color,
    );
}
