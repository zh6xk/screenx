use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2};

use crate::i18n::AppLanguage;
use crate::ocr;
use crate::state::{
    DiscoveredDevice, DisplaySettings, HwDecoderMode, OcrResult, RecordEncoderMode, RecordMicMode,
    RecordQualityPreset, VSyncMode, VideoColorSpace, VideoRenderEngine,
};
use crate::ui::theme::{
    MacPalette, UiIcon, accordion_section_card, drawer_header, ink_pill_button, paint_icon,
    section_card, segment_button, semibold, tactile_pill_slider, tokens,
};
use crate::streamer::{
    ChatEventKind, ChatMessage, LiveChatBuffer, LiveStreamHealthSnapshot, StreamPlatform,
    StreamResolution, StreamStatus, StreamTarget, TargetHealth,
};
use crate::streamlabs_tiktok::{TikTokAccountInfo, TikTokGameCategory};
use crate::updater::{ReleaseInfo, UpdateInstallState};

#[derive(Debug, Clone)]
pub struct LiveStreamUiState {
    pub targets: Vec<StreamTarget>,
    pub show_key: bool,
    pub resolution: StreamResolution,
    pub video_bitrate_kbps: u32,
    pub fps: u32,
    pub status: StreamStatus,
    pub elapsed_secs: u64,
    pub active_encoder: String,
    pub active_target_count: usize,
    pub active_warning: Option<String>,
    pub health: LiveStreamHealthSnapshot,
    pub chat_status_text: String,
    pub chat_error: Option<String>,
    pub chat_listener_active: bool,
    pub chat_panel_open: bool,
    pub yt_logged_in: bool,
    pub yt_account_label: String,
    pub tt_logged_in: bool,
    pub tt_account_label: String,
    pub login_busy: Option<StreamPlatform>,
    pub yt_viewers: Option<u64>,
    pub tt_viewers: Option<u64>,
    pub chat_messages: Vec<ChatMessage>,
    // Native Streamlabs TikTok Token & Live Generator state
    pub tt_slabs_token: String,
    pub tt_slabs_show_token: bool,
    pub tt_slabs_busy: bool,
    pub tt_slabs_oauth_waiting: bool,
    pub tt_slabs_status: String,
    pub tt_slabs_error: Option<String>,
    pub tt_slabs_account: Option<TikTokAccountInfo>,
    pub tt_slabs_title: String,
    pub tt_slabs_game_query: String,
    pub tt_slabs_game_id: String,
    pub tt_slabs_game_suggestions: Vec<TikTokGameCategory>,
    pub tt_slabs_mature: bool,
    pub tt_slabs_active_stream_id: Option<String>,
    // Native Google OAuth 2.0 (YouTube Data API v3) state
    pub yt_oauth_client_id: String,
    pub yt_oauth_client_secret: String,
    pub yt_oauth_logged_in: bool,
    pub yt_oauth_channel_title: String,
    pub yt_oauth_waiting: bool,
    pub yt_oauth_status: String,
    pub yt_oauth_error: Option<String>,
    pub yt_auto_broadcast: bool,
}

impl Default for LiveStreamUiState {
    fn default() -> Self {
        let _ = LiveChatBuffer::new;
        Self {
            targets: vec![
                StreamTarget::new(StreamPlatform::YouTube, true),
                StreamTarget::new(StreamPlatform::TikTok, false),
                StreamTarget::new(StreamPlatform::Custom, false),
            ],
            show_key: false,
            resolution: StreamResolution::P1080,
            video_bitrate_kbps: 9000,
            fps: 60,
            status: StreamStatus::Offline,
            elapsed_secs: 0,
            active_encoder: String::new(),
            active_target_count: 0,
            active_warning: None,
            health: LiveStreamHealthSnapshot::default(),
            chat_status_text: String::new(),
            chat_error: None,
            chat_listener_active: false,
            chat_panel_open: true,
            yt_logged_in: false,
            yt_account_label: String::new(),
            tt_logged_in: false,
            tt_account_label: String::new(),
            login_busy: None,
            yt_viewers: None,
            tt_viewers: None,
            chat_messages: Vec::new(),
            tt_slabs_token: String::new(),
            tt_slabs_show_token: false,
            tt_slabs_busy: false,
            tt_slabs_oauth_waiting: false,
            tt_slabs_status: String::new(),
            tt_slabs_error: None,
            tt_slabs_account: None,
            tt_slabs_title: String::new(),
            tt_slabs_game_query: String::new(),
            tt_slabs_game_id: String::new(),
            tt_slabs_game_suggestions: Vec::new(),
            tt_slabs_mature: false,
            tt_slabs_active_stream_id: None,
            yt_oauth_client_id: String::new(),
            yt_oauth_client_secret: String::new(),
            yt_oauth_logged_in: false,
            yt_oauth_channel_title: String::new(),
            yt_oauth_waiting: false,
            yt_oauth_status: String::new(),
            yt_oauth_error: None,
            yt_auto_broadcast: false,
        }
    }
}

/// Draws a compact crisp vector logo for YouTube / TikTok / Custom (0 KB image asset overhead).
fn paint_platform_logo(ui: &mut Ui, platform: StreamPlatform) {
    let size = Vec2::new(15.0, 12.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let p = ui.painter();
    let c = rect.center();

    match platform {
        StreamPlatform::YouTube => {
            p.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(255, 0, 0));
            let tri = vec![
                egui::pos2(c.x - 2.0, c.y - 3.0),
                egui::pos2(c.x - 2.0, c.y + 3.0),
                egui::pos2(c.x + 3.0, c.y),
            ];
            p.add(egui::Shape::convex_polygon(tri, Color32::WHITE, Stroke::NONE));
        }
        StreamPlatform::TikTok => {
            p.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(18, 18, 18));
            // Stylized cyan/magenta offset music note glyph
            let note_cyan = Color32::from_rgb(37, 244, 238);
            let note_pink = Color32::from_rgb(254, 44, 85);
            for (dx, col) in [(-0.8, note_cyan), (0.8, note_pink), (0.0, Color32::WHITE)] {
                let stem_x = c.x + 0.5 + dx;
                p.line_segment(
                    [egui::pos2(stem_x, c.y - 3.6), egui::pos2(stem_x, c.y + 2.4)],
                    Stroke::new(1.4, col),
                );
                p.circle_filled(egui::pos2(stem_x - 1.6, c.y + 2.5), 1.9, col);
                p.line_segment(
                    [egui::pos2(stem_x, c.y - 3.6), egui::pos2(stem_x + 2.6, c.y - 2.3)],
                    Stroke::new(1.3, col),
                );
            }
        }
        StreamPlatform::Custom => {
            p.circle_filled(c, 4.0, Color32::from_rgb(140, 145, 160));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Devices,
    Video,
    AudioRecording,
    LiveStream,
    Appearance,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsAccordionState {
    pub open: Option<SettingsSection>,
    pub show_all: bool,
}

impl Default for SettingsAccordionState {
    fn default() -> Self {
        Self {
            open: Some(SettingsSection::Video),
            show_all: false,
        }
    }
}

impl SettingsAccordionState {
    pub fn is_open(&self, sec: SettingsSection) -> bool {
        self.show_all || self.open == Some(sec)
    }

    pub fn toggle(&mut self, sec: SettingsSection) {
        if self.show_all {
            self.show_all = false;
            self.open = Some(sec);
        } else if self.open == Some(sec) {
            self.open = None;
        } else {
            self.open = Some(sec);
        }
    }

    pub fn toggle_show_all(&mut self) {
        self.show_all = !self.show_all;
        if !self.show_all && self.open.is_none() {
            self.open = Some(SettingsSection::Video);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDrawer {
    None,
    Ocr,
    Display,
}

#[derive(Default)]
pub struct SettingsActions {
    pub effects_dirty: bool,
    pub auto_trim_changed: Option<bool>,
    pub hevc_444_changed: Option<bool>,
    pub fast_charge_changed: Option<bool>,
    pub audio_device_changed: Option<String>,
    pub refresh_audio_devices: bool,
    pub replay_toggled: Option<bool>,
    pub replay_duration_changed: Option<u16>,
    pub save_replay_now: bool,
    pub check_updates_now: bool,
    pub start_update_install: Option<ReleaseInfo>,
    pub switch_usb_device: Option<(String, String)>,
    pub open_device_window: Option<String>,
    pub open_recordings: bool,
    pub pick_recording_dir: bool,
    pub reset_recording_dir: bool,
    pub toggle_vcam: bool,
    pub toggle_live_stream: bool,
    pub toggle_chat_listener: bool,
    pub toggle_chat_panel: bool,
    pub clear_chat: bool,
    pub open_live_chat: Option<String>,
    pub chat_login: Option<StreamPlatform>,
    pub chat_logout: Option<StreamPlatform>,
    pub tt_slabs_load_pc: bool,
    pub tt_slabs_load_web: bool,
    pub tt_slabs_cancel_web: bool,
    pub tt_slabs_verify: bool,
    pub tt_slabs_search_games: bool,
    pub yt_oauth_login: bool,
    pub yt_oauth_cancel: bool,
    pub yt_oauth_logout: bool,
    pub yt_oauth_fetch_key: bool,
    pub yt_auto_broadcast_toggled: Option<bool>,
    pub run_ocr: bool,
    pub close: bool,
}

pub struct DisplayDrawerContext<'a> {
    pub active_recordings_dir: &'a std::path::Path,
    pub audio_devices: &'a [String],
    pub devices: &'a [DiscoveredDevice],
    pub active_udid: Option<&'a str>,
    pub vcam_active: bool,
    pub has_video: bool,
    pub replay_buffered_secs: f32,
    pub replay_saving: bool,
    pub update_checking: bool,
    pub available_update: Option<&'a ReleaseInfo>,
    pub update_state: &'a UpdateInstallState,
    pub show_close: bool,
}

/// Dedicated full-height Live Chat side panel docked to the right of Settings.
pub fn draw_live_chat_panel(
    ui: &mut Ui,
    palette: &MacPalette,
    t: &crate::i18n::Strings,
    live_ui: &mut LiveStreamUiState,
    actions: &mut SettingsActions,
) {
    ui.spacing_mut().item_spacing = Vec2::new(tokens::space::SM, tokens::space::SM);

    // Header: Live Chat title + vertically centered close button
    ui.horizontal(|ui| {
        ui.set_min_height(26.0);
        ui.label(semibold(
            "Live Chat",
            tokens::text::TITLE,
            palette.text_primary,
        ));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_sized(
                    Vec2::new(26.0, 26.0),
                    egui::Button::new(semibold("×", tokens::text::SECTION, palette.text_muted))
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(tokens::radius::SM)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(t.lc_close_tip)
                .clicked()
            {
                actions.toggle_chat_panel = true;
            }
        });
    });

    // Live Chat auto-syncs with Start Live / Stop Live + Clear button
    ui.horizontal(|ui| {
        let gap = tokens::space::SM;
        let row_w = ui.available_width();
        let clear_w = if row_w < 210.0 { 54.0 } else { 72.0 };
        let status_w = (row_w - clear_w - gap).max(76.0);
        let compact = status_w < 130.0;
        let (badge_lbl, badge_bg, badge_fg) = if live_ui.chat_listener_active {
            (
                if compact { "Chat ON" } else { "Chat ON (Live)" },
                palette.success,
                Color32::WHITE,
            )
        } else {
            (
                if compact { "Chat OFF" } else { "Chat OFF (Standby)" },
                palette.control_bg,
                palette.text_secondary,
            )
        };
        if ui
            .add_sized(
                Vec2::new(status_w, 28.0),
                egui::Button::new(semibold(badge_lbl, tokens::text::CAPTION, badge_fg))
                    .fill(badge_bg)
                    .stroke(Stroke::new(
                        1.0,
                        if live_ui.chat_listener_active {
                            palette.success
                        } else {
                            palette.border
                        },
                    ))
                    .corner_radius(CornerRadius::same(tokens::radius::MD)),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(t.lc_auto_tip)
            .clicked()
        {
            actions.toggle_chat_listener = true;
        }
        if ui
            .add_sized(
                Vec2::new(clear_w, 28.0),
                egui::Button::new(semibold(
                    t.lc_clear,
                    tokens::text::CAPTION,
                    palette.text_secondary,
                ))
                    .fill(palette.control_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(tokens::radius::MD)),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            actions.clear_chat = true;
        }
    });

    // One-time browser login rows (no manual live URL required!)
    let accounts = [
        (
            StreamPlatform::YouTube,
            "YouTube",
            live_ui.yt_logged_in,
            live_ui.yt_account_label.as_str(),
        ),
        (
            StreamPlatform::TikTok,
            "TikTok",
            live_ui.tt_logged_in,
            live_ui.tt_account_label.as_str(),
        ),
    ];
    for (plat, name, logged_in, label) in accounts {
        let is_busy = live_ui.login_busy == Some(plat)
            || (plat == StreamPlatform::YouTube && live_ui.yt_oauth_waiting)
            || (plat == StreamPlatform::TikTok && live_ui.tt_slabs_oauth_waiting);
        let status_lower = live_ui.chat_status_text.to_ascii_lowercase();
        let plat_prefix = match plat {
            StreamPlatform::YouTube => "yt:",
            StreamPlatform::TikTok => "tt:",
            StreamPlatform::Custom => "",
        };
        let plat_segment = status_lower
            .split('|')
            .find(|seg| seg.trim().starts_with(plat_prefix))
            .unwrap_or("");
        let (dot_col, dot_tip) = if !logged_in {
            (palette.text_muted, t.lc_not_logged_in)
        } else if !live_ui.chat_listener_active {
            (palette.accent, t.lc_ready_tip)
        } else if plat_segment.contains("terhubung") {
            (palette.success, t.lc_connected_tip)
        } else if plat_segment.contains("gagal")
            || plat_segment.contains("error")
            || plat_segment.contains("quota")
            || plat_segment.contains("exceeded")
            || plat_segment.contains("failed")
            || plat_segment.contains("login ulang")
        {
            (palette.danger, t.lc_failed_tip)
        } else {
            (Color32::from_rgb(245, 158, 11), t.lc_connecting_tip)
        };
        ui.horizontal(|ui| {
            paint_platform_logo(ui, plat);
            let (dot_rect, dot_resp) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), egui::Sense::hover());
            ui.painter().circle_filled(dot_rect.center(), 3.5, dot_col);
            dot_resp.on_hover_text(dot_tip);
            let status_txt = if is_busy {
                format!("{name}: {}", t.lc_logging_in)
            } else if logged_in {
                if label.is_empty() {
                    name.to_string()
                } else {
                    label.to_string()
                }
            } else {
                format!("{name}: {}", t.lc_not_logged_in)
            };
            let status_col = if logged_in {
                palette.text_primary
            } else {
                palette.text_muted
            };
            let btn_w = if ui.available_width() < 160.0 { 54.0 } else { 64.0 };
            let text_w = (ui.available_width() - btn_w - tokens::space::SM).max(48.0);
            ui.allocate_ui(Vec2::new(text_w, 26.0), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(status_txt)
                            .size(tokens::text::CAPTION)
                            .color(status_col),
                    )
                    .truncate(),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (btn_lbl, btn_fill, btn_fg) = if logged_in {
                    ("Logout", palette.control_bg, palette.text_secondary)
                } else if is_busy {
                    ("...", palette.control_bg, palette.text_muted)
                } else {
                    ("Login", palette.accent, Color32::WHITE)
                };
                if ui
                    .add_enabled(
                        !is_busy,
                        egui::Button::new(semibold(btn_lbl, tokens::text::CAPTION, btn_fg))
                            .min_size(Vec2::new(btn_w, 24.0))
                            .fill(btn_fill)
                            .stroke(Stroke::new(
                                1.0,
                                if logged_in || is_busy {
                                    palette.border
                                } else {
                                    palette.accent
                                },
                            ))
                            .corner_radius(CornerRadius::same(tokens::radius::SM)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    if logged_in {
                        actions.chat_logout = Some(plat);
                    } else {
                        actions.chat_login = Some(plat);
                    }
                }
            });
        });
    }
    if let Some(err) = &live_ui.chat_error {
        ui.label(
            RichText::new(err)
                .size(tokens::text::CAPTION)
                .color(palette.danger),
        );
    }

    // Live viewer counter strip (YouTube / TikTok / Total)
    if live_ui.yt_viewers.is_some() || live_ui.tt_viewers.is_some() {
        Frame::new()
            .fill(palette.control_bg)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(CornerRadius::same(tokens::radius::SM))
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(semibold(
                        format!("{}:", t.lc_viewers),
                        tokens::text::CAPTION,
                        palette.text_secondary,
                    ));
                    if let Some(yt_v) = live_ui.yt_viewers {
                        paint_platform_logo(ui, StreamPlatform::YouTube);
                        ui.label(semibold(
                            yt_v.to_string(),
                            tokens::text::CAPTION,
                            palette.text_primary,
                        ));
                    }
                    if let Some(tt_v) = live_ui.tt_viewers {
                        paint_platform_logo(ui, StreamPlatform::TikTok);
                        ui.label(semibold(
                            tt_v.to_string(),
                            tokens::text::CAPTION,
                            palette.text_primary,
                        ));
                    }
                    if let (Some(y), Some(tk)) = (live_ui.yt_viewers, live_ui.tt_viewers) {
                        ui.label(semibold(
                            format!("• {}", y + tk),
                            tokens::text::CAPTION,
                            palette.accent,
                        ));
                    }
                });
            });
    }

    ui.add_space(tokens::space::XS);
    ui.separator();
    ui.add_space(tokens::space::XS);

    // Full-height unified chat feed (chat, joins, memberships, gifts/SuperChats — zero WebView RAM)
    let feed_h = (ui.available_height() - tokens::space::XS).max(120.0);
    if live_ui.chat_messages.is_empty() {
        let hint = if live_ui.chat_listener_active {
            if live_ui.yt_logged_in || live_ui.tt_logged_in {
                t.lc_hint_waiting
            } else {
                t.lc_hint_need_login_live
            }
        } else if live_ui.yt_logged_in || live_ui.tt_logged_in {
            t.lc_hint_ready
        } else {
            t.lc_hint_login
        };
        ui.allocate_ui(Vec2::new(ui.available_width(), feed_h), |ui| {
            ui.label(
                RichText::new(hint)
                    .size(tokens::text::CAPTION)
                    .color(palette.text_muted),
            );
        });
    } else {
        egui::ScrollArea::vertical()
            .id_salt("live-chat-side-scroll")
            .max_height(feed_h)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = tokens::space::SM;
                for msg in &live_ui.chat_messages {
                    match msg.kind {
                        ChatEventKind::Chat => {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = tokens::space::XS;
                                paint_platform_logo(ui, msg.platform);
                                ui.label(semibold(
                                    format!("{}:", msg.author),
                                    tokens::text::BODY,
                                    palette.text_primary,
                                ));
                                ui.label(
                                    RichText::new(&msg.text)
                                        .size(tokens::text::BODY)
                                        .color(palette.text_secondary),
                                );
                            });
                        }
                        ChatEventKind::Join => {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = tokens::space::XS;
                                paint_platform_logo(ui, msg.platform);
                                ui.label(
                                    RichText::new(format!("{} {}", msg.author, t.lc_joined))
                                        .size(tokens::text::CAPTION)
                                        .italics()
                                        .color(palette.text_muted),
                                );
                            });
                        }
                        ChatEventKind::Member => {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 26))
                                .stroke(Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(16, 185, 129, 95),
                                ))
                                .corner_radius(CornerRadius::same(tokens::radius::SM))
                                .inner_margin(Margin::symmetric(7, 4))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = tokens::space::XS;
                                        paint_platform_logo(ui, msg.platform);
                                        ui.label(semibold(
                                            format!("★ {}", msg.author),
                                            tokens::text::BODY,
                                            Color32::from_rgb(52, 211, 153),
                                        ));
                                        if let Some(badge) = &msg.badge {
                                            ui.label(semibold(
                                                format!("[{badge}]"),
                                                tokens::text::CAPTION,
                                                Color32::from_rgb(16, 185, 129),
                                            ));
                                        }
                                        if !msg.text.is_empty() {
                                            ui.label(
                                                RichText::new(&msg.text)
                                                    .size(tokens::text::CAPTION)
                                                    .color(palette.text_primary),
                                            );
                                        }
                                    });
                                });
                        }
                        ChatEventKind::Gift => {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 30))
                                .stroke(Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(245, 158, 11, 125),
                                ))
                                .corner_radius(CornerRadius::same(tokens::radius::SM))
                                .inner_margin(Margin::symmetric(7, 5))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = tokens::space::XS;
                                        paint_platform_logo(ui, msg.platform);
                                        ui.label(semibold(
                                            &msg.author,
                                            tokens::text::BODY,
                                            Color32::from_rgb(251, 191, 36),
                                        ));
                                        if let Some(badge) = &msg.badge {
                                            Frame::new()
                                                .fill(Color32::from_rgb(217, 119, 6))
                                                .corner_radius(CornerRadius::same(4))
                                                .inner_margin(Margin::symmetric(5, 1))
                                                .show(ui, |ui| {
                                                    ui.label(semibold(
                                                        badge,
                                                        tokens::text::MICRO,
                                                        Color32::WHITE,
                                                    ));
                                                });
                                        }
                                        let show_text = !msg.text.is_empty()
                                            && msg
                                                .badge
                                                .as_deref()
                                                .map(|b| msg.text != b && msg.text != format!("sent {b}"))
                                                .unwrap_or(true);
                                        if show_text {
                                            ui.label(
                                                RichText::new(&msg.text)
                                                    .size(tokens::text::BODY)
                                                    .color(palette.text_primary),
                                            );
                                        }
                                    });
                                });
                        }
                    }
                }
            });
    }
}

/// WinRT OCR panel for copying text directly from the mirrored iPhone / iPad screen.
#[allow(clippy::too_many_arguments)]
pub fn draw_ocr_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    lang: AppLanguage,
    ocr_result: &Option<OcrResult>,
    ocr_busy: bool,
    show_overlay: &mut bool,
    on_run_ocr: &mut bool,
    show_close: bool,
    on_close: &mut bool,
    toast: &mut Option<(String, Instant)>,
) {
    let t = lang.strings();
    drawer_header(ui, palette, t.ocr_title, "", show_close, on_close);

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            section_card(ui, palette, None, |ui| {
                if ocr_busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(t.ocr_scanning)
                                .size(tokens::text::BODY)
                                .color(palette.text_secondary),
                        );
                    });
                } else if ink_pill_button(
                    ui,
                    t.ocr_scan_btn,
                    palette,
                    Vec2::new(ui.available_width(), 32.0),
                )
                .clicked()
                {
                    *on_run_ocr = true;
                }

                ui.add_space(tokens::space::XS);
                ui.checkbox(show_overlay, t.ocr_highlight);
            });

            ui.add_space(tokens::space::SM);

            let Some(res) = ocr_result else {
                ui.label(
                    RichText::new(t.ocr_empty_hint)
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                );
                return;
            };

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} {} • {} • {} ms",
                        res.lines.len(),
                        t.ocr_lines_unit,
                        res.language,
                        res.duration_ms
                    ))
                    .size(tokens::text::CAPTION)
                    .color(palette.text_secondary),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !res.full_text.is_empty()
                        && ui
                            .add(
                                egui::Button::new(semibold(
                                    t.ocr_copy_all,
                                    tokens::text::CAPTION,
                                    palette.accent,
                                ))
                                .fill(palette.accent_soft)
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .min_size(Vec2::new(78.0, 24.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        && ocr::copy_to_clipboard(&res.full_text).is_ok()
                    {
                        *toast = Some((t.ocr_copied_all.into(), Instant::now()));
                    }
                });
            });

            ui.add_space(tokens::space::SM);

            if res.lines.is_empty() {
                ui.label(
                    RichText::new(t.ocr_no_text)
                        .size(tokens::text::CAPTION)
                        .color(palette.text_muted),
                );
                return;
            }

            for line in &res.lines {
                Frame::new()
                    .fill(palette.card_bg)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(CornerRadius::same(tokens::radius::LG))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&line.text)
                                        .size(tokens::text::BODY)
                                        .color(palette.text_primary),
                                )
                                .wrap(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(semibold(
                                            t.ocr_copy,
                                            tokens::text::MICRO,
                                            palette.text_primary,
                                        ))
                                        .fill(palette.control_bg)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .min_size(Vec2::new(44.0, 22.0)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                    && ocr::copy_to_clipboard(&line.text).is_ok()
                                {
                                    *toast = Some((
                                        format!("{} {}", t.ocr_copied_prefix, line.text),
                                        Instant::now(),
                                    ));
                                }
                            });
                        });
                    });
                ui.add_space(tokens::space::XS);
            }
        });
}

fn left_field_label(ui: &mut Ui, width: f32, height: f32, text: &str, color: Color32) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_size(Vec2::new(width, height));
            ui.set_max_width(width);
            ui.add(
                egui::Label::new(RichText::new(text).size(tokens::text::CAPTION).color(color))
                    .truncate(),
            );
        },
    );
}

fn constrained_combo(
    ui: &mut Ui,
    slot_w: f32,
    id_salt: &str,
    selected_text: &str,
    add_contents: impl FnOnce(&mut Ui),
) {
    let w = slot_w.max(48.0);
    ui.allocate_ui_with_layout(
        Vec2::new(w, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(w);
            ui.set_max_width(w);
            egui::ComboBox::from_id_salt(id_salt)
                .width(w)
                .truncate()
                .selected_text(selected_text)
                .show_ui(ui, add_contents);
        },
    );
}

/// Minimalist fresh-blue Settings inspector with single-open collapsible accordions
/// plus a "Show All" / "Single" toggle so users can view all sections at once when desired.
pub fn draw_display_drawer(
    ui: &mut Ui,
    palette: &MacPalette,
    settings: &mut DisplaySettings,
    accordion: &mut SettingsAccordionState,
    live_ui: &mut LiveStreamUiState,
    dctx: &DisplayDrawerContext<'_>,
) -> SettingsActions {
    let mut actions = SettingsActions::default();
    let lang = settings.language;
    let t = lang.strings();

    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    let content_w = ui.available_width().max(120.0);
    ui.set_max_width(content_w);

    // Compact single-row header: Settings title + Show All toggle + close button
    ui.horizontal(|ui| {
        ui.set_min_height(26.0);
        ui.label(semibold(
            t.settings_title,
            tokens::text::TITLE,
            palette.text_primary,
        ));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if dctx.show_close
                && ui
                    .add_sized(
                        Vec2::new(26.0, 26.0),
                        egui::Button::new(semibold("×", tokens::text::SECTION, palette.text_muted))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(tokens::radius::SM)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
            {
                actions.close = true;
            }
            let (lbl, fill, stroke, fg) = if accordion.show_all {
                (
                    t.single_section,
                    palette.accent,
                    Stroke::NONE,
                    Color32::WHITE,
                )
            } else {
                (
                    t.show_all_sections,
                    palette.accent_soft,
                    Stroke::new(1.0, palette.accent),
                    palette.accent,
                )
            };
            if ui
                .add(
                    egui::Button::new(semibold(lbl, tokens::text::MICRO, fg))
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(CornerRadius::same(tokens::radius::PILL))
                        .min_size(Vec2::new(66.0, 22.0)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                accordion.toggle_show_all();
            }
        });
    });
    ui.add_space(6.0);

    // Smooth damped mouse-wheel scrolling state persisted per session
    let scroll_id = egui::Id::unique("screenx-settings-scroll");
    let target_id = egui::Id::unique("screenx-settings-scroll-target");
    let current_id = egui::Id::unique("screenx-settings-scroll-current");
    let scroll_area_rect = ui.available_rect_before_wrap();
    let hovered_scroll = ui.rect_contains_pointer(scroll_area_rect);
    let wheel_dy = if hovered_scroll {
        ui.input(|i| i.smooth_scroll_delta.y)
    } else {
        0.0
    };
    let dt = ui.input(|i| i.stable_dt).clamp(0.001, 0.05);
    let (mut cur_y, mut tgt_y) = ui.ctx().data(|d| {
        (
            d.get_temp::<f32>(current_id).unwrap_or(0.0),
            d.get_temp::<f32>(target_id).unwrap_or(0.0),
        )
    });
    if wheel_dy.abs() > 0.01 {
        tgt_y = (tgt_y - wheel_dy * 1.15).max(0.0);
    }
    let alpha = 1.0 - (-15.0 * dt).exp();
    let next_y = cur_y + (tgt_y - cur_y) * alpha;
    let animating = (tgt_y - cur_y).abs() > 0.35;
    if animating {
        cur_y = next_y;
        ui.ctx().request_repaint();
    } else {
        cur_y = tgt_y;
    }

    let scroll_out = egui::ScrollArea::vertical()
        .id_salt(scroll_id)
        .vertical_scroll_offset(cur_y)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let scroll_inner_w = (content_w - 14.0).max(120.0);
            ui.set_max_width(scroll_inner_w);
            ui.set_width(scroll_inner_w);
            // 0. MULTI-DEVICE SWITCHER (shown whenever 2+ USB devices are connected, or while streaming with any device)
            let ready_devices: Vec<&DiscoveredDevice> = dctx
                .devices
                .iter()
                .filter(|d| !d.needs_driver_install)
                .collect();
            if ready_devices.len() >= 2 || (dctx.has_video && !ready_devices.is_empty()) {
                let mut toggle_devices = false;
                accordion_section_card(
                    ui,
                    palette,
                    "settings-sec-devices",
                    t.section_devices,
                    accordion.is_open(SettingsSection::Devices),
                    || toggle_devices = true,
                    |ui| {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    for dev in &ready_devices {
                        let is_active = dctx
                            .active_udid
                            .is_some_and(|a| crate::usb_dock::udids_match(a, &dev.id));
                        ui.horizontal(|ui| {
                            let row_w = ui.available_width();
                            let name_w = (row_w - 116.0).max(48.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(name_w, 22.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.set_max_width(name_w);
                                    ui.add(
                                        egui::Label::new(semibold(
                                            &dev.name,
                                            tokens::text::CAPTION,
                                            palette.text_primary,
                                        ))
                                        .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if ui
                                    .add_sized(
                                        Vec2::new(50.0, 21.0),
                                        egui::Button::new(semibold(
                                            t.new_window_btn,
                                            tokens::text::MICRO,
                                            palette.text_primary,
                                        ))
                                        .fill(palette.control_bg)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .truncate(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(t.open_new_window_tip)
                                    .clicked()
                                {
                                    actions.open_device_window = Some(dev.id.clone());
                                }
                                if is_active {
                                    Frame::new()
                                        .fill(palette.success_soft)
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .inner_margin(Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(semibold(
                                                t.device_active,
                                                tokens::text::MICRO,
                                                palette.success,
                                            ));
                                        });
                                } else if ui
                                    .add_sized(
                                        Vec2::new(48.0, 21.0),
                                        egui::Button::new(semibold(
                                            t.switch_device_btn,
                                            tokens::text::MICRO,
                                            Color32::WHITE,
                                        ))
                                        .fill(palette.accent)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(tokens::radius::SM))
                                        .truncate(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    actions.switch_usb_device =
                                        Some((dev.id.clone(), dev.name.clone()));
                                }
                            });
                        });
                    }
                    },
                );
                if toggle_devices {
                    accordion.toggle(SettingsSection::Devices);
                }
                ui.add_space(6.0);
            }

            // 1. VIDEO & GPU FILTERS
            let mut toggle_video = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-video",
                t.section_video,
                accordion.is_open(SettingsSection::Video),
                || toggle_video = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                let row_gap = ui.spacing().item_spacing.x;
                let label_w = 88.0;
                let combo_w = (ui.available_width() - label_w - row_gap).max(80.0);

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.render_engine, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "video-render-engine",
                        settings.render_engine.label(),
                        |ui| {
                            for eng in VideoRenderEngine::ALL {
                                ui.selectable_value(&mut settings.render_engine, eng, eng.label());
                            }
                        },
                    );
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.vsync, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "video-vsync-mode",
                        settings.vsync_mode.label(),
                        |ui| {
                            for vm in VSyncMode::ALL {
                                ui.selectable_value(&mut settings.vsync_mode, vm, vm.label());
                            }
                        },
                    );
                });

                ui.horizontal(|ui| {
                    left_field_label(ui, label_w, 22.0, t.decoder, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "video-hw-decoder",
                        settings.hw_decoder.label(),
                        |ui| {
                            for mode in HwDecoderMode::ALL {
                                ui.selectable_value(&mut settings.hw_decoder, mode, mode.label());
                            }
                        },
                    );
                });

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    left_field_label(ui, label_w, 24.0, t.color_space, palette.text_secondary);
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(40.0);
                    for cs in VideoColorSpace::ALL {
                        if segment_button(ui, cs.label(), settings.color_space == cs, palette, half_w)
                            .clicked()
                        {
                            settings.color_space = cs;
                        }
                    }
                });

                ui.add_space(1.0);
                ui.checkbox(&mut settings.anti_aliasing, t.anti_aliasing);
                if ui
                    .checkbox(&mut settings.prefer_hevc_444, t.prefer_hevc_444)
                    .on_hover_text(t.prefer_hevc_444_tip)
                    .changed()
                {
                    actions.hevc_444_changed = Some(settings.prefer_hevc_444);
                }
                if ui
                    .checkbox(&mut settings.dock_auto_trim_bars, t.auto_trim_bars)
                    .changed()
                {
                    actions.auto_trim_changed = Some(settings.dock_auto_trim_bars);
                }
                ui.horizontal(|ui| {
                    let row_w = ui.available_width();
                    let bolt_reserve = 18.0;
                    let gap = ui.spacing().item_spacing.x;
                    let chk_w = (row_w - bolt_reserve - gap).max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(chk_w, 0.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_max_width(chk_w);
                            let fc_resp = ui
                                .checkbox(&mut settings.usb_fast_charge, t.usb_fast_charge)
                                .on_hover_text(t.usb_fast_charge_tip);
                            if fc_resp.changed() {
                                actions.fast_charge_changed = Some(settings.usb_fast_charge);
                            }
                        },
                    );
                    let (bolt_r, _) =
                        ui.allocate_exact_size(Vec2::splat(13.0), egui::Sense::hover());
                    let bolt_col = if settings.usb_fast_charge {
                        palette.amber_highlight
                    } else {
                        palette.text_muted
                    };
                    paint_icon(ui.painter(), bolt_r, UiIcon::Bolt, bolt_col);
                });

                // Lightweight D3D11 GPU Pixel Shader Image Filters (0% CPU, 0 MB RAM)
                let filters_modified = settings.filter_sharpness.abs() > 0.005
                    || settings.filter_brightness.abs() > 0.005
                    || settings.filter_vibrance.abs() > 0.005;
                ui.add_space(2.0);
                egui::CollapsingHeader::new(
                    RichText::new(t.gpu_filters)
                        .size(tokens::text::CAPTION)
                        .color(if filters_modified {
                            palette.accent
                        } else {
                            palette.text_secondary
                        }),
                )
                .id_salt("gpu-image-filters")
                .default_open(filters_modified)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    if filters_modified {
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(t.reset)
                                                .size(tokens::text::MICRO)
                                                .color(palette.accent),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    settings.filter_sharpness = 0.0;
                                    settings.filter_brightness = 0.0;
                                    settings.filter_vibrance = 0.0;
                                }
                            });
                        });
                    }

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.filter_sharpness)
                                .size(tokens::text::MICRO)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:.0}%", settings.filter_sharpness * 100.0),
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                        });
                    });
                    tactile_pill_slider(ui, &mut settings.filter_sharpness, 0.0..=1.0, true, palette);

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.filter_brightness)
                                .size(tokens::text::MICRO)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:+.0}%", settings.filter_brightness * 100.0),
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.filter_brightness,
                        -0.25..=0.25,
                        true,
                        palette,
                    );

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.filter_vibrance)
                                .size(tokens::text::MICRO)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:+.0}%", settings.filter_vibrance * 100.0),
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.filter_vibrance,
                        -0.50..=0.50,
                        true,
                        palette,
                    );
                });
                },
            );
            if toggle_video {
                accordion.toggle(SettingsSection::Video);
            }

            ui.add_space(6.0);

            // 2. AUDIO, RECORDING & INSTANT REPLAY
            let mut toggle_audio = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-audio",
                t.section_audio_recording,
                accordion.is_open(SettingsSection::AudioRecording),
                || toggle_audio = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let label_w = 64.0;

                // WASAPI Audio Output Device Selector (live hot-swap!)
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let refresh_w = 24.0;
                    let combo_w =
                        (ui.available_width() - label_w - refresh_w - gap * 2.0).max(60.0);
                    left_field_label(ui, label_w, 22.0, t.audio_output, palette.text_secondary);
                    let current_audio_label = if settings.audio_output_device.trim().is_empty() {
                        t.audio_default.to_string()
                    } else {
                        settings.audio_output_device.clone()
                    };
                    constrained_combo(
                        ui,
                        combo_w,
                        "audio-output-device",
                        &current_audio_label,
                        |ui| {
                            let mut sel = settings.audio_output_device.clone();
                            if ui
                                .selectable_value(&mut sel, String::new(), t.audio_default)
                                .clicked()
                                && sel != settings.audio_output_device
                            {
                                settings.audio_output_device = sel.clone();
                                actions.audio_device_changed = Some(sel);
                            }
                            for dev_name in dctx.audio_devices {
                                let mut s2 = settings.audio_output_device.clone();
                                if ui
                                    .selectable_value(&mut s2, dev_name.clone(), dev_name)
                                    .clicked()
                                    && s2 != settings.audio_output_device
                                {
                                    settings.audio_output_device = s2.clone();
                                    actions.audio_device_changed = Some(s2);
                                }
                            }
                        },
                    );
                    if ui
                        .add_sized(
                            Vec2::new(refresh_w, 22.0),
                            egui::Button::new(semibold("↻", 12.0, palette.text_secondary))
                                .fill(palette.control_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        actions.refresh_audio_devices = true;
                    }
                });

                ui.horizontal(|ui| {
                    ui.checkbox(&mut settings.audio_muted, t.mute_audio);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(semibold(
                            format!("{:.0}%", settings.audio_volume * 100.0),
                            tokens::text::CAPTION,
                            palette.text_secondary,
                        ));
                    });
                });
                tactile_pill_slider(
                    ui,
                    &mut settings.audio_volume,
                    0.0..=1.0,
                    !settings.audio_muted,
                    palette,
                );

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let third_w = ((ui.available_width() - 10.0) / 3.0).max(40.0);
                    for mode in [
                        RecordMicMode::PhoneOnly,
                        RecordMicMode::LaptopMic,
                        RecordMicMode::PhoneMic,
                    ] {
                        if segment_button(
                            ui,
                            lang.mic_short_label(mode),
                            settings.record_mic_mode == mode,
                            palette,
                            third_w,
                        )
                        .on_hover_text(lang.mic_label(mode))
                        .clicked()
                        {
                            settings.record_mic_mode = mode;
                        }
                    }
                });

                // PC Mic independent gain, mute & noise gate (active for both MP4 recording & Live Stream)
                if settings.record_mic_mode != RecordMicMode::PhoneOnly {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut settings.mic_muted, t.mic_mute);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(semibold(
                                format!("{:.0}%", settings.mic_volume * 100.0),
                                tokens::text::CAPTION,
                                palette.text_secondary,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.mic_volume,
                        0.0..=2.0,
                        !settings.mic_muted,
                        palette,
                    );

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(t.mic_noise_gate)
                                .size(tokens::text::CAPTION)
                                .color(palette.text_secondary),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let gate_lbl = match crate::state::mic_gate_threshold_db(settings.mic_noise_gate) {
                                None => "Off".to_string(),
                                Some(db) => format!("{db:.0} dB"),
                            };
                            ui.label(semibold(
                                gate_lbl,
                                tokens::text::CAPTION,
                                palette.text_secondary,
                            ));
                        });
                    });
                    tactile_pill_slider(
                        ui,
                        &mut settings.mic_noise_gate,
                        0.0..=0.20,
                        !settings.mic_muted,
                        palette,
                    );
                }

                // Recording Quality Preset (Balanced / High / Ultra)
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    left_field_label(ui, label_w, 24.0, t.record_quality, palette.text_secondary);
                    let seg_w = ((ui.available_width() - 8.0) / 3.0).max(36.0);
                    for preset in RecordQualityPreset::ALL {
                        if segment_button(
                            ui,
                            preset.label(),
                            settings.record_quality == preset,
                            palette,
                            seg_w,
                        )
                        .clicked()
                        {
                            settings.record_quality = preset;
                        }
                    }
                });

                // Hardware Encoder Selector (Auto / NVENC / QSV / AMF / CPU)
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let combo_w = (ui.available_width() - label_w - gap).max(70.0);
                    left_field_label(ui, label_w, 22.0, t.record_encoder, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "record-encoder-mode",
                        settings.record_encoder.label(),
                        |ui| {
                            for enc in RecordEncoderMode::ALL {
                                ui.selectable_value(&mut settings.record_encoder, enc, enc.label());
                            }
                        },
                    );
                });

                // Instant Replay Buffer (15s / 30s / 60s + 1-click Save Clip)
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut settings.replay_enabled, t.instant_replay)
                        .on_hover_text(t.instant_replay_tip)
                        .changed()
                    {
                        actions.replay_toggled = Some(settings.replay_enabled);
                    }
                    if settings.replay_enabled && dctx.replay_buffered_secs >= 1.0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:.0}s", dctx.replay_buffered_secs))
                                    .size(tokens::text::MICRO)
                                    .color(palette.success),
                            );
                        });
                    }
                });
                if settings.replay_enabled {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let dur_w = 38.0;
                        for secs in [15u16, 30, 60] {
                            let lbl = format!("{secs}s");
                            if segment_button(
                                ui,
                                &lbl,
                                settings.replay_duration_secs == secs,
                                palette,
                                dur_w,
                            )
                            .clicked()
                            {
                                settings.replay_duration_secs = secs;
                                actions.replay_duration_changed = Some(secs);
                            }
                        }
                        let save_w = ui.available_width().max(56.0);
                        let can_save =
                            dctx.has_video && !dctx.replay_saving && dctx.replay_buffered_secs >= 0.5;
                        let btn_lbl = if dctx.replay_saving {
                            t.replay_saving
                        } else {
                            t.save_replay_btn
                        };
                        if ui
                            .add_enabled(
                                can_save,
                                egui::Button::new(semibold(
                                    btn_lbl,
                                    tokens::text::CAPTION,
                                    if can_save {
                                        Color32::WHITE
                                    } else {
                                        palette.text_muted
                                    },
                                ))
                                .fill(if can_save {
                                    palette.accent
                                } else {
                                    palette.control_bg
                                })
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .min_size(Vec2::new(save_w, 24.0))
                                .truncate(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(t.replay_save_tip)
                            .clicked()
                        {
                            actions.save_replay_now = true;
                        }
                    });
                }

                // Recording output folder selector + open folder
                ui.separator();
                let full_dir_str = dctx.active_recordings_dir.display().to_string();
                let short_dir_str = if full_dir_str.chars().count() > 34 {
                    let tail: String = full_dir_str
                        .chars()
                        .rev()
                        .take(31)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    format!("...{tail}")
                } else {
                    full_dir_str.clone()
                };
                let has_custom_dir = !settings.record_output_dir.trim().is_empty();

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(t.recording_folder)
                            .size(tokens::text::MICRO)
                            .color(palette.text_muted),
                    );
                    if has_custom_dir {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(t.reset)
                                            .size(tokens::text::MICRO)
                                            .color(palette.accent),
                                    )
                                    .frame(false),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(t.reset_folder_tip)
                                .clicked()
                            {
                                actions.reset_recording_dir = true;
                            }
                        });
                    }
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(&short_dir_str)
                            .size(tokens::text::MICRO)
                            .color(palette.text_secondary),
                    )
                    .truncate(),
                )
                .on_hover_text(&full_dir_str);

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);
                    if ui
                        .add_sized(
                            Vec2::new(half_w, 26.0),
                            egui::Button::new(semibold(
                                t.choose_folder,
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(t.choose_folder_tip)
                        .clicked()
                    {
                        actions.pick_recording_dir = true;
                    }
                    if ui
                        .add_sized(
                            Vec2::new(half_w, 26.0),
                            egui::Button::new(semibold(
                                t.open_folder,
                                tokens::text::CAPTION,
                                palette.text_primary,
                            ))
                            .fill(palette.control_bg)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                            .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(&full_dir_str)
                        .clicked()
                    {
                        actions.open_recordings = true;
                    }
                });

                // Quick actions: Virtual Camera & OCR
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);

                    let (vcam_fill, vcam_stroke, vcam_fg, vcam_lbl) = if dctx.vcam_active {
                        (
                            palette.success,
                            Stroke::new(1.0, palette.success),
                            Color32::WHITE,
                            t.vcam_on,
                        )
                    } else {
                        (
                            palette.control_bg,
                            Stroke::new(1.0, palette.border),
                            palette.text_primary,
                            t.vcam_off,
                        )
                    };
                    if ui
                        .add_sized(
                            Vec2::new(half_w, 26.0),
                            egui::Button::new(semibold(vcam_lbl, tokens::text::CAPTION, vcam_fg))
                                .fill(vcam_fill)
                                .stroke(vcam_stroke)
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .truncate(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(t.vcam_tip)
                        .clicked()
                    {
                        actions.toggle_vcam = true;
                    }

                    let ocr_btn = ui
                        .add_enabled_ui(dctx.has_video, |ui| {
                            ui.add_sized(
                                Vec2::new(half_w, 26.0),
                                egui::Button::new(semibold(
                                    t.copy_text_ocr,
                                    tokens::text::CAPTION,
                                    if dctx.has_video {
                                        palette.text_primary
                                    } else {
                                        palette.text_muted
                                    },
                                ))
                                .fill(palette.control_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .truncate(),
                            )
                        })
                        .inner
                        .on_hover_text(t.ocr_tip);
                    if ocr_btn.clicked() {
                        actions.run_ocr = true;
                    }
                });
                },
            );
            if toggle_audio {
                accordion.toggle(SettingsSection::AudioRecording);
            }

            ui.add_space(6.0);

            // 2b. LIVE STREAM (Multi-Stream RTMP + Lightweight Live Chat)
            let is_live = matches!(
                live_ui.status,
                StreamStatus::Connecting | StreamStatus::Live | StreamStatus::Reconnecting { .. }
            );
            let live_title = if matches!(live_ui.status, StreamStatus::Live) {
                t.ls_section_on_air
            } else {
                t.ls_section_title
            };
            let mut toggle_live = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-livestream",
                live_title,
                accordion.is_open(SettingsSection::LiveStream),
                || toggle_live = true,
                |ui| {
                    ui.spacing_mut().item_spacing =
                        Vec2::new(tokens::space::SM, tokens::space::SM);
                    let short_label_w = 28.0;
                    let setting_label_w = 60.0;

                    ui.horizontal(|ui| {
                        ui.label(semibold(
                            t.ls_destinations,
                            tokens::text::LABEL,
                            palette.text_primary,
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let eye_lbl = if live_ui.show_key {
                                t.ls_hide_keys
                            } else {
                                t.ls_show_keys
                            };
                            if ui
                                .add_sized(
                                    Vec2::new(82.0, 24.0),
                                    egui::Button::new(semibold(
                                        eye_lbl,
                                        tokens::text::CAPTION,
                                        palette.text_secondary,
                                    ))
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .fill(palette.control_bg)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .corner_radius(CornerRadius::same(tokens::radius::MD)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                live_ui.show_key = !live_ui.show_key;
                            }
                        });
                    });

                    for target in &mut live_ui.targets {
                        ui.add_enabled_ui(!is_live, |ui| {
                            ui.checkbox(&mut target.enabled, target.platform.label());
                            if target.enabled {
                                ui.horizontal(|ui| {
                                    let gap = tokens::space::SM;
                                    left_field_label(
                                        ui,
                                        short_label_w,
                                        24.0,
                                        "URL",
                                        palette.text_secondary,
                                    );
                                    let input_w = (ui.available_width() - gap).max(120.0);
                                    let url_resp = ui.add_sized(
                                        Vec2::new(input_w, 24.0),
                                        egui::TextEdit::singleline(&mut target.server_url)
                                            .hint_text("rtmps://..."),
                                    );
                                    if !target.server_url.is_empty() {
                                        url_resp.on_hover_text(&target.server_url);
                                    }
                                });
                                ui.horizontal(|ui| {
                                    let gap = tokens::space::SM;
                                    left_field_label(
                                        ui,
                                        short_label_w,
                                        24.0,
                                        "Key",
                                        palette.text_secondary,
                                    );
                                    let input_w = (ui.available_width() - gap).max(120.0);
                                    ui.add_sized(
                                        Vec2::new(input_w, 24.0),
                                        egui::TextEdit::singleline(&mut target.stream_key)
                                            .password(!live_ui.show_key)
                                            .hint_text("••••-••••-••••"),
                                    );
                                });
                                if target.platform == StreamPlatform::YouTube {
                                    ui.add_space(tokens::space::XS);
                                    let has_embedded = crate::youtube_oauth::YouTubeOAuthConfig::has_embedded_client_id();
                                    if !has_embedded && !live_ui.yt_oauth_logged_in {
                                        ui.horizontal(|ui| {
                                            let gap = tokens::space::SM;
                                            left_field_label(ui, short_label_w, 24.0, "CID", palette.text_muted);
                                            let w = (ui.available_width() - gap).max(110.0);
                                            ui.add_sized(
                                                Vec2::new(w, 24.0),
                                                egui::TextEdit::singleline(&mut live_ui.yt_oauth_client_id)
                                                    .hint_text("Google OAuth Client ID"),
                                            );
                                        });
                                        ui.horizontal(|ui| {
                                            let gap = tokens::space::SM;
                                            left_field_label(ui, short_label_w, 24.0, "Sec", palette.text_muted);
                                            let w = (ui.available_width() - gap).max(110.0);
                                            ui.add_sized(
                                                Vec2::new(w, 24.0),
                                                egui::TextEdit::singleline(&mut live_ui.yt_oauth_client_secret)
                                                    .password(true)
                                                    .hint_text(t.ls_client_secret_hint),
                                            );
                                        });
                                    }
                                    ui.horizontal(|ui| {
                                        let gap = tokens::space::XS;
                                        let studio_w = 64.0;
                                        let btn_w = (ui.available_width() - studio_w - gap).max(90.0);
                                        if live_ui.yt_oauth_logged_in {
                                            let half = ((btn_w - gap) * 0.5).max(50.0);
                                            if ui
                                                .add_sized(
                                                    Vec2::new(half, 24.0),
                                                    egui::Button::new(semibold(
                                                        t.ls_fetch_key,
                                                        tokens::text::CAPTION,
                                                        Color32::WHITE,
                                                    ))
                                                    .fill(palette.accent)
                                                    .stroke(Stroke::new(1.0, palette.accent))
                                                    .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(t.ls_fetch_key_tip)
                                                .clicked()
                                            {
                                                actions.yt_oauth_fetch_key = true;
                                            }
                                            if ui
                                                .add_sized(
                                                    Vec2::new(half, 24.0),
                                                    egui::Button::new(semibold(
                                                        "Logout",
                                                        tokens::text::CAPTION,
                                                        palette.text_secondary,
                                                    ))
                                                    .fill(palette.control_bg)
                                                    .stroke(Stroke::new(1.0, palette.border))
                                                    .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                actions.yt_oauth_logout = true;
                                            }
                                        } else if live_ui.yt_oauth_waiting {
                                            if ui
                                                .add_sized(
                                                    Vec2::new(btn_w, 24.0),
                                                    egui::Button::new(semibold(
                                                        t.cancel,
                                                        tokens::text::CAPTION,
                                                        Color32::WHITE,
                                                    ))
                                                    .fill(palette.danger)
                                                    .stroke(Stroke::new(1.0, palette.danger))
                                                    .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .clicked()
                                            {
                                                actions.yt_oauth_cancel = true;
                                            }
                                        } else if ui
                                            .add_sized(
                                                Vec2::new(btn_w, 24.0),
                                                egui::Button::new(semibold(
                                                    t.ls_sign_in_google,
                                                    tokens::text::CAPTION,
                                                    Color32::WHITE,
                                                ))
                                                .fill(palette.accent)
                                                .stroke(Stroke::new(1.0, palette.accent))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(t.ls_sign_in_google_tip)
                                            .clicked()
                                        {
                                            actions.yt_oauth_login = true;
                                        }
                                        if ui
                                            .add_sized(
                                                Vec2::new(studio_w, 24.0),
                                                egui::Button::new(semibold(
                                                    "Studio",
                                                    tokens::text::CAPTION,
                                                    palette.text_secondary,
                                                ))
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .fill(palette.control_bg)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(t.ls_open_studio_tip)
                                            .clicked()
                                        {
                                            actions.open_live_chat = Some("https://studio.youtube.com".to_string());
                                        }
                                    });
                                    if live_ui.yt_oauth_logged_in {
                                        let ch = if live_ui.yt_oauth_channel_title.is_empty() {
                                            "YouTube"
                                        } else {
                                            &live_ui.yt_oauth_channel_title
                                        };
                                        ui.horizontal(|ui| {
                                            let cb = ui
                                                .checkbox(&mut live_ui.yt_auto_broadcast, format!("{} (API)", t.ls_auto_stop_prefix.trim_end_matches(':')))
                                                .on_hover_text(
                                                    "OFF = 0 quota (OBS mode via YouTube Studio). ON = auto create/stop via YouTube API (~150 units/stream).",
                                                );
                                            if cb.changed() {
                                                actions.yt_auto_broadcast_toggled = Some(live_ui.yt_auto_broadcast);
                                            }
                                            ui.label(
                                                RichText::new(ch)
                                                    .size(tokens::text::CAPTION)
                                                    .color(palette.success),
                                            );
                                        });
                                    } else if !live_ui.yt_oauth_status.is_empty() {
                                        ui.label(
                                            RichText::new(&live_ui.yt_oauth_status)
                                                .size(tokens::text::CAPTION)
                                                .color(palette.text_secondary),
                                        );
                                    }
                                    if let Some(err) = &live_ui.yt_oauth_error {
                                        ui.label(
                                            RichText::new(err)
                                                .size(tokens::text::CAPTION)
                                                .color(palette.danger),
                                        );
                                    }
                                }
                                if target.platform == StreamPlatform::TikTok {
                                    ui.add_space(tokens::space::XS);
                                    ui.label(semibold(
                                        "Streamlabs TikTok Token",
                                        tokens::text::CAPTION,
                                        palette.text_secondary,
                                    ));
                                    ui.horizontal(|ui| {
                                        let gap = tokens::space::XS;
                                        let eye_w = 50.0;
                                        let tok_w = (ui.available_width() - eye_w - gap).max(90.0);
                                        ui.add_sized(
                                            Vec2::new(tok_w, 24.0),
                                            egui::TextEdit::singleline(&mut live_ui.tt_slabs_token)
                                                .password(!live_ui.tt_slabs_show_token)
                                                .hint_text("Paste token / Load below..."),
                                        );
                                        let eye_txt = if live_ui.tt_slabs_show_token { "Hide" } else { "Show" };
                                        if ui
                                            .add_sized(
                                                Vec2::new(eye_w, 24.0),
                                                egui::Button::new(semibold(
                                                    eye_txt,
                                                    tokens::text::CAPTION,
                                                    palette.text_secondary,
                                                ))
                                                .fill(palette.control_bg)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            live_ui.tt_slabs_show_token = !live_ui.tt_slabs_show_token;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        let gap = tokens::space::XS;
                                        let third = ((ui.available_width() - gap * 2.0) / 3.0).max(52.0);
                                        if ui
                                            .add(
                                                egui::Button::new(semibold(
                                                    "Load PC",
                                                    tokens::text::CAPTION,
                                                    palette.text_primary,
                                                ))
                                                .min_size(Vec2::new(third, 24.0))
                                                .fill(palette.control_bg)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(t.ls_tt_load_pc_tip)
                                            .clicked()
                                        {
                                            actions.tt_slabs_load_pc = true;
                                        }
                                        let (web_lbl, web_fill, web_fg) = if live_ui.tt_slabs_oauth_waiting {
                                            (t.cancel, palette.danger, Color32::WHITE)
                                        } else {
                                            ("Load Web", palette.control_bg, palette.text_primary)
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(semibold(
                                                    web_lbl,
                                                    tokens::text::CAPTION,
                                                    web_fg,
                                                ))
                                                .min_size(Vec2::new(third, 24.0))
                                                .fill(web_fill)
                                                .stroke(Stroke::new(
                                                    1.0,
                                                    if live_ui.tt_slabs_oauth_waiting {
                                                        palette.danger
                                                    } else {
                                                        palette.border
                                                    },
                                                ))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(if live_ui.tt_slabs_oauth_waiting {
                                                t.ls_tt_cancel_web_tip
                                            } else {
                                                t.ls_tt_load_web_tip
                                            })
                                            .clicked()
                                        {
                                            if live_ui.tt_slabs_oauth_waiting {
                                                actions.tt_slabs_cancel_web = true;
                                            } else {
                                                actions.tt_slabs_load_web = true;
                                            }
                                        }
                                        if ui
                                            .add_enabled(
                                                !live_ui.tt_slabs_token.trim().is_empty(),
                                                egui::Button::new(semibold(
                                                    "Verify",
                                                    tokens::text::CAPTION,
                                                    Color32::WHITE,
                                                ))
                                                .min_size(Vec2::new(third, 24.0))
                                                .fill(palette.accent)
                                                .stroke(Stroke::new(1.0, palette.accent))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(t.ls_tt_verify_tip)
                                            .clicked()
                                        {
                                            actions.tt_slabs_verify = true;
                                        }
                                    });
                                    if let Some(acc) = &live_ui.tt_slabs_account {
                                        let can_live = if acc.can_go_live { t.ls_yes } else { t.ls_no };
                                        ui.label(
                                            RichText::new(format!(
                                                "@{}, Status: {}, Live: {can_live}",
                                                acc.username.trim_start_matches('@'),
                                                acc.status
                                            ))
                                            .size(tokens::text::CAPTION)
                                            .color(if acc.can_go_live {
                                                palette.success
                                            } else {
                                                palette.text_secondary
                                            }),
                                        );
                                        if !acc.can_go_live {
                                            ui.horizontal(|ui| {
                                                let gap = tokens::space::XS;
                                                let status_w = 70.0;
                                                let apply_w = (ui.available_width() - status_w - gap).max(96.0);
                                                if ui
                                                    .add(
                                                        egui::Button::new(semibold(
                                                            t.ls_apply_tiktok,
                                                            tokens::text::CAPTION,
                                                            Color32::WHITE,
                                                        ))
                                                        .min_size(Vec2::new(apply_w, 24.0))
                                                        .fill(palette.accent)
                                                        .stroke(Stroke::new(1.0, palette.accent))
                                                        .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                                    )
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    actions.open_live_chat = Some(
                                                        "https://www.tiktok.com/falcon/live_g/live_access_pc_apply/intro/index.html?id=GL6399433079641606942&lang=en-US"
                                                            .to_string(),
                                                    );
                                                }
                                                if ui
                                                    .add(
                                                        egui::Button::new(semibold(
                                                            t.ls_check_status,
                                                            tokens::text::CAPTION,
                                                            palette.text_primary,
                                                        ))
                                                        .min_size(Vec2::new(status_w, 24.0))
                                                        .fill(palette.control_bg)
                                                        .stroke(Stroke::new(1.0, palette.border))
                                                        .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                                    )
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    actions.open_live_chat = Some(
                                                        "https://www.tiktok.com/falcon/live_g/live_access_pc_apply/result/index.html?id=GL6399433079641606942"
                                                            .to_string(),
                                                    );
                                                }
                                            });
                                        }
                                    }
                                    if !live_ui.tt_slabs_status.is_empty() {
                                        ui.label(
                                            RichText::new(&live_ui.tt_slabs_status)
                                                .size(tokens::text::CAPTION)
                                                .color(palette.text_secondary),
                                        );
                                    }
                                    if let Some(err) = &live_ui.tt_slabs_error {
                                        ui.label(
                                            RichText::new(err)
                                                .size(tokens::text::CAPTION)
                                                .color(palette.danger),
                                        );
                                    }
                                    ui.horizontal(|ui| {
                                        let gap = tokens::space::SM;
                                        left_field_label(ui, short_label_w, 24.0, t.ls_title, palette.text_muted);
                                        let w = (ui.available_width() - gap).max(110.0);
                                        ui.add_sized(
                                            Vec2::new(w, 24.0),
                                            egui::TextEdit::singleline(&mut live_ui.tt_slabs_title)
                                                .hint_text(t.ls_title_hint),
                                        );
                                    });
                                    ui.horizontal(|ui| {
                                        let gap = tokens::space::XS;
                                        left_field_label(ui, short_label_w, 24.0, "Game", palette.text_muted);
                                        let search_w = 46.0;
                                        let w = (ui.available_width() - search_w - gap).max(70.0);
                                        ui.add_sized(
                                            Vec2::new(w, 24.0),
                                            egui::TextEdit::singleline(&mut live_ui.tt_slabs_game_query)
                                                .hint_text(t.ls_search_game_hint),
                                        );
                                        if ui
                                            .add_enabled(
                                                !live_ui.tt_slabs_busy && !live_ui.tt_slabs_token.trim().is_empty(),
                                                egui::Button::new(semibold(
                                                    t.ls_find,
                                                    tokens::text::CAPTION,
                                                    palette.text_primary,
                                                ))
                                                .min_size(Vec2::new(search_w, 24.0))
                                                .fill(palette.control_bg)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            actions.tt_slabs_search_games = true;
                                        }
                                    });
                                    if !live_ui.tt_slabs_game_suggestions.is_empty() {
                                        let mut picked: Option<TikTokGameCategory> = None;
                                        egui::ScrollArea::vertical()
                                            .id_salt("tt-slabs-game-sug")
                                            .max_height(88.0)
                                            .show(ui, |ui| {
                                                for cat in &live_ui.tt_slabs_game_suggestions {
                                                    if ui
                                                        .selectable_label(
                                                            live_ui.tt_slabs_game_id == cat.game_mask_id,
                                                            &cat.full_name,
                                                        )
                                                        .clicked()
                                                    {
                                                        picked = Some(cat.clone());
                                                    }
                                                }
                                            });
                                        if let Some(cat) = picked {
                                            live_ui.tt_slabs_game_query = cat.full_name;
                                            live_ui.tt_slabs_game_id = cat.game_mask_id;
                                            live_ui.tt_slabs_game_suggestions.clear();
                                        }
                                    }
                                    ui.checkbox(&mut live_ui.tt_slabs_mature, t.ls_mature_content);
                                }
                                ui.add_space(tokens::space::XS);
                            }
                        });
                    }

                    ui.separator();

                    // Resolusi, Bitrate & FPS (shared single encode for all enabled platforms)
                    ui.add_enabled_ui(!is_live, |ui| {
                        ui.horizontal(|ui| {
                            let gap = tokens::space::SM;
                            left_field_label(
                                ui,
                                setting_label_w,
                                24.0,
                                t.ls_resolution,
                                palette.text_secondary,
                            );
                            let combo_w = (ui.available_width() - gap).max(96.0);
                            egui::ComboBox::from_id_salt("live-stream-resolution")
                                .selected_text(live_ui.resolution.label())
                                .width(combo_w)
                                .show_ui(ui, |ui| {
                                    for res in StreamResolution::ALL {
                                        ui.selectable_value(
                                            &mut live_ui.resolution,
                                            res,
                                            res.label(),
                                        );
                                    }
                                });
                        });
                    });

                    ui.add_enabled_ui(!is_live, |ui| {
                        ui.horizontal(|ui| {
                            let gap = tokens::space::SM;
                            left_field_label(
                                ui,
                                setting_label_w,
                                24.0,
                                "Bitrate",
                                palette.text_secondary,
                            );
                            let combo_w = (ui.available_width() - gap).max(96.0);
                            egui::ComboBox::from_id_salt("live-stream-bitrate")
                                .selected_text(format!("{} kbps", live_ui.video_bitrate_kbps))
                                .width(combo_w)
                                .show_ui(ui, |ui| {
                                    for kbps in [2500u32, 3500, 4500, 6000, 8000, 9000, 12000, 15000, 18000] {
                                        ui.selectable_value(
                                            &mut live_ui.video_bitrate_kbps,
                                            kbps,
                                            format!("{kbps} kbps"),
                                        );
                                    }
                                });
                        });
                    });

                    ui.horizontal(|ui| {
                        let gap = tokens::space::SM;
                        left_field_label(
                            ui,
                            setting_label_w,
                            24.0,
                            "FPS",
                            palette.text_secondary,
                        );
                        let half_w = ((ui.available_width() - gap) * 0.5).max(48.0);
                        for fps in [30u32, 60] {
                            let active = live_ui.fps == fps;
                            if ui
                                .add_enabled(
                                    !is_live,
                                    egui::Button::new(semibold(
                                        format!("{fps} fps"),
                                        tokens::text::CAPTION,
                                        if active {
                                            Color32::WHITE
                                        } else {
                                            palette.text_primary
                                        },
                                    ))
                                    .min_size(Vec2::new(half_w, 24.0))
                                    .fill(if active {
                                        palette.accent
                                    } else {
                                        palette.control_bg
                                    })
                                    .stroke(Stroke::new(
                                        1.0,
                                        if active {
                                            palette.accent
                                        } else {
                                            palette.border
                                        },
                                    ))
                                    .corner_radius(CornerRadius::same(tokens::radius::MD)),
                                )
                                .clicked()
                            {
                                live_ui.fps = fps;
                            }
                        }
                    });

                    // Optional Auto-Start Live Chat (RAM Opsi 1: off saves ~70-250 MB RAM while live)
                    ui.checkbox(&mut settings.auto_live_chat, t.ls_auto_live_chat)
                        .on_hover_text(t.ls_auto_live_chat_tip);

                    // Status indicator
                    let (status_text, status_color) = match &live_ui.status {
                        StreamStatus::Offline => ("Offline".to_string(), palette.text_muted),
                        StreamStatus::Connecting => (t.ls_connecting.to_string(), palette.accent),
                        StreamStatus::Live => {
                            let mins = live_ui.elapsed_secs / 60;
                            let secs = live_ui.elapsed_secs % 60;
                            let enc = if live_ui.active_encoder.is_empty() {
                                String::new()
                            } else {
                                format!(" • {}", live_ui.active_encoder)
                            };
                            let n = live_ui.active_target_count.max(1);
                            let dest = if n == 1 {
                                t.ls_target_singular
                            } else {
                                t.ls_target_plural
                            };
                            (
                                format!("LIVE {mins:02}:{secs:02} • {n} {dest}{enc}"),
                                palette.danger,
                            )
                        }
                        StreamStatus::Reconnecting { attempt } => (
                            format!("{} ({attempt}/3)...", t.ls_reconnecting),
                            palette.warning,
                        ),
                        StreamStatus::Error(msg) => (format!("Error: {msg}"), palette.danger),
                    };
                    ui.horizontal(|ui| {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::new(8.0, 14.0), egui::Sense::hover());
                        ui.painter()
                            .circle_filled(dot_rect.center(), 3.5, status_color);
                        ui.label(
                            RichText::new(status_text)
                                .size(tokens::text::CAPTION)
                                .color(status_color),
                        );
                    });

                    // Real-time Live Stream Health telemetry & per-platform indicator dots
                    if is_live {
                        let h = &live_ui.health;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let br_lbl = if h.bitrate_kbps > 0 {
                                format!("{} kbps", h.bitrate_kbps)
                            } else {
                                "-- kbps".to_string()
                            };
                            let fps_lbl = if h.fps > 0.1 {
                                format!("{:.1} fps", h.fps)
                            } else {
                                "-- fps".to_string()
                            };
                            ui.label(
                                RichText::new(format!("{br_lbl} • {fps_lbl}"))
                                    .size(tokens::text::CAPTION)
                                    .color(palette.text_secondary),
                            );
                            let drop_col = if h.dropped_frames > 0 {
                                palette.warning
                            } else {
                                palette.text_muted
                            };
                            ui.label(
                                RichText::new(format!("drop {}", h.dropped_frames))
                                    .size(tokens::text::CAPTION)
                                    .color(drop_col),
                            );
                        });
                        if !h.targets.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                for (plat, t_state) in &h.targets {
                                    let dot_c = match t_state {
                                        TargetHealth::Healthy => palette.success,
                                        TargetHealth::Slow => palette.warning,
                                        TargetHealth::Failed => palette.danger,
                                        TargetHealth::Connecting => palette.accent,
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 3.0;
                                        let (dr, _) = ui.allocate_exact_size(
                                            Vec2::new(7.0, 12.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().circle_filled(dr.center(), 3.2, dot_c);
                                        ui.label(semibold(
                                            plat.short_label(),
                                            tokens::text::CAPTION,
                                            palette.text_primary,
                                        ));
                                    });
                                }
                            });
                        }
                    }
                    if let Some(warn_msg) = &live_ui.active_warning {
                        ui.label(
                            RichText::new(warn_msg)
                                .size(tokens::text::CAPTION)
                                .color(palette.warning),
                        );
                    }

                    ui.add_space(tokens::space::XS);

                    // Primary action: Start / Stop Live (32pt height for clear hierarchy)
                    let (btn_lbl, btn_fill) = if is_live {
                        (t.ls_stop_live, palette.danger)
                    } else {
                        (t.ls_start_live, palette.accent)
                    };
                    let btn_w = ui.available_width().max(88.0);
                    if ui
                        .add_sized(
                            Vec2::new(btn_w, 32.0),
                            egui::Button::new(semibold(btn_lbl, tokens::text::LABEL, Color32::WHITE))
                                .fill(btn_fill)
                                .stroke(Stroke::new(1.0, btn_fill))
                                .corner_radius(CornerRadius::same(tokens::radius::MD)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        actions.toggle_live_stream = true;
                    }
                },
            );
            if toggle_live {
                accordion.toggle(SettingsSection::LiveStream);
            }

            ui.add_space(6.0);

            // 3. APPEARANCE & SYSTEM (Theme, Language, Tray, Auto-Popup, Auto-Updates)
            let mut toggle_appearance = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-appearance",
                t.section_appearance,
                accordion.is_open(SettingsSection::Appearance),
                || toggle_appearance = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let half_w = ((ui.available_width() - 6.0) * 0.5).max(56.0);
                    if segment_button(ui, t.theme_dark, settings.dark_mode, palette, half_w)
                        .clicked()
                        && !settings.dark_mode
                    {
                        settings.dark_mode = true;
                        actions.effects_dirty = true;
                    }
                    if segment_button(ui, t.theme_light, !settings.dark_mode, palette, half_w)
                        .clicked()
                        && settings.dark_mode
                    {
                        settings.dark_mode = false;
                        actions.effects_dirty = true;
                    }
                });

                let label_w = 88.0;
                ui.horizontal(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let combo_w = (ui.available_width() - label_w - gap).max(70.0);
                    left_field_label(ui, label_w, 22.0, t.language, palette.text_secondary);
                    constrained_combo(
                        ui,
                        combo_w,
                        "app-language-select",
                        settings.language.native_name(),
                        |ui| {
                            for option in AppLanguage::ALL {
                                ui.selectable_value(
                                    &mut settings.language,
                                    option,
                                    option.native_name(),
                                );
                            }
                        },
                    );
                });

                ui.checkbox(&mut settings.show_stream_info, t.show_stream_info);
                ui.checkbox(&mut settings.always_on_top, t.always_on_top);
                },
            );
            if toggle_appearance {
                accordion.toggle(SettingsSection::Appearance);
            }

            ui.add_space(6.0);

            // 4. SYSTEM TRAY, AUTO-POPUP & AUTO-UPDATES
            let mut toggle_system = false;
            accordion_section_card(
                ui,
                palette,
                "settings-sec-system",
                t.section_system,
                accordion.is_open(SettingsSection::System),
                || toggle_system = true,
                |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                ui.checkbox(&mut settings.minimize_to_tray, t.minimize_to_tray);
                ui.checkbox(&mut settings.auto_popup_on_usb, t.auto_popup_usb);
                ui.checkbox(&mut settings.auto_check_updates, t.auto_check_updates);

                ui.add_space(2.0);
                match dctx.update_state {
                    UpdateInstallState::Downloading {
                        version,
                        downloaded,
                        total,
                    } => {
                        let frac = if *total > 0 {
                            (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let label = if *total > 0 {
                            format!(
                                "{} v{} • {:.0}% ({:.1}/{:.1} MB)",
                                t.update_downloading_prefix,
                                version,
                                frac * 100.0,
                                *downloaded as f64 / 1_048_576.0,
                                *total as f64 / 1_048_576.0
                            )
                        } else {
                            format!(
                                "{} v{} • {:.1} MB",
                                t.update_downloading_prefix,
                                version,
                                *downloaded as f64 / 1_048_576.0
                            )
                        };
                        ui.add(
                            egui::Label::new(semibold(label, tokens::text::MICRO, palette.accent))
                                .truncate(),
                        );
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_height(6.0)
                                .fill(palette.accent),
                        );
                    }
                    UpdateInstallState::Verifying { version } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(semibold(
                                format!("{} v{}", t.update_verifying, version),
                                tokens::text::CAPTION,
                                palette.accent,
                            ));
                        });
                    }
                    UpdateInstallState::Installing { version } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(semibold(
                                format!("{} v{}", t.update_restarting, version),
                                tokens::text::CAPTION,
                                palette.accent,
                            ));
                        });
                    }
                    UpdateInstallState::Idle => {
                        if let Some(rel) = dctx.available_update {
                            ui.horizontal(|ui| {
                                let row_w = ui.available_width();
                                let txt_w = (row_w - 92.0).max(56.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(txt_w, 24.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_max_width(txt_w);
                                        ui.add(
                                            egui::Label::new(semibold(
                                                format!(
                                                    "{} v{}",
                                                    t.update_available_prefix, rel.version
                                                ),
                                                tokens::text::CAPTION,
                                                palette.accent,
                                            ))
                                            .truncate(),
                                        );
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add_sized(
                                            Vec2::new(82.0, 24.0),
                                            egui::Button::new(semibold(
                                                t.download_update_btn,
                                                tokens::text::CAPTION,
                                                Color32::WHITE,
                                            ))
                                            .fill(palette.accent)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                                            .truncate(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        actions.start_update_install = Some(rel.clone());
                                    }
                                });
                            });
                        } else {
                            ui.horizontal(|ui| {
                                let row_w = ui.available_width();
                                let txt_w = (row_w - 108.0).max(56.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(txt_w, 24.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_max_width(txt_w);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(concat!(
                                                    "ScreenX v",
                                                    env!("CARGO_PKG_VERSION")
                                                ))
                                                .size(tokens::text::MICRO)
                                                .color(palette.text_muted),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let lbl = if dctx.update_checking {
                                        t.checking_updates
                                    } else {
                                        t.check_updates_btn
                                    };
                                    if ui
                                        .add_enabled(
                                            !dctx.update_checking,
                                            egui::Button::new(semibold(
                                                lbl,
                                                tokens::text::CAPTION,
                                                palette.text_primary,
                                            ))
                                            .fill(palette.control_bg)
                                            .stroke(Stroke::new(1.0, palette.border))
                                            .corner_radius(CornerRadius::same(tokens::radius::MD))
                                            .min_size(Vec2::new(98.0, 24.0))
                                            .truncate(),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        actions.check_updates_now = true;
                                    }
                                });
                            });
                        }
                    }
                }
                },
            );
            if toggle_system {
                accordion.toggle(SettingsSection::System);
            }
        });

    let max_scroll = (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0);
    let actual_y = scroll_out.state.clamped_offset().y.clamp(0.0, max_scroll);
    if !animating {
        // Sync if the user dragged the scrollbar thumb or collapsed a section.
        tgt_y = actual_y;
    } else {
        tgt_y = tgt_y.clamp(0.0, max_scroll);
    }
    ui.ctx().data_mut(|d| {
        d.insert_temp(current_id, actual_y);
        d.insert_temp(target_id, tgt_y);
    });

    actions
}
