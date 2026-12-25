use crate::executor::EngineContext;
use crate::input;
use crate::win_ops;
use rquickjs::{Context, Function, Runtime};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use win_agent_proto::{
    ActStep, AgentError, AppRequest, ClipboardRequest, CoordSpace, ErrorCode, ImagePayload,
    ObserveRequest, PointI32, RectI32, RunScriptRequest, ToolExecutionOutput, WaitRequest,
    WindowRequest,
};

const JS_SDK_PRELUDE: &str = r#"
(function(g) {
  function callHost(op, args) {
    const raw = g.__winagent_host_call(op, JSON.stringify(args === undefined ? {} : args));
    const parsed = JSON.parse(raw);
    if (!parsed.ok) {
      const err = new Error(parsed.error.message || "WinAgent host error");
      err.code = parsed.error.code || "INTERNAL_ERROR";
      throw err;
    }
    return parsed.data;
  }

  function unwrapFast(errStr) {
    if (!errStr) return { ok: true };
    const parsed = JSON.parse(errStr);
    const err = new Error(parsed.message || "WinAgent host error");
    err.code = parsed.code || "INTERNAL_ERROR";
    throw err;
  }

  function isVirtualOpts(opts) {
    return !opts || (!opts.frame_id && (!opts.coord_space || opts.coord_space === "virtual"));
  }

  g.console = {
    log: (...items) => callHost("log", {
      msg: items.map(x => typeof x === "string" ? x : JSON.stringify(x)).join(" ")
    }),
    warn: (...items) => callHost("log", {
      msg: "[WARN] " + items.map(x => typeof x === "string" ? x : JSON.stringify(x)).join(" ")
    }),
    error: (...items) => callHost("log", {
      msg: "[ERR] " + items.map(x => typeof x === "string" ? x : JSON.stringify(x)).join(" ")
    })
  };

  g.screen = {
    capture: (opts = {}) => callHost("observe", Object.assign({ vision: true, uia: false, windows: false }, opts)),
    observe: (opts = {}) => callHost("observe", opts),
    cursor: () => callHost("cursor", {}),
    pixel: (x, y, opts = {}) => callHost("pixel", Object.assign({ x, y }, opts)),
    sampleRect: (rect, opts = {}) => callHost("sample_rect", Object.assign({ rect }, opts)),
    ocr: (opts = {}) => callHost("ocr", opts),
    findText: (text, opts = {}) => callHost("find_text", Object.assign({ text: String(text) }, opts)),
    clickText: (text, opts = {}) => {
      const m = callHost("find_text", Object.assign({ text: String(text) }, opts));
      if (!m || !m.found) throw new Error("OCR text not found: " + text);
      g.input.click(m.center.x, m.center.y, opts);
      return m;
    }
  };

  g.win = {
    list: () => callHost("window", { action: "list" }).windows,
    active: () => callHost("active_window", {}),
    focus: (target) => typeof target === "number"
      ? callHost("window", { action: "focus", hwnd: target })
      : callHost("window", { action: "focus", title_match: String(target) }),
    moveResize: (target, rect) => typeof target === "number"
      ? callHost("window", { action: "move_resize", hwnd: target, rect })
      : callHost("window", { action: "move_resize", title_match: String(target), rect }),
    minimize: (target) => typeof target === "number"
      ? callHost("window", { action: "minimize", hwnd: target })
      : callHost("window", { action: "minimize", title_match: String(target) }),
    maximize: (target) => typeof target === "number"
      ? callHost("window", { action: "maximize", hwnd: target })
      : callHost("window", { action: "maximize", title_match: String(target) }),
    restore: (target) => typeof target === "number"
      ? callHost("window", { action: "restore", hwnd: target })
      : callHost("window", { action: "restore", title_match: String(target) }),
    close: (target) => typeof target === "number"
      ? callHost("window", { action: "close", hwnd: target })
      : callHost("window", { action: "close", title_match: String(target) })
  };

  g.uia = {
    query: (opts = {}) => callHost("uia_query", opts),
    invoke: (ref_id) => callHost("step", { op: "uia_invoke", ref_id }),
    setValue: (ref_id, text, press_enter = false) => callHost("step", { op: "uia_set_value", ref_id, text: String(text), press_enter }),
    toggle: (ref_id) => callHost("step", { op: "uia_toggle", ref_id }),
    select: (ref_id) => callHost("step", { op: "uia_select", ref_id }),
    expand: (ref_id) => callHost("step", { op: "uia_expand", ref_id }),
    collapse: (ref_id) => callHost("step", { op: "uia_collapse", ref_id }),
    scroll: (ref_id, delta_x = 0, delta_y = -1) => callHost("step", { op: "uia_scroll", ref_id, delta_x, delta_y }),
    focus: (ref_id) => callHost("step", { op: "uia_focus", ref_id })
  };

  g.input = {
    click: (x, y, opts = {}) => isVirtualOpts(opts)
      ? unwrapFast(g.__winagent_fast_click(x, y, opts.button || "left", 1))
      : callHost("step", Object.assign({ op: "click", x, y }, opts)),
    doubleClick: (x, y, opts = {}) => isVirtualOpts(opts)
      ? unwrapFast(g.__winagent_fast_click(x, y, opts.button || "left", 2))
      : callHost("step", Object.assign({ op: "double_click", x, y }, opts)),
    rightClick: (x, y, opts = {}) => isVirtualOpts(opts)
      ? unwrapFast(g.__winagent_fast_click(x, y, "right", 1))
      : callHost("step", Object.assign({ op: "right_click", x, y }, opts)),
    move: (x, y, opts = {}) => isVirtualOpts(opts)
      ? unwrapFast(g.__winagent_fast_move(x, y))
      : callHost("step", Object.assign({ op: "move", x, y }, opts)),
    drag: (x, y, to_x, to_y, opts = {}) => isVirtualOpts(opts)
      ? unwrapFast(g.__winagent_fast_drag(x, y, to_x, to_y, opts.button || "left", opts.duration_ms === undefined ? 16 : opts.duration_ms))
      : callHost("step", Object.assign({ op: "drag", x, y, to_x, to_y }, opts)),
    polyline: (points, opts = {}) => callHost("step", Object.assign({ op: "polyline", points }, opts)),
    batch: (steps, opts = {}) => callHost("batch", Object.assign({ steps }, opts)),
    scroll: (delta_y = -3, opts = {}) => callHost("step", Object.assign({ op: "scroll", delta_y }, opts)),
    type: (text, opts = {}) => callHost("step", Object.assign({ op: "type", text: String(text) }, opts)),
    hotkey: (keys) => callHost("step", { op: "hotkey", keys: String(keys) }),
    sleep: (duration_ms) => unwrapFast(g.__winagent_fast_sleep(duration_ms === undefined ? 0 : duration_ms))
  };

  g.wait = {
    event: (opts) => callHost("wait", opts),
    activeWindow: (window_title, timeout_ms = 5000) => callHost("wait", { kind: "active_window", window_title, timeout_ms }),
    windowOpened: (window_title, timeout_ms = 5000) => callHost("wait", { kind: "window_opened", window_title, timeout_ms }),
    titleChanged: (previous_title, timeout_ms = 2000) => callHost("wait", { kind: "title_changed", match_text: previous_title === undefined ? undefined : String(previous_title), timeout_ms }),
    caretReady: (timeout_ms = 2000) => callHost("wait", { kind: "caret_ready", timeout_ms }),
    ocrText: (match_text, opts = {}) => callHost("wait", Object.assign({ kind: "ocr_text", match_text: String(match_text) }, typeof opts === "number" ? { timeout_ms: opts } : opts)),
    any: (conditions, timeout_ms = 5000) => callHost("wait", { kind: "any", any: conditions, timeout_ms }),
    settle: (quiet_ms = 100, timeout_ms = 800) => callHost("wait", { kind: "screen_settled", quiet_ms, timeout_ms }),
    uiaMatch: (match_text, opts = {}) => callHost("wait", Object.assign({ kind: "uia_match", match_text }, opts))
  };

  g.recipe = {
    list: () => callHost("recipe_list", {}).recipes,
    get: (name) => callHost("recipe_get", { name: String(name) }),
    save: (spec) => callHost("recipe_save", spec),
    delete: (name) => callHost("recipe_delete", { name: String(name) }),
    run: (name, params = {}) => {
      const rec = callHost("recipe_get", { name: String(name) });
      const fn = new Function("params", rec.code);
      return fn.call(g, params || {});
    }
  };

  g.app = {
    launch: (name, wait_window_ms = 3000) => callHost("app", { action: "launch", name, wait_window_ms }),
    launchExe: (exe, args = [], opts = {}) => callHost("app", Object.assign({ action: "launch_exe", exe, args }, opts)),
    listInstalled: (name) => callHost("app", { action: "list_installed", name }).apps
  };

  g.clipboard = {
    get: () => callHost("clipboard", { action: "get" }).text,
    getText: () => callHost("clipboard", { action: "get" }).text,
    set: (text) => callHost("clipboard", { action: "set", text: String(text) }),
    setText: (text) => callHost("clipboard", { action: "set", text: String(text) }),
    setImage: (src) => {
      const s = String(src || "");
      const looksLikeBase64 = s.startsWith("data:image/") || (s.length > 260 && !s.includes("\\") && !s.includes("/"));
      return looksLikeBase64
        ? callHost("clipboard", { action: "set_image", image_base64: s })
        : callHost("clipboard", { action: "set_image", image_path: s });
    },
    pasteImage: (src) => {
      const info = g.clipboard.setImage(src);
      g.input.hotkey("ctrl+v");
      return info;
    },
    clear: () => callHost("clipboard", { action: "clear" })
  };

  g.cdp = {
    tabs: () => callHost("cdp_tabs", {}),
    attach: (query) => callHost("step", { op: "cdp_attach", text: String(query) }),
    eval: (expression, tab_id) => callHost("step", { op: "cdp_eval", text: String(expression), tab_id }).value,
    click: (selector, tab_id) => callHost("step", { op: "cdp_click", selector: String(selector), tab_id }),
    fill: (selector, text, tab_id) => callHost("step", { op: "cdp_fill", selector: String(selector), text: String(text), tab_id }),
    navigate: (url, tab_id) => callHost("step", { op: "cdp_navigate", url: String(url), tab_id }),
    waitSelector: (selector, timeout_ms = 5000, tab_id) => callHost("step", { op: "cdp_wait_selector", selector: String(selector), timeout_ms, tab_id }),
    axTree: (tab_id) => callHost("step", { op: "cdp_ax_tree", tab_id }),
    ax_tree: (tab_id) => callHost("step", { op: "cdp_ax_tree", tab_id })
  };

  g.desk = { screen: g.screen, win: g.win, uia: g.uia, input: g.input, wait: g.wait, app: g.app, clipboard: g.clipboard, cdp: g.cdp, recipe: g.recipe };

  g.__winagent_run = function(userCode) {
    let val;
    try {
      val = (0, eval)(userCode);
    } catch (e) {
      if (e instanceof SyntaxError && /return/i.test(String(e.message || ""))) {
        const fn = new Function(userCode);
        val = fn.call(g);
      } else {
        throw e;
      }
    }
    const serialized = JSON.stringify(val === undefined ? null : val);
    return serialized === undefined ? "null" : serialized;
  };
})(globalThis);
"#;

struct ActiveRunState {
    abort_gen: u64,
    deadline: Instant,
    max_actions: u32,
    actions_used: u32,
    logs: Vec<String>,
    last_image: Option<ImagePayload>,
    fatal_error: Option<AgentError>,
}

struct JsSession {
    // Drop QuickJS context and captured Arc<EngineContext> closures before freeing runtime.
    ctx: Context,
    rt: Runtime,
    run_state: Arc<Mutex<ActiveRunState>>,
}

struct ReplJob {
    req: RunScriptRequest,
    reply: Sender<Result<ToolExecutionOutput, AgentError>>,
}

struct ReplWorkerInner {
    tx: Option<Sender<ReplJob>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ReplWorkerInner {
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
pub struct ReplManager {
    inner: Arc<ReplWorkerInner>,
}

impl ReplManager {
    pub fn start(engine: Arc<EngineContext>) -> Self {
        let (tx, rx) = mpsc::channel::<ReplJob>();
        let handle = std::thread::Builder::new()
            .name("win-agent-repl".to_string())
            .spawn(move || run_repl_worker(rx, engine))
            .expect("failed to spawn QuickJS-NG REPL worker");
        Self {
            inner: Arc::new(ReplWorkerInner {
                tx: Some(tx),
                handle: Some(handle),
            }),
        }
    }

    pub fn execute(&self, req: RunScriptRequest) -> Result<ToolExecutionOutput, AgentError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| AgentError::new(ErrorCode::InternalError, "REPL worker channel closed"))?
            .send(ReplJob {
                req,
                reply: reply_tx,
            })
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "REPL worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "REPL worker dropped response"))?
    }
}

fn create_sandboxed_session(engine: Arc<EngineContext>) -> Result<JsSession, AgentError> {
    let rt = Runtime::new()
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS Runtime::new failed: {e}")))?;
    rt.set_memory_limit(64 * 1024 * 1024);
    rt.set_max_stack_size(1024 * 1024);

    let ctx = Context::full(&rt)
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS Context::full failed: {e}")))?;

    let run_state = Arc::new(Mutex::new(ActiveRunState {
        abort_gen: 0,
        deadline: Instant::now() + Duration::from_secs(15),
        max_actions: 200,
        actions_used: 0,
        logs: Vec::new(),
        last_image: None,
        fatal_error: None,
    }));

    let state_for_bridge = Arc::clone(&run_state);
    let eng_for_bridge = Arc::clone(&engine);

    ctx.with(|qctx| -> Result<(), AgentError> {
        let globals = qctx.globals();
        let host_fn = Function::new(
            qctx.clone(),
            move |op: String, args_json: String| -> String {
                let envelope = dispatch_js_host_call(&eng_for_bridge, &state_for_bridge, &op, &args_json);
                serde_json::to_string(&envelope)
                    .unwrap_or_else(|_| r#"{"ok":false,"error":{"code":"INTERNAL_ERROR","message":"serialize failed"}}"#.to_string())
            },
        )
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS Function::new failed: {e}")))?;

        globals
            .set("__winagent_host_call", host_fn)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS set host_call failed: {e}")))?;

        let st_click = Arc::clone(&run_state);
        let eng_click = Arc::clone(&engine);
        let fast_click = Function::new(
            qctx.clone(),
            move |x: f64, y: f64, button: String, clicks: u32| -> String {
                let res = begin_fast_action(&eng_click, &st_click, 1).and_then(|_| {
                    let pt = PointI32 {
                        x: x.round() as i32,
                        y: y.round() as i32,
                    };
                    input::click_at(pt, &button, clicks, &eng_click.guard, Some(&eng_click.overlay))
                });
                encode_fast_err(res)
            },
        )
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS fast_click failed: {e}")))?;
        globals
            .set("__winagent_fast_click", fast_click)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS set fast_click failed: {e}")))?;

        let st_move = Arc::clone(&run_state);
        let eng_move = Arc::clone(&engine);
        let fast_move = Function::new(qctx.clone(), move |x: f64, y: f64| -> String {
            let res = begin_fast_action(&eng_move, &st_move, 1).and_then(|_| {
                let pt = PointI32 {
                    x: x.round() as i32,
                    y: y.round() as i32,
                };
                input::move_cursor(pt, &eng_move.guard, Some(&eng_move.overlay))
            });
            encode_fast_err(res)
        })
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS fast_move failed: {e}")))?;
        globals
            .set("__winagent_fast_move", fast_move)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS set fast_move failed: {e}")))?;

        let st_drag = Arc::clone(&run_state);
        let eng_drag = Arc::clone(&engine);
        let fast_drag = Function::new(
            qctx.clone(),
            move |x1: f64, y1: f64, x2: f64, y2: f64, button: String, duration_ms: f64| -> String {
                let res = begin_fast_action(&eng_drag, &st_drag, 1).and_then(|abort_gen| {
                    let from = PointI32 {
                        x: x1.round() as i32,
                        y: y1.round() as i32,
                    };
                    let to = PointI32 {
                        x: x2.round() as i32,
                        y: y2.round() as i32,
                    };
                    let dur = duration_ms.max(0.0).round() as u64;
                    input::drag_between(
                        from,
                        to,
                        &button,
                        dur,
                        abort_gen,
                        &eng_drag.guard,
                        Some(&eng_drag.overlay),
                    )
                });
                encode_fast_err(res)
            },
        )
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS fast_drag failed: {e}")))?;
        globals
            .set("__winagent_fast_drag", fast_drag)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS set fast_drag failed: {e}")))?;

        let st_sleep = Arc::clone(&run_state);
        let eng_sleep = Arc::clone(&engine);
        let fast_sleep = Function::new(qctx.clone(), move |duration_ms: f64| -> String {
            let res = begin_fast_action(&eng_sleep, &st_sleep, 0).and_then(|abort_gen| {
                let ms = (duration_ms.max(0.0).round() as u64).min(10_000);
                crate::timing::sleep_precise_abortable(ms, abort_gen, &eng_sleep.guard)
            });
            encode_fast_err(res)
        })
        .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS fast_sleep failed: {e}")))?;
        globals
            .set("__winagent_fast_sleep", fast_sleep)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS set fast_sleep failed: {e}")))?;

        qctx.eval::<(), _>(JS_SDK_PRELUDE)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("QuickJS prelude eval failed: {e}")))?;
        Ok(())
    })?;

    Ok(JsSession { rt, ctx, run_state })
}

fn begin_fast_action(
    engine: &EngineContext,
    run_state: &Arc<Mutex<ActiveRunState>>,
    cost: u32,
) -> Result<u64, AgentError> {
    let mut st = run_state
        .lock()
        .map_err(|_| AgentError::new(ErrorCode::InternalError, "REPL state poisoned"))?;
    if let Err(aborted) = engine.guard.check_not_aborted(st.abort_gen) {
        st.fatal_error = Some(aborted.clone());
        return Err(aborted);
    }
    if Instant::now() >= st.deadline {
        let err = AgentError::new(ErrorCode::Timeout, "Script execution deadline exceeded");
        st.fatal_error = Some(err.clone());
        return Err(err);
    }
    if cost > 0 {
        if st.actions_used + cost > st.max_actions {
            let err = AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Script exceeded max_actions budget ({})", st.max_actions),
            );
            st.fatal_error = Some(err.clone());
            return Err(err);
        }
        st.actions_used += cost;
    }
    Ok(st.abort_gen)
}

fn encode_fast_err(res: Result<(), AgentError>) -> String {
    match res {
        Ok(()) => String::new(),
        Err(e) => serde_json::to_string(&e)
            .unwrap_or_else(|_| r#"{"code":"INTERNAL_ERROR","message":"fast action failed"}"#.to_string()),
    }
}

fn dispatch_js_host_call(
    engine: &EngineContext,
    run_state: &Arc<Mutex<ActiveRunState>>,
    op: &str,
    args_json: &str,
) -> Value {
    let abort_gen = {
        let Ok(mut st) = run_state.lock() else {
            return json!({ "ok": false, "error": { "code": "INTERNAL_ERROR", "message": "REPL state poisoned" } });
        };
        if let Err(aborted) = engine.guard.check_not_aborted(st.abort_gen) {
            st.fatal_error = Some(aborted.clone());
            return json!({ "ok": false, "error": aborted });
        }
        if Instant::now() >= st.deadline {
            let err = AgentError::new(ErrorCode::Timeout, "Script execution deadline exceeded");
            st.fatal_error = Some(err.clone());
            return json!({ "ok": false, "error": err });
        }
        if op == "log" {
            if let Ok(v) = serde_json::from_str::<Value>(args_json) {
                if let Some(m) = v.get("msg").and_then(Value::as_str) {
                    if st.logs.len() < 200 {
                        st.logs.push(m.to_string());
                    }
                }
            }
            return json!({ "ok": true, "data": null });
        }
        let is_mutating = matches!(op, "step" | "window" | "app" | "clipboard");
        if is_mutating {
            if st.actions_used >= st.max_actions {
                let err = AgentError::new(
                    ErrorCode::InvalidArgument,
                    format!("Script exceeded max_actions budget ({})", st.max_actions),
                );
                st.fatal_error = Some(err.clone());
                return json!({ "ok": false, "error": err });
            }
            st.actions_used += 1;
        }
        st.abort_gen
    };

    let args_val: Value = serde_json::from_str(args_json).unwrap_or_else(|_| json!({}));

    let res: Result<Value, AgentError> = match op {
        "cursor" => Ok(json!(engine.cursor_pos())),
        "active_window" => Ok(json!(win_ops::active_window_info(&engine.guard))),
        "observe" => serde_json::from_value::<ObserveRequest>(args_val)
            .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("observe args: {e}")))
            .and_then(|req| engine.handle_observe(req))
            .map(|out| {
                if let Some(img) = out.image {
                    if let Ok(mut st) = run_state.lock() {
                        st.last_image = Some(img);
                    }
                }
                out.summary_json
            }),
        "uia_query" => {
            let hwnd = args_val.get("hwnd").and_then(Value::as_u64);
            let title_match = args_val.get("title_match").and_then(Value::as_str);
            let limit = args_val
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(300) as usize;
            let role_filter = args_val
                .get("role")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let text_filter = args_val
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);

            engine
                .uia
                .query_target(hwnd, title_match, limit, None)
                .map(|mut items| {
                    if let Some(ref r) = role_filter {
                        items.retain(|i| {
                            i.role.to_ascii_lowercase().contains(r)
                                || i.control_type.to_ascii_lowercase().contains(r)
                        });
                    }
                    if let Some(ref t) = text_filter {
                        items.retain(|i| {
                            i.name.to_ascii_lowercase().contains(t)
                                || i.automation_id.to_ascii_lowercase().contains(t)
                                || i.value
                                    .as_deref()
                                    .map(|v| v.to_ascii_lowercase().contains(t))
                                    .unwrap_or(false)
                        });
                    }
                    json!(items)
                })
        }
        "step" => serde_json::from_value::<ActStep>(args_val)
            .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("step args: {e}")))
            .and_then(|step| engine.execute_single_step(&step, None, CoordSpace::Auto, abort_gen)),
        "batch" => {
            let raw_steps = args_val.get("steps").cloned().unwrap_or(Value::Null);
            let steps: Vec<ActStep> = match serde_json::from_value(raw_steps) {
                Ok(s) => s,
                Err(e) => {
                    return json!({ "ok": false, "error": { "code": "INVALID_ARGUMENT", "message": format!("batch steps: {e}") } });
                }
            };
            let fid = args_val.get("frame_id").and_then(Value::as_str);
            let space = args_val
                .get("coord_space")
                .cloned()
                .and_then(|v| serde_json::from_value::<CoordSpace>(v).ok())
                .unwrap_or(CoordSpace::Auto);
            let extra_cost = steps.len().saturating_sub(1) as u32;
            if extra_cost > 0 {
                let Ok(mut st) = run_state.lock() else {
                    return json!({ "ok": false, "error": { "code": "INTERNAL_ERROR", "message": "REPL state poisoned" } });
                };
                if st.actions_used + extra_cost > st.max_actions {
                    let err = AgentError::new(
                        ErrorCode::InvalidArgument,
                        format!("Script exceeded max_actions budget ({})", st.max_actions),
                    );
                    st.fatal_error = Some(err.clone());
                    return json!({ "ok": false, "error": err });
                }
                st.actions_used += extra_cost;
            }
            let mut batch_res: Result<Value, AgentError> = Ok(json!({ "ok": true, "steps_executed": 0 }));
            let mut count = 0usize;
            for step in &steps {
                if let Err(err) = engine.execute_single_step(step, fid, space, abort_gen) {
                    batch_res = Err(err);
                    break;
                }
                count += 1;
            }
            if batch_res.is_ok() {
                batch_res = Ok(json!({ "ok": true, "steps_executed": count }));
            }
            batch_res
        }
        "pixel" => {
            let x = args_val.get("x").and_then(Value::as_f64);
            let y = args_val.get("y").and_then(Value::as_f64);
            let (Some(x), Some(y)) = (x, y) else {
                return json!({ "ok": false, "error": { "code": "INVALID_ARGUMENT", "message": "pixel requires numeric x and y" } });
            };
            let fid = args_val.get("frame_id").and_then(Value::as_str);
            let space = args_val
                .get("coord_space")
                .cloned()
                .and_then(|v| serde_json::from_value::<CoordSpace>(v).ok())
                .unwrap_or(CoordSpace::Auto);
            engine
                .capture
                .resolve_point(x, y, fid, space)
                .and_then(|pt| engine.capture.sample_pixel(pt))
        }
        "sample_rect" => {
            let rect_val = args_val.get("rect").cloned().unwrap_or(Value::Null);
            let arr: [i32; 4] = match serde_json::from_value(rect_val) {
                Ok(a) => a,
                Err(e) => {
                    return json!({ "ok": false, "error": { "code": "INVALID_ARGUMENT", "message": format!("sample_rect requires [left, top, right, bottom]: {e}") } });
                }
            };
            engine
                .capture
                .sample_rect_stats(RectI32::from_array(arr))
        }
        "ocr" => {
            let rect = args_val
                .get("rect")
                .and_then(|v| serde_json::from_value::<[i32; 4]>(v.clone()).ok());
            let scope = args_val
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or(if rect.is_some() { "rect" } else { "active_window" });
            let hwnd = args_val.get("hwnd").and_then(Value::as_u64);
            let title_match = args_val.get("title_match").and_then(Value::as_str);
            engine.ocr_scope(scope, hwnd, title_match, rect).map(|r| json!(r))
        }
        "find_text" => {
            let text = args_val
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rect = args_val
                .get("rect")
                .and_then(|v| serde_json::from_value::<[i32; 4]>(v.clone()).ok());
            let scope = args_val
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or(if rect.is_some() { "rect" } else { "active_window" });
            let hwnd = args_val.get("hwnd").and_then(Value::as_u64);
            let title_match = args_val.get("title_match").and_then(Value::as_str);
            engine.ocr_scope(scope, hwnd, title_match, rect).map(|r| {
                if let Some((matched, rc, center)) = crate::ocr::find_best_ocr_match(&r.lines, text) {
                    json!({ "found": true, "text": matched, "rect": rc, "center": center, "elapsed_ms": r.elapsed_ms })
                } else {
                    json!({ "found": false, "query": text, "elapsed_ms": r.elapsed_ms })
                }
            })
        }
        "recipe_list" => Ok(json!({ "recipes": engine.recipes.list() })),
        "recipe_get" => {
            let name = args_val.get("name").and_then(Value::as_str).unwrap_or("");
            engine.recipes.get(name).map(|r| json!(r))
        }
        "recipe_save" => {
            let name = args_val.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let code = args_val.get("code").and_then(Value::as_str).unwrap_or("").to_string();
            let description = args_val.get("description").and_then(Value::as_str).unwrap_or("").to_string();
            let app_hint = args_val.get("app_hint").and_then(Value::as_str).unwrap_or("").to_string();
            let _ = args_val.get("params_schema");
            engine
                .recipes
                .save(&name, &description, &app_hint, &code)
                .map(|r| json!(r))
        }
        "recipe_delete" => {
            let name = args_val.get("name").and_then(Value::as_str).unwrap_or("");
            engine.recipes.delete(name).map(|d| json!({ "deleted": d }))
        }
        "wait" => serde_json::from_value::<WaitRequest>(args_val)
            .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("wait args: {e}")))
            .and_then(|wreq| engine.handle_wait(&wreq, abort_gen)),
        "window" => serde_json::from_value::<WindowRequest>(args_val)
            .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("window args: {e}")))
            .and_then(|wreq| engine.handle_window(&wreq).map(|o| o.summary_json)),
        "app" => serde_json::from_value::<AppRequest>(args_val)
            .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("app args: {e}")))
            .and_then(|areq| engine.handle_app(&areq).map(|o| o.summary_json)),
        "clipboard" => serde_json::from_value::<ClipboardRequest>(args_val)
            .map_err(|e| AgentError::new(ErrorCode::InvalidArgument, format!("clipboard args: {e}")))
            .and_then(|creq| engine.handle_clipboard(&creq).map(|o| o.summary_json)),
        "cdp_tabs" => engine.cdp.list_tabs().map(|t| json!(t)),
        other => Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unknown host op: {other}"),
        )),
    };

    match res {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(err) => json!({ "ok": false, "error": err }),
    }
}

fn run_repl_worker(rx: mpsc::Receiver<ReplJob>, engine: Arc<EngineContext>) {
    let mut sessions: HashMap<String, JsSession> = HashMap::new();

    while let Ok(job) = rx.recv() {
        let res = execute_script_in_sessions(&mut sessions, &engine, job.req);
        let _ = job.reply.send(res);
    }
}

fn execute_script_in_sessions(
    sessions: &mut HashMap<String, JsSession>,
    engine: &Arc<EngineContext>,
    req: RunScriptRequest,
) -> Result<ToolExecutionOutput, AgentError> {
    engine.guard.check_not_in_cancel_cooldown()?;
    let _action_guard = engine
        .action_lock
        .lock()
        .map_err(|_| AgentError::new(ErrorCode::InternalError, "Action mutex poisoned"))?;
    let _lease = engine.overlay.begin_invocation(true);

    let session_key = if req.session_id.trim().is_empty() {
        "default".to_string()
    } else {
        req.session_id.trim().to_string()
    };

    if req.reset {
        sessions.remove(&session_key);
    }
    if sessions.len() >= 16 && !sessions.contains_key(&session_key) {
        if let Some(first_key) = sessions.keys().next().cloned() {
            sessions.remove(&first_key);
        }
    }
    if !sessions.contains_key(&session_key) {
        let created = create_sandboxed_session(Arc::clone(engine))?;
        sessions.insert(session_key.clone(), created);
    }

    let sess = sessions.get_mut(&session_key).unwrap();
    let max_timeout = engine.guard.config.max_script_timeout_ms;
    let max_act_cap = engine.guard.config.max_script_actions;
    let timeout_ms = req.timeout_ms.clamp(20, max_timeout);
    let max_actions = req.max_actions.clamp(1, max_act_cap);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let abort_gen = engine.guard.current_abort_gen();

    {
        let mut st = sess
            .run_state
            .lock()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "REPL state poisoned"))?;
        st.abort_gen = abort_gen;
        st.deadline = deadline;
        st.max_actions = max_actions;
        st.actions_used = 0;
        st.logs.clear();
        st.last_image = None;
        st.fatal_error = None;
    }

    let timed_out_flag = Arc::new(AtomicBool::new(false));
    let aborted_flag = Arc::new(AtomicBool::new(false));
    let to_clone = Arc::clone(&timed_out_flag);
    let ab_clone = Arc::clone(&aborted_flag);
    let guard_for_irq = engine.guard.clone();

    sess.rt.set_interrupt_handler(Some(Box::new(move || {
        if guard_for_irq.current_abort_gen() != abort_gen {
            ab_clone.store(true, Ordering::SeqCst);
            return true;
        }
        if Instant::now() >= deadline {
            to_clone.store(true, Ordering::SeqCst);
            return true;
        }
        false
    })));

    let code = req.code.clone();
    let eval_outcome: Result<String, String> = sess.ctx.with(|qctx| {
        let runner: Function = qctx
            .globals()
            .get("__winagent_run")
            .map_err(|e| format!("Missing __winagent_run: {e}"))?;
        match runner.call::<_, String>((code,)) {
            Ok(json_str) => Ok(json_str),
            Err(err) => {
                let detail = match err {
                    rquickjs::Error::Exception => {
                        let caught = qctx.catch();
                        if let Some(exc) = caught.as_exception() {
                            let msg = exc.message().unwrap_or_default();
                            let stack = exc.stack().unwrap_or_default();
                            if stack.is_empty() {
                                msg
                            } else {
                                format!("{msg}\n{stack}")
                            }
                        } else {
                            format!("{caught:?}")
                        }
                    }
                    other => other.to_string(),
                };
                Err(detail)
            }
        }
    });

    sess.rt.set_interrupt_handler(None);

    let (actions_used, logs, mut attached_image, fatal_err) = {
        let mut st = sess
            .run_state
            .lock()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "REPL state poisoned"))?;
        (
            st.actions_used,
            std::mem::take(&mut st.logs),
            st.last_image.take(),
            st.fatal_error.take(),
        )
    };

    if aborted_flag.load(Ordering::SeqCst) {
        return Err(AgentError::new(
            ErrorCode::AbortedByUser,
            "Script aborted by user emergency hotkey (Ctrl+Alt+Pause)",
        ));
    }
    if timed_out_flag.load(Ordering::SeqCst) {
        return Err(AgentError::new(
            ErrorCode::Timeout,
            format!("Script exceeded {timeout_ms} ms execution timeout"),
        ));
    }
    if let Some(fe) = fatal_err {
        if eval_outcome.is_err() {
            return Err(fe);
        }
    }

    let return_json_str = match eval_outcome {
        Ok(s) => s,
        Err(js_err) => {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("JavaScript error: {js_err}"),
            ));
        }
    };

    let return_value: Value = serde_json::from_str(&return_json_str).unwrap_or(Value::Null);

    if let Some(cap_scope) = req.return_capture.as_deref() {
        let mode = cap_scope.trim().to_ascii_lowercase();
        if mode != "none" && !mode.is_empty() {
            let scope = if mode == "full" { "full" } else { "active_window" };
            let obs = ObserveRequest {
                scope: scope.to_string(),
                vision: true,
                uia: false,
                windows: false,
                diff_only: mode == "dirty_crop",
                ..ObserveRequest::default()
            };
            if let Ok(out) = engine.handle_observe(obs) {
                if out.image.is_some() {
                    attached_image = out.image;
                }
            }
        }
    }

    let mut summary = json!({
        "ok": true,
        "session_id": session_key,
        "actions_used": actions_used,
        "result": return_value,
    });
    if !logs.is_empty() {
        summary["logs"] = json!(logs);
    }
    if let Some(ref img) = attached_image {
        summary["frame_id"] = json!(img.frame.frame_id);
        summary["frame"] = json!(img.frame);
    }

    Ok(ToolExecutionOutput {
        summary_json: summary,
        image: attached_image,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DaemonConfig;
    use crate::safety::SafetyGuard;

    fn test_repl() -> ReplManager {
        let cfg = Arc::new(DaemonConfig::default());
        let guard = SafetyGuard::new(cfg);
        let engine = EngineContext::new(guard);
        ReplManager::start(engine)
    }

    #[test]
    fn quickjs_repl_persists_session_state_isolates_sandbox_and_interrupts_infinite_loops() {
        let _test_guard = crate::executor::test_engine_lock();
        let repl = test_repl();

        // 1. Expression evaluation + sandbox check (no Node/OS globals)
        let out1 = repl
            .execute(RunScriptRequest {
                code: "globalThis.counter = 41; ({ hasRequire: typeof require !== 'undefined', hasProcess: typeof process !== 'undefined', next: globalThis.counter + 1 })".to_string(),
                session_id: "s1".to_string(),
                reset: false,
                timeout_ms: 2_000,
                max_actions: 50,
                return_capture: None,
            })
            .unwrap();
        assert_eq!(out1.summary_json["result"]["hasRequire"], json!(false));
        assert_eq!(out1.summary_json["result"]["hasProcess"], json!(false));
        assert_eq!(out1.summary_json["result"]["next"], json!(42));

        // 2. Persistent state + top-level return support
        let out2 = repl
            .execute(RunScriptRequest {
                code: "console.log('tick'); globalThis.counter += 8; return { counter: globalThis.counter };".to_string(),
                session_id: "s1".to_string(),
                reset: false,
                timeout_ms: 2_000,
                max_actions: 50,
                return_capture: None,
            })
            .unwrap();
        assert_eq!(out2.summary_json["result"]["counter"], json!(49));
        assert_eq!(out2.summary_json["logs"][0], json!("tick"));

        // 3. Hard interrupt on infinite while(true) loop
        let t0 = Instant::now();
        let err = repl
            .execute(RunScriptRequest {
                code: "while (true) {}".to_string(),
                session_id: "s1".to_string(),
                reset: false,
                timeout_ms: 80,
                max_actions: 50,
                return_capture: None,
            })
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Timeout);
        assert!(t0.elapsed() < Duration::from_millis(1000));

        // 4. Verify new fast-path and helper bindings are wired in JS SDK
        let out3 = repl
            .execute(RunScriptRequest {
                code: "return { hasPixel: typeof screen.pixel === 'function', hasSampleRect: typeof screen.sampleRect === 'function', hasOcr: typeof screen.ocr === 'function', hasFindText: typeof screen.findText === 'function', hasClickText: typeof screen.clickText === 'function', hasPolyline: typeof input.polyline === 'function', hasBatch: typeof input.batch === 'function', hasSetImage: typeof clipboard.setImage === 'function', hasPasteImage: typeof clipboard.pasteImage === 'function', hasSetText: typeof clipboard.setText === 'function', hasGetText: typeof clipboard.getText === 'function', hasCaretReady: typeof wait.caretReady === 'function', hasTitleChanged: typeof wait.titleChanged === 'function', hasWaitAny: typeof wait.any === 'function', hasOcrText: typeof wait.ocrText === 'function', hasRecipe: typeof recipe.run === 'function', hasFastMove: typeof globalThis.__winagent_fast_move === 'function' };".to_string(),
                session_id: "s1".to_string(),
                reset: false,
                timeout_ms: 2_000,
                max_actions: 50,
                return_capture: None,
            })
            .unwrap();
        for key in [
            "hasPixel",
            "hasSampleRect",
            "hasOcr",
            "hasFindText",
            "hasClickText",
            "hasPolyline",
            "hasBatch",
            "hasSetImage",
            "hasPasteImage",
            "hasSetText",
            "hasGetText",
            "hasCaretReady",
            "hasTitleChanged",
            "hasWaitAny",
            "hasOcrText",
            "hasRecipe",
            "hasFastMove",
        ] {
            assert_eq!(out3.summary_json["result"][key], json!(true), "missing {key}");
        }
    }
}
