use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::time::Instant;
use win_agent_proto::{AgentError, ErrorCode, PointI32, RectI32};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrWordInfo {
    pub text: String,
    pub rect: RectI32,
    pub center: PointI32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrLineInfo {
    pub text: String,
    pub rect: RectI32,
    pub center: PointI32,
    pub words: Vec<OcrWordInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrResultPayload {
    pub text: String,
    pub compact: String,
    pub line_count: usize,
    pub elapsed_ms: f64,
    pub lines: Vec<OcrLineInfo>,
}

pub fn format_ocr_compact(lines: &[OcrLineInfo]) -> String {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let cleaned = line.text.replace(['\r', '\n', '\t'], " ").replace('"', "'");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clipped: String = if trimmed.chars().count() > 120 {
            let mut s: String = trimmed.chars().take(120).collect();
            s.push_str("...");
            s
        } else {
            trimmed.to_string()
        };
        out.push(format!(
            "\"{clipped}\" {},{} [{},{},{},{}]",
            line.center.x, line.center.y, line.rect.left, line.rect.top, line.rect.right, line.rect.bottom
        ));
    }
    out.join("\n")
}

pub fn find_best_ocr_match(lines: &[OcrLineInfo], query: &str) -> Option<(String, RectI32, PointI32)> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }

    for line in lines {
        for word in &line.words {
            if word.text.trim().to_ascii_lowercase() == q {
                return Some((word.text.clone(), word.rect, word.center));
            }
        }
    }
    for line in lines {
        if line.text.trim().to_ascii_lowercase() == q {
            return Some((line.text.clone(), line.rect, line.center));
        }
    }
    for line in lines {
        for word in &line.words {
            if word.text.to_ascii_lowercase().contains(&q) {
                return Some((word.text.clone(), word.rect, word.center));
            }
        }
    }
    let q_words: Vec<&str> = q.split_whitespace().collect();
    if q_words.len() > 1 {
        for line in lines {
            if line.words.len() >= q_words.len() {
                for start in 0..=(line.words.len() - q_words.len()) {
                    let window = &line.words[start..start + q_words.len()];
                    let all_match = window
                        .iter()
                        .zip(q_words.iter())
                        .all(|(w, qw)| w.text.to_ascii_lowercase().contains(qw));
                    if all_match {
                        let left = window.iter().map(|w| w.rect.left).min().unwrap_or(line.rect.left);
                        let top = window.iter().map(|w| w.rect.top).min().unwrap_or(line.rect.top);
                        let right = window.iter().map(|w| w.rect.right).max().unwrap_or(line.rect.right);
                        let bottom = window.iter().map(|w| w.rect.bottom).max().unwrap_or(line.rect.bottom);
                        let rect = RectI32::new(left, top, right, bottom);
                        let text = window.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                        return Some((text, rect, rect.center()));
                    }
                }
            }
        }
    }
    for line in lines {
        if line.text.to_ascii_lowercase().contains(&q) {
            return Some((line.text.clone(), line.rect, line.center));
        }
    }
    None
}

enum OcrJob {
    Warmup,
    Recognize {
        bgra: Arc<Vec<u8>>,
        width: u32,
        height: u32,
        virtual_rect: RectI32,
        reply: Sender<Result<OcrResultPayload, AgentError>>,
    },
}

struct OcrWorkerInner {
    tx: Option<Sender<OcrJob>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for OcrWorkerInner {
    fn drop(&mut self) {
        let _ = self.tx.take();
        if let Some(h) = self.handle.take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

#[derive(Clone)]
pub struct OcrService {
    inner: Arc<OcrWorkerInner>,
}

impl OcrService {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<OcrJob>();
        let handle = std::thread::Builder::new()
            .name("win-agent-ocr".to_string())
            .spawn(move || run_ocr_worker(rx))
            .expect("failed to spawn WinRT OCR worker thread");
        Self {
            inner: Arc::new(OcrWorkerInner {
                tx: Some(tx),
                handle: Some(handle),
            }),
        }
    }

    pub fn warmup(&self) {
        if let Some(ref tx) = self.inner.tx {
            let _ = tx.send(OcrJob::Warmup);
        }
    }

    pub fn recognize_bgra(
        &self,
        bgra: Arc<Vec<u8>>,
        width: u32,
        height: u32,
        virtual_rect: RectI32,
    ) -> Result<OcrResultPayload, AgentError> {
        if width == 0 || height == 0 || bgra.len() < (width as usize * height as usize * 4) {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                "Invalid BGRA buffer passed to OCR",
            ));
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| AgentError::new(ErrorCode::InternalError, "OCR worker channel closed"))?
            .send(OcrJob::Recognize {
                bgra,
                width,
                height,
                virtual_rect,
                reply: reply_tx,
            })
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "OCR worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "OCR worker dropped response"))?
    }
}

fn run_ocr_worker(rx: mpsc::Receiver<OcrJob>) {
    let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() };
    {
        let mut engine_opt: Option<OcrEngine> = None;

        while let Ok(job) = rx.recv() {
            match job {
                OcrJob::Warmup => {
                    if engine_opt.is_none() {
                        engine_opt = OcrEngine::TryCreateFromUserProfileLanguages().ok();
                    }
                }
                OcrJob::Recognize {
                    bgra,
                    width,
                    height,
                    virtual_rect,
                    reply,
                } => {
                    let t0 = Instant::now();
                    if engine_opt.is_none() {
                        engine_opt = OcrEngine::TryCreateFromUserProfileLanguages().ok();
                    }
                    let res = match engine_opt {
                        Some(ref engine) => {
                            execute_ocr_on_buffer(engine, &bgra, width, height, virtual_rect, t0)
                        }
                        None => Err(AgentError::new(
                            ErrorCode::InternalError,
                            "Windows.Media.Ocr engine unavailable (no installed OCR language pack)",
                        )),
                    };
                    let _ = reply.send(res);
                }
            }
        }
    }
    if ro_ok {
        unsafe {
            RoUninitialize();
        }
    }
}

fn downscale_bgra_if_needed(
    bgra: &[u8],
    width: u32,
    height: u32,
    max_dim: u32,
) -> (std::borrow::Cow<'_, [u8]>, u32, u32) {
    let byte_len = (width as usize) * (height as usize) * 4;
    if width <= max_dim && height <= max_dim {
        return (std::borrow::Cow::Borrowed(&bgra[..byte_len]), width, height);
    }
    let scale = max_dim as f64 / width.max(height).max(1) as f64;
    let dst_w = ((width as f64 * scale).round() as u32).max(1);
    let dst_h = ((height as f64 * scale).round() as u32).max(1);
    let mut src_copy = bgra[..byte_len].to_vec();
    let Ok(src_img) = fast_image_resize::images::Image::from_slice_u8(
        width,
        height,
        &mut src_copy,
        fast_image_resize::PixelType::U8x4,
    ) else {
        return (std::borrow::Cow::Borrowed(&bgra[..byte_len]), width, height);
    };
    let mut dst_img =
        fast_image_resize::images::Image::new(dst_w, dst_h, fast_image_resize::PixelType::U8x4);
    let mut resizer = fast_image_resize::Resizer::new();
    let opts = fast_image_resize::ResizeOptions::new().resize_alg(
        fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear),
    );
    if resizer.resize(&src_img, &mut dst_img, &opts).is_err() {
        return (std::borrow::Cow::Borrowed(&bgra[..byte_len]), width, height);
    }
    (std::borrow::Cow::Owned(dst_img.into_vec()), dst_w, dst_h)
}

fn execute_ocr_on_buffer(
    engine: &OcrEngine,
    bgra: &[u8],
    width: u32,
    height: u32,
    virtual_rect: RectI32,
    started: Instant,
) -> Result<OcrResultPayload, AgentError> {
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(10_000).max(64);
    let (ocr_pixels, ocr_w, ocr_h) = downscale_bgra_if_needed(bgra, width, height, max_dim);
    let byte_len = (ocr_w as usize) * (ocr_h as usize) * 4;

    let writer = DataWriter::new()
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("DataWriter::new: {e}")))?;
    writer
        .WriteBytes(&ocr_pixels[..byte_len])
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("DataWriter::WriteBytes: {e}")))?;
    let buf = writer
        .DetachBuffer()
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("DataWriter::DetachBuffer: {e}")))?;

    let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &buf,
        BitmapPixelFormat::Bgra8,
        ocr_w as i32,
        ocr_h as i32,
        BitmapAlphaMode::Ignore,
    )
    .map_err(|e| {
        AgentError::new(
            ErrorCode::InternalError,
            format!("SoftwareBitmap::CreateCopyWithAlphaFromBuffer: {e}"),
        )
    })?;

    let ocr_res = engine
        .RecognizeAsync(&bitmap)
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("OcrEngine::RecognizeAsync: {e}")))?
        .get()
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("OcrResult::get: {e}")))?;
    let _ = bitmap.Close();

    let scale_x = virtual_rect.width().max(1) as f64 / ocr_w.max(1) as f64;
    let scale_y = virtual_rect.height().max(1) as f64 / ocr_h.max(1) as f64;

    let map_rect = |r: windows::Foundation::Rect| -> RectI32 {
        let left = virtual_rect.left + (r.X as f64 * scale_x).floor() as i32;
        let top = virtual_rect.top + (r.Y as f64 * scale_y).floor() as i32;
        let right = virtual_rect.left + ((r.X + r.Width) as f64 * scale_x).ceil() as i32;
        let bottom = virtual_rect.top + ((r.Y + r.Height) as f64 * scale_y).ceil() as i32;
        RectI32::new(left, top, right.max(left + 1), bottom.max(top + 1))
    };

    let iv_lines = ocr_res
        .Lines()
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("OcrResult::Lines: {e}")))?;
    let count = iv_lines.Size().unwrap_or(0);
    let mut lines = Vec::with_capacity(count as usize);

    for i in 0..count {
        let Ok(line) = iv_lines.GetAt(i) else {
            continue;
        };
        let text = line.Text().map(|s| s.to_string()).unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        let mut words = Vec::new();
        let mut l_left = i32::MAX;
        let mut l_top = i32::MAX;
        let mut l_right = i32::MIN;
        let mut l_bottom = i32::MIN;

        if let Ok(iv_words) = line.Words() {
            let wcount = iv_words.Size().unwrap_or(0);
            words.reserve(wcount as usize);
            for wi in 0..wcount {
                let Ok(w) = iv_words.GetAt(wi) else {
                    continue;
                };
                let wtext = w.Text().map(|s| s.to_string()).unwrap_or_default();
                let Ok(raw_rc) = w.BoundingRect() else {
                    continue;
                };
                let rect = map_rect(raw_rc);
                l_left = l_left.min(rect.left);
                l_top = l_top.min(rect.top);
                l_right = l_right.max(rect.right);
                l_bottom = l_bottom.max(rect.bottom);
                words.push(OcrWordInfo {
                    text: wtext,
                    rect,
                    center: rect.center(),
                });
            }
        }

        let line_rect = if l_left < l_right && l_top < l_bottom {
            RectI32::new(l_left, l_top, l_right, l_bottom)
        } else {
            virtual_rect
        };
        lines.push(OcrLineInfo {
            text,
            rect: line_rect,
            center: line_rect.center(),
            words,
        });
    }

    let full_text = ocr_res.Text().map(|s| s.to_string()).unwrap_or_default();
    let compact = format_ocr_compact(&lines);
    let elapsed_ms = (started.elapsed().as_secs_f64() * 10000.0).round() / 10.0;

    Ok(OcrResultPayload {
        text: full_text,
        compact,
        line_count: lines.len(),
        elapsed_ms,
        lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{COLORREF, HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
        DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
        FF_DONTCARE, FW_SEMIBOLD, GdiFlush, GetDC, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject,
        SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows::core::PCWSTR;

    #[test]
    fn windows_media_ocr_recognizes_rendered_text_with_bounds() {
        let _test_guard = crate::executor::test_engine_lock();
        let w = 480i32;
        let h = 120i32;
        let mut bgra = vec![255u8; (w * h * 4) as usize];
        unsafe {
            let screen = GetDC(HWND::default());
            let dc = CreateCompatibleDC(screen);
            let _ = ReleaseDC(HWND::default(), screen);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old_bmp = SelectObject(dc, bmp);
            std::ptr::write_bytes(bits.cast::<u8>(), 255, bgra.len());

            let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
            let font = CreateFontW(
                -38,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                ANTIALIASED_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                PCWSTR(face.as_ptr()),
            );
            let old_font = SelectObject(dc, font);
            SetBkMode(dc, TRANSPARENT);
            let _ = SetTextColor(dc, COLORREF(0x0024_2120));
            let mut wide: Vec<u16> = "RustUse OCR 2026".encode_utf16().collect();
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            let _ = DrawTextW(dc, &mut wide, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            let _ = GdiFlush();

            std::ptr::copy_nonoverlapping(bits.cast::<u8>(), bgra.as_mut_ptr(), bgra.len());
            let _ = SelectObject(dc, old_font);
            let _ = SelectObject(dc, old_bmp);
            let _ = DeleteObject(font);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(dc);
        }

        let svc = OcrService::start();
        let vr = RectI32::new(100, 200, 100 + w, 200 + h);
        let res = svc.recognize_bgra(Arc::new(bgra), w as u32, h as u32, vr);
        match res {
            Ok(payload) => {
                assert!(
                    payload.text.to_ascii_lowercase().contains("rustuse")
                        || payload.text.contains("2026"),
                    "expected OCR text to contain 'RustUse' or '2026', got {:?}",
                    payload.text
                );
                let found = find_best_ocr_match(&payload.lines, "2026").expect("match '2026'");
                assert!(vr.contains_point(found.2), "expected center {:?} in {:?}", found.2, vr);
            }
            Err(e) if e.message.contains("unavailable") => {}
            Err(e) => panic!("OCR failed unexpectedly: {:?}", e),
        }
    }
}
