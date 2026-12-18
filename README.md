# ScreenX

**Fast, ultra-lightweight native Rust iPhone & iPad USB Dock Connector screen mirroring for Windows 10 & 11.**

No Electron. No WebView2. No OpenGL/wgpu bloat. Pure native Rust Win32 + Direct3D 11 Flip Model rendering, bundled LGPL-2.1 in-process video decoding, and 48 kHz lossless audio.

---

## Features (v0.0.7)

- **Pure Rust Win32 + Direct3D 11 Architecture**:
  - Custom native Win32 + Direct3D 11 `egui` UI host with pre-compiled DXBC shaders — zero `wgpu`, zero OpenGL driver overhead, zero `d3dcompiler_47.dll`, and **~6 MB idle RAM**.
  - Dedicated child-HWND **Direct3D 11 Flip Model** double-buffered video renderer with DWM VBlank PLL pacing, Native VSync, and Catmull-Rom bicubic scaling.
- **Apple USB Fast Charge (`Ctrl+Shift+F`)**:
  - Built-in Apple USB Extra-Current handshake (`0x40 / 0x6400`) unlocks high-current USB charging while gaming & mirroring (or while plugged in on the Home screen), with live ON/OFF toggling from the Home card or Settings.
- **Standalone Zero-Delay Mirroring on Clean PCs**:
  - Bundles official **FFmpeg 7.1.5 LGPL-2.1** shared decoder DLLs (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`) so fresh Windows 10/11 PCs get full zero-copy 3-thread 60fps native decoding right out of the box — no third-party mirroring software required.
  - Built-in zero-reboot `libusb-win32` Composite Parent driver setup with clean public-DER certificate installation — works on fresh PCs without iTunes or 3uTools.
- **Multi-Language UI (English Default)**:
  - Launches in **English** by default with instant 1-click switching to **Bahasa Indonesia**, **Español**, **Français**, **Deutsch**, **Português**, and **Tiếng Việt** from the Home card or **Settings → Appearance → Language**.
- **Zero Black Bars & Long-Session Stability**:
  - Adaptive aspect-ratio window sizing matches portrait, landscape, and rotated iPhone/iPad screens with zero black bars.
  - Self-healing USB heartbeat, 20-second lockdown keep-alive, 8-URB ring recovery, Windows keep-awake, and automatic mid-session reconnect keep streams running for hours without drops.
- **Zero-Delay MP4 Recording (`Ctrl+R`) & Custom Output Folder**:
  - Zero-copy planar YUV recording pipeline (`h264_nvenc` / `libx264` + AAC) adds 0 ms mirroring delay, with a native Explorer folder picker and one-click Open Folder in Settings.
- **48 kHz Lossless Stereo Audio & Built-in Utilities**:
  - Native Windows **WASAPI** (`cpal`) playback at 48 kHz stereo with live volume & mute controls.
  - **Screen OCR (`Ctrl+Shift+O`)**: Native Windows WinRT `OcrEngine` text detection & one-click copy.
  - **Virtual Camera & Virtual Audio (`Ctrl+Shift+V`)**: Pure Rust DirectShow bridge (`ScreenX Virtual Camera` & `ScreenX Virtual Audio`) for OBS Studio and Discord.

---

## Installation

### Windows Installer (Recommended)
1. Download **`ScreenX-Setup-0.0.7-x64.exe`** from the [Releases](https://github.com/zh6xk/screenx/releases) page.
2. Run the setup wizard (per-user or all-users install with Start Menu shortcut and clean uninstaller).
3. Launch **ScreenX** and plug in your iPhone or iPad via USB.

### Optional Prerequisites
- **FFmpeg CLI** (optional — only needed if you want to use built-in MP4 screen recording; live mirroring already works out of the box with the bundled LGPL decoder DLLs):
  ```powershell
  winget install Gyan.FFmpeg
  ```
- **USB Driver**: ScreenX automatically configures the signed `libusb-win32` USB driver on first device connection (no reboot, no iTunes required).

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
The script automatically downloads & SHA-256 verifies the official FFmpeg 7.1.5 LGPL-2.1 shared DLLs and builds `dist\ScreenX-Setup-0.0.7-x64.exe` with its `.sha256` checksum.

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+R` | Start / stop MP4 screen recording |
| `Ctrl+Shift+O` | Scan mirrored screen text with Windows OCR |
| `Ctrl+Shift+V` | Toggle Virtual Camera & Virtual Audio (OBS / Discord) |
| `Ctrl+Shift+F` | Toggle Apple USB Fast Charge |
| `Ctrl+,` | Toggle Settings inspector |
| `F11` | Toggle fullscreen |
| `Esc` | Exit fullscreen or close Settings / OCR panel |

---

## License

ScreenX is open-source software licensed under the **[MIT License](LICENSE)**.

> **Third-Party Notices**:
> - Bundled `libusb-win32` driver binaries under `assets/libusb0/` are distributed under the GNU Lesser General Public License v2.1 (LGPL-2.1).
> - Bundled FFmpeg 7.1.5 shared decoder libraries (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`) are official BtbN LGPL-2.1 builds distributed under the GNU Lesser General Public License v2.1 (`FFMPEG-LICENSE.txt`).
