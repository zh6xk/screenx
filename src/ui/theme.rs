use egui::{
    Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2, Visuals,
};

use crate::state::{DisplaySettings, GlassStyle};

/// Layer 1: Primitive Design Tokens (4/8px spacing rhythm, corner radii, typography scale).
pub mod tokens {
    /// Consistent 4px/8px spatial rhythm.
    pub mod space {
        pub const XS: f32 = 4.0;
        pub const SM: f32 = 8.0;
        pub const MD: f32 = 12.0;
        pub const LG: f32 = 16.0;
        pub const XL: f32 = 24.0;
    }

    /// Consistent border-radius hierarchy.
    pub mod radius {
        pub const SM: u8 = 6;
        pub const MD: u8 = 8;
        pub const LG: u8 = 12;
        pub const CARD: u8 = 14;
        pub const PILL: u8 = 18;
    }

    /// Modular desktop utility typography scale.
    pub mod text {
        pub const CAPTION: f32 = 11.0;
        pub const BODY: f32 = 12.0;
        pub const LABEL: f32 = 13.0;
        pub const SECTION: f32 = 13.5;
        pub const TITLE: f32 = 15.5;
        pub const HEADING: f32 = 17.0;
        pub const DISPLAY: f32 = 22.0;
    }

    /// Fixed chrome dimensions.
    pub mod layout {
        pub const TITLEBAR_H: f32 = 42.0;
        pub const DRAWER_W: f32 = 296.0;
        pub const DOCK_H: f32 = 38.0;
        pub const DOCK_CLEARANCE: f32 = 60.0;
    }
}

/// Layer 2: Semantic Theme Tokens mapped cleanly for Dark & Light modes with frosted glass support.
#[derive(Clone, Copy)]
pub struct MacPalette {
    // Surfaces (ordered from back to front elevation)
    pub window_bg: Color32,
    pub chrome_bg: Color32,
    pub surface_bg: Color32,
    pub card_bg: Color32,
    pub control_bg: Color32,
    pub control_hover: Color32,
    pub pill_bg: Color32,

    // Borders & dividers
    pub border: Color32,
    pub border_strong: Color32,

    // Foreground text (WCAG AA >= 4.5:1 on paired surfaces)
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,

    // Brand & semantic accents
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub focus_ring: Color32,

    // Status tokens + soft tinted fills
    pub success: Color32,
    pub success_soft: Color32,
    pub warning: Color32,
    pub warning_soft: Color32,
    pub danger: Color32,
    pub danger_soft: Color32,

    // Overlay / stage tokens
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
            GlassStyle::FrostedAcrylic => s.glass_opacity.clamp(0.30, 0.96),
            GlassStyle::FrostedMica => (s.glass_opacity * 0.90).clamp(0.28, 0.94),
        };
        let a = |base: u8| -> u8 { ((base as f32) * alpha_scale).clamp(28.0, 255.0) as u8 };

        if s.dark_mode {
            Self {
                // Deep charcoal layered surfaces so floating chrome & cards separate cleanly
                window_bg: Color32::from_rgba_unmultiplied(18, 20, 25, a(236)),
                chrome_bg: Color32::from_rgba_unmultiplied(24, 26, 33, a(242)),
                surface_bg: Color32::from_rgba_unmultiplied(28, 31, 39, a(242)),
                card_bg: Color32::from_rgba_unmultiplied(36, 39, 49, a(232)),
                control_bg: Color32::from_rgba_unmultiplied(46, 50, 62, a(235)),
                control_hover: Color32::from_rgba_unmultiplied(60, 66, 82, 245),
                pill_bg: Color32::from_rgba_unmultiplied(46, 50, 62, a(235)),

                border: Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                border_strong: Color32::from_rgba_unmultiplied(255, 255, 255, 48),

                text_primary: Color32::from_rgb(245, 247, 252),
                text_secondary: Color32::from_rgb(174, 181, 196),
                text_muted: Color32::from_rgb(130, 137, 152),

                accent: Color32::from_rgb(10, 132, 255),
                accent_hover: Color32::from_rgb(48, 154, 255),
                accent_soft: Color32::from_rgba_unmultiplied(10, 132, 255, 48),
                focus_ring: Color32::from_rgb(90, 174, 255),

                success: Color32::from_rgb(52, 211, 102),
                success_soft: Color32::from_rgba_unmultiplied(52, 211, 102, 34),
                warning: Color32::from_rgb(255, 204, 18),
                warning_soft: Color32::from_rgba_unmultiplied(255, 184, 0, 34),
                danger: Color32::from_rgb(255, 84, 73),
                danger_soft: Color32::from_rgba_unmultiplied(255, 69, 58, 38),

                bezel_fill: Color32::from_rgb(14, 15, 18),
                bezel_stroke: Color32::from_rgba_unmultiplied(255, 255, 255, 46),
                hud_bg: Color32::from_rgba_unmultiplied(14, 16, 22, 218),
                hud_fg: Color32::from_rgb(236, 244, 255),
                toast_bg: Color32::from_rgba_unmultiplied(22, 25, 33, 246),
                toast_fg: Color32::from_rgb(244, 247, 252),
                ocr_fill: Color32::from_rgba_unmultiplied(10, 132, 255, 36),
                ocr_fill_hover: Color32::from_rgba_unmultiplied(10, 132, 255, 92),
            }
        } else {
            Self {
                window_bg: Color32::from_rgba_unmultiplied(240, 242, 247, a(240)),
                chrome_bg: Color32::from_rgba_unmultiplied(248, 249, 252, a(244)),
                surface_bg: Color32::from_rgba_unmultiplied(250, 251, 254, a(244)),
                card_bg: Color32::from_rgba_unmultiplied(255, 255, 255, a(246)),
                control_bg: Color32::from_rgba_unmultiplied(232, 235, 242, a(240)),
                control_hover: Color32::from_rgba_unmultiplied(218, 223, 234, 248),
                pill_bg: Color32::from_rgba_unmultiplied(232, 235, 242, a(240)),

                border: Color32::from_rgba_unmultiplied(15, 23, 42, 26),
                border_strong: Color32::from_rgba_unmultiplied(15, 23, 42, 46),

                text_primary: Color32::from_rgb(20, 24, 34),
                text_secondary: Color32::from_rgb(82, 90, 108),
                text_muted: Color32::from_rgb(112, 120, 136),

                accent: Color32::from_rgb(0, 118, 245),
                accent_hover: Color32::from_rgb(0, 102, 220),
                accent_soft: Color32::from_rgba_unmultiplied(0, 118, 245, 32),
                focus_ring: Color32::from_rgb(0, 118, 245),

                success: Color32::from_rgb(24, 154, 62),
                success_soft: Color32::from_rgba_unmultiplied(24, 154, 62, 26),
                warning: Color32::from_rgb(186, 114, 0),
                warning_soft: Color32::from_rgba_unmultiplied(245, 158, 11, 30),
                danger: Color32::from_rgb(220, 38, 38),
                danger_soft: Color32::from_rgba_unmultiplied(220, 38, 38, 26),

                bezel_fill: Color32::from_rgb(20, 22, 26),
                bezel_stroke: Color32::from_rgba_unmultiplied(0, 0, 0, 56),
                hud_bg: Color32::from_rgba_unmultiplied(20, 24, 32, 214),
                hud_fg: Color32::from_rgb(244, 248, 255),
                toast_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 248),
                toast_fg: Color32::from_rgb(20, 24, 34),
                ocr_fill: Color32::from_rgba_unmultiplied(0, 118, 245, 32),
                ocr_fill_hover: Color32::from_rgba_unmultiplied(0, 118, 245, 86),
            }
        }
    }

    /// Apply Layer 2 + Layer 3 visuals and spatial tokens globally to egui.
    pub fn apply_to_egui(&self, ctx: &egui::Context, dark_mode: bool) {
        let mut visuals = if dark_mode {
            Visuals::dark()
        } else {
            Visuals::light()
        };

        visuals.panel_fill = Color32::TRANSPARENT;
        visuals.window_fill = self.surface_bg;
        visuals.window_stroke = Stroke::new(1.0, self.border);
        visuals.window_corner_radius = CornerRadius::same(tokens::radius::CARD);
        visuals.extreme_bg_color = self.card_bg;
        visuals.faint_bg_color = self.control_bg;

        // Non-interactive surfaces & labels
        visuals.widgets.noninteractive.bg_fill = self.card_bg;
        visuals.widgets.noninteractive.weak_bg_fill = self.surface_bg;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(tokens::radius::MD);

        // Default interactive controls
        visuals.widgets.inactive.bg_fill = self.control_bg;
        visuals.widgets.inactive.weak_bg_fill = self.control_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, self.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(tokens::radius::MD);

        // Hover state: crisp elevation & stronger hairline without layout shift
        visuals.widgets.hovered.bg_fill = self.control_hover;
        visuals.widgets.hovered.weak_bg_fill = self.control_hover;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, self.text_primary);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(tokens::radius::MD);
        visuals.widgets.hovered.expansion = 0.0;

        // Active / pressed state
        visuals.widgets.active.bg_fill = self.accent;
        visuals.widgets.active.weak_bg_fill = self.accent;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, self.focus_ring);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        visuals.widgets.active.corner_radius = CornerRadius::same(tokens::radius::MD);
        visuals.widgets.active.expansion = 0.0;

        // Open / selected menu state
        visuals.widgets.open.bg_fill = self.accent_soft;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, self.accent);
        visuals.widgets.open.corner_radius = CornerRadius::same(tokens::radius::MD);

        // Selection & keyboard focus ring
        visuals.selection.bg_fill = self.accent;
        visuals.selection.stroke = Stroke::new(1.5, self.focus_ring);

        ctx.set_visuals(visuals);

        // Apply consistent 4/8px spacing rhythm globally
        let active_theme = if dark_mode {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        ctx.style_mut_of(active_theme, |style| {
            style.spacing.item_spacing = Vec2::new(tokens::space::SM, tokens::space::SM);
            style.spacing.button_padding = Vec2::new(10.0, 5.0);
            style.spacing.interact_size = Vec2::new(36.0, 26.0);
            style.spacing.slider_width = 160.0;
            style.interaction.tooltip_delay = 0.25;
        });
    }
}

/// Layer 3: Reusable grouped card container with consistent padding, radius, and hairline border.
pub fn section_card(
    ui: &mut Ui,
    palette: &MacPalette,
    title: Option<&str>,
    add_contents: impl FnOnce(&mut Ui),
) {
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(tokens::radius::LG))
        .inner_margin(Margin::same(tokens::space::MD as i8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if let Some(heading) = title {
                ui.label(
                    RichText::new(heading)
                        .size(tokens::text::CAPTION)
                        .strong()
                        .color(palette.text_secondary),
                );
                ui.add_space(tokens::space::XS);
            }
            add_contents(ui);
        });
}

/// Layer 3: Consistent drawer header with title and close button.
pub fn drawer_header(ui: &mut Ui, palette: &MacPalette, title: &str, on_close: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .size(tokens::text::TITLE)
                .strong()
                .color(palette.text_primary),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let close_btn = ui
                .add(
                    egui::Button::new(
                        RichText::new("×")
                            .size(14.0)
                            .strong()
                            .color(palette.text_secondary),
                    )
                    .fill(palette.control_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(tokens::radius::SM))
                    .min_size(Vec2::new(24.0, 24.0)),
                )
                .on_hover_text("Close panel (Esc)");
            if close_btn.clicked() {
                *on_close = true;
            }
        });
    });
    ui.add_space(tokens::space::SM);
}

/// Layer 3: Segmented option button with clear selected/unselected visual states.
pub fn segment_button(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    palette: &MacPalette,
    min_w: f32,
) -> egui::Response {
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
            palette.text_primary,
        )
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(tokens::text::BODY).strong().color(text_col))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(tokens::radius::MD))
            .min_size(Vec2::new(min_w, 26.0)),
    )
}

/// Layer 3: Status pill badge combining dot + text (never color-only).
pub fn status_badge(
    ui: &mut Ui,
    label: &str,
    dot_color: Color32,
    bg_color: Color32,
    border_color: Color32,
) {
    Frame::new()
        .fill(bg_color)
        .stroke(Stroke::new(1.0, border_color))
        .corner_radius(CornerRadius::same(tokens::radius::PILL))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 3.2, dot_color);
                ui.label(
                    RichText::new(label)
                        .size(tokens::text::CAPTION)
                        .strong()
                        .color(dot_color),
                );
            });
        });
}
