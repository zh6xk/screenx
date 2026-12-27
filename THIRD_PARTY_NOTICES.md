# Third-Party Notices

ScreenX incorporates or bundles third-party software components under their respective licenses. This file is installed alongside ScreenX and summarizes attribution, license terms, and source-code availability for copyleft/LGPL components.

> **Disclaimer:** ScreenX is an independent open-source project and is **not** affiliated with, endorsed by, sponsored by, or officially connected with **Apple Inc.** or **Google LLC**. iOS, iPadOS, AirPlay, and Android are trademarks of their respective owners.

---

## 1. Bundled LGPL Components (Source Availability)

Under the GNU Lesser General Public License (LGPL), recipients have the right to obtain the corresponding source code for the LGPL libraries included with ScreenX:

- **FFmpeg (LGPL v3 build in `third_party/ffmpeg-lgpl/`)**:
  - Bundled shared libraries: `avcodec-61.dll`, `avutil-59.dll`, `swresample-5.dll` (FFmpeg `n7.1.5` LGPL shared build, e.g., BtbN `ffmpeg-n7.1.5-12-g1fdbca85aa-win64-lgpl-shared-7.1`).
  - License text bundled at: `FFMPEG-LICENSE.txt` (`third_party/ffmpeg-lgpl/FFMPEG-LICENSE.txt`).
  - Upstream project & source code: https://ffmpeg.org/ and https://github.com/FFmpeg/FFmpeg (build scripts/releases: https://github.com/BtbN/FFmpeg-Builds/releases).
  - Note: While earlier documentation referred to "LGPL-2.1", the bundled `FFMPEG-LICENSE.txt` is **LGPL v3**.

- **libusb-win32 (`assets/libusb0/`)**:
  - Runtime/driver binaries: `libusb0.dll`, `libusb0.sys` (version `1.2.6.0` as referenced in `src/usb_driver.rs`).
  - License: GNU Lesser General Public License (LGPL).
  - Upstream project & source code: https://sourceforge.net/projects/libusb-win32/

---

## 2. Bundled Standalone GPLv3 CLI Tool (Mere Aggregation)

- **FFmpeg Essentials CLI (`third_party/ffmpeg-cli/`, installed to `bin\ffmpeg.exe`)**:
  - Standalone static 64-bit executable: `ffmpeg.exe` (Gyan.dev FFmpeg `9.1` essentials build, `ffmpeg-9.1-essentials_build.zip`, SHA-256 `b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd`).
  - License: GNU General Public License version 3 (**GPLv3**). Bundled unmodified as a separate command-line executable invoked only via subprocess pipes/local TCP sockets for MP4 recording and Instant Replay export — **not** linked into `screenx.exe` and kept isolated in `bin\` apart from the LGPL v3 in-process mirroring decoder DLLs.
  - License & build README bundled at: `bin\FFMPEG-CLI-LICENSE.txt` and `bin\FFMPEG-CLI-README.txt`.
  - Upstream source code & build scripts: https://ffmpeg.org/ , https://github.com/FFmpeg/FFmpeg (release `9.1`), https://github.com/GyanD/codexffmpeg/releases/tag/9.1 , and https://www.gyan.dev/ffmpeg/builds/

---

## 3. Rust Crates (`Cargo.lock`)

All Rust dependencies are declared in `Cargo.toml` and locked in `Cargo.lock` (MIT / Apache-2.0 / BSD / ISC / Unicode / MPL-2.0 ecosystem crates, including `egui`, `tokio`, `serde`, `serde_json`, `plist`, `idevice`, `ring`, `aes`, `cbc`, `ctr`, `chacha20poly1305`, `ed25519-dalek`, `x25519-dalek`, `hkdf`, `idevice-srp`, `sha2`, `rand`, `hex`, `base64`, `cpal`, `arboard`, `libloading`, `tracing`, `tracing-subscriber`, `anyhow`, `thiserror`, `parking_lot`, `crossbeam-channel`, `directories`, `uuid`, `flate2`, `windows`). Exact per-crate license verification should be generated via `cargo-license` or `cargo-deny` in CI.

---

## 4. Android Companion App (`android/`)

- **Android SDK / Gradle Plugin / Kotlin Standard Library**: Android Gradle Plugin `8.7.3`, Kotlin `2.0.21` (zero AndroidX/Jetpack runtime dependencies in `android/app/build.gradle.kts`).

---

## 5. Pending Legal / Provenance Review

- **`src/playfair.rs` & `src/playfair_tables.rs`**: FairPlay v3 handshake/key-decryption implementation (`git log` shows initial introduction in commit `ffcbb4a`). Its provenance and compatibility with the repository's MIT `LICENSE` are **pending legal/counsel review**; do not re-license or strip notices without explicit approval.