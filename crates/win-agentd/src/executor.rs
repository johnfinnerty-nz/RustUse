use crate::apps::AppCatalog;
use crate::capture::CaptureEngine;
use crate::cdp::CdpBridge;
use crate::clipboard;
use crate::events::EventBus;
use crate::input;
use crate::overlay::OverlayController;
use crate::safety::SafetyGuard;
use crate::uia::{UiaEngine, UiaPatternResult};
use crate::win_ops;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use win_agent_proto::{
    ActRequest, ActStep, AgentError, AppRequest, ClipboardRequest, CoordSpace, ErrorCode,
    ImagePayload, ObserveRequest, PointI32, StepResult, ToolExecutionOutput, WaitRequest,
    WindowRequest,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

pub struct EngineContext {
    pub guard: SafetyGuard,
    pub overlay: OverlayController,
    pub capture: CaptureEngine,
    pub events: EventBus,
    pub apps: AppCatalog,
    pub uia: UiaEngine,
    pub cdp: CdpBridge,
    pub action_lock: Mutex<()>,
    pub started_at: Instant,
}

impl EngineContext {
    pub fn new(guard: SafetyGuard) -> Arc<Self> {
        let overlay = OverlayController::start(guard.clone());
        let capture = CaptureEngine::new(guard.clone());
        let events = EventBus::start(guard.clone());
        let apps = AppCatalog::new();
        let uia = UiaEngine::start(guard.clone(), overlay.clone());
        let cdp = CdpBridge::new(guard.config.cdp_ports.clone());
        Arc::new(Self {
            guard,
            overlay,
            capture,
            events,
            apps,
            uia,
            cdp,
            action_lock: Mutex::new(()),
            started_at: Instant::now(),
        })
    }

    pub fn cursor_pos(&self) -> PointI32 {
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            PointI32 { x: pt.x, y: pt.y }
        }
    }

    pub fn handle_observe(&self, mut req: ObserveRequest) -> Result<ToolExecutionOutput, AgentError> {
        self.overlay.refresh_if_active();
        if req.max_edge == 0 && req.zoom_rect.is_none() {
            // Explicit 0 means native 1:1 resolution; keep 0.
        }
        if req.quality == 0 {
            req.quality = self.guard.config.default_jpeg_quality;
        }

        let active_win = win_ops::active_window_info(&self.guard);
        let windows_list = if req.windows {
            Some(win_ops::list_top_level_windows(&self.guard))
        } else {
            None
        };

        let mut image_payload: Option<ImagePayload> = None;
        let mut screen_unchanged = false;
        let mut changed_tiles = None;
        let mut dirty_virtual_rect = None;

        if req.vision {
            let cap = self.capture.capture_for_observe(&req)?;
            screen_unchanged = cap.screen_unchanged;
            changed_tiles = cap.changed_tiles;
            dirty_virtual_rect = cap.dirty_virtual_rect;
            image_payload = cap.image;
        }

        let uia_elements = if req.uia {
            let frame_meta = image_payload.as_ref().map(|img| img.frame.clone());
            let (target_hwnd, target_title) = match req.scope.as_str() {
                "window" => (req.hwnd, req.title_match.as_deref()),
                _ => (active_win.as_ref().map(|w| w.hwnd), None),
            };
            Some(self.uia.query_target(
                target_hwnd,
                target_title,
                req.uia_max_elements,
                frame_meta,
            )?)
        } else {
            None
        };

        let cdp_tabs = if req.cdp_tabs {
            match self.cdp.list_tabs() {
                Ok(tabs) => Some(json!({ "available": true, "tabs": tabs })),
                Err(e) => Some(json!({ "available": false, "reason": e.message })),
            }
        } else {
            None
        };

        let mut summary = json!({
            "ok": true,
            "cursor": self.cursor_pos(),
            "active_window": active_win,
            "displays": win_ops::list_displays(),
        });

        if let Some(ref img) = image_payload {
            summary["frame_id"] = json!(img.frame.frame_id);
            summary["frame"] = json!(img.frame);
            summary["is_dirty_crop"] = json!(img.is_dirty_crop);
            if img.redacted_windows > 0 {
                summary["redacted_windows"] = json!(img.redacted_windows);
            }
        }
        if req.diff_from_frame_id.is_some() {
            summary["screen_unchanged"] = json!(screen_unchanged);
            summary["changed_tiles"] = json!(changed_tiles);
            if let Some(dr) = dirty_virtual_rect {
                summary["dirty_virtual_rect"] = json!(dr);
            }
        }
        if let Some(wins) = windows_list {
            summary["windows"] = json!(wins);
        }
        if let Some(uia_els) = uia_elements {
            summary["uia_count"] = json!(uia_els.len());
            if req.uia_format.eq_ignore_ascii_case("json") {
                summary["uia_format"] = json!("json");
                summary["uia_elements"] = json!(uia_els);
            } else {
                summary["uia_format"] = json!("compact");
                summary["uia_schema"] = json!(win_agent_proto::UIA_COMPACT_SCHEMA);
                summary["uia_compact"] = json!(win_agent_proto::format_uia_compact(&uia_els));
            }
        }
        if let Some(cdp_val) = cdp_tabs {
            summary["cdp"] = cdp_val;
        }

        Ok(ToolExecutionOutput {
            summary_json: summary,
            image: image_payload,
        })
    }

    pub fn handle_wait(&self, req: &WaitRequest, abort_gen: u64) -> Result<Value, AgentError> {
        self.guard.check_not_in_cancel_cooldown()?;
        let timeout_ms = req.timeout_ms.clamp(20, 120_000);
        let timeout = Duration::from_millis(timeout_ms);
        let started = Instant::now();

        match req.kind.as_str() {
            "active_window" => {
                let needle = req
                    .window_title
                    .as_deref()
                    .or(req.match_text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(
                            ErrorCode::InvalidArgument,
                            "window_title or match_text is required for kind='active_window'",
                        )
                    })?
                    .to_ascii_lowercase();

                if let Some(cur) = win_ops::active_window_info(&self.guard) {
                    if cur.title.to_ascii_lowercase().contains(&needle)
                        || cur.process_name.to_ascii_lowercase().contains(&needle)
                    {
                        return Ok(json!({
                            "ok": true,
                            "kind": "active_window",
                            "waited_ms": 0,
                            "window": cur
                        }));
                    }
                }

                let seq = self.events.current_seq();
                let ev = self.events.wait_for_predicate(seq, timeout, abort_gen, |e| {
                    matches!(e.kind, "foreground" | "title_changed" | "window_shown")
                        && (e.title.to_ascii_lowercase().contains(&needle)
                            || e.process_name.to_ascii_lowercase().contains(&needle))
                })?;
                Ok(json!({
                    "ok": true,
                    "kind": "active_window",
                    "waited_ms": started.elapsed().as_millis() as u64,
                    "event": ev
                }))
            }
            "window_opened" => {
                let needle = req
                    .window_title
                    .as_deref()
                    .or(req.match_text.as_deref())
                    .map(str::to_ascii_lowercase);

                if let Some(ref n) = needle {
                    if let Some(existing) = win_ops::list_top_level_windows(&self.guard)
                        .into_iter()
                        .find(|w| {
                            w.title.to_ascii_lowercase().contains(n)
                                || w.process_name.to_ascii_lowercase().contains(n)
                        })
                    {
                        return Ok(json!({
                            "ok": true,
                            "kind": "window_opened",
                            "waited_ms": 0,
                            "window": existing
                        }));
                    }
                }

                let seq = self.events.current_seq();
                let ev = self.events.wait_for_predicate(seq, timeout, abort_gen, |e| {
                    if !matches!(e.kind, "window_shown" | "foreground" | "title_changed") {
                        return false;
                    }
                    if e.title.trim().is_empty() {
                        return false;
                    }
                    match &needle {
                        Some(n) => {
                            e.title.to_ascii_lowercase().contains(n)
                                || e.process_name.to_ascii_lowercase().contains(n)
                        }
                        None => true,
                    }
                })?;
                Ok(json!({
                    "ok": true,
                    "kind": "window_opened",
                    "waited_ms": started.elapsed().as_millis() as u64,
                    "event": ev
                }))
            }
            "focus_changed" => {
                let seq = self.events.current_seq();
                let ev = self.events.wait_for_predicate(seq, timeout, abort_gen, |e| {
                    matches!(e.kind, "focus_changed" | "foreground")
                })?;
                Ok(json!({
                    "ok": true,
                    "kind": "focus_changed",
                    "waited_ms": started.elapsed().as_millis() as u64,
                    "event": ev
                }))
            }
            "title_changed" => {
                let prev_lc = req
                    .match_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                let needle_win = req.window_title.as_deref().map(str::to_ascii_lowercase);

                if let Some(ref prev) = prev_lc {
                    if let Some(cur) = win_ops::active_window_info(&self.guard) {
                        let cur_lc = cur.title.trim().to_ascii_lowercase();
                        let win_matches = needle_win
                            .as_deref()
                            .map(|w| cur_lc.contains(w) || cur.process_name.to_ascii_lowercase().contains(w))
                            .unwrap_or(true);
                        if !cur_lc.is_empty() && cur_lc != *prev && win_matches {
                            return Ok(json!({
                                "ok": true,
                                "kind": "title_changed",
                                "waited_ms": 0,
                                "title": cur.title,
                                "window": cur
                            }));
                        }
                    }
                }

                let seq = self.events.current_seq();
                let ev = self.events.wait_for_predicate(seq, timeout, abort_gen, |e| {
                    if !matches!(e.kind, "title_changed" | "foreground" | "window_shown") {
                        return false;
                    }
                    let t_lc = e.title.trim().to_ascii_lowercase();
                    if t_lc.is_empty() {
                        return false;
                    }
                    if let Some(ref prev) = prev_lc {
                        if t_lc == *prev {
                            return false;
                        }
                    }
                    if let Some(ref w) = needle_win {
                        if !t_lc.contains(w) && !e.process_name.to_ascii_lowercase().contains(w) {
                            return false;
                        }
                    }
                    true
                })?;
                Ok(json!({
                    "ok": true,
                    "kind": "title_changed",
                    "waited_ms": started.elapsed().as_millis() as u64,
                    "title": ev.title,
                    "event": ev
                }))
            }
            "caret_ready" => {
                let deadline = Instant::now() + timeout;
                loop {
                    self.guard.check_not_aborted(abort_gen)?;
                    if let Some(detail) = win_ops::foreground_has_win32_caret() {
                        let source = detail.get("source").cloned().unwrap_or(Value::Null);
                        return Ok(json!({
                            "ok": true,
                            "kind": "caret_ready",
                            "source": source,
                            "waited_ms": started.elapsed().as_millis() as u64,
                            "caret": detail
                        }));
                    }
                    if let Ok(Some(detail)) = self.uia.focused_is_text_input() {
                        let source = detail.get("source").cloned().unwrap_or(Value::Null);
                        return Ok(json!({
                            "ok": true,
                            "kind": "caret_ready",
                            "source": source,
                            "waited_ms": started.elapsed().as_millis() as u64,
                            "caret": detail
                        }));
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(AgentError::new(
                            ErrorCode::Timeout,
                            format!("Timed out after {timeout_ms} ms waiting for text caret or focused text input"),
                        ));
                    }
                    let seq = self.events.current_seq();
                    let rem = (deadline - now).min(Duration::from_millis(16));
                    let _ = self.events.wait_for_predicate(seq, rem, abort_gen, |ev| {
                        matches!(ev.kind, "focus_changed" | "foreground")
                    });
                }
            }
            "screen_changed" => {
                let (changed, waited_ms) = self.capture.wait_for_quiescence(
                    "active_window",
                    20,
                    timeout_ms,
                    true,
                    abort_gen,
                )?;
                if !changed {
                    return Err(AgentError::new(
                        ErrorCode::Timeout,
                        format!("Screen did not change within {timeout_ms} ms"),
                    ));
                }
                Ok(json!({ "ok": true, "kind": "screen_changed", "waited_ms": waited_ms }))
            }
            "screen_settled" => {
                let (changed, waited_ms) = self.capture.wait_for_quiescence(
                    "active_window",
                    req.quiet_ms,
                    timeout_ms,
                    false,
                    abort_gen,
                )?;
                Ok(json!({
                    "ok": true,
                    "kind": "screen_settled",
                    "saw_change": changed,
                    "waited_ms": waited_ms
                }))
            }
            "uia_match" => {
                let deadline = Instant::now() + timeout;
                let mut target_info = win_ops::resolve_target_window(
                    None,
                    req.window_title.as_deref(),
                    &self.guard,
                )
                .ok()
                .map(|w| (w.hwnd, w.pid));

                loop {
                    self.guard.check_not_aborted(abort_gen)?;
                    if target_info.is_none() {
                        target_info = win_ops::resolve_target_window(
                            None,
                            req.window_title.as_deref(),
                            &self.guard,
                        )
                        .ok()
                        .map(|w| (w.hwnd, w.pid));
                    }
                    if let Ok(Some(found)) = self.uia.find_matching_element(
                        req.window_title.as_deref(),
                        req.match_text.clone(),
                        req.role.clone(),
                    ) {
                        return Ok(json!({
                            "ok": true,
                            "kind": "uia_match",
                            "waited_ms": started.elapsed().as_millis() as u64,
                            "element": found
                        }));
                    }
                    if Instant::now() >= deadline {
                        return Err(AgentError::new(
                            ErrorCode::Timeout,
                            format!("Timed out after {timeout_ms} ms waiting for UIA match"),
                        ));
                    }
                    let seq = self.events.current_seq();
                    let min_poll = Duration::from_millis(35).min(deadline - Instant::now());
                    thread::sleep(min_poll);
                    if Instant::now() >= deadline {
                        continue;
                    }
                    let rem = (deadline - Instant::now()).min(Duration::from_millis(80));
                    let filter_hwnd = target_info.map(|(h, _)| h);
                    let filter_pid = target_info.map(|(_, p)| p);
                    let _ = self.events.wait_for_predicate(seq, rem, abort_gen, |ev| {
                        matches!(ev.kind, "foreground" | "window_shown")
                            || filter_hwnd == Some(ev.hwnd)
                            || (filter_pid.is_some() && filter_pid == Some(ev.pid))
                    });
                }
            }
            "cdp_selector" => {
                let sel = req.match_text.as_deref().ok_or_else(|| {
                    AgentError::new(
                        ErrorCode::InvalidArgument,
                        "match_text (CSS selector) is required for kind='cdp_selector'",
                    )
                })?;
                self.cdp
                    .wait_selector(sel, timeout_ms, req.window_title.as_deref())
            }
            other => Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Unsupported wait kind: {other}"),
            )),
        }
    }

    pub fn execute_single_step(
        &self,
        step: &ActStep,
        default_frame_id: Option<&str>,
        default_space: CoordSpace,
        abort_gen: u64,
    ) -> Result<Value, AgentError> {
        self.guard.check_not_aborted(abort_gen)?;
        let fid = step.frame_id.as_deref().or(default_frame_id);
        let space = step.coord_space.unwrap_or(default_space);

        let resolve_xy = |x_opt: Option<f64>, y_opt: Option<f64>| -> Result<Option<PointI32>, AgentError> {
            match (x_opt, y_opt) {
                (Some(x), Some(y)) => Ok(Some(self.capture.resolve_point(x, y, fid, space)?)),
                (None, None) => Ok(None),
                _ => Err(AgentError::new(
                    ErrorCode::InvalidArgument,
                    "Both x and y must be provided together",
                )),
            }
        };

        let op = step.op.trim().to_ascii_lowercase();
        match op.as_str() {
            "click" | "double_click" | "right_click" | "middle_click" => {
                let pt = resolve_xy(step.x, step.y)?.ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, format!("{op} requires x and y"))
                })?;
                let (btn, clicks) = match op.as_str() {
                    "double_click" => (step.button.as_deref().unwrap_or("left"), 2),
                    "right_click" => ("right", 1),
                    "middle_click" => ("middle", 1),
                    _ => (step.button.as_deref().unwrap_or("left"), 1),
                };
                input::click_at(pt, btn, clicks, &self.guard, Some(&self.overlay))?;
                Ok(json!({ "virtual_point": pt, "button": btn, "clicks": clicks }))
            }
            "move" => {
                let pt = resolve_xy(step.x, step.y)?.ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, "move requires x and y")
                })?;
                input::move_cursor(pt, &self.guard, Some(&self.overlay))?;
                Ok(json!({ "virtual_point": pt }))
            }
            "drag" => {
                let from = match resolve_xy(step.x, step.y)? {
                    Some(p) => p,
                    None => self.cursor_pos(),
                };
                let to = resolve_xy(step.to_x, step.to_y)?.ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, "drag requires to_x and to_y")
                })?;
                let dur = step.duration_ms.unwrap_or(16);
                let btn = step.button.as_deref().unwrap_or("left");
                input::drag_between(
                    from,
                    to,
                    btn,
                    dur,
                    abort_gen,
                    &self.guard,
                    Some(&self.overlay),
                )?;
                Ok(json!({ "from": from, "to": to, "duration_ms": dur }))
            }
            "polyline" => {
                if step.points.len() < 2 {
                    return Err(AgentError::new(
                        ErrorCode::InvalidArgument,
                        "polyline requires points array with at least 2 [x, y] entries",
                    ));
                }
                let mut resolved = Vec::with_capacity(step.points.len());
                for &[px, py] in &step.points {
                    resolved.push(self.capture.resolve_point(px, py, fid, space)?);
                }
                let dur = step.duration_ms.unwrap_or(0);
                let btn = step.button.as_deref().unwrap_or("left");
                input::polyline_stroke(
                    &resolved,
                    btn,
                    dur,
                    abort_gen,
                    &self.guard,
                    Some(&self.overlay),
                )?;
                Ok(json!({ "points": resolved.len(), "duration_ms": dur }))
            }
            "scroll" => {
                let pt = resolve_xy(step.x, step.y)?;
                let dx = step.delta_x.unwrap_or(0);
                let dy = step.delta_y.unwrap_or(-3);
                input::scroll_at(pt, dx, dy, &self.guard, Some(&self.overlay))?;
                Ok(json!({ "virtual_point": pt, "delta_x": dx, "delta_y": dy }))
            }
            "type" => {
                let pt = resolve_xy(step.x, step.y)?;
                let txt = step.text.as_deref().unwrap_or("");
                input::type_text(
                    pt,
                    txt,
                    step.clear,
                    step.press_enter,
                    &self.guard,
                    Some(&self.overlay),
                )?;
                Ok(json!({ "chars": txt.chars().count(), "clear": step.clear, "press_enter": step.press_enter }))
            }
            "hotkey" => {
                let chord = step
                    .keys
                    .as_deref()
                    .or(step.text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(ErrorCode::InvalidArgument, "hotkey requires keys (e.g. 'ctrl+s')")
                    })?;
                input::send_hotkey(chord, &self.guard)?;
                Ok(json!({ "keys": chord }))
            }
            "key_down" | "key_up" => {
                let k = step
                    .keys
                    .as_deref()
                    .or(step.text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(ErrorCode::InvalidArgument, format!("{op} requires keys"))
                    })?;
                input::send_single_key_state(k, op == "key_down", &self.guard)?;
                Ok(json!({ "key": k, "down": op == "key_down" }))
            }
            "uia_invoke" | "uia_set_value" | "uia_toggle" | "uia_select" | "uia_expand"
            | "uia_collapse" | "uia_scroll" | "uia_focus" => {
                let rid = step.ref_id.as_deref().ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, format!("{op} requires ref_id"))
                })?;
                let res = self.uia.execute_pattern(
                    &op,
                    rid,
                    step.text.clone(),
                    step.delta_x.unwrap_or(0),
                    step.delta_y.unwrap_or(0),
                )?;
                match res {
                    UiaPatternResult::Done(val) => Ok(val),
                    UiaPatternResult::FallbackTypeAt { center } => {
                        let txt = step.text.as_deref().unwrap_or("");
                        input::type_text(
                            Some(center),
                            txt,
                            true,
                            step.press_enter,
                            &self.guard,
                            Some(&self.overlay),
                        )?;
                        Ok(json!({
                            "ok": true,
                            "ref_id": rid,
                            "fallback": "send_input_at_center",
                            "center": center
                        }))
                    }
                    UiaPatternResult::FallbackClickAt { center } => {
                        input::click_at(center, "left", 1, &self.guard, Some(&self.overlay))?;
                        Ok(json!({
                            "ok": true,
                            "ref_id": rid,
                            "fallback": "click_at_center",
                            "center": center
                        }))
                    }
                }
            }
            "focus_window" => {
                let win = win_ops::resolve_target_window(
                    step.hwnd,
                    step.title_match.as_deref().or(step.text.as_deref()),
                    &self.guard,
                )?;
                win_ops::focus_window(&win, &self.guard)?;
                Ok(json!({ "focused_hwnd": win.hwnd, "title": win.title }))
            }
            "wait_event" => {
                let wreq = WaitRequest {
                    kind: step
                        .kind
                        .clone()
                        .unwrap_or_else(|| "active_window".to_string()),
                    match_text: step.text.clone(),
                    window_title: step.title_match.clone(),
                    role: None,
                    quiet_ms: step.quiet_ms.unwrap_or(100),
                    timeout_ms: step.timeout_ms.unwrap_or(5_000),
                };
                self.handle_wait(&wreq, abort_gen)
            }
            "wait_settle" => {
                let quiet = step.quiet_ms.unwrap_or(100);
                let max_w = step.timeout_ms.unwrap_or(800);
                let (saw_change, waited_ms) = self.capture.wait_for_quiescence(
                    "active_window",
                    quiet,
                    max_w,
                    false,
                    abort_gen,
                )?;
                Ok(json!({ "saw_change": saw_change, "waited_ms": waited_ms }))
            }
            "sleep_ms" => {
                let ms = step.duration_ms.unwrap_or(50).min(10_000);
                crate::timing::sleep_precise_abortable(ms, abort_gen, &self.guard)?;
                Ok(json!({ "slept_ms": ms }))
            }
            "cdp_attach" => {
                let q = step
                    .tab_id
                    .as_deref()
                    .or(step.url.as_deref())
                    .or(step.text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(
                            ErrorCode::InvalidArgument,
                            "cdp_attach requires tab_id, url, or text",
                        )
                    })?;
                let tab = self.cdp.attach_tab(q)?;
                Ok(json!(tab))
            }
            "cdp_eval" => {
                let expr = step.text.as_deref().ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, "cdp_eval requires text (JS expression)")
                })?;
                let val = self.cdp.eval_js(expr, step.tab_id.as_deref())?;
                Ok(json!({ "value": val }))
            }
            "cdp_click" => {
                let sel = step
                    .selector
                    .as_deref()
                    .or(step.text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(ErrorCode::InvalidArgument, "cdp_click requires selector")
                    })?;
                self.cdp.click_selector(sel, step.tab_id.as_deref())
            }
            "cdp_fill" => {
                let sel = step.selector.as_deref().ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, "cdp_fill requires selector")
                })?;
                let txt = step.text.as_deref().unwrap_or("");
                self.cdp.fill_selector(sel, txt, step.tab_id.as_deref())
            }
            "cdp_navigate" => {
                let u = step
                    .url
                    .as_deref()
                    .or(step.text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(ErrorCode::InvalidArgument, "cdp_navigate requires url")
                    })?;
                self.cdp.navigate(u, step.tab_id.as_deref())
            }
            "cdp_wait_selector" => {
                let sel = step
                    .selector
                    .as_deref()
                    .or(step.text.as_deref())
                    .ok_or_else(|| {
                        AgentError::new(ErrorCode::InvalidArgument, "cdp_wait_selector requires selector")
                    })?;
                self.cdp.wait_selector(
                    sel,
                    step.timeout_ms.unwrap_or(5_000),
                    step.tab_id.as_deref(),
                )
            }
            "cdp_ax_tree" => self.cdp.ax_tree(step.tab_id.as_deref(), 200),
            other => Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Unknown act step op: '{other}'"),
            )),
        }
    }

    pub fn handle_act(&self, req: ActRequest) -> Result<ToolExecutionOutput, AgentError> {
        self.guard.check_not_in_cancel_cooldown()?;
        let max_steps = self.guard.config.max_batch_steps;
        if req.steps.len() > max_steps {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Batch length {} exceeds max_batch_steps ({max_steps})", req.steps.len()),
            ));
        }

        let _lock = self
            .action_lock
            .lock()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "Action mutex poisoned"))?;
        let abort_gen = self.guard.current_abort_gen();
        let _lease = self.overlay.begin_invocation(true);

        // Optional baseline hash capture before mutating if post-action dirty_crop or diff_only is requested
        let baseline_frame_id = if let Some(ref after) = req.after {
            if after.diff_only || after.capture == "dirty_crop" {
                let scope = if after.capture == "full" {
                    "full"
                } else {
                    "active_window"
                };
                let pre_obs = ObserveRequest {
                    scope: scope.to_string(),
                    vision: true,
                    uia: false,
                    windows: false,
                    max_edge: after.max_edge.unwrap_or(self.guard.config.default_max_edge),
                    format: after.format.clone().unwrap_or_else(|| "jpeg".to_string()),
                    quality: after.quality.unwrap_or(self.guard.config.default_jpeg_quality),
                    ..ObserveRequest::default()
                };
                self.capture
                    .capture_for_observe(&pre_obs)
                    .ok()
                    .and_then(|c| c.image.map(|i| i.frame.frame_id))
            } else {
                None
            }
        } else {
            None
        };

        let mut results = Vec::with_capacity(req.steps.len());
        for (idx, step) in req.steps.iter().enumerate() {
            let t_step = Instant::now();
            match self.execute_single_step(
                step,
                req.frame_id.as_deref(),
                req.coord_space,
                abort_gen,
            ) {
                Ok(detail) => {
                    results.push(StepResult {
                        index: idx,
                        op: step.op.clone(),
                        ok: true,
                        elapsed_ms: (t_step.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
                        detail: Some(detail),
                        error: None,
                    });
                }
                Err(err) => {
                    let err_with_idx = err.clone().with_step(idx);
                    results.push(StepResult {
                        index: idx,
                        op: step.op.clone(),
                        ok: false,
                        elapsed_ms: (t_step.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
                        detail: None,
                        error: Some(err_with_idx.clone()),
                    });
                    if req.abort_on_error {
                        return Err(err_with_idx);
                    }
                }
            }
        }

        let mut post_image = None;
        let mut post_obs_summary = None;

        if let Some(after) = req.after {
            let cap_mode = after.capture.to_ascii_lowercase();
            if cap_mode != "none" && !cap_mode.is_empty() {
                let scope = if cap_mode == "full" {
                    "full"
                } else {
                    "active_window"
                };
                let mut settle_info = None;
                if after.wait_settle_ms > 0 {
                    if let Ok((changed, waited)) = self.capture.wait_for_quiescence(
                        scope,
                        after.wait_settle_ms,
                        after.max_wait_ms,
                        false,
                        abort_gen,
                    ) {
                        settle_info = Some(json!({ "saw_change": changed, "waited_ms": waited }));
                    }
                }
                let obs_req = ObserveRequest {
                    scope: scope.to_string(),
                    vision: true,
                    uia: after.uia,
                    uia_format: after.uia_format.unwrap_or_else(|| "compact".to_string()),
                    windows: false,
                    max_edge: after.max_edge.unwrap_or(self.guard.config.default_max_edge),
                    format: after.format.unwrap_or_else(|| "jpeg".to_string()),
                    quality: after.quality.unwrap_or(self.guard.config.default_jpeg_quality),
                    diff_from_frame_id: baseline_frame_id,
                    diff_only: after.diff_only || cap_mode == "dirty_crop",
                    ..ObserveRequest::default()
                };
                if let Ok(mut obs_out) = self.handle_observe(obs_req) {
                    if let Some(si) = settle_info {
                        obs_out.summary_json["settle"] = si;
                    }
                    post_image = obs_out.image;
                    post_obs_summary = Some(obs_out.summary_json);
                }
            }
        }

        let mut summary = json!({
            "ok": results.iter().all(|r| r.ok),
            "steps_executed": results.len(),
            "steps": results,
        });
        if let Some(post) = post_obs_summary {
            if let Some(fid) = post.get("frame_id") {
                summary["frame_id"] = fid.clone();
            }
            summary["after"] = post;
        }

        Ok(ToolExecutionOutput {
            summary_json: summary,
            image: post_image,
        })
    }

    pub fn handle_window(&self, req: &WindowRequest) -> Result<ToolExecutionOutput, AgentError> {
        let _lease = if req.action == "list" {
            self.overlay.refresh_if_active();
            None
        } else {
            self.guard.check_not_in_cancel_cooldown()?;
            Some(self.overlay.begin_invocation(false))
        };
        let val = win_ops::execute_window_action(req, &self.guard)?;
        Ok(ToolExecutionOutput {
            summary_json: val,
            image: None,
        })
    }

    pub fn handle_app(&self, req: &AppRequest) -> Result<ToolExecutionOutput, AgentError> {
        let _lease = if req.action == "list_installed" {
            self.overlay.refresh_if_active();
            None
        } else {
            self.guard.check_not_in_cancel_cooldown()?;
            Some(self.overlay.begin_invocation(false))
        };
        let val = self.apps.execute(req, &self.events, &self.guard)?;
        Ok(ToolExecutionOutput {
            summary_json: val,
            image: None,
        })
    }

    pub fn handle_clipboard(&self, req: &ClipboardRequest) -> Result<ToolExecutionOutput, AgentError> {
        let val = clipboard::execute_clipboard_action(req)?;
        Ok(ToolExecutionOutput {
            summary_json: val,
            image: None,
        })
    }
}
