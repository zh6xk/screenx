# ScreenX

**Fast, ultra-lightweight native Rust iOS, iPadOS & Android (AOA 2.0) wired USB screen mirroring for Windows 10 & 11.**

No Electron. No WebView2. No OpenGL/wgpu bloat. No ADB or USB Debugging on Android. Pure native Rust Win32 + Direct3D 11 Flip Model rendering, bundled LGPL v3 in-process video decoding, and 48 kHz lossless USB audio.

---

## iOS vs. Android at a Glance

| Feature | iOS & iPadOS (USB Dock) | Android (AOA 2.0) |
| --- | --- | --- |
| **Connection** | Wired USB Dock Connector (no Wi-Fi) | Wired USB via Android Open Accessory 2.0 (no Wi-Fi) |
| **Developer Mode / Debugging** | Not required | **Not required** (USB Debugging & Developer Options stay **OFF**) |
| **Companion App** | None needed | **ScreenX Android** (`ScreenX-Android-0.3.0.apk`, Android 10+ / API 29+) |
| **Windows USB Driver** | Auto-installed zero-reboot `libusb-win32` | Auto-installed zero-reboot `libusb-win32` (device + AOA PID) |
| **Video Stream** | Native Retina **HEVC 4:4:4 (`hvc1`)** default (toggleable to H.264 4:4:4) | Annex-B **H.264** default (HEVC fallback), 60 fps target (30 fps fallback), 20 Mbps default (4–60 Mbps) |
| **Audio Stream** | 48 kHz lossless USB audio | 48 kHz stereo `s16le` PCM internal game/media audio (`AudioPlaybackCapture`) |
| **Auto-Rotation** | Dynamic portrait ↔ landscape | Dynamic portrait ↔ landscape via `VirtualDisplay` surface swap (audio & capture stay alive) |
| **Extra Platform Feature** | Apple USB Fast Charge (`Ctrl+Shift+F`) | Zero-AndroidX lightweight APK with manual update banner & built-in `Log` viewer |

---

## Features (v0.0.18)

### Android AOA 2.0 Mirroring (New in v0.0.18)
- **Zero USB Debugging / No ADB**: Plug in an Android 10+ phone or tablet with Developer Options and USB Debugging turned **OFF**. ScreenX sends the standard AOA 2.0 control handshake (`51` `GET_PROTOCOL` → `52` `SEND_STRING` → `53` `START`), switches the device into Accessory Mode (`18D1:2D00/2D01/2D04/2D05`), and automatically launches the companion app.
- **Automatic Zero-Reboot `libusb-win32` Driver Setup**: Supports both regular Android USB VIDs and AOA Accessory PIDs out of the box without rebooting Windows.
  - Known OEM Vendor IDs include **Google / Pixel / Nexus**, **Samsung**, **Xiaomi / Redmi / POCO**, **OPPO / Realme / OnePlus**, **Vivo / iQOO**, **Huawei / Honor**, **Motorola**, **Sony**, **LG**, **ASUS**, **HTC**, **MediaTek / Infinix / Tecno / Itel**, **Unisoc / Spreadtrum**, **Nothing**, **Lenovo**, **ZUK**, **Meizu**, **ZTE / Nubia**, and **Sharp**.
- **Seamless Dynamic Rotation (Portrait ↔ Landscape)**: Reuses the active `VirtualDisplay` via `setSurface()` + `resize()` when rotating into landscape games (triggered by `DisplayManager.DisplayListener` + `onConfigurationChanged` with 180 ms debounce), keeping `MediaProjection` and `AudioRecord` active with zero black bars. Includes a single-encoder fallback path for devices limited to one active hardware encoder instance and automatically refreshes the PC decoder when codec config changes.
- **Compact `SXAM` Framing & 48 kHz Internal Audio**: Streams Annex-B H.264/HEVC video (decoded via ScreenX's in-process `avcodec` with `D3D11VA`) and 48 kHz stereo `s16le` PCM game/system audio (played via native WASAPI) over the same USB bulk pipe with pre-allocated reusable buffers.
- **Lightweight Companion APK (`v0.3.0`)**: Zero AndroidX/Jetpack dependencies (`minSdk 29`, `targetSdk 35`), Plug & Play minimal dark UI, hardware encoder alignment/resolution/codec fallback, built-in `Log` crash viewer, and manual GitHub Releases update notification banner + **`Cek Update`** link (no auto-download).

### iOS & iPadOS Mirroring
- **Native Retina HEVC 4:4:4 (`hvc1` / H.265) Enabled by Default**:
  - Negotiates `HEVCDecoderSupports444: true` + `H264DecoderSupports444: true` + `Stevenote: true` (`DisplaySize=4096×4096`, `Valeria=false`) by default — verified on iPhone 14 Pro (`iOS 27.2.1`) to deliver native `1179×2556` **HEVC Main 4:4:4 RExt (`I444`)** at ~58.4 fps decode with ~35–50% better fast-motion sharpness per Mbps than H.264 4:4:4.
  - Includes a one-click **HEVC 4:4:4 (Sharp / H.265)** toggle in **Settings → Video** (all 7 languages) to switch back to H.264 4:4:4 anytime.
- **Apple USB Fast Charge (`Ctrl+Shift+F`)**:
  - Built-in Apple USB Extra-Current handshake (`0x40 / 0x6400`) unlocks high-current USB charging while gaming & mirroring (or while plugged in on the Home screen), with live ON/OFF toggling from the Home card, Settings, or System Tray.
- **Consistent Plug-In Bitrate & Fast USB Handshake**:
  - Pre-allocates the 16×64 KB async URB ring and warms `avcodec-61.dll` before Phase 1 handshake reads (reusing `buffers[0]` to save 64 KB RAM and avoid stalls right after `SYNC_CVRP`).
  - Syncs warm-adopted `CFG=5` USB Fast Charge before Phase 1 handshake reads and runs the USB Dock ingest thread at `THREAD_PRIORITY_ABOVE_NORMAL` so `ASYN_NEED` replies stay deterministic under background load.
  - Reclaims temporary CPU RGBA/OCR caches (`FrameStore::clear_rgba_cache()`), drops the 64 KB handshake buffer after Phase 1, and logs `ASYN_NEED` write failures plus periodic 15s stream bitrate/FPS stats to `session.log`.

### Shared Engine & Desktop Features
- **Silk-Smooth 60 FPS Pacing (144 Hz / Intel UHD Ready)**:
  - Triple-buffered **Direct3D 11 Flip Discard** swapchain (`BufferCount = 3`, fallback `2`) with `SetMaximumFrameLatency(1)`, `ID3D11Multithread::SetMultithreadProtected(true)`, and releasing `ctx_lock` before `Present()` so 1 Hz HUD repaints never stall video flips.
  - 3-slot micro-jitter pacing queue in `NativeSmooth` mode (`LowLatency`/`Off` stay strictly 0-queue mailbox), `2.8 ms` `NativeVSyncPacer` wake lead time, Catmull-Rom luma / linear chroma 7-tap shader, `FF_THREAD_FRAME` scaled to 4 workers for HEVC 4:4:4 on ≥8-thread CPUs, and 15-second `Stage present stats` (`fps` + `q_drops`) logging.
- **Pure Rust Win32 + Direct3D 11 Architecture (Wired USB Only)**:
  - Custom native Win32 + Direct3D 11 `egui` UI host with pre-compiled DXBC shaders — zero `wgpu`, zero OpenGL overhead, zero `d3dcompiler_47.dll`, and **~6 MB idle RAM**.
  - Wireless Wi-Fi AirPlay / mDNS broadcasting removed; internal loopback listeners bind strictly to `127.0.0.1`.
  - Instant software USB hub port cycle (`IOCTL_USB_HUB_CYCLE_PORT` + `CM_Reenumerate_DevNode`) after driver install so devices connect immediately without unplugging the cable.
- **Fresh Blue UI, Accordion Settings & Multi-Language Support**:
  - **Midnight Sapphire** (Dark) & **Ice-Blue** (Light) themes with collapsible single-open **Settings** accordions (**Devices**, **Video**, **Audio & Recording**, **Appearance**, **System**) and a **Show All / Single** pill toggle.
  - Smooth native window dragging/resizing via `GetCursorPos` + `PostMessageW`, flicker-free live decoder switching, and 7 languages: **English** (default), **Bahasa Indonesia**, **Español**, **Français**, **Deutsch**, **Português**, and **Tiếng Việt**.
- **Lightweight GPU Image Filters (D3D11 Pixel Shader)**:
  - Real-time halo-free luma **Sharpness**, **Brightness**, and smart **Vibrance** sliders executed directly in the pre-compiled pixel shader (0% CPU, 0 MB extra RAM) with one-click Reset.
- **Recording, Instant Replay (`Ctrl+Shift+S`) & Live Audio Routing**:
  - Bounded 4-slot FIFO MP4 recording (`16.667 ms` pop cadence to prevent duplicate-frame stutter) with **Balanced / High / Ultra** quality presets and **Auto GPU / NVIDIA NVENC / Intel QSV / AMD AMF / CPU x264** encoder selection, plus custom output folder.
  - Zero-CPU compressed H.264/HEVC + 48 kHz LPCM **Instant Replay** ring buffer (`15s` / `30s` / `60s`, 0 MB RAM when OFF).
  - Hot-swap 48 kHz lossless WASAPI audio output between Speakers, Headsets, USB DACs, or Virtual Cables without interrupting mirroring.
- **Borderless PiP (`Ctrl+Shift+P`), Multi-Device & System Tray**:
  - Always-on-Top borderless Picture-in-Picture with aspect-ratio snapping, drag-anywhere movement, and hover exit pill.
  - Switch between multiple plugged-in devices live or launch simultaneous side-by-side windows (`screenx.exe --device <UDID>`).
  - Minimize/Close to System Tray (`Shell_NotifyIconW`) with quick actions and automatic window restore on USB plug-in.
- **One-Click In-App Self-Updater (PC)**:
  - Click **Update** in ScreenX (Home banner or **Settings → System**) to download updates over HTTPS (`winhttp.dll`) with live `%` / MB progress, streaming SHA-256 verification, silent in-place upgrade, and automatic relaunch.
- **Standalone Clean-PC Bundle & Utilities**:
  - Bundles official **FFmpeg 7.1.5 LGPL v3** shared decoder DLLs (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`) and signed zero-reboot `libusb-win32 1.2.6.0` binaries — no iTunes, 3uTools, or ADB required.
  - **Screen OCR (`Ctrl+Shift+O`)**: Native Windows WinRT `OcrEngine` text detection & one-click copy.
  - **Virtual Camera & Virtual Audio (`Ctrl+Shift+V`)**: Pure Rust DirectShow bridge (`ScreenX Virtual Camera` & `ScreenX Virtual Audio`) for OBS Studio and Discord.

---

## Installation

### 1. Windows PC App (Required for both iOS & Android)
1. Download **`ScreenX-Setup-0.0.18-x64.exe`** from the [Releases](https://github.com/zh6xk/screenx/releases) page.
2. Run the setup wizard (per-user or all-users install with Start Menu shortcut and clean uninstaller).
3. Launch **ScreenX**.

### 2. Connect an iPhone or iPad (iOS / iPadOS)
1. Plug in your iPhone or iPad via USB.
2. On first connection, ScreenX automatically configures the signed `libusb-win32` USB driver (no reboot, no iTunes required) and prompts to Trust the computer if needed.
3. Mirroring starts automatically.

### 3. Connect an Android Phone or Tablet (AOA 2.0, No USB Debugging)
1. Download and install **`ScreenX-Android-0.3.0.apk`** from the [Releases](https://github.com/zh6xk/screenx/releases) page (requires **Android 10 / API 29 or newer**).
2. Keep **Developer Options / USB Debugging OFF**.
3. Plug your Android device into the PC via USB while ScreenX is running.
4. On first connection, ScreenX automatically installs the zero-reboot `libusb-win32` driver for your device and switches it to AOA Accessory Mode, launching the **ScreenX** Android app automatically.
5. Approve the USB accessory, screen capture, and audio recording prompts on the phone. Future plug-ins reconnect straight into mirroring.

### Optional Prerequisites
- **FFmpeg CLI** (optional — only needed for built-in MP4 screen recording; live mirroring for both iOS and Android works out of the box with the bundled LGPL decoder DLLs):
  ```powershell
  winget install Gyan.FFmpeg
  ```

---

## Building from Source

### Windows PC App
Requires **Windows 10/11 (x64)** and **Rust** (Edition 2024).

```powershell
cargo build --release
.\target\release\screenx.exe
```

#### Optional Virtual Camera DLL
```powershell
cargo build --release --manifest-path vcam_dll\Cargo.toml
Copy-Item .\vcam_dll\target\release\screenx_vcam.dll .\target\release\screenx_vcam.dll
```

#### Windows Setup Installer (`.exe`)
Requires [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`):
```powershell
.\scripts\build-installer.ps1
```
The script automatically downloads & SHA-256 verifies the official FFmpeg 7.1.5 LGPL v3 shared DLLs and builds `dist\ScreenX-Setup-0.0.18-x64.exe` with its `.sha256` checksum.

### Android Companion APK (`android/`)
Requires **JDK 17**, **Android SDK (API 35)**, and **Gradle 8.10.2**:
```powershell
cd android
gradle assembleDebug --no-daemon
```
The APK is output to `android\app\build\outputs\apk\debug\app-debug.apk`. You can also build and publish releases via GitHub Actions (`.github/workflows/build-android-apk.yml`) using `workflow_dispatch` or by pushing an `android-v*` tag.

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+R` | Start / stop MP4 screen recording |
| `Ctrl+Shift+S` | Save Instant Replay clip (15s / 30s / 60s) |
| `Ctrl+Shift+P` | Toggle Borderless PiP (Always-on-Top floating corner) |
| `Ctrl+Shift+O` | Scan mirrored screen text with Windows OCR |
| `Ctrl+Shift+V` | Toggle Virtual Camera & Virtual Audio (OBS / Discord) |
| `Ctrl+Shift+F` | Toggle Apple USB Fast Charge (iOS / iPadOS) |
| `Ctrl+,` | Toggle Settings inspector |
| `F11` | Toggle fullscreen |
| `Esc` | Exit fullscreen, Borderless PiP, or close Settings / OCR panel |

---

## License

ScreenX (including the Windows desktop app and Android companion app) is open-source software licensed under the **[MIT License](LICENSE)**.

> **Third-Party Notices**:
> - Bundled `libusb-win32` driver binaries under `assets/libusb0/` are distributed under the GNU Lesser General Public License v2.1 (LGPL v3).
> - Bundled FFmpeg 7.1.5 shared decoder libraries (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`) are official BtbN LGPL v3 builds distributed under the GNU Lesser General Public License v2.1 (`FFMPEG-LICENSE.txt`).
> **Disclaimer:** ScreenX is an independent open-source project and is **not** affiliated with, endorsed by, sponsored by, or officially connected with **Apple Inc.** or **Google LLC**. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for third-party licenses and LGPL source availability.
