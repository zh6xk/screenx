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
5. **Recording, Live Streaming & Virtual Output**: MP4 recording, instant replay, multi-RTMP live streaming (YouTube, TikTok, Twitch, Kick, Facebook, Custom) with unified Live Chat, and virtual camera/audio support.
6. **In-App Update Checker**: Checks GitHub Releases and requires SHA-256 checksum verification.

## Quick Start

- **iOS / iPadOS**: Connect via USB to Windows 10/11, install `libusb-win32` if prompted by ScreenX, and trust the connection on the device.
- **Android**: Connect via USB, install the ScreenX Android companion APK, and follow the on-screen prompt.

## USB Charging While Mirroring (Android & iOS)

- **iOS / iPadOS**: ScreenX includes a **USB Fast Charge** toggle that sends Apple's vendor USB power request (`0x40`) to raise charge current on supported ports.
- **Android (AOA 2.0)**: Android does not expose a software fast-charge command over AOA 2.0; charging speed depends entirely on the PC's USB port hardware and cable negotiation:

| Connection Type | Typical Charging Power | Notes |
| --- | --- | --- |
| Standard PC USB-A (USB 2.0 / 3.0 data port) | **2.5 W – 4.5 W** (`5V / 0.5A – 0.9A`) | Battery may still drain slowly during heavy 60 fps gaming |
| PC USB-A Charging Port (BC 1.2 / lightning icon) | **Up to 7.5 W** (`5V / 1.5A`) | Usually holds battery steady during lighter usage |
| PC USB-C (USB-C to USB-C cable) | **7.5 W – 15 W** (`5V / 1.5A – 3A`) | Best direct-cable option to keep battery stable while gaming |
| USB-C Hub with **PD Passthrough** + wall charger | **20 W – 45 W+** (per phone & charger PD) | Plug wall charger into the hub's PD-in port for full fast charging while mirroring data to PC |

## TikTok LIVE Setup (Apply for Stream Access)

TikTok requires PC streaming approval before third-party apps can generate an RTMP stream key. ScreenX uses the official Streamlabs TikTok integration (no Streamlabs Desktop install required):

1. **Link TikTok to Streamlabs**: Open [Streamlabs Platform Settings](https://streamlabs.com/dashboard#/settings/account-settings/platforms) and connect your TikTok account.
2. **Apply for TikTok LIVE PC Access**: While logged into TikTok in your browser, submit the official [TikTok × Streamlabs LIVE Access Application](https://www.tiktok.com/falcon/live_g/live_access_pc_apply/intro/index.html?id=GL6399433079641606942&lang=en-US).
3. **Check Approval Status**: View your review result on the [TikTok LIVE Access Status Page](https://www.tiktok.com/falcon/live_g/live_access_pc_apply/result/index.html?id=GL6399433079641606942). Approval is decided solely by TikTok (see [Streamlabs' TikTok LIVE Guide](https://streamlabs.com/content-hub/post/how-to-go-live-on-tiktok); TikTok requires at least 50% gaming content to keep third-party access).
4. **Connect in ScreenX**:
   - Open **Settings → Live Stream** and enable **TikTok Live**.
   - Click **Load Web** to sign in via browser (or **Load PC** if Streamlabs Desktop is already installed), then click **Verify**.
   - Once verified (`Live: Yes`), set your **Title** and **Game**, then click **Start Live** — ScreenX automatically fetches a fresh RTMP URL & Stream Key and closes the room when you stop.

> **Tip:** If your account already has a manual TikTok RTMP URL & Stream Key (e.g., via agency or LIVE Center), you can paste them directly into **URL** and **Key** and leave the Streamlabs token empty.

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
