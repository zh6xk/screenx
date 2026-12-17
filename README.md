# ScreenX

**Fast, ultra-lightweight native Rust iPhone & iPad USB Dock Connector screen mirroring for Windows 10 & 11.**

No Electron. No WebView2. Pure native Rust, Direct3D 11 Flip Model rendering, and 48 kHz lossless audio.

---

## Features (v0.0.3)

- **Pure USB Dock Connector Mirroring**:
  - Plug-and-play wired mirroring for iOS & iPadOS over Apple's native USB Dock Connector protocol (`APValeria` USB CDC-NCM DirectLink + legacy `0xFF/0x2A` support) with zero purple Developer Mode indicator.
  - Built-in zero-reboot `libusb-win32` Composite Parent driver setup — no manual driver hunting required.
- **Direct3D 11 Flip Model + Native Hardware VSync**:
  - Dedicated child-HWND **Direct3D 11** Flip Model renderer with DWM VBlank PLL pacing, MMCSS multimedia thread scheduling, and HLSL 5.0 Catmull-Rom bicubic scaling.
  - Hardware-accelerated in-process video decoding (`D3D11VA` / `avcodec`) with zero-copy GPU texture uploads, plus selectable `D3D11` / `D3D9` / `OpenGL` engines and `BT.601` / `BT.709` color space switching.
- **Zero Black Bars & Clean Desktop UI**:
  - Adaptive device-aspect window sizing automatically matches portrait, landscape, and rotated iPhone/iPad ratios with zero pillarbox or letterbox bars.
  - Minimal macOS-inspired Dark & Light interface with stream telemetry (FPS/bitrate) hidden by default and toggleable in Settings.
- **48 kHz Lossless Stereo Audio**:
  - Native Windows **WASAPI** (`cpal`) playback at 48 kHz stereo with live volume and mute controls.
- **MP4 Screen Recording (`Ctrl+R`)**:
  - Record mirrored video and audio directly to `%USERPROFILE%\Videos\ScreenX` in playable `.mp4` format (H.264 + AAC) with selectable iPhone audio or microphone input.
- **Built-in Utilities**:
  - **Screen OCR (`Ctrl+Shift+O`)**: Native Windows WinRT `OcrEngine` text detection & one-click copy directly from the mirrored screen.
  - **Virtual Camera & Virtual Audio (`Ctrl+Shift+V`)**: Lightweight DirectShow bridge (`ScreenX Virtual Camera` & `ScreenX Virtual Audio`) for OBS Studio and Discord.

---

## Installation

### Windows Installer (Recommended)
1. Download **`ScreenX-Setup-0.0.3-x64.exe`** from the [Releases](https://github.com/zh6xk/screenx/releases) page.
2. Run the setup wizard (installs cleanly per-user or for all users with Start Menu shortcut and clean uninstaller).
3. Launch **ScreenX** and connect your iPhone or iPad via USB.

### Optional Prerequisites
- **FFmpeg** (recommended for hardware/in-process HEVC decoding & MP4 screen recording):
  ```powershell
  winget install Gyan.FFmpeg
  ```
- **USB Driver**: ScreenX automatically configures the signed `libusb-win32` USB driver on first device connection (no reboot required).

---

## Building from Source

Requires **Windows 10/11 (x64)** and **Rust** (Edition 2024).

### Build & Run
```powershell
cargo build --release
.\target\release\screenx.exe
```

### Build Optional Virtual Camera DLL
```powershell
cargo build --release --manifest-path vcam_dll\Cargo.toml
Copy-Item .\vcam_dll\target\release\screenx_vcam.dll .\target\release\screenx_vcam.dll
```

### Build Windows Setup Installer (`.exe`)
Requires [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`):
```powershell
.\scripts\build-installer.ps1
```
The compiled installer and its SHA-256 checksum are written to `dist\ScreenX-Setup-0.0.3-x64.exe`.

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+R` | Start / stop MP4 screen recording (`Videos\ScreenX`) |
| `Ctrl+Shift+O` | Scan mirrored screen text with Windows OCR |
| `Ctrl+Shift+V` | Toggle Virtual Camera & Virtual Audio (OBS / Discord) |
| `F11` | Toggle fullscreen |
| `Esc` | Exit fullscreen or close OCR overlay |

---

## License

ScreenX is open-source software licensed under the **[MIT License](LICENSE)**.

> **Third-Party Notice**: Bundled `libusb-win32` driver binaries under `assets/libusb0/` are distributed under the GNU Lesser General Public License v2.1 (LGPL-2.1).
