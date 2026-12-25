use std::thread;
use std::time::Duration;
use win_agent_proto::{AgentError, ClipboardRequest, ErrorCode};
use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::core::PCWSTR;

const CF_UNICODETEXT_ID: u32 = 13;

fn open_clipboard_retry() -> Result<(), AgentError> {
    for _ in 0..12 {
        if unsafe { OpenClipboard(HWND::default()).is_ok() } {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(AgentError::new(
        ErrorCode::InternalError,
        "Clipboard is locked by another process",
    ))
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn get_text() -> Result<String, AgentError> {
    open_clipboard_retry()?;
    let res = unsafe {
        match GetClipboardData(CF_UNICODETEXT_ID) {
            Ok(handle) if !handle.is_invalid() => {
                let hglob = HGLOBAL(handle.0);
                let ptr = GlobalLock(hglob) as *const u16;
                if ptr.is_null() {
                    Ok(String::new())
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16_lossy(slice);
                    let _ = GlobalUnlock(hglob);
                    Ok(text)
                }
            }
            _ => Ok(String::new()),
        }
    };
    unsafe {
        let _ = CloseClipboard();
    }
    res
}

unsafe fn set_dword_clipboard_format(name: &str, val: u32) {
    unsafe {
        let w = wide_null(name);
        let fmt = RegisterClipboardFormatW(PCWSTR(w.as_ptr()));
        if fmt == 0 {
            return;
        }
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, 4) {
            let ptr = GlobalLock(hmem) as *mut u32;
            if !ptr.is_null() {
                *ptr = val;
                let _ = GlobalUnlock(hmem);
                let _ = SetClipboardData(fmt, HANDLE(hmem.0));
            }
        }
    }
}

pub fn set_text(text: &str, exclude_from_history: bool) -> Result<(), AgentError> {
    open_clipboard_retry()?;
    let result = unsafe {
        if let Err(e) = EmptyClipboard() {
            let _ = CloseClipboard();
            return Err(AgentError::new(
                ErrorCode::InternalError,
                format!("EmptyClipboard failed: {e}"),
            ));
        }
        let utf16 = wide_null(text);
        let byte_len = utf16.len() * 2;
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len)
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("GlobalAlloc failed: {e}")))?;
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            return Err(AgentError::new(ErrorCode::InternalError, "GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        let _ = GlobalUnlock(hmem);
        SetClipboardData(CF_UNICODETEXT_ID, HANDLE(hmem.0))
            .map_err(|e| AgentError::new(ErrorCode::InternalError, format!("SetClipboardData failed: {e}")))?;

        if exclude_from_history {
            set_dword_clipboard_format("ExcludeClipboardContentFromMonitorProcessing", 1);
            set_dword_clipboard_format("CanIncludeInClipboardHistory", 0);
            set_dword_clipboard_format("CanUploadToCloudClipboard", 0);
        }
        Ok(())
    };
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

pub fn clear_clipboard() -> Result<(), AgentError> {
    open_clipboard_retry()?;
    unsafe {
        let _ = EmptyClipboard();
        let _ = CloseClipboard();
    }
    Ok(())
}

pub fn execute_clipboard_action(req: &ClipboardRequest) -> Result<serde_json::Value, AgentError> {
    match req.action.as_str() {
        "get" => {
            let text = get_text()?;
            Ok(serde_json::json!({ "ok": true, "text": text }))
        }
        "set" => {
            let text = req.text.as_deref().unwrap_or("");
            set_text(text, true)?;
            Ok(serde_json::json!({ "ok": true, "chars": text.chars().count() }))
        }
        "clear" => {
            clear_clipboard()?;
            Ok(serde_json::json!({ "ok": true }))
        }
        other => Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unsupported clipboard action: {other}"),
        )),
    }
}
