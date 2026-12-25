use crate::capture::diff::TileGridHash;
use crate::safety::redact_rgba_regions;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType as JpegColorType, Encoder as JpegEncoder};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use win_agent_proto::{AgentError, ErrorCode, FrameMeta, ImagePayload, RectI32};

#[derive(Debug, Clone)]
pub struct StoredFrame {
    pub meta: FrameMeta,
    pub tile_hash: TileGridHash,
}

pub struct FrameStore {
    next_id: AtomicU64,
    ring: Mutex<VecDeque<StoredFrame>>,
}

impl FrameStore {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            ring: Mutex::new(VecDeque::with_capacity(24)),
        }
    }

    pub fn next_frame_id(&self) -> String {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("f_{id}")
    }

    pub fn record(&self, meta: FrameMeta, tile_hash: TileGridHash) {
        if let Ok(mut q) = self.ring.lock() {
            if q.len() >= 24 {
                q.pop_front();
            }
            q.push_back(StoredFrame { meta, tile_hash });
        }
    }

    pub fn get(&self, frame_id: &str) -> Option<StoredFrame> {
        self.ring
            .lock()
            .ok()?
            .iter()
            .rev()
            .find(|f| f.meta.frame_id == frame_id)
            .cloned()
    }
}

pub fn crop_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    crop: RectI32,
) -> Result<(Vec<u8>, u32, u32), AgentError> {
    let bounds = RectI32::new(0, 0, src_w as i32, src_h as i32);
    let c = bounds.intersect(crop);
    if c.is_empty() {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "Requested crop rectangle does not intersect captured frame",
        ));
    }
    let cw = c.width() as u32;
    let ch = c.height() as u32;
    let src_stride = (src_w as usize) * 4;
    let dst_row_bytes = (cw as usize) * 4;
    let mut out = vec![0u8; dst_row_bytes * (ch as usize)];

    for row in 0..(ch as usize) {
        let sy = (c.top as usize) + row;
        let sx_byte = (c.left as usize) * 4;
        let src_off = sy * src_stride + sx_byte;
        let dst_off = row * dst_row_bytes;
        out[dst_off..dst_off + dst_row_bytes]
            .copy_from_slice(&src[src_off..src_off + dst_row_bytes]);
    }
    Ok((out, cw, ch))
}

pub fn resize_bgra_if_needed<'a>(
    bgra: &'a [u8],
    width: u32,
    height: u32,
    max_edge: u32,
) -> Result<(Cow<'a, [u8]>, u32, u32), AgentError> {
    if max_edge == 0 || (width <= max_edge && height <= max_edge) {
        return Ok((Cow::Borrowed(bgra), width, height));
    }
    let long_edge = width.max(height) as f64;
    let scale = (max_edge as f64) / long_edge;
    let dst_w = ((width as f64 * scale).round() as u32).max(1);
    let dst_h = ((height as f64 * scale).round() as u32).max(1);

    let src_img = ImageRef::new(width, height, bgra, PixelType::U8x4)
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("ImageRef error: {e}")))?;
    let mut dst_img = Image::new(dst_w, dst_h, PixelType::U8x4);

    let mut resizer = Resizer::new();
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    resizer
        .resize(&src_img, &mut dst_img, &opts)
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("SIMD resize failed: {e}")))?;

    Ok((Cow::Owned(dst_img.into_vec()), dst_w, dst_h))
}

pub fn encode_bgra_frame(
    mut bgra: Arc<Vec<u8>>,
    width: u32,
    height: u32,
    virtual_rect: RectI32,
    dpi: u32,
    backend: &str,
    max_edge: u32,
    format: &str,
    quality: u8,
    denied_virtual_rects: &[RectI32],
    is_dirty_crop: bool,
    store: &FrameStore,
    precomputed_hash: Option<TileGridHash>,
) -> Result<ImagePayload, AgentError> {
    // Redact any denied sensitive windows BEFORE hashing or resizing so unredacted bytes never enter encoder
    let redacted_windows = if !denied_virtual_rects.is_empty() {
        let buf = Arc::make_mut(&mut bgra);
        redact_rgba_regions(buf, width, height, virtual_rect, denied_virtual_rects)
    } else {
        0
    };

    let tile_hash = precomputed_hash.unwrap_or_else(|| TileGridHash::compute_bgra(&bgra, width, height));
    let (resized, out_w, out_h) = resize_bgra_if_needed(&bgra, width, height, max_edge)?;

    let use_png = format.eq_ignore_ascii_case("png");
    let (mime_type, encoded_bytes) = if use_png {
        // PNG expects RGBA; swizzle only when PNG is requested (typically small zoom_crop)
        let mut rgba = resized.into_owned();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        let mut buf = Vec::with_capacity((out_w as usize) * (out_h as usize));
        {
            let mut enc = png::Encoder::new(&mut buf, out_w, out_h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::Fast);
            let mut writer = enc
                .write_header()
                .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("PNG header error: {e}")))?;
            writer
                .write_image_data(&rgba)
                .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("PNG encode error: {e}")))?;
        }
        ("image/png".to_string(), buf)
    } else {
        let q = quality.clamp(10, 100);
        let mut buf = Vec::with_capacity(((out_w as usize) * (out_h as usize)) / 3);
        let enc = JpegEncoder::new(&mut buf, q);
        enc.encode(resized.as_ref(), out_w as u16, out_h as u16, JpegColorType::Bgra)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("JPEG SIMD encode error: {e}")))?;
        ("image/jpeg".to_string(), buf)
    };

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let frame_id = store.next_frame_id();
    let meta = FrameMeta {
        frame_id,
        virtual_rect,
        image_width: out_w,
        image_height: out_h,
        dpi,
        captured_at_ms: now_ms,
        backend: backend.to_string(),
    };
    store.record(meta.clone(), tile_hash);

    Ok(ImagePayload {
        mime_type,
        base64_data: BASE64_STD.encode(&encoded_bytes),
        frame: meta,
        is_dirty_crop,
        redacted_windows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_jpeg_and_png_from_bgra_and_records_frame_id() {
        let store = FrameStore::new();
        let w = 640u32;
        let h = 480u32;
        let bgra = Arc::new(vec![128u8; (w * h * 4) as usize]);
        let vrect = RectI32::new(0, 0, 640, 480);

        let jpg = encode_bgra_frame(
            Arc::clone(&bgra),
            w,
            h,
            vrect,
            96,
            "test",
            320,
            "jpeg",
            80,
            &[],
            false,
            &store,
            None,
        )
        .unwrap();
        assert_eq!(jpg.mime_type, "image/jpeg");
        assert_eq!(jpg.frame.image_width, 320);
        assert_eq!(jpg.frame.image_height, 240);
        assert!(store.get(&jpg.frame.frame_id).is_some());

        let png_out = encode_bgra_frame(
            bgra,
            w,
            h,
            vrect,
            96,
            "test",
            0,
            "png",
            100,
            &[],
            true,
            &store,
            None,
        )
        .unwrap();
        assert_eq!(png_out.mime_type, "image/png");
        assert_eq!(png_out.frame.image_width, 640);
        assert!(png_out.is_dirty_crop);
    }
}
