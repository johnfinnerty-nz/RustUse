use serde::{Deserialize, Deserializer, Serialize};
use std::io::{self, Read, Write};
use thiserror::Error;

pub const MAX_IPC_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IPC frame size {0} exceeds maximum {MAX_IPC_FRAME_BYTES} bytes")]
    FrameTooLarge(usize),
    #[error("Unexpected EOF while reading IPC frame")]
    UnexpectedEof,
}

pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtoError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn write_frame_sync<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), ProtoError> {
    let bytes = encode_frame(msg)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

pub fn read_frame_sync<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> Result<T, ProtoError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(ProtoError::UnexpectedEof),
        Err(e) => return Err(ProtoError::Io(e)),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(ProtoError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let decoded = serde_json::from_slice(&payload)?;
    Ok(decoded)
}

// ---------------------------------------------------------------------------
// Defensive deserializers for MCP clients that stringify lists or booleans
// ---------------------------------------------------------------------------

pub fn flex_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrStr {
        Bool(bool),
        Str(String),
        Int(i64),
    }
    match BoolOrStr::deserialize(deserializer)? {
        BoolOrStr::Bool(b) => Ok(b),
        BoolOrStr::Int(i) => Ok(i != 0),
        BoolOrStr::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            other => Err(serde::de::Error::custom(format!("invalid boolean string: {other}"))),
        },
    }
}

pub fn flex_opt_i32_4<'de, D>(deserializer: D) -> Result<Option<[i32; 4]>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ArrOrStr {
        Arr([i32; 4]),
        Str(String),
    }
    let opt = Option::<ArrOrStr>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(ArrOrStr::Arr(a)) => Ok(Some(a)),
        Some(ArrOrStr::Str(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            serde_json::from_str::<[i32; 4]>(trimmed)
                .map(Some)
                .map_err(serde::de::Error::custom)
        }
    }
}

pub fn flex_vec_string<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum VecOrStr {
        Vec(Vec<String>),
        Str(String),
    }
    match Option::<VecOrStr>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(VecOrStr::Vec(v)) => Ok(v),
        Some(VecOrStr::Str(s)) => {
            let t = s.trim();
            if t.starts_with('[') {
                serde_json::from_str::<Vec<String>>(t).map_err(serde::de::Error::custom)
            } else if t.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![s])
            }
        }
    }
}

pub fn flex_act_steps<'de, D>(deserializer: D) -> Result<Vec<ActStep>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StepsOrStr {
        Steps(Vec<ActStep>),
        Str(String),
    }
    match StepsOrStr::deserialize(deserializer)? {
        StepsOrStr::Steps(v) => Ok(v),
        StepsOrStr::Str(s) => serde_json::from_str::<Vec<ActStep>>(s.trim()).map_err(serde::de::Error::custom),
    }
}

// ---------------------------------------------------------------------------
// Geometry & Server-Side Coordinate Mapping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PointI32 {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RectI32 {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI32 {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self { left, top, right, bottom }
    }

    pub fn from_array(a: [i32; 4]) -> Self {
        Self {
            left: a[0],
            top: a[1],
            right: a[2],
            bottom: a[3],
        }
    }

    pub fn to_array(self) -> [i32; 4] {
        [self.left, self.top, self.right, self.bottom]
    }

    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn is_empty(self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub fn center(self) -> PointI32 {
        PointI32 {
            x: self.left + self.width() / 2,
            y: self.top + self.height() / 2,
        }
    }

    pub fn intersect(self, other: Self) -> Self {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        if right <= left || bottom <= top {
            Self::default()
        } else {
            Self { left, top, right, bottom }
        }
    }

    pub fn contains_point(self, p: PointI32) -> bool {
        p.x >= self.left && p.x < self.right && p.y >= self.top && p.y < self.bottom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    #[default]
    Auto,
    Image,
    Virtual,
    Norm1000,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameMeta {
    pub frame_id: String,
    pub virtual_rect: RectI32,
    pub image_width: u32,
    pub image_height: u32,
    pub dpi: u32,
    pub captured_at_ms: u64,
    pub backend: String,
}

impl FrameMeta {
    pub fn map_to_virtual(&self, x: f64, y: f64, space: CoordSpace) -> PointI32 {
        let vw = self.virtual_rect.width().max(1) as f64;
        let vh = self.virtual_rect.height().max(1) as f64;
        let (rx, ry) = match space {
            CoordSpace::Virtual => {
                return PointI32 {
                    x: x.round() as i32,
                    y: y.round() as i32,
                };
            }
            CoordSpace::Norm1000 => ((x / 1000.0).clamp(0.0, 1.0), (y / 1000.0).clamp(0.0, 1.0)),
            CoordSpace::Auto | CoordSpace::Image => {
                let iw = self.image_width.max(1) as f64;
                let ih = self.image_height.max(1) as f64;
                ((x / iw).clamp(0.0, 1.0), (y / ih).clamp(0.0, 1.0))
            }
        };
        let vx = self.virtual_rect.left + (rx * (vw - 1.0)).round() as i32;
        let vy = self.virtual_rect.top + (ry * (vh - 1.0)).round() as i32;
        PointI32 {
            x: vx.clamp(self.virtual_rect.left, (self.virtual_rect.right - 1).max(self.virtual_rect.left)),
            y: vy.clamp(self.virtual_rect.top, (self.virtual_rect.bottom - 1).max(self.virtual_rect.top)),
        }
    }

    pub fn map_rect_to_virtual(&self, rect: RectI32, space: CoordSpace) -> RectI32 {
        if matches!(space, CoordSpace::Virtual) {
            return rect;
        }
        let tl = self.map_to_virtual(rect.left as f64, rect.top as f64, space);
        let br = self.map_to_virtual(rect.right as f64, rect.bottom as f64, space);
        RectI32 {
            left: tl.x.min(br.x),
            top: tl.y.min(br.y),
            right: (tl.x.max(br.x) + 1).min(self.virtual_rect.right),
            bottom: (tl.y.max(br.y) + 1).min(self.virtual_rect.bottom),
        }
    }
}

/// Maps a physical virtual-desktop coordinate into Win32 `SendInput` normalized
/// `[0..65535]` virtual-desktop coordinates (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`).
pub fn virtual_point_to_sendinput_norm(p: PointI32, virtual_desktop: RectI32) -> (i32, i32) {
    let w = virtual_desktop.width().max(2) as i64;
    let h = virtual_desktop.height().max(2) as i64;
    let dx = (((p.x as i64 - virtual_desktop.left as i64) * 65535) / (w - 1)).clamp(0, 65535) as i32;
    let dy = (((p.y as i64 - virtual_desktop.top as i64) * 65535) / (h - 1)).clamp(0, 65535) as i32;
    (dx, dy)
}

// ---------------------------------------------------------------------------
// Error Codes & Envelopes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    UipiBlocked,
    DeniedSensitiveWindow,
    AbortedByUser,
    Timeout,
    CdpUnavailable,
    StaleFrameId,
    StaleElementRef,
    InvalidArgument,
    TargetNotFound,
    InternalError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
}

impl AgentError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            step_index: None,
        }
    }

    pub fn with_step(mut self, idx: usize) -> Self {
        self.step_index = Some(idx);
        self
    }
}

// ---------------------------------------------------------------------------
// Shared View Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub process_name: String,
    pub class_name: String,
    pub title: String,
    pub rect: RectI32,
    pub state: String,
    pub is_active: bool,
    pub is_elevated: bool,
    pub is_denied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaElementInfo {
    pub ref_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub control_type: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub automation_id: String,
    pub rect: RectI32,
    pub center: PointI32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_center: Option<PointI32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub focused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toggle_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand_state: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_password: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpTabInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub tab_type: String,
    pub attached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePayload {
    pub mime_type: String,
    pub base64_data: String,
    pub frame: FrameMeta,
    #[serde(default)]
    pub is_dirty_crop: bool,
    #[serde(default)]
    pub redacted_windows: usize,
}

// ---------------------------------------------------------------------------
// Tool Requests
// ---------------------------------------------------------------------------

fn default_true() -> bool {
    true
}
fn default_scope() -> String {
    "active_window".to_string()
}
fn default_max_edge() -> u32 {
    1280
}
fn default_format() -> String {
    "jpeg".to_string()
}
fn default_quality() -> u8 {
    80
}
pub const UIA_COMPACT_SCHEMA: &str =
    "ref role \"name\" vx,vy [img=ix,iy] [id=] [val=] [state=] [exp=] [*focused]";

fn escape_compact(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars + 3));
    let mut prev_ws = false;
    let mut count = 0usize;
    let trimmed = raw.trim();
    let total_chars = trimmed.chars().count();
    for ch in trimmed.chars() {
        let mapped = match ch {
            '\r' | '\n' | '\t' | ' ' => ' ',
            '"' => '\'',
            other => other,
        };
        if mapped == ' ' {
            if prev_ws {
                continue;
            }
            prev_ws = true;
        } else {
            prev_ws = false;
        }
        if count >= max_chars {
            if total_chars > max_chars {
                out.push_str("...");
            }
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out
}

/// Formats UIA elements into one concise line per control to keep agent observations compact.
pub fn format_uia_compact(elements: &[UiaElementInfo]) -> String {
    let mut lines = Vec::with_capacity(elements.len());
    for el in elements {
        let name = escape_compact(&el.name, 80);
        let mut line = format!(
            "{} {} \"{}\" {},{}",
            el.ref_id, el.role, name, el.center.x, el.center.y
        );
        if let Some(ic) = el.image_center {
            if ic != el.center {
                line.push_str(&format!(" img={},{}", ic.x, ic.y));
            }
        }
        if !el.automation_id.is_empty() && el.automation_id != el.name {
            let aid = escape_compact(&el.automation_id, 40).replace(' ', "_");
            if !aid.is_empty() {
                line.push_str(&format!(" id={aid}"));
            }
        }
        if let Some(ref v) = el.value {
            if !v.is_empty() {
                let val = escape_compact(v, 80);
                line.push_str(&format!(" val=\"{val}\""));
            }
        }
        if let Some(ref st) = el.toggle_state {
            line.push_str(&format!(" state={st}"));
        }
        if let Some(ref ex) = el.expand_state {
            line.push_str(&format!(" exp={ex}"));
        }
        if el.focused {
            line.push_str(" *focused");
        }
        if el.is_password {
            line.push_str(" *pw");
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn default_uia_limit() -> usize {
    300
}
fn default_uia_format() -> String {
    "compact".to_string()
}
fn default_session_id() -> String {
    "default".to_string()
}
fn default_script_timeout() -> u64 {
    15_000
}
fn default_max_actions() -> u32 {
    500
}
fn default_wait_timeout() -> u64 {
    5_000
}
fn default_quiet_ms() -> u64 {
    100
}
fn default_max_settle_ms() -> u64 {
    800
}
fn default_wait_window_ms() -> u64 {
    3_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObserveRequest {
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub title_match: Option<String>,
    #[serde(default, deserialize_with = "flex_opt_i32_4")]
    pub rect: Option<[i32; 4]>,
    #[serde(default)]
    pub display: Option<u32>,
    #[serde(default = "default_true", deserialize_with = "flex_bool")]
    pub vision: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub uia: bool,
    #[serde(default = "default_uia_limit")]
    pub uia_max_elements: usize,
    #[serde(default = "default_uia_format")]
    pub uia_format: String,
    #[serde(default, deserialize_with = "flex_bool")]
    pub ocr: bool,
    #[serde(default = "default_uia_format")]
    pub ocr_format: String,
    #[serde(default)]
    pub focus_title: Option<String>,
    #[serde(default = "default_true", deserialize_with = "flex_bool")]
    pub windows: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub cdp_tabs: bool,
    #[serde(default = "default_max_edge")]
    pub max_edge: u32,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default, deserialize_with = "flex_opt_i32_4")]
    pub zoom_rect: Option<[i32; 4]>,
    #[serde(default)]
    pub diff_from_frame_id: Option<String>,
    #[serde(default, deserialize_with = "flex_bool")]
    pub diff_only: bool,
}

impl Default for ObserveRequest {
    fn default() -> Self {
        Self {
            scope: default_scope(),
            hwnd: None,
            title_match: None,
            rect: None,
            display: None,
            vision: true,
            uia: false,
            uia_max_elements: default_uia_limit(),
            uia_format: default_uia_format(),
            ocr: false,
            ocr_format: default_uia_format(),
            focus_title: None,
            windows: true,
            cdp_tabs: false,
            max_edge: default_max_edge(),
            format: default_format(),
            quality: default_quality(),
            zoom_rect: None,
            diff_from_frame_id: None,
            diff_only: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostActionObserve {
    #[serde(default = "default_scope")]
    pub capture: String,
    #[serde(default = "default_quiet_ms")]
    pub wait_settle_ms: u64,
    #[serde(default = "default_max_settle_ms")]
    pub max_wait_ms: u64,
    #[serde(default, deserialize_with = "flex_bool")]
    pub uia: bool,
    #[serde(default)]
    pub uia_format: Option<String>,
    #[serde(default, deserialize_with = "flex_bool")]
    pub ocr: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub diff_only: bool,
    #[serde(default)]
    pub max_edge: Option<u32>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub quality: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActStep {
    pub op: String,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub to_x: Option<f64>,
    #[serde(default)]
    pub to_y: Option<f64>,
    #[serde(default)]
    pub ref_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub keys: Option<String>,
    #[serde(default)]
    pub button: Option<String>,
    #[serde(default)]
    pub delta_x: Option<i32>,
    #[serde(default)]
    pub delta_y: Option<i32>,
    #[serde(default, deserialize_with = "flex_bool")]
    pub clear: bool,
    #[serde(default, deserialize_with = "flex_bool")]
    pub press_enter: bool,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub title_match: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub quiet_ms: Option<u64>,
    #[serde(default)]
    pub frame_id: Option<String>,
    #[serde(default)]
    pub coord_space: Option<CoordSpace>,
    #[serde(default)]
    pub points: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActRequest {
    #[serde(deserialize_with = "flex_act_steps")]
    pub steps: Vec<ActStep>,
    #[serde(default)]
    pub frame_id: Option<String>,
    #[serde(default)]
    pub coord_space: CoordSpace,
    #[serde(default = "default_true", deserialize_with = "flex_bool")]
    pub abort_on_error: bool,
    #[serde(default)]
    pub after: Option<PostActionObserve>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunScriptRequest {
    pub code: String,
    #[serde(default = "default_session_id")]
    pub session_id: String,
    #[serde(default, deserialize_with = "flex_bool")]
    pub reset: bool,
    #[serde(default = "default_script_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_actions")]
    pub max_actions: u32,
    #[serde(default)]
    pub return_capture: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitRequest {
    pub kind: String,
    #[serde(default)]
    pub match_text: Option<String>,
    #[serde(default)]
    pub window_title: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default, deserialize_with = "flex_opt_i32_4")]
    pub rect: Option<[i32; 4]>,
    #[serde(default = "default_quiet_ms")]
    pub quiet_ms: u64,
    #[serde(default = "default_wait_timeout")]
    pub timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub any: Vec<WaitRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowRequest {
    pub action: String,
    #[serde(default)]
    pub hwnd: Option<u64>,
    #[serde(default)]
    pub title_match: Option<String>,
    #[serde(default, deserialize_with = "flex_opt_i32_4")]
    pub rect: Option<[i32; 4]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRequest {
    pub action: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub exe: Option<String>,
    #[serde(default, deserialize_with = "flex_vec_string")]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default = "default_wait_window_ms")]
    pub wait_window_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardRequest {
    pub action: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub image_base64: Option<String>,
}

fn default_goal_steps() -> u32 {
    8
}
fn default_goal_vision() -> String {
    "auto".to_string()
}
fn default_goal_timeout() -> u64 {
    30_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeRequest {
    pub action: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub app_hint: Option<String>,
    #[serde(default, deserialize_with = "flex_vec_string")]
    pub params_schema: Vec<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub params: Option<serde_json::Value>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_actions: Option<u32>,
    #[serde(default)]
    pub return_capture: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActGoalRequest {
    pub goal: String,
    #[serde(default)]
    pub target_window: Option<String>,
    #[serde(default = "default_goal_steps")]
    pub max_steps: u32,
    #[serde(default = "default_goal_vision")]
    pub use_vision: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_goal_timeout")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub return_capture: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", content = "params", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Observe(ObserveRequest),
    Act(ActRequest),
    RunScript(RunScriptRequest),
    Wait(WaitRequest),
    Window(WindowRequest),
    App(AppRequest),
    Clipboard(ClipboardRequest),
    Recipe(RecipeRequest),
    ActGoal(ActGoalRequest),
}

// ---------------------------------------------------------------------------
// Tool Responses
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub index: usize,
    pub op: String,
    pub ok: bool,
    pub elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionOutput {
    pub summary_json: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<ImagePayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Ok {
        elapsed_ms: f64,
        output: ToolExecutionOutput,
    },
    Err {
        elapsed_ms: f64,
        error: AgentError,
        #[serde(skip_serializing_if = "Option::is_none")]
        partial_output: Option<ToolExecutionOutput>,
    },
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn round_trip_ipc_frame() {
        let req = IpcRequest::Observe(ObserveRequest::default());
        let mut buf = Vec::new();
        write_frame_sync(&mut buf, &req).unwrap();
        let mut cur = Cursor::new(buf);
        let decoded: IpcRequest = read_frame_sync(&mut cur).unwrap();
        match decoded {
            IpcRequest::Observe(o) => {
                assert_eq!(o.scope, "active_window");
                assert!(o.vision);
                assert_eq!(o.max_edge, 1280);
            }
            _ => panic!("expected Observe"),
        }
    }

    #[test]
    fn coordinate_mapping_handles_downscaled_and_negative_monitors() {
        let meta = FrameMeta {
            frame_id: "f_1".to_string(),
            virtual_rect: RectI32::new(-1920, -200, 0, 1000),
            image_width: 1280,
            image_height: 800,
            dpi: 120,
            captured_at_ms: 1,
            backend: "wgc".to_string(),
        };
        let top_left = meta.map_to_virtual(0.0, 0.0, CoordSpace::Image);
        assert_eq!(top_left, PointI32 { x: -1920, y: -200 });

        let center = meta.map_to_virtual(640.0, 400.0, CoordSpace::Image);
        assert!((center.x - (-960)).abs() <= 2);
        assert!((center.y - 400).abs() <= 2);

        let norm_center = meta.map_to_virtual(500.0, 500.0, CoordSpace::Norm1000);
        assert!((norm_center.x - (-960)).abs() <= 2);
        assert!((norm_center.y - 400).abs() <= 2);

        let vdesk = RectI32::new(-1920, -200, 1920, 1200);
        let (nx, ny) = virtual_point_to_sendinput_norm(PointI32 { x: -1920, y: -200 }, vdesk);
        assert_eq!((nx, ny), (0, 0));
        let (mx, my) = virtual_point_to_sendinput_norm(PointI32 { x: 1919, y: 1199 }, vdesk);
        assert_eq!((mx, my), (65535, 65535));
    }

    #[test]
    fn defensive_stringified_deserializers_accept_claude_style_inputs() {
        let raw = r#"{
            "steps": "[{\"op\":\"click\",\"x\":100,\"y\":200,\"clear\":\"true\"}]",
            "abort_on_error": "false"
        }"#;
        let parsed: ActRequest = serde_json::from_str(raw).unwrap();
        assert!(!parsed.abort_on_error);
        assert_eq!(parsed.steps.len(), 1);
        assert_eq!(parsed.steps[0].op, "click");
        assert!(parsed.steps[0].clear);

        let win_raw = r#"{"action":"move_resize","hwnd":123,"rect":"[10, 20, 810, 620]"}"#;
        let win_req: WindowRequest = serde_json::from_str(win_raw).unwrap();
        assert_eq!(win_req.rect, Some([10, 20, 810, 620]));
    }

    #[test]
    fn compact_uia_element_omits_default_fields_and_round_trips() {
        let el = UiaElementInfo {
            ref_id: "e1".to_string(),
            role: "button".to_string(),
            control_type: String::new(),
            name: "OK".to_string(),
            automation_id: String::new(),
            rect: RectI32::new(10, 20, 110, 60),
            center: PointI32 { x: 60, y: 40 },
            image_center: None,
            focused: false,
            value: None,
            toggle_state: None,
            expand_state: None,
            is_password: false,
        };
        let encoded = serde_json::to_value(&el).unwrap();
        assert!(encoded.get("focused").is_none());
        assert!(encoded.get("control_type").is_none());
        assert!(encoded.get("toggle_state").is_none());
        assert!(encoded.get("automation_id").is_none());

        let decoded: UiaElementInfo = serde_json::from_value(encoded).unwrap();
        assert!(!decoded.focused);
        assert_eq!(decoded.control_type, "");
        assert_eq!(decoded.name, "OK");
    }

    #[test]
    fn format_uia_compact_is_concise_and_preserves_key_fields() {
        let single = UiaElementInfo {
            ref_id: "e14".to_string(),
            role: "button".to_string(),
            control_type: String::new(),
            name: "Pencil \"Fine\"".to_string(),
            automation_id: "PencilButton".to_string(),
            rect: RectI32::new(300, 100, 352, 122),
            center: PointI32 { x: 326, y: 111 },
            image_center: Some(PointI32 { x: 217, y: 74 }),
            focused: true,
            value: Some("1px".to_string()),
            toggle_state: Some("on".to_string()),
            expand_state: Some("collapsed".to_string()),
            is_password: false,
        };
        let line = format_uia_compact(&[single]);
        assert_eq!(
            line,
            "e14 button \"Pencil 'Fine'\" 326,111 img=217,74 id=PencilButton val=\"1px\" state=on exp=collapsed *focused"
        );

        let batch: Vec<UiaElementInfo> = (0..100)
            .map(|i| UiaElementInfo {
                ref_id: format!("e{i}"),
                role: "button".to_string(),
                control_type: String::new(),
                name: format!("Tool {i}"),
                automation_id: String::new(),
                rect: RectI32::new(i * 10, 100, i * 10 + 30, 130),
                center: PointI32 { x: i * 10 + 15, y: 115 },
                image_center: None,
                focused: false,
                value: None,
                toggle_state: None,
                expand_state: None,
                is_password: false,
            })
            .collect();
        let compact = format_uia_compact(&batch);
        assert!(
            compact.len() < 5500,
            "expected 100 compact lines under 5500 bytes, got {}",
            compact.len()
        );
    }

    #[test]
    fn round_trip_recipe_and_act_goal_requests() {
        let r_req = IpcRequest::Recipe(RecipeRequest {
            action: "run".to_string(),
            name: Some("window.ensure_ready".to_string()),
            description: None,
            app_hint: None,
            params_schema: Vec::new(),
            code: None,
            params: Some(serde_json::json!({ "title_match": "Paint" })),
            timeout_ms: Some(10_000),
            max_actions: Some(50),
            return_capture: None,
        });
        let mut buf = Vec::new();
        write_frame_sync(&mut buf, &r_req).unwrap();
        let decoded: IpcRequest = read_frame_sync(&mut Cursor::new(buf)).unwrap();
        assert!(matches!(decoded, IpcRequest::Recipe(r) if r.action == "run"));

        let g_req = IpcRequest::ActGoal(ActGoalRequest {
            goal: "Click Save".to_string(),
            target_window: None,
            max_steps: 5,
            use_vision: "auto".to_string(),
            model: None,
            timeout_ms: 20_000,
            return_capture: None,
        });
        let mut buf2 = Vec::new();
        write_frame_sync(&mut buf2, &g_req).unwrap();
        let decoded2: IpcRequest = read_frame_sync(&mut Cursor::new(buf2)).unwrap();
        assert!(matches!(decoded2, IpcRequest::ActGoal(g) if g.max_steps == 5));
    }
}
