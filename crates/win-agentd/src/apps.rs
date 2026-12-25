use crate::events::EventBus;
use crate::safety::SafetyGuard;
use crate::win_ops;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use win_agent_proto::{AgentError, AppRequest, ErrorCode};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, BHID_EnumItems, FOLDERID_AppsFolder,
    IApplicationActivationManager, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHGetKnownFolderItem,
    SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstalledApp {
    pub name: String,
    pub app_id: String,
}

const APPS_MEMORY_TTL: Duration = Duration::from_secs(900);
const APPS_DISK_TTL: Duration = Duration::from_secs(24 * 60 * 60);

fn apps_cache_path() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(PathBuf::from(base).join("WinAgent").join("apps_cache.json"))
}

fn load_apps_disk_cache() -> Option<Vec<InstalledApp>> {
    let path = apps_cache_path()?;
    let meta = fs::metadata(&path).ok()?;
    let modified = meta.modified().ok()?;
    if modified.elapsed().ok()? > APPS_DISK_TTL {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let apps: Vec<InstalledApp> = serde_json::from_str(&raw).ok()?;
    if apps.is_empty() { None } else { Some(apps) }
}

fn save_apps_disk_cache(apps: &[InstalledApp]) {
    let Some(path) = apps_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json_str) = serde_json::to_string(apps) {
        let _ = fs::write(&path, json_str);
    }
}

pub struct AppCatalog {
    cache: Arc<RwLock<(Option<Instant>, Vec<InstalledApp>)>>,
}

impl AppCatalog {
    pub fn new() -> Self {
        let initial = match load_apps_disk_cache() {
            Some(apps) => (Some(Instant::now()), apps),
            None => (None, Vec::new()),
        };
        Self {
            cache: Arc::new(RwLock::new(initial)),
        }
    }

    pub fn warmup(&self) {
        let cache = Arc::clone(&self.cache);
        let _ = std::thread::Builder::new()
            .name("win-agent-apps-warmup".to_string())
            .spawn(move || {
                if let Ok(fresh) = enumerate_apps_folder() {
                    save_apps_disk_cache(&fresh);
                    if let Ok(mut guard) = cache.write() {
                        *guard = (Some(Instant::now()), fresh);
                    }
                }
            });
    }

    pub fn list(&self, force_refresh: bool) -> Result<Vec<InstalledApp>, AgentError> {
        if !force_refresh {
            if let Ok(guard) = self.cache.read() {
                if let Some(ts) = guard.0 {
                    if ts.elapsed() < APPS_MEMORY_TTL && !guard.1.is_empty() {
                        return Ok(guard.1.clone());
                    }
                }
            }
        }
        let fresh = enumerate_apps_folder()?;
        save_apps_disk_cache(&fresh);
        if let Ok(mut guard) = self.cache.write() {
            *guard = (Some(Instant::now()), fresh.clone());
        }
        Ok(fresh)
    }

    pub fn find_best(&self, query: &str) -> Result<InstalledApp, AgentError> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Err(AgentError::new(ErrorCode::InvalidArgument, "name cannot be empty"));
        }
        for force in [false, true] {
            let apps = self.list(force)?;
            if let Some(exact) = apps
                .iter()
                .find(|a| a.name.to_ascii_lowercase() == q || a.app_id.to_ascii_lowercase() == q)
            {
                return Ok(exact.clone());
            }
            if let Some(prefix) = apps.iter().find(|a| a.name.to_ascii_lowercase().starts_with(&q)) {
                return Ok(prefix.clone());
            }
            if let Some(sub) = apps.iter().find(|a| a.name.to_ascii_lowercase().contains(&q)) {
                return Ok(sub.clone());
            }
        }
        Err(AgentError::new(
            ErrorCode::TargetNotFound,
            format!("Application '{query}' not found in Windows AppsFolder"),
        ))
    }

    pub fn execute(
        &self,
        req: &AppRequest,
        events: &EventBus,
        guard: &SafetyGuard,
    ) -> Result<serde_json::Value, AgentError> {
        match req.action.as_str() {
            "list_installed" => {
                let mut apps = self.list(false)?;
                if let Some(filter) = req.name.as_deref() {
                    let f = filter.to_ascii_lowercase();
                    apps.retain(|a| {
                        a.name.to_ascii_lowercase().contains(&f)
                            || a.app_id.to_ascii_lowercase().contains(&f)
                    });
                }
                Ok(serde_json::json!({
                    "ok": true,
                    "count": apps.len(),
                    "apps": apps
                }))
            }
            "launch" => {
                let name = req.name.as_deref().ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, "name is required for action='launch'")
                })?;
                let matched = self.find_best(name)?;
                let seq_before = events.current_seq();
                let pid = activate_app_id(&matched.app_id)?;
                let waited_win = if req.wait_window_ms > 0 {
                    events.wait_for_window_open_since(
                        seq_before,
                        Some(&matched.name),
                        Duration::from_millis(req.wait_window_ms.min(15_000)),
                    )
                } else {
                    None
                };
                let target_win = waited_win
                    .as_ref()
                    .and_then(|ev| win_ops::resolve_target_window(Some(ev.hwnd), None, guard).ok())
                    .or_else(|| win_ops::resolve_target_window(None, Some(&matched.name), guard).ok());
                let focused = if let Some(ref win) = target_win {
                    if guard.validate_target_window(win).is_ok() {
                        if win.is_active {
                            true
                        } else {
                            win_ops::focus_window(win, guard).is_ok()
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                Ok(serde_json::json!({
                    "ok": true,
                    "launched": matched.name,
                    "app_id": matched.app_id,
                    "pid": pid,
                    "focused": focused,
                    "window_detected": waited_win
                }))
            }
            "launch_exe" => {
                let exe_str = req.exe.as_deref().ok_or_else(|| {
                    AgentError::new(ErrorCode::InvalidArgument, "exe is required for action='launch_exe'")
                })?;
                let path = PathBuf::from(exe_str);
                if !path.is_file() {
                    return Err(AgentError::new(
                        ErrorCode::InvalidArgument,
                        format!("Executable does not exist: {}", path.display()),
                    ));
                }
                let mut cmd = Command::new(&path);
                cmd.args(&req.args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW.0);
                if let Some(cwd) = req.cwd.as_deref() {
                    let cwd_path = PathBuf::from(cwd);
                    if !cwd_path.is_dir() {
                        return Err(AgentError::new(
                            ErrorCode::InvalidArgument,
                            format!("cwd does not exist: {}", cwd_path.display()),
                        ));
                    }
                    cmd.current_dir(cwd_path);
                }
                let seq_before = events.current_seq();
                let child = cmd.spawn().map_err(|e| {
                    AgentError::new(ErrorCode::InternalError, format!("Failed to spawn process: {e}"))
                })?;
                let pid = child.id();
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let waited_win = if req.wait_window_ms > 0 {
                    events.wait_for_window_open_since(
                        seq_before,
                        if stem.is_empty() { None } else { Some(&stem) },
                        Duration::from_millis(req.wait_window_ms.min(15_000)),
                    )
                } else {
                    None
                };
                let target_win = waited_win
                    .as_ref()
                    .and_then(|ev| win_ops::resolve_target_window(Some(ev.hwnd), None, guard).ok())
                    .or_else(|| {
                        if stem.is_empty() {
                            None
                        } else {
                            win_ops::resolve_target_window(None, Some(&stem), guard).ok()
                        }
                    });
                let focused = if let Some(ref win) = target_win {
                    if guard.validate_target_window(win).is_ok() {
                        if win.is_active {
                            true
                        } else {
                            win_ops::focus_window(win, guard).is_ok()
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                Ok(serde_json::json!({
                    "ok": true,
                    "pid": pid,
                    "exe": path.to_string_lossy(),
                    "focused": focused,
                    "window_detected": waited_win
                }))
            }
            other => Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Unsupported app action: {other}"),
            )),
        }
    }
}

fn enumerate_apps_folder() -> Result<Vec<InstalledApp>, AgentError> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let folder: IShellItem =
            SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, HANDLE::default())
                .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("SHGetKnownFolderItem failed: {e}")))?;
        let enum_items: IEnumShellItems = folder
            .BindToHandler(None, &BHID_EnumItems)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("BindToHandler(BHID_EnumItems) failed: {e}")))?;

        let mut apps = Vec::new();
        loop {
            let mut batch: [Option<IShellItem>; 1] = [None];
            let mut fetched = 0u32;
            if enum_items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = batch[0].take() else {
                continue;
            };
            let name = shell_item_string(&item, SIGDN_NORMALDISPLAY);
            let app_id = shell_item_string(&item, SIGDN_DESKTOPABSOLUTEPARSING);
            if !name.is_empty() && !app_id.is_empty() {
                apps.push(InstalledApp { name, app_id });
            }
        }
        apps.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        Ok(apps)
    }
}

unsafe fn shell_item_string(item: &IShellItem, sigdn: windows::Win32::UI::Shell::SIGDN) -> String {
    unsafe {
        match item.GetDisplayName(sigdn) {
            Ok(pwstr) if !pwstr.is_null() => {
                let s = pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pwstr.0.cast()));
                s
            }
            _ => String::new(),
        }
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn activate_app_id(app_id: &str) -> Result<u32, AgentError> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if !app_id.contains('\\') || app_id.contains('!') {
            if let Ok(mgr) = CoCreateInstance::<_, IApplicationActivationManager>(
                &ApplicationActivationManager,
                None,
                CLSCTX_LOCAL_SERVER,
            ) {
                let w = wide_null(app_id);
                if let Ok(pid) = mgr.ActivateApplication(PCWSTR(w.as_ptr()), PCWSTR::null(), AO_NONE) {
                    return Ok(pid);
                }
            }
        }

        let target = if PathBuf::from(app_id).exists() {
            app_id.to_string()
        } else {
            format!(r"shell:AppsFolder\{app_id}")
        };
        let file_w = wide_null(&target);
        let verb_w = wide_null("open");
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR(verb_w.as_ptr()),
            lpFile: PCWSTR(file_w.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut sei)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("ShellExecuteExW failed: {e}")))?;
        let pid = if !sei.hProcess.is_invalid() {
            let p = windows::Win32::System::Threading::GetProcessId(sei.hProcess);
            let _ = CloseHandle(sei.hProcess);
            p
        } else {
            0
        };
        Ok(pid)
    }
}
