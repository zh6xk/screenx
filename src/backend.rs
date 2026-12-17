use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use tracing::{info, warn};

use crate::airplay::run_airplay_receiver;
use crate::audio::AudioPlayer;
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, DiscoveredDevice,
    FrameStore, InputCommand,
};
use crate::usb_dock::{discover_dock_usb_devices_fallback, run_usb_dock_session};
use crate::usb_driver::{auto_install_composite_parent_driver, scan_apple_composite_parents};

/// Spawns the async background orchestrator for Pure USB Dock Connector mirroring,
/// automatic zero-reboot Apple Composite Parent driver setup, and Wi-Fi AirPlay fallback.
pub fn start_backend(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_airplay_name: String,
    airplay_enabled: bool,
    initial_dock_auto_trim_bars: bool,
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
                initial_dock_auto_trim_bars,
                cmd_rx,
                event_tx,
            ));
        })
        .expect("Failed to spawn backend thread");

    BackendChannels { cmd_tx, event_rx }
}

#[allow(clippy::too_many_arguments)]
fn spawn_usb_dock_worker(
    udid: String,
    device_name: String,
    dock_auto_trim_bars: bool,
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    input_rx: Receiver<InputCommand>,
    event_tx: Sender<BackendEvent>,
    stop: Arc<AtomicBool>,
    busy_flag: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    busy_flag.store(true, Ordering::SeqCst);
    let worker_busy = Arc::clone(&busy_flag);
    let jh = std::thread::Builder::new()
        .name("usb-dock-session".into())
        .spawn(move || {
            match run_usb_dock_session(
                udid,
                device_name,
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
            worker_busy.store(false, Ordering::SeqCst);
        })
        .ok();
    if jh.is_none() {
        busy_flag.store(false, Ordering::SeqCst);
    }
    jh
}

/// Runs automatic zero-reboot Composite Parent driver installation for `pid` in a blocking task.
async fn run_driver_install_flow(
    pid: u16,
    device_name: String,
    driver_busy: Arc<AtomicBool>,
    event_tx: Sender<BackendEvent>,
    frames: Arc<FrameStore>,
) {
    if driver_busy.swap(true, Ordering::SeqCst) {
        return;
    }

    let _ = event_tx.send(BackendEvent::DriverInstalling {
        device_name: device_name.clone(),
    });
    let _ = event_tx.send(BackendEvent::StatusMessage(format!(
        "Menginstal driver USB otomatis ({device_name}) tanpa restart..."
    )));
    frames.request_repaint();

    let dev_name_clone = device_name.clone();
    let install_res = tokio::task::spawn_blocking(move || {
        auto_install_composite_parent_driver(pid, &dev_name_clone)
    })
    .await;

    driver_busy.store(false, Ordering::SeqCst);

    match install_res {
        Ok(Ok(())) => {
            info!("Auto-install driver USB berhasil untuk {device_name} (PID=0x{pid:04X})");
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: true,
                message: format!("Driver {device_name} terpasang otomatis! Menyambungkan..."),
            });
        }
        Ok(Err(e)) => {
            warn!("Auto-install driver USB gagal untuk {device_name}: {e:#}");
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: false,
                message: format!("{e}"),
            });
        }
        Err(e) => {
            let _ = event_tx.send(BackendEvent::DriverInstallFinished {
                ok: false,
                message: format!("Proses instalasi driver terhenti: {e}"),
            });
        }
    }
    frames.request_repaint();
}

async fn backend_loop(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_airplay_name: String,
    airplay_enabled: bool,
    initial_dock_auto_trim_bars: bool,
    cmd_rx: Receiver<BackendCommand>,
    event_tx: Sender<BackendEvent>,
) {
    let usb_session_busy = Arc::new(AtomicBool::new(false));
    let driver_install_busy = Arc::new(AtomicBool::new(false));
    let known_names: Arc<parking_lot::Mutex<HashMap<String, String>>> =
        Arc::new(parking_lot::Mutex::new(HashMap::new()));

    // 1. Background USB Dock & Automatic Zero-Reboot Driver Scanner
    //    Paused completely during active USB mirroring so streams stay 100% glitch-free!
    let poll_events = event_tx.clone();
    let poll_frames = Arc::clone(&frames);
    let poll_busy = Arc::clone(&usb_session_busy);
    let poll_drv_busy = Arc::clone(&driver_install_busy);
    let poll_names = Arc::clone(&known_names);
    tokio::spawn(async move {
        let mut attempted_driver_pids: HashSet<u16> = HashSet::new();
        let mut last_sig: Vec<(String, bool)> = Vec::new();
        let mut first_scan = true;

        loop {
            if !poll_busy.load(Ordering::Relaxed) && !poll_drv_busy.load(Ordering::Relaxed) {
                let parents = tokio::task::spawn_blocking(scan_apple_composite_parents)
                    .await
                    .unwrap_or_default();

                // Reset retry guard for any device that was unplugged
                let present_pids: HashSet<u16> = parents.iter().map(|p| p.pid).collect();
                attempted_driver_pids.retain(|pid| present_pids.contains(pid));

                // Automatically install exact libusb-win32 Composite Parent driver for ANY new
                // Apple device (e.g. iPad or new iPhone) without reboot!
                if let Some(pending) = parents
                    .iter()
                    .find(|p| p.needs_driver_install() && !attempted_driver_pids.contains(&p.pid))
                {
                    attempted_driver_pids.insert(pending.pid);
                    info!(
                        "Perangkat Apple baru terdeteksi pada driver '{}' ({}, instance={}, PID=0x{:04X}) -> memulai auto-install driver Composite Parent...",
                        pending.current_service,
                        pending.composite_name,
                        pending.instance_id,
                        pending.pid
                    );
                    run_driver_install_flow(
                        pending.pid,
                        pending.composite_name.clone(),
                        Arc::clone(&poll_drv_busy),
                        poll_events.clone(),
                        Arc::clone(&poll_frames),
                    )
                    .await;
                    // Force immediate UI refresh on next iteration
                    last_sig.clear();
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    continue;
                }

                // Discover ready libusb0 Dock Connector devices
                let mut devices = tokio::task::spawn_blocking(discover_dock_usb_devices_fallback)
                    .await
                    .unwrap_or_default();

                // Append any Apple devices still waiting for driver install (e.g. if user canceled UAC)
                for p in &parents {
                    if p.needs_driver_install() {
                        let clean_name = p
                            .composite_name
                            .strip_suffix(" (Composite Parent)")
                            .unwrap_or(&p.composite_name)
                            .to_string();
                        let dev_id = if !p.serial.is_empty() {
                            p.serial.clone()
                        } else {
                            format!("USB-05AC-{:04X}", p.pid)
                        };
                        if !devices.iter().any(|d| d.id == dev_id) {
                            devices.push(DiscoveredDevice {
                                id: dev_id,
                                name: clean_name,
                                model: format!("{} • Perlu Driver USB Dock", p.composite_name),
                                ios_version: "Driver Belum Aktif".to_string(),
                                transport: ConnectionTransport::Usb,
                                paired: false,
                                needs_driver_install: true,
                                usb_pid: Some(p.pid),
                            });
                        }
                    }
                }

                {
                    let mut nm = poll_names.lock();
                    for d in &devices {
                        nm.insert(d.id.clone(), d.name.clone());
                    }
                }

                let sig: Vec<(String, bool)> = devices
                    .iter()
                    .map(|d| (d.id.clone(), d.needs_driver_install))
                    .collect();
                if first_scan || sig != last_sig {
                    first_scan = false;
                    last_sig = sig;
                    let _ = poll_events.send(BackendEvent::DevicesUpdated(devices));
                    poll_frames.request_repaint();
                }
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    });

    // 2. Background Wi-Fi AirPlay receiver (optional fallback when no USB cable is plugged)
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

    let mut active_stop: Option<Arc<AtomicBool>> = None;
    let mut active_input_tx: Option<Sender<InputCommand>> = None;
    let mut active_usb_join: Option<std::thread::JoinHandle<()>> = None;
    let mut dock_auto_trim_bars: bool = initial_dock_auto_trim_bars;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BackendCommand::ConnectUsb(udid) => {
                    stop_active(
                        &mut active_stop,
                        &mut active_input_tx,
                        &mut active_usb_join,
                        &usb_session_busy,
                        &frames,
                    )
                    .await;
                    let dev_name = known_names
                        .lock()
                        .get(&udid)
                        .cloned()
                        .unwrap_or_else(|| "iPhone".to_string());
                    let stop = Arc::new(AtomicBool::new(false));
                    let (in_tx, in_rx) = unbounded::<InputCommand>();
                    active_stop = Some(Arc::clone(&stop));
                    active_input_tx = Some(in_tx);

                    active_usb_join = spawn_usb_dock_worker(
                        udid,
                        dev_name,
                        dock_auto_trim_bars,
                        Arc::clone(&frames),
                        Arc::clone(&audio),
                        in_rx,
                        event_tx.clone(),
                        stop,
                        Arc::clone(&usb_session_busy),
                    );
                }
                BackendCommand::InstallUsbDriver { pid, device_name } => {
                    let drv_busy = Arc::clone(&driver_install_busy);
                    let ev_tx = event_tx.clone();
                    let fr = Arc::clone(&frames);
                    tokio::spawn(async move {
                        run_driver_install_flow(pid, device_name, drv_busy, ev_tx, fr).await;
                    });
                }
                BackendCommand::SetAutoTrimBars(enabled) => {
                    dock_auto_trim_bars = enabled;
                    if let Some(tx) = &active_input_tx {
                        let _ = tx.send(InputCommand::SetAutoTrimBars(enabled));
                    }
                }
                BackendCommand::Disconnect => {
                    stop_active(
                        &mut active_stop,
                        &mut active_input_tx,
                        &mut active_usb_join,
                        &usb_session_busy,
                        &frames,
                    )
                    .await;
                    audio.flush();
                    let _ = event_tx.send(BackendEvent::Disconnected);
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

async fn stop_active(
    active_stop: &mut Option<Arc<AtomicBool>>,
    active_input_tx: &mut Option<Sender<InputCommand>>,
    active_usb_join: &mut Option<std::thread::JoinHandle<()>>,
    usb_session_busy: &Arc<AtomicBool>,
    frames: &Arc<FrameStore>,
) {
    if let Some(flag) = active_stop.take() {
        flag.store(true, Ordering::SeqCst);
    }
    *active_input_tx = None;
    if let Some(jh) = active_usb_join.take() {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = jh.join();
        })
        .await;
    }
    usb_session_busy.store(false, Ordering::SeqCst);
    frames.clear();
}
