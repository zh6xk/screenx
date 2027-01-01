#![allow(dead_code)]

use std::f32::consts::TAU;
use std::sync::Arc;

use egui::{
    Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Layout,
    Margin, Pos2, Rect, Response, RichText, Sense, Shadow, Shape, Stroke, StrokeKind, Ui, Vec2,
    Visuals,
};

use crate::state::{DisplaySettings, GlassStyle};

/// Layer 1: Primitive Design Tokens (strict 4px grid, nested radii, integer type scale).
pub mod tokens {
    pub mod space {
        pub const XS: f32 = 4.0;
        pub const SM: f32 = 8.0;
        pub const MD: f32 = 12.0;
        pub const LG: f32 = 16.0;
        pub const XL: f32 = 24.0;
    }

    pub mod radius {
        pub const XS: u8 = 4;
        pub const SM: u8 = 6;
        pub const MD: u8 = 8;
        pub const LG: u8 = 10;
        pub const CARD: u8 = 12;
        pub const HERO: u8 = 16;
    }

    pub mod text {
        pub const MICRO: f32 = 11.0;
        pub const CAPTION: f32 = 12.0;
        pub const BODY: f32 = 13.0;
        pub const LABEL: f32 = 13.0;
        pub const SECTION: f32 = 14.0;
        pub const TITLE: f32 = 16.0;
        pub const HEADING: f32 = 18.0;
        pub const KPI: f32 = 22.0;
    }

    pub mod layout {
        pub const SIDEBAR_W: f32 = 240.0;
        pub const SIDEBAR_RAIL_W: f32 = 72.0;
        pub const TOPBAR_H: f32 = 40.0;
        pub const INSPECTOR_W: f32 = 312.0;
        pub const DOCK_H: f32 = 44.0;
        pub const DOCK_CLEARANCE: f32 = 64.0;
    }
}

/// Installs native Windows UI fonts (Segoe UI Regular + Semibold) plus a real monospace font
/// (Cascadia Mono / Consolas) for tabular technical telemetry, timers, and keycaps.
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

    let mono_bytes = ["CascadiaMono.ttf", "consola.ttf", "lucon.ttf"]
        .into_iter()
        .find_map(|name| std::fs::read(fonts_dir.join(name)).ok());

    let mut mono_chain = Vec::with_capacity(2);
    if let Some(bytes) = mono_bytes {
        fonts.font_data.insert(
            "sys_mono".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        mono_chain.push("sys_mono".to_owned());
    }

    if fonts.font_data.contains_key("segoe_regular") {
        fonts.families.insert(
            FontFamily::Proportional,
            vec!["segoe_regular".to_owned()],
        );
        mono_chain.push("segoe_regular".to_owned());
        semibold_chain.push("segoe_regular".to_owned());
    } else if !semibold_chain.is_empty() {
        fonts
            .families
            .insert(FontFamily::Proportional, semibold_chain.clone());
        mono_chain.extend(semibold_chain.iter().cloned());
    }

    fonts.families.insert(FontFamily::Monospace, mono_chain);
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

pub fn mono(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, FontFamily::Monospace))
        .color(color)
}

/// Signature 6px studio tally indicator dot.
pub fn paint_tally_dot(ui: &mut Ui, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(8.0, 12.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.0, color);
    resp
}

/// Layer 2: Neutral Graphite Studio Palette (Dark) & Zinc Paper Palette (Light).
/// Surfaces and borders stay strictly neutral so mirrored device video carries the color.
#[derive(Clone, Copy)]
pub struct MacPalette {
    pub dark_mode: bool,

    // Layered neutral surfaces
    pub window_bg: Color32,
    pub stage_bg: Color32,
    pub topbar_bg: Color32,
    pub surface_bg: Color32,
    pub card_bg: Color32,
    pub subcard_bg: Color32,
    pub control_bg: Color32,
    pub control_hover: Color32,

    // High-contrast primary action (off-white on dark, obsidian on light)
    pub ink_bg: Color32,
    pub ink_fg: Color32,

    // Neutral hairlines & subtle light-mode shadow
    pub border: Color32,
    pub border_strong: Color32,
    pub shadow_color: Color32,

    // Three text roles
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,

    // Single restrained signal-blue accent (>= 4.5:1 contrast for both fills and ink)
    pub accent: Color32,
    pub accent_text: Color32,
    pub accent_soft: Color32,
    pub focus_ring: Color32,

    // Semantic studio tally colors (text/dot tone, high-contrast button fill, soft tint)
    pub success: Color32,
    pub success_bg: Color32,
    pub success_soft: Color32,
    pub warning: Color32,
    pub warning_bg: Color32,
    pub warning_soft: Color32,
    pub danger: Color32,
    pub danger_bg: Color32,
    pub danger_soft: Color32,

    // Overlay / toast tokens
    pub toast_bg: Color32,
    pub toast_fg: Color32,
    pub ocr_fill: Color32,
    pub ocr_fill_hover: Color32,
}

impl MacPalette {
    /// Fixed dark Graphite palette for the active video stage & streaming control bar.
    pub fn dark_studio() -> Self {
        Self::build(true, 1.0)
    }

    pub fn from_settings(s: &DisplaySettings) -> Self {
        let alpha_scale = match s.glass_style {
            GlassStyle::Solid => 1.0,
            GlassStyle::FrostedAcrylic => s.glass_opacity.clamp(0.35, 0.98),
            GlassStyle::FrostedMica => (s.glass_opacity * 0.92).clamp(0.32, 0.96),
        };
        Self::build(s.dark_mode, alpha_scale)
    }

    fn build(dark_mode: bool, alpha_scale: f32) -> Self {
        let a = |base: u8| -> u8 { ((base as f32) * alpha_scale).clamp(48.0, 255.0) as u8 };

        if dark_mode {
            // Fresh Midnight Sapphire & Vivid Azure Blue Dark Palette
            Self {
                dark_mode: true,
                window_bg: Color32::from_rgba_unmultiplied(10, 16, 28, a(255)),
                stage_bg: Color32::from_rgb(7, 11, 20),
                topbar_bg: Color32::from_rgba_unmultiplied(11, 18, 32, a(255)),
                surface_bg: Color32::from_rgba_unmultiplied(13, 21, 37, a(255)),
                card_bg: Color32::from_rgb(19, 30, 52),
                subcard_bg: Color32::from_rgb(24, 38, 65),
                control_bg: Color32::from_rgb(28, 44, 75),
                control_hover: Color32::from_rgb(39, 60, 100),

                ink_bg: Color32::from_rgb(239, 246, 255),
                ink_fg: Color32::from_rgb(12, 27, 51),

                border: Color32::from_rgba_unmultiplied(147, 197, 253, 24),
                border_strong: Color32::from_rgba_unmultiplied(96, 165, 250, 52),
                shadow_color: Color32::from_rgba_unmultiplied(3, 10, 24, 72),

                text_primary: Color32::from_rgb(240, 246, 255),
                text_secondary: Color32::from_rgb(158, 184, 222),
                text_muted: Color32::from_rgb(104, 134, 178),

                accent: Color32::from_rgb(37, 140, 255),
                accent_text: Color32::from_rgb(96, 165, 250),
                accent_soft: Color32::from_rgba_unmultiplied(37, 140, 255, 42),
                focus_ring: Color32::from_rgb(96, 165, 250),

                success: Color32::from_rgb(52, 211, 153),
                success_bg: Color32::from_rgb(16, 163, 108),
                success_soft: Color32::from_rgba_unmultiplied(16, 185, 129, 34),
                warning: Color32::from_rgb(251, 191, 36),
                warning_bg: Color32::from_rgb(202, 120, 4),
                warning_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 32),
                danger: Color32::from_rgb(248, 113, 113),
                danger_bg: Color32::from_rgb(220, 38, 38),
                danger_soft: Color32::from_rgba_unmultiplied(239, 68, 68, 34),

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
                stage_bg: Color32::from_rgb(7, 11, 20),
                topbar_bg: Color32::from_rgba_unmultiplied(244, 249, 255, a(255)),
                surface_bg: Color32::from_rgba_unmultiplied(241, 247, 254, a(255)),
                card_bg: Color32::from_rgb(255, 255, 255),
                subcard_bg: Color32::from_rgb(238, 245, 255),
                control_bg: Color32::from_rgb(226, 237, 252),
                control_hover: Color32::from_rgb(207, 226, 250),

                ink_bg: Color32::from_rgb(12, 27, 51),
                ink_fg: Color32::WHITE,

                border: Color32::from_rgba_unmultiplied(30, 64, 175, 24),
                border_strong: Color32::from_rgba_unmultiplied(29, 116, 245, 52),
                shadow_color: Color32::from_rgba_unmultiplied(29, 78, 216, 18),

                text_primary: Color32::from_rgb(12, 27, 51),
                text_secondary: Color32::from_rgb(56, 84, 126),
                text_muted: Color32::from_rgb(98, 126, 168),

                accent: Color32::from_rgb(29, 116, 245),
                accent_text: Color32::from_rgb(29, 116, 245),
                accent_soft: Color32::from_rgba_unmultiplied(29, 116, 245, 28),
                focus_ring: Color32::from_rgb(59, 130, 246),

                success: Color32::from_rgb(16, 163, 108),
                success_bg: Color32::from_rgb(16, 163, 108),
                success_soft: Color32::from_rgba_unmultiplied(16, 185, 129, 24),
                warning: Color32::from_rgb(202, 120, 4),
                warning_bg: Color32::from_rgb(202, 120, 4),
                warning_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 26),
                danger: Color32::from_rgb(225, 45, 57),
                danger_bg: Color32::from_rgb(225, 45, 57),
                danger_soft: Color32::from_rgba_unmultiplied(239, 68, 68, 22),

                toast_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 252),
                toast_fg: Color32::from_rgb(12, 27, 51),
                ocr_fill: Color32::from_rgba_unmultiplied(29, 116, 245, 30),
                ocr_fill_hover: Color32::from_rgba_unmultiplied(14, 165, 233, 82),
            }
        }
    }

    /// Surface depth: shadows only on light theme; dark cards rely on surface steps and hairlines.
    pub fn card_shadow(&self) -> Shadow {
        if self.dark_mode {
            Shadow::NONE
        } else {
            Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: self.shadow_color,
            }
        }
    }

    pub fn soft_tile_shadow(&self) -> Shadow {
        if self.dark_mode {
            Shadow::NONE
        } else {
            Shadow {
                offset: [0, 1],
                blur: 4,
                spread: 0,
                color: self.shadow_color,
            }
        }
    }

    /// Soft neutral shadow for floating overlays (toasts, popups) on both light and dark.
    pub fn floating_shadow(&self) -> Shadow {
        Shadow {
            offset: [0, 4],
            blur: 14,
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
        visuals.window_stroke = Stroke::new(1.0, self.border_strong);
        visuals.window_corner_radius = CornerRadius::same(tokens::radius::CARD);
        visuals.window_shadow = self.floating_shadow();
        visuals.extreme_bg_color = self.subcard_bg;
        visuals.faint_bg_color = self.control_bg;

        visuals.widgets.noninteractive.bg_fill = self.card_bg;
        visuals.widgets.noninteractive.weak_bg_fill = self.surface_bg;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(tokens::radius::MD);

        visuals.widgets.inactive.bg_fill = self.control_bg;
        visuals.widgets.inactive.weak_bg_fill = self.control_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(
            1.0,
            if dark_mode {
                Color32::from_rgba_unmultiplied(147, 197, 253, 44)
            } else {
                Color32::from_rgba_unmultiplied(30, 64, 175, 40)
            },
        );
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

        visuals.widgets.open.bg_fill = self.control_hover;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, self.border_strong);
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
            style.spacing.button_padding = Vec2::new(12.0, 6.0);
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
    let sw = (s * 0.105).clamp(1.4, 1.75);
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

/// Collapsible single-open accordion section card on the 4px grid.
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
    let pad_x = tokens::space::MD;
    let pad_y = tokens::space::SM;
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
                ui.allocate_exact_size(Vec2::new(inner_w, 28.0), Sense::click());
            let hdr_resp = hdr_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            if hdr_resp.hovered() {
                ui.painter().rect_filled(
                    hdr_rect.expand2(Vec2::new(4.0, 0.0)),
                    CornerRadius::same(tokens::radius::MD),
                    palette.control_bg,
                );
            }

            // Active accent bar when expanded, quiet muted dot when collapsed
            let dot_col = if expanded {
                palette.accent
            } else {
                palette.text_muted
            };
            let dot_rect = Rect::from_center_size(
                Pos2::new(hdr_rect.left() + 3.0, hdr_rect.center().y),
                Vec2::new(3.0, if expanded { 12.0 } else { 4.0 }),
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
            let title_font = FontId::new(tokens::text::BODY, semibold_family());
            let title_galley = ui.painter().layout(
                title.to_string(),
                title_font,
                text_col,
                label_rect.width().max(20.0),
            );
            let text_y = label_rect.center().y - title_galley.size().y * 0.5;
            ui.painter()
                .galley(Pos2::new(label_rect.left(), text_y), title_galley, text_col);

            // Geometric vector chevron (right when collapsed, down when expanded)
            let c = Pos2::new(hdr_rect.right() - 8.0, hdr_rect.center().y);
            let chev_col = if expanded {
                palette.text_primary
            } else {
                palette.text_muted
            };
            let chev_stroke = Stroke::new(1.5, chev_col);
            if expanded {
                ui.painter().line_segment(
                    [Pos2::new(c.x - 4.0, c.y - 2.0), Pos2::new(c.x, c.y + 2.0)],
                    chev_stroke,
                );
                ui.painter().line_segment(
                    [Pos2::new(c.x, c.y + 2.0), Pos2::new(c.x + 4.0, c.y - 2.0)],
                    chev_stroke,
                );
            } else {
                ui.painter().line_segment(
                    [Pos2::new(c.x - 2.0, c.y - 4.0), Pos2::new(c.x + 2.0, c.y)],
                    chev_stroke,
                );
                ui.painter().line_segment(
                    [Pos2::new(c.x + 2.0, c.y), Pos2::new(c.x - 2.0, c.y + 4.0)],
                    chev_stroke,
                );
            }

            if hdr_resp.clicked() {
                on_toggle();
            }

            let _ = id_salt;
            if expanded {
                ui.add_space(tokens::space::XS);
                let line_y = ui.cursor().top();
                ui.painter().line_segment(
                    [
                        Pos2::new(hdr_rect.left(), line_y),
                        Pos2::new(hdr_rect.right(), line_y),
                    ],
                    Stroke::new(1.0, palette.border),
                );
                ui.add_space(tokens::space::XS);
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

/// Elevated neutral card container with crisp hairline border and top-down vertical flow.
pub fn section_card(
    ui: &mut Ui,
    palette: &MacPalette,
    title: Option<&str>,
    add_contents: impl FnOnce(&mut Ui),
) {
    section_card_padded(ui, palette, tokens::space::LG, title, add_contents);
}

pub fn section_card_padded(
    ui: &mut Ui,
    palette: &MacPalette,
    pad: f32,
    title: Option<&str>,
    add_contents: impl FnOnce(&mut Ui),
) {
    let outer_w = ui.available_width().max(80.0);
    let inner_w = (outer_w - pad * 2.0 - 2.0).max(40.0);
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0, palette.border))
        .shadow(palette.card_shadow())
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
                                tokens::text::CAPTION,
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

/// Consistent panel header with optional close button.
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
        ui.set_min_height(28.0);
        ui.set_max_width(total_w);
        ui.allocate_ui_with_layout(
            Vec2::new(text_w, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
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
                        egui::Button::new(semibold("×", tokens::text::SECTION, palette.text_muted))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(tokens::radius::SM))
                            .min_size(Vec2::new(28.0, 28.0)),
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

/// Segmented option button with signal-blue active state (>= 5.1:1 contrast).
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
        Vec2::new(min_w.max(24.0), 28.0),
        egui::Button::new(semibold(label, tokens::text::CAPTION, text_col))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(tokens::radius::MD))
            .truncate(),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Primary CTA button in Vivid Azure / Royal Blue with crisp white label.
pub fn primary_button(ui: &mut Ui, label: &str, palette: &MacPalette, min_size: Vec2) -> Response {
    ui.add_sized(
        min_size,
        egui::Button::new(semibold(label, tokens::text::CAPTION, Color32::WHITE))
            .fill(palette.accent)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(tokens::radius::MD))
            .truncate(),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Quiet rounded-square icon button (surface step + hairline when active, neutral at rest).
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
        palette.control_hover
    } else if resp.hovered() {
        palette.control_bg
    } else {
        Color32::TRANSPARENT
    };

    let icon_col = if !enabled {
        palette.text_muted
    } else if active || resp.hovered() {
        palette.text_primary
    } else {
        palette.text_secondary
    };

    let cr = CornerRadius::same(tokens::radius::SM);
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, cr, fill);
    }
    if active && enabled {
        ui.painter()
            .rect_stroke(rect, cr, Stroke::new(1.0, palette.border_strong), StrokeKind::Inside);
    }
    paint_icon(ui.painter(), rect.shrink(size * 0.24), icon, icon_col);

    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp.on_hover_cursor(egui::CursorIcon::NotAllowed)
    }
}

/// Tactile slider on the 4px grid: neutral track, signal-blue progress fill, crisp white thumb.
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

    let desired = Vec2::new(ui.available_width().max(110.0), 24.0);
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
    let track_h = 4.0;
    let track_rect = Rect::from_center_size(
        rect.center(),
        Vec2::new((rect.width() - pad * 0.5).max(16.0), track_h),
    );
    let track_col = if palette.dark_mode {
        Color32::from_rgba_unmultiplied(244, 244, 245, 24)
    } else {
        Color32::from_rgba_unmultiplied(24, 24, 27, 22)
    };

    ui.painter()
        .rect_filled(track_rect, CornerRadius::same(2), track_col);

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
        .rect_filled(fill_rect, CornerRadius::same(2), fill_col);

    let knob_center = Pos2::new(knob_x, track_rect.center().y);
    let knob_r = if resp.hovered() || resp.dragged() {
        7.0
    } else {
        6.0
    };
    ui.painter()
        .circle_filled(knob_center, knob_r, Color32::WHITE);
    ui.painter().circle_stroke(
        knob_center,
        knob_r,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 56)),
    );

    if enabled {
        let _ = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    changed
}
