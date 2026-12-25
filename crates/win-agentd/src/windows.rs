use crate::safety::SafetyGuard;
use std::collections::HashMap;
use std::path::Path;
use win_agent_proto::{AgentError, ErrorCode, PointI32, RectI32, WindowInfo};
use windows::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GA_ROOT, GUI_CARETBLINKING,
    GUITHREADINFO, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_TOP, IsIconic, IsWindow, IsWindowVisible, IsZoomed, MoveWindow,
    PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE, WS_EX_TOOLWINDOW, WindowFromPoint,
};
use windows::core::PWSTR;

#[derive(Debug, Clone, serde::Serialize)]
pub struct DisplayMeta {
    pub index: u32,
    #[serde(skip_serializing)]
    pub hmonitor: isize,
    pub device_name: String,
    pub rect: RectI32,
    pub primary: bool,
    pub dpi: u32,
}

pub fn virtual_desktop_rect() -> RectI32 {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        RectI32::new(left, top, left + w, top + h)
    }
}

pub fn list_displays() -> Vec<DisplayMeta> {
    unsafe extern "system" fn monitor_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        unsafe {
            let out = &mut *(lparam.0 as *mut Vec<DisplayMeta>);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast()).as_bool() {
                let mut dpi_x = 96u32;
                let mut dpi_y = 96u32;
                let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
                let name_end = mi
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(mi.szDevice.len());
                let device_name = String::from_utf16_lossy(&mi.szDevice[..name_end]);
                let r = mi.monitorInfo.rcMonitor;
                let primary = (mi.monitorInfo.dwFlags & 1) != 0;
                let idx = out.len() as u32;
                out.push(DisplayMeta {
                    index: idx,
                    hmonitor: hmon.0 as isize,
                    device_name,
                    rect: RectI32::new(r.left, r.top, r.right, r.bottom),
                    primary,
                    dpi: dpi_x.max(96),
                });
            }
            BOOL(1)
        }
    }

    let mut list = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(monitor_cb),
            LPARAM((&mut list as *mut Vec<DisplayMeta>) as isize),
        );
    }
    list
}

pub fn window_dpi(hwnd: HWND) -> u32 {
    unsafe {
        let d = GetDpiForWindow(hwnd);
        if d > 0 { d } else { 96 }
    }
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
        {
            cloaked != 0
        } else {
            false
        }
    }
}

pub fn get_window_frame_rect(hwnd: HWND) -> RectI32 {
    unsafe {
        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            return RectI32::new(rect.left, rect.top, rect.right, rect.bottom);
        }
        let _ = GetWindowRect(hwnd, &mut rect);
        RectI32::new(rect.left, rect.top, rect.right, rect.bottom)
    }
}

pub fn get_window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..copied as usize])
        }
    }
}

pub fn get_window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let copied = GetClassNameW(hwnd, &mut buf);
        if copied <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..copied as usize])
        }
    }
}

pub fn query_process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut size = buf.len() as u32;
        let name = if QueryFullProcessImageNameW(
            proc_h,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok()
            && size > 0
        {
            let full = String::from_utf16_lossy(&buf[..size as usize]);
            Path::new(&full)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or(full)
        } else {
            String::new()
        };
        let _ = CloseHandle(proc_h);
        name
    }
}

pub fn inspect_single_window(hwnd: HWND, fg: HWND, guard: &SafetyGuard) -> Option<WindowInfo> {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let (process_name, is_elevated) = guard.lookup_or_insert_pid(pid, query_process_name);
        let title = get_window_title(hwnd);
        let class_name = get_window_class(hwnd);
        let rect = get_window_frame_rect(hwnd);
        let state = if IsIconic(hwnd).as_bool() {
            "minimized"
        } else if IsZoomed(hwnd).as_bool() {
            "maximized"
        } else {
            "normal"
        }
        .to_string();
        let is_denied = guard.is_window_denied(&process_name, &title);
        Some(WindowInfo {
            hwnd: hwnd.0 as usize as u64,
            pid,
            process_name,
            class_name,
            title,
            rect,
            state,
            is_active: hwnd == fg,
            is_elevated,
            is_denied,
        })
    }
}

pub fn list_top_level_windows(guard: &SafetyGuard) -> Vec<WindowInfo> {
    struct EnumCtx {
        raw_hwnds: Vec<HWND>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            if IsWindowVisible(hwnd).as_bool() && !is_window_cloaked(hwnd) {
                ctx.raw_hwnds.push(hwnd);
            }
            BOOL(1)
        }
    }

    let mut ctx = EnumCtx {
        raw_hwnds: Vec::with_capacity(64),
    };
    let fg = unsafe { GetForegroundWindow() };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM((&mut ctx as *mut EnumCtx) as isize));
    }

    let mut proc_cache: HashMap<u32, (String, bool)> = HashMap::new();
    let mut out = Vec::new();

    for hwnd in ctx.raw_hwnds {
        let is_fg = hwnd == fg;
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        if !is_fg && (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            continue;
        }
        let class_name = get_window_class(hwnd);
        if class_name == "Progman" || class_name == "Shell_TrayWnd" || class_name == "Shell_SecondaryTrayWnd" {
            continue;
        }
        let title = get_window_title(hwnd);
        if title.trim().is_empty() && !is_fg {
            continue;
        }
        let is_min = unsafe { IsIconic(hwnd).as_bool() };
        let rect = get_window_frame_rect(hwnd);
        if !is_min && rect.is_empty() {
            continue;
        }

        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == std::process::id() {
            continue;
        }
        let (process_name, is_elevated) = proc_cache
            .entry(pid)
            .or_insert_with(|| guard.lookup_or_insert_pid(pid, query_process_name))
            .clone();

        let state = if is_min {
            "minimized"
        } else if unsafe { IsZoomed(hwnd).as_bool() } {
            "maximized"
        } else {
            "normal"
        }
        .to_string();

        let is_denied = guard.is_window_denied(&process_name, &title);
        out.push(WindowInfo {
            hwnd: hwnd.0 as usize as u64,
            pid,
            process_name,
            class_name,
            title,
            rect,
            state,
            is_active: is_fg,
            is_elevated,
            is_denied,
        });
    }
    out
}

pub fn active_window_info(guard: &SafetyGuard) -> Option<WindowInfo> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return None;
    }
    let root = unsafe { GetAncestor(fg, GA_ROOT) };
    let target = if root.0.is_null() { fg } else { root };
    inspect_single_window(target, target, guard)
}

pub fn validate_root_hwnd_fast(hwnd: HWND, guard: &SafetyGuard) -> Result<(), AgentError> {
    if hwnd.0.is_null() {
        return Ok(());
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let target = if root.0.is_null() { hwnd } else { root };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(target, Some(&mut pid));
    }
    if pid == std::process::id() {
        return Ok(());
    }
    let target_u64 = target.0 as usize as u64;
    if let Some(cached) = guard.get_cached_hwnd_validation(target_u64) {
        return cached;
    }
    let fg = unsafe { GetForegroundWindow() };
    let res = if let Some(win) = inspect_single_window(target, fg, guard) {
        guard.validate_target_window(&win)
    } else {
        Ok(())
    };
    guard.store_hwnd_validation(target_u64, res.clone());
    res
}

pub fn validate_point_fast(p: PointI32, guard: &SafetyGuard) -> Result<(), AgentError> {
    let pt = windows::Win32::Foundation::POINT { x: p.x, y: p.y };
    let hwnd = unsafe { WindowFromPoint(pt) };
    validate_root_hwnd_fast(hwnd, guard)
}

pub fn validate_foreground_fast(guard: &SafetyGuard) -> Result<(), AgentError> {
    let fg = unsafe { GetForegroundWindow() };
    validate_root_hwnd_fast(fg, guard)
}

pub fn foreground_has_win32_caret() -> Option<serde_json::Value> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        if tid == 0 {
            return None;
        }
        let mut gti = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut gti).is_err() {
            return None;
        }
        let has_caret = !gti.hwndCaret.0.is_null() || (gti.flags.0 & GUI_CARETBLINKING.0) != 0;
        if !has_caret {
            return None;
        }
        let r = gti.rcCaret;
        Some(serde_json::json!({
            "source": "win32_caret",
            "caret_hwnd": gti.hwndCaret.0 as usize as u64,
            "focus_hwnd": gti.hwndFocus.0 as usize as u64,
            "blinking": (gti.flags.0 & GUI_CARETBLINKING.0) != 0,
            "caret_rect": [r.left, r.top, r.right, r.bottom]
        }))
    }
}

pub fn resolve_target_window(
    hwnd: Option<u64>,
    title_match: Option<&str>,
    guard: &SafetyGuard,
) -> Result<WindowInfo, AgentError> {
    let fg = unsafe { GetForegroundWindow() };
    if let Some(raw) = hwnd {
        let h = HWND(raw as usize as *mut _);
        return inspect_single_window(h, fg, guard).ok_or_else(|| {
            AgentError::new(ErrorCode::TargetNotFound, format!("Window handle {raw:#x} not found"))
        });
    }
    if let Some(needle) = title_match {
        let needle_lc = needle.to_ascii_lowercase();
        let all = list_top_level_windows(guard);
        if let Some(exact) = all.iter().find(|w| w.title.to_ascii_lowercase() == needle_lc) {
            return Ok(exact.clone());
        }
        if let Some(sub) = all
            .into_iter()
            .find(|w| w.title.to_ascii_lowercase().contains(&needle_lc) || w.process_name.to_ascii_lowercase().contains(&needle_lc))
        {
            return Ok(sub);
        }
        return Err(AgentError::new(
            ErrorCode::TargetNotFound,
            format!("No visible window matched '{needle}'"),
        ));
    }
    active_window_info(guard)
        .ok_or_else(|| AgentError::new(ErrorCode::TargetNotFound, "No active foreground window"))
}

pub fn focus_window(win: &WindowInfo, guard: &SafetyGuard) -> Result<(), AgentError> {
    guard.validate_target_window(win)?;
    let hwnd = HWND(win.hwnd as usize as *mut _);
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let target_tid = GetWindowThreadProcessId(hwnd, None);
        let _ = AllowSetForegroundWindow(u32::MAX);

        let mut attached_fg = false;
        let mut attached_target = false;
        if fg_tid != 0 && fg_tid != cur_tid {
            attached_fg = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        }
        if target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid {
            attached_target = AttachThreadInput(cur_tid, target_tid, true).as_bool();
        }

        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );

        if attached_target {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
    guard.bump_mutation_seq();
    Ok(())
}

pub fn execute_window_action(
    req: &win_agent_proto::WindowRequest,
    guard: &SafetyGuard,
) -> Result<serde_json::Value, AgentError> {
    match req.action.as_str() {
        "list" => {
            let wins = list_top_level_windows(guard);
            Ok(serde_json::json!({
                "ok": true,
                "count": wins.len(),
                "windows": wins
            }))
        }
        "focus" => {
            let win = resolve_target_window(req.hwnd, req.title_match.as_deref(), guard)?;
            focus_window(&win, guard)?;
            Ok(serde_json::json!({ "ok": true, "focused": win }))
        }
        "move_resize" => {
            let win = resolve_target_window(req.hwnd, req.title_match.as_deref(), guard)?;
            guard.validate_target_window(&win)?;
            let Some(r) = req.rect else {
                return Err(AgentError::new(
                    ErrorCode::InvalidArgument,
                    "rect=[left, top, right, bottom] is required for move_resize",
                ));
            };
            let rect = RectI32::from_array(r);
            if rect.is_empty() {
                return Err(AgentError::new(
                    ErrorCode::InvalidArgument,
                    "rect width and height must be positive",
                ));
            }
            let hwnd = HWND(win.hwnd as usize as *mut _);
            unsafe {
                if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                MoveWindow(hwnd, rect.left, rect.top, rect.width(), rect.height(), true)
                    .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("MoveWindow failed: {e}")))?;
            }
            guard.bump_mutation_seq();
            Ok(serde_json::json!({ "ok": true, "hwnd": win.hwnd, "rect": r }))
        }
        "minimize" | "maximize" | "restore" => {
            let win = resolve_target_window(req.hwnd, req.title_match.as_deref(), guard)?;
            guard.validate_target_window(&win)?;
            let hwnd = HWND(win.hwnd as usize as *mut _);
            let cmd = match req.action.as_str() {
                "minimize" => SW_MINIMIZE,
                "maximize" => SW_MAXIMIZE,
                _ => SW_RESTORE,
            };
            unsafe {
                let _ = ShowWindow(hwnd, cmd);
            }
            guard.bump_mutation_seq();
            Ok(serde_json::json!({ "ok": true, "hwnd": win.hwnd, "action": req.action }))
        }
        "close" => {
            let win = resolve_target_window(req.hwnd, req.title_match.as_deref(), guard)?;
            guard.validate_target_window(&win)?;
            let hwnd = HWND(win.hwnd as usize as *mut _);
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, None, None)
                    .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("WM_CLOSE failed: {e}")))?;
            }
            guard.bump_mutation_seq();
            Ok(serde_json::json!({ "ok": true, "hwnd": win.hwnd, "closed": win.title }))
        }
        other => Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unsupported window action: {other}"),
        )),
    }
}
