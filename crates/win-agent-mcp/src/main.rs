#![recursion_limit = "512"]

use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::os::windows::process::CommandExt;
use std::thread;
use std::time::{Duration, Instant};
use win_agent_proto::{
    ActGoalRequest, ActRequest, AppRequest, ClipboardRequest, IpcRequest, IpcResponse,
    ObserveRequest, RecipeRequest, RunScriptRequest, WaitRequest, WindowRequest, read_frame_sync,
    write_frame_sync,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS, GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{PCWSTR, PWSTR};

const SERVER_INSTRUCTIONS: &str = "WinAgent high-speed Windows computer-use engine (9 tools). \
Prefer `recipe(action='run', ...)` for recurring flows (`window.ensure_ready`, `vscode.new_file_and_save`, `paint.paste_image`), `observe(focus_title=..., uia=true, ocr=true)` for parallel fused snapshots (compact `uia_compact` + offline `Windows.Media.Ocr` `ocr_compact`), \
`act_goal` (when `GEMINI_API_KEY` or `WIN_AGENT_REFLEX_ENDPOINT` is configured) for fast low-thinking micro-agent loops, and `run_script` for self-checking JS batches. \
In `run_script`: `screen.ocr()`/`findText()`/`clickText()`, `wait.any([...])`, `wait.titleChanged(prev, ms)`, `wait.caretReady(ms)`, `clipboard.setText`/`pasteImage`, `recipe.run(name, params)`. \
Skip `return_capture` on intermediate steps when verifying via title, OCR, pixel stats, or disk.";

fn current_user_sid() -> String {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return "unknown".to_string();
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return "unknown".to_string();
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            needed,
            &mut needed,
        );
        if ok.is_err() {
            let _ = CloseHandle(token);
            return "unknown".to_string();
        }
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_ptr = PWSTR::null();
        let res = if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr).is_ok() && !sid_ptr.is_null() {
            let s = sid_ptr.to_string().unwrap_or_else(|_| "unknown".to_string());
            let _ = LocalFree(HLOCAL(sid_ptr.0 as *mut _));
            s
        } else {
            "unknown".to_string()
        };
        let _ = CloseHandle(token);
        res
    }
}

fn pipe_path() -> String {
    if let Ok(override_pipe) = std::env::var("WIN_AGENT_PIPE") {
        if !override_pipe.trim().is_empty() {
            return override_pipe;
        }
    }
    format!(r"\\.\pipe\win-agentd-{}", current_user_sid())
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn try_open_pipe(path: &str) -> io::Result<File> {
    let wide = wide_null(path);
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0)
            .open(path)
        {
            Ok(f) => return Ok(f),
            Err(e) => {
                let raw = e.raw_os_error().unwrap_or(0) as u32;
                if raw == ERROR_PIPE_BUSY.0 {
                    let waited = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 1000).as_bool() };
                    if waited {
                        continue;
                    }
                }
                return Err(e);
            }
        }
    }
}

fn resolve_daemon_candidates() -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("WIN_AGENTD_PATH") {
        if !p.trim().is_empty() {
            out.push((PathBuf::from(p), false));
        }
    }
    let prog_files = PathBuf::from(r"C:\Program Files\WinAgent\win-agentd.exe");
    out.push((prog_files, true));

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push((dir.join("win-agentd.exe"), false));
        }
    }
    out
}

fn spawn_daemon() -> Result<(), String> {
    for (candidate, use_shell_execute) in resolve_daemon_candidates() {
        if !candidate.is_file() {
            continue;
        }
        if use_shell_execute && spawn_via_shell_execute(&candidate).is_ok() {
            return Ok(());
        }
        let res = Command::new(&candidate)
            .creation_flags(CREATE_NO_WINDOW.0 | DETACHED_PROCESS.0)
            .spawn();
        if res.is_ok() {
            return Ok(());
        }
    }
    Err("Could not locate or start win-agentd.exe".to_string())
}

fn spawn_via_shell_execute(exe: &Path) -> Result<(), String> {
    unsafe {
        let file_w = wide_null(&exe.to_string_lossy());
        let verb_w = wide_null("open");
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(file_w.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if ShellExecuteExW(&mut sei).is_ok() {
            if !sei.hProcess.is_invalid() {
                let _ = CloseHandle(sei.hProcess);
            }
            Ok(())
        } else {
            Err("ShellExecuteExW failed".to_string())
        }
    }
}

struct DaemonClient {
    pipe_name: String,
    conn: Option<File>,
}

impl DaemonClient {
    fn new() -> Self {
        Self {
            pipe_name: pipe_path(),
            conn: None,
        }
    }

    fn ensure_connected(&mut self) -> Result<&mut File, String> {
        if self.conn.is_none() {
            match try_open_pipe(&self.pipe_name) {
                Ok(f) => self.conn = Some(f),
                Err(e) => {
                    let raw = e.raw_os_error().unwrap_or(0) as u32;
                    if raw == ERROR_FILE_NOT_FOUND.0 {
                        spawn_daemon()?;
                        let deadline = Instant::now() + Duration::from_millis(3500);
                        loop {
                            thread::sleep(Duration::from_millis(25));
                            if let Ok(f) = try_open_pipe(&self.pipe_name) {
                                self.conn = Some(f);
                                break;
                            }
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "Timed out waiting for WinAgent daemon pipe {}",
                                    self.pipe_name
                                ));
                            }
                        }
                    } else {
                        return Err(format!("Failed to open WinAgent pipe {}: {e}", self.pipe_name));
                    }
                }
            }
        }
        Ok(self.conn.as_mut().unwrap())
    }

    fn call(&mut self, req: &IpcRequest) -> Result<IpcResponse, String> {
        for attempt in 0..2 {
            let file = self.ensure_connected()?;
            if let Err(e) = write_frame_sync(file, req) {
                self.conn = None;
                if attempt == 0 {
                    continue;
                }
                return Err(format!("IPC write failed: {e}"));
            }
            match read_frame_sync::<_, IpcResponse>(file) {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    self.conn = None;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(format!("IPC read failed: {e}"));
                }
            }
        }
        Err("IPC call failed after retry".to_string())
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "observe",
            "description": "Fast desktop and window state capture (<15 ms JPEG + optional single-IPC UIA controls + window list + Chrome/Edge CDP tabs). Defaults to active_window at 1280px max-edge JPEG with a server-side frame_id for exact coordinate mapping.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["active_window", "full", "window", "rect", "display"], "description": "Capture target (default: active_window)." },
                    "hwnd": { "type": "integer", "description": "Target window handle when scope='window'." },
                    "title_match": { "type": "string", "description": "Case-insensitive window title substring when scope='window'." },
                    "rect": { "type": "array", "items": { "type": "integer" }, "description": "Virtual desktop [left, top, right, bottom] when scope='rect'." },
                    "display": { "type": "integer", "description": "Zero-based display index when scope='display'." },
                    "vision": { "type": "boolean", "description": "Include captured image (default: true)." },
                    "uia": { "type": "boolean", "description": "Include fast single-IPC UIA interactive/scrollable controls with live ref_ids (default: false)." },
                    "uia_format": { "type": "string", "enum": ["compact", "json"], "description": "UIA output format when uia=true (default: compact tabular text; pass json for full nested objects)." },
                    "uia_max_elements": { "type": "integer", "description": "Max UIA elements to return (default: 300)." },
                    "ocr": { "type": "boolean", "description": "Run offline Windows.Media.Ocr in parallel with capture and UIA (default: false)." },
                    "ocr_format": { "type": "string", "enum": ["compact", "json"], "description": "OCR output format when ocr=true (default: compact)." },
                    "focus_title": { "type": "string", "description": "Optional window title substring to focus before capturing (fuses focus + observe into 1 call)." },
                    "windows": { "type": "boolean", "description": "Include top-level visible window inventory (default: true)." },
                    "cdp_tabs": { "type": "boolean", "description": "Include open Chrome/Edge CDP tabs when remote debugging is active (default: false)." },
                    "max_edge": { "type": "integer", "description": "Max long-edge pixel size; 0 keeps 1:1 native resolution (default: 1280)." },
                    "format": { "type": "string", "enum": ["jpeg", "png"], "description": "Image codec (default: jpeg; zoom_rect defaults to lossless png)." },
                    "quality": { "type": "integer", "description": "JPEG quality 1-100 (default: 80)." },
                    "zoom_rect": { "type": "array", "items": { "type": "integer" }, "description": "Optional [left, top, right, bottom] lossless 1:1 crop (mapped via diff_from_frame_id if provided, else virtual coords)." },
                    "diff_from_frame_id": { "type": "string", "description": "Compare against an earlier frame_id using 64x64 xxh3 tile hashing." },
                    "diff_only": { "type": "boolean", "description": "Omit image bytes if unchanged, or crop strictly to the dirty bounding box." }
                }
            }
        },
        {
            "name": "act",
            "description": "Execute a batched sequence of mouse, keyboard, UIA pattern, window, wait, and CDP steps in a single round-trip, with optional inline frame-settled post-action capture.",
            "inputSchema": {
                "type": "object",
                "required": ["steps"],
                "properties": {
                    "steps": {
                        "type": "array",
                        "description": "Ordered step objects. Supported op values: click, double_click, right_click, middle_click, move, drag (supports duration_ms=0 zero-sleep), polyline (points=[[x,y],...]), scroll, type, hotkey, key_down, key_up, uia_invoke, uia_set_value, uia_toggle, uia_select, uia_expand, uia_collapse, uia_scroll, uia_focus, focus_window, wait_event, wait_settle, sleep_ms, cdp_attach, cdp_eval, cdp_click, cdp_fill, cdp_navigate, cdp_wait_selector, cdp_ax_tree.",
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": {
                                "op": { "type": "string" },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "to_x": { "type": "number" },
                                "to_y": { "type": "number" },
                                "ref_id": { "type": "string", "description": "UIA element ref_id from observe(uia=true)." },
                                "text": { "type": "string" },
                                "keys": { "type": "string", "description": "Key chord such as 'ctrl+s', 'alt+tab', 'enter'." },
                                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                "delta_x": { "type": "integer", "description": "Horizontal wheel ticks (+right, -left)." },
                                "delta_y": { "type": "integer", "description": "Vertical wheel ticks (+up, -down)." },
                                "clear": { "type": "boolean" },
                                "press_enter": { "type": "boolean" },
                                "hwnd": { "type": "integer" },
                                "title_match": { "type": "string" },
                                "kind": { "type": "string" },
                                "selector": { "type": "string" },
                                "tab_id": { "type": "string" },
                                "url": { "type": "string" },
                                "duration_ms": { "type": "integer" },
                                "timeout_ms": { "type": "integer" },
                                "quiet_ms": { "type": "integer" },
                                "frame_id": { "type": "string" },
                                "points": { "type": "array", "items": { "type": "array", "items": { "type": "number" } }, "description": "Vertex list [[x, y], ...] for op='polyline'." }
                            }
                        }
                    },
                    "frame_id": { "type": "string", "description": "Reference frame_id so x/y image coordinates map accurately to physical virtual-desktop pixels." },
                    "coord_space": { "type": "string", "enum": ["auto", "image", "virtual", "norm1000"], "description": "Coordinate space for x/y (default: auto, uses image space when frame_id is set)." },
                    "abort_on_error": { "type": "boolean", "description": "Stop remaining steps on first failure (default: true)." },
                    "after": {
                        "type": "object",
                        "description": "Optional inline post-action settle wait and observation in the same turn.",
                        "properties": {
                            "capture": { "type": "string", "enum": ["none", "active_window", "dirty_crop", "full"] },
                            "wait_settle_ms": { "type": "integer", "description": "Pixel quiescence window in ms (default: 100)." },
                            "max_wait_ms": { "type": "integer", "description": "Max settle wait in ms (default: 800)." },
                            "uia": { "type": "boolean" },
                            "uia_format": { "type": "string", "enum": ["compact", "json"], "description": "UIA output format when uia=true (default: compact)." },
                            "ocr": { "type": "boolean", "description": "Run offline Windows.Media.Ocr after the action (default: false)." },
                            "diff_only": { "type": "boolean" },
                            "max_edge": { "type": "integer" },
                            "format": { "type": "string", "enum": ["jpeg", "png"] },
                            "quality": { "type": "integer" }
                        }
                    }
                }
            }
        },
        {
            "name": "run_script",
            "description": "Execute stateful JavaScript inside an in-process QuickJS-NG sandbox with direct synchronous bindings to `screen`, `uia`, `input`, `win`, `app`, `wait`, `clipboard`, and `cdp` (no raw filesystem or shell access). Variables on `globalThis` persist per `session_id`.",
            "inputSchema": {
                "type": "object",
                "required": ["code"],
                "properties": {
                    "code": { "type": "string", "description": "JavaScript body or expression (wrapped in `(function(){ ... })()` if `return` is used)." },
                    "session_id": { "type": "string", "description": "Persistent REPL session identifier (default: 'default')." },
                    "reset": { "type": "boolean", "description": "Reset the session context before executing (default: false)." },
                    "timeout_ms": { "type": "integer", "description": "Wall-clock execution deadline in ms (default: 15000, max: 60000)." },
                    "max_actions": { "type": "integer", "description": "Max mutating desktop/CDP actions allowed in this script run (default: 500)." },
                    "return_capture": { "type": "string", "enum": ["none", "active_window", "full", "dirty_crop"], "description": "Optional screenshot attached automatically after script finishes." }
                }
            }
        },
        {
            "name": "wait",
            "description": "Event-driven wait using WinEventHook, frame quiescence, UIA, or CDP selector without full-tree polling loops.",
            "inputSchema": {
                "type": "object",
                "required": ["kind"],
                "properties": {
                    "kind": { "type": "string", "enum": ["active_window", "window_opened", "focus_changed", "title_changed", "caret_ready", "ocr_text", "any", "screen_changed", "screen_settled", "uia_match", "cdp_selector"] },
                    "match_text": { "type": "string", "description": "Substring or CSS selector to match." },
                    "window_title": { "type": "string", "description": "Optional window title filter." },
                    "role": { "type": "string", "description": "Optional UIA role filter when kind='uia_match'." },
                    "rect": { "type": "array", "items": { "type": "integer" }, "description": "Optional [left, top, right, bottom] region for kind='ocr_text'." },
                    "quiet_ms": { "type": "integer", "description": "Stability window for screen_settled (default: 100)." },
                    "timeout_ms": { "type": "integer", "description": "Timeout in ms (default: 5000)." },
                    "any": { "type": "array", "items": { "type": "object" }, "description": "List of wait condition objects to race when kind='any'." }
                }
            }
        },
        {
            "name": "window",
            "description": "Sub-2ms Win32 top-level window listing, focus switching, move/resize, minimize/maximize/restore, and close.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "focus", "move_resize", "minimize", "maximize", "restore", "close"] },
                    "hwnd": { "type": "integer" },
                    "title_match": { "type": "string" },
                    "rect": { "type": "array", "items": { "type": "integer" }, "description": "[left, top, right, bottom] for move_resize." }
                }
            }
        },
        {
            "name": "app",
            "description": "Fast application launcher using cached Windows AppsFolder COM items and direct Win32 process creation (zero PowerShell).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["launch", "launch_exe", "list_installed"] },
                    "name": { "type": "string", "description": "Start Menu app name or AUMID when action='launch' or filter for 'list_installed'." },
                    "exe": { "type": "string", "description": "Executable path when action='launch_exe'." },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string" },
                    "wait_window_ms": { "type": "integer", "description": "Optional event wait for new window (default: 3000; 0 skips wait)." }
                }
            }
        },
        {
            "name": "clipboard",
            "description": "Read, write, clear Unicode clipboard text, or set PNG images (CF_DIB + PNG format) without polluting Windows Clipboard History.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set", "set_image", "clear"] },
                    "text": { "type": "string" },
                    "image_path": { "type": "string", "description": "Local PNG file path when action='set_image'." },
                    "image_base64": { "type": "string", "description": "Base64-encoded PNG (optional data URL prefix) when action='set_image'." }
                }
            }
        },
        {
            "name": "recipe",
            "description": "Manage and replay parameterized QuickJS desktop recipes (0 intermediate LLM turns). Built-ins: window.ensure_ready, vscode.new_file_save, paint.paste_image.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "get", "save", "delete", "run"] },
                    "name": { "type": "string", "description": "Recipe name ([a-zA-Z0-9._-], max 64 chars)." },
                    "description": { "type": "string" },
                    "app_hint": { "type": "string" },
                    "params_schema": { "type": "array", "items": { "type": "string" } },
                    "code": { "type": "string", "description": "QuickJS body receiving `params` object (when action='save')." },
                    "params": { "type": "object", "description": "Parameters passed as `params` when action='run'." },
                    "timeout_ms": { "type": "integer" },
                    "max_actions": { "type": "integer" },
                    "return_capture": { "type": "string", "enum": ["none", "active_window", "full", "dirty_crop"] }
                }
            }
        },
        {
            "name": "act_goal",
            "description": "Run a fast embedded reflex micro-agent loop inside win-agentd using WinHTTP/2 (default: gemini-3.5-flash-lite with thinking_level='minimal' via GEMINI_API_KEY, or a local OpenAI-compatible server via WIN_AGENT_REFLEX_ENDPOINT).",
            "inputSchema": {
                "type": "object",
                "required": ["goal"],
                "properties": {
                    "goal": { "type": "string", "description": "Concise UI goal to execute." },
                    "target_window": { "type": "string", "description": "Optional window title substring to focus first." },
                    "max_steps": { "type": "integer", "description": "Max reflex steps (default: 8, max: 20)." },
                    "use_vision": { "type": "string", "enum": ["auto", "always", "never"], "description": "Attach compact 720px JPEG (default: auto, text/UIA/OCR first)." },
                    "model": { "type": "string", "description": "Optional model override." },
                    "timeout_ms": { "type": "integer", "description": "Total wall-clock timeout in ms (default: 30000)." },
                    "return_capture": { "type": "string", "enum": ["none", "active_window", "full"] }
                }
            }
        }
    ])
}

fn parse_tool_call(name: &str, args: Value) -> Result<IpcRequest, String> {
    let obj = if args.is_null() { json!({}) } else { args };
    match name {
        "observe" => serde_json::from_value::<ObserveRequest>(obj)
            .map(IpcRequest::Observe)
            .map_err(|e| format!("Invalid observe arguments: {e}")),
        "act" => serde_json::from_value::<ActRequest>(obj)
            .map(IpcRequest::Act)
            .map_err(|e| format!("Invalid act arguments: {e}")),
        "run_script" => serde_json::from_value::<RunScriptRequest>(obj)
            .map(IpcRequest::RunScript)
            .map_err(|e| format!("Invalid run_script arguments: {e}")),
        "wait" => serde_json::from_value::<WaitRequest>(obj)
            .map(IpcRequest::Wait)
            .map_err(|e| format!("Invalid wait arguments: {e}")),
        "window" => serde_json::from_value::<WindowRequest>(obj)
            .map(IpcRequest::Window)
            .map_err(|e| format!("Invalid window arguments: {e}")),
        "app" => serde_json::from_value::<AppRequest>(obj)
            .map(IpcRequest::App)
            .map_err(|e| format!("Invalid app arguments: {e}")),
        "clipboard" => serde_json::from_value::<ClipboardRequest>(obj)
            .map(IpcRequest::Clipboard)
            .map_err(|e| format!("Invalid clipboard arguments: {e}")),
        "recipe" => serde_json::from_value::<RecipeRequest>(obj)
            .map(IpcRequest::Recipe)
            .map_err(|e| format!("Invalid recipe arguments: {e}")),
        "act_goal" => serde_json::from_value::<ActGoalRequest>(obj)
            .map(IpcRequest::ActGoal)
            .map_err(|e| format!("Invalid act_goal arguments: {e}")),
        other => Err(format!("Unknown tool: {other}")),
    }
}

fn format_ipc_response(resp: IpcResponse) -> Value {
    match resp {
        IpcResponse::Ok { elapsed_ms, mut output } => {
            if let Some(map) = output.summary_json.as_object_mut() {
                map.entry("daemon_elapsed_ms".to_string())
                    .or_insert_with(|| json!((elapsed_ms * 100.0).round() / 100.0));
            }
            let mut content = vec![json!({
                "type": "text",
                "text": serde_json::to_string(&output.summary_json).unwrap_or_else(|_| "{}".to_string())
            })];
            if let Some(img) = output.image {
                content.push(json!({
                    "type": "image",
                    "data": img.base64_data,
                    "mimeType": img.mime_type
                }));
            }
            json!({
                "content": content,
                "isError": false
            })
        }
        IpcResponse::Err {
            elapsed_ms,
            error,
            partial_output,
        } => {
            let mut payload = json!({
                "ok": false,
                "error": error,
                "daemon_elapsed_ms": (elapsed_ms * 100.0).round() / 100.0,
            });
            let mut content = Vec::new();
            if let Some(partial) = partial_output {
                payload["partial"] = partial.summary_json;
                content.push(json!({
                    "type": "text",
                    "text": serde_json::to_string(&payload).unwrap_or_default()
                }));
                if let Some(img) = partial.image {
                    content.push(json!({
                        "type": "image",
                        "data": img.base64_data,
                        "mimeType": img.mime_type
                    }));
                }
            } else {
                content.push(json!({
                    "type": "text",
                    "text": serde_json::to_string(&payload).unwrap_or_default()
                }));
            }
            json!({
                "content": content,
                "isError": true
            })
        }
    }
}

fn handle_rpc(msg: Value, client: &mut DaemonClient) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

    // Notifications have no `id`
    id.as_ref()?;
    let id_val = id.unwrap();

    match method {
        "initialize" => {
            let req_ver = msg
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            let negotiated = match req_ver {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => req_ver,
                _ => "2024-11-05",
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "win-agent",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "tools": tool_definitions()
            }
        })),
        "tools/call" => {
            let tool_name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(Value::Null);
            let result_val = match parse_tool_call(tool_name, args) {
                Ok(ipc_req) => match client.call(&ipc_req) {
                    Ok(ipc_resp) => format_ipc_response(ipc_resp),
                    Err(transport_err) => json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string(&json!({
                                "ok": false,
                                "error": {
                                    "code": "INTERNAL_ERROR",
                                    "message": transport_err
                                }
                            })).unwrap_or_default()
                        }],
                        "isError": true
                    }),
                },
                Err(arg_err) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&json!({
                            "ok": false,
                            "error": {
                                "code": "INVALID_ARGUMENT",
                                "message": arg_err
                            }
                        })).unwrap_or_default()
                    }],
                    "isError": true
                }),
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": result_val
            }))
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut client = DaemonClient::new();

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Support both standard MCP newline-delimited JSON-RPC and Content-Length headers
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            if let Ok(content_len) = rest.trim().parse::<usize>() {
                // Consume remaining header lines until blank line
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr.trim().is_empty() {
                        break;
                    }
                }
                let mut body = vec![0u8; content_len];
                if io::Read::read_exact(&mut reader, &mut body).is_err() {
                    break;
                }
                if let Ok(msg) = serde_json::from_slice::<Value>(&body) {
                    if let Some(resp) = handle_rpc(msg, &mut client) {
                        if let Ok(bytes) = serde_json::to_vec(&resp) {
                            let _ = write!(writer, "Content-Length: {}\r\n\r\n", bytes.len());
                            let _ = writer.write_all(&bytes);
                            let _ = writer.flush();
                        }
                    }
                }
                continue;
            }
        }

        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(resp) = handle_rpc(msg, &mut client) {
            if let Ok(serialized) = serde_json::to_string(&resp) {
                let _ = writeln!(writer, "{serialized}");
                let _ = writer.flush();
            }
        }
    }
}
