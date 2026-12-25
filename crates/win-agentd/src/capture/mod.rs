pub mod diff;
pub mod dxgi;
pub mod encode;
pub mod gdi;
pub mod wgc;

use crate::capture::diff::{TileGridHash, fast_quiescence_signature};
use crate::capture::dxgi::DxgiCaptureManager;
use crate::capture::encode::{FrameStore, crop_bgra, encode_bgra_frame};
use crate::capture::gdi::{RawBgraFrame, capture_virtual_rect_gdi};
use crate::capture::wgc::{WgcCaptureManager, WgcTarget};
use crate::safety::{SafetyGuard, redact_rgba_regions};
use crate::win_ops::{
    active_window_info, list_displays, list_top_level_windows, resolve_target_window,
    validate_point_fast, virtual_desktop_rect, window_dpi,
};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use win_agent_proto::{
    AgentError, CoordSpace, ErrorCode, FrameMeta, ImagePayload, ObserveRequest, PointI32, RectI32,
};
use windows::Win32::Foundation::HWND;

pub struct CaptureOutcome {
    pub screen_unchanged: bool,
    pub changed_tiles: Option<usize>,
    pub dirty_virtual_rect: Option<RectI32>,
    pub image: Option<ImagePayload>,
}

pub struct CaptureEngine {
    wgc: WgcCaptureManager,
    dxgi: DxgiCaptureManager,
    prefer_dxgi: bool,
    pub frames: Arc<FrameStore>,
    guard: SafetyGuard,
}

impl CaptureEngine {
    pub fn new(guard: SafetyGuard) -> Self {
        let idle_secs = guard.config.capture_idle_release_secs;
        let prefer_dxgi = std::env::var("WIN_AGENT_CAPTURE_BACKEND")
            .map(|v| v.trim().eq_ignore_ascii_case("dxgi"))
            .unwrap_or(false);
        Self {
            wgc: WgcCaptureManager::new(idle_secs),
            dxgi: DxgiCaptureManager::new(idle_secs),
            prefer_dxgi,
            frames: Arc::new(FrameStore::new()),
            guard,
        }
    }

    pub fn warmup(&self) {
        self.wgc.warmup();
    }

    fn denied_rects_if_enabled(&self) -> Vec<RectI32> {
        if !self.guard.config.redact_denied_in_full_capture {
            return Vec::new();
        }
        list_top_level_windows(&self.guard)
            .into_iter()
            .filter(|w| w.is_denied && w.state != "minimized" && !w.rect.is_empty())
            .map(|w| w.rect)
            .collect()
    }

    pub fn resolve_point(
        &self,
        x: f64,
        y: f64,
        frame_id: Option<&str>,
        space: CoordSpace,
    ) -> Result<PointI32, AgentError> {
        if let Some(fid) = frame_id {
            let stored = self.frames.get(fid).ok_or_else(|| {
                AgentError::new(
                    ErrorCode::StaleFrameId,
                    format!("Unknown or evicted frame_id '{fid}'. Call observe to obtain a fresh frame_id."),
                )
            })?;
            return Ok(stored.meta.map_to_virtual(x, y, space));
        }
        if matches!(space, CoordSpace::Norm1000) {
            let vdesk = virtual_desktop_rect();
            let fake = FrameMeta {
                frame_id: String::new(),
                virtual_rect: vdesk,
                image_width: vdesk.width() as u32,
                image_height: vdesk.height() as u32,
                dpi: 96,
                captured_at_ms: 0,
                backend: String::new(),
            };
            return Ok(fake.map_to_virtual(x, y, CoordSpace::Norm1000));
        }
        Ok(PointI32 {
            x: x.round() as i32,
            y: y.round() as i32,
        })
    }

    pub fn grab_raw_for_scope(
        &self,
        scope: &str,
        hwnd: Option<u64>,
        title_match: Option<&str>,
        rect: Option<[i32; 4]>,
        display_idx: Option<u32>,
    ) -> Result<(RawBgraFrame, u32, Vec<RectI32>), AgentError> {
        match scope {
            "active_window" | "window" => {
                let win = if scope == "active_window" {
                    active_window_info(&self.guard).ok_or_else(|| {
                        AgentError::new(ErrorCode::TargetNotFound, "No active foreground window")
                    })?
                } else {
                    resolve_target_window(hwnd, title_match, &self.guard)?
                };

                if win.is_denied || self.guard.is_window_denied(&win.process_name, &win.title) {
                    return Err(AgentError::new(
                        ErrorCode::DeniedSensitiveWindow,
                        format!(
                            "Blocked screen capture of sensitive window '{}' ('{}') per denylist policy",
                            win.title, win.process_name
                        ),
                    ));
                }

                if win.state == "minimized" || win.rect.is_empty() {
                    return Err(AgentError::new(
                        ErrorCode::TargetNotFound,
                        format!("Window '{}' is minimized or has empty bounds", win.title),
                    ));
                }

                let h_isize = win.hwnd as isize;
                let dpi = window_dpi(HWND(h_isize as *mut _));
                let min_mut = self.guard.current_mutation_seq();
                let last_mut = self.guard.last_mutation_instant();
                match self
                    .wgc
                    .capture_target_fresh(WgcTarget::Window(h_isize), win.rect, min_mut, last_mut)
                {
                    // WGC CreateForWindow captures only this already-validated non-denied HWND surface.
                    Ok(frame) => Ok((frame, dpi, Vec::new())),
                    Err(e) => {
                        tracing::debug!("WGC window capture fell back to GDI: {e}");
                        let frame = capture_virtual_rect_gdi(win.rect)?;
                        Ok((frame, dpi, self.denied_rects_if_enabled()))
                    }
                }
            }
            "display" => {
                let denied_rects = self.denied_rects_if_enabled();
                let displays = list_displays();
                let target_idx = display_idx.unwrap_or(0);
                let disp = displays.into_iter().find(|d| d.index == target_idx).ok_or_else(|| {
                    AgentError::new(
                        ErrorCode::InvalidArgument,
                        format!("Display index {target_idx} not found"),
                    )
                })?;
                if self.prefer_dxgi {
                    if let Ok((frame, _dirty)) = self.dxgi.capture_monitor(disp.hmonitor, disp.rect) {
                        return Ok((frame, disp.dpi, denied_rects));
                    }
                }
                let min_mut = self.guard.current_mutation_seq();
                let last_mut = self.guard.last_mutation_instant();
                match self.wgc.capture_target_fresh(
                    WgcTarget::Monitor(disp.hmonitor),
                    disp.rect,
                    min_mut,
                    last_mut,
                ) {
                    Ok(frame) => Ok((frame, disp.dpi, denied_rects)),
                    Err(e) => {
                        if !self.prefer_dxgi {
                            if let Ok((frame, _dirty)) = self.dxgi.capture_monitor(disp.hmonitor, disp.rect) {
                                return Ok((frame, disp.dpi, denied_rects));
                            }
                        }
                        tracing::debug!("WGC/DXGI monitor capture fell back to GDI: {e}");
                        let frame = capture_virtual_rect_gdi(disp.rect)?;
                        Ok((frame, disp.dpi, denied_rects))
                    }
                }
            }
            "rect" => {
                let denied_rects = self.denied_rects_if_enabled();
                let arr = rect.ok_or_else(|| {
                    AgentError::new(
                        ErrorCode::InvalidArgument,
                        "rect=[left, top, right, bottom] is required when scope='rect'",
                    )
                })?;
                let r = RectI32::from_array(arr);
                let frame = capture_virtual_rect_gdi(r)?;
                Ok((frame, 96, denied_rects))
            }
            "full" | _ => {
                let denied_rects = self.denied_rects_if_enabled();
                let displays = list_displays();
                if displays.len() == 1 {
                    let d = &displays[0];
                    let min_mut = self.guard.current_mutation_seq();
                    let last_mut = self.guard.last_mutation_instant();
                    if let Ok(frame) = self.wgc.capture_target_fresh(
                        WgcTarget::Monitor(d.hmonitor),
                        d.rect,
                        min_mut,
                        last_mut,
                    ) {
                        return Ok((frame, d.dpi, denied_rects));
                    }
                }
                let vrect = virtual_desktop_rect();
                let frame = capture_virtual_rect_gdi(vrect)?;
                Ok((frame, 96, denied_rects))
            }
        }
    }

    pub fn sample_pixel(&self, pt: PointI32) -> Result<serde_json::Value, AgentError> {
        validate_point_fast(pt, &self.guard)?;
        let min_mut = self.guard.current_mutation_seq();
        let last_mut = self.guard.last_mutation_instant();
        let (r, g, b) = if let Some(win) = active_window_info(&self.guard) {
            if !win.is_denied
                && win.state != "minimized"
                && win.rect.contains_point(pt)
            {
                let local = RectI32::new(
                    pt.x - win.rect.left,
                    pt.y - win.rect.top,
                    pt.x - win.rect.left + 1,
                    pt.y - win.rect.top + 1,
                );
                if let Ok((px, _, _)) = self.wgc.capture_subrect_fresh(
                    WgcTarget::Window(win.hwnd as isize),
                    local,
                    min_mut,
                    last_mut,
                ) {
                    if px.len() >= 3 {
                        (px[2], px[1], px[0])
                    } else {
                        (0, 0, 0)
                    }
                } else {
                    let raw = capture_virtual_rect_gdi(RectI32::new(pt.x, pt.y, pt.x + 1, pt.y + 1))?;
                    (raw.bgra[2], raw.bgra[1], raw.bgra[0])
                }
            } else {
                let raw = capture_virtual_rect_gdi(RectI32::new(pt.x, pt.y, pt.x + 1, pt.y + 1))?;
                (raw.bgra[2], raw.bgra[1], raw.bgra[0])
            }
        } else {
            let raw = capture_virtual_rect_gdi(RectI32::new(pt.x, pt.y, pt.x + 1, pt.y + 1))?;
            (raw.bgra[2], raw.bgra[1], raw.bgra[0])
        };

        Ok(serde_json::json!({
            "x": pt.x,
            "y": pt.y,
            "r": r,
            "g": g,
            "b": b,
            "hex": format!("#{r:02x}{g:02x}{b:02x}")
        }))
    }

    pub fn sample_rect_stats(&self, rect: RectI32) -> Result<serde_json::Value, AgentError> {
        if rect.is_empty() {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                "sample_rect requires positive width and height",
            ));
        }
        let denied_rects = self.denied_rects_if_enabled();
        for dr in &denied_rects {
            if !rect.intersect(*dr).is_empty() {
                return Err(AgentError::new(
                    ErrorCode::DeniedSensitiveWindow,
                    "Blocked sample_rect overlapping a sensitive denylisted window",
                ));
            }
        }

        let min_mut = self.guard.current_mutation_seq();
        let last_mut = self.guard.last_mutation_instant();
        let (pixels, w, h) = if let Some(win) = active_window_info(&self.guard) {
            if !win.is_denied
                && win.state != "minimized"
                && win.rect.contains_point(PointI32 { x: rect.left, y: rect.top })
                && win.rect.contains_point(PointI32 { x: rect.right - 1, y: rect.bottom - 1 })
            {
                let local = RectI32::new(
                    rect.left - win.rect.left,
                    rect.top - win.rect.top,
                    rect.right - win.rect.left,
                    rect.bottom - win.rect.top,
                );
                match self.wgc.capture_subrect_fresh(
                    WgcTarget::Window(win.hwnd as isize),
                    local,
                    min_mut,
                    last_mut,
                ) {
                    Ok(sub) => sub,
                    Err(_) => {
                        let gdi = capture_virtual_rect_gdi(rect)?;
                        (Arc::try_unwrap(gdi.bgra).unwrap_or_else(|a| (*a).clone()), gdi.width, gdi.height)
                    }
                }
            } else {
                let gdi = capture_virtual_rect_gdi(rect)?;
                (Arc::try_unwrap(gdi.bgra).unwrap_or_else(|a| (*a).clone()), gdi.width, gdi.height)
            }
        } else {
            let gdi = capture_virtual_rect_gdi(rect)?;
            (Arc::try_unwrap(gdi.bgra).unwrap_or_else(|a| (*a).clone()), gdi.width, gdi.height)
        };

        let total = (w as usize) * (h as usize);
        let mut sum_r = 0u64;
        let mut sum_g = 0u64;
        let mut sum_b = 0u64;
        let mut non_white = 0usize;
        let mut non_black = 0usize;
        let mut color_bits = [0u64; 64]; // 4096-bit stack bitset for 4-bit/channel RGB quantization

        for px in pixels.chunks_exact(4) {
            let b = px[0];
            let g = px[1];
            let r = px[2];
            sum_r += r as u64;
            sum_g += g as u64;
            sum_b += b as u64;
            if r < 248 || g < 248 || b < 248 {
                non_white += 1;
            }
            if r > 8 || g > 8 || b > 8 {
                non_black += 1;
            }
            let bucket = (((r >> 4) as usize) << 8) | (((g >> 4) as usize) << 4) | ((b >> 4) as usize);
            color_bits[bucket >> 6] |= 1u64 << (bucket & 63);
        }

        let unique_quantized: u32 = color_bits.iter().map(|word| word.count_ones()).sum();
        let denom = total.max(1) as f64;
        let cx = (w / 2) as usize;
        let cy = (h / 2) as usize;
        let coff = (cy * w as usize + cx) * 4;
        let (cr, cg, cb) = if coff + 2 < pixels.len() {
            (pixels[coff + 2], pixels[coff + 1], pixels[coff])
        } else {
            (0, 0, 0)
        };

        Ok(serde_json::json!({
            "rect": rect,
            "width": w,
            "height": h,
            "mean_rgb": [
                (sum_r as f64 / denom).round() as u8,
                (sum_g as f64 / denom).round() as u8,
                (sum_b as f64 / denom).round() as u8
            ],
            "non_white_ratio": ((non_white as f64 / denom) * 10000.0).round() / 10000.0,
            "non_black_ratio": ((non_black as f64 / denom) * 10000.0).round() / 10000.0,
            "unique_quantized_colors": unique_quantized,
            "center_hex": format!("#{cr:02x}{cg:02x}{cb:02x}")
        }))
    }

    pub fn predicted_image_frame_meta(raw: &RawBgraFrame, dpi: u32, req: &ObserveRequest) -> FrameMeta {
        let (iw, ih) = if req.max_edge > 0 && req.zoom_rect.is_none() {
            let max_dim = raw.width.max(raw.height);
            if max_dim > req.max_edge {
                let s = req.max_edge as f64 / max_dim as f64;
                (
                    ((raw.width as f64 * s).round() as u32).max(1),
                    ((raw.height as f64 * s).round() as u32).max(1),
                )
            } else {
                (raw.width, raw.height)
            }
        } else {
            (raw.width, raw.height)
        };
        FrameMeta {
            frame_id: String::new(),
            virtual_rect: raw.virtual_rect,
            image_width: iw,
            image_height: ih,
            dpi,
            captured_at_ms: 0,
            backend: raw.backend.to_string(),
        }
    }

    pub fn fast_sig_for_scope(&self, scope: &str) -> Option<u64> {
        let (raw, _, _) = self.grab_raw_for_scope(scope, None, None, None, None).ok()?;
        Some(fast_quiescence_signature(&raw.bgra, raw.width, raw.height))
    }

    pub fn encode_raw_for_observe(
        &self,
        raw: RawBgraFrame,
        dpi: u32,
        pre_redacted: usize,
        req: &ObserveRequest,
    ) -> Result<CaptureOutcome, AgentError> {

        // Optional lossless 1:1 zoom crop
        if let Some(zr) = req.zoom_rect {
            let input_rect = RectI32::from_array(zr);
            let target_virtual = if let Some(ref fid) = req.diff_from_frame_id {
                if let Some(prev) = self.frames.get(fid) {
                    prev.meta.map_rect_to_virtual(input_rect, CoordSpace::Image)
                } else {
                    input_rect
                }
            } else {
                input_rect
            };

            let local_crop = RectI32::new(
                target_virtual.left - raw.virtual_rect.left,
                target_virtual.top - raw.virtual_rect.top,
                target_virtual.right - raw.virtual_rect.left,
                target_virtual.bottom - raw.virtual_rect.top,
            );
            let (cropped, cw, ch) = crop_bgra(&raw.bgra, raw.width, raw.height, local_crop)?;
            let actual_virtual = raw.virtual_rect.intersect(target_virtual);
            let fmt = if req.format.eq_ignore_ascii_case("jpeg") {
                "jpeg"
            } else {
                "png"
            };
            let mut payload = encode_bgra_frame(
                std::sync::Arc::new(cropped),
                cw,
                ch,
                actual_virtual,
                dpi,
                raw.backend,
                0, // keep 1:1 native resolution on zoom_crop
                fmt,
                req.quality,
                &[],
                true,
                &self.frames,
                None,
            )?;
            payload.redacted_windows = pre_redacted;
            return Ok(CaptureOutcome {
                screen_unchanged: false,
                changed_tiles: None,
                dirty_virtual_rect: Some(actual_virtual),
                image: Some(payload),
            });
        }

        let current_hash = TileGridHash::compute_bgra(&raw.bgra, raw.width, raw.height);
        let mut changed_tiles = None;
        let mut dirty_image_rect = None;

        if let Some(ref prev_id) = req.diff_from_frame_id {
            if let Some(prev) = self.frames.get(prev_id) {
                let (changed, dirty) = prev.tile_hash.diff(&current_hash, 16);
                changed_tiles = Some(changed);
                dirty_image_rect = dirty;

                if changed == 0 && req.diff_only {
                    return Ok(CaptureOutcome {
                        screen_unchanged: true,
                        changed_tiles: Some(0),
                        dirty_virtual_rect: None,
                        image: None,
                    });
                }
            }
        }

        if req.diff_only {
            if let Some(drect) = dirty_image_rect {
                let (cropped, cw, ch) = crop_bgra(&raw.bgra, raw.width, raw.height, drect)?;
                let scale_x = raw.virtual_rect.width() as f64 / raw.width.max(1) as f64;
                let scale_y = raw.virtual_rect.height() as f64 / raw.height.max(1) as f64;
                let dirty_vrect = RectI32::new(
                    raw.virtual_rect.left + (drect.left as f64 * scale_x).floor() as i32,
                    raw.virtual_rect.top + (drect.top as f64 * scale_y).floor() as i32,
                    raw.virtual_rect.left + (drect.right as f64 * scale_x).ceil() as i32,
                    raw.virtual_rect.top + (drect.bottom as f64 * scale_y).ceil() as i32,
                );
                let mut payload = encode_bgra_frame(
                    std::sync::Arc::new(cropped),
                    cw,
                    ch,
                    dirty_vrect,
                    dpi,
                    raw.backend,
                    req.max_edge,
                    &req.format,
                    req.quality,
                    &[],
                    true,
                    &self.frames,
                    None,
                )?;
                payload.redacted_windows = pre_redacted;
                return Ok(CaptureOutcome {
                    screen_unchanged: false,
                    changed_tiles,
                    dirty_virtual_rect: Some(dirty_vrect),
                    image: Some(payload),
                });
            }
        }

        let mut payload = encode_bgra_frame(
            raw.bgra,
            raw.width,
            raw.height,
            raw.virtual_rect,
            dpi,
            raw.backend,
            req.max_edge,
            &req.format,
            req.quality,
            &[],
            false,
            &self.frames,
            Some(current_hash),
        )?;
        payload.redacted_windows = pre_redacted;

        Ok(CaptureOutcome {
            screen_unchanged: changed_tiles == Some(0),
            changed_tiles,
            dirty_virtual_rect: None,
            image: Some(payload),
        })
    }

    pub fn prepare_redacted_raw(
        &self,
        req: &ObserveRequest,
    ) -> Result<(RawBgraFrame, u32, usize), AgentError> {
        let (mut raw, dpi, denied_rects) = self.grab_raw_for_scope(
            &req.scope,
            req.hwnd,
            req.title_match.as_deref(),
            req.rect,
            req.display,
        )?;
        let pre_redacted = if !denied_rects.is_empty() {
            let buf = std::sync::Arc::make_mut(&mut raw.bgra);
            redact_rgba_regions(buf, raw.width, raw.height, raw.virtual_rect, &denied_rects)
        } else {
            0
        };
        Ok((raw, dpi, pre_redacted))
    }

    pub fn capture_for_observe(&self, req: &ObserveRequest) -> Result<CaptureOutcome, AgentError> {
        let (raw, dpi, pre_redacted) = self.prepare_redacted_raw(req)?;
        self.encode_raw_for_observe(raw, dpi, pre_redacted, req)
    }

    /// Watches captured frames until at least one change occurs (or an initial reaction grace
    /// window passes) AND pixels remain tile-hash stable for `quiet_ms`, bounded by `max_wait_ms`.
    pub fn wait_for_quiescence(
        &self,
        scope: &str,
        quiet_ms: u64,
        max_wait_ms: u64,
        require_change: bool,
        abort_gen: u64,
    ) -> Result<(bool, u64), AgentError> {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(max_wait_ms.clamp(20, 30_000));
        let quiet_dur = Duration::from_millis(quiet_ms.clamp(15, 5_000));
        let initial_change_grace = Duration::from_millis(140.min(max_wait_ms));

        let Ok((first_raw, _, _)) = self.grab_raw_for_scope(scope, None, None, None, None) else {
            return Ok((false, started.elapsed().as_millis() as u64));
        };
        let mut last_sig = fast_quiescence_signature(&first_raw.bgra, first_raw.width, first_raw.height);
        let mut saw_change = false;
        let mut stable_since = Instant::now();

        loop {
            self.guard.check_not_aborted(abort_gen)?;
            let now = Instant::now();
            if now >= deadline {
                return Ok((saw_change, started.elapsed().as_millis() as u64));
            }
            thread::sleep(Duration::from_millis(16));

            let Ok((cur_raw, _, _)) = self.grab_raw_for_scope(scope, None, None, None, None) else {
                continue;
            };
            let cur_sig = fast_quiescence_signature(&cur_raw.bgra, cur_raw.width, cur_raw.height);
            if cur_sig != last_sig {
                saw_change = true;
                last_sig = cur_sig;
                stable_since = Instant::now();
                continue;
            }

            if saw_change {
                if stable_since.elapsed() >= quiet_dur {
                    return Ok((true, started.elapsed().as_millis() as u64));
                }
            } else if !require_change && started.elapsed() >= initial_change_grace && stable_since.elapsed() >= quiet_dur {
                return Ok((false, started.elapsed().as_millis() as u64));
            }
        }
    }
}
