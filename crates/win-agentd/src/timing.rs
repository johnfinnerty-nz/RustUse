use crate::safety::SafetyGuard;
use std::cell::RefCell;
use std::thread;
use std::time::{Duration, Instant};
use win_agent_proto::AgentError;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PCWSTR;

struct HighResTimer(HANDLE);

impl HighResTimer {
    fn new() -> Option<Self> {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()?
        };
        if handle.is_invalid() {
            return None;
        }
        Some(Self(handle))
    }

    fn sleep_ms(&self, ms: u64) -> bool {
        let due_100ns: i64 = -((ms as i64).saturating_mul(10_000));
        unsafe {
            if SetWaitableTimer(self.0, &due_100ns, 0, None, None, false).is_err() {
                return false;
            }
            let _ = WaitForSingleObject(self.0, INFINITE);
        }
        true
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

thread_local! {
    static THREAD_TIMER: RefCell<Option<HighResTimer>> = RefCell::new(HighResTimer::new());
}

/// Sleeps with ~1 ms resolution via a thread-local high-resolution waitable timer,
/// falling back to `std::thread::sleep` when unsupported.
pub fn sleep_precise_ms(ms: u64) {
    if ms == 0 {
        return;
    }
    let used_timer = THREAD_TIMER.with(|cell| {
        if let Ok(borrow) = cell.try_borrow() {
            if let Some(ref timer) = *borrow {
                return timer.sleep_ms(ms);
            }
        }
        false
    });
    if !used_timer {
        thread::sleep(Duration::from_millis(ms));
    }
}

/// Sleeps in chunks of at most 25 ms so the emergency abort hotkey stops waits promptly.
pub fn sleep_precise_abortable(
    ms: u64,
    abort_gen: u64,
    guard: &SafetyGuard,
) -> Result<(), AgentError> {
    if ms == 0 {
        guard.check_not_aborted(abort_gen)?;
        return Ok(());
    }
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        guard.check_not_aborted(abort_gen)?;
        let now = Instant::now();
        if now >= end {
            return Ok(());
        }
        let rem = end.duration_since(now);
        let rem_ms = ((rem.as_nanos() + 999_999) / 1_000_000) as u64;
        sleep_precise_ms(rem_ms.clamp(1, 25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_res_sleep_beats_15ms_timer_quantum() {
        sleep_precise_ms(1);
        let mut samples = Vec::with_capacity(5);
        for _ in 0..5 {
            let t0 = Instant::now();
            sleep_precise_ms(3);
            samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median_ms = samples[2];
        assert!(
            median_ms >= 2.0 && median_ms < 12.0,
            "expected high-res 3 ms sleep median in [2, 12) ms, got {median_ms:.2} ms ({samples:?})"
        );
    }
}
