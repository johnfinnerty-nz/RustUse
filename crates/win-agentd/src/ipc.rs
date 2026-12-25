use crate::safety::{SafetyGuard, pid_user_sid};
use std::fs::File;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::sync::Arc;
use std::time::Instant;
use win_agent_proto::{
    AgentError, IpcRequest, IpcResponse, MAX_IPC_FRAME_BYTES, ToolExecutionOutput,
    read_frame_sync, write_frame_sync,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows::core::PCWSTR;

pub fn build_pipe_sddl(user_sid: &str) -> String {
    // DACL: Full pipe read/write to current user SID, SYSTEM, and Administrators only.
    // SACL: Medium Mandatory Label (No-Write-Up for < Medium), allowing non-elevated
    // Medium-integrity MCP clients of the same user to connect to a uiAccess=true daemon
    // while blocking Low-integrity/AppContainer callers and all other users.
    if user_sid.starts_with("S-1-") {
        format!("D:(A;;GA;;;{user_sid})(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;ME)")
    } else {
        "D:(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;ME)".to_string()
    }
}

pub fn pipe_name_for_sid(user_sid: &str) -> String {
    if let Ok(override_pipe) = std::env::var("WIN_AGENT_PIPE") {
        if !override_pipe.trim().is_empty() {
            return override_pipe;
        }
    }
    format!(r"\\.\pipe\win-agentd-{user_sid}")
}

fn create_secured_pipe_instance(pipe_name: &str, sddl: &str) -> Result<HANDLE, String> {
    let name_w: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| format!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {e}"))?;

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };

        let handle = CreateNamedPipeW(
            PCWSTR(name_w.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sa),
        );

        let _ = LocalFree(HLOCAL(sd.0));

        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return Err(format!("CreateNamedPipeW failed: {:?}", GetLastError()));
        }
        Ok(handle)
    }
}

fn verify_pipe_client_sid(pipe_handle: HANDLE, expected_sid: &str) -> Result<u32, String> {
    unsafe {
        let mut client_pid: u32 = 0;
        GetNamedPipeClientProcessId(pipe_handle, &mut client_pid)
            .map_err(|e| format!("GetNamedPipeClientProcessId failed: {e}"))?;
        if expected_sid.starts_with("S-1-") {
            if let Some(actual_sid) = pid_user_sid(client_pid) {
                if actual_sid != expected_sid {
                    return Err(format!(
                        "Rejected Named Pipe client PID {client_pid}: SID mismatch"
                    ));
                }
            }
        }
        Ok(client_pid)
    }
}

pub type RequestDispatcher = Arc<dyn Fn(IpcRequest) -> Result<ToolExecutionOutput, AgentError> + Send + Sync>;

pub fn run_blocking_pipe_server(guard: SafetyGuard, dispatcher: RequestDispatcher) -> Result<(), String> {
    let pipe_name = pipe_name_for_sid(&guard.daemon_user_sid);
    let sddl = build_pipe_sddl(&guard.daemon_user_sid);
    tracing::info!(
        "WinAgent Named Pipe server listening on {} (uiAccess={}, elevated={})",
        pipe_name,
        guard.has_ui_access,
        guard.is_daemon_elevated
    );

    loop {
        let pipe_handle = create_secured_pipe_instance(&pipe_name, &sddl)?;
        let connected = unsafe {
            match ConnectNamedPipe(pipe_handle, None) {
                Ok(()) => true,
                Err(_) => GetLastError() == ERROR_PIPE_CONNECTED,
            }
        };
        if !connected {
            unsafe {
                let _ = CloseHandle(pipe_handle);
            }
            continue;
        }

        let expected_sid = guard.daemon_user_sid.clone();
        let disp = Arc::clone(&dispatcher);
        let raw_usize = pipe_handle.0 as usize;

        std::thread::spawn(move || {
            let h = HANDLE(raw_usize as *mut _);
            if let Err(reason) = verify_pipe_client_sid(h, &expected_sid) {
                tracing::warn!("{reason}");
                unsafe {
                    let _ = DisconnectNamedPipe(h);
                    let _ = CloseHandle(h);
                }
                return;
            }
            // Wrap raw HANDLE in File so Read/Write work cleanly; CloseHandle runs on Drop.
            let mut pipe_file = unsafe { File::from_raw_handle(h.0 as RawHandle) };
            loop {
                let req = match read_frame_sync::<_, IpcRequest>(&mut pipe_file) {
                    Ok(r) => r,
                    Err(_) => break,
                };
                let t0 = Instant::now();
                let resp = match disp(req) {
                    Ok(output) => IpcResponse::Ok {
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        output,
                    },
                    Err(error) => IpcResponse::Err {
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        error,
                        partial_output: None,
                    },
                };
                if write_frame_sync(&mut pipe_file, &resp).is_err() {
                    break;
                }
            }
            let _ = MAX_IPC_FRAME_BYTES;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_descriptor_compiles_with_windows_security_api() {
        let guard = SafetyGuard::new(Arc::new(crate::config::DaemonConfig::default()));
        let sddl = build_pipe_sddl(&guard.daemon_user_sid);
        let test_pipe = format!(r"\\.\pipe\win-agentd-test-{}", std::process::id());
        let handle = create_secured_pipe_instance(&test_pipe, &sddl).expect("valid SDDL pipe");
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}
