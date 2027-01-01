pub mod panels;
pub mod theme;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Modifiers, Order, Pos2, Rect,
    ResizeDirection, RichText, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2,
    ViewportCommand,
};

use crate::audio::AudioPlayer;
use crate::ocr;
use crate::recorder::{
    ScreenRecorder, pick_recordings_folder_dialog, resolve_recordings_dir,
};
use crate::render_engine::{StageConfig, VideoStageController};
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, DiscoveredDevice,
    DisplaySettings, FrameStore, OcrResult, Rotation, VideoFrame,
};
use crate::streamer::{
    DEFAULT_CHAT_PORT, LiveChatBuffer, LiveChatListener, LiveStreamHealthSnapshot, LiveStreamer,
    ManagedChatBridge, StreamConfig, StreamPlatform, StreamStatus, load_chat_auth_status,
    logout_chat_platform, redact_secrets, validate_chat_url,
};
use crate::streamlabs_tiktok::{
    TikTokAccountInfo, TikTokGameCategory, TikTokLiveSession, TikTokSlabsConfig,
    end_tiktok_stream, fetch_account_info, find_local_streamlabs_token,
    load_config as load_tt_slabs_config, open_url_in_default_browser, run_web_oauth_flow,
    save_config as save_tt_slabs_config, search_categories, start_tiktok_stream,
};
use crate::youtube_oauth::{
    YouTubeOAuthConfig, clear_tokens as clear_yt_oauth_tokens, ensure_broadcast_ready,
    fetch_stream_ingestion, load_config as load_yt_oauth_config, run_google_oauth_flow,
    save_config as save_yt_oauth_config, spawn_live_chat_poller, stop_active_broadcasts,
};

enum TtSlabsMsg {
    TokenLoaded(Result<String, String>),
    AccountInfo(Result<TikTokAccountInfo, String>),
    Categories(Result<Vec<TikTokGameCategory>, String>),
    StartReady(Result<TikTokLiveSession, String>),
}

enum YtOAuthMsg {
    LoginDone(Result<YouTubeOAuthConfig, String>),
    StreamKeyReady(Result<(String, String), String>),
    BroadcastReady(Result<String, String>),
    StopDone(Result<usize, String>),
}
use crate::ui::panels::{
    ActiveDrawer, DisplayDrawerContext, LiveStreamUiState, SettingsAccordionState, SettingsActions,
    draw_display_drawer, draw_live_chat_panel, draw_ocr_drawer,
};
use crate::ui::theme::{
    MacPalette, UiIcon, icon_tile_button, install_system_fonts, mono, paint_icon, paint_tally_dot,
    primary_button, section_card_padded, semibold, semibold_family, tokens,
};
use crate::updater::{
    ReleaseInfo, UpdateCheckOutcome, UpdateInstallMsg, UpdateInstallState, check_latest_release,
    cleanup_stale_update_files, download_and_verify_update, launch_silent_installer,
    open_url_in_browser,
};
use crate::vcam::VirtualCamBridge;
use crate::window_fx;

const STREAM_TOP_BAR_H: f32 = 36.0;
const PIP_HOVER_BAR_H: f32 = 28.0;
const HOME_TOP_BAR_H: f32 = 40.0;
const HOME_DEFAULT_SIZE: Vec2 = Vec2::new(780.0, 560.0);
const MIN_WIN_W: f32 = 220.0;
const MIN_WIN_H: f32 = 260.0;
const AUTO_FIT_WORK_FRACTION: f32 = 0.86;
const MANUAL_RESIZE_WORK_FRACTION: f32 = 0.98;

pub struct ScreenXApp {
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    backend: BackendChannels,
    settings: DisplaySettings,

    // Connection & Auto-Driver state
    pinned_udid: Option<String>,
    devices: Vec<DiscoveredDevice>,
    connected_name: Option<String>,
    connected_transport: Option<ConnectionTransport>,
    connecting_udid: Option<String>,
    active_udid: Option<String>,
    blocked_auto_udid: Option<String>,
    connected_at: Option<Instant>,
    stream_ws_trimmed: bool,
    auto_reconnect_target: Option<(String, String, Instant)>,
    auto_reconnect_attempts: u8,
    auto_connect_usb: bool,
    driver_installing: Option<String>,
    status_line: String,

    // Audio output selector, Native Recording, Instant Replay & Virtual Camera
    audio_output_devices: Vec<String>,
    audio_devices_loaded: bool,
    recorder: Option<ScreenRecorder>,
    rec_saving: bool,
    rec_done_rx: Receiver<Result<(PathBuf, Duration), String>>,
    rec_done_tx: Sender<Result<(PathBuf, Duration), String>>,
    replay_saving: bool,
    replay_done_rx: Receiver<Result<(PathBuf, Duration), String>>,
    replay_done_tx: Sender<Result<(PathBuf, Duration), String>>,
    folder_pick_rx: Receiver<Option<PathBuf>>,
    folder_pick_tx: Sender<Option<PathBuf>>,
    folder_pick_busy: bool,
    last_saved_settings: DisplaySettings,
    vcam: Option<VirtualCamBridge>,
    live_streamer: Option<LiveStreamer>,
    chat_buffer: Arc<parking_lot::Mutex<LiveChatBuffer>>,
    chat_listener: Option<LiveChatListener>,
    chat_bridge: Option<ManagedChatBridge>,
    yt_chat_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    yt_chat_status: Arc<parking_lot::Mutex<String>>,
    yt_broadcast_active_api: bool,
    chat_login_child: Option<(StreamPlatform, std::process::Child)>,
    tt_slabs_tx: crossbeam_channel::Sender<TtSlabsMsg>,
    tt_slabs_rx: crossbeam_channel::Receiver<TtSlabsMsg>,
    tt_slabs_oauth_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    yt_oauth_tx: crossbeam_channel::Sender<YtOAuthMsg>,
    yt_oauth_rx: crossbeam_channel::Receiver<YtOAuthMsg>,
    yt_oauth_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    live_ui: LiveStreamUiState,

    // GitHub Auto-Update checker & System Tray auto-popup state
    update_checking: bool,
    update_manual_check: bool,
    available_update: Option<ReleaseInfo>,
    update_state: UpdateInstallState,
    update_rx: Receiver<Result<UpdateCheckOutcome, String>>,
    update_tx: Sender<Result<UpdateCheckOutcome, String>>,
    update_install_rx: Receiver<UpdateInstallMsg>,
    update_install_tx: Sender<UpdateInstallMsg>,
    pending_update_exit: bool,
    popup_requested: bool,

    // Video GPU texture & dedicated Direct3D 11 / Direct3D 9 / OpenGL child-HWND stage
    texture: Option<TextureHandle>,
    last_uploaded_seq: u64,
    video_stage: Option<VideoStageController>,
    pending_stage_cfg: StageConfig,

    // Adaptive zero-black-bars window sizing & Borderless PiP state
    parent_hwnd: isize,
    pre_stream_home_size: Vec2,
    pending_restore_home_size: bool,
    last_fitted_video_dims: Option<(usize, usize)>,
    last_fitted_drawer_open: bool,
    last_observed_inner_size: Option<Vec2>,
    resize_origin_size: Option<Vec2>,
    resize_settle_at: Option<Instant>,
    last_resize_dir: Option<ResizeDirection>,
    last_sent_inner_size: Option<(Vec2, Instant)>,
    was_max_or_fs: bool,
    pip_mode: bool,
    pip_window_positioned: bool,

    // Window & Hover HUD state
    drawer: ActiveDrawer,
    settings_accordion: SettingsAccordionState,
    effects_applied: bool,
    effects_dirty: bool,
    last_always_on_top: bool,
    is_maximized: bool,
    is_fullscreen: bool,
    last_pointer_pos: Pos2,
    last_pointer_move: Instant,
    toast: Option<(String, Instant)>,

    // OCR helper
    ocr_result: Option<OcrResult>,
    ocr_busy: bool,
    ocr_show_overlay: bool,
    ocr_rx: Receiver<Result<OcrResult, String>>,
    ocr_tx: Sender<Result<OcrResult, String>>,
}

impl ScreenXApp {
    pub fn new(
        egui_ctx: &egui::Context,
        frames: Arc<FrameStore>,
        audio: Arc<AudioPlayer>,
        backend: BackendChannels,
        settings: DisplaySettings,
        pinned_udid: Option<String>,
    ) -> Self {
        install_system_fonts(egui_ctx);

        let repaint_ctx = egui_ctx.clone();
        frames.set_repaint_callback(move || {
            repaint_ctx.request_repaint();
        });

        let (ocr_tx, ocr_rx) = unbounded();
        let (rec_done_tx, rec_done_rx) = unbounded();
        let (replay_done_tx, replay_done_rx) = unbounded();
        let (folder_pick_tx, folder_pick_rx) = unbounded();
        let (update_tx, update_rx) = unbounded();
        let (update_install_tx, update_install_rx) = unbounded();
        cleanup_stale_update_files();
        let last_always_on_top = settings.always_on_top;
        let last_saved_settings = settings.clone();
        let auto_check_updates = settings.auto_check_updates && pinned_udid.is_none();
        frames.set_prefer_hevc_444(settings.prefer_hevc_444);

        let initial_status = settings.language.strings().status_ready_usb.to_string();

        let (tt_slabs_tx, tt_slabs_rx) = crossbeam_channel::unbounded();
        let (yt_oauth_tx, yt_oauth_rx) = crossbeam_channel::unbounded();
        let saved_tt_slabs = load_tt_slabs_config();
        let saved_yt_oauth = load_yt_oauth_config();
        let mut init_live_ui = LiveStreamUiState::default();
        let init_auth = load_chat_auth_status();
        init_live_ui.yt_logged_in = init_auth.yt_logged_in;
        init_live_ui.yt_account_label = init_auth.yt_label;
        init_live_ui.tt_logged_in = init_auth.tt_logged_in;
        init_live_ui.tt_account_label = init_auth.tt_label;
        init_live_ui.tt_slabs_token = saved_tt_slabs.token.clone();
        if !saved_tt_slabs.username.trim().is_empty()
            && !saved_tt_slabs.username.trim().eq_ignore_ascii_case("unknown")
        {
            init_live_ui.tt_slabs_account = Some(TikTokAccountInfo {
                username: saved_tt_slabs.username.trim().trim_start_matches('@').to_string(),
                status: String::new(),
                can_go_live: true,
            });
        }
        init_live_ui.tt_slabs_title = saved_tt_slabs.title;
        init_live_ui.tt_slabs_game_query = saved_tt_slabs.game_name;
        init_live_ui.tt_slabs_game_id = saved_tt_slabs.game_id;
        init_live_ui.tt_slabs_mature = saved_tt_slabs.audience_type == "1";
        init_live_ui.yt_oauth_client_id = saved_yt_oauth.client_id.clone();
        init_live_ui.yt_oauth_client_secret = saved_yt_oauth.client_secret.clone();
        init_live_ui.yt_oauth_logged_in = saved_yt_oauth.is_logged_in();
        init_live_ui.yt_oauth_channel_title = saved_yt_oauth.channel_title;
        init_live_ui.yt_auto_broadcast = saved_yt_oauth.auto_broadcast_api;
        if !saved_yt_oauth.cached_stream_key.trim().is_empty()
            && let Some(t) = init_live_ui
                .targets
                .iter_mut()
                .find(|t| t.platform == StreamPlatform::YouTube)
        {
            if !saved_yt_oauth.cached_rtmp_url.trim().is_empty() {
                t.server_url = saved_yt_oauth.cached_rtmp_url.trim().to_string();
            }
            t.stream_key = saved_yt_oauth.cached_stream_key.trim().to_string();
        }
        if !init_live_ui.tt_slabs_token.trim().is_empty() {
            let tok = init_live_ui.tt_slabs_token.trim().to_string();
            let tx = tt_slabs_tx.clone();
            std::thread::spawn(move || {
                let res = fetch_account_info(&tok).map_err(|e| e.to_string());
                let _ = tx.send(TtSlabsMsg::AccountInfo(res));
            });
        }
        // Only spend 1 YouTube API unit on startup if no cached stream key is saved yet.
        if init_live_ui.yt_oauth_logged_in && saved_yt_oauth.cached_stream_key.trim().is_empty() {
            let tx = yt_oauth_tx.clone();
            std::thread::spawn(move || {
                let res = fetch_stream_ingestion().map_err(|e| e.to_string());
                let _ = tx.send(YtOAuthMsg::StreamKeyReady(res));
            });
        }

        let mut app = Self {
            frames,
            audio,
            backend,
            settings,
            pinned_udid,
            devices: Vec::new(),
            connected_name: None,
            connected_transport: None,
            connecting_udid: None,
            active_udid: None,
            blocked_auto_udid: None,
            connected_at: None,
            stream_ws_trimmed: false,
            auto_reconnect_target: None,
            auto_reconnect_attempts: 0,
            auto_connect_usb: true,
            driver_installing: None,
            status_line: initial_status,
            audio_output_devices: Vec::new(),
            audio_devices_loaded: false,
            recorder: None,
            rec_saving: false,
            rec_done_rx,
            rec_done_tx,
            replay_saving: false,
            replay_done_rx,
            replay_done_tx,
            folder_pick_rx,
            folder_pick_tx,
            folder_pick_busy: false,
            last_saved_settings,
            vcam: None,
            live_streamer: None,
            chat_buffer: Arc::new(parking_lot::Mutex::new(LiveChatBuffer::new())),
            chat_listener: None,
            chat_bridge: None,
            yt_chat_stop: None,
            yt_chat_status: Arc::new(parking_lot::Mutex::new(String::new())),
            yt_broadcast_active_api: false,
            chat_login_child: None,
            tt_slabs_tx,
            tt_slabs_rx,
            tt_slabs_oauth_cancel: None,
            yt_oauth_tx,
            yt_oauth_rx,
            yt_oauth_cancel: None,
            live_ui: init_live_ui,
            update_checking: false,
            update_manual_check: false,
            available_update: None,
            update_state: UpdateInstallState::Idle,
            update_rx,
            update_tx,
            update_install_rx,
            update_install_tx,
            pending_update_exit: false,
            popup_requested: false,
            texture: None,
            last_uploaded_seq: 0,
            video_stage: None,
            pending_stage_cfg: StageConfig::default(),
            parent_hwnd: 0,
            pre_stream_home_size: HOME_DEFAULT_SIZE,
            pending_restore_home_size: false,
            last_fitted_video_dims: None,
            last_fitted_drawer_open: false,
            last_observed_inner_size: None,
            resize_origin_size: None,
            resize_settle_at: None,
            last_resize_dir: None,
            last_sent_inner_size: None,
            was_max_or_fs: false,
            pip_mode: false,
            pip_window_positioned: false,
            drawer: ActiveDrawer::None,
            settings_accordion: SettingsAccordionState::default(),
            effects_applied: false,
            effects_dirty: true,
            last_always_on_top,
            is_maximized: false,
            is_fullscreen: false,
            last_pointer_pos: Pos2::ZERO,
            last_pointer_move: Instant::now(),
            toast: None,
            ocr_result: None,
            ocr_busy: false,
            ocr_show_overlay: true,
            ocr_rx,
            ocr_tx,
        };

        app.refresh_chat_auth_status();
        if auto_check_updates {
            app.trigger_update_check(false);
        }
        app
    }

    fn connect_usb_device(&mut self, udid: String, name: &str) {
        let t = self.settings.language.strings();
        self.auto_reconnect_target = None;
        self.connecting_udid = Some(udid.clone());
        self.active_udid = Some(udid.clone());
        self.status_line = format!("{} {name}...", t.status_connecting_prefix);
        let cmd = if udid.starts_with("AOA-") {
            BackendCommand::ConnectAndroidUsb(udid)
        } else {
            BackendCommand::ConnectUsb(udid)
        };
        let _ = self.backend.cmd_tx.send(cmd);
    }

    fn disconnect_session(&mut self) {
        self.auto_reconnect_target = None;
        self.auto_reconnect_attempts = 0;
        if self.recorder.is_some() {
            self.stop_recording();
        }
        if let Some(udid) = self
            .connecting_udid
            .take()
            .or_else(|| self.active_udid.take())
            .or_else(|| self.devices.first().map(|d| d.id.clone()))
        {
            self.blocked_auto_udid = Some(udid);
        }
        let _ = self.backend.cmd_tx.send(BackendCommand::Disconnect);
    }

    fn reconnect_active_device(&mut self) {
        let Some(udid) = self
            .active_udid
            .clone()
            .or_else(|| self.connecting_udid.clone())
            .or_else(|| self.devices.first().map(|d| d.id.clone()))
        else {
            return;
        };
        let t = self.settings.language.strings();
        self.auto_reconnect_target = None;
        self.auto_reconnect_attempts = 0;
        self.blocked_auto_udid = None;
        self.connecting_udid = Some(udid.clone());
        self.active_udid = Some(udid.clone());
        self.status_line = format!("{}...", t.reconnect_usb_tip);
        let cmd = if udid.starts_with("AOA-") {
            BackendCommand::ReconnectAndroidUsb(udid)
        } else {
            BackendCommand::ReconnectUsb(udid)
        };
        let _ = self.backend.cmd_tx.send(cmd);
        self.toast = Some((t.reconnect_usb_tip.to_string(), Instant::now()));
    }

    fn toggle_recording(&mut self) {
        let lang = self.settings.language;
        let t = lang.strings();
        if self.recorder.is_some() {
            self.stop_recording();
        } else if self.rec_saving {
            self.toast = Some((t.toast_rec_saving_prev.to_string(), Instant::now()));
        } else {
            let rec_dir = resolve_recordings_dir(&self.settings.record_output_dir);
            match ScreenRecorder::start_with_profile(
                Arc::clone(&self.frames),
                Arc::clone(&self.audio),
                self.settings.record_mic_mode,
                self.settings.rotation,
                Some(&rec_dir),
                self.settings.record_quality,
                self.settings.record_encoder,
            ) {
                Ok(rec) => {
                    let mic_info = lang.mic_label(self.settings.record_mic_mode);
                    self.recorder = Some(rec);
                    self.toast = Some((
                        format!("{} ({mic_info})", t.toast_rec_started_prefix),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    self.toast = Some((
                        format!("{} {e}", t.toast_rec_failed_prefix),
                        Instant::now(),
                    ));
                }
            }
        }
    }

    fn stop_recording(&mut self) {
        let t = self.settings.language.strings();
        if let Some(rec) = self.recorder.take() {
            self.rec_saving = true;
            rec.stop_async_result(self.rec_done_tx.clone());
            self.toast = Some((t.toast_rec_saving.to_string(), Instant::now()));
        }
    }

    fn save_tt_slabs_state(&self) {
        let username = self
            .live_ui
            .tt_slabs_account
            .as_ref()
            .map(|a| a.username.trim().trim_start_matches('@').to_string())
            .filter(|u| !u.is_empty() && !u.eq_ignore_ascii_case("unknown"))
            .unwrap_or_default();
        save_tt_slabs_config(&TikTokSlabsConfig {
            token: self.live_ui.tt_slabs_token.trim().to_string(),
            username,
            title: self.live_ui.tt_slabs_title.clone(),
            game_name: self.live_ui.tt_slabs_game_query.clone(),
            game_id: self.live_ui.tt_slabs_game_id.clone(),
            audience_type: if self.live_ui.tt_slabs_mature { "1" } else { "0" }.to_string(),
        });
    }

    fn cancel_yt_oauth(&mut self) {
        if let Some(flag) = self.yt_oauth_cancel.take() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.live_ui.yt_oauth_waiting = false;
        self.live_ui.yt_oauth_status.clear();
    }

    fn poll_yt_oauth_msgs(&mut self) {
        while let Ok(msg) = self.yt_oauth_rx.try_recv() {
            match msg {
                YtOAuthMsg::LoginDone(Ok(cfg)) => {
                    self.yt_oauth_cancel = None;
                    self.live_ui.yt_oauth_waiting = false;
                    self.live_ui.yt_oauth_logged_in = cfg.is_logged_in();
                    self.live_ui.yt_oauth_channel_title = cfg.channel_title;
                    self.live_ui.yt_oauth_error = None;
                    self.live_ui.yt_oauth_status.clear();
                    self.refresh_chat_auth_status();
                    self.toast = Some(("Google sign-in successful. Fetching Stream Key...".into(), Instant::now()));
                    self.trigger_yt_oauth_fetch_key();
                }
                YtOAuthMsg::LoginDone(Err(e)) => {
                    if e == "Login Google dibatalkan." {
                        continue;
                    }
                    self.yt_oauth_cancel = None;
                    self.live_ui.yt_oauth_waiting = false;
                    self.live_ui.yt_oauth_error = Some(e);
                    self.live_ui.yt_oauth_status.clear();
                }
                YtOAuthMsg::StreamKeyReady(Ok((url, key))) => {
                    if let Some(t) = self
                        .live_ui
                        .targets
                        .iter_mut()
                        .find(|t| t.platform == StreamPlatform::YouTube)
                    {
                        t.server_url = url;
                        t.stream_key = key;
                    }
                    self.live_ui.yt_oauth_error = None;
                    self.toast = Some(("YouTube URL & Stream Key filled automatically.".into(), Instant::now()));
                }
                YtOAuthMsg::StreamKeyReady(Err(e)) => {
                    self.live_ui.yt_oauth_error = Some(e);
                }
                YtOAuthMsg::BroadcastReady(Ok(vid)) => {
                    self.live_ui.yt_oauth_error = None;
                    self.toast = Some((
                        format!("YouTube Live active: youtube.com/watch?v={vid}"),
                        Instant::now(),
                    ));
                }
                YtOAuthMsg::BroadcastReady(Err(e)) => {
                    self.live_ui.yt_oauth_error = Some(e);
                }
                YtOAuthMsg::StopDone(Ok(n)) => {
                    if n > 0 {
                        self.toast = Some((format!("YouTube Live ended automatically ({n})."), Instant::now()));
                    }
                }
                YtOAuthMsg::StopDone(Err(e)) => {
                    self.live_ui.yt_oauth_error = Some(e);
                }
            }
        }
    }

    fn trigger_yt_oauth_login(&mut self) {
        self.cancel_yt_oauth();
        let mut cfg = load_yt_oauth_config();
        cfg.client_id = self.live_ui.yt_oauth_client_id.trim().to_string();
        cfg.client_secret = self.live_ui.yt_oauth_client_secret.trim().to_string();
        save_yt_oauth_config(&cfg);
        if cfg.effective_client_id().is_empty() {
            self.live_ui.yt_oauth_error = Some("Enter Google OAuth Client ID first.".to_string());
            return;
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.yt_oauth_cancel = Some(Arc::clone(&cancel));
        self.live_ui.yt_oauth_waiting = true;
        self.live_ui.yt_oauth_error = None;
        self.live_ui.yt_oauth_status = "Waiting for Google sign-in in browser...".to_string();
        let tx = self.yt_oauth_tx.clone();
        std::thread::spawn(move || {
            let res = run_google_oauth_flow(cfg, Duration::from_secs(300), cancel)
                .map_err(|e| e.to_string());
            let _ = tx.send(YtOAuthMsg::LoginDone(res));
        });
    }

    fn trigger_yt_oauth_fetch_key(&mut self) {
        self.live_ui.yt_oauth_error = None;
        let tx = self.yt_oauth_tx.clone();
        std::thread::spawn(move || {
            let res = fetch_stream_ingestion().map_err(|e| e.to_string());
            let _ = tx.send(YtOAuthMsg::StreamKeyReady(res));
        });
    }

    fn trigger_yt_oauth_logout(&mut self) {
        self.cancel_yt_oauth();
        let mut cfg = load_yt_oauth_config();
        clear_yt_oauth_tokens(&mut cfg);
        self.live_ui.yt_oauth_logged_in = false;
        self.live_ui.yt_oauth_channel_title.clear();
        self.live_ui.yt_oauth_error = None;
        self.live_ui.yt_oauth_status.clear();
        self.refresh_chat_auth_status();
        self.toast = Some(("Logout Google selesai.".into(), Instant::now()));
    }

    fn cancel_tt_slabs_oauth(&mut self) {
        if let Some(flag) = self.tt_slabs_oauth_cancel.take() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.live_ui.tt_slabs_oauth_waiting = false;
        self.live_ui.tt_slabs_busy = false;
        self.live_ui.tt_slabs_status.clear();
    }

    fn poll_tt_slabs_msgs(&mut self) {
        while let Ok(msg) = self.tt_slabs_rx.try_recv() {
            self.live_ui.tt_slabs_busy = false;
            match msg {
                TtSlabsMsg::TokenLoaded(Ok(tok)) => {
                    self.tt_slabs_oauth_cancel = None;
                    self.live_ui.tt_slabs_oauth_waiting = false;
                    self.live_ui.tt_slabs_token = tok;
                    self.live_ui.tt_slabs_error = None;
                    self.live_ui.tt_slabs_status = "Token loaded. Verifying...".to_string();
                    self.save_tt_slabs_state();
                    self.trigger_tt_slabs_verify();
                }
                TtSlabsMsg::TokenLoaded(Err(e)) => {
                    if e == "Login Streamlabs dibatalkan." {
                        continue;
                    }
                    self.tt_slabs_oauth_cancel = None;
                    self.live_ui.tt_slabs_oauth_waiting = false;
                    self.live_ui.tt_slabs_error = Some(e);
                    self.live_ui.tt_slabs_status.clear();
                }
                TtSlabsMsg::AccountInfo(Ok(info)) => {
                    self.live_ui.tt_slabs_error = None;
                    self.live_ui.tt_slabs_status = "Token valid.".to_string();
                    self.live_ui.tt_slabs_account = Some(info);
                    self.save_tt_slabs_state();
                    self.refresh_chat_auth_status();
                    if self.chat_listener.is_some()
                        && self.chat_bridge.is_none()
                        && let Some(l) = &self.chat_listener
                    {
                        let port = l.port();
                        self.start_chat_bridge_if_configured(port);
                    }
                }
                TtSlabsMsg::AccountInfo(Err(e)) => {
                    self.live_ui.tt_slabs_error = Some(e);
                    self.live_ui.tt_slabs_status.clear();
                    self.live_ui.tt_slabs_account = None;
                    self.refresh_chat_auth_status();
                }
                TtSlabsMsg::Categories(Ok(cats)) => {
                    self.live_ui.tt_slabs_error = None;
                    if cats.is_empty() {
                        self.live_ui.tt_slabs_status = "No categories found.".to_string();
                    } else {
                        self.live_ui.tt_slabs_status = format!("{} categories found.", cats.len());
                    }
                    self.live_ui.tt_slabs_game_suggestions = cats;
                }
                TtSlabsMsg::Categories(Err(e)) => {
                    self.live_ui.tt_slabs_error = Some(e);
                    self.live_ui.tt_slabs_status.clear();
                }
                TtSlabsMsg::StartReady(Ok(session)) => {
                    if let Some(t) = self
                        .live_ui
                        .targets
                        .iter_mut()
                        .find(|t| t.platform == StreamPlatform::TikTok)
                    {
                        t.server_url = session.rtmp;
                        t.stream_key = session.key;
                    }
                    self.live_ui.tt_slabs_active_stream_id = if session.stream_id.is_empty() {
                        None
                    } else {
                        Some(session.stream_id)
                    };
                    self.live_ui.tt_slabs_error = None;
                    self.live_ui.tt_slabs_status = "TikTok Live ready, starting stream...".to_string();
                    self.start_live_streamer_now();
                }
                TtSlabsMsg::StartReady(Err(e)) => {
                    self.live_ui.tt_slabs_error = Some(e.clone());
                    self.live_ui.tt_slabs_status.clear();
                    self.live_ui.status = StreamStatus::Error(e.clone());
                    self.toast = Some((format!("TikTok verification failed: {e}"), Instant::now()));
                }
            }
        }
    }

    fn trigger_tt_slabs_load_pc(&mut self) {
        self.cancel_tt_slabs_oauth();
        self.live_ui.tt_slabs_busy = true;
        self.live_ui.tt_slabs_error = None;
        self.live_ui.tt_slabs_status = "Searching for Streamlabs token on PC...".to_string();
        let tx = self.tt_slabs_tx.clone();
        std::thread::spawn(move || {
            let res = find_local_streamlabs_token().map_err(|e| e.to_string());
            let _ = tx.send(TtSlabsMsg::TokenLoaded(res));
        });
    }

    fn trigger_tt_slabs_load_web(&mut self) {
        self.cancel_tt_slabs_oauth();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.tt_slabs_oauth_cancel = Some(Arc::clone(&cancel));
        self.live_ui.tt_slabs_oauth_waiting = true;
        self.live_ui.tt_slabs_busy = true;
        self.live_ui.tt_slabs_error = None;
        self.live_ui.tt_slabs_status = "Opening Streamlabs TikTok sign-in in browser...".to_string();
        let tx = self.tt_slabs_tx.clone();
        std::thread::spawn(move || {
            let res =
                run_web_oauth_flow(Duration::from_secs(300), cancel).map_err(|e| e.to_string());
            let _ = tx.send(TtSlabsMsg::TokenLoaded(res));
        });
    }

    fn trigger_tt_slabs_verify(&mut self) {
        self.cancel_tt_slabs_oauth();
        let tok = self.live_ui.tt_slabs_token.trim().to_string();
        if tok.is_empty() {
            self.live_ui.tt_slabs_error = Some("Streamlabs token is empty.".to_string());
            return;
        }
        self.save_tt_slabs_state();
        self.live_ui.tt_slabs_busy = true;
        self.live_ui.tt_slabs_error = None;
        self.live_ui.tt_slabs_status = "Verifying token...".to_string();
        let tx = self.tt_slabs_tx.clone();
        std::thread::spawn(move || {
            let res = fetch_account_info(&tok).map_err(|e| e.to_string());
            let _ = tx.send(TtSlabsMsg::AccountInfo(res));
        });
    }

    fn trigger_tt_slabs_search_games(&mut self) {
        let tok = self.live_ui.tt_slabs_token.trim().to_string();
        let query = self.live_ui.tt_slabs_game_query.trim().to_string();
        if tok.is_empty() {
            self.live_ui.tt_slabs_error = Some("Streamlabs token is empty.".to_string());
            return;
        }
        self.live_ui.tt_slabs_busy = true;
        self.live_ui.tt_slabs_error = None;
        self.live_ui.tt_slabs_status = "Searching game categories...".to_string();
        let tx = self.tt_slabs_tx.clone();
        std::thread::spawn(move || {
            let res = search_categories(&tok, &query).map_err(|e| e.to_string());
            let _ = tx.send(TtSlabsMsg::Categories(res));
        });
    }

    fn toggle_live_stream(&mut self) {
        if let Some(streamer) = self.live_streamer.take() {
            streamer.stop();
            self.stop_yt_chat_poller();
            if let Some(bridge) = self.chat_bridge.take() {
                bridge.stop();
            }
            if let Some(listener) = self.chat_listener.take() {
                listener.stop();
            }
            self.live_ui.chat_listener_active = false;
            self.live_ui.chat_status_text.clear();
            self.live_ui.status = StreamStatus::Offline;
            self.live_ui.elapsed_secs = 0;
            self.live_ui.active_encoder.clear();
            self.live_ui.active_target_count = 0;
            self.live_ui.active_warning = None;
            self.live_ui.health = LiveStreamHealthSnapshot::default();
            self.live_ui.yt_viewers = None;
            self.live_ui.tt_viewers = None;
            if let Some(sid) = self.live_ui.tt_slabs_active_stream_id.take() {
                let tok = self.live_ui.tt_slabs_token.trim().to_string();
                std::thread::spawn(move || {
                    let _ = end_tiktok_stream(&tok, &sid);
                });
            }
            if self.yt_broadcast_active_api {
                self.yt_broadcast_active_api = false;
                let tx = self.yt_oauth_tx.clone();
                std::thread::spawn(move || {
                    let res = stop_active_broadcasts().map_err(|e| e.to_string());
                    let _ = tx.send(YtOAuthMsg::StopDone(res));
                });
            }
            self.toast = Some(("Live stream stopped.".into(), Instant::now()));
            return;
        }

        let tiktok_enabled = self
            .live_ui
            .targets
            .iter()
            .any(|t| t.platform == StreamPlatform::TikTok && t.enabled);
        let tok = self.live_ui.tt_slabs_token.trim().to_string();
        if tiktok_enabled && !tok.is_empty() {
            // Always verify token & fetch a fresh TikTok RTMP/Key via Streamlabs before going live.
            self.save_tt_slabs_state();
            self.live_ui.tt_slabs_busy = true;
            self.live_ui.tt_slabs_error = None;
            self.live_ui.tt_slabs_status = "Verifying token & opening TikTok room...".to_string();
            let title = self.live_ui.tt_slabs_title.clone();
            let cat_id = self.live_ui.tt_slabs_game_id.clone();
            let aud = if self.live_ui.tt_slabs_mature { "1" } else { "0" }.to_string();
            let tx = self.tt_slabs_tx.clone();
            std::thread::spawn(move || {
                let res = start_tiktok_stream(&tok, &title, &cat_id, &aud).map_err(|e| e.to_string());
                let _ = tx.send(TtSlabsMsg::StartReady(res));
            });
            return;
        }

        self.start_live_streamer_now();
    }

    fn start_live_streamer_now(&mut self) {

        let (width, height) = self
            .frames
            .latest_yuv()
            .map(|f| (f.width, f.height))
            .unwrap_or((1280, 720));

        let secrets: Vec<String> = self
            .live_ui
            .targets
            .iter()
            .filter(|t| t.enabled)
            .map(|t| t.stream_key.clone())
            .collect();

        let cfg = StreamConfig {
            targets: self.live_ui.targets.clone(),
            width,
            height,
            rotation: self.settings.rotation,
            resolution: self.live_ui.resolution,
            fps: self.live_ui.fps,
            video_bitrate_kbps: self.live_ui.video_bitrate_kbps,
            audio_bitrate_kbps: 128,
            encoder_mode: self.settings.record_encoder,
            mic_mode: self.settings.record_mic_mode,
        };

        match LiveStreamer::start(cfg, Arc::clone(&self.frames), Arc::clone(&self.audio)) {
            Ok(s) => {
                self.live_ui.status = s.status();
                self.live_ui.active_encoder = s.encoder_name().to_string();
                self.live_ui.active_target_count = s.target_count();
                self.live_ui.active_warning = None;
                self.live_ui.health = s.health();
                self.live_ui.elapsed_secs = 0;

                // Optional auto-start Live Chat listener & bridge (turn off in Settings to save ~70-250 MB RAM).
                if self.settings.auto_live_chat {
                    if self.chat_listener.is_none() {
                        match LiveChatListener::start(DEFAULT_CHAT_PORT, Arc::clone(&self.chat_buffer)) {
                            Ok(l) => {
                                let port = l.port();
                                self.chat_listener = Some(l);
                                self.live_ui.chat_listener_active = true;
                                self.live_ui.chat_error = None;
                                self.start_chat_bridge_if_configured(port);
                            }
                            Err(err) => {
                                self.live_ui.chat_error = Some(err.to_string());
                            }
                        }
                    } else if self.chat_bridge.is_none()
                        && let Some(l) = &self.chat_listener
                    {
                        let port = l.port();
                        self.start_chat_bridge_if_configured(port);
                    }
                }

                // Cache manually entered or fetched YouTube stream key locally (0 API calls next launch).
                if let Some(yt_t) = self
                    .live_ui
                    .targets
                    .iter()
                    .find(|t| t.platform == StreamPlatform::YouTube && t.enabled)
                {
                    let key = yt_t.stream_key.trim();
                    let url = yt_t.server_url.trim();
                    if !key.is_empty() {
                        let mut cfg = load_yt_oauth_config();
                        if cfg.cached_stream_key != key || cfg.cached_rtmp_url != url {
                            cfg.cached_stream_key = key.to_string();
                            cfg.cached_rtmp_url = url.to_string();
                            save_yt_oauth_config(&cfg);
                        }
                    }
                    // Opt-in YouTube Data API broadcast automation (~154 units/stream).
                    // Default OFF = OBS 0-quota mode (pushes straight to persistent YouTube Stream Key).
                    if self.live_ui.yt_oauth_logged_in && self.live_ui.yt_auto_broadcast {
                        self.yt_broadcast_active_api = true;
                        let title_hint = self.live_ui.tt_slabs_title.clone();
                        let tx = self.yt_oauth_tx.clone();
                        std::thread::spawn(move || {
                            let res = ensure_broadcast_ready(&title_hint).map_err(|e| e.to_string());
                            let _ = tx.send(YtOAuthMsg::BroadcastReady(res));
                        });
                    }
                }

                let dest_lbl = if s.target_count() == 1 {
                    "target"
                } else {
                    "targets"
                };
                let msg = format!(
                    "Live stream started ({} {dest_lbl}, {})",
                    s.target_count(),
                    s.encoder_name()
                );
                self.live_streamer = Some(s);
                self.toast = Some((msg, Instant::now()));
            }
            Err(e) => {
                let safe = redact_secrets(&e.to_string(), &secrets);
                self.live_ui.status = StreamStatus::Error(safe.clone());
                self.toast = Some((format!("Failed to start live stream: {safe}"), Instant::now()));
            }
        }
    }

    fn refresh_chat_auth_status(&mut self) {
        let auth = load_chat_auth_status();
        // Prefer native Google OAuth session for YouTube Live Chat.
        if self.live_ui.yt_oauth_logged_in {
            self.live_ui.yt_logged_in = true;
            self.live_ui.yt_account_label = if !self.live_ui.yt_oauth_channel_title.trim().is_empty() {
                self.live_ui.yt_oauth_channel_title.clone()
            } else if !auth.yt_label.trim().is_empty() {
                auth.yt_label
            } else {
                "YouTube".to_string()
            };
        } else {
            self.live_ui.yt_logged_in = auth.yt_logged_in;
            self.live_ui.yt_account_label = auth.yt_label;
        }
        // Prefer native Streamlabs TikTok session for TikTok Live Chat.
        if let Some(acc) = &self.live_ui.tt_slabs_account {
            self.live_ui.tt_logged_in = true;
            let uname = acc.username.trim().trim_start_matches('@');
            self.live_ui.tt_account_label = if uname.is_empty() {
                "TikTok".to_string()
            } else {
                format!("@{uname}")
            };
        } else if !self.live_ui.tt_slabs_token.trim().is_empty() {
            self.live_ui.tt_logged_in = true;
            self.live_ui.tt_account_label = if !auth.tt_label.trim().is_empty() {
                auth.tt_label
            } else {
                "TikTok".to_string()
            };
        } else {
            self.live_ui.tt_logged_in = auth.tt_logged_in;
            self.live_ui.tt_account_label = auth.tt_label;
        }
    }

    fn start_chat_login(&mut self, platform: StreamPlatform) {
        self.live_ui.chat_error = None;
        match platform {
            StreamPlatform::YouTube => {
                // Reuse the official native Google OAuth 2.0 login (works on fresh PCs).
                self.trigger_yt_oauth_login();
                self.live_ui.chat_status_text =
                    "Waiting for Google sign-in in browser...".to_string();
            }
            StreamPlatform::TikTok => {
                // Reuse the native Streamlabs TikTok PKCE OAuth login (works on fresh PCs).
                self.trigger_tt_slabs_load_web();
                self.live_ui.chat_status_text =
                    "Waiting for TikTok sign-in in browser...".to_string();
            }
            StreamPlatform::Custom => {}
        }
    }

    fn logout_chat(&mut self, platform: StreamPlatform) {
        let _ = logout_chat_platform(platform);
        match platform {
            StreamPlatform::YouTube => {
                self.trigger_yt_oauth_logout();
            }
            StreamPlatform::TikTok => {
                self.cancel_tt_slabs_oauth();
                self.live_ui.tt_slabs_token.clear();
                self.live_ui.tt_slabs_account = None;
                self.live_ui.tt_slabs_status.clear();
                self.live_ui.tt_slabs_error = None;
                self.save_tt_slabs_state();
            }
            StreamPlatform::Custom => {}
        }
        self.refresh_chat_auth_status();
        if let Some(old) = self.chat_bridge.take() {
            old.stop();
        }
        if let Some(l) = &self.chat_listener {
            let port = l.port();
            self.start_chat_bridge_if_configured(port);
        }
        self.toast = Some(("Live chat account signed out.".into(), Instant::now()));
    }

    fn stop_yt_chat_poller(&mut self) {
        if let Some(flag) = self.yt_chat_stop.take() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.yt_chat_status.lock().clear();
    }

    fn start_chat_bridge_if_configured(&mut self, port: u16) {
        self.stop_yt_chat_poller();
        if let Some(old) = self.chat_bridge.take() {
            old.stop();
        }
        self.refresh_chat_auth_status();
        let auth = load_chat_auth_status();

        // Start pure-Rust zero-quota YouTube InnerTube chat poller (0 API units, 0 Python required).
        let yt_hint = if self.live_ui.yt_oauth_logged_in {
            let cid = load_yt_oauth_config().channel_id;
            let trimmed = cid.trim();
            if trimmed.starts_with("UC") {
                Some(trimmed.to_string())
            } else {
                None
            }
        } else if auth.yt_logged_in && auth.yt_label.trim().starts_with('@') {
            Some(auth.yt_label.trim().to_string())
        } else {
            None
        };
        let use_native_yt = self.live_ui.yt_oauth_logged_in || yt_hint.is_some();
        if use_native_yt {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            self.yt_chat_stop = Some(Arc::clone(&stop));
            let _ = spawn_live_chat_poller(
                Arc::clone(&self.chat_buffer),
                Arc::clone(&self.yt_chat_status),
                stop,
                yt_hint,
            );
        }

        // Resolve TikTok chat target: prefer verified Streamlabs @username.
        let tt_target = if let Some(acc) = &self.live_ui.tt_slabs_account {
            let uname = acc.username.trim().trim_start_matches('@');
            if !uname.is_empty() && !uname.eq_ignore_ascii_case("unknown") {
                format!("@{uname}")
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        // If Streamlabs token exists but username isn't resolved yet, fetch it now so
        // AccountInfo handler will immediately attach the TikTok chat bridge.
        if tt_target.is_empty() && !self.live_ui.tt_slabs_token.trim().is_empty() {
            tracing::info!("TikTok chat bridge menunggu verifikasi username Streamlabs...");
            let tok = self.live_ui.tt_slabs_token.trim().to_string();
            let tx = self.tt_slabs_tx.clone();
            std::thread::spawn(move || {
                let res = fetch_account_info(&tok).map_err(|e| e.to_string());
                let _ = tx.send(TtSlabsMsg::AccountInfo(res));
            });
        }

        let use_legacy_tt = tt_target.is_empty() && auth.tt_logged_in;
        if tt_target.is_empty() && !use_legacy_tt {
            if !use_native_yt {
                self.live_ui.chat_status_text.clear();
            }
            return;
        }

        tracing::info!("Memulai TikTok live chat bridge (port={port}, tt='{tt_target}', auto_tt={use_legacy_tt})");
        match ManagedChatBridge::start(port, "", false, &tt_target, use_legacy_tt) {
            Ok(b) => {
                self.live_ui.chat_status_text = b.status_text();
                self.chat_bridge = Some(b);
                self.live_ui.chat_error = None;
            }
            Err(e) => {
                self.live_ui.chat_error = Some(e.to_string());
                if !use_native_yt {
                    self.live_ui.chat_status_text.clear();
                }
            }
        }
    }

    fn toggle_chat_listener(&mut self) {
        self.stop_yt_chat_poller();
        if let Some(bridge) = self.chat_bridge.take() {
            bridge.stop();
        }
        if let Some(listener) = self.chat_listener.take() {
            listener.stop();
            self.live_ui.chat_listener_active = false;
            self.live_ui.chat_status_text.clear();
            self.toast = Some(("Live chat dihentikan.".into(), Instant::now()));
            return;
        }
        match LiveChatListener::start(DEFAULT_CHAT_PORT, Arc::clone(&self.chat_buffer)) {
            Ok(l) => {
                let port = l.port();
                self.chat_listener = Some(l);
                self.live_ui.chat_listener_active = true;
                self.live_ui.chat_error = None;
                self.start_chat_bridge_if_configured(port);
                let msg = if self.chat_bridge.is_some() || self.yt_chat_stop.is_some() {
                    "Live chat dimulai (YouTube / TikTok).".to_string()
                } else {
                    format!("Chat listener aktif di 127.0.0.1:{port}")
                };
                self.toast = Some((msg, Instant::now()));
            }
            Err(e) => {
                self.live_ui.chat_error = Some(e.to_string());
                self.live_ui.chat_listener_active = false;
            }
        }
    }

    fn open_live_chat_url(&mut self, raw_url: &str) {
        match validate_chat_url(raw_url) {
            Ok(url) => {
                self.live_ui.chat_error = None;
                open_url_in_default_browser(&url);
                self.toast = Some(("Dibuka di browser.".into(), Instant::now()));
            }
            Err(e) => {
                self.live_ui.chat_error = Some(e.to_string());
            }
        }
    }

    fn toggle_vcam(&mut self) {
        let t = self.settings.language.strings();
        if self.vcam.take().is_some() {
            self.toast = Some((t.toast_vcam_off.into(), Instant::now()));
        } else {
            match VirtualCamBridge::start(
                Arc::clone(&self.frames),
                Arc::clone(&self.audio),
                self.settings.rotation,
            ) {
                Ok(bridge) => {
                    self.vcam = Some(bridge);
                    self.toast = Some((t.toast_vcam_on.into(), Instant::now()));
                }
                Err(e) => {
                    self.toast = Some((
                        format!("{} {e}", t.toast_vcam_failed_prefix),
                        Instant::now(),
                    ));
                }
            }
        }
    }

    fn apply_rotation(&mut self, rot: Rotation) {
        if self.settings.rotation != rot {
            self.settings.rotation = rot;
            self.last_uploaded_seq = 0;
            // Force immediate aspect-ratio re-fit on the next frame
            self.last_fitted_video_dims = None;
            if let Some(ref vc) = self.vcam {
                vc.set_rotation(rot);
            }
            if let Some(ref rec) = self.recorder {
                rec.set_rotation(rot);
            }
        }
    }

    fn cycle_rotation(&mut self) {
        let next = self.settings.rotation.next();
        self.apply_rotation(next);
    }

    fn set_usb_fast_charge(&mut self, enabled: bool) {
        self.settings.usb_fast_charge = enabled;
        let _ = self
            .backend
            .cmd_tx
            .send(BackendCommand::SetFastCharge(enabled));
        let t = self.settings.language.strings();
        let msg = if enabled {
            t.toast_fast_charge_on
        } else {
            t.toast_fast_charge_off
        };
        self.toast = Some((msg.to_string(), Instant::now()));
    }

    fn refresh_audio_devices(&mut self) {
        self.audio_output_devices = AudioPlayer::list_output_devices();
        self.audio_devices_loaded = true;
    }

    fn switch_audio_output_device(&mut self, desired_name: String) {
        let t = self.settings.language.strings();
        match self.audio.set_output_device(&desired_name) {
            Ok(actual) => {
                self.toast = Some((
                    format!("{} {actual}", t.toast_audio_switched_prefix),
                    Instant::now(),
                ));
            }
            Err(e) => {
                self.toast = Some((
                    format!("{} {e}", t.toast_audio_switch_failed),
                    Instant::now(),
                ));
            }
        }
    }

    fn set_replay_enabled(&mut self, enabled: bool) {
        self.settings.replay_enabled = enabled;
        self.frames
            .replay_buffer()
            .set_duration_secs(self.settings.replay_duration_secs);
        self.frames.replay_buffer().set_enabled(enabled);
        self.audio.set_replay_buffer(if enabled {
            Some(Arc::clone(self.frames.replay_buffer()))
        } else {
            None
        });
        let t = self.settings.language.strings();
        if enabled {
            self.toast = Some((
                format!(
                    "{} ({}s)",
                    t.toast_replay_armed_prefix, self.settings.replay_duration_secs
                ),
                Instant::now(),
            ));
        } else {
            self.toast = Some((t.toast_replay_off.to_string(), Instant::now()));
        }
    }

    fn trigger_save_replay(&mut self) {
        let t = self.settings.language.strings();
        if !self.settings.replay_enabled {
            self.set_replay_enabled(true);
            return;
        }
        if self.replay_saving {
            return;
        }
        self.replay_saving = true;
        self.toast = Some((t.toast_replay_saving.to_string(), Instant::now()));
        let rec_dir = resolve_recordings_dir(&self.settings.record_output_dir);
        self.frames.replay_buffer().save_replay_async(
            rec_dir,
            self.settings.rotation,
            self.settings.record_quality,
            self.settings.record_encoder,
            self.replay_done_tx.clone(),
        );
    }

    fn trigger_update_check(&mut self, manual: bool) {
        if self.update_checking || self.update_state.is_busy() {
            return;
        }
        self.update_checking = true;
        self.update_manual_check = manual;
        let tx = self.update_tx.clone();
        let frames = Arc::clone(&self.frames);
        let current = env!("CARGO_PKG_VERSION").to_string();
        std::thread::Builder::new()
            .name("screenx-update-check".into())
            .spawn(move || {
                let res = check_latest_release(&current);
                let _ = tx.send(res);
                frames.request_repaint();
            })
            .ok();
    }

    fn start_in_app_update(&mut self, rel: ReleaseInfo) {
        if self.update_state.is_busy() {
            return;
        }
        if !rel.is_direct_installer() {
            open_url_in_browser(&rel.download_url);
            return;
        }
        self.update_state = UpdateInstallState::Downloading {
            version: rel.version.clone(),
            downloaded: 0,
            total: rel.asset_size.unwrap_or(0),
        };
        let tx = self.update_install_tx.clone();
        let frames = Arc::clone(&self.frames);
        let wake_frames = Arc::clone(&self.frames);
        std::thread::Builder::new()
            .name("screenx-self-updater".into())
            .spawn(move || {
                download_and_verify_update(&rel, &tx, move || wake_frames.request_repaint());
            })
            .ok();
        frames.request_repaint();
    }

    fn launch_device_window(&mut self, udid: &str) {
        if let Ok(exe) = std::env::current_exe()
            && std::process::Command::new(exe)
                .args(["--device", udid])
                .spawn()
                .is_ok()
        {
            let t = self.settings.language.strings();
            self.toast = Some((t.toast_new_window_opened.to_string(), Instant::now()));
        }
    }

    fn toggle_pip_mode(&mut self, ctx: &egui::Context) {
        if self.connected_name.is_none() && !self.pip_mode {
            return;
        }
        let next = !self.pip_mode;
        if next {
            if self.is_fullscreen {
                self.is_fullscreen = false;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            }
            if self.is_maximized {
                self.is_maximized = false;
                ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
            }
            self.drawer = ActiveDrawer::None;
            self.pip_mode = true;
            self.pip_window_positioned = false;
            self.last_fitted_video_dims = None;
            self.effects_dirty = true;
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            let t = self.settings.language.strings();
            self.toast = Some((t.toast_pip_on.to_string(), Instant::now()));
        } else {
            self.pip_mode = false;
            self.pip_window_positioned = false;
            self.last_fitted_video_dims = None;
            self.effects_dirty = true;
            let level = if self.settings.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
            let t = self.settings.language.strings();
            self.toast = Some((t.toast_pip_off.to_string(), Instant::now()));
        }
    }

    fn open_recordings_folder(&mut self) {
        let dir = resolve_recordings_dir(&self.settings.record_output_dir);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
    }

    fn pick_recordings_folder(&mut self) {
        if self.folder_pick_busy {
            return;
        }
        self.folder_pick_busy = true;
        let initial = resolve_recordings_dir(&self.settings.record_output_dir);
        let tx = self.folder_pick_tx.clone();
        let frames = Arc::clone(&self.frames);
        std::thread::Builder::new()
            .name("screenx-folder-picker".into())
            .spawn(move || {
                let picked = pick_recordings_folder_dialog(&initial);
                let _ = tx.send(picked);
                frames.request_repaint();
            })
            .ok();
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.is_fullscreen = !self.is_fullscreen;
        self.effects_dirty = true;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.is_fullscreen));
        self.last_pointer_move = Instant::now();
    }

    fn usable_work_area(&self, ctx: &egui::Context) -> Rect {
        let ppp = ctx.pixels_per_point().max(0.5);
        #[cfg(windows)]
        if let Some(r) = monitor_work_area_points(self.parent_hwnd, ppp) {
            return r;
        }
        let mon = ctx
            .input(|i| i.viewport().monitor_size)
            .unwrap_or(Vec2::new(1440.0, 900.0));
        Rect::from_min_size(Pos2::ZERO, Vec2::new(mon.x, (mon.y - 48.0).max(400.0)))
    }

    fn send_window_inner_size(&mut self, ctx: &egui::Context, target: Vec2, recenter: bool) {
        let work = self.usable_work_area(ctx);
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(target));
        self.last_sent_inner_size = Some((target, Instant::now()));

        if recenter {
            let cur_center = ctx
                .input(|i| i.viewport().outer_rect)
                .map(|r| r.center())
                .unwrap_or_else(|| work.center());
            let new_pos = clamp_window_position_to_work_area(cur_center, target, work);
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(new_pos));
        } else if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
            // Keep right/bottom edge inside the usable work area if expanding (e.g. drawer opened)
            let clamped = clamp_window_top_left_to_work_area(outer.min, target, work);
            if (clamped.x - outer.min.x).abs() > 1.0 || (clamped.y - outer.min.y).abs() > 1.0 {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(clamped));
            }
        }
    }

    /// Adaptive Device-Aspect Window Sizing (Req #1):
    /// Keeps windowed video stage locked to exact `disp_w : disp_h` ratio (0px black bars)
    /// on first frame, orientation/rotation changes, drawer toggles, and manual edge/corner resizes.
    #[allow(clippy::too_many_arguments)]
    fn sync_adaptive_window_size(
        &mut self,
        ctx: &egui::Context,
        in_focus_stage: bool,
        has_frame: bool,
        disp_w: usize,
        disp_h: usize,
        bar_h: f32,
        drawer_w: f32,
    ) {
        let max_or_fs = self.is_maximized || self.is_fullscreen;
        let cur_inner = ctx.input(|i| i.viewport().inner_rect).map(|r| r.size());

        // Restore comfortable Home size after disconnecting from a portrait/landscape stream
        if self.pending_restore_home_size {
            self.pending_restore_home_size = false;
            if !max_or_fs && !in_focus_stage {
                let work = self.usable_work_area(ctx);
                let restore = Vec2::new(
                    self.pre_stream_home_size.x.min(work.width() * 0.92).max(520.0),
                    self.pre_stream_home_size.y.min(work.height() * 0.92).max(400.0),
                );
                self.send_window_inner_size(ctx, restore, true);
                self.last_observed_inner_size = Some(restore);
            }
        }

        if max_or_fs {
            self.was_max_or_fs = true;
            self.resize_settle_at = None;
            self.resize_origin_size = None;
            self.last_resize_dir = None;
            return;
        }

        let exited_max_or_fs = self.was_max_or_fs;
        self.was_max_or_fs = false;

        // While on Home screen, remember user's preferred Home window size
        if !in_focus_stage {
            if let Some(sz) = cur_inner {
                if sz.x >= 500.0 && sz.y >= 380.0 {
                    self.pre_stream_home_size = sz;
                }
                self.last_observed_inner_size = Some(sz);
            }
            return;
        }

        if !has_frame || disp_w == 0 || disp_h == 0 {
            if let Some(sz) = cur_inner {
                self.last_observed_inner_size = Some(sz);
            }
            return;
        }

        let work = self.usable_work_area(ctx);
        let ppp = ctx.pixels_per_point().max(0.5);
        let drawer_open = self.drawer != ActiveDrawer::None;
        let eff_drawer_w = if drawer_open { drawer_w } else { 0.0 };

        // 1. Auto-fit immediately when first frame arrives, device resolution/rotation changes,
        //    PiP toggles, or when returning to windowed mode from maximized/fullscreen.
        if self.last_fitted_video_dims != Some((disp_w, disp_h)) || exited_max_or_fs {
            if self.pip_mode {
                let (max_pip_w, max_pip_h) = if disp_w <= disp_h {
                    (work.width() * 0.36, (work.height() * 0.42).clamp(240.0, 480.0))
                } else {
                    ((work.width() * 0.34).clamp(300.0, 540.0), work.height() * 0.40)
                };
                let target = snap_stage_to_exact_aspect_points(
                    max_pip_w,
                    max_pip_h,
                    disp_w,
                    disp_h,
                    max_pip_w,
                    max_pip_h,
                    160.0,
                    140.0,
                    0.0,
                    0.0,
                    ppp,
                );
                self.last_fitted_video_dims = Some((disp_w, disp_h));
                self.last_fitted_drawer_open = false;
                self.resize_settle_at = None;
                self.resize_origin_size = None;
                self.last_resize_dir = None;
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(target));
                self.last_sent_inner_size = Some((target, Instant::now()));
                if !self.pip_window_positioned {
                    let corner = Pos2::new(
                        (work.right() - target.x - 20.0).max(work.left() + 8.0),
                        (work.bottom() - target.y - 20.0).max(work.top() + 8.0),
                    );
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(corner));
                    self.pip_window_positioned = true;
                }
                self.last_observed_inner_size = Some(target);
                return;
            }
            let target = compute_auto_fit_window_size(
                disp_w,
                disp_h,
                work.width(),
                work.height(),
                bar_h,
                eff_drawer_w,
                ppp,
            );
            self.last_fitted_video_dims = Some((disp_w, disp_h));
            self.last_fitted_drawer_open = drawer_open;
            self.resize_settle_at = None;
            self.resize_origin_size = None;
            self.last_resize_dir = None;
            self.send_window_inner_size(ctx, target, true);
            self.last_observed_inner_size = Some(target);
            return;
        }

        // 2. Smoothly expand/contract window width when opening/closing Settings or OCR drawer
        //    so the video stage keeps its exact aspect ratio with zero black bars.
        if drawer_open != self.last_fitted_drawer_open {
            self.last_fitted_drawer_open = drawer_open;
            if let Some(sz) = cur_inner {
                let prev_drawer_w = if drawer_open { 0.0 } else { drawer_w };
                let cur_stage_w = (sz.x - prev_drawer_w).max(160.0);
                let cur_stage_h = (sz.y - bar_h).max(160.0);
                let target = snap_stage_to_exact_aspect_points(
                    cur_stage_w,
                    cur_stage_h,
                    disp_w,
                    disp_h,
                    (work.width() * MANUAL_RESIZE_WORK_FRACTION - eff_drawer_w).max(160.0),
                    (work.height() * MANUAL_RESIZE_WORK_FRACTION - bar_h).max(160.0),
                    (MIN_WIN_W - eff_drawer_w).max(120.0),
                    (MIN_WIN_H - bar_h).max(120.0),
                    bar_h,
                    eff_drawer_w,
                    ppp,
                );
                self.resize_settle_at = None;
                self.resize_origin_size = None;
                self.last_resize_dir = None;
                self.send_window_inner_size(ctx, target, false);
                self.last_observed_inner_size = Some(target);
                return;
            }
        }

        // 3. Manual user resize in windowed mode: debounce slightly while dragging so we never
        //    fight the OS cursor, then snap cleanly to exact `disp_w : disp_h` (0px black bars!).
        let Some(sz) = cur_inner else {
            return;
        };

        if let Some(prev) = self.last_observed_inner_size {
            if (sz.x - prev.x).abs() > 0.5 || (sz.y - prev.y).abs() > 0.5 {
                let is_our_own_resize = self.last_sent_inner_size.is_some_and(|(sent, when)| {
                    when.elapsed() < Duration::from_millis(350)
                        && (sz.x - sent.x).abs() <= 2.5
                        && (sz.y - sent.y).abs() <= 2.5
                });
                if !is_our_own_resize {
                    if self.resize_origin_size.is_none() {
                        self.resize_origin_size = Some(prev);
                    }
                    self.resize_settle_at = Some(Instant::now() + Duration::from_millis(75));
                    ctx.request_repaint_after(Duration::from_millis(80));
                }
                self.last_observed_inner_size = Some(sz);
            }
        } else {
            self.last_observed_inner_size = Some(sz);
        }

        if let Some(due) = self.resize_settle_at {
            let pointer_down = ctx.input(|i| i.pointer.primary_down());
            if pointer_down || Instant::now() < due {
                ctx.request_repaint_after(Duration::from_millis(45));
            } else {
                self.resize_settle_at = None;
                let origin = self.resize_origin_size.take().unwrap_or(sz);
                let dir = self.last_resize_dir.take();
                let target = if self.pip_mode {
                    let aspect = (disp_w.max(1) as f32) / (disp_h.max(1) as f32);
                    let drive_w = match dir {
                        Some(ResizeDirection::East | ResizeDirection::West) => true,
                        Some(ResizeDirection::North | ResizeDirection::South) => false,
                        _ => (sz.x - origin.x).abs() >= (sz.y - origin.y).abs(),
                    };
                    let (dw_des, dh_des) = if drive_w {
                        (sz.x.max(160.0), (sz.x.max(160.0)) / aspect)
                    } else {
                        ((sz.y.max(140.0)) * aspect, sz.y.max(140.0))
                    };
                    snap_stage_to_exact_aspect_points(
                        dw_des,
                        dh_des,
                        disp_w,
                        disp_h,
                        work.width() * 0.70,
                        work.height() * 0.70,
                        160.0,
                        140.0,
                        0.0,
                        0.0,
                        ppp,
                    )
                } else {
                    compute_manual_snap_window_size(
                        sz,
                        origin,
                        dir,
                        disp_w,
                        disp_h,
                        work.width(),
                        work.height(),
                        bar_h,
                        eff_drawer_w,
                        ppp,
                    )
                };
                let already_sent_same = self.last_sent_inner_size.is_some_and(|(sent, when)| {
                    when.elapsed() < Duration::from_millis(500)
                        && (target.x - sent.x).abs() <= 1.5
                        && (target.y - sent.y).abs() <= 1.5
                });
                if !already_sent_same
                    && ((target.x - sz.x).abs() > 1.5 || (target.y - sz.y).abs() > 1.5)
                {
                    self.send_window_inner_size(ctx, target, false);
                }
            }
        }
    }

    fn poll_backend_events(&mut self) {
        while let Ok(ev) = self.backend.event_rx.try_recv() {
            match ev {
                BackendEvent::DevicesUpdated(devs) => {
                    let prev_ready: Vec<String> = self
                        .devices
                        .iter()
                        .filter(|d| !d.needs_driver_install)
                        .map(|d| d.id.clone())
                        .collect();
                    let newly_plugged_ready = devs.iter().any(|d| {
                        !d.needs_driver_install
                            && !prev_ready
                                .iter()
                                .any(|old| crate::usb_dock::udids_match(old, &d.id))
                    });
                    if newly_plugged_ready
                        && self.settings.auto_popup_on_usb
                        && self.pinned_udid.is_none()
                    {
                        self.popup_requested = true;
                    }

                    if let Some(ref blocked) = self.blocked_auto_udid
                        && !devs.iter().any(|d| &d.id == blocked) {
                            self.blocked_auto_udid = None;
                            self.auto_reconnect_attempts = 0;
                        }
                    if let Some((ref target_udid, _, _)) = self.auto_reconnect_target
                        && !devs.iter().any(|d| &d.id == target_udid) {
                            // Cable was physically unplugged -> cancel auto-reconnect cleanly
                            self.auto_reconnect_target = None;
                            self.auto_reconnect_attempts = 0;
                            self.pending_restore_home_size = true;
                            self.status_line =
                                self.settings.language.strings().status_disconnected.to_string();
                        }
                    self.devices = devs;

                    if self.auto_connect_usb
                        && self.connected_name.is_none()
                        && self.connecting_udid.is_none()
                        && self.driver_installing.is_none()
                        && self.auto_reconnect_target.is_none()
                    {
                        let ready_opt = if let Some(ref pin) = self.pinned_udid {
                            self.devices
                                .iter()
                                .find(|d| {
                                    !d.needs_driver_install
                                        && crate::usb_dock::udids_match(pin, &d.id)
                                })
                                .cloned()
                        } else {
                            self.devices
                                .iter()
                                .find(|d| !d.needs_driver_install)
                                .cloned()
                        };
                        if let Some(ready) = ready_opt
                            && self.blocked_auto_udid.as_deref() != Some(ready.id.as_str()) {
                                self.connect_usb_device(ready.id, &ready.name);
                            }
                    }
                }
                BackendEvent::StatusMessage(msg) => {
                    self.status_line = msg;
                }
                BackendEvent::ErrorMessage(err) => {
                    let was_streaming_usb = self.connected_name.is_some()
                        && matches!(
                            self.connected_transport,
                            Some(ConnectionTransport::Usb | ConnectionTransport::AndroidUsb)
                        );
                    let udid_opt = self
                        .connecting_udid
                        .take()
                        .or_else(|| self.active_udid.clone())
                        .or_else(|| self.devices.first().map(|d| d.id.clone()));

                    let err_low = err.to_ascii_lowercase();
                    let is_transient_usb = err_low.contains("-116")
                        || err_low.contains("timeout")
                        || err_low.contains("bulk_write");
                    if (was_streaming_usb || is_transient_usb)
                        && self.auto_connect_usb
                        && self.auto_reconnect_attempts < 3
                        && let Some(udid) = udid_opt
                    {
                        let dev_name = self
                            .connected_name
                            .clone()
                            .or_else(|| {
                                self.devices
                                    .iter()
                                    .find(|d| crate::usb_dock::udids_match(&d.id, &udid))
                                    .map(|d| d.name.clone())
                            })
                            .unwrap_or_else(|| "iPhone".to_string());
                        self.auto_reconnect_attempts =
                            self.auto_reconnect_attempts.saturating_add(1);
                        self.auto_reconnect_target = Some((
                            udid,
                            dev_name,
                            Instant::now() + Duration::from_millis(850),
                        ));
                        let t = self.settings.language.strings();
                        let msg = format!(
                            "{} ({}/3)...",
                            t.status_usb_reconnecting, self.auto_reconnect_attempts
                        );
                        self.status_line = msg.clone();
                        self.toast = Some((msg, Instant::now()));
                    } else {
                        self.auto_reconnect_target = None;
                        if let Some(udid) = udid_opt {
                            self.blocked_auto_udid = Some(udid);
                        }
                        let short = if is_transient_usb {
                            "Kabel USB perlu dicabut dan dicolok ulang.".to_string()
                        } else {
                            sanitize_toast_message(&err)
                        };
                        self.status_line = short.clone();
                        self.toast = Some((short, Instant::now()));
                    }
                }
                BackendEvent::DriverInstalling { device_name } => {
                    let t = self.settings.language.strings();
                    self.driver_installing = Some(device_name.clone());
                    self.status_line =
                        format!("{} {device_name}...", t.status_installing_driver_prefix);
                }
                BackendEvent::DriverInstallFinished { ok, message } => {
                    self.driver_installing = None;
                    let short = sanitize_toast_message(&message);
                    self.status_line = short.clone();
                    if ok {
                        self.blocked_auto_udid = None;
                    }
                    self.toast = Some((short, Instant::now()));
                }
                BackendEvent::Connected {
                    device_name,
                    transport,
                } => {
                    self.connected_name = Some(device_name.clone());
                    self.connected_transport = Some(transport);
                    self.connected_at = Some(Instant::now());
                    self.stream_ws_trimmed = false;
                    self.auto_reconnect_target = None;
                    self.connecting_udid = None;
                    self.driver_installing = None;
                    self.drawer = ActiveDrawer::None;
                    self.last_fitted_video_dims = None;
                    self.last_fitted_drawer_open = false;
                    self.pending_restore_home_size = false;
                    self.last_pointer_move = Instant::now();
                    if self.settings.auto_popup_on_usb
                        && matches!(
                            transport,
                            ConnectionTransport::Usb | ConnectionTransport::AndroidUsb
                        )
                    {
                        self.popup_requested = true;
                    }
                    let t = self.settings.language.strings();
                    self.status_line = format!("{} {device_name}...", t.status_preparing_prefix);
                }
                BackendEvent::Disconnected => {
                    let was_streaming_usb = self.connected_name.is_some()
                        && matches!(
                            self.connected_transport,
                            Some(ConnectionTransport::Usb | ConnectionTransport::AndroidUsb)
                        );
                    if self.auto_reconnect_target.is_none()
                        && was_streaming_usb
                        && self.blocked_auto_udid.is_none()
                        && self.auto_connect_usb
                        && self.auto_reconnect_attempts < 3
                        && let Some(udid) = self.active_udid.clone()
                    {
                        let dev_name = self
                            .connected_name
                            .clone()
                            .unwrap_or_else(|| "iPhone".to_string());
                        self.auto_reconnect_attempts =
                            self.auto_reconnect_attempts.saturating_add(1);
                        self.auto_reconnect_target = Some((
                            udid,
                            dev_name,
                            Instant::now() + Duration::from_millis(850),
                        ));
                    }

                    if self.recorder.is_some() {
                        self.stop_recording();
                    }
                    self.connected_name = None;
                    self.connected_transport = None;
                    self.connected_at = None;
                    self.stream_ws_trimmed = false;
                    self.connecting_udid = None;
                    self.active_udid = None;
                    self.texture = None;
                    self.last_uploaded_seq = 0;
                    self.ocr_result = None;
                    self.drawer = ActiveDrawer::None;
                    self.last_fitted_video_dims = None;
                    self.last_fitted_drawer_open = false;
                    self.resize_settle_at = None;
                    self.resize_origin_size = None;
                    self.last_resize_dir = None;
                    self.pending_restore_home_size = self.auto_reconnect_target.is_none();
                    self.apply_rotation(Rotation::Deg0);
                    if self.is_fullscreen {
                        self.is_fullscreen = false;
                    }
                    if self.pip_mode {
                        self.pip_mode = false;
                        self.pip_window_positioned = false;
                    }
                    let t = self.settings.language.strings();
                    if self.auto_reconnect_target.is_some() {
                        self.status_line = format!(
                            "{} ({}/3)...",
                            t.status_usb_auto_reconnecting, self.auto_reconnect_attempts
                        );
                    } else if self.blocked_auto_udid.is_none() {
                        self.status_line = t.status_disconnected.to_string();
                    }
                    window_fx::trim_working_set();
                }
            }
        }

        while let Ok(res) = self.ocr_rx.try_recv() {
            let t = self.settings.language.strings();
            self.ocr_busy = false;
            match res {
                Ok(ocr_res) => {
                    let count = ocr_res.lines.len();
                    self.ocr_result = Some(ocr_res);
                    self.ocr_show_overlay = true;
                    self.toast = Some((
                        format!("OCR: {count} {}", t.ocr_found_suffix),
                        Instant::now(),
                    ));
                }
                Err(e) => {
                    self.toast = Some((format!("{} {e}", t.ocr_failed_prefix), Instant::now()));
                }
            }
        }

        while let Ok(picked) = self.folder_pick_rx.try_recv() {
            let t = self.settings.language.strings();
            self.folder_pick_busy = false;
            if let Some(dir) = picked {
                self.settings.record_output_dir = dir.display().to_string();
                self.toast = Some((
                    format!("{} {}", t.toast_folder_set_prefix, dir.display()),
                    Instant::now(),
                ));
            }
        }

        while let Ok(res) = self.rec_done_rx.try_recv() {
            let t = self.settings.language.strings();
            self.rec_saving = false;
            match res {
                Ok((path, dur)) if !path.as_os_str().is_empty() && path.is_file() => {
                    let file_name = path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    let folder_name = path
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "Videos\\ScreenX".to_string());
                    self.toast = Some((
                        format!(
                            "{} ({:.0} {}): {} {} {}",
                            t.toast_rec_saved_prefix,
                            dur.as_secs_f32(),
                            t.toast_rec_saved_sec,
                            file_name,
                            t.toast_rec_saved_in,
                            folder_name
                        ),
                        Instant::now(),
                    ));
                }
                Ok(_) => {
                    self.toast = Some((t.toast_rec_save_missing.to_string(), Instant::now()));
                }
                Err(err) => {
                    self.toast = Some((
                        format!("{} {err}", t.toast_rec_save_failed_prefix),
                        Instant::now(),
                    ));
                }
            }
        }

        if let Some(auto_rot) = self.frames.take_pending_auto_rotation() {
            self.apply_rotation(auto_rot);
        }

        while let Ok(res) = self.replay_done_rx.try_recv() {
            let t = self.settings.language.strings();
            self.replay_saving = false;
            match res {
                Ok((path, dur)) if path.is_file() => {
                    let file_name = path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    self.toast = Some((
                        format!(
                            "{} ({:.0}{}): {file_name}",
                            t.toast_replay_saved_prefix,
                            dur.as_secs_f32(),
                            t.toast_rec_saved_sec
                        ),
                        Instant::now(),
                    ));
                }
                Ok(_) => {
                    self.toast = Some((t.toast_rec_save_missing.to_string(), Instant::now()));
                }
                Err(err) => {
                    self.toast = Some((
                        format!("{} {err}", t.toast_replay_failed_prefix),
                        Instant::now(),
                    ));
                }
            }
        }

        while let Ok(msg) = self.update_install_rx.try_recv() {
            let t = self.settings.language.strings();
            match msg {
                UpdateInstallMsg::Progress { downloaded, total } => {
                    if let UpdateInstallState::Downloading { version, .. } = &self.update_state {
                        let ver = version.clone();
                        self.update_state = UpdateInstallState::Downloading {
                            version: ver,
                            downloaded,
                            total,
                        };
                    }
                }
                UpdateInstallMsg::Verifying => {
                    if let Some(rel) = &self.available_update {
                        self.update_state = UpdateInstallState::Verifying {
                            version: rel.version.clone(),
                        };
                    }
                }
                UpdateInstallMsg::ReadyToInstall {
                    installer_path,
                    version,
                } => match launch_silent_installer(&installer_path) {
                    Ok(()) => {
                        self.update_state = UpdateInstallState::Installing {
                            version: version.clone(),
                        };
                        self.toast = Some((
                            format!("{} v{version}", t.update_restarting),
                            Instant::now(),
                        ));
                        self.pending_update_exit = true;
                    }
                    Err(err) => {
                        self.update_state = UpdateInstallState::Idle;
                        self.toast = Some((
                            format!("{} {err}", t.update_install_failed_prefix),
                            Instant::now(),
                        ));
                    }
                },
                UpdateInstallMsg::Failed(err) => {
                    self.update_state = UpdateInstallState::Idle;
                    self.toast = Some((
                        format!("{} {err}", t.update_install_failed_prefix),
                        Instant::now(),
                    ));
                }
            }
        }

        while let Ok(res) = self.update_rx.try_recv() {
            let t = self.settings.language.strings();
            self.update_checking = false;
            let manual = std::mem::take(&mut self.update_manual_check);
            match res {
                Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                    self.available_update = Some(info.clone());
                    if manual {
                        self.toast = Some((
                            format!("{} v{}", t.update_available_prefix, info.version),
                            Instant::now(),
                        ));
                    }
                }
                Ok(UpdateCheckOutcome::UpToDate { .. }) => {
                    self.available_update = None;
                    if manual {
                        self.toast = Some((t.toast_update_latest.to_string(), Instant::now()));
                    }
                }
                Err(err) => {
                    if manual {
                        self.toast = Some((
                            format!("{} {err}", t.toast_update_failed_prefix),
                            Instant::now(),
                        ));
                    }
                }
            }
        }
    }

    fn trigger_ocr(&mut self) {
        if self.ocr_busy {
            return;
        }
        let Some(frame) = self.frames.latest() else {
            let t = self.settings.language.strings();
            self.toast = Some((t.ocr_connect_first.to_string(), Instant::now()));
            return;
        };
        self.ocr_busy = true;
        self.drawer = ActiveDrawer::Ocr;
        let tx = self.ocr_tx.clone();
        std::thread::Builder::new()
            .name("winrt-ocr".into())
            .spawn(move || {
                let res = ocr::recognize_frame(&frame).map_err(|e| e.to_string());
                let _ = tx.send(res);
            })
            .ok();
    }

    fn upload_latest_frame(&mut self, ctx: &egui::Context) -> Option<(Vec2, Arc<VideoFrame>)> {
        const LOW_LATENCY_TEX_OPTS: TextureOptions = TextureOptions {
            magnification: egui::TextureFilter::Linear,
            minification: egui::TextureFilter::Linear,
            wrap_mode: egui::TextureWrapMode::ClampToEdge,
            mipmap_mode: None,
        };

        let frame = self.frames.latest()?;
        if frame.seq != self.last_uploaded_seq || self.texture.is_none() {
            let img_data = egui::ImageData::Color(Arc::clone(&frame.image));
            if let Some(tex) = self.texture.as_mut() {
                tex.set(img_data, LOW_LATENCY_TEX_OPTS);
            } else {
                self.texture = Some(ctx.load_texture(
                    "ios-mirror-frame",
                    img_data,
                    LOW_LATENCY_TEX_OPTS,
                ));
            }
            self.last_uploaded_seq = frame.seq;
        }
        let raw_size = self
            .texture
            .as_ref()
            .map(|t| t.resolution_vec2())
            .unwrap_or(Vec2::new(frame.width as f32, frame.height as f32));
        let display_size = match self.settings.rotation {
            Rotation::Deg0 | Rotation::Deg180 => raw_size,
            Rotation::Deg90 | Rotation::Deg270 => Vec2::new(raw_size.y, raw_size.x),
        };
        Some((display_size, frame))
    }

    fn handle_shortcuts_and_pointer(&mut self, ctx: &egui::Context) {
        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos())
            && pos.distance(self.last_pointer_pos) > 2.0 {
                self.last_pointer_pos = pos;
                self.last_pointer_move = Instant::now();
            }

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F11)) {
            self.toggle_fullscreen(ctx);
        }
        if self.drawer != ActiveDrawer::None
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.drawer = ActiveDrawer::None;
            return;
        }
        if self.is_fullscreen
            && self.drawer == ActiveDrawer::None
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.toggle_fullscreen(ctx);
            return;
        }
        if self.pip_mode
            && self.drawer == ActiveDrawer::None
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.toggle_pip_mode(ctx);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::R))
            && (self.connected_name.is_some() || self.recorder.is_some()) {
                self.toggle_recording();
            }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::P))
            && (self.connected_name.is_some() || self.pip_mode) {
                self.toggle_pip_mode(ctx);
            }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::S))
            && self.connected_name.is_some() {
                self.trigger_save_replay();
            }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::V)) {
            self.toggle_vcam();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::O)) {
            self.trigger_ocr();
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::F)) {
            let next = !self.settings.usb_fast_charge;
            self.set_usb_fast_charge(next);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Comma)) {
            self.drawer = if self.drawer == ActiveDrawer::Display {
                ActiveDrawer::None
            } else {
                ActiveDrawer::Display
            };
        }
    }

    /// Invisible 6px frameless window resize grips (records resize direction for aspect snapping).
    fn draw_frameless_resize_grips(&mut self, ui: &mut Ui, ctx: &egui::Context, r: Rect) {
        if self.is_maximized || self.is_fullscreen {
            return;
        }
        let g = 6.0;
        let zones = [
            (
                Rect::from_min_max(r.left_top(), r.left_top() + Vec2::splat(g * 2.0)),
                ResizeDirection::NorthWest,
                egui::CursorIcon::ResizeNwSe,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.right() - g * 2.0, r.top()),
                    Pos2::new(r.right(), r.top() + g * 2.0),
                ),
                ResizeDirection::NorthEast,
                egui::CursorIcon::ResizeNeSw,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left(), r.bottom() - g * 2.0),
                    Pos2::new(r.left() + g * 2.0, r.bottom()),
                ),
                ResizeDirection::SouthWest,
                egui::CursorIcon::ResizeNeSw,
            ),
            (
                Rect::from_min_max(r.right_bottom() - Vec2::splat(g * 2.0), r.right_bottom()),
                ResizeDirection::SouthEast,
                egui::CursorIcon::ResizeNwSe,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left() + g * 2.0, r.top()),
                    Pos2::new(r.right() - g * 2.0, r.top() + g),
                ),
                ResizeDirection::North,
                egui::CursorIcon::ResizeVertical,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left() + g * 2.0, r.bottom() - g),
                    Pos2::new(r.right() - g * 2.0, r.bottom()),
                ),
                ResizeDirection::South,
                egui::CursorIcon::ResizeVertical,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.left(), r.top() + g * 2.0),
                    Pos2::new(r.left() + g, r.bottom() - g * 2.0),
                ),
                ResizeDirection::West,
                egui::CursorIcon::ResizeHorizontal,
            ),
            (
                Rect::from_min_max(
                    Pos2::new(r.right() - g, r.top() + g * 2.0),
                    Pos2::new(r.right(), r.bottom() - g * 2.0),
                ),
                ResizeDirection::East,
                egui::CursorIcon::ResizeHorizontal,
            ),
        ];

        for (idx, (zr, dir, cur)) in zones.into_iter().enumerate() {
            let resp = ui
                .interact(zr, ui.scope_id().with(("win_resize", idx)), Sense::drag())
                .on_hover_cursor(cur);
            if resp.drag_started_by(egui::PointerButton::Primary) {
                self.last_resize_dir = Some(dir);
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
    }

    /// Window Controls (Close, Maximize, Minimize — crisp vector glyphs on 4px grid, right-to-left).
    fn draw_window_buttons(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &MacPalette) {
        let t = self.settings.language.strings();
        let btns = [(2, t.win_close), (1, t.win_maximize), (0, t.win_minimize)];
        for (act, tip) in btns {
            let is_close = act == 2;
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(28.0, 28.0), Sense::click());
            let resp = resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);

            let icon_col = if resp.hovered() && is_close {
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::same(tokens::radius::SM),
                    palette.danger_bg,
                );
                Color32::WHITE
            } else if resp.hovered() {
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::same(tokens::radius::SM),
                    palette.control_hover,
                );
                palette.text_primary
            } else {
                palette.text_secondary
            };

            let c = rect.center();
            let stroke = Stroke::new(1.4, icon_col);
            match act {
                0 => {
                    ui.painter().line_segment(
                        [Pos2::new(c.x - 4.5, c.y), Pos2::new(c.x + 4.5, c.y)],
                        stroke,
                    );
                }
                1 => {
                    ui.painter().rect_stroke(
                        Rect::from_center_size(c, Vec2::splat(8.5)),
                        CornerRadius::same(2),
                        stroke,
                        egui::StrokeKind::Inside,
                    );
                }
                2 => {
                    let r = 4.0;
                    ui.painter().line_segment(
                        [Pos2::new(c.x - r, c.y - r), Pos2::new(c.x + r, c.y + r)],
                        stroke,
                    );
                    ui.painter().line_segment(
                        [Pos2::new(c.x + r, c.y - r), Pos2::new(c.x - r, c.y + r)],
                        stroke,
                    );
                }
                _ => {}
            }

            if resp.clicked() {
                match act {
                    0 => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                    1 => {
                        if self.is_fullscreen {
                            self.toggle_fullscreen(ctx);
                        } else {
                            self.is_maximized = !self.is_maximized;
                            self.effects_dirty = true;
                            ctx.send_viewport_cmd(ViewportCommand::Maximized(self.is_maximized));
                        }
                    }
                    2 => {
                        if self.recorder.is_some() {
                            self.stop_recording();
                        }
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                    _ => {}
                }
            }
        }
    }

    /// 40px full-width Home titlebar with flat solid mark and quiet chrome.
    fn draw_home_top_bar(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &MacPalette) {
        let top_rect = ui.max_rect();

        let drag_zone = Rect::from_min_max(
            top_rect.left_top(),
            Pos2::new(
                (top_rect.right() - 220.0).max(top_rect.left() + 80.0),
                top_rect.bottom(),
            ),
        );
        let drag_resp = ui.interact(
            drag_zone,
            ui.scope_id().with("standby-drag"),
            Sense::click_and_drag(),
        );
        if drag_resp.drag_started_by(egui::PointerButton::Primary) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if drag_resp.double_clicked() {
            self.is_maximized = !self.is_maximized;
            self.effects_dirty = true;
            ctx.send_viewport_cmd(ViewportCommand::Maximized(self.is_maximized));
        }

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(top_rect.shrink2(Vec2::new(16.0, 6.0)))
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                // Flat solid brand mark in ScreenX Azure Blue (no multi-hue gradient)
                let (badge_r, _) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::hover());
                ui.painter().rect_filled(
                    badge_r,
                    CornerRadius::same(tokens::radius::SM),
                    palette.accent,
                );
                ui.painter().text(
                    badge_r.center(),
                    egui::Align2::CENTER_CENTER,
                    "SX",
                    FontId::new(11.0, semibold_family()),
                    Color32::WHITE,
                );
                ui.add_space(tokens::space::SM);
                ui.label(semibold("ScreenX", tokens::text::SECTION, palette.text_primary));
                ui.add_space(tokens::space::SM);
                ui.label(mono(
                    concat!("v", env!("CARGO_PKG_VERSION")),
                    tokens::text::MICRO,
                    palette.text_muted,
                ));

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = tokens::space::XS;
                    self.draw_window_buttons(ui, ctx, palette);

                    let (sep_r, _) = ui.allocate_exact_size(Vec2::new(8.0, 16.0), Sense::hover());
                    ui.painter().line_segment(
                        [
                            Pos2::new(sep_r.center().x, sep_r.top()),
                            Pos2::new(sep_r.center().x, sep_r.bottom()),
                        ],
                        Stroke::new(1.0, palette.border),
                    );

                    let t = self.settings.language.strings();
                    if chat_toggle_btn(
                        ui,
                        self.live_ui.chat_panel_open,
                        self.chat_listener.is_some(),
                        palette,
                    )
                    .on_hover_text(t.lc_toggle_tip)
                    .clicked()
                    {
                        self.live_ui.chat_panel_open = !self.live_ui.chat_panel_open;
                    }

                    if icon_tile_button(
                        ui,
                        UiIcon::Sliders,
                        self.drawer == ActiveDrawer::Display,
                        true,
                        palette,
                        28.0,
                    )
                    .on_hover_text(t.settings_tip)
                    .clicked()
                    {
                        self.drawer = if self.drawer == ActiveDrawer::Display {
                            ActiveDrawer::None
                        } else {
                            ActiveDrawer::Display
                        };
                    }

                    let theme_icon = if self.settings.dark_mode {
                        UiIcon::Sun
                    } else {
                        UiIcon::Moon
                    };
                    if icon_tile_button(ui, theme_icon, false, true, palette, 28.0)
                        .on_hover_text(if self.settings.dark_mode {
                            t.theme_light_tip
                        } else {
                            t.theme_dark_tip
                        })
                        .clicked()
                    {
                        self.settings.dark_mode = !self.settings.dark_mode;
                        self.effects_dirty = true;
                    }
                });
            },
        );
    }

    /// Standby Home Screen body (strict 4px grid, centered optically, respects docked panels).
    fn draw_simple_connect_body(&mut self, ui: &mut Ui, palette: &MacPalette) {
        let t = self.settings.language.strings();
        let body_rect = ui.available_rect_before_wrap();
        let card_w = 400.0_f32.min((body_rect.width() - 32.0).max(240.0));
        let card_h = 304.0_f32.min((body_rect.height() - 32.0).max(224.0));
        let center_rect = Rect::from_center_size(
            Pos2::new(body_rect.center().x, body_rect.center().y - 8.0),
            Vec2::new(card_w, card_h),
        );

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(center_rect)
                .layout(Layout::top_down(Align::Center)),
            |ui| {
                section_card_padded(ui, palette, 20.0, None, |ui| {
                    ui.spacing_mut().item_spacing.y = tokens::space::MD;

                    if let Some(drv_name) = self.driver_installing.clone() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(tokens::space::MD);
                            ui.spinner();
                            ui.add_space(tokens::space::MD);
                            ui.label(semibold(
                                t.installing_usb_driver,
                                tokens::text::SECTION,
                                palette.text_primary,
                            ));
                            ui.label(
                                RichText::new(drv_name)
                                    .size(tokens::text::CAPTION)
                                    .color(palette.text_secondary),
                            );
                            ui.add_space(tokens::space::SM);
                        });
                    } else if self.connecting_udid.is_some() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(tokens::space::MD);
                            ui.spinner();
                            ui.add_space(tokens::space::MD);
                            ui.label(semibold(
                                &self.status_line,
                                tokens::text::SECTION,
                                palette.text_primary,
                            ));
                            ui.add_space(tokens::space::MD);
                            if ui
                                .add_sized(
                                    Vec2::new(84.0, 28.0),
                                    egui::Button::new(semibold(
                                        t.cancel,
                                        tokens::text::CAPTION,
                                        palette.danger,
                                    ))
                                    .fill(palette.danger_soft)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .corner_radius(CornerRadius::same(tokens::radius::MD)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.disconnect_session();
                            }
                            ui.add_space(tokens::space::XS);
                        });
                    } else if self.devices.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.add_space(tokens::space::XS);
                            let (ic_r, _) =
                                ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                            ui.painter().circle_filled(
                                ic_r.center(),
                                22.0,
                                palette.control_bg,
                            );
                            ui.painter().circle_stroke(
                                ic_r.center(),
                                22.0,
                                Stroke::new(1.0, palette.border_strong),
                            );
                            paint_icon(
                                ui.painter(),
                                ic_r.shrink(12.0),
                                UiIcon::Usb,
                                palette.text_primary,
                            );
                            ui.add_space(tokens::space::SM);
                            ui.label(semibold(
                                t.connect_title,
                                tokens::text::TITLE,
                                palette.text_primary,
                            ));
                            ui.label(
                                RichText::new(t.connect_subtitle)
                                    .size(tokens::text::BODY)
                                    .color(palette.text_secondary),
                            );
                            ui.add_space(2.0);
                            ui.label(mono(
                                "iOS · iPadOS · Android   USB 60 fps",
                                tokens::text::MICRO,
                                palette.text_muted,
                            ));
                            ui.add_space(tokens::space::XS);
                        });
                    } else {
                        let devs = self.devices.clone();
                        for (idx, dev) in devs.into_iter().enumerate() {
                            if idx > 0 {
                                ui.add_space(tokens::space::SM);
                            }
                            Frame::new()
                                .fill(palette.subcard_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(CornerRadius::same(tokens::radius::MD))
                                .inner_margin(Margin::symmetric(12, 12))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (ic_r, _) = ui
                                            .allocate_exact_size(Vec2::splat(32.0), Sense::hover());
                                        ui.painter().rect_filled(
                                            ic_r,
                                            CornerRadius::same(tokens::radius::SM),
                                            palette.control_bg,
                                        );
                                        ui.painter().rect_stroke(
                                            ic_r,
                                            CornerRadius::same(tokens::radius::SM),
                                            Stroke::new(1.0, palette.border),
                                            egui::StrokeKind::Inside,
                                        );
                                        paint_icon(
                                            ui.painter(),
                                            ic_r.shrink(8.0),
                                            UiIcon::PhoneStage,
                                            palette.text_primary,
                                        );
                                        ui.add_space(tokens::space::SM);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.label(semibold(
                                                &dev.name,
                                                tokens::text::BODY,
                                                palette.text_primary,
                                            ));
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = tokens::space::XS;
                                                let dot_c = if dev.needs_driver_install {
                                                    palette.warning
                                                } else {
                                                    palette.success
                                                };
                                                paint_tally_dot(ui, dot_c);
                                                ui.label(mono(
                                                    if dev.needs_driver_install {
                                                        t.needs_usb_driver
                                                    } else {
                                                        t.usb_ready
                                                    },
                                                    tokens::text::MICRO,
                                                    palette.text_muted,
                                                ));
                                            });
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if dev.needs_driver_install {
                                                    if let Some(pid) = dev.usb_pid
                                                        && ui
                                                            .add_sized(
                                                                Vec2::new(96.0, 28.0),
                                                                egui::Button::new(semibold(
                                                                    t.install_driver,
                                                                    tokens::text::CAPTION,
                                                                    Color32::WHITE,
                                                                ))
                                                                .fill(palette.warning_bg)
                                                                .stroke(Stroke::NONE)
                                                                .corner_radius(CornerRadius::same(
                                                                    tokens::radius::MD,
                                                                )),
                                                            )
                                                            .on_hover_cursor(
                                                                egui::CursorIcon::PointingHand,
                                                            )
                                                            .clicked()
                                                    {
                                                        let cmd = if dev.transport
                                                            == ConnectionTransport::AndroidUsb
                                                        {
                                                            BackendCommand::InstallAndroidDriver {
                                                                vid: dev.usb_vid.unwrap_or(
                                                                    crate::usb_aoa::GOOGLE_VID,
                                                                ),
                                                                pid,
                                                                device_name: dev.name.clone(),
                                                            }
                                                        } else {
                                                            let comp_name = format!(
                                                                "{} (Composite Parent)",
                                                                dev.name
                                                            );
                                                            BackendCommand::InstallUsbDriver {
                                                                pid,
                                                                device_name: comp_name,
                                                            }
                                                        };
                                                        let _ = self.backend.cmd_tx.send(cmd);
                                                    }
                                                } else {
                                                    if icon_tile_button(
                                                        ui,
                                                        UiIcon::NewWindow,
                                                        false,
                                                        true,
                                                        palette,
                                                        28.0,
                                                    )
                                                    .on_hover_text(t.open_new_window_tip)
                                                    .clicked()
                                                    {
                                                        self.launch_device_window(&dev.id);
                                                    }
                                                    ui.add_space(tokens::space::XS);
                                                    if primary_button(
                                                        ui,
                                                        t.connect_btn,
                                                        palette,
                                                        Vec2::new(84.0, 28.0),
                                                    )
                                                    .clicked()
                                                    {
                                                        self.blocked_auto_udid = None;
                                                        self.connect_usb_device(dev.id, &dev.name);
                                                    }
                                                }
                                            },
                                        );
                                    });
                                });
                        }
                    }

                    // Hairline footer: Auto-connect + Language on row 1, USB Fast Charge + keycap on row 2
                    let mut home_fc_toggled: Option<bool> = None;
                    ui.separator();
                    ui.spacing_mut().item_spacing.y = tokens::space::SM;
                    ui.horizontal(|ui| {
                        ui.set_min_height(28.0);
                        if ui
                            .checkbox(
                                &mut self.auto_connect_usb,
                                RichText::new(t.auto_connect)
                                    .size(tokens::text::CAPTION)
                                    .color(palette.text_secondary),
                            )
                            .changed()
                            && self.auto_connect_usb
                        {
                            self.blocked_auto_udid = None;
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            egui::ComboBox::from_id_salt("home-language-select")
                                .width(124.0)
                                .selected_text(self.settings.language.native_name())
                                .show_ui(ui, |ui| {
                                    for option in crate::i18n::AppLanguage::ALL {
                                        ui.selectable_value(
                                            &mut self.settings.language,
                                            option,
                                            option.native_name(),
                                        );
                                    }
                                });
                        });
                    });
                    ui.horizontal(|ui| {
                        ui.set_min_height(24.0);
                        let fc_resp = ui
                            .checkbox(
                                &mut self.settings.usb_fast_charge,
                                RichText::new(t.usb_fast_charge)
                                    .size(tokens::text::CAPTION)
                                    .color(palette.text_secondary),
                            )
                            .on_hover_text(t.usb_fast_charge_tip);
                        if fc_resp.changed() {
                            home_fc_toggled = Some(self.settings.usb_fast_charge);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            Frame::new()
                                .fill(palette.subcard_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(CornerRadius::same(tokens::radius::XS))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(mono(
                                        "Ctrl+Shift+F",
                                        tokens::text::MICRO,
                                        palette.text_muted,
                                    ));
                                });
                        });
                    });
                    if let Some(enabled) = home_fc_toggled {
                        self.set_usb_fast_charge(enabled);
                    }
                });

                // Quiet neutral update strip when a newer GitHub release is available
                if let Some(rel) = self.available_update.clone() {
                    ui.add_space(tokens::space::MD);
                    Frame::new()
                        .fill(palette.card_bg)
                        .stroke(Stroke::new(1.0, palette.border_strong))
                        .corner_radius(CornerRadius::same(tokens::radius::MD))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| match &self.update_state {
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
                                        "{} v{} · {:.0}% ({:.1}/{:.1} MB)",
                                        t.update_downloading_prefix,
                                        version,
                                        frac * 100.0,
                                        *downloaded as f64 / 1_048_576.0,
                                        *total as f64 / 1_048_576.0
                                    )
                                } else {
                                    format!(
                                        "{} v{} · {:.1} MB",
                                        t.update_downloading_prefix,
                                        version,
                                        *downloaded as f64 / 1_048_576.0
                                    )
                                };
                                ui.set_min_width(264.0);
                                ui.label(mono(label, tokens::text::MICRO, palette.text_primary));
                                ui.add_space(tokens::space::XS);
                                ui.add(
                                    egui::ProgressBar::new(frac)
                                        .desired_height(4.0)
                                        .fill(palette.accent),
                                );
                            }
                            UpdateInstallState::Verifying { version } => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(mono(
                                        format!("{} v{}", t.update_verifying, version),
                                        tokens::text::CAPTION,
                                        palette.text_primary,
                                    ));
                                });
                            }
                            UpdateInstallState::Installing { version } => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(mono(
                                        format!("{} v{}", t.update_restarting, version),
                                        tokens::text::CAPTION,
                                        palette.text_primary,
                                    ));
                                });
                            }
                            UpdateInstallState::Idle => {
                                ui.horizontal(|ui| {
                                    paint_tally_dot(ui, palette.accent);
                                    ui.label(semibold(
                                        format!("{} v{}", t.update_available_prefix, rel.version),
                                        tokens::text::CAPTION,
                                        palette.text_primary,
                                    ));
                                    ui.add_space(tokens::space::SM);
                                    if primary_button(
                                        ui,
                                        t.download_update_btn,
                                        palette,
                                        Vec2::new(72.0, 24.0),
                                    )
                                    .clicked()
                                    {
                                        self.start_in_app_update(rel);
                                    }
                                });
                            }
                        });
                }
            },
        );
    }

    /// 36px full-width Graphite studio streaming top bar (controls always anchored top-right).
    fn draw_streaming_top_bar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let bar_pal = MacPalette::dark_studio();
        let bar_rect = ui.max_rect();
        ui.painter()
            .rect_filled(bar_rect, CornerRadius::ZERO, bar_pal.topbar_bg);
        ui.painter().line_segment(
            [
                Pos2::new(bar_rect.left(), bar_rect.bottom()),
                Pos2::new(bar_rect.right(), bar_rect.bottom()),
            ],
            Stroke::new(1.0, bar_pal.border),
        );

        let mut right_controls_reserve = if self.recorder.is_some() { 348.0 } else { 316.0 };
        if self.settings.replay_enabled {
            right_controls_reserve += 32.0;
        }
        let drag_zone = Rect::from_min_max(
            bar_rect.left_top(),
            Pos2::new(
                (bar_rect.right() - right_controls_reserve).max(bar_rect.left() + 24.0),
                bar_rect.bottom(),
            ),
        );
        let drag_resp = ui.interact(
            drag_zone,
            ui.scope_id().with("focus-top-drag"),
            Sense::click_and_drag(),
        );
        if drag_resp.drag_started_by(egui::PointerButton::Primary) && !self.is_fullscreen {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        if drag_resp.double_clicked() {
            self.toggle_fullscreen(ctx);
        }

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(bar_rect.shrink2(Vec2::new(12.0, 4.0)))
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                // Top-left stream telemetry stays hidden by default (`show_stream_info == false`)
                if self.settings.show_stream_info {
                    let max_info_w = (bar_rect.width() - right_controls_reserve - 20.0).max(0.0);
                    if max_info_w > 48.0 {
                        let tally_col = if self.recorder.is_some()
                            || matches!(self.live_ui.status, StreamStatus::Live)
                        {
                            bar_pal.danger
                        } else {
                            bar_pal.success
                        };
                        paint_tally_dot(ui, tally_col);
                        ui.add_space(tokens::space::XS);

                        let stats = self.frames.stats();
                        let dev_title = self.connected_name.as_deref().unwrap_or("Device");
                        let (disp_w, disp_h) = match self.settings.rotation {
                            Rotation::Deg0 | Rotation::Deg180 => (stats.width, stats.height),
                            Rotation::Deg90 | Rotation::Deg270 => (stats.height, stats.width),
                        };
                        let eng_lbl = self.settings.render_engine.short_label();
                        let vs_lbl = self.settings.vsync_mode.short_label();
                        let info_str = if stats.fps > 0.5 && disp_w > 0 && disp_h > 0 {
                            if max_info_w < 210.0 {
                                format!("{disp_w}×{disp_h} · {:.0} fps", stats.fps)
                            } else if stats.bitrate_mbps > 0.1 {
                                format!(
                                    "{dev_title} · {disp_w}×{disp_h} · {:.0} fps · {:.1} Mbps · {eng_lbl} {vs_lbl}",
                                    stats.fps, stats.bitrate_mbps
                                )
                            } else {
                                format!(
                                    "{dev_title} · {disp_w}×{disp_h} · {:.0} fps · {eng_lbl} {vs_lbl}",
                                    stats.fps
                                )
                            }
                        } else {
                            format!("{dev_title} · {eng_lbl} {vs_lbl}")
                        };
                        ui.add_sized(
                            Vec2::new((max_info_w - 16.0).max(20.0), 20.0),
                            egui::Label::new(mono(
                                info_str,
                                tokens::text::MICRO,
                                bar_pal.text_secondary,
                            ))
                            .truncate(),
                        );
                    }
                }

                // Quiet right-aligned studio control strip
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = tokens::space::XS;
                    self.draw_window_buttons(ui, ctx, &bar_pal);

                    let (sep_r, _) =
                        ui.allocate_exact_size(Vec2::new(8.0, 16.0), Sense::hover());
                    ui.painter().line_segment(
                        [
                            Pos2::new(sep_r.center().x, sep_r.top()),
                            Pos2::new(sep_r.center().x, sep_r.bottom()),
                        ],
                        Stroke::new(1.0, bar_pal.border),
                    );

                    let t = self.settings.language.strings();

                    // Disconnect (quiet neutral at rest, danger tint only on hover)
                    if bar_icon_btn(ui, UiIcon::Disconnect, false, bar_pal.danger_bg, &bar_pal)
                        .on_hover_text(t.disconnect_tip)
                        .clicked()
                    {
                        self.disconnect_session();
                    }

                    // 1-Click Clean Reconnect USB
                    if bar_icon_btn(ui, UiIcon::Reconnect, false, bar_pal.accent, &bar_pal)
                        .on_hover_text(t.reconnect_usb_tip)
                        .clicked()
                    {
                        self.reconnect_active_device();
                    }

                    // Quiet Live Chat panel toggle with studio tally dot
                    if chat_toggle_btn(
                        ui,
                        self.live_ui.chat_panel_open,
                        self.chat_listener.is_some(),
                        &bar_pal,
                    )
                    .on_hover_text(t.lc_toggle_tip)
                    .clicked()
                    {
                        self.live_ui.chat_panel_open = !self.live_ui.chat_panel_open;
                    }

                    // Settings (subtle green tally dot if VCam is running)
                    let settings_resp = bar_icon_btn(
                        ui,
                        UiIcon::Sliders,
                        self.drawer == ActiveDrawer::Display,
                        bar_pal.accent,
                        &bar_pal,
                    )
                    .on_hover_text(t.settings_tip);
                    if self.vcam.is_some() {
                        ui.painter().circle_filled(
                            Pos2::new(
                                settings_resp.rect.right() - 4.0,
                                settings_resp.rect.top() + 4.0,
                            ),
                            3.0,
                            bar_pal.success,
                        );
                    }
                    if settings_resp.clicked() {
                        self.drawer = if self.drawer == ActiveDrawer::Display {
                            ActiveDrawer::None
                        } else {
                            ActiveDrawer::Display
                        };
                    }

                    // Fullscreen
                    if bar_icon_btn(
                        ui,
                        UiIcon::Fullscreen,
                        self.is_fullscreen,
                        bar_pal.accent,
                        &bar_pal,
                    )
                    .on_hover_text(t.fullscreen_tip)
                    .clicked()
                    {
                        self.toggle_fullscreen(ctx);
                    }

                    // Borderless PiP (Ctrl+Shift+P)
                    if bar_icon_btn(ui, UiIcon::Pip, self.pip_mode, bar_pal.accent, &bar_pal)
                        .on_hover_text(t.pip_tip)
                        .clicked()
                    {
                        self.toggle_pip_mode(ctx);
                    }

                    // Rotate
                    if bar_icon_btn(
                        ui,
                        UiIcon::Rotate,
                        self.settings.rotation != Rotation::Deg0,
                        bar_pal.accent,
                        &bar_pal,
                    )
                    .on_hover_text(format!(
                        "{} ({}°)",
                        t.rotate_tip_prefix,
                        self.settings.rotation.degrees()
                    ))
                    .clicked()
                    {
                        self.cycle_rotation();
                    }

                    // Audio Mute
                    let aud_icon = if self.settings.audio_muted {
                        UiIcon::AudioMute
                    } else {
                        UiIcon::AudioOn
                    };
                    if bar_icon_btn(
                        ui,
                        aud_icon,
                        self.settings.audio_muted,
                        bar_pal.warning_bg,
                        &bar_pal,
                    )
                    .on_hover_text(t.mute_toggle_tip)
                    .clicked()
                    {
                        self.settings.audio_muted = !self.settings.audio_muted;
                    }

                    // Record (quiet neutral icon at rest; crisp red mono tally timer while recording)
                    if let Some(ref r) = self.recorder {
                        let s = r.elapsed().as_secs();
                        let rec_label = format!("REC {:02}:{:02}", s / 60, s % 60);
                        if ui
                            .add_sized(
                                Vec2::new(72.0, 24.0),
                                egui::Button::new(mono(
                                    rec_label,
                                    tokens::text::MICRO,
                                    Color32::WHITE,
                                ))
                                .fill(bar_pal.danger_bg)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(tokens::radius::SM)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(t.stop_record_tip)
                            .clicked()
                        {
                            self.toggle_recording();
                        }
                    } else if bar_icon_btn(
                        ui,
                        UiIcon::Record,
                        false,
                        bar_pal.danger_bg,
                        &bar_pal,
                    )
                    .on_hover_text(t.start_record_tip)
                    .clicked()
                    {
                        self.toggle_recording();
                    }

                    // Instant Replay Save Clip icon (shown when Replay Buffer is armed)
                    if self.settings.replay_enabled
                        && bar_icon_btn(
                            ui,
                            UiIcon::Replay,
                            self.replay_saving,
                            bar_pal.accent,
                            &bar_pal,
                        )
                        .on_hover_text(t.replay_save_tip)
                        .clicked()
                    {
                        self.trigger_save_replay();
                    }
                });
            },
        );
    }

    /// Hover-only 28px bar shown at top edge in Borderless PiP mode.
    fn draw_pip_hover_bar(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let bar_pal = MacPalette::dark_studio();
        let bar_rect = ui.max_rect();
        ui.painter().rect_filled(
            bar_rect,
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(10, 16, 28, 236),
        );
        let drag_resp = ui.interact(
            Rect::from_min_max(
                bar_rect.left_top(),
                Pos2::new(
                    (bar_rect.right() - 116.0).max(bar_rect.left() + 16.0),
                    bar_rect.bottom(),
                ),
            ),
            ui.scope_id().with("pip-hover-drag"),
            Sense::drag(),
        );
        if drag_resp.drag_started_by(egui::PointerButton::Primary) {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(bar_rect.shrink2(Vec2::new(8.0, 2.0)))
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                let t = self.settings.language.strings();
                ui.spacing_mut().item_spacing.x = tokens::space::XS;
                if bar_icon_btn(ui, UiIcon::Disconnect, false, bar_pal.danger_bg, &bar_pal)
                    .on_hover_text(t.disconnect_tip)
                    .clicked()
                {
                    self.disconnect_session();
                }
                if primary_button(ui, t.exit_pip, &bar_pal, Vec2::new(68.0, 24.0)).clicked() {
                    self.toggle_pip_mode(ctx);
                }
            },
        );
    }

    /// Edge-to-Edge Zero-Black-Bars Native Video Stage body (drawn strictly below top bar & left of drawer).
    fn draw_full_phone_focus_stage(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &MacPalette,
        max_stage_right: f32,
    ) {
        let raw_rect = ui.available_rect_before_wrap();
        let full_rect = Rect::from_min_max(
            raw_rect.min,
            Pos2::new(
                raw_rect.max.x.min(max_stage_right).max(raw_rect.min.x + 2.0),
                raw_rect.max.y.max(raw_rect.min.y + 2.0),
            ),
        );

        let has_frame = self.frames.has_any_frame();
        let ocr_overlay_active = self.drawer == ActiveDrawer::Ocr
            && self.ocr_show_overlay
            && self.ocr_result.is_some();
        let use_native_stage = has_frame && !ocr_overlay_active && self.video_stage.is_some();

        let stage_pal = MacPalette::dark_studio();
        if !use_native_stage {
            ui.painter()
                .rect_filled(full_rect, CornerRadius::ZERO, stage_pal.stage_bg);
        }

        if self.recorder.is_some() || self.rec_saving {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let toast_h = if self.toast.is_some() { 28.0 } else { 0.0 };

        // Brief non-overlapping notification strip at top of video stage when toast is active
        if toast_h > 0.0
            && let Some((msg, _)) = self.toast.clone()
        {
            let strip_rect = Rect::from_min_size(
                full_rect.left_top(),
                Vec2::new(full_rect.width(), toast_h),
            );
            ui.painter()
                .rect_filled(strip_rect, CornerRadius::ZERO, stage_pal.card_bg);
            ui.painter().line_segment(
                [
                    Pos2::new(strip_rect.left(), strip_rect.bottom()),
                    Pos2::new(strip_rect.right(), strip_rect.bottom()),
                ],
                Stroke::new(1.0, stage_pal.border),
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(strip_rect.shrink2(Vec2::new(12.0, 2.0)))
                    .layout(Layout::left_to_right(Align::Center)),
                |ui| {
                    let clean = sanitize_toast_message(&msg);
                    ui.add(
                        egui::Label::new(
                            RichText::new(clean)
                                .size(tokens::text::CAPTION)
                                .color(stage_pal.text_primary),
                        )
                        .truncate(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(semibold(
                                    "×",
                                    tokens::text::SECTION,
                                    stage_pal.text_muted,
                                ))
                                .frame(false),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.toast = None;
                        }
                    });
                },
            );
        }

        // Flush edge-to-edge video stage (0px inset -> ZERO black margins; child HWND already
        // passes 6px edge hits via HTTRANSPARENT for seamless frameless resizing!)
        let stage_rect = Rect::from_min_max(
            Pos2::new(full_rect.left(), full_rect.top() + toast_h),
            Pos2::new(
                full_rect.right().max(full_rect.left() + 2.0),
                full_rect.bottom().max(full_rect.top() + toast_h + 2.0),
            ),
        );

        let ppp = ctx.pixels_per_point();
        let px_x = (stage_rect.min.x * ppp).round() as i32;
        let px_y = (stage_rect.min.y * ppp).round() as i32;
        let px_w = ((stage_rect.max.x * ppp).round() as i32 - px_x).max(1);
        let px_h = ((stage_rect.max.y * ppp).round() as i32 - px_y).max(1);

        self.pending_stage_cfg = StageConfig {
            visible: use_native_stage,
            x: px_x,
            y: px_y,
            w: px_w,
            h: px_h,
            parent_maximized_or_fullscreen: self.is_maximized || self.is_fullscreen,
            pip_mode: self.pip_mode,
            engine: self.settings.render_engine,
            color_space: self.settings.color_space,
            vsync_mode: self.settings.vsync_mode,
            anti_aliasing: self.settings.anti_aliasing,
            rotation: self.settings.rotation,
            filter_sharpness_x100: (self.settings.filter_sharpness * 100.0).round() as i16,
            filter_brightness_x100: (self.settings.filter_brightness * 100.0).round() as i16,
            filter_vibrance_x100: (self.settings.filter_vibrance * 100.0).round() as i16,
        };

        if use_native_stage {
            // Release temporary ~12 MB RGBA OCR texture and ~12-24 MB CPU ColorImage cache
            // immediately when native D3D11 stage resumes.
            if self.texture.is_some() {
                self.texture = None;
                self.last_uploaded_seq = 0;
                self.frames.clear_rgba_cache();
            }
            return;
        }

        if has_frame {
            if let Some((frame_size, _raw_frame)) = self.upload_latest_frame(ctx) {
                let safe_avail = stage_rect.size().max(Vec2::splat(64.0));
                let scale = (safe_avail.x / frame_size.x).min(safe_avail.y / frame_size.y);
                let draw_size = (frame_size * scale).min(safe_avail);
                let screen_rect = Rect::from_center_size(stage_rect.center(), draw_size);

                if let Some(tex) = &self.texture {
                    draw_rotated_texture(ui.painter(), tex.id(), screen_rect, self.settings.rotation);
                }

                let stage_bg_resp = ui.interact(
                    stage_rect,
                    ui.scope_id().with("focus-stage-dblclick"),
                    Sense::click(),
                );
                if stage_bg_resp.double_clicked() {
                    self.toggle_fullscreen(ctx);
                }

                if ocr_overlay_active
                    && let Some(ref res) = self.ocr_result {
                        for (idx, line) in res.lines.iter().enumerate() {
                            let r = Rect::from_min_size(
                                Pos2::new(
                                    screen_rect.left() + line.bounds.x * screen_rect.width(),
                                    screen_rect.top() + line.bounds.y * screen_rect.height(),
                                ),
                                Vec2::new(
                                    (line.bounds.w * screen_rect.width()).max(16.0),
                                    (line.bounds.h * screen_rect.height()).max(14.0),
                                ),
                            );
                            let resp = ui
                                .interact(r, ui.scope_id().with(("ocr_box", idx)), Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            let fill = if resp.hovered() {
                                palette.ocr_fill_hover
                            } else {
                                palette.ocr_fill
                            };
                            ui.painter().rect_filled(r, CornerRadius::same(4), fill);
                            if resp.clicked() && ocr::copy_to_clipboard(&line.text).is_ok() {
                                let t = self.settings.language.strings();
                                self.toast = Some((
                                    format!("{} {}", t.ocr_copied_prefix, line.text),
                                    Instant::now(),
                                ));
                            }
                        }
                    }
            }
        } else {
            // Waiting indicator before first decoded frame arrives
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(Rect::from_center_size(
                        stage_rect.center(),
                        Vec2::new(360.0, 128.0),
                    ))
                    .layout(Layout::top_down(Align::Center)),
                |ui| {
                    ui.spinner();
                    ui.add_space(tokens::space::MD);
                    ui.label(
                        RichText::new(&self.status_line)
                            .size(tokens::text::BODY)
                            .color(stage_pal.text_primary),
                    );
                    ui.add_space(tokens::space::XS);
                    let t = self.settings.language.strings();
                    ui.label(
                        RichText::new(t.ensure_unlocked)
                            .size(tokens::text::CAPTION)
                            .color(stage_pal.text_muted),
                    );
                    ui.add_space(tokens::space::MD);
                    if ui
                        .add_sized(
                            Vec2::new(76.0, 28.0),
                            egui::Button::new(semibold(
                                t.cancel,
                                tokens::text::CAPTION,
                                stage_pal.danger,
                            ))
                            .fill(stage_pal.danger_soft)
                            .stroke(Stroke::new(1.0, stage_pal.border))
                            .corner_radius(CornerRadius::same(tokens::radius::MD)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.disconnect_session();
                    }
                },
            );
        }
    }
}

#[cfg(windows)]
impl crate::d3d11_ui_host::NativeEguiApp for ScreenXApp {
    fn on_close(&mut self) {
        if let Some(ref vs) = self.video_stage {
            vs.shutdown_nonblocking();
        }
        if self.recorder.is_some() {
            self.stop_recording();
        }
        let _ = self.backend.cmd_tx.send(BackendCommand::Disconnect);
    }

    fn minimize_to_tray_enabled(&self) -> bool {
        self.settings.minimize_to_tray
            && self.pinned_udid.is_none()
            && !matches!(self.update_state, UpdateInstallState::Installing { .. })
    }

    fn fast_charge_enabled(&self) -> bool {
        self.settings.usb_fast_charge
    }

    fn toggle_fast_charge_from_tray(&mut self) {
        let next = !self.settings.usb_fast_charge;
        self.set_usb_fast_charge(next);
        self.settings.save();
        self.last_saved_settings = self.settings.clone();
    }

    fn tray_menu_labels(&self) -> (&'static str, &'static str, &'static str, &'static str) {
        let t = self.settings.language.strings();
        (t.tray_show, t.tray_hide, t.usb_fast_charge, t.tray_quit)
    }

    fn on_background_tick(&mut self) -> bool {
        self.poll_backend_events();
        std::mem::take(&mut self.popup_requested)
    }

    fn take_popup_request(&mut self) -> bool {
        std::mem::take(&mut self.popup_requested)
    }

    fn ui(&mut self, ui: &mut egui::Ui, parent_hwnd: isize) {
        let ctx = ui.ctx().clone();

        if self.video_stage.is_none() && parent_hwnd != 0 {
            self.parent_hwnd = parent_hwnd;
            self.video_stage = Some(VideoStageController::new(
                parent_hwnd,
                Arc::clone(&self.frames),
            ));
        }

        if let Some(ref mut vs) = self.video_stage {
            if vs.poll_child_pointer_moved() {
                self.last_pointer_move = Instant::now();
            }
            if vs.take_fullscreen_toggle_request() {
                if self.pip_mode {
                    self.toggle_pip_mode(&ctx);
                } else {
                    self.toggle_fullscreen(&ctx);
                }
            }
        }

        self.poll_backend_events();
        if self.pending_update_exit {
            self.pending_update_exit = false;
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        self.handle_shortcuts_and_pointer(&ctx);

        // One-shot working-set trim ~3s after stream start so Windows reclaims cold USB/TLS/
        // Lockdown/shader-init pages (~20-35 MB) while keeping every active video/audio page hot.
        if !self.stream_ws_trimmed
            && self.connected_name.is_some()
            && self.frames.has_any_frame()
            && self
                .connected_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(3))
        {
            self.stream_ws_trimmed = true;
            window_fx::trim_working_set();
        }

        // Reset auto-reconnect retry counter once a mirroring session runs stably for >= 15s
        if self.auto_reconnect_attempts > 0
            && self.connected_name.is_some()
            && self.frames.has_any_frame()
            && self
                .connected_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(15))
        {
            self.auto_reconnect_attempts = 0;
        }

        // Execute scheduled mid-session USB auto-reconnect after brief 850ms bus settle window
        if let Some((_, _, due)) = self.auto_reconnect_target {
            if Instant::now() >= due {
                if let Some((udid, name, _)) = self.auto_reconnect_target.take()
                    && self.connected_name.is_none()
                    && self.connecting_udid.is_none()
                    && self.driver_installing.is_none()
                    && self.blocked_auto_udid.as_deref() != Some(udid.as_str())
                {
                    self.connect_usb_device(udid, &name);
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
        }

        self.frames.set_hw_decoder_mode(self.settings.hw_decoder);
        self.frames.set_color_space(self.settings.color_space);
        self.audio.set_muted(self.settings.audio_muted);
        self.audio.set_volume(self.settings.audio_volume);
        self.frames.sync_audio_mixer(
            self.settings.audio_volume,
            self.settings.audio_muted,
            self.settings.mic_volume,
            self.settings.mic_muted,
            self.settings.mic_noise_gate,
        );

        if self.settings.always_on_top != self.last_always_on_top {
            self.last_always_on_top = self.settings.always_on_top;
            if !self.pip_mode {
                let level = if self.settings.always_on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                };
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
            }
        }

        if !self.effects_applied || self.effects_dirty {
            let first_init = !self.effects_applied;
            window_fx::apply_window_effects(
                self.parent_hwnd,
                self.settings.glass_style,
                self.settings.dark_mode,
                self.is_maximized || self.is_fullscreen,
            );
            self.effects_applied = true;
            self.effects_dirty = false;
            if first_init {
                window_fx::trim_working_set();
            }
        }

        if let Some(os_max) = ctx.input(|i| i.viewport().maximized)
            && os_max != self.is_maximized {
                self.is_maximized = os_max;
                self.effects_dirty = true;
            }

        let palette = MacPalette::from_settings(&self.settings);
        palette.apply_to_egui(&ctx, self.settings.dark_mode);

        let in_focus_stage = self.connected_name.is_some();
        let has_frame = self.frames.has_any_frame();
        let stats = self.frames.stats();
        let (disp_w, disp_h) = match self.settings.rotation {
            Rotation::Deg0 | Rotation::Deg180 => (stats.width, stats.height),
            Rotation::Deg90 | Rotation::Deg270 => (stats.height, stats.width),
        };

        // Keep windowed viewport matched to exact device aspect ratio (0px black bars)
        self.sync_adaptive_window_size(
            &ctx,
            in_focus_stage,
            has_frame,
            disp_w,
            disp_h,
            if self.pip_mode { 0.0 } else { STREAM_TOP_BAR_H },
            tokens::layout::INSPECTOR_W,
        );

        let outer_corner = if self.is_maximized || self.is_fullscreen || in_focus_stage {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(tokens::radius::CARD)
        };
        let outer_fill = if in_focus_stage {
            palette.stage_bg
        } else {
            palette.window_bg
        };
        let outer_frame = Frame::new()
            .fill(outer_fill)
            .stroke(if self.is_maximized || self.is_fullscreen || in_focus_stage {
                Stroke::NONE
            } else {
                Stroke::new(1.0, palette.border)
            })
            .corner_radius(outer_corner)
            .inner_margin(Margin::ZERO);

        egui::CentralPanel::default()
            .frame(outer_frame)
            .show(ui, |ui| {
                let outer_window_rect = ui.max_rect();
                let mut run_ocr = false;
                let mut close_drawer = false;
                let mut auto_trim_changed: Option<bool> = None;
                let mut hevc_444_changed: Option<bool> = None;
                let mut fast_charge_changed: Option<bool> = None;
                let mut audio_device_changed: Option<String> = None;
                let mut refresh_audio_devices = false;
                let mut replay_toggled: Option<bool> = None;
                let mut replay_duration_changed: Option<u16> = None;
                let mut save_replay_now = false;
                let mut check_updates_now = false;
                let mut start_update_install: Option<ReleaseInfo> = None;
                let mut switch_usb_device: Option<(String, String)> = None;
                let mut open_device_window: Option<String> = None;
                let mut open_recordings = false;
                let mut pick_recording_dir = false;
                let mut reset_recording_dir = false;
                let mut toggle_vcam = false;
                let mut toggle_live_stream = false;
                let mut toggle_chat_listener = false;
                let mut toggle_chat_panel = false;
                let mut clear_chat = false;
                let mut open_live_chat: Option<String> = None;
                let mut chat_login: Option<StreamPlatform> = None;
                let mut chat_logout: Option<StreamPlatform> = None;
                let mut tt_slabs_load_pc = false;
                let mut tt_slabs_load_web = false;
                let mut tt_slabs_cancel_web = false;
                let mut tt_slabs_verify = false;
                let mut tt_slabs_search_games = false;
                let mut yt_oauth_login = false;
                let mut yt_oauth_cancel = false;
                let mut yt_oauth_logout = false;
                let mut yt_oauth_fetch_key = false;
                let mut yt_auto_broadcast_toggled: Option<bool> = None;

                self.poll_tt_slabs_msgs();
                self.poll_yt_oauth_msgs();
                if self.live_ui.tt_slabs_busy || self.live_ui.yt_oauth_waiting {
                    ui.ctx().request_repaint_after(Duration::from_millis(250));
                }

                // 1. Full-width top bar FIRST so right inspector docks cleanly BELOW it (zero overlap!)
                if in_focus_stage {
                    let pointer_opt = ctx.input(|i| i.pointer.hover_pos());
                    let child_near_top = self
                        .video_stage
                        .as_ref()
                        .is_some_and(|vs| vs.is_child_cursor_near_top());
                    let near_top = child_near_top
                        || pointer_opt.is_some_and(|p| p.y <= outer_window_rect.top() + 44.0);
                    if self.pip_mode {
                        if !has_frame || near_top {
                            egui::Panel::top("screenx-pip-topbar")
                                .resizable(false)
                                .exact_size(PIP_HOVER_BAR_H)
                                .frame(Frame::NONE)
                                .show(ui, |ui| {
                                    self.draw_pip_hover_bar(ui, &ctx);
                                });
                        }
                    } else {
                        let show_stream_bar = !self.is_fullscreen
                            || !has_frame
                            || near_top
                            || self.drawer != ActiveDrawer::None
                            || self.toast.is_some();
                        if show_stream_bar {
                            egui::Panel::top("screenx-stream-topbar")
                                .resizable(false)
                                .exact_size(STREAM_TOP_BAR_H)
                                .frame(Frame::NONE)
                                .show(ui, |ui| {
                                    self.draw_streaming_top_bar(ui, &ctx);
                                });
                        }
                    }
                } else {
                    egui::Panel::top("screenx-home-topbar")
                        .resizable(false)
                        .exact_size(HOME_TOP_BAR_H)
                        .frame(
                            Frame::new()
                                .fill(palette.window_bg)
                                .stroke(Stroke::NONE)
                                .inner_margin(Margin::ZERO),
                        )
                        .show(ui, |ui| {
                            self.draw_home_top_bar(ui, &ctx, &palette);
                            let r = ui.max_rect();
                            ui.painter().line_segment(
                                [
                                    Pos2::new(r.left(), r.bottom()),
                                    Pos2::new(r.right(), r.bottom()),
                                ],
                                Stroke::new(1.0, palette.border),
                            );
                        });
                }

                // 2. Rightmost dedicated Live Chat panel (sits to the RIGHT of Settings!)
                let mut inspector_reserved_w = 0.0_f32;
                if self.live_ui.chat_panel_open {
                    // Poll active login browser window and refresh saved account state when finished
                    if let Some((plat, child)) = self.chat_login_child.as_mut() {
                        match child.try_wait() {
                            Ok(Some(_)) => {
                                let finished_plat = *plat;
                                self.chat_login_child = None;
                                self.live_ui.login_busy = None;
                                self.refresh_chat_auth_status();
                                let ok = match finished_plat {
                                    StreamPlatform::YouTube => self.live_ui.yt_logged_in,
                                    StreamPlatform::TikTok => self.live_ui.tt_logged_in,
                                    StreamPlatform::Custom => false,
                                };
                                if ok {
                                    self.live_ui.chat_status_text = "Signed in — ready for Live Chat".to_string();
                                } else {
                                    self.live_ui.chat_status_text.clear();
                                }
                            }
                            Ok(None) => {
                                ui.ctx().request_repaint_after(Duration::from_millis(600));
                            }
                            Err(_) => {
                                self.chat_login_child = None;
                                self.live_ui.login_busy = None;
                            }
                        }
                    }
                    self.live_ui.chat_listener_active = self.chat_listener.is_some();
                    {
                        let yt_st = self.yt_chat_status.lock().clone();
                        let py_st = self
                            .chat_bridge
                            .as_ref()
                            .map(|b| b.status_text())
                            .unwrap_or_default();
                        let combined = match (yt_st.is_empty(), py_st.is_empty()) {
                            (true, true) => String::new(),
                            (false, true) => yt_st,
                            (true, false) => py_st,
                            (false, false) => format!("{yt_st} | {py_st}"),
                        };
                        if !combined.is_empty() {
                            self.live_ui.chat_status_text = combined;
                        }
                    }
                    if self.chat_listener.is_some()
                        || self.chat_bridge.is_some()
                        || self.yt_chat_stop.is_some()
                    {
                        ui.ctx().request_repaint_after(Duration::from_millis(120));
                    }
                    {
                        let buf = self.chat_buffer.lock();
                        self.live_ui.chat_messages = buf.snapshot();
                        let (yt_v, tt_v) = buf.viewers();
                        self.live_ui.yt_viewers = yt_v;
                        self.live_ui.tt_viewers = tt_v;
                    }
                    let avail_w = ui.available_width();
                    let avail_h = ui.available_height();
                    let is_portrait_layout =
                        avail_w < 640.0 || (avail_h > avail_w * 1.15 && avail_w < 820.0);
                    let mut run_chat_panel = |ui: &mut egui::Ui, max_w: f32| {
                        ui.set_max_width(max_w);
                        ui.shrink_clip_rect(ui.max_rect());
                        let mut chat_acts = SettingsActions::default();
                        draw_live_chat_panel(
                            ui,
                            &palette,
                            self.settings.language.strings(),
                            &mut self.live_ui,
                            &mut chat_acts,
                        );
                        if chat_acts.toggle_chat_listener {
                            toggle_chat_listener = true;
                        }
                        if chat_acts.toggle_chat_panel {
                            toggle_chat_panel = true;
                        }
                        if chat_acts.clear_chat {
                            clear_chat = true;
                        }
                        if chat_acts.open_live_chat.is_some() {
                            open_live_chat = chat_acts.open_live_chat;
                        }
                        if chat_acts.chat_login.is_some() {
                            chat_login = chat_acts.chat_login;
                        }
                        if chat_acts.chat_logout.is_some() {
                            chat_logout = chat_acts.chat_logout;
                        }
                    };
                    if is_portrait_layout {
                        let chat_h = (avail_h * 0.34).clamp(210.0, 320.0);
                        let pad = tokens::space::MD;
                        let chat_max = (avail_w - pad * 2.0 - 2.0).max(160.0);
                        egui::Panel::bottom("screenx-live-chat-bottom")
                            .resizable(false)
                            .exact_size(chat_h)
                            .frame(
                                Frame::new()
                                    .fill(palette.surface_bg)
                                    .stroke(Stroke::NONE)
                                    .inner_margin(Margin::same(pad as i8)),
                            )
                            .show(ui, |ui| {
                                let r = ui.max_rect();
                                ui.painter().line_segment(
                                    [
                                        Pos2::new(r.left() - pad, r.top() - pad),
                                        Pos2::new(r.right() + pad, r.top() - pad),
                                    ],
                                    Stroke::new(1.0, palette.border),
                                );
                                run_chat_panel(ui, chat_max);
                            });
                    } else {
                        let target_chat_w: f32 = if avail_w >= 1080.0 {
                            300.0
                        } else if avail_w >= 840.0 {
                            260.0
                        } else {
                            220.0
                        };
                        let chat_w = target_chat_w.min((avail_w - 260.0).max(200.0));
                        inspector_reserved_w += chat_w;
                        let chat_max = (chat_w - tokens::space::LG * 2.0 - 2.0).max(150.0);
                        egui::Panel::right("screenx-live-chat")
                            .resizable(false)
                            .exact_size(chat_w)
                            .frame(
                                Frame::new()
                                    .fill(palette.surface_bg)
                                    .stroke(Stroke::NONE)
                                    .inner_margin(Margin::same(tokens::space::LG as i8)),
                            )
                            .show(ui, |ui| {
                                let r = ui.max_rect();
                                ui.painter().line_segment(
                                    [
                                        Pos2::new(
                                            r.left() - tokens::space::LG,
                                            r.top() - tokens::space::LG,
                                        ),
                                        Pos2::new(
                                            r.left() - tokens::space::LG,
                                            r.bottom() + tokens::space::LG,
                                        ),
                                    ],
                                    Stroke::new(1.0, palette.border),
                                );
                                run_chat_panel(ui, chat_max);
                            });
                    }
                }

                // 3. Right Settings / OCR Inspector docked cleanly left of Live Chat
                if self.drawer != ActiveDrawer::None {
                    let insp_w = tokens::layout::INSPECTOR_W.min((ui.available_width() - 40.0).max(160.0));
                    inspector_reserved_w += insp_w;
                    let content_max = (insp_w - tokens::space::LG * 2.0 - 2.0).max(120.0);
                    let rp = egui::Panel::right("screenx-inspector")
                        .resizable(false)
                        .exact_size(insp_w)
                        .frame(
                            Frame::new()
                                .fill(palette.surface_bg)
                                .stroke(Stroke::NONE)
                                .inner_margin(Margin::same(tokens::space::LG as i8)),
                        )
                        .show(ui, |ui| {
                            ui.set_max_width(content_max);
                            ui.shrink_clip_rect(ui.max_rect());
                            match self.drawer {
                            ActiveDrawer::Ocr => {
                                draw_ocr_drawer(
                                    ui,
                                    &palette,
                                    self.settings.language,
                                    &self.ocr_result,
                                    self.ocr_busy,
                                    &mut self.ocr_show_overlay,
                                    &mut run_ocr,
                                    true,
                                    &mut close_drawer,
                                    &mut self.toast,
                                );
                            }
                            ActiveDrawer::Display => {
                                if !self.audio_devices_loaded {
                                    self.refresh_audio_devices();
                                }
                                let active_rec_dir =
                                    resolve_recordings_dir(&self.settings.record_output_dir);
                                let dctx = DisplayDrawerContext {
                                    active_recordings_dir: &active_rec_dir,
                                    audio_devices: &self.audio_output_devices,
                                    devices: &self.devices,
                                    active_udid: self.active_udid.as_deref(),
                                    vcam_active: self.vcam.is_some(),
                                    has_video: has_frame,
                                    replay_buffered_secs: self.frames.replay_buffer().buffered_secs(),
                                    replay_saving: self.replay_saving,
                                    update_checking: self.update_checking,
                                    available_update: self.available_update.as_ref(),
                                    update_state: &self.update_state,
                                    show_close: true,
                                };
                                let mut stream_failed: Option<String> = None;
                                if let Some(s) = &self.live_streamer {
                                    s.set_rotation(self.settings.rotation);
                                    let st = s.status();
                                    self.live_ui.status = st.clone();
                                    self.live_ui.elapsed_secs = s.elapsed().as_secs();
                                    self.live_ui.active_encoder = s.encoder_name().to_string();
                                    self.live_ui.active_target_count = s.active_target_count();
                                    self.live_ui.active_warning = s.last_warning();
                                    self.live_ui.health = s.health();
                                    if let StreamStatus::Error(err) = st {
                                        stream_failed = Some(err);
                                    } else {
                                        ui.ctx().request_repaint_after(Duration::from_millis(500));
                                    }
                                }
                                if let Some(err) = stream_failed {
                                    if let Some(dead) = self.live_streamer.take() {
                                        dead.stop();
                                    }
                                    self.live_ui.status = StreamStatus::Error(err.clone());
                                    self.live_ui.elapsed_secs = 0;
                                    self.live_ui.active_encoder.clear();
                                    self.live_ui.active_target_count = 0;
                                    self.live_ui.active_warning = None;
                                    self.live_ui.health = LiveStreamHealthSnapshot::default();
                                    if let Some(sid) = self.live_ui.tt_slabs_active_stream_id.take()
                                    {
                                        let tok = self.live_ui.tt_slabs_token.trim().to_string();
                                        std::thread::spawn(move || {
                                            let _ = end_tiktok_stream(&tok, &sid);
                                        });
                                    }
                                    self.toast =
                                        Some((format!("Live stream failed: {err}"), Instant::now()));
                                }
                                self.live_ui.chat_listener_active = self.chat_listener.is_some();
                                {
                                    let buf = self.chat_buffer.lock();
                                    self.live_ui.chat_messages = buf.snapshot();
                                    let (yt_v, tt_v) = buf.viewers();
                                    self.live_ui.yt_viewers = yt_v;
                                    self.live_ui.tt_viewers = tt_v;
                                }
                                let acts = draw_display_drawer(
                                    ui,
                                    &palette,
                                    &mut self.settings,
                                    &mut self.settings_accordion,
                                    &mut self.live_ui,
                                    &dctx,
                                );
                                if acts.effects_dirty {
                                    self.effects_dirty = true;
                                }
                                auto_trim_changed = acts.auto_trim_changed;
                                hevc_444_changed = acts.hevc_444_changed;
                                fast_charge_changed = acts.fast_charge_changed;
                                audio_device_changed = acts.audio_device_changed;
                                refresh_audio_devices = acts.refresh_audio_devices;
                                replay_toggled = acts.replay_toggled;
                                replay_duration_changed = acts.replay_duration_changed;
                                save_replay_now = acts.save_replay_now;
                                check_updates_now = acts.check_updates_now;
                                start_update_install = acts.start_update_install;
                                switch_usb_device = acts.switch_usb_device;
                                open_device_window = acts.open_device_window;
                                open_recordings = acts.open_recordings;
                                pick_recording_dir = acts.pick_recording_dir;
                                reset_recording_dir = acts.reset_recording_dir;
                                toggle_vcam = acts.toggle_vcam;
                                toggle_live_stream = acts.toggle_live_stream;
                                toggle_chat_listener |= acts.toggle_chat_listener;
                                if acts.toggle_chat_panel {
                                    toggle_chat_panel = true;
                                }
                                clear_chat |= acts.clear_chat;
                                if acts.open_live_chat.is_some() {
                                    open_live_chat = acts.open_live_chat;
                                }
                                tt_slabs_load_pc = acts.tt_slabs_load_pc;
                                tt_slabs_load_web = acts.tt_slabs_load_web;
                                tt_slabs_cancel_web = acts.tt_slabs_cancel_web;
                                tt_slabs_verify = acts.tt_slabs_verify;
                                tt_slabs_search_games = acts.tt_slabs_search_games;
                                yt_oauth_login = acts.yt_oauth_login;
                                yt_oauth_cancel = acts.yt_oauth_cancel;
                                yt_oauth_logout = acts.yt_oauth_logout;
                                yt_oauth_fetch_key = acts.yt_oauth_fetch_key;
                                yt_auto_broadcast_toggled = acts.yt_auto_broadcast_toggled;
                                run_ocr = acts.run_ocr;
                                close_drawer = acts.close;
                            }
                            ActiveDrawer::None => {}
                            }
                        });
                    let ir = rp.response.rect;
                    ui.painter().line_segment(
                        [Pos2::new(ir.left(), ir.top()), Pos2::new(ir.left(), ir.bottom())],
                        Stroke::new(1.0, palette.border),
                    );
                }

                // 3. Main Content Area (strictly inside remaining available rect -> zero overlap!)
                let max_stage_right = (outer_window_rect.right() - inspector_reserved_w)
                    .max(outer_window_rect.left() + 2.0);
                if in_focus_stage {
                    self.draw_full_phone_focus_stage(ui, &ctx, &palette, max_stage_right);
                } else {
                    self.pending_stage_cfg.visible = false;
                    self.draw_simple_connect_body(ui, &palette);
                }

                self.draw_frameless_resize_grips(ui, &ctx, outer_window_rect);

                if close_drawer {
                    self.drawer = ActiveDrawer::None;
                }
                if let Some(enabled) = auto_trim_changed {
                    let t = self.settings.language.strings();
                    let _ = self
                        .backend
                        .cmd_tx
                        .send(BackendCommand::SetAutoTrimBars(enabled));
                    self.last_fitted_video_dims = None;
                    let msg = if enabled {
                        t.toast_auto_trim_on
                    } else {
                        t.toast_auto_trim_off
                    };
                    self.toast = Some((msg.to_string(), Instant::now()));
                }
                if let Some(enabled) = hevc_444_changed {
                    let t = self.settings.language.strings();
                    self.frames.set_prefer_hevc_444(enabled);
                    let msg = if enabled {
                        t.toast_hevc_444_next_on
                    } else {
                        t.toast_hevc_444_next_off
                    };
                    self.toast = Some((msg.to_string(), Instant::now()));
                }
                if let Some(enabled) = fast_charge_changed {
                    self.set_usb_fast_charge(enabled);
                }
                if refresh_audio_devices {
                    self.refresh_audio_devices();
                }
                if let Some(dev_name) = audio_device_changed {
                    self.switch_audio_output_device(dev_name);
                }
                if let Some(enabled) = replay_toggled {
                    self.set_replay_enabled(enabled);
                }
                if let Some(secs) = replay_duration_changed {
                    self.frames.replay_buffer().set_duration_secs(secs);
                }
                if save_replay_now {
                    self.trigger_save_replay();
                }
                if check_updates_now {
                    self.trigger_update_check(true);
                }
                if let Some(rel) = start_update_install {
                    self.start_in_app_update(rel);
                }
                if let Some((udid, name)) = switch_usb_device {
                    self.blocked_auto_udid = None;
                    self.drawer = ActiveDrawer::None;
                    self.connect_usb_device(udid, &name);
                }
                if let Some(udid) = open_device_window {
                    self.launch_device_window(&udid);
                }
                if open_recordings {
                    self.open_recordings_folder();
                }
                if pick_recording_dir {
                    self.pick_recordings_folder();
                }
                if reset_recording_dir {
                    let t = self.settings.language.strings();
                    self.settings.record_output_dir.clear();
                    self.toast = Some((t.toast_folder_reset.to_string(), Instant::now()));
                }
                if self.settings != self.last_saved_settings {
                    self.settings.save();
                    self.last_saved_settings = self.settings.clone();
                }
                if toggle_vcam {
                    self.toggle_vcam();
                }
                if toggle_live_stream {
                    self.toggle_live_stream();
                }
                if toggle_chat_listener {
                    self.toggle_chat_listener();
                }
                if toggle_chat_panel {
                    self.live_ui.chat_panel_open = !self.live_ui.chat_panel_open;
                }
                if clear_chat {
                    self.chat_buffer.lock().clear();
                    self.live_ui.chat_messages.clear();
                    self.live_ui.yt_viewers = None;
                    self.live_ui.tt_viewers = None;
                }
                if let Some(chat_url) = open_live_chat {
                    self.open_live_chat_url(&chat_url);
                }
                if let Some(plat) = chat_login {
                    self.start_chat_login(plat);
                }
                if let Some(plat) = chat_logout {
                    self.logout_chat(plat);
                }
                if tt_slabs_load_pc {
                    self.trigger_tt_slabs_load_pc();
                }
                if tt_slabs_load_web {
                    self.trigger_tt_slabs_load_web();
                }
                if tt_slabs_cancel_web {
                    self.cancel_tt_slabs_oauth();
                }
                if tt_slabs_verify {
                    self.trigger_tt_slabs_verify();
                }
                if tt_slabs_search_games {
                    self.trigger_tt_slabs_search_games();
                }
                if yt_oauth_login {
                    self.trigger_yt_oauth_login();
                }
                if yt_oauth_cancel {
                    self.cancel_yt_oauth();
                }
                if yt_oauth_logout {
                    self.trigger_yt_oauth_logout();
                }
                if yt_oauth_fetch_key {
                    self.trigger_yt_oauth_fetch_key();
                }
                if let Some(enabled) = yt_auto_broadcast_toggled {
                    let mut cfg = load_yt_oauth_config();
                    cfg.auto_broadcast_api = enabled;
                    save_yt_oauth_config(&cfg);
                }
                if run_ocr {
                    self.trigger_ocr();
                }

                // Toast expiration & Floating Toast Notification (Home screen only; focus stage uses slim top strip)
                let mut dismiss_toast = false;
                if let Some((msg, when)) = self.toast.clone() {
                    if when.elapsed() < Duration::from_secs(4) {
                        if !in_focus_stage {
                            let display_msg = sanitize_toast_message(&msg);
                            let max_w = (ui.max_rect().width() - 48.0).clamp(220.0, 420.0);
                            egui::Area::new(egui::Id::unique("screenx-toast"))
                                .order(Order::Tooltip)
                                .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -16.0))
                                .show(&ctx, |ui| {
                                    Frame::new()
                                        .fill(palette.toast_bg)
                                        .stroke(Stroke::new(1.0, palette.border_strong))
                                        .shadow(palette.floating_shadow())
                                        .corner_radius(CornerRadius::same(tokens::radius::MD))
                                        .inner_margin(Margin::symmetric(12, 8))
                                        .show(ui, |ui| {
                                            ui.set_max_width(max_w);
                                            ui.horizontal_top(|ui| {
                                                ui.add_sized(
                                                    Vec2::new((max_w - 28.0).max(140.0), 0.0),
                                                    egui::Label::new(
                                                        RichText::new(&display_msg)
                                                            .size(tokens::text::CAPTION)
                                                            .color(palette.toast_fg),
                                                    )
                                                    .wrap(),
                                                );
                                                if ui
                                                    .add(
                                                        egui::Button::new(semibold(
                                                            "×",
                                                            13.0,
                                                            palette.text_muted,
                                                        ))
                                                        .frame(false),
                                                    )
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .clicked()
                                                {
                                                    dismiss_toast = true;
                                                }
                                            });
                                        });
                                });
                        }
                        ctx.request_repaint_after(Duration::from_millis(120));
                    } else {
                        dismiss_toast = true;
                    }
                }
                if dismiss_toast {
                    self.toast = None;
                }
            });

        // Synchronize the native Direct3D 11 / Direct3D 9 / OpenGL child HWND after layout is finalized
        self.pending_stage_cfg.pip_mode = self.pip_mode;
        self.pending_stage_cfg.engine = self.settings.render_engine;
        self.pending_stage_cfg.color_space = self.settings.color_space;
        self.pending_stage_cfg.vsync_mode = self.settings.vsync_mode;
        self.pending_stage_cfg.anti_aliasing = self.settings.anti_aliasing;
        self.pending_stage_cfg.rotation = self.settings.rotation;
        self.pending_stage_cfg.filter_sharpness_x100 =
            (self.settings.filter_sharpness * 100.0).round() as i16;
        self.pending_stage_cfg.filter_brightness_x100 =
            (self.settings.filter_brightness * 100.0).round() as i16;
        self.pending_stage_cfg.filter_vibrance_x100 =
            (self.settings.filter_vibrance * 100.0).round() as i16;
        if let Some(ref mut vs) = self.video_stage {
            vs.sync(self.pending_stage_cfg);
        }

        if self.connected_name.is_none() && self.toast.is_none() {
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }
}

/// Quiet studio icon button for the 36px streaming top bar.
/// Neutral at rest (never rainbow icon tinting); surface highlight on hover; semantic fill only when active.
fn bar_icon_btn(
    ui: &mut Ui,
    icon: UiIcon,
    active: bool,
    active_tint: Color32,
    palette: &MacPalette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    let fill = if active {
        active_tint
    } else if resp.hovered() {
        if active_tint == palette.danger_bg {
            palette.danger_soft
        } else {
            palette.control_hover
        }
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(tokens::radius::SM), fill);
    }
    let icon_col = if active {
        Color32::WHITE
    } else if resp.hovered() {
        if active_tint == palette.danger_bg {
            palette.danger
        } else {
            palette.text_primary
        }
    } else {
        palette.text_secondary
    };
    paint_icon(ui.painter(), rect.shrink(6.5), icon, icon_col);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Quiet Chat panel toggle button with 6px studio tally dot (green when live, accent when open, muted when closed).
fn chat_toggle_btn(
    ui: &mut Ui,
    panel_open: bool,
    listener_active: bool,
    palette: &MacPalette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(60.0, 28.0), Sense::click());
    let fill = if panel_open {
        palette.control_hover
    } else if resp.hovered() {
        palette.control_bg
    } else {
        Color32::TRANSPARENT
    };
    let cr = CornerRadius::same(tokens::radius::SM);
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, cr, fill);
    }
    if panel_open || resp.hovered() {
        ui.painter().rect_stroke(
            rect,
            cr,
            Stroke::new(
                1.0,
                if panel_open {
                    palette.border_strong
                } else {
                    palette.border
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let dot_col = if listener_active {
        palette.success
    } else if panel_open {
        palette.accent
    } else {
        palette.text_muted
    };
    ui.painter()
        .circle_filled(Pos2::new(rect.left() + 12.0, rect.center().y), 3.0, dot_col);
    let label_col = if panel_open || resp.hovered() {
        palette.text_primary
    } else {
        palette.text_secondary
    };
    let galley = ui.painter().layout_no_wrap(
        "Chat".to_owned(),
        FontId::new(tokens::text::CAPTION, semibold_family()),
        label_col,
    );
    ui.painter().galley(
        Pos2::new(
            rect.left() + 21.0,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        label_col,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

#[cfg(windows)]
fn monitor_work_area_points(hwnd: isize, ppp: f32) -> Option<Rect> {
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: WinRect,
        rc_work: WinRect,
        dw_flags: u32,
    }
    unsafe extern "system" {
        fn MonitorFromWindow(hwnd: isize, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(hmonitor: isize, lpmi: *mut MonitorInfo) -> i32;
    }
    if hwnd == 0 || !ppp.is_finite() || ppp <= 0.0 {
        return None;
    }
    unsafe {
        let hmon = MonitorFromWindow(hwnd, 2 /* MONITOR_DEFAULTTONEAREST */);
        if hmon == 0 {
            return None;
        }
        let mut info = MonitorInfo {
            cb_size: std::mem::size_of::<MonitorInfo>() as u32,
            rc_monitor: WinRect::default(),
            rc_work: WinRect::default(),
            dw_flags: 0,
        };
        if GetMonitorInfoW(hmon, &mut info) == 0 {
            return None;
        }
        let w = info.rc_work.right - info.rc_work.left;
        let h = info.rc_work.bottom - info.rc_work.top;
        if w <= 100 || h <= 100 {
            return None;
        }
        Some(Rect::from_min_max(
            Pos2::new(info.rc_work.left as f32 / ppp, info.rc_work.top as f32 / ppp),
            Pos2::new(info.rc_work.right as f32 / ppp, info.rc_work.bottom as f32 / ppp),
        ))
    }
}

/// Snaps `(desired_stage_w, desired_stage_h)` to exact physical pixels using the shorter-side-first
/// rule so the video stage below `bar_h` (and left of `drawer_w`) matches `disp_w : disp_h`
/// with literally ZERO black pixels on top, bottom, left, or right.
#[allow(clippy::too_many_arguments)]
fn snap_stage_to_exact_aspect_points(
    desired_stage_w: f32,
    desired_stage_h: f32,
    disp_w: usize,
    disp_h: usize,
    max_stage_w: f32,
    max_stage_h: f32,
    min_stage_w: f32,
    min_stage_h: f32,
    bar_h: f32,
    drawer_w: f32,
    ppp: f32,
) -> Vec2 {
    let dw = disp_w.max(1) as f32;
    let dh = disp_h.max(1) as f32;
    let ppp = ppp.max(0.5);

    let max_scale = (max_stage_w / dw).min(max_stage_h / dh).max(0.01);
    let min_scale = (min_stage_w / dw).max(min_stage_h / dh);
    let cur_scale = (desired_stage_w / dw).min(desired_stage_h / dh);

    let eff_scale = if min_scale <= max_scale {
        cur_scale.clamp(min_scale, max_scale)
    } else {
        max_scale
    };

    let stage_w = dw * eff_scale;
    let stage_h = dh * eff_scale;

    // Shorter-side-first integer physical pixel snap guarantees `dst_w == vp_w` & `dst_h == vp_h`
    let (stage_px_w, stage_px_h) = if dw <= dh {
        let mut sw = (stage_w * ppp).round().max(1.0);
        let mut sh = (sw * (dh / dw)).round().max(1.0);
        let max_px_h = (max_stage_h * ppp).floor().max(1.0);
        if sh > max_px_h && sw > 1.0 {
            sw = (max_px_h * (dw / dh)).floor().max(1.0);
            sh = (sw * (dh / dw)).round().max(1.0);
        }
        (sw, sh)
    } else {
        let mut sh = (stage_h * ppp).round().max(1.0);
        let mut sw = (sh * (dw / dh)).round().max(1.0);
        let max_px_w = (max_stage_w * ppp).floor().max(1.0);
        if sw > max_px_w && sh > 1.0 {
            sh = (max_px_w * (dh / dw)).floor().max(1.0);
            sw = (sh * (dw / dh)).round().max(1.0);
        }
        (sw, sh)
    };

    let bar_px = (bar_h * ppp).round();
    let drawer_px = (drawer_w * ppp).round();
    Vec2::new(
        (stage_px_w + drawer_px) / ppp,
        (stage_px_h + bar_px) / ppp,
    )
}

fn compute_auto_fit_window_size(
    disp_w: usize,
    disp_h: usize,
    work_w: f32,
    work_h: f32,
    bar_h: f32,
    drawer_w: f32,
    ppp: f32,
) -> Vec2 {
    let max_stage_w = (work_w * AUTO_FIT_WORK_FRACTION - drawer_w).max(160.0);
    let max_stage_h = (work_h * AUTO_FIT_WORK_FRACTION - bar_h).max(160.0);
    let min_stage_w = (MIN_WIN_W - drawer_w).max(120.0);
    let min_stage_h = (MIN_WIN_H - bar_h).max(120.0);
    snap_stage_to_exact_aspect_points(
        max_stage_w,
        max_stage_h,
        disp_w,
        disp_h,
        max_stage_w,
        max_stage_h,
        min_stage_w,
        min_stage_h,
        bar_h,
        drawer_w,
        ppp,
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_manual_snap_window_size(
    cur_inner: Vec2,
    origin_inner: Vec2,
    resize_dir: Option<ResizeDirection>,
    disp_w: usize,
    disp_h: usize,
    work_w: f32,
    work_h: f32,
    bar_h: f32,
    drawer_w: f32,
    ppp: f32,
) -> Vec2 {
    let aspect = (disp_w.max(1) as f32) / (disp_h.max(1) as f32);
    let cur_stage_w = (cur_inner.x - drawer_w).max(120.0);
    let cur_stage_h = (cur_inner.y - bar_h).max(120.0);

    let drive_by_width = match resize_dir {
        Some(ResizeDirection::East | ResizeDirection::West) => true,
        Some(ResizeDirection::North | ResizeDirection::South) => false,
        _ => {
            let dw = (cur_inner.x - origin_inner.x).abs();
            let dh = (cur_inner.y - origin_inner.y).abs();
            dw >= dh
        }
    };

    let (desired_w, desired_h) = if drive_by_width {
        (cur_stage_w, cur_stage_w / aspect)
    } else {
        (cur_stage_h * aspect, cur_stage_h)
    };

    let max_stage_w = (work_w * MANUAL_RESIZE_WORK_FRACTION - drawer_w).max(160.0);
    let max_stage_h = (work_h * MANUAL_RESIZE_WORK_FRACTION - bar_h).max(160.0);
    let min_stage_w = (MIN_WIN_W - drawer_w).max(120.0);
    let min_stage_h = (MIN_WIN_H - bar_h).max(120.0);

    snap_stage_to_exact_aspect_points(
        desired_w,
        desired_h,
        disp_w,
        disp_h,
        max_stage_w,
        max_stage_h,
        min_stage_w,
        min_stage_h,
        bar_h,
        drawer_w,
        ppp,
    )
}

fn clamp_window_top_left_to_work_area(top_left: Pos2, size: Vec2, work: Rect) -> Pos2 {
    let max_x = (work.right() - size.x).max(work.left());
    let max_y = (work.bottom() - size.y).max(work.top());
    Pos2::new(
        top_left.x.clamp(work.left(), max_x),
        top_left.y.clamp(work.top(), max_y),
    )
}

fn clamp_window_position_to_work_area(center: Pos2, size: Vec2, work: Rect) -> Pos2 {
    let ideal_tl = Pos2::new(center.x - size.x * 0.5, center.y - size.y * 0.5);
    clamp_window_top_left_to_work_area(ideal_tl, size, work)
}

fn sanitize_toast_message(raw: &str) -> String {
    let mut cleaned = raw.trim().to_string();

    let marker = "\"NSLocalizedDescription\": String(\"";
    if let Some(start) = cleaned.find(marker) {
        let rest = &cleaned[start + marker.len()..];
        let mut desc = String::new();
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                desc.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                desc.push(ch);
            }
        }
        if !desc.is_empty() {
            let prefix = cleaned
                .split(':')
                .next()
                .map(str::trim)
                .filter(|p| !p.is_empty() && p.len() <= 40 && !p.contains("Dictionary"));
            cleaned = match prefix {
                Some(p) => format!("{p}: {desc}"),
                None => desc,
            };
        }
    } else if let Some(idx) = cleaned.find("Dictionary({") {
        let prefix = cleaned[..idx].trim().trim_end_matches(':').trim();
        if !prefix.is_empty() {
            cleaned = prefix.to_string();
        }
    }

    let compact: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 200;
    if compact.chars().count() > MAX_CHARS {
        let mut truncated: String = compact.chars().take(MAX_CHARS - 1).collect();
        truncated.push('…');
        truncated
    } else {
        compact
    }
}

fn draw_rotated_texture(
    painter: &egui::Painter,
    tex_id: egui::TextureId,
    rect: Rect,
    rot: Rotation,
) {
    let [uv_tl, uv_tr, uv_br, uv_bl] = match rot {
        Rotation::Deg0 => [
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
        ],
        Rotation::Deg90 => [
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
        ],
        Rotation::Deg180 => [
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
        ],
        Rotation::Deg270 => [
            Pos2::new(1.0, 0.0),
            Pos2::new(1.0, 1.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(0.0, 0.0),
        ],
    };

    let mut mesh = egui::Mesh::with_texture(tex_id);
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.left_top(),
        uv: uv_tl,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.right_top(),
        uv: uv_tr,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.right_bottom(),
        uv: uv_br,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: rect.left_bottom(),
        uv: uv_bl,
        color: Color32::WHITE,
    });
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors `render_engine::compute_aspect_fit_rect` verbatim to verify 0px black bars.
    fn simulate_render_stage_fit(disp_w: usize, disp_h: usize, vp_w: u32, vp_h: u32) -> (f32, f32) {
        let dw = disp_w as f32;
        let dh = disp_h as f32;
        let vw = vp_w.max(1) as f32;
        let vh = vp_h.max(1) as f32;
        let scale = (vw / dw).min(vh / dh);
        let dst_w = (dw * scale).round().clamp(1.0, vw);
        let dst_h = (dh * scale).round().clamp(1.0, vh);
        (vw - dst_w, vh - dst_h)
    }

    #[test]
    fn test_inspector_panel_does_not_overlap_video_stage() {
        use crate::i18n::AppLanguage;
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1867.0, 748.0))),
            ..Default::default()
        };
        let active_devs = vec![
            DiscoveredDevice {
                id: "00008120-0011223344556677".into(),
                name: "iPhone 15 Pro Max (Ibrahim)".into(),
                model: "iPhone16,2".into(),
                ios_version: "18.0".into(),
                transport: ConnectionTransport::Usb,
                paired: true,
                needs_driver_install: false,
                usb_pid: Some(0x12A8),
                usb_vid: Some(0x05AC),
            },
            DiscoveredDevice {
                id: "00008112-9988776655443322".into(),
                name: "iPad Pro 13-inch M4".into(),
                model: "iPad16,5".into(),
                ios_version: "18.0".into(),
                transport: ConnectionTransport::Usb,
                paired: true,
                needs_driver_install: false,
                usb_pid: Some(0x12AB),
                usb_vid: Some(0x05AC),
            },
        ];
        let audio_devs: Vec<String> = vec!["Speakers (Realtek High Definition Audio - Very Long Name)".into()];
        let rel = ReleaseInfo {
            tag_name: "v0.0.18".into(),
            version: "0.0.18".into(),
            download_url: "https://github.com/zh6xk/screenx/releases/download/v0.0.18/ScreenX-Setup-0.0.18-x64.exe".into(),
            release_url: "https://github.com/zh6xk/screenx/releases/tag/v0.0.18".into(),
            sha256_url: None,
            asset_size: Some(26_000_000),
        };
        let upd_state = UpdateInstallState::Idle;

        for lang in AppLanguage::ALL {
            let mut settings = DisplaySettings {
                language: lang,
                replay_enabled: true,
                audio_output_device: audio_devs[0].clone(),
                ..Default::default()
            };
            let mut accordion = SettingsAccordionState {
                show_all: true,
                ..Default::default()
            };
            let palette = MacPalette::from_settings(&settings);
            let mut insp_outer = Rect::NOTHING;
            let mut stage_rect = Rect::NOTHING;

            for _ in 0..2 {
                let mut out = ctx.run_ui(raw.clone(), |ui| {
                    egui::CentralPanel::default()
                        .frame(
                            Frame::new()
                                .fill(palette.stage_bg)
                                .inner_margin(Margin::ZERO),
                        )
                        .show(ui, |ui| {
                            let outer_rect = ui.max_rect();
                            egui::Panel::top("screenx-stream-topbar")
                                .resizable(false)
                                .exact_size(STREAM_TOP_BAR_H)
                                .frame(Frame::NONE)
                                .show(ui, |_ui| {});
                            let insp_w = tokens::layout::INSPECTOR_W
                                .min((ui.available_width() - 40.0).max(160.0));
                            let content_max = (insp_w - tokens::space::LG * 2.0 - 2.0).max(120.0);
                            let rp = egui::Panel::right("screenx-inspector")
                                .resizable(false)
                                .exact_size(insp_w)
                                .frame(
                                    Frame::new()
                                        .fill(palette.surface_bg)
                                        .stroke(Stroke::NONE)
                                        .inner_margin(Margin::same(tokens::space::LG as i8)),
                                )
                                .show(ui, |ui| {
                                    ui.set_max_width(content_max);
                                    ui.shrink_clip_rect(ui.max_rect());
                                    let dctx = DisplayDrawerContext {
                                        active_recordings_dir: std::path::Path::new(
                                            r"C:\Users\Developer\Videos\ScreenX\Captures",
                                        ),
                                        audio_devices: &audio_devs,
                                        devices: &active_devs,
                                        active_udid: Some(&active_devs[0].id),
                                        vcam_active: true,
                                        has_video: true,
                                        replay_buffered_secs: 15.0,
                                        replay_saving: false,
                                        update_checking: false,
                                        available_update: Some(&rel),
                                        update_state: &upd_state,
                                        show_close: true,
                                    };
                                    let mut test_live_ui = LiveStreamUiState::default();
                                    let _ = draw_display_drawer(
                                        ui,
                                        &palette,
                                        &mut settings,
                                        &mut accordion,
                                        &mut test_live_ui,
                                        &dctx,
                                    );
                                });
                            insp_outer = rp.response.rect;
                            let avail = ui.available_rect_before_wrap();
                            stage_rect = Rect::from_min_max(
                                avail.min,
                                Pos2::new(
                                    avail.max.x.min(outer_rect.right() - insp_w),
                                    avail.max.y,
                                ),
                            );
                        });
                });
                out.textures_delta.clear();
            }
            assert!(
                insp_outer.right() <= 1867.5,
                "[{lang:?}] inspector overflowed window right: {insp_outer:?}"
            );
            assert!(
                insp_outer.left() <= 1867.0 - tokens::layout::INSPECTOR_W + 1.0,
                "[{lang:?}] inspector shifted right: {insp_outer:?}"
            );
            assert!(
                stage_rect.right() <= insp_outer.left() + 0.5,
                "[{lang:?}] stage overlaps inspector: stage={stage_rect:?}, insp={insp_outer:?}"
            );
        }
    }

    #[test]
    fn test_settings_accordion_single_open_and_show_all() {
        use crate::ui::panels::SettingsSection;

        let mut acc = SettingsAccordionState::default();
        assert!(!acc.show_all);
        assert!(acc.is_open(SettingsSection::Video));
        assert!(!acc.is_open(SettingsSection::AudioRecording));
        assert!(!acc.is_open(SettingsSection::Appearance));

        // Opening Audio & Recording automatically closes Video
        acc.toggle(SettingsSection::AudioRecording);
        assert!(acc.is_open(SettingsSection::AudioRecording));
        assert!(!acc.is_open(SettingsSection::Video));

        // Clicking open section collapses it
        acc.toggle(SettingsSection::AudioRecording);
        assert!(!acc.is_open(SettingsSection::AudioRecording));

        // Show All expands every section at once
        acc.toggle_show_all();
        assert!(acc.show_all);
        for sec in [
            SettingsSection::Devices,
            SettingsSection::Video,
            SettingsSection::AudioRecording,
            SettingsSection::Appearance,
            SettingsSection::System,
        ] {
            assert!(acc.is_open(sec));
        }

        // Clicking a section header while in Show All focuses only that section
        acc.toggle(SettingsSection::System);
        assert!(!acc.show_all);
        assert!(acc.is_open(SettingsSection::System));
        assert!(!acc.is_open(SettingsSection::Video));

        // Toggling Show All on and off resets cleanly
        acc.toggle_show_all();
        assert!(acc.show_all);
        acc.toggle_show_all();
        assert!(!acc.show_all);
        assert!(acc.is_open(SettingsSection::System));
    }

    #[test]
    fn test_display_settings_hides_stream_info_by_default() {
        let defaults = DisplaySettings::default();
        assert!(
            !defaults.show_stream_info,
            "show_stream_info must default to false"
        );

        // Ensure legacy serialized JSON without `show_stream_info` also defaults to false
        let json = serde_json::to_string(&defaults).unwrap();
        let mut val: serde_json::Value = serde_json::from_str(&json).unwrap();
        val.as_object_mut().unwrap().remove("show_stream_info");
        let parsed: DisplaySettings = serde_json::from_value(val).unwrap();
        assert!(!parsed.show_stream_info);
    }

    #[test]
    fn test_auto_fit_zero_black_bars_all_devices_and_dpis() {
        let devices = [
            ("iPhone Portrait", 1179usize, 2556usize),
            ("iPhone Landscape", 2556, 1179),
            ("iPad Landscape", 2360, 1640),
            ("iPad Portrait", 1640, 2360),
            ("16:9 Landscape", 1920, 1080),
        ];
        let monitors = [
            (1920.0f32, 1040.0f32, 1.0f32),
            (1536.0, 824.0, 1.25),
            (1280.0, 680.0, 1.5),
            (1920.0, 1040.0, 2.0),
        ];

        for (label, dw, dh) in devices {
            for (work_w, work_h, ppp) in monitors {
                for drawer_w in [0.0f32, tokens::layout::INSPECTOR_W] {
                    let inner = compute_auto_fit_window_size(
                        dw,
                        dh,
                        work_w,
                        work_h,
                        STREAM_TOP_BAR_H,
                        drawer_w,
                        ppp,
                    );
                    assert!(
                        inner.x <= work_w + 1.0 && inner.y <= work_h + 1.0,
                        "{label} @ ppp={ppp} drawer={drawer_w} exceeded work area: {inner:?} vs ({work_w}, {work_h})"
                    );

                    // Compute exact child HWND physical pixel dimensions as draw_full_phone_focus_stage does
                    let px_y = (STREAM_TOP_BAR_H * ppp).round() as i32;
                    let stage_w_pt = inner.x - drawer_w;
                    let px_w = (stage_w_pt * ppp).round().max(1.0) as u32;
                    let px_h = ((inner.y * ppp).round() as i32 - px_y).max(1) as u32;

                    let (bar_x, bar_y) = simulate_render_stage_fit(dw, dh, px_w, px_h);
                    assert_eq!(
                        (bar_x, bar_y),
                        (0.0, 0.0),
                        "{label} @ ppp={ppp} drawer={drawer_w} produced black bars ({bar_x}px, {bar_y}px) for vp=({px_w}x{px_h})"
                    );
                }
            }
        }
    }

    #[test]
    fn test_manual_resize_snap_preserves_aspect_zero_bars() {
        let work_w = 1920.0;
        let work_h = 1040.0;
        let ppp = 1.25;

        // Portrait iPhone manually stretched too wide on East edge
        let origin = Vec2::new(380.0, 858.0);
        let dragged = Vec2::new(500.0, 858.0);
        let snapped = compute_manual_snap_window_size(
            dragged,
            origin,
            Some(ResizeDirection::East),
            1179,
            2556,
            work_w,
            work_h,
            STREAM_TOP_BAR_H,
            0.0,
            ppp,
        );
        let px_y = (STREAM_TOP_BAR_H * ppp).round() as i32;
        let px_w = (snapped.x * ppp).round() as u32;
        let px_h = ((snapped.y * ppp).round() as i32 - px_y) as u32;
        assert_eq!(simulate_render_stage_fit(1179, 2556, px_w, px_h), (0.0, 0.0));

        // Landscape iPhone dragged taller on South edge
        let origin_l = Vec2::new(1100.0, 541.0);
        let dragged_l = Vec2::new(1100.0, 720.0);
        let snapped_l = compute_manual_snap_window_size(
            dragged_l,
            origin_l,
            Some(ResizeDirection::South),
            2556,
            1179,
            work_w,
            work_h,
            STREAM_TOP_BAR_H,
            0.0,
            ppp,
        );
        let px_wl = (snapped_l.x * ppp).round() as u32;
        let px_hl = ((snapped_l.y * ppp).round() as i32 - px_y) as u32;
        assert_eq!(
            simulate_render_stage_fit(2556, 1179, px_wl, px_hl),
            (0.0, 0.0)
        );
    }

    #[test]
    fn test_clamp_window_position_stays_inside_work_area() {
        let work = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1920.0, 1040.0));
        // Transitioning near bottom-right corner to wide landscape stays inside monitor bounds
        let pos = clamp_window_position_to_work_area(
            Pos2::new(1800.0, 950.0),
            Vec2::new(1400.0, 680.0),
            work,
        );
        assert!(pos.x >= work.left() && pos.x + 1400.0 <= work.right() + 0.1);
        assert!(pos.y >= work.top() && pos.y + 680.0 <= work.bottom() + 0.1);
    }

    #[test]
    fn test_i18n_defaults_to_english_and_all_languages_complete() {
        use crate::i18n::AppLanguage;
        let def = DisplaySettings::default();
        assert_eq!(def.language, AppLanguage::English);
        assert_eq!(def.language.strings().connect_btn, "Connect");
        assert_eq!(def.language.strings().settings_title, "Settings");

        for lang in AppLanguage::ALL {
            let s = lang.strings();
            assert!(!lang.native_name().is_empty());
            assert!(!s.connect_btn.is_empty());
            assert!(!s.settings_title.is_empty());
            assert!(!s.ocr_title.is_empty());
            assert!(!s.language.is_empty());
            assert!(!s.usb_fast_charge.is_empty());
            assert!(!s.usb_fast_charge_tip.is_empty());
            assert!(!s.toast_fast_charge_on.is_empty());
            assert!(!s.toast_fast_charge_off.is_empty());
            assert!(!s.pip_tip.is_empty());
            assert!(!s.exit_pip.is_empty());
            assert!(!s.gpu_filters.is_empty());
            assert!(!s.instant_replay.is_empty());
            assert!(!s.audio_default.is_empty());
            assert!(!s.minimize_to_tray.is_empty());
            assert!(!s.auto_popup_usb.is_empty());
            assert!(!s.check_updates_btn.is_empty());
            assert!(!s.section_devices.is_empty());
            assert!(!s.tray_quit.is_empty());
            assert!(!s.lc_toggle_tip.is_empty());
            // Sentence case: section headers must not be ALL-CAPS
            assert_ne!(s.section_video, s.section_video.to_uppercase());
            assert_ne!(s.section_appearance, s.section_appearance.to_uppercase());
            assert_ne!(s.section_system, s.section_system.to_uppercase());
            assert_ne!(s.section_devices, s.section_devices.to_uppercase());
            // No trailing period on short captions
            assert!(!s.connect_subtitle.ends_with('.'));
            assert!(!s.ocr_empty_hint.ends_with('.'));
            assert!(!s.ocr_no_text.ends_with('.'));
            assert!(!s.lc_hint_ready.ends_with('.'));
            assert!(s.connect_title.contains("Android"));
        }
    }

    #[test]
    fn test_palette_meets_readability_contrast() {
        fn rel_lum(c: Color32) -> f32 {
            let ch = |v: u8| {
                let s = v as f32 / 255.0;
                if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
        }
        fn contrast(a: Color32, b: Color32) -> f32 {
            let (l1, l2) = (rel_lum(a), rel_lum(b));
            (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
        }
        for dark_mode in [true, false] {
            let s = DisplaySettings { dark_mode, ..Default::default() };
            let p = MacPalette::from_settings(&s);
            if dark_mode {
                assert_eq!(p.card_shadow(), egui::Shadow::NONE);
            }
            assert!(contrast(p.ink_bg, p.ink_fg) >= 12.0);
            assert!(contrast(p.accent_text, p.card_bg) >= 4.0);
            assert!(contrast(p.text_primary, p.card_bg) >= 10.0);
        }
    }

    #[test]
    fn test_usb_fast_charge_settings_default_and_serde_backward_compat() {
        let def = DisplaySettings::default();
        assert!(def.usb_fast_charge);

        // Older v0.0.5 settings.json without `usb_fast_charge` must default to `true`
        let mut val = serde_json::to_value(&def).expect("serialize settings");
        val.as_object_mut()
            .expect("json object")
            .remove("usb_fast_charge");
        let migrated: DisplaySettings =
            serde_json::from_value(val).expect("deserialize legacy settings");
        assert!(migrated.usb_fast_charge);

        // Explicit `false` persists cleanly across save/load
        let off = DisplaySettings {
            usb_fast_charge: false,
            ..Default::default()
        };
        let raw = serde_json::to_string(&off).expect("serialize off");
        let loaded: DisplaySettings = serde_json::from_str(&raw).expect("deserialize off");
        assert!(!loaded.usb_fast_charge);
    }
}
