use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use tracing::info;

use crate::airplay::run_airplay_receiver;
use crate::audio::AudioPlayer;
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, DiscoveredDevice,
    DockStatusBarMode, FrameStore, InputCommand, UsbMirrorMode,
};
use crate::usb::{discover_usb_devices_cached, run_usb_session};
use crate::usb_dock::{discover_dock_usb_devices_fallback, run_usb_dock_session};
use crate::video::spawn_demo_stream;

/// Spawns the async background orchestrator that manages USB discovery, USB mirroring,
/// the Wi-Fi AirPlay receiver, and the 60fps interactive preview.
#[allow(clippy::too_many_arguments)]
pub fn start_backend(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_airplay_name: String,
    airplay_enabled: bool,
    initial_usb_mode: UsbMirrorMode,
    initial_dock_status_bar_mode: DockStatusBarMode,
    initial_dock_auto_trim_bars: bool,
    initial_bitrate_mbps: u32,
    initial_remote_control: bool,
) -> BackendChannels {
    let (cmd_tx, cmd_rx) = unbounded::<BackendCommand>();
    let (event_tx, event_rx) = unbounded::<BackendEvent>();

    std::thread::Builder::new()
        .name("screenx-backend".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4)
                .thread_stack_size(512 * 1024)
                .enable_all()
                .build()
                .expect("Failed to start Tokio runtime");

            rt.block_on(backend_loop(
                frames,
                audio,
                initial_airplay_name,
                airplay_enabled,
                initial_usb_mode,
                initial_dock_status_bar_mode,
                initial_dock_auto_trim_bars,
                initial_bitrate_mbps,
                initial_remote_control,
                cmd_rx,
                event_tx,
            ));
        })
        .expect("Failed to spawn backend thread");

    BackendChannels { cmd_tx, event_rx }
}

#[allow(clippy::too_many_arguments)]
fn spawn_usb_worker(
    udid: String,
    device_name: String,
    mode: UsbMirrorMode,
    dock_status_bar_mode: DockStatusBarMode,
    dock_auto_trim_bars: bool,
    bitrate_mbps: u32,
    remote_control_enabled: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop: Arc<AtomicBool>,
    busy_flag: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) {
    busy_flag.store(true, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("usb-session".into())
        .spawn(move || {
            if mode == UsbMirrorMode::DockConnector {
                match run_usb_dock_session(
                    udid,
                    device_name,
                    bitrate_mbps,
                    dock_status_bar_mode,
                    dock_auto_trim_bars,
                    Arc::clone(&frames),
                    Arc::clone(&audio),
                    event_tx.clone(),
                    input_rx,
                    Arc::clone(&stop),
                ) {
                    Ok(()) => {
                        let _ = event_tx.send(BackendEvent::Disconnected);
                    }
                    Err(e) => {
                        if !stop.load(Ordering::Relaxed) {
                            let _ = event_tx.send(BackendEvent::ErrorMessage(format!(
                                "USB Dock Connector: {e}"
                            )));
                        }
                        let _ = event_tx.send(BackendEvent::Disconnected);
                    }
                }
            } else {
                rt_handle.block_on(run_usb_session(
                    udid,
                    frames,
                    audio,
                    bitrate_mbps,
                    remote_control_enabled,
                    input_rx,
                    event_tx,
                    stop,
                ));
            }
            busy_flag.store(false, Ordering::Relaxed);
        })
        .ok();
}

#[allow(clippy::too_many_arguments)]
async fn backend_loop(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_airplay_name: String,
    airplay_enabled: bool,
    initial_usb_mode: UsbMirrorMode,
    initial_dock_status_bar_mode: DockStatusBarMode,
    initial_dock_auto_trim_bars: bool,
    initial_bitrate_mbps: u32,
    initial_remote_control: bool,
    cmd_rx: Receiver<BackendCommand>,
    event_tx: Sender<BackendEvent>,
) {
    // Pause USB background polling completely while an active USB stream is running
    // so iPhone ProMotion 120Hz gaming never gets interrupted by lockdownd queries!
    let usb_session_busy = Arc::new(AtomicBool::new(false));
    let known_names: Arc<parking_lot::Mutex<HashMap<String, String>>> =
        Arc::new(parking_lot::Mutex::new(HashMap::new()));

    // 1. Cached USB device poller (only runs when NOT actively mirroring over USB)
    let poll_events = event_tx.clone();
    let poll_frames = Arc::clone(&frames);
    let poll_busy = Arc::clone(&usb_session_busy);
    let poll_names = Arc::clone(&known_names);
    tokio::spawn(async move {
        let mut cache: HashMap<String, DiscoveredDevice> = HashMap::new();
        let mut last_ids: Vec<String> = Vec::new();
        let mut first_scan = true;
        loop {
            if !poll_busy.load(Ordering::Relaxed) {
                let mut devices = discover_usb_devices_cached(&mut cache).await;
                if devices.is_empty() {
                    devices = discover_dock_usb_devices_fallback();
                }
                {
                    let mut nm = poll_names.lock();
                    for d in &devices {
                        nm.insert(d.id.clone(), d.name.clone());
                    }
                }
                let current_ids: Vec<String> = devices.iter().map(|d| d.id.clone()).collect();
                if first_scan || current_ids != last_ids {
                    first_scan = false;
                    last_ids = current_ids;
                    let _ = poll_events.send(BackendEvent::DevicesUpdated(devices));
                    poll_frames.request_repaint();
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });

    // 2. AirPlay receiver task (always ready for older & newer iOS devices over Wi-Fi)
    let mut airplay_stop = Arc::new(AtomicBool::new(false));
    if airplay_enabled {
        spawn_airplay(
            initial_airplay_name,
            Arc::clone(&frames),
            Arc::clone(&audio),
            event_tx.clone(),
            Arc::clone(&airplay_stop),
        );
    }

    // Active USB / Demo session handles
    let mut active_stop: Option<Arc<AtomicBool>> = None;
    let mut active_input_tx: Option<Sender<InputCommand>> = None;
    let mut active_usb_udid: Option<String> = None;
    let mut usb_mirror_mode: UsbMirrorMode = initial_usb_mode;
    let mut dock_status_bar_mode: DockStatusBarMode = initial_dock_status_bar_mode;
    let mut dock_auto_trim_bars: bool = initial_dock_auto_trim_bars;
    let mut target_bitrate_mbps: u32 = initial_bitrate_mbps.clamp(6, 60);
    let mut remote_control_enabled: bool = initial_remote_control;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BackendCommand::ConnectUsb(udid) => {
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    active_usb_udid = Some(udid.clone());
                    let dev_name = known_names
                        .lock()
                        .get(&udid)
                        .cloned()
                        .unwrap_or_else(|| "iPhone".to_string());
                    let stop = Arc::new(AtomicBool::new(false));
                    let (in_tx, in_rx) = unbounded::<InputCommand>();
                    active_stop = Some(Arc::clone(&stop));
                    active_input_tx = Some(in_tx);

                    spawn_usb_worker(
                        udid,
                        dev_name,
                        usb_mirror_mode,
                        dock_status_bar_mode,
                        dock_auto_trim_bars,
                        target_bitrate_mbps,
                        remote_control_enabled,
                        Arc::clone(&frames),
                        Arc::clone(&audio),
                        in_rx,
                        event_tx.clone(),
                        stop,
                        Arc::clone(&usb_session_busy),
                        tokio::runtime::Handle::current(),
                    );
                }
                BackendCommand::SetUsbMirrorMode(new_mode) => {
                    if usb_mirror_mode != new_mode {
                        usb_mirror_mode = new_mode;
                        if let Some(udid) = active_usb_udid.clone() {
                            if active_stop.is_some() {
                                stop_active(&mut active_stop, &mut active_input_tx, &frames);
                                tokio::time::sleep(Duration::from_millis(550)).await;
                                let dev_name = known_names
                                    .lock()
                                    .get(&udid)
                                    .cloned()
                                    .unwrap_or_else(|| "iPhone".to_string());
                                let stop = Arc::new(AtomicBool::new(false));
                                let (in_tx, in_rx) = unbounded::<InputCommand>();
                                active_stop = Some(Arc::clone(&stop));
                                active_input_tx = Some(in_tx);

                                spawn_usb_worker(
                                    udid,
                                    dev_name,
                                    usb_mirror_mode,
                                    dock_status_bar_mode,
                                    dock_auto_trim_bars,
                                    target_bitrate_mbps,
                                    remote_control_enabled,
                                    Arc::clone(&frames),
                                    Arc::clone(&audio),
                                    in_rx,
                                    event_tx.clone(),
                                    stop,
                                    Arc::clone(&usb_session_busy),
                                    tokio::runtime::Handle::current(),
                                );
                            }
                        }
                    }
                }
                BackendCommand::SetDockOptions {
                    status_bar_mode,
                    auto_trim_bars,
                } => {
                    dock_status_bar_mode = status_bar_mode;
                    dock_auto_trim_bars = auto_trim_bars;
                    if usb_mirror_mode == UsbMirrorMode::DockConnector
                        && let Some(tx) = &active_input_tx
                    {
                        let _ = tx.send(InputCommand::SetDockOptions {
                            status_bar_mode,
                            auto_trim_bars,
                        });
                    }
                }
                BackendCommand::SetBitrateMbps(mbps) => {
                    target_bitrate_mbps = mbps.clamp(6, 60);
                    if let Some(udid) = active_usb_udid.clone() {
                        if active_stop.is_some() {
                            stop_active(&mut active_stop, &mut active_input_tx, &frames);
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            let dev_name = known_names
                                .lock()
                                .get(&udid)
                                .cloned()
                                .unwrap_or_else(|| "iPhone".to_string());
                            let stop = Arc::new(AtomicBool::new(false));
                            let (in_tx, in_rx) = unbounded::<InputCommand>();
                            active_stop = Some(Arc::clone(&stop));
                            active_input_tx = Some(in_tx);

                            spawn_usb_worker(
                                udid,
                                dev_name,
                                usb_mirror_mode,
                                dock_status_bar_mode,
                                dock_auto_trim_bars,
                                target_bitrate_mbps,
                                remote_control_enabled,
                                Arc::clone(&frames),
                                Arc::clone(&audio),
                                in_rx,
                                event_tx.clone(),
                                stop,
                                Arc::clone(&usb_session_busy),
                                tokio::runtime::Handle::current(),
                            );
                        }
                    }
                }
                BackendCommand::SetRemoteControl(enabled) => {
                    remote_control_enabled = enabled;
                    if usb_mirror_mode == UsbMirrorMode::CoreDevice {
                        if let Some(udid) = active_usb_udid.clone() {
                            if active_stop.is_some() {
                                stop_active(&mut active_stop, &mut active_input_tx, &frames);
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                let dev_name = known_names
                                    .lock()
                                    .get(&udid)
                                    .cloned()
                                    .unwrap_or_else(|| "iPhone".to_string());
                                let stop = Arc::new(AtomicBool::new(false));
                                let (in_tx, in_rx) = unbounded::<InputCommand>();
                                active_stop = Some(Arc::clone(&stop));
                                active_input_tx = Some(in_tx);

                                spawn_usb_worker(
                                    udid,
                                    dev_name,
                                    usb_mirror_mode,
                                    dock_status_bar_mode,
                                    dock_auto_trim_bars,
                                    target_bitrate_mbps,
                                    remote_control_enabled,
                                    Arc::clone(&frames),
                                    Arc::clone(&audio),
                                    in_rx,
                                    event_tx.clone(),
                                    stop,
                                    Arc::clone(&usb_session_busy),
                                    tokio::runtime::Handle::current(),
                                );
                            }
                        }
                    }
                }
                BackendCommand::Disconnect => {
                    active_usb_udid = None;
                    usb_session_busy.store(false, Ordering::Relaxed);
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    audio.flush();
                    let _ = event_tx.send(BackendEvent::Disconnected);
                    frames.request_repaint();
                }
                BackendCommand::StartDemo => {
                    active_usb_udid = None;
                    usb_session_busy.store(false, Ordering::Relaxed);
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    let stop = Arc::new(AtomicBool::new(false));
                    active_stop = Some(Arc::clone(&stop));
                    spawn_demo_stream(Arc::clone(&frames), stop);
                    let _ = event_tx.send(BackendEvent::Connected {
                        device_name: "iPhone 16 Pro (Preview)".to_string(),
                        transport: ConnectionTransport::Demo,
                        control_capable: true,
                    });
                    frames.request_repaint();
                }
                BackendCommand::RestartAirPlay(new_name) => {
                    airplay_stop.store(true, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    airplay_stop = Arc::new(AtomicBool::new(false));
                    if !new_name.trim().is_empty() {
                        spawn_airplay(
                            new_name,
                            Arc::clone(&frames),
                            Arc::clone(&audio),
                            event_tx.clone(),
                            Arc::clone(&airplay_stop),
                        );
                    }
                }
                BackendCommand::Input(input_cmd) => {
                    if let Some(tx) = &active_input_tx {
                        let _ = tx.send(input_cmd);
                    } else {
                        info!("Input ignored (no interactive USB control session active)");
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
}

fn spawn_airplay(
    name: String,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    event_tx: Sender<BackendEvent>,
    stop: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        run_airplay_receiver(name, frames, audio, event_tx, stop).await;
    });
}

fn stop_active(
    active_stop: &mut Option<Arc<AtomicBool>>,
    active_input_tx: &mut Option<Sender<InputCommand>>,
    frames: &Arc<FrameStore>,
) {
    if let Some(flag) = active_stop.take() {
        flag.store(true, Ordering::Relaxed);
    }
    *active_input_tx = None;
    frames.clear();
}
