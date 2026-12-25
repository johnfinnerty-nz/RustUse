use crate::safety::SafetyGuard;
use crate::win_ops::{get_window_title, query_process_name};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use win_agent_proto::{AgentError, ErrorCode};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_CANCEL, VK_PAUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_FOCUS, EVENT_OBJECT_NAMECHANGE,
    EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, GetMessageW, GetWindowThreadProcessId,
    IsWindowVisible, MSG, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_HOTKEY, WM_QUIT,
};

#[derive(Debug, Clone, serde::Serialize)]
pub struct DesktopEvent {
    pub seq: u64,
    pub kind: &'static str,
    pub hwnd: u64,
    pub pid: u32,
    pub process_name: String,
    pub title: String,
}

struct EventRing {
    next_seq: u64,
    recent: VecDeque<DesktopEvent>,
}

struct EventWorkerHandle {
    thread_id: u32,
    bus_weak: Weak<(Mutex<EventRing>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for EventWorkerHandle {
    fn drop(&mut self) {
        if let Ok(mut slot) = GLOBAL_BUS.lock() {
            if let Some((ref w, _)) = *slot {
                if Weak::ptr_eq(w, &self.bus_weak) {
                    *slot = None;
                }
            }
        }
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(h) = self.handle.take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

#[derive(Clone)]
pub struct EventBus {
    inner: Arc<(Mutex<EventRing>, Condvar)>,
    guard: SafetyGuard,
    _worker: Arc<EventWorkerHandle>,
}

static GLOBAL_BUS: Mutex<Option<(Weak<(Mutex<EventRing>, Condvar)>, SafetyGuard)>> =
    Mutex::new(None);

fn push_event_to(
    inner: &(Mutex<EventRing>, Condvar),
    guard: &SafetyGuard,
    kind: &'static str,
    hwnd: HWND,
) {
    if matches!(kind, "foreground" | "window_shown" | "title_changed") {
        guard.bump_window_epoch();
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let title = get_window_title(hwnd);
    let (process_name, _) = guard.lookup_or_insert_pid(pid, query_process_name);
    let (lock, cvar) = inner;
    if let Ok(mut ring) = lock.lock() {
        let seq = ring.next_seq;
        ring.next_seq += 1;
        if ring.recent.len() >= 256 {
            ring.recent.pop_front();
        }
        ring.recent.push_back(DesktopEvent {
            seq,
            kind,
            hwnd: hwnd.0 as usize as u64,
            pid,
            process_name,
            title,
        });
        cvar.notify_all();
    }
}

impl EventBus {
    pub fn start(guard: SafetyGuard) -> Self {
        let inner = Arc::new((
            Mutex::new(EventRing {
                next_seq: 1,
                recent: VecDeque::with_capacity(256),
            }),
            Condvar::new(),
        ));
        let weak = Arc::downgrade(&inner);
        if let Ok(mut slot) = GLOBAL_BUS.lock() {
            *slot = Some((weak.clone(), guard.clone()));
        }

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<u32>();
        let worker_guard = guard.clone();
        let handle = std::thread::Builder::new()
            .name("win-agent-events".to_string())
            .spawn(move || run_win32_event_loop(worker_guard, ready_tx))
            .expect("failed to spawn Win32 event thread");
        let thread_id = ready_rx.recv().unwrap_or(0);

        Self {
            inner,
            guard,
            _worker: Arc::new(EventWorkerHandle {
                thread_id,
                bus_weak: weak,
                handle: Some(handle),
            }),
        }
    }

    pub fn current_seq(&self) -> u64 {
        let (lock, _) = &*self.inner;
        lock.lock().map(|g| g.next_seq).unwrap_or(0)
    }

    pub fn find_recent_since<F>(&self, since_seq: u64, mut pred: F) -> Option<DesktopEvent>
    where
        F: FnMut(&DesktopEvent) -> bool,
    {
        let (lock, _) = &*self.inner;
        let guard = lock.lock().ok()?;
        for ev in guard.recent.iter() {
            if ev.seq >= since_seq && pred(ev) {
                return Some(ev.clone());
            }
        }
        None
    }

    pub fn wait_any_change(
        &self,
        since_seq: u64,
        timeout: Duration,
        abort_gen: u64,
    ) -> Result<u64, AgentError> {
        self.guard.check_not_aborted(abort_gen)?;
        let (lock, cvar) = &*self.inner;
        let guard = lock
            .lock()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "EventBus mutex poisoned"))?;
        if guard.next_seq > since_seq {
            return Ok(guard.next_seq);
        }
        let (next_guard, _) = cvar
            .wait_timeout(guard, timeout)
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "EventBus wait poisoned"))?;
        self.guard.check_not_aborted(abort_gen)?;
        Ok(next_guard.next_seq)
    }

    pub fn wait_for_predicate<F>(
        &self,
        since_seq: u64,
        timeout: Duration,
        abort_gen: u64,
        mut pred: F,
    ) -> Result<DesktopEvent, AgentError>
    where
        F: FnMut(&DesktopEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.inner;
        let mut guard = lock
            .lock()
            .map_err(|_| AgentError::new(ErrorCode::InternalError, "EventBus mutex poisoned"))?;
        let mut cursor = since_seq;

        loop {
            self.guard.check_not_aborted(abort_gen)?;
            for ev in guard.recent.iter() {
                if ev.seq >= cursor {
                    cursor = ev.seq + 1;
                    if pred(ev) {
                        return Ok(ev.clone());
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(AgentError::new(
                    ErrorCode::Timeout,
                    format!("Timed out after {} ms waiting for OS UI event", timeout.as_millis()),
                ));
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            let (next_guard, _) = cvar
                .wait_timeout(guard, slice)
                .map_err(|_| AgentError::new(ErrorCode::InternalError, "EventBus wait poisoned"))?;
            guard = next_guard;
        }
    }

    pub fn wait_for_window_open_since(
        &self,
        since_seq: u64,
        name_hint: Option<&str>,
        timeout: Duration,
    ) -> Option<DesktopEvent> {
        let abort_gen = self.guard.current_abort_gen();
        let hint_lc = name_hint.map(|s| s.to_ascii_lowercase());
        self.wait_for_predicate(since_seq, timeout, abort_gen, |ev| {
            if !matches!(ev.kind, "foreground" | "window_shown" | "title_changed") {
                return false;
            }
            if ev.title.trim().is_empty() {
                return false;
            }
            match &hint_lc {
                Some(h) => {
                    ev.title.to_ascii_lowercase().contains(h)
                        || ev.process_name.to_ascii_lowercase().contains(h)
                }
                None => true,
            }
        })
        .ok()
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    let (inner, guard) = {
        let Ok(slot) = GLOBAL_BUS.lock() else {
            return;
        };
        let Some((ref weak, ref g)) = *slot else {
            return;
        };
        let Some(strong) = weak.upgrade() else {
            return;
        };
        (strong, g.clone())
    };

    match event {
        EVENT_SYSTEM_FOREGROUND => {
            push_event_to(&inner, &guard, "foreground", hwnd);
        }
        EVENT_OBJECT_FOCUS => {
            push_event_to(&inner, &guard, "focus_changed", hwnd);
        }
        EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW => {
            if id_object == OBJID_WINDOW.0 && id_child == 0 && unsafe { IsWindowVisible(hwnd).as_bool() } {
                push_event_to(&inner, &guard, "window_shown", hwnd);
            }
        }
        EVENT_OBJECT_NAMECHANGE => {
            if id_object == OBJID_WINDOW.0 && id_child == 0 && unsafe { IsWindowVisible(hwnd).as_bool() } {
                push_event_to(&inner, &guard, "title_changed", hwnd);
            }
        }
        _ => {}
    }
}

fn run_win32_event_loop(guard: SafetyGuard, ready_tx: std::sync::mpsc::Sender<u32>) {
    unsafe {
        let mut msg = MSG::default();
        // Force creation of this thread's Win32 message queue before sharing its thread ID.
        let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);

        // Register both VK_PAUSE and VK_CANCEL (Ctrl+Pause sends VK_CANCEL on PC keyboards!)
        let hk1 = RegisterHotKey(
            HWND::default(),
            1,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_PAUSE.0 as u32,
        )
        .is_ok();
        let hk2 = RegisterHotKey(
            HWND::default(),
            2,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_CANCEL.0 as u32,
        )
        .is_ok();
        tracing::info!("Emergency abort hotkey registered (VK_PAUSE={hk1}, VK_CANCEL={hk2})");

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let h_fg = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            flags,
        );
        let h_obj = SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_NAMECHANGE,
            None,
            Some(win_event_proc),
            0,
            0,
            flags,
        );

        let _ = ready_tx.send(GetCurrentThreadId());

        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            if msg.message == WM_HOTKEY && (msg.wParam.0 == 1 || msg.wParam.0 == 2) {
                guard.trigger_emergency_abort();
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !h_fg.is_invalid() {
            let _ = UnhookWinEvent(h_fg);
        }
        if !h_obj.is_invalid() {
            let _ = UnhookWinEvent(h_obj);
        }
        if hk1 {
            let _ = UnregisterHotKey(HWND::default(), 1);
        }
        if hk2 {
            let _ = UnregisterHotKey(HWND::default(), 2);
        }
    }
}
