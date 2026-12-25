use crate::executor::EngineContext;
use crate::repl::ReplManager;
use serde_json::{Value, json};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use win_agent_proto::{
    ActGoalRequest, ActRequest, ActStep, AgentError, CoordSpace, ErrorCode, ObserveRequest,
    RunScriptRequest, ToolExecutionOutput,
};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_CONNECT_TIMEOUT,
    WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, WINHTTP_OPTION_RECEIVE_TIMEOUT,
    WINHTTP_OPTION_SEND_TIMEOUT, WINHTTP_PROTOCOL_FLAG_HTTP2, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
};
use windows::core::PCWSTR;

const DEFAULT_GEMINI_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1/interactions";
const DEFAULT_GEMINI_MODEL: &str = "gemini-3.5-flash-lite";

const REFLEX_SYSTEM_PROMPT: &str = "You are a fast Windows desktop reflex executor. \
Respond with EXACTLY ONE compact JSON object and nothing else (no markdown fences). \
Allowed shapes: \
1) {\"action\":\"done\",\"summary\":\"...\"} \
2) {\"action\":\"stuck\",\"reason\":\"...\"} \
3) {\"action\":\"need_vision\",\"reason\":\"...\"} \
4) {\"action\":\"script\",\"note\":\"...\",\"code\":\"JS using win/uia/input/wait/screen/clipboard/app/cdp/recipe\"} \
5) {\"action\":\"steps\",\"note\":\"...\",\"steps\":[{\"op\":\"click|type|hotkey|uia_invoke|uia_set_value|focus_window|wait_event|sleep_ms\",...}]} \
Use UIA ref_ids or OCR coordinates when given. Never guess paths into a code editor unless 'Save As' is confirmed open. Return 'done' as soon as the goal is met.";

struct RawHandle(*mut c_void);

impl Drop for RawHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

struct CachedConn {
    scheme_is_https: bool,
    host: String,
    port: u16,
    handle: RawHandle,
}

pub struct WinHttpClient {
    // Drop child connection handle before closing parent session handle.
    cached_conn: Mutex<Option<CachedConn>>,
    session: RawHandle,
}

unsafe impl Send for WinHttpClient {}
unsafe impl Sync for WinHttpClient {}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl, AgentError> {
    let trimmed = url.trim();
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unsupported reflex endpoint scheme (expected http:// or https://): {trimmed}"),
        ));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };

    let (host, port) = if let Some(colon) = authority.rfind(':') {
        let h = &authority[..colon];
        let p_str = &authority[colon + 1..];
        let p = p_str.parse::<u16>().map_err(|_| {
            AgentError::new(ErrorCode::InvalidArgument, format!("Invalid port in URL: {trimmed}"))
        })?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), if is_https { 443 } else { 80 })
    };

    if host.is_empty() {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "Reflex endpoint host cannot be empty",
        ));
    }

    Ok(ParsedUrl {
        is_https,
        host,
        port,
        path_and_query,
    })
}

impl WinHttpClient {
    pub fn new(timeout_ms: u32) -> Result<Self, AgentError> {
        let ua = wide_null("WinAgent-Reflex/0.1");
        let session = unsafe {
            WinHttpOpen(
                PCWSTR(ua.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        if session.is_null() {
            return Err(AgentError::new(
                ErrorCode::InternalError,
                "WinHttpOpen failed",
            ));
        }
        let t = timeout_ms.clamp(1_000, 60_000).to_ne_bytes();
        let h2 = WINHTTP_PROTOCOL_FLAG_HTTP2.to_ne_bytes();
        unsafe {
            let _ = WinHttpSetOption(Some(session), WINHTTP_OPTION_CONNECT_TIMEOUT, Some(&t));
            let _ = WinHttpSetOption(Some(session), WINHTTP_OPTION_SEND_TIMEOUT, Some(&t));
            let _ = WinHttpSetOption(Some(session), WINHTTP_OPTION_RECEIVE_TIMEOUT, Some(&t));
            let _ = WinHttpSetOption(Some(session), WINHTTP_OPTION_ENABLE_HTTP_PROTOCOL, Some(&h2));
        }
        Ok(Self {
            cached_conn: Mutex::new(None),
            session: RawHandle(session),
        })
    }

    pub fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u32, String), AgentError> {
        let parsed = parse_http_url(url)?;
        for attempt in 0..2 {
            match self.post_json_once(&parsed, headers, body) {
                Ok(resp) => return Ok(resp),
                Err(e) if attempt == 0 => {
                    if let Ok(mut guard) = self.cached_conn.lock() {
                        *guard = None;
                    }
                    tracing::debug!("WinHTTP retry after transient error: {}", e.message);
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    fn post_json_once(
        &self,
        parsed: &ParsedUrl,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(u32, String), AgentError> {
        let mut conn_guard = self
            .cached_conn
            .lock()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "WinHTTP mutex poisoned"))?;

        let need_new = match conn_guard.as_ref() {
            Some(c) => {
                c.scheme_is_https != parsed.is_https
                    || c.host != parsed.host
                    || c.port != parsed.port
            }
            None => true,
        };
        if need_new {
            let host_w = wide_null(&parsed.host);
            let h_conn = unsafe {
                WinHttpConnect(self.session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0)
            };
            if h_conn.is_null() {
                return Err(AgentError::new(
                    ErrorCode::InternalError,
                    format!("WinHttpConnect failed for {}:{}", parsed.host, parsed.port),
                ));
            }
            *conn_guard = Some(CachedConn {
                scheme_is_https: parsed.is_https,
                host: parsed.host.clone(),
                port: parsed.port,
                handle: RawHandle(h_conn),
            });
        }

        let conn_ptr = conn_guard.as_ref().unwrap().handle.0;
        let verb_w = wide_null("POST");
        let path_w = wide_null(&parsed.path_and_query);
        let flags = if parsed.is_https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req_ptr = unsafe {
            WinHttpOpenRequest(
                conn_ptr,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                flags,
            )
        };
        if req_ptr.is_null() {
            return Err(AgentError::new(
                ErrorCode::InternalError,
                "WinHttpOpenRequest failed",
            ));
        }
        let req = RawHandle(req_ptr);

        let mut hdr_block = String::from("Content-Type: application/json\r\n");
        for &(k, v) in headers {
            hdr_block.push_str(k);
            hdr_block.push_str(": ");
            hdr_block.push_str(v);
            hdr_block.push_str("\r\n");
        }
        let hdr_w: Vec<u16> = hdr_block.encode_utf16().collect();
        unsafe {
            WinHttpAddRequestHeaders(req.0, &hdr_w, WINHTTP_ADDREQ_FLAG_ADD).map_err(|e| {
                AgentError::new(
                    ErrorCode::InternalError,
                    format!("WinHttpAddRequestHeaders failed: {e}"),
                )
            })?;
            WinHttpSendRequest(
                req.0,
                None,
                Some(body.as_ptr().cast()),
                body.len() as u32,
                body.len() as u32,
                0,
            )
            .map_err(|e| {
                AgentError::new(ErrorCode::InternalError, format!("WinHttpSendRequest failed: {e}"))
            })?;
            WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(|e| {
                AgentError::new(
                    ErrorCode::InternalError,
                    format!("WinHttpReceiveResponse failed: {e}"),
                )
            })?;
        }

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let mut idx = 0u32;
        unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&mut status as *mut u32).cast()),
                &mut status_len,
                &mut idx,
            )
            .map_err(|e| {
                AgentError::new(
                    ErrorCode::InternalError,
                    format!("WinHttpQueryHeaders(status) failed: {e}"),
                )
            })?;
        }

        let mut response_bytes = Vec::new();
        loop {
            let mut avail: u32 = 0;
            unsafe {
                WinHttpQueryDataAvailable(req.0, &mut avail).map_err(|e| {
                    AgentError::new(
                        ErrorCode::InternalError,
                        format!("WinHttpQueryDataAvailable failed: {e}"),
                    )
                })?;
            }
            if avail == 0 {
                break;
            }
            let cap = (avail as usize).min(256 * 1024);
            let mut chunk = vec![0u8; cap];
            let mut read: u32 = 0;
            unsafe {
                WinHttpReadData(req.0, chunk.as_mut_ptr().cast(), cap as u32, &mut read).map_err(
                    |e| AgentError::new(ErrorCode::InternalError, format!("WinHttpReadData failed: {e}")),
                )?;
            }
            if read == 0 {
                break;
            }
            response_bytes.extend_from_slice(&chunk[..read as usize]);
            if response_bytes.len() > 8 * 1024 * 1024 {
                break;
            }
        }

        Ok((status, String::from_utf8_lossy(&response_bytes).into_owned()))
    }
}

pub fn extract_json_object(raw: &str) -> Result<Value, AgentError> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Ok(v);
        }
    }
    if let Some(start_fence) = trimmed.find("```") {
        let after = &trimmed[start_fence + 3..];
        let body = after.strip_prefix("json").unwrap_or(after).trim_start();
        if let Some(end_fence) = body.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(body[..end_fence].trim()) {
                if v.is_object() {
                    return Ok(v);
                }
            }
        }
    }
    if let (Some(open), Some(close)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if close > open {
            if let Ok(v) = serde_json::from_str::<Value>(&trimmed[open..=close]) {
                if v.is_object() {
                    return Ok(v);
                }
            }
        }
    }
    Err(AgentError::new(
        ErrorCode::InternalError,
        format!("Reflex model did not return a valid JSON object: {}", &trimmed[..trimmed.len().min(200)]),
    ))
}

pub fn parse_gemini_interactions_text(body: &str) -> Result<String, AgentError> {
    let val: Value = serde_json::from_str(body).map_err(|e| {
        AgentError::new(
            ErrorCode::InternalError,
            format!("Invalid JSON from Gemini Interactions API: {e}"),
        )
    })?;
    if let Some(steps) = val.get("steps").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for step in steps {
            if step.get("type").and_then(Value::as_str) != Some("model_output") {
                continue;
            }
            if let Some(content) = step.get("content").and_then(Value::as_array) {
                for item in content {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            parts.push(t);
                        }
                    }
                }
            }
        }
        if !parts.is_empty() {
            return Ok(parts.join(""));
        }
    }
    if let Some(text) = val.get("output_text").and_then(Value::as_str) {
        return Ok(text.to_string());
    }
    Err(AgentError::new(
        ErrorCode::InternalError,
        "Gemini Interactions response contained no model_output text",
    ))
}

fn parse_openai_compat_text(body: &str) -> Result<String, AgentError> {
    let val: Value = serde_json::from_str(body).map_err(|e| {
        AgentError::new(
            ErrorCode::InternalError,
            format!("Invalid JSON from OpenAI-compatible reflex endpoint: {e}"),
        )
    })?;
    val.pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            AgentError::new(
                ErrorCode::InternalError,
                "OpenAI-compatible response missing choices[0].message.content",
            )
        })
}

struct ReflexBackendConfig {
    use_openai_compat: bool,
    endpoint: String,
    model: String,
    api_key: String,
}

fn resolve_backend(engine: &EngineContext, model_override: Option<&str>) -> Result<ReflexBackendConfig, AgentError> {
    let cfg = &engine.guard.config;
    let env_endpoint = std::env::var("WIN_AGENT_REFLEX_ENDPOINT")
        .ok()
        .unwrap_or_default();
    let endpoint = if !env_endpoint.trim().is_empty() {
        env_endpoint.trim().to_string()
    } else if !cfg.reflex_endpoint.trim().is_empty() {
        cfg.reflex_endpoint.trim().to_string()
    } else {
        let base = cfg.reflex_base_url.trim_end_matches('/');
        if base.is_empty() || base == "https://generativelanguage.googleapis.com" {
            DEFAULT_GEMINI_ENDPOINT.to_string()
        } else {
            format!("{base}/v1/interactions")
        }
    };

    let use_openai_compat = cfg.reflex_provider.eq_ignore_ascii_case("openai_compat")
        || endpoint.contains("/chat/completions");

    let env_model = std::env::var("WIN_AGENT_REFLEX_MODEL")
        .ok()
        .unwrap_or_default();
    let model = model_override
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .or_else(|| {
            if !env_model.trim().is_empty() {
                Some(env_model.trim().to_string())
            } else if !cfg.reflex_model.trim().is_empty() {
                Some(cfg.reflex_model.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| DEFAULT_GEMINI_MODEL.to_string());

    let key_env_name = if cfg.reflex_api_key_env.trim().is_empty() {
        "GEMINI_API_KEY"
    } else {
        cfg.reflex_api_key_env.trim()
    };
    let mut api_key = std::env::var(key_env_name).ok().unwrap_or_default();
    if api_key.trim().is_empty() {
        if let Some(ref key_file) = cfg.reflex_api_key_file {
            if let Ok(raw) = std::fs::read_to_string(key_file) {
                api_key = raw.trim().to_string();
            }
        }
    }

    if !use_openai_compat && api_key.trim().is_empty() {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!(
                "act_goal requires {key_env_name} (for {DEFAULT_GEMINI_MODEL}) or WIN_AGENT_REFLEX_ENDPOINT / reflex_endpoint (for a local OpenAI-compatible server such as Ollama)"
            ),
        ));
    }

    Ok(ReflexBackendConfig {
        use_openai_compat,
        endpoint,
        model,
        api_key: api_key.trim().to_string(),
    })
}

fn call_reflex_model(
    client: &WinHttpClient,
    backend: &ReflexBackendConfig,
    prompt_text: &str,
    jpeg_b64: Option<&str>,
) -> Result<Value, AgentError> {
    if backend.use_openai_compat {
        let user_content = if let Some(b64) = jpeg_b64 {
            json!([
                { "type": "text", "text": prompt_text },
                { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{b64}") } }
            ])
        } else {
            json!(prompt_text)
        };
        let payload = json!({
            "model": backend.model,
            "temperature": 0,
            "messages": [
                { "role": "system", "content": REFLEX_SYSTEM_PROMPT },
                { "role": "user", "content": user_content }
            ]
        });
        let body = serde_json::to_vec(&payload).map_err(|e| {
            AgentError::new(ErrorCode::InternalError, format!("Serialize reflex request: {e}"))
        })?;
        let auth_val = format!("Bearer {}", backend.api_key);
        let headers: Vec<(&str, &str)> = if backend.api_key.is_empty() {
            Vec::new()
        } else {
            vec![("Authorization", auth_val.as_str())]
        };
        let (status, resp_body) = client.post_json(&backend.endpoint, &headers, &body)?;
        if status >= 400 {
            return Err(AgentError::new(
                ErrorCode::InternalError,
                format!("Reflex endpoint returned HTTP {status}: {}", &resp_body[..resp_body.len().min(200)]),
            ));
        }
        let text = parse_openai_compat_text(&resp_body)?;
        extract_json_object(&text)
    } else {
        let mut input_blocks = vec![json!({ "type": "text", "text": prompt_text })];
        if let Some(b64) = jpeg_b64 {
            input_blocks.push(json!({
                "type": "image",
                "mime_type": "image/jpeg",
                "data": b64
            }));
        }
        let payload = json!({
            "model": backend.model,
            "store": false,
            "system_instruction": REFLEX_SYSTEM_PROMPT,
            "generation_config": { "thinking_level": "minimal" },
            "input": input_blocks
        });
        let body = serde_json::to_vec(&payload).map_err(|e| {
            AgentError::new(ErrorCode::InternalError, format!("Serialize Gemini request: {e}"))
        })?;
        let headers = [("x-goog-api-key", backend.api_key.as_str())];
        let (status, resp_body) = client.post_json(&backend.endpoint, &headers, &body)?;
        if status >= 400 {
            return Err(AgentError::new(
                ErrorCode::InternalError,
                format!("Gemini Interactions API returned HTTP {status}: {}", &resp_body[..resp_body.len().min(200)]),
            ));
        }
        let text = parse_gemini_interactions_text(&resp_body)?;
        extract_json_object(&text)
    }
}

pub fn handle_act_goal(
    engine: &Arc<EngineContext>,
    repl: &ReplManager,
    req: ActGoalRequest,
) -> Result<ToolExecutionOutput, AgentError> {
    if req.goal.trim().is_empty() {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "goal cannot be empty",
        ));
    }
    engine.guard.check_not_in_cancel_cooldown()?;
    let backend = resolve_backend(engine, req.model.as_deref())?;
    let client = WinHttpClient::new(engine.guard.config.reflex_timeout_ms)?;

    let max_steps = req.max_steps.clamp(1, 20) as usize;
    let deadline = Instant::now() + Duration::from_millis(req.timeout_ms.clamp(1_000, 120_000));
    let abort_gen = engine.guard.current_abort_gen();
    let _lease = engine.overlay.begin_invocation(true);

    let use_vision_mode = req.use_vision.trim().to_ascii_lowercase();
    let mut force_vision_next = use_vision_mode == "always";
    let mut history: Vec<String> = Vec::with_capacity(6);
    let mut trace: Vec<Value> = Vec::new();
    let mut llm_total_ms = 0.0f64;
    let mut exec_total_ms = 0.0f64;

    if let Some(ref target) = req.target_window {
        if let Ok(win) = crate::win_ops::resolve_target_window(None, Some(target), &engine.guard) {
            let _ = crate::win_ops::focus_window(&win, &engine.guard);
        }
    }

    for step_idx in 0..max_steps {
        engine.guard.check_not_aborted(abort_gen)?;
        if Instant::now() >= deadline {
            return Err(AgentError::new(
                ErrorCode::Timeout,
                format!("act_goal exceeded timeout after {step_idx} step(s)"),
            ));
        }

        let obs_out = engine.handle_observe(ObserveRequest {
            scope: "active_window".to_string(),
            vision: force_vision_next || use_vision_mode != "never",
            uia: true,
            ocr: true,
            windows: false,
            max_edge: 720,
            format: "jpeg".to_string(),
            quality: 55,
            ..ObserveRequest::default()
        });

        let (state_text, jpeg_opt) = match obs_out {
            Ok(out) => {
                let s = &out.summary_json;
                let uia_c = s.get("uia_compact").and_then(Value::as_str).unwrap_or("");
                let ocr_c = s.get("ocr_compact").and_then(Value::as_str).unwrap_or("");
                let sparse = uia_c.lines().count() + ocr_c.lines().count() < 4;
                let send_img = match use_vision_mode.as_str() {
                    "always" => true,
                    "never" => false,
                    _ => force_vision_next || sparse,
                };
                let b64 = if send_img {
                    out.image.as_ref().map(|img| img.base64_data.clone())
                } else {
                    None
                };
                let active_title = s
                    .pointer("/active_window/title")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let rect_str = s
                    .pointer("/active_window/rect")
                    .map(|r| r.to_string())
                    .unwrap_or_default();
                let txt = format!(
                    "Goal: {}\nStep: {}/{}\nActive: \"{}\" rect={}\nHistory:\n{}\nUIA:\n{}\nOCR:\n{}",
                    req.goal,
                    step_idx + 1,
                    max_steps,
                    active_title,
                    rect_str,
                    if history.is_empty() {
                        "(none)".to_string()
                    } else {
                        history.join("\n")
                    },
                    &uia_c[..uia_c.len().min(3000)],
                    &ocr_c[..ocr_c.len().min(3000)]
                );
                (txt, b64)
            }
            Err(e) => (
                format!(
                    "Goal: {}\nStep: {}/{}\nObserve error: {}\nHistory:\n{}",
                    req.goal,
                    step_idx + 1,
                    max_steps,
                    e.message,
                    history.join("\n")
                ),
                None,
            ),
        };
        force_vision_next = use_vision_mode == "always";

        let t_llm = Instant::now();
        let cmd = call_reflex_model(&client, &backend, &state_text, jpeg_opt.as_deref())?;
        let step_llm_ms = (t_llm.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
        llm_total_ms += step_llm_ms;

        let action = cmd
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        match action.as_str() {
            "done" => {
                let summary = cmd
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("Completed");
                let cap_img = if req.return_capture.as_deref() == Some("active_window") {
                    engine
                        .handle_observe(ObserveRequest {
                            scope: "active_window".to_string(),
                            vision: true,
                            uia: false,
                            windows: false,
                            ..ObserveRequest::default()
                        })
                        .ok()
                        .and_then(|o| o.image)
                } else {
                    None
                };
                return Ok(ToolExecutionOutput {
                    summary_json: json!({
                        "ok": true,
                        "status": "done",
                        "summary": summary,
                        "model": backend.model,
                        "steps_taken": step_idx + 1,
                        "llm_total_ms": (llm_total_ms * 10.0).round() / 10.0,
                        "exec_total_ms": (exec_total_ms * 10.0).round() / 10.0,
                        "trace": trace
                    }),
                    image: cap_img,
                });
            }
            "stuck" => {
                let reason = cmd
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("Reflex loop reported stuck");
                return Ok(ToolExecutionOutput {
                    summary_json: json!({
                        "ok": false,
                        "status": "stuck",
                        "reason": reason,
                        "model": backend.model,
                        "steps_taken": step_idx + 1,
                        "llm_total_ms": (llm_total_ms * 10.0).round() / 10.0,
                        "exec_total_ms": (exec_total_ms * 10.0).round() / 10.0,
                        "trace": trace
                    }),
                    image: None,
                });
            }
            "need_vision" => {
                force_vision_next = true;
                history.push(format!("step {}: requested vision", step_idx + 1));
                trace.push(json!({ "step": step_idx + 1, "action": "need_vision", "llm_ms": step_llm_ms }));
            }
            "script" => {
                let code = cmd.get("code").and_then(Value::as_str).unwrap_or("");
                let t_ex = Instant::now();
                let res = repl.execute(RunScriptRequest {
                    code: code.to_string(),
                    session_id: "reflex".to_string(),
                    reset: step_idx == 0,
                    timeout_ms: 8_000,
                    max_actions: 50,
                    return_capture: None,
                });
                let ex_ms = (t_ex.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
                exec_total_ms += ex_ms;
                match res {
                    Ok(out) => {
                        let r_str = out.summary_json.get("result").map(|v| v.to_string()).unwrap_or_default();
                        history.push(format!("step {}: script ok -> {}", step_idx + 1, &r_str[..r_str.len().min(160)]));
                        trace.push(json!({ "step": step_idx + 1, "action": "script", "ok": true, "llm_ms": step_llm_ms, "exec_ms": ex_ms }));
                    }
                    Err(e) => {
                        force_vision_next = use_vision_mode != "never";
                        history.push(format!("step {}: script error -> {}", step_idx + 1, e.message));
                        trace.push(json!({ "step": step_idx + 1, "action": "script", "ok": false, "error": e.message, "llm_ms": step_llm_ms, "exec_ms": ex_ms }));
                    }
                }
            }
            "steps" => {
                let raw_steps = cmd.get("steps").cloned().unwrap_or(Value::Null);
                let parsed_steps: Vec<ActStep> = serde_json::from_value(raw_steps).map_err(|e| {
                    AgentError::new(
                        ErrorCode::InternalError,
                        format!("Reflex model returned invalid steps array: {e}"),
                    )
                })?;
                let t_ex = Instant::now();
                let res = engine.handle_act(ActRequest {
                    steps: parsed_steps,
                    frame_id: None,
                    coord_space: CoordSpace::Virtual,
                    abort_on_error: true,
                    after: None,
                });
                let ex_ms = (t_ex.elapsed().as_secs_f64() * 10000.0).round() / 10.0;
                exec_total_ms += ex_ms;
                match res {
                    Ok(_) => {
                        history.push(format!("step {}: steps ok", step_idx + 1));
                        trace.push(json!({ "step": step_idx + 1, "action": "steps", "ok": true, "llm_ms": step_llm_ms, "exec_ms": ex_ms }));
                    }
                    Err(e) => {
                        force_vision_next = use_vision_mode != "never";
                        history.push(format!("step {}: steps error -> {}", step_idx + 1, e.message));
                        trace.push(json!({ "step": step_idx + 1, "action": "steps", "ok": false, "error": e.message, "llm_ms": step_llm_ms, "exec_ms": ex_ms }));
                    }
                }
            }
            other => {
                history.push(format!("step {}: unknown action '{}'", step_idx + 1, other));
                trace.push(json!({ "step": step_idx + 1, "action": other, "ok": false, "llm_ms": step_llm_ms }));
            }
        }
        if history.len() > 6 {
            history.remove(0);
        }
    }

    Ok(ToolExecutionOutput {
        summary_json: json!({
            "ok": false,
            "status": "max_steps",
            "model": backend.model,
            "steps_taken": max_steps,
            "llm_total_ms": (llm_total_ms * 10.0).round() / 10.0,
            "exec_total_ms": (exec_total_ms * 10.0).round() / 10.0,
            "trace": trace
        }),
        image: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DaemonConfig;
    use crate::safety::SafetyGuard;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn parses_gemini_interactions_and_fenced_json_actions() {
        let gem_body = r#"{
            "steps": [
                { "type": "thought", "summary": "click button" },
                { "type": "model_output", "content": [{ "type": "text", "text": "```json\n{\"action\":\"done\",\"summary\":\"ok\"}\n```" }] }
            ]
        }"#;
        let text = parse_gemini_interactions_text(gem_body).unwrap();
        let cmd = extract_json_object(&text).unwrap();
        assert_eq!(cmd["action"], "done");
        assert_eq!(cmd["summary"], "ok");
    }

    #[test]
    fn act_goal_runs_end_to_end_against_local_mock_openai_compat_server() {
        let _test_guard = crate::executor::test_engine_lock();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let reply_json = if idx == 0 {
                    r#"{"choices":[{"message":{"content":"{\"action\":\"script\",\"code\":\"return { sum: 2 + 3 };\"}"}}]}"#
                } else {
                    r#"{"choices":[{"message":{"content":"{\"action\":\"done\",\"summary\":\"Computed 5\"}"}}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply_json.len(),
                    reply_json
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let mut cfg = DaemonConfig::default();
        cfg.reflex_provider = "openai_compat".to_string();
        cfg.reflex_endpoint = format!("http://127.0.0.1:{port}/v1/chat/completions");
        cfg.reflex_model = "mock-reflex".to_string();

        let guard = SafetyGuard::new(Arc::new(cfg));
        let engine = EngineContext::new(guard);
        let repl = ReplManager::start(Arc::clone(&engine));

        let out = handle_act_goal(
            &engine,
            &repl,
            ActGoalRequest {
                goal: "Compute 2 + 3 in JS".to_string(),
                target_window: None,
                max_steps: 4,
                use_vision: "never".to_string(),
                model: None,
                timeout_ms: 10_000,
                return_capture: None,
            },
        )
        .expect("act_goal mock succeeded");

        assert_eq!(out.summary_json["ok"], true);
        assert_eq!(out.summary_json["status"], "done");
        assert_eq!(out.summary_json["summary"], "Computed 5");
        assert_eq!(out.summary_json["steps_taken"], 2);
        let _ = srv.join();
    }
}
