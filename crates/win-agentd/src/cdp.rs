use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use win_agent_proto::{AgentError, CdpTabInfo, ErrorCode};

struct PersistentCdpState {
    conn: CdpWsSession,
    target_id: String,
    session_id: String,
    last_used: Instant,
}

#[derive(Clone)]
pub struct CdpBridge {
    rt: Arc<Runtime>,
    ports: Vec<u16>,
    attached_target_id: Arc<Mutex<Option<String>>>,
    last_good_ws_url: Arc<Mutex<Option<String>>>,
    live_session: Arc<tokio::sync::Mutex<Option<PersistentCdpState>>>,
}

impl CdpBridge {
    pub fn new(ports: Vec<u16>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("win-agent-cdp")
            .build()
            .expect("failed to build Tokio runtime for CDP bridge");
        Self {
            rt: Arc::new(rt),
            ports,
            attached_target_id: Arc::new(Mutex::new(None)),
            last_good_ws_url: Arc::new(Mutex::new(None)),
            live_session: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    fn has_env_override() -> bool {
        std::env::var("WIN_AGENT_CDP_WS_URL")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
            || std::env::var("WIN_AGENT_CDP_PORT")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
    }

    fn discover_browser_ws_candidates(&self) -> Vec<String> {
        let mut out = Vec::new();

        // 1. Explicit environment overrides take exclusive precedence when set.
        if let Ok(explicit_ws) = std::env::var("WIN_AGENT_CDP_WS_URL") {
            let trimmed = explicit_ws.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
                return out;
            }
        }
        if let Ok(explicit_port) = std::env::var("WIN_AGENT_CDP_PORT") {
            if let Ok(port) = explicit_port.trim().parse::<u16>() {
                if let Some(ws) = probe_http_json_version(port) {
                    out.push(ws);
                }
                return out;
            }
        }

        // 2. Previously verified working WebSocket endpoint.
        if let Ok(g) = self.last_good_ws_url.lock() {
            if let Some(ref cached) = *g {
                push_unique(&mut out, cached.clone());
            }
        }

        // 3. Configured loopback debugging ports (/json/version responds immediately
        // without triggering interactive browser permission prompts).
        for &port in &self.ports {
            if let Some(ws) = probe_http_json_version(port) {
                push_unique(&mut out, ws);
            }
        }

        // 4. Chrome and Edge DevToolsActivePort files (chrome://inspect/#remote-debugging).
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            let files = [
                base.join(r"Google\Chrome\User Data\DevToolsActivePort"),
                base.join(r"Microsoft\Edge\User Data\DevToolsActivePort"),
                base.join(r"Google\Chrome Beta\User Data\DevToolsActivePort"),
            ];
            for file in files {
                if let Ok(raw) = fs::read_to_string(&file) {
                    let mut lines = raw.lines();
                    if let Some(port_str) = lines.next() {
                        if let Ok(port) = port_str.trim().parse::<u16>() {
                            let path = lines
                                .next()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("/devtools/browser");
                            if TcpStream::connect_timeout(
                                &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                                Duration::from_millis(60),
                            )
                            .is_ok()
                            {
                                push_unique(&mut out, format!("ws://127.0.0.1:{port}{path}"));
                            }
                        }
                    }
                }
            }
        }

        out
    }

    async fn try_connect_endpoint(
        &self,
        url: &str,
        attached: Option<&str>,
    ) -> Result<(CdpWsSession, Vec<CdpTabInfo>), AgentError> {
        let mut conn = CdpWsSession::connect(url, Duration::from_millis(650)).await?;
        let res = conn
            .send_cmd_with_timeout(
                "Target.getTargets",
                json!({}),
                None,
                Duration::from_millis(1200),
            )
            .await?;
        let tabs = parse_target_infos(&res, attached);
        Ok((conn, tabs))
    }

    async fn connect_with_targets(&self) -> Result<(CdpWsSession, Vec<CdpTabInfo>), AgentError> {
        let attached = self
            .attached_target_id
            .lock()
            .ok()
            .and_then(|g| g.clone());

        // Fast path: reuse verified cached WebSocket URL directly without probing ports.
        if !Self::has_env_override() {
            let cached_opt = self.last_good_ws_url.lock().ok().and_then(|g| g.clone());
            if let Some(cached_url) = cached_opt {
                match self
                    .try_connect_endpoint(&cached_url, attached.as_deref())
                    .await
                {
                    Ok(pair) => return Ok(pair),
                    Err(_) => self.clear_cached_ws(&cached_url),
                }
            }
        }

        let candidates = self.discover_browser_ws_candidates();
        if candidates.is_empty() {
            return Err(AgentError::new(
                ErrorCode::CdpUnavailable,
                "No local Chrome or Edge remote-debugging endpoint detected. Enable chrome://inspect/#remote-debugging or launch with --remote-debugging-port=9222.",
            ));
        }

        let mut errors: Vec<String> = Vec::new();
        for url in candidates {
            match self.try_connect_endpoint(&url, attached.as_deref()).await {
                Ok(pair) => {
                    if let Ok(mut g) = self.last_good_ws_url.lock() {
                        *g = Some(url);
                    }
                    return Ok(pair);
                }
                Err(e) => {
                    self.clear_cached_ws(&url);
                    errors.push(e.message);
                }
            }
        }

        Err(AgentError::new(
            ErrorCode::CdpUnavailable,
            format!("CDP connection failed across discovered endpoints: {}", errors.join("; ")),
        ))
    }

    fn clear_cached_ws(&self, failed_url: &str) {
        if let Ok(mut g) = self.last_good_ws_url.lock() {
            if g.as_deref() == Some(failed_url) {
                *g = None;
            }
        }
    }

    async fn open_target_session_with_id(
        &self,
        tab_hint: Option<&str>,
    ) -> Result<(CdpWsSession, String, String), AgentError> {
        let (mut conn, tabs) = self.connect_with_targets().await?;
        let target_id = self.resolve_target_id(tab_hint, &tabs)?;
        let attach_res = conn
            .send_cmd(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
            )
            .await?;
        let session_id = attach_res
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AgentError::new(
                    ErrorCode::InternalError,
                    "CDP Target.attachToTarget missing sessionId",
                )
            })?
            .to_string();
        Ok((conn, target_id, session_id))
    }

    async fn send_target_cmd(
        &self,
        tab_hint: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, AgentError> {
        let explicit_hint = tab_hint.map(str::trim).filter(|s| !s.is_empty());
        let saved_attached = self
            .attached_target_id
            .lock()
            .ok()
            .and_then(|g| g.clone());

        let mut guard = self.live_session.lock().await;
        if let Some(ref mut live) = *guard {
            let fresh = live.last_used.elapsed() < Duration::from_secs(45);
            let target_matches = match explicit_hint {
                Some(h) => live.target_id.eq_ignore_ascii_case(h),
                None => match saved_attached.as_deref() {
                    Some(saved) => live.target_id == saved,
                    None => true,
                },
            };
            if fresh && target_matches {
                match live
                    .conn
                    .send_cmd(method, params.clone(), Some(&live.session_id))
                    .await
                {
                    Ok(v) => {
                        live.last_used = Instant::now();
                        return Ok(v);
                    }
                    Err(e) if matches!(e.code, ErrorCode::CdpUnavailable | ErrorCode::Timeout) => {
                        *guard = None;
                    }
                    Err(e) => {
                        if e.message.contains("Session with given id not found")
                            || e.message.contains("No target with given id")
                        {
                            *guard = None;
                        } else {
                            return Err(e);
                        }
                    }
                }
            } else {
                *guard = None;
            }
        }

        let (mut conn, target_id, session_id) = self.open_target_session_with_id(tab_hint).await?;
        let res = conn.send_cmd(method, params, Some(&session_id)).await?;
        *guard = Some(PersistentCdpState {
            conn,
            target_id,
            session_id,
            last_used: Instant::now(),
        });
        Ok(res)
    }

    pub fn list_tabs(&self) -> Result<Vec<CdpTabInfo>, AgentError> {
        self.rt.block_on(async {
            let (_conn, tabs) = self.connect_with_targets().await?;
            Ok(tabs)
        })
    }

    pub fn attach_tab(&self, query: &str) -> Result<CdpTabInfo, AgentError> {
        let tabs = self.list_tabs()?;
        let q = query.trim().to_ascii_lowercase();
        let chosen = tabs
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(&q))
            .or_else(|| {
                tabs.iter().find(|t| {
                    t.url.to_ascii_lowercase().contains(&q)
                        || t.title.to_ascii_lowercase().contains(&q)
                })
            })
            .cloned()
            .ok_or_else(|| {
                AgentError::new(
                    ErrorCode::TargetNotFound,
                    format!("No open Chrome/Edge page tab matched '{query}'"),
                )
            })?;

        if let Ok(mut g) = self.attached_target_id.lock() {
            *g = Some(chosen.id.clone());
        }
        let chosen_id = chosen.id.clone();
        self.rt.block_on(async {
            let mut guard = self.live_session.lock().await;
            if guard
                .as_ref()
                .map(|s| s.target_id != chosen_id)
                .unwrap_or(false)
            {
                *guard = None;
            }
        });
        Ok(CdpTabInfo {
            attached: true,
            ..chosen
        })
    }

    fn resolve_target_id(
        &self,
        explicit: Option<&str>,
        tabs: &[CdpTabInfo],
    ) -> Result<String, AgentError> {
        if let Some(q) = explicit {
            if !q.trim().is_empty() {
                let qlc = q.trim().to_ascii_lowercase();
                if let Some(exact) = tabs.iter().find(|t| t.id.eq_ignore_ascii_case(&qlc)) {
                    return Ok(exact.id.clone());
                }
                if let Some(sub) = tabs.iter().find(|t| {
                    t.url.to_ascii_lowercase().contains(&qlc)
                        || t.title.to_ascii_lowercase().contains(&qlc)
                }) {
                    return Ok(sub.id.clone());
                }
                return Err(AgentError::new(
                    ErrorCode::TargetNotFound,
                    format!("CDP tab '{q}' not found"),
                ));
            }
        }
        if let Ok(g) = self.attached_target_id.lock() {
            if let Some(ref saved) = *g {
                if tabs.iter().any(|t| &t.id == saved) {
                    return Ok(saved.clone());
                }
            }
        }
        tabs.first().map(|t| t.id.clone()).ok_or_else(|| {
            AgentError::new(ErrorCode::TargetNotFound, "No open browser page tabs found")
        })
    }

    pub fn eval_js(&self, expression: &str, tab_hint: Option<&str>) -> Result<Value, AgentError> {
        let expr = expression.to_string();
        self.rt.block_on(async {
            let eval_res = self
                .send_target_cmd(
                    tab_hint,
                    "Runtime.evaluate",
                    json!({
                        "expression": expr,
                        "returnByValue": true,
                        "awaitPromise": true,
                        "userGesture": true
                    }),
                )
                .await?;

            if let Some(exc) = eval_res.get("exceptionDetails") {
                return Err(AgentError::new(
                    ErrorCode::InvalidArgument,
                    format!("CDP JS exception: {exc}"),
                ));
            }
            Ok(eval_res
                .pointer("/result/value")
                .cloned()
                .unwrap_or_else(|| eval_res.get("result").cloned().unwrap_or(Value::Null)))
        })
    }

    pub fn navigate(&self, url: &str, tab_hint: Option<&str>) -> Result<Value, AgentError> {
        let nav_url = url.to_string();
        self.rt.block_on(async {
            self.send_target_cmd(tab_hint, "Page.navigate", json!({ "url": nav_url }))
                .await
        })
    }

    pub fn ax_tree(&self, tab_hint: Option<&str>, max_nodes: usize) -> Result<Value, AgentError> {
        let cap = max_nodes.clamp(1, 2_000);
        self.rt.block_on(async {
            let raw = self
                .send_target_cmd(tab_hint, "Accessibility.getFullAXTree", json!({}))
                .await?;
            let nodes = compact_ax_tree_nodes(&raw, cap);
            Ok(json!({
                "count": nodes.len(),
                "nodes": nodes
            }))
        })
    }

    pub fn click_selector(
        &self,
        selector: &str,
        tab_hint: Option<&str>,
    ) -> Result<Value, AgentError> {
        let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
        let script = format!(
            r#"(() => {{
                const el = document.querySelector({sel_json});
                if (!el) return {{ ok: false, error: "selector_not_found" }};
                el.scrollIntoView({{ block: "center", inline: "center" }});
                if (typeof el.focus === "function") el.focus();
                el.click();
                return {{ ok: true, tag: el.tagName, text: (el.innerText || el.value || "").slice(0, 120) }};
            }})()"#
        );
        let val = self.eval_js(&script, tab_hint)?;
        if val.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err(AgentError::new(
                ErrorCode::TargetNotFound,
                format!("CDP selector not found: {selector}"),
            ));
        }
        Ok(val)
    }

    pub fn fill_selector(
        &self,
        selector: &str,
        text: &str,
        tab_hint: Option<&str>,
    ) -> Result<Value, AgentError> {
        let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
        let val_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
        let script = format!(
            r#"(() => {{
                const el = document.querySelector({sel_json});
                if (!el) return {{ ok: false, error: "selector_not_found" }};
                el.scrollIntoView({{ block: "center", inline: "center" }});
                el.focus();
                const proto = el instanceof HTMLTextAreaElement
                    ? HTMLTextAreaElement.prototype
                    : HTMLInputElement.prototype;
                const desc = Object.getOwnPropertyDescriptor(proto, "value");
                if (desc && desc.set) {{
                    desc.set.call(el, {val_json});
                }} else {{
                    el.value = {val_json};
                }}
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
                return {{ ok: true, tag: el.tagName }};
            }})()"#
        );
        let val = self.eval_js(&script, tab_hint)?;
        if val.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err(AgentError::new(
                ErrorCode::TargetNotFound,
                format!("CDP selector not found: {selector}"),
            ));
        }
        Ok(val)
    }

    pub fn wait_selector(
        &self,
        selector: &str,
        timeout_ms: u64,
        tab_hint: Option<&str>,
    ) -> Result<Value, AgentError> {
        let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
        let script = format!("Boolean(document.querySelector({sel_json}))");
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 60_000));
        loop {
            if let Ok(Value::Bool(true)) = self.eval_js(&script, tab_hint) {
                return Ok(json!({ "ok": true, "selector": selector }));
            }
            if Instant::now() >= deadline {
                return Err(AgentError::new(
                    ErrorCode::Timeout,
                    format!("Timed out waiting for CDP selector '{selector}'"),
                ));
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.iter().any(|existing| existing == &item) {
        vec.push(item);
    }
}

fn parse_target_infos(res: &Value, attached_id: Option<&str>) -> Vec<CdpTabInfo> {
    let infos = res
        .get("targetInfos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut tabs = Vec::new();
    for info in infos {
        let ttype = info
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if ttype != "page" {
            continue;
        }
        let id = info
            .get("targetId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let title = info
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let url = info
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let is_attached = attached_id == Some(id.as_str());
        tabs.push(CdpTabInfo {
            id,
            title,
            url,
            tab_type: ttype,
            attached: is_attached,
        });
    }
    tabs
}

fn compact_ax_tree_nodes(raw: &Value, max_nodes: usize) -> Vec<Value> {
    let Some(arr) = raw.get("nodes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for node in arr {
        if out.len() >= max_nodes {
            break;
        }
        if node.get("ignored").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let role = node
            .pointer("/role/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = node
            .pointer("/name/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let val = node
            .pointer("/value/value")
            .and_then(|v| {
                if let Some(s) = v.as_str() {
                    Some(s.to_string())
                } else if v.is_null() {
                    None
                } else {
                    Some(v.to_string())
                }
            })
            .unwrap_or_default();

        if matches!(
            role,
            "none" | "generic" | "InlineTextBox" | "StaticText" | "LineBreak"
        ) && name.trim().is_empty()
            && val.trim().is_empty()
        {
            continue;
        }
        if matches!(role, "InlineTextBox") {
            continue;
        }
        if matches!(role, "generic" | "none") && name.trim().is_empty() {
            continue;
        }

        let mut entry = json!({
            "role": role,
            "name": name,
        });
        if !val.is_empty() {
            entry["value"] = json!(val);
        }
        if let Some(dom_id) = node.get("backendDOMNodeId").and_then(Value::as_i64) {
            entry["backend_dom_node_id"] = json!(dom_id);
        }
        out.push(entry);
    }
    out
}

fn extract_loopback_ws_url(parsed: &Value) -> Option<String> {
    let ws = parsed.get("webSocketDebuggerUrl")?.as_str()?;
    if ws.starts_with("ws://127.0.0.1") || ws.starts_with("ws://localhost") {
        Some(ws.to_string())
    } else {
        None
    }
}

fn probe_http_json_version(port: u16) -> Option<String> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(60)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    // Note: Chromium's DevTools HTTP server uses HTTP/1.1 keep-alive and does not
    // immediately close the socket after writing the JSON body. Parse as soon as a
    // complete JSON payload arrives after the HTTP header separator instead of blocking
    // until EOF.
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Ok(text) = std::str::from_utf8(&buf) {
                    if let Some((_, body)) = text.split_once("\r\n\r\n") {
                        if let Ok(parsed) = serde_json::from_str::<Value>(body.trim()) {
                            return extract_loopback_ws_url(&parsed);
                        }
                    }
                }
                if buf.len() > 64 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let text = std::str::from_utf8(&buf).ok()?;
    let (_, body) = text.split_once("\r\n\r\n")?;
    let parsed: Value = serde_json::from_str(body.trim()).ok()?;
    extract_loopback_ws_url(&parsed)
}

struct CdpWsSession {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next_id: u64,
}

impl CdpWsSession {
    async fn connect(url: &str, connect_timeout: Duration) -> Result<Self, AgentError> {
        let (ws, _) = timeout(connect_timeout, connect_async(url))
            .await
            .map_err(|_| {
                AgentError::new(
                    ErrorCode::CdpUnavailable,
                    format!("CDP connect timed out: {url}"),
                )
            })?
            .map_err(|e| {
                AgentError::new(
                    ErrorCode::CdpUnavailable,
                    format!("CDP connect failed ({url}): {e}"),
                )
            })?;
        Ok(Self { ws, next_id: 1 })
    }

    async fn send_cmd(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, AgentError> {
        self.send_cmd_with_timeout(method, params, session_id, Duration::from_secs(10))
            .await
    }

    async fn send_cmd_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        cmd_timeout: Duration,
    ) -> Result<Value, AgentError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params
        });
        if let Some(sid) = session_id {
            msg["sessionId"] = json!(sid);
        }

        self.ws
            .send(Message::Text(msg.to_string().into()))
            .await
            .map_err(|e| {
                AgentError::new(ErrorCode::CdpUnavailable, format!("CDP send failed: {e}"))
            })?;

        let read_fut = async {
            while let Some(frame) = self.ws.next().await {
                let frame = frame.map_err(|e| {
                    AgentError::new(ErrorCode::CdpUnavailable, format!("CDP read error: {e}"))
                })?;
                if let Message::Text(txt) = frame {
                    let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                        continue;
                    };
                    if val.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = val.get("error") {
                            return Err(AgentError::new(
                                ErrorCode::InvalidArgument,
                                format!("CDP {method} error: {err}"),
                            ));
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
            }
            Err(AgentError::new(
                ErrorCode::CdpUnavailable,
                "CDP WebSocket closed before response",
            ))
        };

        timeout(cmd_timeout, read_fut)
            .await
            .map_err(|_| AgentError::new(ErrorCode::Timeout, format!("CDP {method} timed out")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn compact_ax_tree_filters_ignored_and_inline_noise() {
        let sample = json!({
            "nodes": [
                { "ignored": true, "role": { "value": "button" }, "name": { "value": "Hidden" } },
                { "ignored": false, "role": { "value": "generic" }, "name": { "value": "" } },
                { "ignored": false, "role": { "value": "InlineTextBox" }, "name": { "value": "Run" } },
                { "ignored": false, "role": { "value": "textbox" }, "name": { "value": "Search" }, "value": { "value": "FastCDP" }, "backendDOMNodeId": 12 },
                { "ignored": false, "role": { "value": "button" }, "name": { "value": "Run" }, "backendDOMNodeId": 15 }
            ]
        });
        let out = compact_ax_tree_nodes(&sample, 50);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["role"], json!("textbox"));
        assert_eq!(out[0]["value"], json!("FastCDP"));
        assert_eq!(out[1]["role"], json!("button"));
        assert_eq!(out[1]["name"], json!("Run"));
    }

    #[test]
    fn probe_http_json_version_parses_keep_alive_response_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_ws = format!("ws://127.0.0.1:{port}/devtools/browser/mock-uuid");
        let ws_for_srv = expected_ws.clone();

        let srv = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 256];
            let _ = sock.read(&mut req_buf);
            let body = format!(r#"{{"Browser":"Chrome/159","webSocketDebuggerUrl":"{ws_for_srv}"}}"#);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();
            // Intentionally hold the TCP socket open for 500 ms like Chromium HTTP/1.1 keep-alive
            std::thread::sleep(Duration::from_millis(500));
        });

        let t0 = Instant::now();
        let discovered = probe_http_json_version(port);
        let elapsed = t0.elapsed();
        assert_eq!(discovered.as_deref(), Some(expected_ws.as_str()));
        assert!(elapsed < Duration::from_millis(80), "Expected immediate return, took {elapsed:?}");
        let _ = srv.join();
    }
}
