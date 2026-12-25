use crate::config::DaemonConfig;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use win_agent_proto::{AgentError, ErrorCode, RectI32, WindowInfo};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUIAccess,
    TokenUser,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_LCONTROL,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::core::PWSTR;

const PID_CACHE_TTL: Duration = Duration::from_secs(30);
const HWND_CACHE_TTL: Duration = Duration::from_millis(750);

#[derive(Clone)]
pub struct SafetyGuard {
    pub config: Arc<DaemonConfig>,
    started_at: Instant,
    abort_generation: Arc<AtomicU64>,
    cancel_cooldown_until_ns: Arc<AtomicU64>,
    window_epoch: Arc<AtomicU64>,
    mutation_seq: Arc<AtomicU64>,
    last_mutation_ns: Arc<AtomicU64>,
    pid_cache: Arc<Mutex<HashMap<u32, (String, bool, Instant)>>>,
    hwnd_cache: Arc<Mutex<HashMap<u64, (u64, Instant, Result<(), AgentError>)>>>,
    pub has_ui_access: bool,
    pub is_daemon_elevated: bool,
    pub daemon_user_sid: String,
}

impl SafetyGuard {
    pub fn new(config: Arc<DaemonConfig>) -> Self {
        let (has_ui_access, is_daemon_elevated) = query_current_token_flags();
        let daemon_user_sid = process_user_sid(unsafe { GetCurrentProcess() }).unwrap_or_else(|| "unknown".to_string());
        Self {
            config,
            started_at: Instant::now(),
            abort_generation: Arc::new(AtomicU64::new(0)),
            cancel_cooldown_until_ns: Arc::new(AtomicU64::new(0)),
            window_epoch: Arc::new(AtomicU64::new(1)),
            mutation_seq: Arc::new(AtomicU64::new(0)),
            last_mutation_ns: Arc::new(AtomicU64::new(0)),
            pid_cache: Arc::new(Mutex::new(HashMap::with_capacity(64))),
            hwnd_cache: Arc::new(Mutex::new(HashMap::with_capacity(32))),
            has_ui_access,
            is_daemon_elevated,
            daemon_user_sid,
        }
    }

    pub fn bump_mutation_seq(&self) -> u64 {
        let elapsed_ns = self.started_at.elapsed().as_nanos() as u64;
        self.last_mutation_ns.store(elapsed_ns, Ordering::Release);
        self.mutation_seq.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn current_mutation_seq(&self) -> u64 {
        self.mutation_seq.load(Ordering::Acquire)
    }

    pub fn last_mutation_instant(&self) -> Option<Instant> {
        if self.current_mutation_seq() == 0 {
            return None;
        }
        let ns = self.last_mutation_ns.load(Ordering::Acquire);
        Some(self.started_at + Duration::from_nanos(ns))
    }

    pub fn current_window_epoch(&self) -> u64 {
        self.window_epoch.load(Ordering::Acquire)
    }

    pub fn bump_window_epoch(&self) {
        self.window_epoch.fetch_add(1, Ordering::Release);
    }

    pub fn lookup_or_insert_pid<F>(&self, pid: u32, resolve_name: F) -> (String, bool)
    where
        F: FnOnce(u32) -> String,
    {
        if pid == 0 {
            return (String::new(), false);
        }
        if let Ok(guard) = self.pid_cache.lock() {
            if let Some((name, elev, cached_at)) = guard.get(&pid) {
                if cached_at.elapsed() < PID_CACHE_TTL {
                    return (name.clone(), *elev);
                }
            }
        }
        let name = resolve_name(pid);
        let elev = is_pid_elevated(pid);
        if let Ok(mut guard) = self.pid_cache.lock() {
            if guard.len() >= 512 {
                guard.clear();
            }
            guard.insert(pid, (name.clone(), elev, Instant::now()));
        }
        (name, elev)
    }

    pub fn get_cached_hwnd_validation(&self, hwnd: u64) -> Option<Result<(), AgentError>> {
        let cur_epoch = self.current_window_epoch();
        let guard = self.hwnd_cache.lock().ok()?;
        let (epoch, cached_at, res) = guard.get(&hwnd)?;
        if *epoch == cur_epoch && cached_at.elapsed() < HWND_CACHE_TTL {
            Some(res.clone())
        } else {
            None
        }
    }

    pub fn store_hwnd_validation(&self, hwnd: u64, res: Result<(), AgentError>) {
        let cur_epoch = self.current_window_epoch();
        if let Ok(mut guard) = self.hwnd_cache.lock() {
            if guard.len() >= 128 {
                guard.clear();
            }
            guard.insert(hwnd, (cur_epoch, Instant::now(), res));
        }
    }

    pub fn current_abort_gen(&self) -> u64 {
        self.abort_generation.load(Ordering::SeqCst)
    }

    pub fn trigger_emergency_abort(&self) -> u64 {
        let next = self.abort_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let now_ns = self.started_at.elapsed().as_nanos() as u64;
        self.cancel_cooldown_until_ns
            .store(now_ns.saturating_add(4_000_000_000), Ordering::Release);
        release_all_modifiers_and_buttons();
        tracing::warn!("Emergency abort triggered (generation={next}); released all modifier keys and mouse buttons");
        next
    }

    pub fn check_not_in_cancel_cooldown(&self) -> Result<(), AgentError> {
        let until_ns = self.cancel_cooldown_until_ns.load(Ordering::Acquire);
        if until_ns == 0 {
            return Ok(());
        }
        let now_ns = self.started_at.elapsed().as_nanos() as u64;
        if now_ns < until_ns {
            Err(AgentError::new(
                ErrorCode::AbortedByUser,
                "Cancelled by user (Esc / emergency abort)",
            ))
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    pub fn clear_cancel_cooldown(&self) {
        self.cancel_cooldown_until_ns.store(0, Ordering::Release);
    }

    pub fn check_not_aborted(&self, start_gen: u64) -> Result<(), AgentError> {
        if self.current_abort_gen() != start_gen {
            Err(AgentError::new(
                ErrorCode::AbortedByUser,
                "Operation aborted by user emergency hotkey (Ctrl+Alt+Pause)",
            ))
        } else {
            Ok(())
        }
    }

    pub fn is_window_denied(&self, process_name: &str, title: &str) -> bool {
        let proc_lc = process_name.to_ascii_lowercase();
        if self
            .config
            .denied_processes
            .iter()
            .any(|p| !p.is_empty() && proc_lc == p.to_ascii_lowercase())
        {
            return true;
        }
        let title_lc = title.to_ascii_lowercase();
        if !title_lc.is_empty()
            && self
                .config
                .denied_title_substrings
                .iter()
                .any(|sub| !sub.is_empty() && title_lc.contains(&sub.to_ascii_lowercase()))
        {
            return true;
        }
        false
    }

    pub fn validate_target_window(&self, win: &WindowInfo) -> Result<(), AgentError> {
        if win.is_denied || self.is_window_denied(&win.process_name, &win.title) {
            return Err(AgentError::new(
                ErrorCode::DeniedSensitiveWindow,
                format!(
                    "Blocked interaction with sensitive window '{}' (process '{}') per denylist policy",
                    win.title, win.process_name
                ),
            ));
        }
        if win.is_elevated && !self.is_daemon_elevated && !self.has_ui_access {
            return Err(AgentError::new(
                ErrorCode::UipiBlocked,
                format!(
                    "Target window '{}' (PID {}) is elevated, and win-agentd is running without uiAccess or elevation. Run scripts/install-uiaccess.ps1 elevated once to enable signed uiAccess=true support.",
                    win.title, win.pid
                ),
            ));
        }
        Ok(())
    }
}

pub fn redact_rgba_regions(
    rgba: &mut [u8],
    img_width: u32,
    img_height: u32,
    capture_virtual_rect: RectI32,
    denied_virtual_rects: &[RectI32],
) -> usize {
    if capture_virtual_rect.is_empty() || img_width == 0 || img_height == 0 {
        return 0;
    }
    let scale_x = img_width as f64 / capture_virtual_rect.width() as f64;
    let scale_y = img_height as f64 / capture_virtual_rect.height() as f64;
    let mut redacted = 0usize;

    for r in denied_virtual_rects {
        let inter = capture_virtual_rect.intersect(*r);
        if inter.is_empty() {
            continue;
        }
        let x0 = (((inter.left - capture_virtual_rect.left) as f64) * scale_x).floor().max(0.0) as u32;
        let y0 = (((inter.top - capture_virtual_rect.top) as f64) * scale_y).floor().max(0.0) as u32;
        let x1 = (((inter.right - capture_virtual_rect.left) as f64) * scale_x).ceil().min(img_width as f64) as u32;
        let y1 = (((inter.bottom - capture_virtual_rect.top) as f64) * scale_y).ceil().min(img_height as f64) as u32;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        for y in y0..y1 {
            let row_start = ((y * img_width + x0) * 4) as usize;
            let row_end = ((y * img_width + x1) * 4) as usize;
            if row_end <= rgba.len() {
                for px in rgba[row_start..row_end].chunks_exact_mut(4) {
                    px[0] = 16;
                    px[1] = 16;
                    px[2] = 20;
                    px[3] = 255;
                }
            }
        }
        redacted += 1;
    }
    redacted
}

pub fn release_all_modifiers_and_buttons() {
    let keys: [VIRTUAL_KEY; 8] = [
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LMENU,
        VK_RMENU,
        VK_LWIN,
        VK_RWIN,
    ];
    let mut inputs: Vec<INPUT> = Vec::with_capacity(9);
    for vk in keys {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    inputs.push(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_LEFTUP | MOUSEEVENTF_RIGHTUP | MOUSEEVENTF_MIDDLEUP,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    });
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

pub fn query_current_token_flags() -> (bool, bool) {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return (false, false);
        }
        let mut ui_access: u32 = 0;
        let mut ret_len: u32 = 0;
        let _ = GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut ui_access as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut ret_len,
        );

        let mut elev = TOKEN_ELEVATION::default();
        let _ = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        let _ = CloseHandle(token);
        (ui_access != 0, elev.TokenIsElevated != 0)
    }
}

pub fn is_pid_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return true; // If we cannot even open query-limited info on a user window, treat cautiously
        };
        let mut token = HANDLE::default();
        let elevated = if OpenProcessToken(proc_h, TOKEN_QUERY, &mut token).is_ok() {
            let mut elev = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        } else {
            false
        };
        let _ = CloseHandle(proc_h);
        elevated
    }
}

pub fn process_user_sid(process_handle: HANDLE) -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process_handle, TOKEN_QUERY, &mut token).ok()?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        if GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .is_err()
        {
            let _ = CloseHandle(token);
            return None;
        }
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_ptr = PWSTR::null();
        let out = if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr).is_ok() && !sid_ptr.is_null() {
            let s = sid_ptr.to_string().ok();
            let _ = LocalFree(HLOCAL(sid_ptr.0 as *mut _));
            s
        } else {
            None
        };
        let _ = CloseHandle(token);
        out
    }
}

pub fn pid_user_sid(pid: u32) -> Option<String> {
    unsafe {
        let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let sid = process_user_sid(proc_h);
        let _ = CloseHandle(proc_h);
        sid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denylist_matches_default_password_managers_and_redacts_pixels() {
        let cfg = Arc::new(DaemonConfig::default());
        let guard = SafetyGuard::new(cfg);
        assert!(guard.is_window_denied("ProtonPass.exe", "Vault"));
        assert!(guard.is_window_denied("chrome.exe", "Proton Pass - Google Chrome"));
        assert!(!guard.is_window_denied("notepad.exe", "Untitled - Notepad"));

        let mut rgba = vec![255u8; 100 * 100 * 4];
        let count = redact_rgba_regions(
            &mut rgba,
            100,
            100,
            RectI32::new(0, 0, 1000, 1000),
            &[RectI32::new(200, 200, 400, 400)],
        );
        assert_eq!(count, 1);
        let inside_idx = ((25 * 100 + 25) * 4) as usize;
        assert_eq!(rgba[inside_idx], 16);
        let outside_idx = ((5 * 100 + 5) * 4) as usize;
        assert_eq!(rgba[outside_idx], 255);
    }

    #[test]
    fn hwnd_validation_cache_invalidates_on_window_epoch_bump() {
        let cfg = Arc::new(DaemonConfig::default());
        let guard = SafetyGuard::new(cfg);
        let hwnd = 0x12345u64;
        assert!(guard.get_cached_hwnd_validation(hwnd).is_none());

        guard.store_hwnd_validation(hwnd, Ok(()));
        assert!(matches!(guard.get_cached_hwnd_validation(hwnd), Some(Ok(()))));

        guard.bump_window_epoch();
        assert!(guard.get_cached_hwnd_validation(hwnd).is_none());

        guard.store_hwnd_validation(
            hwnd,
            Err(AgentError::new(ErrorCode::DeniedSensitiveWindow, "denied")),
        );
        assert!(matches!(
            guard.get_cached_hwnd_validation(hwnd),
            Some(Err(e)) if e.code == ErrorCode::DeniedSensitiveWindow
        ));
    }

    #[test]
    fn mutation_seq_increments_and_records_timestamp() {
        let cfg = Arc::new(DaemonConfig::default());
        let guard = SafetyGuard::new(cfg);
        assert_eq!(guard.current_mutation_seq(), 0);
        assert!(guard.last_mutation_instant().is_none());

        let s1 = guard.bump_mutation_seq();
        assert_eq!(s1, 1);
        assert_eq!(guard.current_mutation_seq(), 1);
        let t1 = guard.last_mutation_instant().unwrap();

        let s2 = guard.bump_mutation_seq();
        assert_eq!(s2, 2);
        assert_eq!(guard.current_mutation_seq(), 2);
        let t2 = guard.last_mutation_instant().unwrap();
        assert!(t2 >= t1);
    }

    #[test]
    fn emergency_abort_activates_cancel_cooldown() {
        let cfg = Arc::new(DaemonConfig::default());
        let guard = SafetyGuard::new(cfg);
        assert!(guard.check_not_in_cancel_cooldown().is_ok());

        let now_ns = guard.started_at.elapsed().as_nanos() as u64;
        guard
            .cancel_cooldown_until_ns
            .store(now_ns.saturating_add(4_000_000_000), Ordering::Release);
        let err = guard.check_not_in_cancel_cooldown().unwrap_err();
        assert_eq!(err.code, ErrorCode::AbortedByUser);

        guard.clear_cancel_cooldown();
        assert!(guard.check_not_in_cancel_cooldown().is_ok());
    }
}
