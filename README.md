# ScreenX

A fast, lightweight, **native Rust** iPhone & iPad screen mirroring desktop app for **Windows 10 and Windows 11** with a clean **macOS-style frosted glass UI** — no browser, no Electron, no WebView2.

## Features

- **macOS-Style Native Window**: Frameless rounded window with classic traffic-light controls (Close / Minimize / Zoom), Dark & Light modes, and Windows 10/11 **Frosted Acrylic** and Windows 11 **Mica** glass backdrops (`window-vibrancy` + DWM).
- **USB Mirroring (up to 60fps) & Remote Control**:
  - Auto-discovers plugged-in iPhones and iPads via `usbmuxd` (`idevice`).
  - **iOS 17+ CoreDevice Display Stream**: 60fps HEVC mirroring over USB tunnel + native **CoreDevice HID** mouse, keyboard, and trackpad/scroll control + **CoreDevice Pasteboard** clipboard sync.
  - **Fallback**: `com.apple.mobile.screenshotr` + WebDriverAgent (`WdaClient`) support.
- **Wi-Fi AirPlay Receiver (Modern & Older iOS)**:
  - Advertises `_airplay._tcp` and `_raop._tcp` via mDNS so your PC appears directly in **iOS Control Center → Screen Mirroring**.
  - Decodes H.264 video with bundled **OpenH264** (zero external DLLs) and plays audio natively via **Windows WASAPI** (`cpal`).
  - Works great as a view + audio receiver on older iOS versions even when remote control isn't available.
- **Quality-of-Life Tools**:
  - **OCR Copy & Paste (`Ctrl+Shift+O`)**: Powered by native Windows 10/11 WinRT `Windows.Media.Ocr.OcrEngine`. Highlights detected text right on top of the mirrored screen — click any box to copy, Copy All, or paste PC clipboard text to your iPhone.
  - **PIN Unlock Helper (`Ctrl+Shift+P`)**: Floating macOS-style numeric/alphanumeric keypad with optional in-memory session PIN recall.
  - **Display Options**: Dark/Light theme, Frosted Acrylic / Mica / Solid, glass tint slider, iPhone/iPad bezel toggle, Fit / Fill / 1:1 scaling, 90° rotation, Always-on-Top, and live 60fps/codec HUD.
  - **60fps Live Preview Mode**: Test the frosted UI, OCR text extraction, and PIN helper immediately even without a device plugged in.

## Quick Start

### Run directly
```powershell
cargo run --release
```

### Build & Install to Start Menu
```powershell
.\scripts\install.ps1
```

## Optional Prerequisites on Windows
- **USB Mirroring**: Install **Apple Devices** (Microsoft Store) or **iTunes** so Windows has the `Apple Mobile Device Service` (`usbmuxd`) driver. On iOS 17+, enable **Settings → Privacy & Security → Developer Mode** for CoreDevice 60fps streaming & HID control.
- **iOS 17+ USB HEVC Decoding**: Install FFmpeg (`winget install Gyan.FFmpeg`). AirPlay H.264 mirroring uses the bundled OpenH264 decoder and requires no external tools.
- **Wi-Fi AirPlay**: Allow `screenx.exe` through Windows Firewall on Private networks (ports `7000`, `7100`, `7010`, and mDNS `5353`).

## Keyboard Shortcuts
| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+O` | Scan mirrored screen with Windows OCR |
| `Ctrl+Shift+P` | Toggle PIN Unlock Helper |
| `Ctrl+H` | Home button |
| `Ctrl+L` | Lock screen |
| `Ctrl+V` | Paste Windows clipboard to iPhone |
