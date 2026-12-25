# ScreenX

**Fast, ultra-lightweight native Rust iPhone & iPad USB Dock Connector screen mirroring for Windows 10 & 11.**

No Electron. No WebView2. No OpenGL/wgpu bloat. Pure native Rust Win32 + Direct3D 11 Flip Model rendering, bundled LGPL-2.1 in-process video decoding, and 48 kHz lossless audio.

---

## Features (v0.0.17)

- **Silk-Smooth 60 FPS Pacing & Frame-Drop Fixes (144 Hz / Intel UHD)**:
  - Restored the **3-slot micro-jitter pacing queue** in `NativeSmooth` mode (eliminates silent burst overwrites while sleeping for VBlank and activates `NativeVSyncPacer` catch-up servo; `LowLatency`/`Off` modes remain strictly 0-queue mailbox).
  - Upgraded D3D11 Flip Discard swapchain to **triple-buffered (`BufferCount = 3`, fallback `2`)** with `SetMaximumFrameLatency(1)`, enabled `ID3D11Multithread::SetMultithreadProtected(true)`, and **released `ctx_lock` before `Present()`** in both the video stage and `egui` UI host so 1 Hz HUD repaints never stall video flips.
  - Increased `NativeVSyncPacer` wake lead time from `1.8 ms → 2.8 ms` and switched 4:4:4 chroma taps from Catmull-Rom to linear (`bicubic_chroma = false`, cutting shader taps **15 → 7** with full Catmull-Rom luma sharpness).
  - Scaled **HEVC 4:4:4** `FF_THREAD_FRAME` decode workers from `3 → 4` on `≥8`-thread CPUs for sustained 60 fps headroom during heavy-motion gameplay.
  - Replaced the greedy recorder `try_recv()` drain with a bounded 4-slot FIFO popping 1 frame per `16.667 ms` tick to eliminate duplicate-frame stutter in MP4 recordings.
  - Added 15-second `Stage present stats` (`fps` + `q_drops`) logging to `session.log`.

- **Native Retina HEVC 4:4:4 (`hvc1` / H.265) Enabled by Default**:
  - Negotiates `HEVCDecoderSupports444: true` + `H264DecoderSupports444: true` + `Stevenote: true` (`DisplaySize=4096×4096`, `Valeria=false`) by default — verified on iPhone 14 Pro (`iOS 27.2.1`) to deliver native `1179×2556` **HEVC Main 4:4:4 RExt (`I444`)** at ~58.4 fps decode with ~35–50% better fast-motion sharpness per Mbps than H.264 4:4:4.
  - Includes a one-click **HEVC 4:4:4 (Sharp / H.265)** toggle in **Settings → Video** (all 7 languages) to switch back to H.264 4:4:4 anytime.

- **One-Click Launcher-Style In-App Self-Updater**:
  - Click **Update** inside ScreenX (Home banner or **Settings → System**) to download updates directly over HTTPS (`winhttp.dll`) with a live `%` / MB progress bar, streaming SHA-256 verification, silent in-place upgrade (no browser, no installer wizard), and automatic relaunch.
- **Faster USB Handshake & Bitrate Diagnostics**:
  - Pre-allocates the 16×64 KB async URB ring and warms `avcodec-61.dll` before Phase 1 handshake reads (reusing `buffers[0]` to save 64 KB RAM and remove transition stalls right after `SYNC_CVRP`).
  - Logs `ASYN_NEED` write failures and periodic 15s stream bitrate/FPS stats to `session.log`.

- **Consistent Plug-In Bitrate & Lower RAM Overhead**:
  - Moved warm-adopted `CFG=5` USB Fast Charge syncing before Phase 1 handshake reads so a blocking vendor control transfer can no longer stall `ASYN_FEED` startup past iOS's 16.67 ms QoS threshold.
  - Raised the USB Dock ingest thread priority to `THREAD_PRIORITY_ABOVE_NORMAL` so `ASYN_NEED` replies stay deterministic under background load.
  - Reclaimed temporary CPU RGBA/OCR caches (`FrameStore::clear_rgba_cache()`), dropped the 64 KB handshake buffer after Phase 1, and tightened `rx_buf` shrink threshold (`> 1 MB → 512 KB`).

- **Fresh Blue UI, Accordion Settings & Smooth Controls**:
  - Updated Dark (**Midnight Sapphire**) & Light (**Ice-Blue**) palettes with crisp azure accents across the titlebar, inspector, PiP bar, and status chrome.
  - Collapsible single-open **Settings** accordions (**Devices**, **Video**, **Audio & Recording**, **Appearance**, **System**) with a **Show All / Single** pill toggle in all 7 languages.
  - Smooth native window dragging & resizing via `GetCursorPos` + `PostMessageW` (drag from the top bar or directly on the video stage in windowed mode).
  - Flicker-free & ghost-free live **Decoder** switching (`stop_and_join`, global monotonic frame sequence IDs, pacing queue clear without black blink, and zero teardown on 4:4:4 mode changes).

- **Pure Rust Win32 + Direct3D 11 Architecture (Wired USB Only)**:
  - Custom native Win32 + Direct3D 11 `egui` UI host with pre-compiled DXBC shaders — zero `wgpu`, zero OpenGL driver overhead, zero `d3dcompiler_47.dll`, and **~6 MB idle RAM**.
  - Dedicated child-HWND **Direct3D 11 Flip Model** triple-buffered video renderer (`BufferCount = 3`, fallback `2`, 3-slot micro-jitter pacing queue, `2.8 ms` VBlank lead time) with DWM VBlank PLL pacing, Native VSync, and Catmull-Rom luma scaling.
  - **Wired USB Dock Connector only** — wireless Wi-Fi AirPlay / mDNS broadcasting removed; internal loopback listeners bind strictly to `127.0.0.1`.
  - **Instant Auto-Connect After Driver Install** — software USB hub port cycle (`IOCTL_USB_HUB_CYCLE_PORT` + `CM_Reenumerate_DevNode`) and fast post-install rescan so newly plugged iPhones/iPads connect immediately without unplugging the cable.
  - **Clean Responsive Settings Inspector** — fixed panel width & truncation across all 7 languages so controls never clip or collide with the video stage.
- **Lightweight GPU Image Filters (D3D11 Pixel Shader)**:
  - Real-time halo-free luma **Sharpness**, **Brightness**, and smart **Vibrance** sliders executed directly inside the pre-compiled D3D11 pixel shader (0% CPU, 0 MB extra RAM) with one-click Reset.
- **Instant Replay (`Ctrl+Shift+S`) & Recording Quality / Encoder Presets**:
  - Zero-CPU compressed H.264/HEVC + 48 kHz LPCM ring buffer (`15s` / `30s` / `60s`, 0 MB RAM when OFF) saves on-demand highlight clips without continuous re-encoding.
  - Choose recording quality (**Balanced**, **High**, **Ultra**) and hardware encoder (**Auto GPU**, **NVIDIA NVENC**, **Intel QSV**, **AMD AMF**, or **CPU x264**), plus custom output folder selection.
- **Borderless PiP (`Ctrl+Shift+P`) & Multi-Device Support**:
  - Floating Always-on-Top borderless Picture-in-Picture mode with exact aspect-ratio snapping, drag-anywhere window movement, and top-edge hover exit pill.
  - Switch between multiple plugged-in iPhones/iPads live from Settings, or open true simultaneous side-by-side windows via the **New Window** button (`screenx.exe --device <UDID>`).
- **Live Audio Output Device Selector**:
  - Hot-swap 48 kHz lossless WASAPI audio playback between Speakers, Headsets, USB DACs, or Virtual Cables without interrupting mirroring.
- **System Tray, Auto-Popup & Auto-Update Checker**:
  - Optional Minimize/Close to Windows System Tray (`Shell_NotifyIconW`) with quick tray menu (`Show/Hide`, `USB Fast Charge`, `Quit`) and automatic window restore when plugging in an iPhone or iPad.
  - Zero-bloat Windows `winhttp.dll` GitHub Releases update checker with one-click installer download.
- **Apple USB Fast Charge (`Ctrl+Shift+F`)**:
  - Built-in Apple USB Extra-Current handshake (`0x40 / 0x6400`) unlocks high-current USB charging while gaming & mirroring (or while plugged in on the Home screen), with live ON/OFF toggling from the Home card, Settings, or System Tray.
- **Standalone Zero-Delay Mirroring on Clean PCs**:
  - Bundles official **FFmpeg 7.1.5 LGPL-2.1** shared decoder DLLs (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`) so fresh Windows 10/11 PCs get full zero-copy 3-thread 60fps native decoding right out of the box — no third-party mirroring software required.
  - Built-in zero-reboot `libusb-win32` Composite Parent driver setup with clean public-DER certificate installation — works on fresh PCs without iTunes or 3uTools.
- **Multi-Language UI (English Default)**:
  - Launches in **English** by default with instant 1-click switching to **Bahasa Indonesia**, **Español**, **Français**, **Deutsch**, **Português**, and **Tiếng Việt** from the Home card or **Settings → Appearance → Language**.
- **Built-in Utilities**:
  - **Screen OCR (`Ctrl+Shift+O`)**: Native Windows WinRT `OcrEngine` text detection & one-click copy.
  - **Virtual Camera & Virtual Audio (`Ctrl+Shift+V`)**: Pure Rust DirectShow bridge (`ScreenX Virtual Camera` & `ScreenX Virtual Audio`) for OBS Studio and Discord.

---

## Installation

### Windows Installer (Recommended)
1. Download **`ScreenX-Setup-0.0.17-x64.exe`** from the [Releases](https://github.com/zh6xk/screenx/releases) page.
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
The script automatically downloads & SHA-256 verifies the official FFmpeg 7.1.5 LGPL-2.1 shared DLLs and builds `dist\ScreenX-Setup-0.0.17-x64.exe` with its `.sha256` checksum.

---

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+R` | Start / stop MP4 screen recording |
| `Ctrl+Shift+S` | Save Instant Replay clip (15s / 30s / 60s) |
| `Ctrl+Shift+P` | Toggle Borderless PiP (Always-on-Top floating corner) |
| `Ctrl+Shift+O` | Scan mirrored screen text with Windows OCR |
| `Ctrl+Shift+V` | Toggle Virtual Camera & Virtual Audio (OBS / Discord) |
| `Ctrl+Shift+F` | Toggle Apple USB Fast Charge |
| `Ctrl+,` | Toggle Settings inspector |
| `F11` | Toggle fullscreen |
| `Esc` | Exit fullscreen, Borderless PiP, or close Settings / OCR panel |

---

## License

ScreenX is open-source software licensed under the **[MIT License](LICENSE)**.

> **Third-Party Notices**:
> - Bundled `libusb-win32` driver binaries under `assets/libusb0/` are distributed under the GNU Lesser General Public License v2.1 (LGPL-2.1).
> - Bundled FFmpeg 7.1.5 shared decoder libraries (`avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll`) are official BtbN LGPL-2.1 builds distributed under the GNU Lesser General Public License v2.1 (`FFMPEG-LICENSE.txt`).
