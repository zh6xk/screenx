use egui::{Color32, CornerRadius, Stroke, Visuals};

use crate::state::{DisplaySettings, GlassStyle};

/// Authentic macOS-inspired color tokens for Dark & Light modes with frosted glass support.
#[derive(Clone, Copy)]
pub struct MacPalette {
    pub window_bg: Color32,
    pub surface_bg: Color32,
    pub card_bg: Color32,
    pub pill_bg: Color32,
    pub border: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
}

impl MacPalette {
    pub fn from_settings(s: &DisplaySettings) -> Self {
        let alpha_scale = match s.glass_style {
            GlassStyle::Solid => 1.0,
            GlassStyle::FrostedAcrylic => s.glass_opacity.clamp(0.25, 0.96),
            GlassStyle::FrostedMica => (s.glass_opacity * 0.88).clamp(0.22, 0.92),
        };
        let a = |base: u8| -> u8 { ((base as f32) * alpha_scale).clamp(20.0, 255.0) as u8 };

        if s.dark_mode {
            Self {
                window_bg: Color32::from_rgba_unmultiplied(24, 25, 30, a(230)),
                surface_bg: Color32::from_rgba_unmultiplied(34, 36, 44, a(228)),
                card_bg: Color32::from_rgba_unmultiplied(44, 46, 56, a(215)),
                pill_bg: Color32::from_rgba_unmultiplied(54, 57, 68, a(220)),
                border: Color32::from_rgba_unmultiplied(255, 255, 255, 26),
                text_primary: Color32::from_rgb(242, 244, 248),
                text_secondary: Color32::from_rgb(158, 164, 178),
                accent: Color32::from_rgb(10, 132, 255),
                accent_soft: Color32::from_rgba_unmultiplied(10, 132, 255, 42),
                success: Color32::from_rgb(48, 209, 88),
                warning: Color32::from_rgb(255, 214, 10),
                danger: Color32::from_rgb(255, 69, 58),
            }
        } else {
            Self {
                window_bg: Color32::from_rgba_unmultiplied(244, 245, 248, a(235)),
                surface_bg: Color32::from_rgba_unmultiplied(255, 255, 255, a(225)),
                card_bg: Color32::from_rgba_unmultiplied(255, 255, 255, a(235)),
                pill_bg: Color32::from_rgba_unmultiplied(232, 234, 240, a(225)),
                border: Color32::from_rgba_unmultiplied(0, 0, 0, 22),
                text_primary: Color32::from_rgb(24, 26, 32),
                text_secondary: Color32::from_rgb(104, 110, 124),
                accent: Color32::from_rgb(0, 122, 255),
                accent_soft: Color32::from_rgba_unmultiplied(0, 122, 255, 32),
                success: Color32::from_rgb(40, 205, 65),
                warning: Color32::from_rgb(255, 159, 10),
                danger: Color32::from_rgb(255, 59, 48),
            }
        }
    }

    pub fn apply_to_egui(&self, ctx: &egui::Context, dark_mode: bool) {
        let mut visuals = if dark_mode {
            Visuals::dark()
        } else {
            Visuals::light()
        };

        visuals.panel_fill = Color32::TRANSPARENT;
        visuals.window_fill = self.surface_bg;
        visuals.window_stroke = Stroke::new(1.0, self.border);
        visuals.window_corner_radius = CornerRadius::same(14);
        visuals.widgets.noninteractive.bg_fill = self.card_bg;
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.inactive.bg_fill = self.pill_bg;
        visuals.widgets.inactive.weak_bg_fill = self.pill_bg;
        visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
        visuals.widgets.hovered.bg_fill = self.accent_soft;
        visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
        visuals.widgets.active.bg_fill = self.accent;
        visuals.widgets.active.corner_radius = CornerRadius::same(8);
        visuals.selection.bg_fill = self.accent;
        visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);

        ctx.set_visuals(visuals);
    }
}
