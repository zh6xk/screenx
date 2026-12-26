# ScreenX

License: MIT | Platform: Windows 10 & 11

Fast, lightweight native Rust wired USB screen mirroring for Windows 10 & 11 (iOS, iPadOS & Android AOA 2.0).

## Download

- Latest PC installer & releases: see the GitHub Releases page for `zh6xk/screenx`.
- Companion APK (Android 10+ / API 29+): published on GitHub Releases (`android-v*` / release assets).

## Features

1. **Wired USB Mirroring (iOS, iPadOS & Android)**: Low-latency USB pipelines without relying on Wi-Fi.
2. **Android AOA 2.0 Companion**: Accessory-mode mirroring without requiring ADB or USB Debugging.
3. **Native Direct3D 11 Rendering**: Lightweight Rust Win32 + Direct3D 11 host.
4. **In-Process FFmpeg Decoding**: Dynamic loading of bundled LGPL v3 shared libraries (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`).
5. **Recording & Virtual Output**: MP4 recording, instant replay, and virtual camera/audio support.
6. **In-App Update Checker**: Checks GitHub Releases and requires SHA-256 checksum verification.

## Quick Start

- **iOS / iPadOS**: Connect via USB to Windows 10/11, install `libusb-win32` if prompted by ScreenX, and trust the connection on the device.
- **Android**: Connect via USB, install the ScreenX Android companion APK, and follow the on-screen prompt.

## Driver Certificate & Security

- ScreenX uses `libusb-win32` for wired USB access on Windows. Driver package signing/certificate handling in `src/usb_driver.rs` requires administrator privileges when installing machine-level driver trust stores; review `docs/SECURITY_AUDIT.md` and `THIRD_PARTY_NOTICES.md` before deploying in managed environments.

## Build

```powershell
cargo build --release
```

For installer packaging and architecture details, see `scripts/build-installer.ps1` and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## License

Licensed under the [MIT License](LICENSE). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for LGPL v3 / third-party notices and source availability.

> **Disclaimer:** ScreenX is an independent open-source project and is **not** affiliated with, endorsed by, sponsored by, or officially connected with **Apple Inc.** or **Google LLC**.
