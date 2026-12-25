use crate::executor::EngineContext;
use crate::repl::ReplManager;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use win_agent_proto::{
    AgentError, ErrorCode, RecipeRequest, RunScriptRequest, ToolExecutionOutput,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecipeEntry {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub app_hint: String,
    #[serde(default)]
    pub params_schema: Vec<String>,
    pub code: String,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Clone)]
pub struct RecipeStore {
    dir: Option<PathBuf>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn validate_recipe_name(name: &str) -> Result<String, AgentError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "Recipe name must be 1 to 64 characters long",
        ));
    }
    if trimmed.contains("..") || trimmed.starts_with('.') {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "Recipe name cannot contain '..' or start with '.'",
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "Recipe name may only contain letters, digits, '.', '_', or '-'",
        ));
    }
    Ok(trimmed.to_string())
}

fn builtin_recipes() -> Vec<RecipeEntry> {
    vec![
        RecipeEntry {
            name: "window.ensure_ready".to_string(),
            description: "Focus matching window or launch app_name, then optionally collect compact UIA and OCR in one call.".to_string(),
            app_hint: String::new(),
            params_schema: vec![
                "app_name?".to_string(),
                "title_match?".to_string(),
                "include_uia?".to_string(),
                "include_ocr?".to_string(),
                "wait_window_ms?".to_string(),
            ],
            code: r#"
const p = params || {};
const title = p.title_match || p.app_name || "";
let target = null;
if (title) {
  const tl = String(title).toLowerCase();
  const wins = win.list();
  target = wins.find(w => (w.title || "").toLowerCase().includes(tl) || (w.process_name || "").toLowerCase().includes(tl));
}
if (target) {
  win.focus(target.hwnd);
} else if (p.app_name) {
  app.launch(String(p.app_name), p.wait_window_ms || 5000);
}
const obs = screen.observe({
  scope: "active_window",
  vision: Boolean(p.include_vision),
  uia: Boolean(p.include_uia),
  ocr: Boolean(p.include_ocr),
  windows: false
});
return { window: obs.active_window, uia_compact: obs.uia_compact, ocr_compact: obs.ocr_compact };
"#.trim().to_string(),
            builtin: true,
            updated_at_ms: 0,
        },
        RecipeEntry {
            name: "vscode.new_file_and_save".to_string(),
            description: "Focus or launch VS Code, open a new untitled file, paste content cleanly, guard Save As via wait.any, and save to params.path.".to_string(),
            app_hint: "Visual Studio Code".to_string(),
            params_schema: vec!["path".to_string(), "content".to_string()],
            code: r#"
const p = params || {};
if (!p.path) throw new Error("params.path is required");
const content = String(p.content === undefined ? "" : p.content);
const wins = win.list();
const codeWin = wins.find(w => (w.process_name || "").toLowerCase() === "code.exe" || (w.title || "").includes("Visual Studio Code"));
if (codeWin) {
  win.focus(codeWin.hwnd);
} else {
  app.launch("Visual Studio Code", 7000);
}
const prev = (win.active() && win.active().title) || "";
input.hotkey("ctrl+n");
const opened = wait.titleChanged(prev, 2500);
const untitled = (opened && opened.title) || (win.active() && win.active().title) || "";
clipboard.setText(content);
input.hotkey("ctrl+v");
input.sleep(80);
input.hotkey("ctrl+s");
const race = wait.any([
  { kind: "window_opened", window_title: "Save As" },
  { kind: "title_changed", match_text: untitled }
], 2500);
if (race.matched_kind === "window_opened") {
  wait.caretReady(1500);
  input.type(String(p.path), { clear: true, press_enter: true });
  wait.titleChanged(untitled, 2500);
}
return { ok: true, title: win.active() && win.active().title, race: race.matched_kind };
"#.trim().to_string(),
            builtin: true,
            updated_at_ms: 0,
        },
        RecipeEntry {
            name: "paint.paste_image".to_string(),
            description: "Focus or launch Windows 11 Paint, paste image_path via clipboard, commit with Pencil (never Escape), sample canvas, and optionally add caption.".to_string(),
            app_hint: "Paint".to_string(),
            params_schema: vec!["image_path".to_string(), "caption?".to_string()],
            code: r#"
const p = params || {};
if (!p.image_path) throw new Error("params.image_path is required");
const wins = win.list();
const paintWin = wins.find(w => (w.process_name || "").toLowerCase() === "mspaint.exe" || (w.title || "").toLowerCase().includes("paint"));
if (paintWin) {
  win.focus(paintWin.hwnd);
} else {
  app.launch("Paint", 5000);
}
const active = win.active();
if (!active) throw new Error("Paint window not active");
clipboard.pasteImage(String(p.image_path));
const controls = uia.query({ title_match: "Paint" });
const pencil = controls.find(c => (c.name || "").toLowerCase() === "pencil");
if (pencil) {
  uia.invoke(pencil.ref_id);
} else {
  input.click(active.rect.left + 326, active.rect.top + 111);
}
const r = active.rect;
const sx0 = Math.round(r.left + (r.right - r.left) * 0.25);
const sy0 = Math.round(r.top + (r.bottom - r.top) * 0.30);
const sx1 = Math.round(r.left + (r.right - r.left) * 0.75);
const sy1 = Math.round(r.top + (r.bottom - r.top) * 0.75);
const stats = screen.sampleRect([sx0, sy0, sx1, sy1]);
let captionPlaced = false;
if (p.caption) {
  const textBtn = controls.find(c => (c.name || "").toLowerCase() === "text");
  if (textBtn) uia.invoke(textBtn.ref_id);
  const tx0 = Math.round(r.left + (r.right - r.left) * 0.56);
  const ty0 = Math.round(r.top + (r.bottom - r.top) * 0.77);
  const tx1 = Math.round(r.left + (r.right - r.left) * 0.79);
  const ty1 = Math.round(r.top + (r.bottom - r.top) * 0.84);
  input.drag(tx0, ty0, tx1, ty1, { duration_ms: 0 });
  wait.caretReady(2000);
  input.type(String(p.caption));
  if (pencil) uia.invoke(pencil.ref_id);
  captionPlaced = true;
}
return { ok: true, colors: stats.unique_quantized_colors, non_white_ratio: stats.non_white_ratio, captionPlaced };
"#.trim().to_string(),
            builtin: true,
            updated_at_ms: 0,
        },
    ]
}

impl RecipeStore {
    pub fn new() -> Self {
        let dir = if let Ok(explicit) = std::env::var("WIN_AGENT_RECIPES_DIR") {
            if !explicit.trim().is_empty() {
                Some(PathBuf::from(explicit))
            } else {
                None
            }
        } else {
            std::env::var("APPDATA")
                .ok()
                .map(|a| PathBuf::from(a).join("WinAgent").join("recipes"))
        };
        Self { dir }
    }

    #[cfg(test)]
    pub fn with_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn path_for(&self, name: &str) -> Result<PathBuf, AgentError> {
        let safe = validate_recipe_name(name)?;
        let dir = self.dir.as_ref().ok_or_else(|| {
            AgentError::new(ErrorCode::InternalError, "Recipe directory unavailable")
        })?;
        Ok(dir.join(format!("{safe}.json")))
    }

    pub fn list(&self) -> Vec<RecipeEntry> {
        let mut map: BTreeMap<String, RecipeEntry> = BTreeMap::new();
        for b in builtin_recipes() {
            map.insert(b.name.clone(), b);
        }
        if let Some(ref dir) = self.dir {
            if let Ok(entries) = fs::read_dir(dir) {
                for ent in entries.flatten() {
                    let path = ent.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    if let Ok(raw) = fs::read_to_string(&path) {
                        if let Ok(mut rec) = serde_json::from_str::<RecipeEntry>(&raw) {
                            rec.builtin = false;
                            map.insert(rec.name.clone(), rec);
                        }
                    }
                }
            }
        }
        map.into_values().collect()
    }

    pub fn get(&self, name: &str) -> Result<RecipeEntry, AgentError> {
        let safe = validate_recipe_name(name)?;
        if let Ok(path) = self.path_for(&safe) {
            if path.is_file() {
                let raw = fs::read_to_string(&path).map_err(|e| {
                    AgentError::new(ErrorCode::InternalError, format!("Read recipe failed: {e}"))
                })?;
                let mut rec: RecipeEntry = serde_json::from_str(&raw).map_err(|e| {
                    AgentError::new(ErrorCode::InternalError, format!("Parse recipe failed: {e}"))
                })?;
                rec.builtin = false;
                return Ok(rec);
            }
        }
        builtin_recipes()
            .into_iter()
            .find(|r| r.name == safe)
            .ok_or_else(|| {
                AgentError::new(ErrorCode::TargetNotFound, format!("Recipe '{safe}' not found"))
            })
    }

    pub fn save(
        &self,
        name: &str,
        description: &str,
        app_hint: &str,
        code: &str,
    ) -> Result<RecipeEntry, AgentError> {
        let safe = validate_recipe_name(name)?;
        if code.trim().is_empty() {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                "Recipe code cannot be empty",
            ));
        }
        let path = self.path_for(&safe)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                AgentError::new(ErrorCode::InternalError, format!("Create recipe dir failed: {e}"))
            })?;
        }
        let entry = RecipeEntry {
            name: safe,
            description: description.trim().to_string(),
            app_hint: app_hint.trim().to_string(),
            params_schema: Vec::new(),
            code: code.to_string(),
            builtin: false,
            updated_at_ms: now_ms(),
        };
        let serialized = serde_json::to_string_pretty(&entry).map_err(|e| {
            AgentError::new(ErrorCode::InternalError, format!("Serialize recipe failed: {e}"))
        })?;
        fs::write(&path, serialized).map_err(|e| {
            AgentError::new(ErrorCode::InternalError, format!("Write recipe failed: {e}"))
        })?;
        Ok(entry)
    }

    pub fn delete(&self, name: &str) -> Result<bool, AgentError> {
        let path = self.path_for(name)?;
        if path.is_file() {
            fs::remove_file(&path).map_err(|e| {
                AgentError::new(ErrorCode::InternalError, format!("Delete recipe failed: {e}"))
            })?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

pub fn handle_recipe_request(
    engine: &Arc<EngineContext>,
    repl: &ReplManager,
    req: RecipeRequest,
) -> Result<ToolExecutionOutput, AgentError> {
    match req.action.trim().to_ascii_lowercase().as_str() {
        "list" => {
            let items: Vec<serde_json::Value> = engine
                .recipes
                .list()
                .into_iter()
                .map(|r| {
                    json!({
                        "name": r.name,
                        "description": r.description,
                        "app_hint": r.app_hint,
                        "params_schema": r.params_schema,
                        "builtin": r.builtin,
                        "updated_at_ms": r.updated_at_ms
                    })
                })
                .collect();
            Ok(ToolExecutionOutput {
                summary_json: json!({ "ok": true, "count": items.len(), "recipes": items }),
                image: None,
            })
        }
        "get" => {
            let name = req.name.as_deref().ok_or_else(|| {
                AgentError::new(ErrorCode::InvalidArgument, "name is required for action='get'")
            })?;
            let rec = engine.recipes.get(name)?;
            Ok(ToolExecutionOutput {
                summary_json: json!({ "ok": true, "recipe": rec }),
                image: None,
            })
        }
        "save" => {
            let name = req.name.as_deref().ok_or_else(|| {
                AgentError::new(ErrorCode::InvalidArgument, "name is required for action='save'")
            })?;
            let code = req.code.as_deref().ok_or_else(|| {
                AgentError::new(ErrorCode::InvalidArgument, "code is required for action='save'")
            })?;
            let desc = req.description.as_deref().unwrap_or("");
            let hint = req.app_hint.as_deref().unwrap_or("");
            let saved = engine.recipes.save(name, desc, hint, code)?;
            Ok(ToolExecutionOutput {
                summary_json: json!({ "ok": true, "saved": saved.name, "updated_at_ms": saved.updated_at_ms }),
                image: None,
            })
        }
        "delete" => {
            let name = req.name.as_deref().ok_or_else(|| {
                AgentError::new(ErrorCode::InvalidArgument, "name is required for action='delete'")
            })?;
            let deleted = engine.recipes.delete(name)?;
            Ok(ToolExecutionOutput {
                summary_json: json!({ "ok": true, "deleted": deleted, "name": name }),
                image: None,
            })
        }
        "run" => {
            let name = req.name.as_deref().ok_or_else(|| {
                AgentError::new(ErrorCode::InvalidArgument, "name is required for action='run'")
            })?;
            let rec = engine.recipes.get(name)?;
            let params_json = serde_json::to_string(&req.params.unwrap_or_else(|| json!({})))
                .unwrap_or_else(|_| "{}".to_string());
            let wrapped = format!("const params = {params_json};\n{}", rec.code);
            let mut out = repl.execute(RunScriptRequest {
                code: wrapped,
                session_id: format!("recipe-{}", rec.name),
                reset: true,
                timeout_ms: req.timeout_ms.unwrap_or(15_000),
                max_actions: req.max_actions.unwrap_or(500),
                return_capture: req.return_capture,
            })?;
            if let Some(obj) = out.summary_json.as_object_mut() {
                obj.insert("recipe".to_string(), json!(rec.name));
                obj.insert("builtin".to_string(), json!(rec.builtin));
            }
            Ok(out)
        }
        other => Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unsupported recipe action: {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_store_lists_builtins_validates_names_and_supports_override_delete() {
        let tmp = std::env::temp_dir().join(format!("winagent-recipe-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let store = RecipeStore::with_dir(tmp.clone());

        let initial = store.list();
        assert!(initial.iter().any(|r| r.name == "window.ensure_ready" && r.builtin));
        assert!(initial.iter().any(|r| r.name == "vscode.new_file_and_save" && r.builtin));
        assert!(initial.iter().any(|r| r.name == "paint.paste_image" && r.builtin));

        assert!(validate_recipe_name("../escape").is_err());
        assert!(validate_recipe_name("bad/name").is_err());
        assert!(validate_recipe_name("").is_err());

        store
            .save("custom.math", "Add values", "", "return { sum: params.a + params.b };")
            .unwrap();
        let loaded = store.get("custom.math").unwrap();
        assert!(!loaded.builtin);
        assert!(loaded.code.contains("params.a"));

        // Override builtin and then delete to fall back to builtin cleanly.
        store
            .save("window.ensure_ready", "Override", "", "return { custom: true };")
            .unwrap();
        assert!(!store.get("window.ensure_ready").unwrap().builtin);
        assert!(store.delete("window.ensure_ready").unwrap());
        assert!(store.get("window.ensure_ready").unwrap().builtin);

        let _ = fs::remove_dir_all(&tmp);
    }
}
