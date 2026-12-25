use crate::safety::SafetyGuard;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use win_agent_proto::PointI32;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, FF_DONTCARE, FW_MEDIUM, FW_SEMIBOLD, GdiFlush, GetDC,
    HBITMAP, HDC, HFONT, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    GetMonitorInfoW, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT, ANTIALIASED_QUALITY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, GetMessageW,
    KBDLLHOOKSTRUCT, KillTimer, LLKHF_INJECTED, MSG, PostMessageW, RegisterClassExW,
    SW_HIDE, SW_SHOWNOACTIVATE, SetCursorPos, SetTimer, SetWindowDisplayAffinity,
    SetWindowsHookExW, ShowWindow, TranslateMessage, ULW_ALPHA, UnhookWindowsHookEx,
    UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN,
    WM_SYSKEYDOWN, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

const WM_OVERLAY_WAKE: u32 = WM_APP + 41;
const WM_OVERLAY_ESC_CANCEL: u32 = WM_APP + 42;
const TIMER_ID_ANIM: usize = 1;
const TIMER_INTERVAL_MS: u32 = 33;
const LINGER_MS: u64 = 3_200;
const CANCELLED_FLASH_MS: u64 = 950;
const PULSE_DURATION_MS: u64 = 320;

const BANNER_CLASS: &str = "RustUseHudBannerWindow";
const CURSOR_CLASS: &str = "RustUseSecondCursorWindow";

struct OverlayShared {
    started_at: Instant,
    enable_overlay: bool,
    enable_virtual_cursor: bool,
    active_ops: AtomicU32,
    linger_until_ms: AtomicU64,
    cancelled_until_ms: AtomicU64,
    cursor_visible: AtomicBool,
    cursor_x: AtomicI32,
    cursor_y: AtomicI32,
    cursor_dragging: AtomicBool,
    cursor_pulse_ms: AtomicU64,
    os_mouse_mutated: AtomicBool,
    last_mouse_was_hover: AtomicBool,
    banner_hwnd: AtomicIsize,
    cursor_hwnd: AtomicIsize,
}

impl OverlayShared {
    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn is_cancelled_flash(&self, now_ms: u64) -> bool {
        now_ms < self.cancelled_until_ms.load(Ordering::Acquire)
    }

    fn is_banner_visible(&self, now_ms: u64) -> bool {
        if self.is_cancelled_flash(now_ms) {
            return true;
        }
        self.active_ops.load(Ordering::Acquire) > 0
            || now_ms < self.linger_until_ms.load(Ordering::Acquire)
    }

    fn is_esc_cancel_armed(&self) -> bool {
        let now_ms = self.now_ms();
        if self.is_cancelled_flash(now_ms) {
            return false;
        }
        self.active_ops.load(Ordering::Acquire) > 0
            || now_ms < self.linger_until_ms.load(Ordering::Acquire)
    }

    fn mark_cancelled(&self) {
        let until = self.now_ms().saturating_add(CANCELLED_FLASH_MS);
        self.cancelled_until_ms.store(until, Ordering::Release);
        self.linger_until_ms.store(0, Ordering::Release);
        self.cursor_visible.store(false, Ordering::Release);
    }

    fn wake_thread(&self) {
        let raw = self.banner_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_OVERLAY_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

static HOOK_SHARED: OnceLock<Arc<OverlayShared>> = OnceLock::new();

#[derive(Clone)]
pub struct OverlayController {
    shared: Arc<OverlayShared>,
}

pub struct InvocationLease {
    shared: Arc<OverlayShared>,
    saved_user_cursor: Option<PointI32>,
}

impl Drop for InvocationLease {
    fn drop(&mut self) {
        let prev = self.shared.active_ops.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            let now_ms = self.shared.now_ms();
            if !self.shared.is_cancelled_flash(now_ms) {
                self.shared
                    .linger_until_ms
                    .store(now_ms.saturating_add(LINGER_MS), Ordering::Release);
            }
            if let Some(saved) = self.saved_user_cursor {
                let mutated = self.shared.os_mouse_mutated.load(Ordering::Acquire);
                let hover_only = self.shared.last_mouse_was_hover.load(Ordering::Acquire);
                if mutated && !hover_only {
                    unsafe {
                        let _ = SetCursorPos(saved.x, saved.y);
                    }
                }
            }
            self.shared.wake_thread();
        }
    }
}

impl OverlayController {
    pub fn start(guard: SafetyGuard) -> Self {
        let env_disabled = std::env::var("WIN_AGENT_DISABLE_OVERLAY")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
            .unwrap_or(false);
        let enable_overlay = !cfg!(test) && !env_disabled && guard.config.enable_overlay;
        let enable_virtual_cursor = enable_overlay && guard.config.enable_virtual_cursor;

        let shared = Arc::new(OverlayShared {
            started_at: Instant::now(),
            enable_overlay,
            enable_virtual_cursor,
            active_ops: AtomicU32::new(0),
            linger_until_ms: AtomicU64::new(0),
            cancelled_until_ms: AtomicU64::new(0),
            cursor_visible: AtomicBool::new(false),
            cursor_x: AtomicI32::new(0),
            cursor_y: AtomicI32::new(0),
            cursor_dragging: AtomicBool::new(false),
            cursor_pulse_ms: AtomicU64::new(0),
            os_mouse_mutated: AtomicBool::new(false),
            last_mouse_was_hover: AtomicBool::new(false),
            banner_hwnd: AtomicIsize::new(0),
            cursor_hwnd: AtomicIsize::new(0),
        });

        if enable_overlay {
            let _ = HOOK_SHARED.set(Arc::clone(&shared));
            let s_thread = Arc::clone(&shared);
            let g_thread = guard;
            let _ = std::thread::Builder::new()
                .name("win-agent-overlay".to_string())
                .spawn(move || run_overlay_thread(s_thread, g_thread));
        }

        Self { shared }
    }

    pub fn begin_invocation(&self, save_user_cursor: bool) -> InvocationLease {
        let prev = self.shared.active_ops.fetch_add(1, Ordering::AcqRel);
        let saved_user_cursor = if prev == 0 && save_user_cursor && self.shared.enable_virtual_cursor {
            unsafe {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    Some(PointI32 { x: pt.x, y: pt.y })
                } else {
                    None
                }
            }
        } else {
            None
        };
        if prev == 0 {
            self.shared.os_mouse_mutated.store(false, Ordering::Release);
            self.shared.last_mouse_was_hover.store(false, Ordering::Release);
        }
        let now_ms = self.shared.now_ms();
        self.shared.cancelled_until_ms.store(0, Ordering::Release);
        self.shared
            .linger_until_ms
            .store(now_ms.saturating_add(LINGER_MS), Ordering::Release);
        if self.shared.enable_overlay {
            self.shared.wake_thread();
        }
        InvocationLease {
            shared: Arc::clone(&self.shared),
            saved_user_cursor,
        }
    }

    pub fn refresh_if_active(&self) {
        if !self.shared.enable_overlay {
            return;
        }
        let now_ms = self.shared.now_ms();
        if self.shared.is_banner_visible(now_ms) && !self.shared.is_cancelled_flash(now_ms) {
            self.shared
                .linger_until_ms
                .store(now_ms.saturating_add(LINGER_MS), Ordering::Release);
            self.shared.wake_thread();
        }
    }

    pub fn notify_agent_cursor(
        &self,
        pt: PointI32,
        pulse: bool,
        dragging: bool,
        used_os_mouse: bool,
        is_hover_only: bool,
    ) {
        self.shared.cursor_x.store(pt.x, Ordering::Release);
        self.shared.cursor_y.store(pt.y, Ordering::Release);
        self.shared.cursor_dragging.store(dragging, Ordering::Release);
        self.shared.cursor_visible.store(true, Ordering::Release);
        if pulse {
            self.shared
                .cursor_pulse_ms
                .store(self.shared.now_ms(), Ordering::Release);
        }
        if used_os_mouse {
            self.shared.os_mouse_mutated.store(true, Ordering::Release);
            self.shared
                .last_mouse_was_hover
                .store(is_hover_only, Ordering::Release);
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if ncode >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let is_injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
        if !is_injected && kb.vkCode == VK_ESCAPE.0 as u32 {
            if let Some(shared) = HOOK_SHARED.get() {
                if shared.is_esc_cancel_armed() {
                    shared.mark_cancelled();
                    let raw = shared.banner_hwnd.load(Ordering::Acquire);
                    if raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                HWND(raw as *mut _),
                                WM_OVERLAY_ESC_CANCEL,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn primary_monitor_rect_and_dpi() -> (RECT, u32) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let rect = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            mi.rcMonitor
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        };
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        (rect, dpi_x.max(96))
    }
}

struct DibSurface {
    hdc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn new(width: i32, height: i32) -> Option<Self> {
        let w = width.max(1);
        let h = height.max(1);
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            if mem_dc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
                let _ = DeleteDC(mem_dc);
                return None;
            };
            if bits_ptr.is_null() {
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(mem_dc);
                return None;
            }
            let old_obj = SelectObject(mem_dc, hbmp);
            let surface = Self {
                hdc: mem_dc,
                hbmp,
                old_obj,
                bits: bits_ptr.cast::<u8>(),
                width: w,
                height: h,
            };
            surface.clear();
            Some(surface)
        }
    }

    fn clear(&self) {
        let len = (self.width as usize) * (self.height as usize) * 4;
        unsafe {
            std::ptr::write_bytes(self.bits, 0, len);
        }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        let len = (self.width as usize) * (self.height as usize) * 4;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    fn present(&self, hwnd: HWND, x: i32, y: i32) {
        let dst = POINT { x, y };
        let src = POINT { x: 0, y: 0 };
        let sz = SIZE {
            cx: self.width,
            cy: self.height,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                HDC::default(),
                Some(&dst),
                Some(&sz),
                self.hdc,
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.hdc, self.old_obj);
            let _ = DeleteObject(self.hbmp);
            let _ = DeleteDC(self.hdc);
        }
    }
}

struct FontHandle(HFONT);

impl FontHandle {
    fn segoe(px_height: i32, weight: u32) -> Self {
        let face = wide_null("Segoe UI");
        let h = unsafe {
            CreateFontW(
                -px_height.max(8),
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                ANTIALIASED_QUALITY.0 as u32,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                PCWSTR(face.as_ptr()),
            )
        };
        Self(h)
    }

    fn measure_width(&self, hdc: HDC, text: &str) -> i32 {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT::default();
        unsafe {
            let old = SelectObject(hdc, self.0);
            let _ = DrawTextW(hdc, &mut wide, &mut rc, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
            let _ = SelectObject(hdc, old);
        }
        (rc.right - rc.left).max(0)
    }

    fn draw_centered(&self, hdc: HDC, text: &str, mut rc: RECT, color_rgb: (u8, u8, u8)) {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let colorref = COLORREF(
            (color_rgb.0 as u32) | ((color_rgb.1 as u32) << 8) | ((color_rgb.2 as u32) << 16),
        );
        unsafe {
            let old = SelectObject(hdc, self.0);
            SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, colorref);
            let _ = DrawTextW(
                hdc,
                &mut wide,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            let _ = SelectObject(hdc, old);
        }
    }
}

impl Drop for FontHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

#[inline]
fn blend_premul(buf: &mut [u8], idx: usize, r: f32, g: f32, b: f32, a: f32) {
    let sa = a.clamp(0.0, 1.0);
    if sa <= 0.0005 {
        return;
    }
    let inv = 1.0 - sa;
    let db = buf[idx] as f32 / 255.0;
    let dg = buf[idx + 1] as f32 / 255.0;
    let dr = buf[idx + 2] as f32 / 255.0;
    let da = buf[idx + 3] as f32 / 255.0;

    let ob = (b / 255.0) * sa + db * inv;
    let og = (g / 255.0) * sa + dg * inv;
    let or = (r / 255.0) * sa + dr * inv;
    let oa = sa + da * inv;

    buf[idx] = (ob.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 1] = (og.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 2] = (or.clamp(0.0, 1.0) * 255.0).round() as u8;
    buf[idx + 3] = (oa.clamp(0.0, 1.0) * 255.0).round() as u8;
}

#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = (px - cx).abs() - (half_w - radius).max(0.0);
    let qy = (py - cy).abs() - (half_h - radius).max(0.0);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius
}

#[inline]
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let len2 = abx * abx + aby * aby;
    if len2 <= 1e-6 {
        let dx = px - ax;
        let dy = py - ay;
        return (dx * dx + dy * dy).sqrt();
    }
    let t = (((px - ax) * abx + (py - ay) * aby) / len2).clamp(0.0, 1.0);
    let qx = ax + abx * t;
    let qy = ay + aby * t;
    let dx = px - qx;
    let dy = py - qy;
    (dx * dx + dy * dy).sqrt()
}

fn point_in_poly(px: f32, py: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let intersects = ((yi > py) != (yj > py))
            && (px < (xj - xi) * (py - yi) / ((yj - yi) + 1e-6) + xi);
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn poly_signed_dist(px: f32, py: f32, poly: &[(f32, f32)]) -> f32 {
    let mut min_d = f32::MAX;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (ax, ay) = poly[j];
        let (bx, by) = poly[i];
        let d = dist_to_segment(px, py, ax, ay, bx, by);
        if d < min_d {
            min_d = d;
        }
        j = i;
    }
    if point_in_poly(px, py, poly) {
        -min_d
    } else {
        min_d
    }
}

fn smooth_cov(sdf: f32) -> f32 {
    (0.5 - sdf).clamp(0.0, 1.0)
}

fn render_banner_surface(
    scale: f32,
    is_busy: bool,
    is_cancelled: bool,
    phase: f32,
) -> Option<DibSurface> {
    let primary_font = FontHandle::segoe((14.5 * scale).round() as i32, FW_SEMIBOLD.0);
    let chip_font = FontHandle::segoe((12.0 * scale).round() as i32, FW_MEDIUM.0);

    let probe_dc = unsafe {
        let s = GetDC(HWND::default());
        let m = CreateCompatibleDC(s);
        let _ = ReleaseDC(HWND::default(), s);
        m
    };
    let (primary_text, chip_text) = if is_cancelled {
        ("RustUse Cancelled", "")
    } else {
        ("RustUse Invoked", "(Esc to cancel)")
    };
    let primary_w = primary_font.measure_width(probe_dc, primary_text);
    let chip_text_w = if chip_text.is_empty() {
        0
    } else {
        chip_font.measure_width(probe_dc, chip_text)
    };
    unsafe {
        if !probe_dc.is_invalid() {
            let _ = DeleteDC(probe_dc);
        }
    }

    let margin_x = (16.0 * scale).round() as i32;
    let margin_top = (10.0 * scale).round() as i32;
    let margin_bot = (18.0 * scale).round() as i32;
    let pill_h = (40.0 * scale).round() as i32;
    let pad_left = (16.0 * scale).round() as i32;
    let pad_right = if is_cancelled {
        (18.0 * scale).round() as i32
    } else {
        (8.0 * scale).round() as i32
    };
    let dots_w = if is_cancelled {
        (10.0 * scale).round() as i32
    } else {
        (40.0 * scale).round() as i32
    };
    let gap_dots_text = (11.0 * scale).round() as i32;
    let gap_text_div = (12.0 * scale).round() as i32;
    let gap_div_chip = (10.0 * scale).round() as i32;
    let chip_pad_x = (10.0 * scale).round() as i32;
    let chip_h = (25.0 * scale).round() as i32;
    let chip_w = chip_text_w + chip_pad_x * 2;

    let pill_w = if is_cancelled {
        pad_left + dots_w + gap_dots_text + primary_w + pad_right
    } else {
        pad_left + dots_w + gap_dots_text + primary_w + gap_text_div + 1 + gap_div_chip + chip_w + pad_right
    };
    let total_w = pill_w + margin_x * 2;
    let total_h = pill_h + margin_top + margin_bot;

    let mut surface = DibSurface::new(total_w, total_h)?;
    let cx = margin_x as f32 + pill_w as f32 * 0.5;
    let cy = margin_top as f32 + pill_h as f32 * 0.5;
    let hw = pill_w as f32 * 0.5;
    let hh = pill_h as f32 * 0.5;
    let radius = hh;

    let border_rgb = if is_cancelled {
        (250.0, 210.0, 207.0) // #FAD2CF
    } else {
        (218.0, 220.0, 224.0) // #DADCE0
    };
    let border_w = (1.15 * scale).max(1.0);
    let fill_rgb = if is_cancelled {
        (254.0, 247.0, 246.0) // #FEF7F6
    } else {
        (255.0, 255.0, 255.0) // #FFFFFF
    };

    let chip_cx = (margin_x + pill_w - pad_right) as f32 - chip_w as f32 * 0.5;
    let chip_hw = chip_w as f32 * 0.5;
    let chip_hh = chip_h as f32 * 0.5;

    let buf = surface.pixels_mut();
    let stride = total_w as usize * 4;
    for y in 0..total_h {
        let py = y as f32 + 0.5;
        for x in 0..total_w {
            let px = x as f32 + 0.5;
            let idx = (y as usize) * stride + (x as usize) * 4;

            // Smooth Google Material 3 elevation shadow (#3C4043)
            let sh_amb = rounded_rect_sdf(px, py - 1.0 * scale, cx, cy, hw, hh, radius);
            if sh_amb < 14.0 * scale {
                let t = (1.0 - sh_amb.max(0.0) / (14.0 * scale)).powf(3.0);
                blend_premul(buf, idx, 60.0, 64.0, 67.0, t * 0.11);
            }
            let sh_key = rounded_rect_sdf(px, py - 3.5 * scale, cx, cy, hw, hh, radius);
            if sh_key < 12.0 * scale {
                let t = (1.0 - sh_key.max(0.0) / (12.0 * scale)).powf(2.8);
                blend_premul(buf, idx, 60.0, 64.0, 67.0, t * 0.13);
            }

            // Outer hairline border + pure white stadium pill surface
            let d = rounded_rect_sdf(px, py, cx, cy, hw, hh, radius);
            let outer_cov = smooth_cov(d);
            if outer_cov > 0.0 {
                blend_premul(buf, idx, border_rgb.0, border_rgb.1, border_rgb.2, outer_cov);
                let inner_cov = smooth_cov(d + border_w);
                if inner_cov > 0.0 {
                    blend_premul(buf, idx, fill_rgb.0, fill_rgb.1, fill_rgb.2, inner_cov);
                }
            }

            // Inner chip capsule for "(Esc to cancel)"
            if !is_cancelled {
                let dc = rounded_rect_sdf(px, py, chip_cx, cy, chip_hw, chip_hh, chip_hh);
                let cc = smooth_cov(dc);
                if cc > 0.0 {
                    blend_premul(buf, idx, 218.0, 220.0, 224.0, cc);
                    let ci = smooth_cov(dc + (1.0 * scale).max(1.0));
                    if ci > 0.0 {
                        blend_premul(buf, idx, 241.0, 243.0, 244.0, ci); // #F1F3F4
                    }
                }
            }
        }
    }

    // Google 4-color brand dots (or single Google Red dot on cancel flash)
    if is_cancelled {
        let dx = margin_x as f32 + pad_left as f32 + 5.0 * scale;
        draw_aa_circle(buf, total_w, total_h, dx, cy, 4.4 * scale, (234.0, 67.0, 53.0), 1.0);
    } else {
        let colors = [
            (66.0, 133.0, 244.0), // #4285F4 Blue
            (234.0, 67.0, 53.0),  // #EA4335 Red
            (251.0, 188.0, 4.0),  // #FBBC04 Yellow
            (52.0, 168.0, 83.0),  // #34A853 Green
        ];
        let base_x = margin_x as f32 + pad_left as f32 + 4.0 * scale;
        let dot_spacing = 10.6 * scale;
        let dot_r = 3.55 * scale;
        for (i, col) in colors.iter().enumerate() {
            let bob = if is_busy {
                (phase + i as f32 * 0.85).sin() * 1.9 * scale
            } else {
                0.0
            };
            draw_aa_circle(
                buf,
                total_w,
                total_h,
                base_x + i as f32 * dot_spacing,
                cy + bob,
                dot_r,
                *col,
                1.0,
            );
        }
    }

    // Subtle Google Grey 200 vertical divider (#E8EAED)
    if !is_cancelled {
        let div_x = margin_x + pad_left + dots_w + gap_dots_text + primary_w + gap_text_div;
        let div_top = (cy - 9.0 * scale).round() as i32;
        let div_bot = (cy + 9.0 * scale).round() as i32;
        let div_w = (1.0 * scale).round().max(1.0) as i32;
        for y in div_top..=div_bot {
            if y < 0 || y >= total_h {
                continue;
            }
            for x in div_x..(div_x + div_w) {
                if x >= 0 && x < total_w {
                    let idx = (y as usize) * stride + (x as usize) * 4;
                    blend_premul(buf, idx, 232.0, 234.0, 237.0, 1.0);
                }
            }
        }
    }

    // Render crisp Segoe UI text via GDI, then restore opaque alpha inside pill interior
    let primary_left = margin_x + pad_left + dots_w + gap_dots_text;
    let primary_rc = RECT {
        left: primary_left,
        top: margin_top,
        right: primary_left + primary_w + 2,
        bottom: margin_top + pill_h,
    };
    let primary_col = if is_cancelled {
        (197, 34, 31) // #C5221F
    } else {
        (32, 33, 36) // #202124
    };
    primary_font.draw_centered(surface.hdc, primary_text, primary_rc, primary_col);

    if !is_cancelled {
        let chip_left = margin_x + pill_w - pad_right - chip_w;
        let chip_rc = RECT {
            left: chip_left,
            top: margin_top,
            right: chip_left + chip_w,
            bottom: margin_top + pill_h,
        };
        chip_font.draw_centered(surface.hdc, chip_text, chip_rc, (95, 99, 104)); // #5F6368
    }

    unsafe {
        let _ = GdiFlush();
    }
    let buf = surface.pixels_mut();
    for y in 0..total_h {
        let py = y as f32 + 0.5;
        for x in 0..total_w {
            let px = x as f32 + 0.5;
            if rounded_rect_sdf(px, py, cx, cy, hw, hh, radius) <= -(border_w + 0.3) {
                let idx = (y as usize) * stride + (x as usize) * 4;
                buf[idx + 3] = 255;
            }
        }
    }

    Some(surface)
}

fn draw_aa_circle(
    buf: &mut [u8],
    w: i32,
    h: i32,
    cx: f32,
    cy: f32,
    r: f32,
    rgb: (f32, f32, f32),
    alpha: f32,
) {
    let min_x = (cx - r - 1.5).floor().max(0.0) as i32;
    let max_x = (cx + r + 1.5).ceil().min(w as f32 - 1.0) as i32;
    let min_y = (cy - r - 1.5).floor().max(0.0) as i32;
    let max_y = (cy + r + 1.5).ceil().min(h as f32 - 1.0) as i32;
    let stride = w as usize * 4;
    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let dy = py - cy;
            let d = (dx * dx + dy * dy).sqrt() - r;
            let cov = smooth_cov(d) * alpha;
            if cov > 0.0 {
                let idx = (y as usize) * stride + (x as usize) * 4;
                blend_premul(buf, idx, rgb.0, rgb.1, rgb.2, cov);
            }
        }
    }
}

fn draw_aa_ring(
    buf: &mut [u8],
    w: i32,
    h: i32,
    cx: f32,
    cy: f32,
    r: f32,
    thickness: f32,
    rgb: (f32, f32, f32),
    alpha: f32,
) {
    let half_t = thickness * 0.5;
    let min_x = (cx - r - half_t - 1.5).floor().max(0.0) as i32;
    let max_x = (cx + r + half_t + 1.5).ceil().min(w as f32 - 1.0) as i32;
    let min_y = (cy - r - half_t - 1.5).floor().max(0.0) as i32;
    let max_y = (cy + r + half_t + 1.5).ceil().min(h as f32 - 1.0) as i32;
    let stride = w as usize * 4;
    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let dy = py - cy;
            let d = ((dx * dx + dy * dy).sqrt() - r).abs() - half_t;
            let cov = smooth_cov(d) * alpha;
            if cov > 0.0 {
                let idx = (y as usize) * stride + (x as usize) * 4;
                blend_premul(buf, idx, rgb.0, rgb.1, rgb.2, cov);
            }
        }
    }
}

fn render_cursor_surface(
    scale: f32,
    dragging: bool,
    pulse_t: Option<f32>,
) -> Option<(DibSurface, i32, i32)> {
    let badge_font = FontHandle::segoe((11.5 * scale).round() as i32, FW_SEMIBOLD.0);
    let probe_dc = unsafe {
        let s = GetDC(HWND::default());
        let m = CreateCompatibleDC(s);
        let _ = ReleaseDC(HWND::default(), s);
        m
    };
    let label = "RustUse";
    let label_w = badge_font.measure_width(probe_dc, label);
    unsafe {
        if !probe_dc.is_invalid() {
            let _ = DeleteDC(probe_dc);
        }
    }

    let hx = (24.0 * scale).round() as i32;
    let hy = (24.0 * scale).round() as i32;
    let badge_x = hx + (17.0 * scale).round() as i32;
    let badge_y = hy + (16.0 * scale).round() as i32;
    let badge_h = (22.0 * scale).round() as i32;
    let badge_pad_x = (8.0 * scale).round() as i32;
    let badge_w = label_w + badge_pad_x * 2;

    let total_w = (badge_x + badge_w + (10.0 * scale).round() as i32).max((116.0 * scale).round() as i32);
    let total_h = (badge_y + badge_h + (10.0 * scale).round() as i32).max((64.0 * scale).round() as i32);

    let mut surface = DibSurface::new(total_w, total_h)?;
    let accent = if dragging {
        (52.0, 168.0, 83.0) // #34A853 Google Green
    } else {
        (26.0, 115.0, 232.0) // #1A73E8 Google Blue
    };
    let halo_rgb = if dragging {
        (52.0, 168.0, 83.0)
    } else {
        (66.0, 133.0, 244.0) // #4285F4
    };

    let hxf = hx as f32;
    let hyf = hy as f32;
    let buf = surface.pixels_mut();
    let stride = total_w as usize * 4;

    // 1. Soft radial highlight glow + crisp halo ring around hotspot
    let glow_r = 18.0 * scale;
    let min_x = (hxf - glow_r - 2.0).floor().max(0.0) as i32;
    let max_x = (hxf + glow_r + 2.0).ceil().min(total_w as f32 - 1.0) as i32;
    let min_y = (hyf - glow_r - 2.0).floor().max(0.0) as i32;
    let max_y = (hyf + glow_r + 2.0).ceil().min(total_h as f32 - 1.0) as i32;
    for y in min_y..=max_y {
        let py = y as f32 + 0.5;
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let dist = ((px - hxf).powi(2) + (py - hyf).powi(2)).sqrt();
            if dist < glow_r {
                let t = (1.0 - dist / glow_r).powf(1.8);
                let idx = (y as usize) * stride + (x as usize) * 4;
                blend_premul(buf, idx, halo_rgb.0, halo_rgb.1, halo_rgb.2, t * 0.28);
            }
        }
    }
    draw_aa_ring(buf, total_w, total_h, hxf, hyf, 11.5 * scale, 1.7 * scale, halo_rgb, 0.88);

    // 2. Animated click/action ripple ring (#4285F4 -> #34A853)
    if let Some(t) = pulse_t {
        if (0.0..1.0).contains(&t) {
            let rr = (10.0 + t * 12.5) * scale;
            let r_col = (
                66.0 + (52.0 - 66.0) * t,
                133.0 + (168.0 - 133.0) * t,
                244.0 + (83.0 - 244.0) * t,
            );
            draw_aa_ring(buf, total_w, total_h, hxf, hyf, rr, 2.2 * scale, r_col, (1.0 - t) * 0.92);
        }
    }

    // 3. Anti-aliased pointer arrow with white rim and soft drop shadow
    let arrow_pts = [
        (hxf, hyf),
        (hxf, hyf + 20.5 * scale),
        (hxf + 5.2 * scale, hyf + 15.8 * scale),
        (hxf + 9.2 * scale, hyf + 23.8 * scale),
        (hxf + 12.6 * scale, hyf + 22.2 * scale),
        (hxf + 8.6 * scale, hyf + 14.3 * scale),
        (hxf + 15.2 * scale, hyf + 13.8 * scale),
    ];
    let rim_w = 1.9 * scale;
    let b_cx = badge_x as f32 + badge_w as f32 * 0.5;
    let b_cy = badge_y as f32 + badge_h as f32 * 0.5;
    let b_hw = badge_w as f32 * 0.5;
    let b_hh = badge_h as f32 * 0.5;
    let badge_rim = (1.15 * scale).max(1.0);

    for y in 0..total_h {
        let py = y as f32 + 0.5;
        for x in 0..total_w {
            let px = x as f32 + 0.5;
            let idx = (y as usize) * stride + (x as usize) * 4;

            // Arrow shadow
            let sd_sh = poly_signed_dist(px - 1.2 * scale, py - 2.0 * scale, &arrow_pts);
            if sd_sh > -rim_w && sd_sh < rim_w + 4.0 * scale {
                let t = (1.0 - (sd_sh - rim_w).max(0.0) / (4.0 * scale)).clamp(0.0, 1.0);
                if sd_sh <= rim_w + 4.0 * scale {
                    blend_premul(buf, idx, 32.0, 33.0, 36.0, t * t * 0.24);
                }
            }

            // Arrow white rim + accent fill
            let sd = poly_signed_dist(px, py, &arrow_pts);
            let outer = smooth_cov(sd - rim_w);
            if outer > 0.0 {
                blend_premul(buf, idx, 255.0, 255.0, 255.0, outer);
                let fill = smooth_cov(sd);
                if fill > 0.0 {
                    blend_premul(buf, idx, accent.0, accent.1, accent.2, fill);
                }
            }

            // Badge shadow + white rim + accent pill fill
            let bd_sh = rounded_rect_sdf(px, py - 1.8 * scale, b_cx, b_cy, b_hw, b_hh, b_hh);
            if bd_sh < 7.0 * scale {
                let t = (1.0 - bd_sh.max(0.0) / (7.0 * scale)).powf(3.0);
                blend_premul(buf, idx, 32.0, 33.0, 36.0, t * 0.18);
            }
            let bd = rounded_rect_sdf(px, py, b_cx, b_cy, b_hw, b_hh, b_hh);
            let b_outer = smooth_cov(bd);
            if b_outer > 0.0 {
                blend_premul(buf, idx, 255.0, 255.0, 255.0, b_outer);
                let b_inner = smooth_cov(bd + badge_rim);
                if b_inner > 0.0 {
                    blend_premul(buf, idx, accent.0, accent.1, accent.2, b_inner);
                }
            }
        }
    }

    let badge_rc = RECT {
        left: badge_x,
        top: badge_y,
        right: badge_x + badge_w,
        bottom: badge_y + badge_h,
    };
    badge_font.draw_centered(surface.hdc, label, badge_rc, (255, 255, 255));
    unsafe {
        let _ = GdiFlush();
    }
    let buf = surface.pixels_mut();
    for y in 0..total_h {
        let py = y as f32 + 0.5;
        for x in 0..total_w {
            let px = x as f32 + 0.5;
            if rounded_rect_sdf(px, py, b_cx, b_cy, b_hw, b_hh, b_hh) <= -(badge_rim + 0.3) {
                let idx = (y as usize) * stride + (x as usize) * 4;
                buf[idx + 3] = 255;
            }
        }
    }

    Some((surface, hx, hy))
}

fn create_overlay_window(hinst: HINSTANCE, class_name: &str, title: &str) -> Option<HWND> {
    let cls_w = wide_null(class_name);
    let title_w = wide_null(title);
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(cls_w.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_NOACTIVATE
            | WS_EX_TOOLWINDOW;
        let hwnd = CreateWindowExW(
            ex_style,
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP,
            0,
            0,
            10,
            10,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .ok()?;
        let debug_capture = std::env::var("WIN_AGENT_OVERLAY_CAPTURE_DEBUG")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
            .unwrap_or(false);
        if !debug_capture {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
        Some(hwnd)
    }
}

fn run_overlay_thread(shared: Arc<OverlayShared>, guard: SafetyGuard) {
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
    let Some(banner_hwnd) = create_overlay_window(hinst, BANNER_CLASS, "RustUse HUD") else {
        tracing::warn!("Failed to create RustUse overlay banner window");
        return;
    };
    let cursor_hwnd = if shared.enable_virtual_cursor {
        create_overlay_window(hinst, CURSOR_CLASS, "RustUse Cursor")
    } else {
        None
    };

    shared
        .banner_hwnd
        .store(banner_hwnd.0 as isize, Ordering::Release);
    if let Some(ch) = cursor_hwnd {
        shared.cursor_hwnd.store(ch.0 as isize, Ordering::Release);
    }

    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0).ok() };
    if hook.is_none() {
        tracing::warn!("WH_KEYBOARD_LL Esc cancel hook could not be installed");
    }

    let mut timer_active = false;
    let mut banner_shown = false;
    let mut cursor_shown = false;
    let mut last_cursor_render_key: Option<(bool, bool, i32, i32)> = None;
    let mut cached_cursor_surface: Option<(DibSurface, i32, i32)> = None;
    let mut msg = MSG::default();

    let update_overlay = |timer_active: &mut bool,
                          banner_shown: &mut bool,
                          cursor_shown: &mut bool,
                          last_cursor_render_key: &mut Option<(bool, bool, i32, i32)>,
                          cached_cursor_surface: &mut Option<(DibSurface, i32, i32)>| {
        let now_ms = shared.now_ms();
        let show_banner = shared.is_banner_visible(now_ms);
        let is_cancelled = shared.is_cancelled_flash(now_ms);
        let is_busy = shared.active_ops.load(Ordering::Acquire) > 0;
        let show_cursor = shared.enable_virtual_cursor
            && show_banner
            && !is_cancelled
            && shared.cursor_visible.load(Ordering::Acquire);

        let (mon_rc, dpi) = primary_monitor_rect_and_dpi();
        let scale = (dpi as f32 / 96.0).clamp(1.0, 2.5);

        if show_banner {
            let phase = (now_ms as f32) * 0.008;
            if let Some(surface) = render_banner_surface(scale, is_busy, is_cancelled, phase) {
                let x = mon_rc.left + ((mon_rc.right - mon_rc.left) - surface.width) / 2;
                let y = mon_rc.top + (6.0 * scale).round() as i32;
                surface.present(banner_hwnd, x, y);
                if !*banner_shown {
                    unsafe {
                        let _ = ShowWindow(banner_hwnd, SW_SHOWNOACTIVATE);
                    }
                    *banner_shown = true;
                }
            }
        } else if *banner_shown {
            unsafe {
                let _ = ShowWindow(banner_hwnd, SW_HIDE);
            }
            *banner_shown = false;
        }

        if let Some(ch) = cursor_hwnd {
            if show_cursor {
                let cx = shared.cursor_x.load(Ordering::Acquire);
                let cy = shared.cursor_y.load(Ordering::Acquire);
                let dragging = shared.cursor_dragging.load(Ordering::Acquire);
                let pulse_ms = shared.cursor_pulse_ms.load(Ordering::Acquire);
                let pulse_t = if pulse_ms > 0 && now_ms >= pulse_ms && now_ms - pulse_ms < PULSE_DURATION_MS {
                    Some((now_ms - pulse_ms) as f32 / PULSE_DURATION_MS as f32)
                } else {
                    None
                };
                let is_pulsing = pulse_t.is_some();
                let key = (dragging, is_pulsing, dpi as i32, if is_pulsing { (now_ms / 16) as i32 } else { 0 });
                if *last_cursor_render_key != Some(key) || cached_cursor_surface.is_none() {
                    *cached_cursor_surface = render_cursor_surface(scale, dragging, pulse_t);
                    *last_cursor_render_key = Some(key);
                }
                if let Some((ref surf, hx, hy)) = *cached_cursor_surface {
                    surf.present(ch, cx - hx, cy - hy);
                    if !*cursor_shown {
                        unsafe {
                            let _ = ShowWindow(ch, SW_SHOWNOACTIVATE);
                        }
                        *cursor_shown = true;
                    }
                }
            } else if *cursor_shown {
                unsafe {
                    let _ = ShowWindow(ch, SW_HIDE);
                }
                *cursor_shown = false;
            }
        }

        let need_timer = show_banner || show_cursor;
        if need_timer && !*timer_active {
            unsafe {
                let _ = SetTimer(banner_hwnd, TIMER_ID_ANIM, TIMER_INTERVAL_MS, None);
            }
            *timer_active = true;
        } else if !need_timer && *timer_active {
            unsafe {
                let _ = KillTimer(banner_hwnd, TIMER_ID_ANIM);
            }
            *timer_active = false;
        }
    };

    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            if msg.message == WM_OVERLAY_ESC_CANCEL {
                guard.trigger_emergency_abort();
                update_overlay(
                    &mut timer_active,
                    &mut banner_shown,
                    &mut cursor_shown,
                    &mut last_cursor_render_key,
                    &mut cached_cursor_surface,
                );
                continue;
            }
            if msg.message == WM_OVERLAY_WAKE
                || (msg.message == WM_TIMER && msg.wParam.0 == TIMER_ID_ANIM)
            {
                update_overlay(
                    &mut timer_active,
                    &mut banner_shown,
                    &mut cursor_shown,
                    &mut last_cursor_render_key,
                    &mut cached_cursor_surface,
                );
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if timer_active {
            let _ = KillTimer(banner_hwnd, TIMER_ID_ANIM);
        }
        if let Some(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
    }
    let _ = Duration::from_millis(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save_preview_sheet(
        path: &str,
        active: &DibSurface,
        cancelled: &DibSurface,
        cursor: &DibSurface,
    ) {
        let w = 960u32;
        let h = 360u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        // Split backdrop: light Chrome-like surface on top, dark Windows 11 Paint-like surface on bottom
        for y in 0..h {
            let bg = if y < h / 2 { [241u8, 243u8, 244u8, 255] } else { [32u8, 33u8, 36u8, 255] };
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                rgba[off..off + 4].copy_from_slice(&bg);
            }
        }
        let composite = |dst: &mut [u8], src: &DibSurface, ox: i32, oy: i32| {
            let sp = unsafe {
                std::slice::from_raw_parts(src.bits, (src.width * src.height * 4) as usize)
            };
            for sy in 0..src.height {
                let dy = oy + sy;
                if dy < 0 || dy >= h as i32 {
                    continue;
                }
                for sx in 0..src.width {
                    let dx = ox + sx;
                    if dx < 0 || dx >= w as i32 {
                        continue;
                    }
                    let si = ((sy * src.width + sx) * 4) as usize;
                    let sa = sp[si + 3] as f32 / 255.0;
                    if sa <= 0.001 {
                        continue;
                    }
                    let sb = sp[si] as f32;
                    let sg = sp[si + 1] as f32;
                    let sr = sp[si + 2] as f32;
                    let di = ((dy as u32 * w + dx as u32) * 4) as usize;
                    let inv = 1.0 - sa;
                    dst[di] = (sr + dst[di] as f32 * inv).clamp(0.0, 255.0).round() as u8;
                    dst[di + 1] = (sg + dst[di + 1] as f32 * inv).clamp(0.0, 255.0).round() as u8;
                    dst[di + 2] = (sb + dst[di + 2] as f32 * inv).clamp(0.0, 255.0).round() as u8;
                    dst[di + 3] = 255;
                }
            }
        };

        composite(&mut rgba, active, 40, 28);
        composite(&mut rgba, cancelled, 40, 102);
        composite(&mut rgba, cursor, 690, 44);
        composite(&mut rgba, active, 40, 206);
        composite(&mut rgba, cancelled, 40, 280);
        composite(&mut rgba, cursor, 690, 224);

        let file = std::fs::File::create(path).expect("create preview PNG");
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("write PNG header");
        writer.write_image_data(&rgba).expect("write PNG data");
    }

    #[test]
    fn renders_google_banner_and_highlighted_cursor_cleanly() {
        let mut active = render_banner_surface(1.25, true, false, 0.7).expect("active banner");
        let mut cancelled =
            render_banner_surface(1.25, false, true, 0.0).expect("cancelled banner");
        let (mut cursor, hx, hy) =
            render_cursor_surface(1.25, false, Some(0.35)).expect("cursor surface");

        assert!(active.width > 250 && active.height > 60);
        assert!(hx > 15 && hy > 15);

        let aw = active.width;
        let ah = active.height;
        let a_px = active.pixels_mut();
        // Top-left outer margin corner must remain transparent.
        assert_eq!(a_px[3], 0);
        // Center of active pill must be opaque.
        let center_idx = (((ah / 2) * aw + aw / 2) * 4) as usize;
        assert_eq!(a_px[center_idx + 3], 255);

        let c_px = cancelled.pixels_mut();
        assert_eq!(c_px[3], 0);

        let cur_px = cursor.pixels_mut();
        assert_eq!(cur_px[3], 0);
        // Check that Google Blue pixels exist around the highlighted cursor.
        let blue_hits = cur_px
            .chunks_exact(4)
            .filter(|p| p[3] > 180 && p[0] > 180 && p[2] < 100)
            .count();
        assert!(blue_hits > 100, "expected Google Blue cursor pixels, got {blue_hits}");

        if let Ok(out_path) = std::env::var("WIN_AGENT_WRITE_OVERLAY_PREVIEW") {
            if !out_path.trim().is_empty() {
                save_preview_sheet(&out_path, &active, &cancelled, &cursor);
            }
        }
    }
}
