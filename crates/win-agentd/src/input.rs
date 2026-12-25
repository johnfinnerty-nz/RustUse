use crate::clipboard;
use crate::overlay::OverlayController;
use crate::safety::SafetyGuard;
use crate::timing;
use crate::win_ops::{validate_foreground_fast, validate_point_fast, virtual_desktop_rect};
use std::thread;
use win_agent_proto::{AgentError, ErrorCode, PointI32, RectI32, virtual_point_to_sendinput_norm};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MapVirtualKeyExW, SendInput, VIRTUAL_KEY, VK_APPS, VK_BACK, VK_CAPITAL,
    VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_INSERT, VK_LCONTROL,
    VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_NUMLOCK, VK_PAUSE, VK_PRIOR,
    VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SCROLL, VK_SHIFT,
    VK_SNAPSHOT, VK_SPACE, VK_TAB, VK_UP,
};

const WHEEL_DELTA_UNITS: i32 = 120;
const DIRECT_UNICODE_THRESHOLD: usize = 160;

fn send_inputs(inputs: &[INPUT]) -> Result<(), AgentError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        return Err(AgentError::new(
            ErrorCode::UipiBlocked,
            "SendInput injected 0 events (likely blocked by UIPI or Secure Desktop)",
        ));
    }
    Ok(())
}

fn validate_point_target(pt: PointI32, guard: &SafetyGuard) -> Result<(), AgentError> {
    validate_point_fast(pt, guard)
}

fn validate_foreground_target(guard: &SafetyGuard) -> Result<(), AgentError> {
    validate_foreground_fast(guard)
}

fn make_mouse_abs_on(
    pt: PointI32,
    vdesk: RectI32,
    extra_flags: MOUSE_EVENT_FLAGS,
    mouse_data: i32,
) -> INPUT {
    let (dx, dy) = virtual_point_to_sendinput_norm(pt, vdesk);
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data as u32,
                dwFlags: MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | extra_flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn button_flags(button: &str) -> Result<(MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS), AgentError> {
    match button.to_ascii_lowercase().as_str() {
        "left" | "" => Ok((MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)),
        "right" => Ok((MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)),
        "middle" => Ok((MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)),
        other => Err(AgentError::new(
            ErrorCode::InvalidArgument,
            format!("Unsupported mouse button: {other}"),
        )),
    }
}

pub fn move_cursor(
    pt: PointI32,
    guard: &SafetyGuard,
    overlay: Option<&OverlayController>,
) -> Result<(), AgentError> {
    validate_point_target(pt, guard)?;
    let vdesk = virtual_desktop_rect();
    send_inputs(&[make_mouse_abs_on(pt, vdesk, MOUSE_EVENT_FLAGS(0), 0)])?;
    if let Some(ov) = overlay {
        ov.notify_agent_cursor(pt, false, false, true, true);
    }
    Ok(())
}

pub fn click_at(
    pt: PointI32,
    button: &str,
    clicks: u32,
    guard: &SafetyGuard,
    overlay: Option<&OverlayController>,
) -> Result<(), AgentError> {
    validate_point_target(pt, guard)?;
    let vdesk = virtual_desktop_rect();
    if clicks == 0 {
        send_inputs(&[make_mouse_abs_on(pt, vdesk, MOUSE_EVENT_FLAGS(0), 0)])?;
        if let Some(ov) = overlay {
            ov.notify_agent_cursor(pt, false, false, true, true);
        }
        return Ok(());
    }
    let (down, up) = button_flags(button)?;
    for i in 0..clicks {
        let batch = [
            make_mouse_abs_on(pt, vdesk, down, 0),
            make_mouse_abs_on(pt, vdesk, up, 0),
        ];
        send_inputs(&batch)?;
        if i + 1 < clicks {
            timing::sleep_precise_ms(10);
        }
    }
    if let Some(ov) = overlay {
        ov.notify_agent_cursor(pt, true, false, true, false);
    }
    guard.bump_mutation_seq();
    Ok(())
}

pub fn drag_between(
    from: PointI32,
    to: PointI32,
    button: &str,
    duration_ms: u64,
    abort_gen: u64,
    guard: &SafetyGuard,
    overlay: Option<&OverlayController>,
) -> Result<(), AgentError> {
    validate_point_target(from, guard)?;
    validate_point_target(to, guard)?;
    let (down, up) = button_flags(button)?;
    let vdesk = virtual_desktop_rect();

    send_inputs(&[
        make_mouse_abs_on(from, vdesk, MOUSE_EVENT_FLAGS(0), 0),
        make_mouse_abs_on(from, vdesk, down, 0),
    ])?;
    if let Some(ov) = overlay {
        ov.notify_agent_cursor(from, true, true, true, false);
    }

    if duration_ms == 0 {
        // Zero-sleep fast drag: emit interpolated moves in one atomic SendInput call
        // with thread yields so the target app observes down -> move -> up cleanly.
        thread::yield_now();
        let moves = [
            PointI32 {
                x: from.x + (to.x - from.x) / 4,
                y: from.y + (to.y - from.y) / 4,
            },
            PointI32 {
                x: from.x + (to.x - from.x) / 2,
                y: from.y + (to.y - from.y) / 2,
            },
            PointI32 {
                x: from.x + ((to.x - from.x) * 3) / 4,
                y: from.y + ((to.y - from.y) * 3) / 4,
            },
            to,
        ];
        let batch: Vec<INPUT> = moves
            .into_iter()
            .map(|p| make_mouse_abs_on(p, vdesk, MOUSE_EVENT_FLAGS(0), 0))
            .collect();
        send_inputs(&batch)?;
        thread::yield_now();
        send_inputs(&[make_mouse_abs_on(to, vdesk, up, 0)])?;
        if let Some(ov) = overlay {
            ov.notify_agent_cursor(to, false, false, true, false);
        }
        guard.bump_mutation_seq();
        return Ok(());
    }

    let dur = duration_ms.clamp(1, 5_000);
    // High-resolution waitable timers allow true sub-15 ms pacing.
    let steps = ((dur / 2).clamp(1, 120)) as i32;
    let step_ms = (dur / steps as u64).max(1);

    for i in 1..=steps {
        if let Err(e) = guard.check_not_aborted(abort_gen) {
            let _ = send_inputs(&[make_mouse_abs_on(to, vdesk, up, 0)]);
            if let Some(ov) = overlay {
                ov.notify_agent_cursor(to, false, false, true, false);
            }
            return Err(e);
        }
        let t = i as f64 / steps as f64;
        let cur = PointI32 {
            x: from.x + ((to.x - from.x) as f64 * t).round() as i32,
            y: from.y + ((to.y - from.y) as f64 * t).round() as i32,
        };
        send_inputs(&[make_mouse_abs_on(cur, vdesk, MOUSE_EVENT_FLAGS(0), 0)])?;
        if let Some(ov) = overlay {
            ov.notify_agent_cursor(cur, false, true, true, false);
        }
        if let Err(e) = timing::sleep_precise_abortable(step_ms, abort_gen, guard) {
            let _ = send_inputs(&[make_mouse_abs_on(to, vdesk, up, 0)]);
            if let Some(ov) = overlay {
                ov.notify_agent_cursor(to, false, false, true, false);
            }
            return Err(e);
        }
    }

    send_inputs(&[make_mouse_abs_on(to, vdesk, up, 0)])?;
    if let Some(ov) = overlay {
        ov.notify_agent_cursor(to, false, false, true, false);
    }
    guard.bump_mutation_seq();
    Ok(())
}

pub fn polyline_stroke(
    points: &[PointI32],
    button: &str,
    duration_ms: u64,
    abort_gen: u64,
    guard: &SafetyGuard,
    overlay: Option<&OverlayController>,
) -> Result<(), AgentError> {
    if points.len() < 2 {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "polyline requires at least 2 points",
        ));
    }
    let first = points[0];
    let mid = points[points.len() / 2];
    let last = points[points.len() - 1];
    validate_point_target(first, guard)?;
    validate_point_target(mid, guard)?;
    validate_point_target(last, guard)?;

    let (down, up) = button_flags(button)?;
    let vdesk = virtual_desktop_rect();

    send_inputs(&[
        make_mouse_abs_on(first, vdesk, MOUSE_EVENT_FLAGS(0), 0),
        make_mouse_abs_on(first, vdesk, down, 0),
    ])?;
    if let Some(ov) = overlay {
        ov.notify_agent_cursor(first, true, true, true, false);
    }

    let tail = &points[1..];
    if duration_ms == 0 {
        for chunk in tail.chunks(32) {
            if let Err(e) = guard.check_not_aborted(abort_gen) {
                let _ = send_inputs(&[make_mouse_abs_on(last, vdesk, up, 0)]);
                if let Some(ov) = overlay {
                    ov.notify_agent_cursor(last, false, false, true, false);
                }
                return Err(e);
            }
            thread::yield_now();
            let batch: Vec<INPUT> = chunk
                .iter()
                .map(|&p| make_mouse_abs_on(p, vdesk, MOUSE_EVENT_FLAGS(0), 0))
                .collect();
            send_inputs(&batch)?;
            if let Some(ov) = overlay {
                if let Some(&end_p) = chunk.last() {
                    ov.notify_agent_cursor(end_p, false, true, true, false);
                }
            }
        }
        thread::yield_now();
        send_inputs(&[make_mouse_abs_on(last, vdesk, up, 0)])?;
        if let Some(ov) = overlay {
            ov.notify_agent_cursor(last, false, false, true, false);
        }
        guard.bump_mutation_seq();
        return Ok(());
    }

    let dur = duration_ms.clamp(1, 10_000);
    let per_pt_ms = (dur / tail.len().max(1) as u64).max(1);
    for &p in tail {
        if let Err(e) = guard.check_not_aborted(abort_gen) {
            let _ = send_inputs(&[make_mouse_abs_on(last, vdesk, up, 0)]);
            if let Some(ov) = overlay {
                ov.notify_agent_cursor(last, false, false, true, false);
            }
            return Err(e);
        }
        send_inputs(&[make_mouse_abs_on(p, vdesk, MOUSE_EVENT_FLAGS(0), 0)])?;
        if let Some(ov) = overlay {
            ov.notify_agent_cursor(p, false, true, true, false);
        }
        if let Err(e) = timing::sleep_precise_abortable(per_pt_ms, abort_gen, guard) {
            let _ = send_inputs(&[make_mouse_abs_on(last, vdesk, up, 0)]);
            if let Some(ov) = overlay {
                ov.notify_agent_cursor(last, false, false, true, false);
            }
            return Err(e);
        }
    }
    send_inputs(&[make_mouse_abs_on(last, vdesk, up, 0)])?;
    if let Some(ov) = overlay {
        ov.notify_agent_cursor(last, false, false, true, false);
    }
    guard.bump_mutation_seq();
    Ok(())
}

pub fn scroll_at(
    pt: Option<PointI32>,
    delta_x: i32,
    delta_y: i32,
    guard: &SafetyGuard,
    overlay: Option<&OverlayController>,
) -> Result<(), AgentError> {
    if let Some(p) = pt {
        move_cursor(p, guard, overlay)?;
        if let Some(ov) = overlay {
            ov.notify_agent_cursor(p, true, false, true, false);
        }
    } else {
        validate_foreground_target(guard)?;
    }

    let mut inputs = Vec::with_capacity(2);
    if delta_y != 0 {
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: (delta_y * WHEEL_DELTA_UNITS) as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if delta_x != 0 {
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: (delta_x * WHEEL_DELTA_UNITS) as u32,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if !inputs.is_empty() {
        send_inputs(&inputs)?;
        guard.bump_mutation_seq();
    }
    Ok(())
}

fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_SNAPSHOT
            | VK_APPS
    )
}

fn make_vk_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let hkl = unsafe { GetKeyboardLayout(0) };
    let scan = unsafe { MapVirtualKeyExW(vk.0 as u32, MAPVK_VK_TO_VSC_EX, hkl) as u16 };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_vk(vk) || (scan & 0xFF00) == 0xE000 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan & 0x00FF,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub fn parse_key_name(token: &str) -> Result<VIRTUAL_KEY, AgentError> {
    let t = token.trim().to_ascii_lowercase();
    if t.len() == 1 {
        let ch = t.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            return Ok(VIRTUAL_KEY(ch.to_ascii_uppercase() as u16));
        }
        if ch.is_ascii_digit() {
            return Ok(VIRTUAL_KEY(ch as u16));
        }
    }
    if let Some(num_str) = t.strip_prefix('f') {
        if let Ok(n) = num_str.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Ok(VIRTUAL_KEY(VK_F1.0 + (n - 1)));
            }
        }
    }
    let vk = match t.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "lctrl" => VK_LCONTROL,
        "rctrl" => VK_RCONTROL,
        "alt" | "option" | "menu" => VK_MENU,
        "lalt" => VK_LMENU,
        "ralt" => VK_RMENU,
        "shift" => VK_SHIFT,
        "lshift" => VK_LSHIFT,
        "rshift" => VK_RSHIFT,
        "win" | "windows" | "super" | "meta" | "cmd" | "command" => VK_LWIN,
        "rwin" => VK_RWIN,
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "space" | "spacebar" => VK_SPACE,
        "esc" | "escape" => VK_ESCAPE,
        "backspace" | "back" | "bs" => VK_BACK,
        "del" | "delete" => VK_DELETE,
        "ins" | "insert" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pgup" | "pageup" | "page_up" | "prior" => VK_PRIOR,
        "pgdn" | "pagedown" | "page_down" | "next" => VK_NEXT,
        "up" | "arrowup" => VK_UP,
        "down" | "arrowdown" => VK_DOWN,
        "left" | "arrowleft" => VK_LEFT,
        "right" | "arrowright" => VK_RIGHT,
        "capslock" | "caps" => VK_CAPITAL,
        "numlock" => VK_NUMLOCK,
        "scrolllock" => VK_SCROLL,
        "pause" => VK_PAUSE,
        "printscreen" | "prtsc" => VK_SNAPSHOT,
        "apps" | "contextmenu" => VK_APPS,
        ";" | "semicolon" => VIRTUAL_KEY(0xBA),
        "=" | "plus" | "equals" => VIRTUAL_KEY(0xBB),
        "," | "comma" => VIRTUAL_KEY(0xBC),
        "-" | "minus" => VIRTUAL_KEY(0xBD),
        "." | "period" => VIRTUAL_KEY(0xBE),
        "/" | "slash" => VIRTUAL_KEY(0xBF),
        "`" | "backquote" | "tilde" => VIRTUAL_KEY(0xC0),
        "[" | "lbracket" => VIRTUAL_KEY(0xDB),
        "\\" | "backslash" => VIRTUAL_KEY(0xDC),
        "]" | "rbracket" => VIRTUAL_KEY(0xDD),
        "'" | "quote" => VIRTUAL_KEY(0xDE),
        other => {
            return Err(AgentError::new(
                ErrorCode::InvalidArgument,
                format!("Unknown key name: '{other}'"),
            ));
        }
    };
    Ok(vk)
}

pub fn send_hotkey(chord: &str, guard: &SafetyGuard) -> Result<(), AgentError> {
    validate_foreground_target(guard)?;
    let parts: Vec<&str> = chord.split('+').map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Err(AgentError::new(ErrorCode::InvalidArgument, "hotkey cannot be empty"));
    }
    let mut vks = Vec::with_capacity(parts.len());
    for p in parts {
        vks.push(parse_key_name(p)?);
    }

    let mut batch = Vec::with_capacity(vks.len() * 2);
    for &vk in &vks {
        batch.push(make_vk_input(vk, false));
    }
    for &vk in vks.iter().rev() {
        batch.push(make_vk_input(vk, true));
    }
    send_inputs(&batch)?;
    guard.bump_mutation_seq();
    Ok(())
}

pub fn send_single_key_state(key: &str, down: bool, guard: &SafetyGuard) -> Result<(), AgentError> {
    validate_foreground_target(guard)?;
    let vk = parse_key_name(key)?;
    send_inputs(&[make_vk_input(vk, !down)])?;
    guard.bump_mutation_seq();
    Ok(())
}

pub fn build_unicode_inputs(text: &str) -> Vec<INPUT> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        if ch == '\n' {
            out.push(make_vk_input(VK_RETURN, false));
            out.push(make_vk_input(VK_RETURN, true));
            continue;
        }
        if ch == '\t' {
            out.push(make_vk_input(VK_TAB, false));
            out.push(make_vk_input(VK_TAB, true));
            continue;
        }
        let mut utf16 = [0u16; 2];
        for &unit in ch.encode_utf16(&mut utf16).iter() {
            out.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            out.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
    }
    out
}

pub fn type_text(
    pt: Option<PointI32>,
    text: &str,
    clear: bool,
    press_enter: bool,
    guard: &SafetyGuard,
    overlay: Option<&OverlayController>,
) -> Result<(), AgentError> {
    if let Some(p) = pt {
        click_at(p, "left", 1, guard, overlay)?;
        timing::sleep_precise_ms(10);
    } else {
        validate_foreground_target(guard)?;
    }

    if clear {
        send_hotkey("ctrl+a", guard)?;
        timing::sleep_precise_ms(8);
        send_hotkey("backspace", guard)?;
        timing::sleep_precise_ms(8);
    }

    if !text.is_empty() {
        let has_newlines_or_tabs = text.contains('\n') || text.contains('\t');
        if text.chars().count() <= DIRECT_UNICODE_THRESHOLD || has_newlines_or_tabs {
            let batch = build_unicode_inputs(text);
            send_inputs(&batch)?;
        } else {
            let prior = clipboard::get_text().ok();
            clipboard::set_text(text, true)?;
            timing::sleep_precise_ms(12);
            send_hotkey("ctrl+v", guard)?;
            if let Some(prev) = prior {
                if !prev.is_empty() {
                    timing::sleep_precise_ms(18);
                    let _ = clipboard::set_text(&prev, true);
                }
            }
        }
    }

    if press_enter {
        timing::sleep_precise_ms(6);
        send_hotkey("enter", guard)?;
    }
    guard.bump_mutation_seq();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_chords_and_builds_unicode_batches_with_surrogates() {
        assert_eq!(parse_key_name("ctrl").unwrap(), VK_CONTROL);
        assert_eq!(parse_key_name("F12").unwrap(), VIRTUAL_KEY(VK_F1.0 + 11));
        assert_eq!(parse_key_name("a").unwrap(), VIRTUAL_KEY(b'A' as u16));

        let batch = build_unicode_inputs("Hi 🚀\n");
        // 'H' (2) + 'i' (2) + ' ' (2) + '🚀' surrogate pair (4) + '\n' VK_RETURN (2) = 12 INPUTs
        assert_eq!(batch.len(), 12);
    }
}
