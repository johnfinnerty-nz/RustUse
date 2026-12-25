#![windows_subsystem = "windows"]

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_BUSY, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{PCWSTR, PWSTR};

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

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
        let res = if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr).is_ok()
            && !sid_ptr.is_null()
        {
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

fn pipe_is_ready(path: &str) -> bool {
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => true,
        Err(e) => e.raw_os_error().map(|c| c as u32) == Some(ERROR_PIPE_BUSY.0),
    }
}

fn locate_daemon() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("win-agentd.exe");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let pf = PathBuf::from(r"C:\Program Files\WinAgent\win-agentd.exe");
    if pf.is_file() {
        return Some(pf);
    }
    None
}

fn shell_execute_hidden(exe: &Path) -> bool {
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
            true
        } else {
            false
        }
    }
}

fn main() {
    let pipe = format!(r"\\.\pipe\win-agentd-{}", current_user_sid());
    if pipe_is_ready(&pipe) {
        return;
    }

    let Some(daemon) = locate_daemon() else {
        std::process::exit(2);
    };
    if !shell_execute_hidden(&daemon) {
        std::process::exit(3);
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if pipe_is_ready(&pipe) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    std::process::exit(4);
}
