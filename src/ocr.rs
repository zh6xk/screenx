use std::time::Instant;

use anyhow::{Context, Result};
use arboard::Clipboard;

use crate::state::{OcrLine, OcrRect, OcrResult, VideoFrame};

/// Run native Windows 10/11 WinRT OCR (`Windows.Media.Ocr.OcrEngine`) on a mirrored RGBA frame.
/// Zero external binaries or models required; uses the user's installed Windows language packs.
#[cfg(windows)]
pub fn recognize_frame(frame: &VideoFrame) -> Result<OcrResult> {
    use windows::{
        Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap},
        Media::Ocr::OcrEngine,
        Win32::System::WinRT::IMemoryBufferByteAccess,
        core::Interface,
    };

    let start = Instant::now();
    let width = frame.width as i32;
    let height = frame.height as i32;
    let rgba = frame.rgba_bytes();
    if width <= 0 || height <= 0 || rgba.len() < (frame.width * frame.height * 4) {
        anyhow::bail!("Invalid video frame dimensions for OCR");
    }

    let bitmap = SoftwareBitmap::Create(BitmapPixelFormat::Rgba8, width, height)
        .context("Failed to allocate WinRT SoftwareBitmap")?;

    {
        let buffer = bitmap
            .LockBuffer(BitmapBufferAccessMode::Write)
            .context("Failed to lock SoftwareBitmap buffer")?;
        let reference = buffer.CreateReference()?;
        let byte_access: IMemoryBufferByteAccess = reference.cast()?;

        let mut ptr = std::ptr::null_mut();
        let mut capacity = 0u32;
        unsafe {
            byte_access.GetBuffer(&mut ptr, &mut capacity)?;
            let dst = std::slice::from_raw_parts_mut(ptr, capacity as usize);
            let copy_len = dst.len().min(rgba.len());
            dst[..copy_len].copy_from_slice(&rgba[..copy_len]);
        }
    }

    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .context("Windows OCR engine unavailable (check Windows language packs)")?;

    let lang = engine
        .RecognizerLanguage()
        .and_then(|l| l.LanguageTag())
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "en-US".to_string());

    let result = engine
        .RecognizeAsync(&bitmap)?
        .get()
        .context("WinRT OCR recognition failed")?;

    let wf = frame.width as f32;
    let hf = frame.height as f32;

    let mut lines = Vec::new();
    let mut full_parts = Vec::new();

    if let Ok(ocr_lines) = result.Lines() {
        for line in ocr_lines {
            let text = line.Text().map(|s| s.to_string()).unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            full_parts.push(text.clone());

            // Compute union bounding box across all words in this line
            let mut min_x = f32::MAX;
            let mut min_y = f32::MAX;
            let mut max_x = f32::MIN;
            let mut max_y = f32::MIN;
            if let Ok(words) = line.Words() {
                for word in words {
                    if let Ok(r) = word.BoundingRect() {
                        min_x = min_x.min(r.X);
                        min_y = min_y.min(r.Y);
                        max_x = max_x.max(r.X + r.Width);
                        max_y = max_y.max(r.Y + r.Height);
                    }
                }
            }

            let bounds = if min_x < max_x && min_y < max_y {
                OcrRect {
                    x: (min_x / wf).clamp(0.0, 1.0),
                    y: (min_y / hf).clamp(0.0, 1.0),
                    w: ((max_x - min_x) / wf).clamp(0.0, 1.0),
                    h: ((max_y - min_y) / hf).clamp(0.0, 1.0),
                }
            } else {
                OcrRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 0.05,
                }
            };

            lines.push(OcrLine { text, bounds });
        }
    }

    Ok(OcrResult {
        full_text: full_parts.join("\n"),
        lines,
        language: lang,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

#[cfg(not(windows))]
pub fn recognize_frame(_frame: &VideoFrame) -> Result<OcrResult> {
    anyhow::bail!("Native WinRT OCR is only supported on Windows 10/11")
}

/// Copy text to the Windows clipboard.
pub fn copy_to_clipboard(text: &str) -> Result<()> {
    let mut clipboard = Clipboard::new().context("Failed to open Windows clipboard")?;
    clipboard
        .set_text(text.to_string())
        .context("Failed to write text to clipboard")?;
    Ok(())
}

/// Read text from the Windows clipboard.
pub fn read_from_clipboard() -> Result<String> {
    let mut clipboard = Clipboard::new().context("Failed to open Windows clipboard")?;
    clipboard
        .get_text()
        .context("Clipboard does not contain text")
}
