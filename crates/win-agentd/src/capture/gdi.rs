use std::sync::Arc;
use win_agent_proto::{AgentError, ErrorCode, RectI32};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};

#[derive(Debug, Clone)]
pub struct RawBgraFrame {
    pub bgra: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub virtual_rect: RectI32,
    pub backend: &'static str,
}

pub fn capture_virtual_rect_gdi(rect: RectI32) -> Result<RawBgraFrame, AgentError> {
    let w = rect.width();
    let h = rect.height();
    if w <= 0 || h <= 0 {
        return Err(AgentError::new(
            ErrorCode::InvalidArgument,
            "Capture rectangle has zero or negative dimensions",
        ));
    }

    unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return Err(AgentError::new(ErrorCode::InternalError, "GetDC(NULL) failed"));
        }

        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return Err(AgentError::new(
                ErrorCode::InternalError,
                "CreateCompatibleDC failed",
            ));
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm_res = CreateDIBSection(
            screen_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            None,
            0,
        );

        let Ok(hbm) = hbm_res else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return Err(AgentError::new(
                ErrorCode::InternalError,
                "CreateDIBSection failed",
            ));
        };

        if hbm.is_invalid() || bits_ptr.is_null() {
            if !hbm.is_invalid() {
                let _ = DeleteObject(hbm);
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return Err(AgentError::new(
                ErrorCode::InternalError,
                "CreateDIBSection returned null buffer",
            ));
        }

        let old = SelectObject(mem_dc, hbm);
        let blt_res = BitBlt(
            mem_dc,
            0,
            0,
            w,
            h,
            screen_dc,
            rect.left,
            rect.top,
            SRCCOPY | CAPTUREBLT,
        );

        let byte_len = (w as usize) * (h as usize) * 4;
        let result = if blt_res.is_ok() {
            let src = std::slice::from_raw_parts(bits_ptr as *const u8, byte_len);
            let mut bgra = Vec::with_capacity(byte_len);
            bgra.extend_from_slice(src);
            Ok(RawBgraFrame {
                bgra: Arc::new(bgra),
                width: w as u32,
                height: h as u32,
                virtual_rect: rect,
                backend: "gdi",
            })
        } else {
            Err(AgentError::new(
                ErrorCode::InternalError,
                "GDI BitBlt screen capture failed",
            ))
        };

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(hbm);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        result
    }
}
