# ScreenX Architecture

Technical reference for ScreenX (Windows 10/11 native Rust desktop app + Android companion app).

## Overview

- **Desktop App (`src/`)**: Native Rust using Win32 + Direct3D 11 Flip Model rendering (`egui` UI host), wired USB dock/AOA pipelines, in-process LGPL v3 FFmpeg shared decoding (`avcodec-61.dll`, `avutil-59.dll`, `swresample-59.dll`), WASAPI audio playback, recording/replay, and virtual camera/audio output.
- **Android Companion (`android/`)**: Zero-AndroidX Kotlin app (`minSdk 29`, `targetSdk 35`, `v0.3.0`) using `MediaProjection` + `AudioPlaybackCapture` over AOA 2.0 `SXAM` framing with dynamic rotation surface swap and manual update checks.
- **Driver Layer**: `libusb-win32` (`assets/libusb0/`) for zero-reboot Windows USB access where applicable.

## Core Modules

- `src/main.rs`: Application entry point, module wiring, and lifecycle.
- `src/usb_dock.rs` & `src/usb_driver.rs`: USB enumeration, dock protocol handling, and driver integration.
- `src/usb_aoa.rs`: Android Open Accessory 2.0 handshake and `SXAM` stream ingestion.
- `src/airplay.rs`: AirPlay / pairing / session crypto handling.
- `src/render_engine.rs` & `src/d3d11_ui_host.rs`: Direct3D 11 swapchain presentation and UI hosting.
- `src/avcodec_dec.rs` & `src/video.rs`: Dynamic `avcodec` loading, hardware/software decode paths, and frame handling.
- `src/audio.rs`, `src/recorder.rs`, `src/vcam.rs`, `src/ocr.rs`, `src/updater.rs`: Audio output, MP4/replay recording, virtual camera/audio, OCR, and GitHub Releases updater.

## Packaging & Security Audits

- Installer definition: `installer/ScreenX.iss` and `scripts/build-installer.ps1`.
- Audit notes: `docs/AUDIT.md` and `docs/SECURITY_AUDIT.md`.
- Third-party notices: `THIRD_PARTY_NOTICES.md`.
