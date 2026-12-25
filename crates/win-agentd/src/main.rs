#![cfg_attr(all(not(test), not(debug_assertions)), windows_subsystem = "windows")]

mod apps;
mod capture;
mod cdp;
mod clipboard;
mod config;
mod events;
mod executor;
mod input;
mod ipc;
mod repl;
mod safety;
mod uia;
#[path = "windows.rs"]
mod win_ops;

use crate::config::DaemonConfig;
use crate::executor::EngineContext;
use crate::repl::ReplManager;
use crate::safety::SafetyGuard;
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::io::Write;
use win_agent_proto::{AgentError, IpcRequest, PROTOCOL_VERSION, ToolExecutionOutput};
use ::windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

struct RotatingLogWriter {
    path: PathBuf,
    file: Mutex<Option<fs::File>>,
}

impl RotatingLogWriter {
    fn new() -> Self {
        let base = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join("WinAgent").join("logs");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("daemon.log");
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() > 10 * 1024 * 1024 {
                let _ = fs::rename(&path, dir.join("daemon.prev.log"));
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path).ok();
        Self {
            path,
            file: Mutex::new(file),
        }
    }
}

struct LogGuard(&'static RotatingLogWriter);

impl Write for LogGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut guard) = self.0.file.lock() {
            if let Some(ref mut f) = *guard {
                let _ = f.write_all(buf);
            }
        }
        let _ = &self.0.path;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut guard) = self.0.file.lock() {
            if let Some(ref mut f) = *guard {
                let _ = f.flush();
            }
        }
        Ok(())
    }
}

fn enable_per_monitor_dpi_v2() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn init_logging() {
    let writer: &'static RotatingLogWriter = Box::leak(Box::new(RotatingLogWriter::new()));
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(move || LogGuard(writer))
        .init();
}

fn main() {
    enable_per_monitor_dpi_v2();
    init_logging();

    let cfg = Arc::new(DaemonConfig::load());
    let guard = SafetyGuard::new(Arc::clone(&cfg));
    let engine = EngineContext::new(guard.clone());
    let repl = ReplManager::start(Arc::clone(&engine));

    let eng_for_disp = Arc::clone(&engine);
    let dispatcher = Arc::new(move |req: IpcRequest| -> Result<ToolExecutionOutput, AgentError> {
        match req {
            IpcRequest::Ping => Ok(ToolExecutionOutput {
                summary_json: json!({
                    "ok": true,
                    "protocol_version": PROTOCOL_VERSION,
                    "version": env!("CARGO_PKG_VERSION"),
                    "pid": std::process::id(),
                    "ui_access": eng_for_disp.guard.has_ui_access,
                    "elevated": eng_for_disp.guard.is_daemon_elevated,
                    "uptime_ms": eng_for_disp.started_at.elapsed().as_millis() as u64,
                }),
                image: None,
            }),
            IpcRequest::Observe(o) => eng_for_disp.handle_observe(o),
            IpcRequest::Act(a) => eng_for_disp.handle_act(a),
            IpcRequest::RunScript(s) => repl.execute(s),
            IpcRequest::Wait(w) => {
                let abort_gen = eng_for_disp.guard.current_abort_gen();
                let val = eng_for_disp.handle_wait(&w, abort_gen)?;
                Ok(ToolExecutionOutput {
                    summary_json: val,
                    image: None,
                })
            }
            IpcRequest::Window(w) => eng_for_disp.handle_window(&w),
            IpcRequest::App(a) => eng_for_disp.handle_app(&a),
            IpcRequest::Clipboard(c) => eng_for_disp.handle_clipboard(&c),
        }
    });

    if let Err(e) = ipc::run_blocking_pipe_server(guard, dispatcher) {
        tracing::error!("Fatal IPC server error: {e}");
        std::process::exit(1);
    }
}
