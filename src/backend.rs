use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use tracing::info;

use crate::airplay::run_airplay_receiver;
use crate::audio::AudioPlayer;
use crate::state::{
    BackendChannels, BackendCommand, BackendEvent, ConnectionTransport, FrameStore, InputCommand,
};
use crate::usb::{discover_usb_devices, run_usb_session};
use crate::video::spawn_demo_stream;

/// Spawns the async background orchestrator that manages USB discovery, USB mirroring,
/// the Wi-Fi AirPlay receiver, and the 60fps interactive preview.
pub fn start_backend(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_airplay_name: String,
    airplay_enabled: bool,
    initial_bitrate_mbps: u32,
    initial_remote_control: bool,
) -> BackendChannels {
    let (cmd_tx, cmd_rx) = unbounded::<BackendCommand>();
    let (event_tx, event_rx) = unbounded::<BackendEvent>();

    std::thread::Builder::new()
        .name("screenx-backend".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("Failed to start Tokio runtime");

            rt.block_on(backend_loop(
                frames,
                audio,
                initial_airplay_name,
                airplay_enabled,
                initial_bitrate_mbps,
                initial_remote_control,
                cmd_rx,
                event_tx,
            ));
        })
        .expect("Failed to spawn backend thread");

    BackendChannels { cmd_tx, event_rx }
}

async fn backend_loop(
    frames: Arc<FrameStore>,
    audio: Arc<AudioPlayer>,
    initial_airplay_name: String,
    airplay_enabled: bool,
    initial_bitrate_mbps: u32,
    initial_remote_control: bool,
    cmd_rx: Receiver<BackendCommand>,
    event_tx: Sender<BackendEvent>,
) {
    // 1. Periodic USB device poller
    let poll_events = event_tx.clone();
    tokio::spawn(async move {
        loop {
            let devices = discover_usb_devices().await;
            let _ = poll_events.send(BackendEvent::DevicesUpdated(devices));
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
    let mut target_bitrate_mbps: u32 = initial_bitrate_mbps.clamp(6, 60);
    let mut remote_control_enabled: bool = initial_remote_control;

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                BackendCommand::ConnectUsb(udid) => {
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    active_usb_udid = Some(udid.clone());
                    let stop = Arc::new(AtomicBool::new(false));
                    let (in_tx, in_rx) = unbounded::<InputCommand>();
                    active_stop = Some(Arc::clone(&stop));
                    active_input_tx = Some(in_tx);

                    let f = Arc::clone(&frames);
                    let au = Arc::clone(&audio);
                    let ev = event_tx.clone();
                    let mbps = target_bitrate_mbps;
                    let hid_on = remote_control_enabled;
                    let rt_handle = tokio::runtime::Handle::current();
                    std::thread::Builder::new()
                        .name("usb-session".into())
                        .spawn(move || {
                            rt_handle.block_on(run_usb_session(
                                udid, f, au, mbps, hid_on, in_rx, ev, stop,
                            ));
                        })
                        .ok();
                }
                BackendCommand::SetBitrateMbps(mbps) => {
                    target_bitrate_mbps = mbps.clamp(6, 60);
                    // If a USB mirroring session is currently active, seamlessly re-negotiate at the new bitrate!
                    if let Some(udid) = active_usb_udid.clone() {
                        if active_stop.is_some() {
                            stop_active(&mut active_stop, &mut active_input_tx, &frames);
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            let stop = Arc::new(AtomicBool::new(false));
                            let (in_tx, in_rx) = unbounded::<InputCommand>();
                            active_stop = Some(Arc::clone(&stop));
                            active_input_tx = Some(in_tx);

                            let f = Arc::clone(&frames);
                            let au = Arc::clone(&audio);
                            let ev = event_tx.clone();
                            let new_mbps = target_bitrate_mbps;
                            let hid_on = remote_control_enabled;
                            let rt_handle = tokio::runtime::Handle::current();
                            std::thread::Builder::new()
                                .name("usb-session".into())
                                .spawn(move || {
                                    rt_handle.block_on(run_usb_session(
                                        udid, f, au, new_mbps, hid_on, in_rx, ev, stop,
                                    ));
                                })
                                .ok();
                        }
                    }
                }
                BackendCommand::SetRemoteControl(enabled) => {
                    remote_control_enabled = enabled;
                    if let Some(udid) = active_usb_udid.clone() {
                        if active_stop.is_some() {
                            stop_active(&mut active_stop, &mut active_input_tx, &frames);
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            let stop = Arc::new(AtomicBool::new(false));
                            let (in_tx, in_rx) = unbounded::<InputCommand>();
                            active_stop = Some(Arc::clone(&stop));
                            active_input_tx = Some(in_tx);

                            let f = Arc::clone(&frames);
                            let au = Arc::clone(&audio);
                            let ev = event_tx.clone();
                            let mbps = target_bitrate_mbps;
                            let hid_on = remote_control_enabled;
                            let rt_handle = tokio::runtime::Handle::current();
                            std::thread::Builder::new()
                                .name("usb-session".into())
                                .spawn(move || {
                                    rt_handle.block_on(run_usb_session(
                                        udid, f, au, mbps, hid_on, in_rx, ev, stop,
                                    ));
                                })
                                .ok();
                        }
                    }
                }
                BackendCommand::Disconnect => {
                    active_usb_udid = None;
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    audio.flush();
                    let _ = event_tx.send(BackendEvent::Disconnected);
                }
                BackendCommand::StartDemo => {
                    active_usb_udid = None;
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    let stop = Arc::new(AtomicBool::new(false));
                    active_stop = Some(Arc::clone(&stop));
                    spawn_demo_stream(Arc::clone(&frames), stop);
                    let _ = event_tx.send(BackendEvent::Connected {
                        device_name: "iPhone 16 Pro (Preview)".to_string(),
                        transport: ConnectionTransport::Demo,
                        control_capable: true,
                    });
                }
                BackendCommand::StopDemo => {
                    stop_active(&mut active_stop, &mut active_input_tx, &frames);
                    let _ = event_tx.send(BackendEvent::Disconnected);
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
