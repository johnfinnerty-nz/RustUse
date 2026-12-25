use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use std::io::Cursor;
use std::thread;
use std::time::Duration;
use win_agent_proto::{AgentError, ClipboardRequest, ErrorCode};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::core::PCWSTR;

const CF_DIB_ID: u32 = 8;
const CF_UNICODETEXT_ID: u32 = 13;

fn open_clipboard_retry() -> Result<(), AgentError> {
    for _ in 0..12 {
        if unsafe { OpenClipboard(HWND::default()).is_ok() } {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(AgentError::new(
        ErrorCode::InternalError,
        "Clipboard is locked by another process",
    ))
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn get_text() -> Result<String, AgentError> {
    open_clipboard_retry()?;
    let res = unsafe {
        match GetClipboardData(CF_UNICODETEXT_ID) {
            Ok(handle) if !handle.is_invalid() => {
                let hglob = HGLOBAL(handle.0);
                let ptr = GlobalLock(hglob) as *const u16;
                if ptr.is_null() {
                    Ok(String::new())
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16_lossy(slice);
                    let _ = GlobalUnlock(hglob);
                    Ok(text)
                }
            }
            _ => Ok(String::new()),
        }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

unsafe fn set_dword_clipboard_format(name: &str, val: u32) {
    unsafe {
        let w = wide_null(name);
        let fmt = RegisterClipboardFormatW(PCWSTR(w.as_ptr()));
        if fmt == 0 {
            return;
        }
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, 4) {
            let ptr = GlobalLock(hmem) as *mut u32;
            if !ptr.is_null() {
                *ptr = val;
                let _ = GlobalUnlock(hmem);
                let _ = SetClipboardData(fmt, HANDLE(hmem.0));
            }
        }
    }
}

pub fn set_text(text: &str, exclude_from_history: bool) -> Result<(), AgentError> {
    open_clipboard_retry()?;
    let result = unsafe {
        if let Err(e) = EmptyClipboard() {
            let _ = CloseClipboard();
            return Err(AgentError::new(
                ErrorCode::InternalError,
                format!("EmptyClipboard failed: {e}"),
            ));
        }
        let utf16 = wide_null(text);
        let byte_len = utf16.len() * 2;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("GlobalAlloc failed: {e}")))?;
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            return Err(AgentError::new(ErrorCode::InternalError, "GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        let _ = GlobalUnlock(hmem);
        SetClipboardData(CF_UNICODETEXT_ID, HANDLE(hmem.0))
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("SetClipboardData failed: {e}")))?;

        if exclude_from_history {
            set_dword_clipboard_format("ExcludeClipboardContentFromMonitorProcessing", 1);
            set_dword_clipboard_format("CanIncludeInClipboardHistory", 0);
            set_dword_clipboard_format("CanUploadToCloudClipboard", 0);
        }
        Ok(())
    };
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

pub fn decode_png_to_dib_and_size(png_bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), AgentError> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("Invalid PNG header: {e}")))?;
    let mut img_buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut img_buf)
        .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("PNG decode failed: {e}")))?;

    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "PNG dimensions must be non-zero",
        ));
    }

    let pixel_bytes = (w as usize) * (h as usize) * 4;
    let mut dib = Vec::with_capacity(40 + pixel_bytes);
    // 40-byte BITMAPINFOHEADER (bottom-up 32-bit BI_RGB DIB for CF_DIB compatibility)
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&(h as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let channels = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        png::ColorType::Grayscale => 1usize,
        other => {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Unsupported expanded PNG color type: {other:?}"),
            ));
        }
    };
    let src_stride = (w as usize) * channels;
    let src = &img_buf[..info.buffer_size()];
    for y in (0..h as usize).rev() {
        let row = &src[y * src_stride..(y + 1) * src_stride];
        match channels {
            4 => {
                for px in row.chunks_exact(4) {
                    dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            }
            3 => {
                for px in row.chunks_exact(3) {
                    dib.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
            2 => {
                for px in row.chunks_exact(2) {
                    dib.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            _ => {
                for &g in row {
                    dib.extend_from_slice(&[g, g, g, 255]);
                }
            }
        }
    }

    Ok((dib, w, h))
}

unsafe fn set_bytes_clipboard_format(format_id: u32, bytes: &[u8]) -> Result<(), AgentError> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("GlobalAlloc failed: {e}")))?;
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            return Err(AgentError::new(ErrorCode::InternalError, "GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        let _ = GlobalUnlock(hmem);
        SetClipboardData(format_id, HANDLE(hmem.0))
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("SetClipboardData failed: {e}")))?;
        Ok(())
    }
}

pub fn set_image_png(png_bytes: &[u8], exclude_from_history: bool) -> Result<(u32, u32), AgentError> {
    let (dib, w, h) = decode_png_to_dib_and_size(png_bytes)?;
    open_clipboard_retry()?;
    let res = unsafe {
        if let Err(e) = EmptyClipboard() {
            let _ = CloseClipboard();
            return Err(AgentError::new(
                ErrorCode::InternalError,
                format!("EmptyClipboard failed: {e}"),
            ));
        }
        set_bytes_clipboard_format(CF_DIB_ID, &dib)?;
        let png_fmt_w = wide_null("PNG");
        let png_fmt = RegisterClipboardFormatW(PCWSTR(png_fmt_w.as_ptr()));
        if png_fmt != 0 {
            let _ = set_bytes_clipboard_format(png_fmt, png_bytes);
        }
        if exclude_from_history {
            set_dword_clipboard_format("ExcludeClipboardContentFromMonitorProcessing", 1);
            set_dword_clipboard_format("CanIncludeInClipboardHistory", 0);
            set_dword_clipboard_format("CanUploadToCloudClipboard", 0);
        }
        Ok((w, h))
    };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

pub fn clear_clipboard() -> Result<(), AgentError> {
    open_clipboard_retry()?;
    unsafe {
        let _ = EmptyClipboard();
        let _ = CloseClipboard();
    }
    Ok(())
}

pub fn execute_clipboard_action(req: &ClipboardRequest) -> Result<serde_json::Value, AgentError> {
    match req.action.as_str() {
        "get" => {
            let text = get_text()?;
            Ok(serde_json::json!({ "ok": true, "text": text }))
        }
        "set" => {
            let text = req.text.as_deref().unwrap_or("");
            set_text(text, true)?;
            Ok(serde_json::json!({ "ok": true, "chars": text.chars().count() }))
        }
        "set_image" => {
            let png_bytes = if let Some(path) = req.image_path.as_deref().filter(|s| !s.trim().is_empty()) {
                std::fs::read(path).map_err(|e| {
                    AgentError::new(
                        ErrorCode::InvalidArgument,
                        format!("Failed to read image_path '{path}': {e}"),
                    )
                })?
            } else if let Some(b64_raw) = req.image_base64.as_deref().filter(|s| !s.trim().is_empty()) {
                let b64 = match b64_raw.split_once(";base64,") {
                    Some((_, tail)) => tail.trim(),
                    None => b64_raw.trim(),
                };
                BASE64_STD.decode(b64).map_err(|e| {
                    AgentError::new(
                        ErrorCode::InvalidArgument,
                        format!("Invalid image_base64 payload: {e}"),
                    )
                })?
            } else {
                return Err(AgentError::new(
                    ErrorCode::InvalidArgument,
                    "set_image requires image_path or image_base64",
                ));
            };
            let (w, h) = set_image_png(&png_bytes, true)?;
            Ok(serde_json::json!({ "ok": true, "width": w, "height": h }))
        }
        "clear" => {
            clear_clipboard()?;
            Ok(serde_json::json!({ "ok": true }))
        }
        other => Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unsupported clipboard action: {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_png_into_bottom_up_bgra_dib() {
        let w = 4u32;
        let h = 3u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        // Top-left pixel (0,0) = red (255, 0, 0, 255)
        rgba[0..4].copy_from_slice(&[255, 0, 0, 255]);
        // Bottom-left pixel (0,2) = blue (0, 0, 255, 255)
        let bl = ((2 * w) * 4) as usize;
        rgba[bl..bl + 4].copy_from_slice(&[0, 0, 255, 255]);

        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&rgba).unwrap();
        }

        let (dib, out_w, out_h) = decode_png_to_dib_and_size(&png_bytes).unwrap();
        assert_eq!((out_w, out_h), (w, h));
        assert_eq!(dib.len(), 40 + (w * h * 4) as usize);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        // Bottom-up DIB row 0 starts with image bottom-left pixel (blue -> BGRA [255, 0, 0, 255])
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        // Bottom-up DIB last row starts with image top-left pixel (red -> BGRA [0, 0, 255, 255])
        let last_row = 40 + ((h - 1) * w * 4) as usize;
        assert_eq!(&dib[last_row..last_row + 4], &[0, 0, 255, 255]);
    }
}
