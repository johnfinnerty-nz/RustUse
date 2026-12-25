use crate::capture::gdi::RawBgraFrame;
use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use win_agent_proto::RectI32;
use windows::Foundation::{EventRegistrationToken, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::Interface;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WgcTarget {
    Window(isize),
    Monitor(isize),
}

struct SharedD3d {
    // Drop WinRT wrapper and immediate context before releasing the D3D11 device.
    winrt_device: IDirect3DDevice,
    d3d_context: ID3D11DeviceContext,
    d3d_device: ID3D11Device,
}

struct ActiveWgcSession {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_arrived_token: EventRegistrationToken,
    pool_size: SizeInt32,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    sub_staging: Option<(u32, u32, ID3D11Texture2D)>,
    last_gpu_tex: Option<(u32, u32, ID3D11Texture2D)>,
    gpu_content_size: (u32, u32),
    gpu_captured_at_mutation: u64,
    arrived_signal: Arc<(Mutex<(u64, Option<Instant>)>, Condvar)>,
    last_frame: Option<(Arc<Vec<u8>>, u32, u32)>,
    last_frame_mutation: u64,
    last_used: Instant,
}

impl Drop for ActiveWgcSession {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

enum WgcCommand {
    Warmup,
    Capture(WgcRequest),
    CaptureSubRect(WgcSubRectRequest),
}

struct WgcRequest {
    target: WgcTarget,
    virtual_rect: RectI32,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
    reply: Sender<Result<RawBgraFrame, String>>,
}

struct WgcSubRectRequest {
    target: WgcTarget,
    local_rect: RectI32,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
    reply: Sender<Result<(Vec<u8>, u32, u32), String>>,
}

struct WgcWorkerInner {
    tx: Option<Sender<WgcCommand>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WgcWorkerInner {
    fn drop(&mut self) {
        let _ = self.tx.take();
        if let Some(h) = self.handle.take() {
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }
}

#[derive(Clone)]
pub struct WgcCaptureManager {
    inner: Arc<WgcWorkerInner>,
}

impl WgcCaptureManager {
    pub fn new(idle_release_secs: u64) -> Self {
        let (tx, rx) = mpsc::channel::<WgcCommand>();
        let ttl = Duration::from_secs(idle_release_secs.max(3));

        let handle = std::thread::Builder::new()
            .name("win-agent-wgc-worker".to_string())
            .spawn(move || run_wgc_worker(rx, ttl))
            .expect("failed to spawn WGC worker thread");

        Self {
            inner: Arc::new(WgcWorkerInner {
                tx: Some(tx),
                handle: Some(handle),
            }),
        }
    }

    pub fn warmup(&self) {
        if let Some(ref tx) = self.inner.tx {
            let _ = tx.send(WgcCommand::Warmup);
        }
    }

    pub fn capture_target_fresh(
        &self,
        target: WgcTarget,
        virtual_rect: RectI32,
        min_mutation_seq: u64,
        last_mutation_at: Option<Instant>,
    ) -> Result<RawBgraFrame, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| "WGC worker channel closed".to_string())?
            .send(WgcCommand::Capture(WgcRequest {
                target,
                virtual_rect,
                min_mutation_seq,
                last_mutation_at,
                reply: reply_tx,
            }))
            .map_err(|_| "WGC worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "WGC worker dropped response".to_string())?
    }

    pub fn capture_subrect_fresh(
        &self,
        target: WgcTarget,
        local_rect: RectI32,
        min_mutation_seq: u64,
        last_mutation_at: Option<Instant>,
    ) -> Result<(Vec<u8>, u32, u32), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| "WGC worker channel closed".to_string())?
            .send(WgcCommand::CaptureSubRect(WgcSubRectRequest {
                target,
                local_rect,
                min_mutation_seq,
                last_mutation_at,
                reply: reply_tx,
            }))
            .map_err(|_| "WGC worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "WGC worker dropped response".to_string())?
    }
}

fn ensure_shared_d3d(shared_d3d: &mut Option<SharedD3d>) -> Result<&SharedD3d, String> {
    if shared_d3d.is_none() {
        let (d3d_device, d3d_context, winrt_device) = create_d3d11_devices()?;
        *shared_d3d = Some(SharedD3d {
            winrt_device,
            d3d_context,
            d3d_device,
        });
    }
    Ok(shared_d3d.as_ref().unwrap())
}

fn run_wgc_worker(rx: mpsc::Receiver<WgcCommand>, ttl: Duration) {
    let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() };
    {
        let mut shared_d3d: Option<SharedD3d> = None;
        let mut sessions: HashMap<WgcTarget, ActiveWgcSession> = HashMap::new();

        loop {
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(WgcCommand::Warmup) => {
                    let _ = ensure_shared_d3d(&mut shared_d3d);
                }
                Ok(WgcCommand::Capture(req)) => {
                    let res = ensure_shared_d3d(&mut shared_d3d).and_then(|d3d| {
                        capture_on_worker(
                            d3d,
                            &mut sessions,
                            req.target,
                            req.virtual_rect,
                            req.min_mutation_seq,
                            req.last_mutation_at,
                        )
                    });
                    let _ = req.reply.send(res);
                    sessions.retain(|_, sess| sess.last_used.elapsed() < ttl);
                }
                Ok(WgcCommand::CaptureSubRect(req)) => {
                    let res = ensure_shared_d3d(&mut shared_d3d).and_then(|d3d| {
                        capture_subrect_on_worker(
                            d3d,
                            &mut sessions,
                            req.target,
                            req.local_rect,
                            req.min_mutation_seq,
                            req.last_mutation_at,
                        )
                    });
                    let _ = req.reply.send(res);
                    sessions.retain(|_, sess| sess.last_used.elapsed() < ttl);
                }
                Err(RecvTimeoutError::Timeout) => {
                    sessions.retain(|_, sess| sess.last_used.elapsed() < ttl);
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(sessions);
        drop(shared_d3d);
    }
    if ro_ok {
        unsafe {
            RoUninitialize();
        }
    }
}

fn capture_on_worker(
    d3d: &SharedD3d,
    map: &mut HashMap<WgcTarget, ActiveWgcSession>,
    target: WgcTarget,
    virtual_rect: RectI32,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
) -> Result<RawBgraFrame, String> {
    if !map.contains_key(&target) {
        let created = create_wgc_session(d3d, target)?;
        map.insert(target, created);
    }

    let sess = map.get_mut(&target).unwrap();
    sess.last_used = Instant::now();

    match grab_latest_from_session(d3d, sess, virtual_rect, min_mutation_seq, last_mutation_at) {
        Ok(frame) => Ok(frame),
        Err(err) => {
            map.remove(&target);
            let mut fresh = create_wgc_session(d3d, target)?;
            let res = grab_latest_from_session(
                d3d,
                &mut fresh,
                virtual_rect,
                min_mutation_seq,
                last_mutation_at,
            );
            if res.is_ok() {
                map.insert(target, fresh);
            }
            res.map_err(|e| format!("{err}; retry failed: {e}"))
        }
    }
}

fn capture_subrect_on_worker(
    d3d: &SharedD3d,
    map: &mut HashMap<WgcTarget, ActiveWgcSession>,
    target: WgcTarget,
    local_rect: RectI32,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
) -> Result<(Vec<u8>, u32, u32), String> {
    if !map.contains_key(&target) {
        let created = create_wgc_session(d3d, target)?;
        map.insert(target, created);
    }

    let sess = map.get_mut(&target).unwrap();
    sess.last_used = Instant::now();

    match grab_subrect_from_session(d3d, sess, local_rect, min_mutation_seq, last_mutation_at) {
        Ok(res) => Ok(res),
        Err(err) => {
            map.remove(&target);
            let mut fresh = create_wgc_session(d3d, target)?;
            let res = grab_subrect_from_session(
                d3d,
                &mut fresh,
                local_rect,
                min_mutation_seq,
                last_mutation_at,
            );
            if res.is_ok() {
                map.insert(target, fresh);
            }
            res.map_err(|e| format!("{err}; retry failed: {e}"))
        }
    }
}

fn create_d3d11_devices() -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice), String> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_0];

        let hr = D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        );

        if hr.is_err() {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
        }

        let d3d_device = device.ok_or_else(|| "D3D11 device was null".to_string())?;
        let d3d_context = context.ok_or_else(|| "D3D11 context was null".to_string())?;
        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| format!("IDXGIDevice cast failed: {e}"))?;
        let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| format!("IDirect3DDevice cast failed: {e}"))?;

        Ok((d3d_device, d3d_context, winrt_device))
    }
}

fn create_capture_item(target: WgcTarget) -> Result<GraphicsCaptureItem, String> {
    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
    unsafe {
        match target {
            WgcTarget::Window(raw) => interop
                .CreateForWindow::<_, GraphicsCaptureItem>(HWND(raw as *mut _))
                .map_err(|e| format!("CreateForWindow({raw:#x}) failed: {e}")),
            WgcTarget::Monitor(raw) => interop
                .CreateForMonitor::<_, GraphicsCaptureItem>(HMONITOR(raw as *mut _))
                .map_err(|e| format!("CreateForMonitor({raw:#x}) failed: {e}")),
        }
    }
}

fn create_wgc_session(d3d: &SharedD3d, target: WgcTarget) -> Result<ActiveWgcSession, String> {
    let item = create_capture_item(target)?;
    let size = item.Size().map_err(|e| format!("item.Size() failed: {e}"))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("Target capture item has 0x0 size (likely minimized)".to_string());
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &d3d.winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|e| format!("CreateFreeThreaded failed: {e}"))?;

    let arrived_signal = Arc::new((Mutex::new((0u64, None::<Instant>)), Condvar::new()));
    let sig_clone = Arc::clone(&arrived_signal);
    let frame_arrived_token = pool
        .FrameArrived(&TypedEventHandler::new(move |_, _| {
            let (lock, cvar) = &*sig_clone;
            if let Ok(mut st) = lock.lock() {
                st.0 += 1;
                st.1 = Some(Instant::now());
                cvar.notify_all();
            }
            Ok(())
        }))
        .map_err(|e| format!("FrameArrived registration failed: {e}"))?;

    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;

    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(true);

    session
        .StartCapture()
        .map_err(|e| format!("StartCapture failed: {e}"))?;

    Ok(ActiveWgcSession {
        _item: item,
        pool,
        session,
        frame_arrived_token,
        pool_size: size,
        staging: None,
        sub_staging: None,
        last_gpu_tex: None,
        gpu_content_size: (0, 0),
        gpu_captured_at_mutation: 0,
        arrived_signal,
        last_frame: None,
        last_frame_mutation: 0,
        last_used: Instant::now(),
    })
}

fn ensure_fresh_gpu_frame(
    d3d: &SharedD3d,
    sess: &mut ActiveWgcSession,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
) -> Result<(), String> {
    let mut latest = None;
    while let Ok(f) = sess.pool.TryGetNextFrame() {
        if let Some(prev) = latest.replace(f) {
            let _ = prev.Close();
        }
    }

    let is_arrived_fresh = |arrived_at: Option<Instant>| -> bool {
        match (arrived_at, last_mutation_at) {
            (Some(a), Some(m)) => a >= m,
            (Some(_), None) => true,
            _ => false,
        }
    };

    let wait_budget = if sess.last_gpu_tex.is_none() && latest.is_none() {
        Some(Duration::from_millis(250))
    } else if min_mutation_seq > sess.gpu_captured_at_mutation {
        let arrived_at = sess.arrived_signal.0.lock().ok().and_then(|s| s.1);
        if latest.is_some() && is_arrived_fresh(arrived_at) {
            None
        } else {
            Some(Duration::from_millis(120))
        }
    } else {
        None
    };

    if let Some(budget) = wait_budget {
        let (lock, cvar) = &*sess.arrived_signal;
        let deadline = Instant::now() + budget;
        let mut guard = lock
            .lock()
            .map_err(|_| "WGC signal mutex poisoned".to_string())?;
        loop {
            while let Ok(f) = sess.pool.TryGetNextFrame() {
                if let Some(prev) = latest.replace(f) {
                    let _ = prev.Close();
                }
            }
            if sess.last_gpu_tex.is_none() {
                if latest.is_some() {
                    break;
                }
            } else if latest.is_some() && is_arrived_fresh(guard.1) {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (ng, _) = cvar
                .wait_timeout(guard, (deadline - now).min(Duration::from_millis(20)))
                .map_err(|_| "WGC condvar wait failed".to_string())?;
            guard = ng;
        }
    }

    if let Some(frame) = latest {
        let content_size = frame
            .ContentSize()
            .map_err(|e| format!("frame.ContentSize failed: {e}"))?;
        if content_size.Width <= 0 || content_size.Height <= 0 {
            let _ = frame.Close();
            return Err("WGC frame ContentSize is empty".to_string());
        }

        if content_size.Width != sess.pool_size.Width
            || content_size.Height != sess.pool_size.Height
        {
            let _ = sess.pool.Recreate(
                &d3d.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            );
            sess.pool_size = content_size;
        }

        let surface = frame
            .Surface()
            .map_err(|e| format!("frame.Surface failed: {e}"))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| format!("IDirect3DDxgiInterfaceAccess cast failed: {e}"))?;
        let src_tex: ID3D11Texture2D = unsafe {
            access
                .GetInterface()
                .map_err(|e| format!("GetInterface(ID3D11Texture2D) failed: {e}"))?
        };

        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut tex_desc);
        }
        let copy_w = (content_size.Width as u32).min(tex_desc.Width).max(1);
        let copy_h = (content_size.Height as u32).min(tex_desc.Height).max(1);

        let needs_new_gpu = match &sess.last_gpu_tex {
            Some((gw, gh, _)) => *gw != tex_desc.Width || *gh != tex_desc.Height,
            None => true,
        };
        if needs_new_gpu {
            let gpu_desc = D3D11_TEXTURE2D_DESC {
                Width: tex_desc.Width,
                Height: tex_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: tex_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut gpu_tex: Option<ID3D11Texture2D> = None;
            unsafe {
                d3d.d3d_device
                    .CreateTexture2D(&gpu_desc, None, Some(&mut gpu_tex))
                    .map_err(|e| format!("CreateTexture2D(last_gpu_tex) failed: {e}"))?;
            }
            sess.last_gpu_tex = Some((tex_desc.Width, tex_desc.Height, gpu_tex.unwrap()));
        }

        let gpu_tex = &sess.last_gpu_tex.as_ref().unwrap().2;
        unsafe {
            d3d.d3d_context.CopyResource(gpu_tex, &src_tex);
        }
        let _ = frame.Close();

        sess.gpu_content_size = (copy_w, copy_h);
        sess.gpu_captured_at_mutation = sess.gpu_captured_at_mutation.max(min_mutation_seq);
        sess.last_frame = None;
        return Ok(());
    }

    if sess.last_gpu_tex.is_some() {
        // DWM delivered no new frame inside the bounded wait window; keep the cached GPU frame
        // and advance the watermark so consecutive reads do not stall again.
        sess.gpu_captured_at_mutation = sess.gpu_captured_at_mutation.max(min_mutation_seq);
        return Ok(());
    }

    Err("WGC timed out waiting for initial DWM frame".to_string())
}

fn grab_latest_from_session(
    d3d: &SharedD3d,
    sess: &mut ActiveWgcSession,
    virtual_rect: RectI32,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
) -> Result<RawBgraFrame, String> {
    ensure_fresh_gpu_frame(d3d, sess, min_mutation_seq, last_mutation_at)?;

    if let Some((ref bytes, w, h)) = sess.last_frame {
        if sess.last_frame_mutation >= sess.gpu_captured_at_mutation {
            return Ok(RawBgraFrame {
                bgra: Arc::clone(bytes),
                width: w,
                height: h,
                virtual_rect,
                backend: "wgc",
            });
        }
    }

    let (tex_w, tex_h, gpu_tex) = sess
        .last_gpu_tex
        .as_ref()
        .ok_or_else(|| "WGC GPU frame unavailable".to_string())?;
    let (copy_w, copy_h) = sess.gpu_content_size;

    let needs_new_staging = match &sess.staging {
        Some((sw, sh, _)) => *sw != *tex_w || *sh != *tex_h,
        None => true,
    };

    if needs_new_staging {
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: *tex_w,
            Height: *tex_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d.d3d_device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                .map_err(|e| format!("CreateTexture2D(staging) failed: {e}"))?;
        }
        sess.staging = Some((*tex_w, *tex_h, staging_tex.unwrap()));
    }

    let staging_tex = &sess.staging.as_ref().unwrap().2;
    let out_row_bytes = (copy_w as usize) * 4;
    let mut bgra = vec![0u8; out_row_bytes * (copy_h as usize)];

    unsafe {
        d3d.d3d_context.CopyResource(staging_tex, gpu_tex);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.d3d_context
            .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("D3D11 Map failed: {e}"))?;

        let pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData as *const u8;
        for row in 0..(copy_h as usize) {
            let src_row = std::slice::from_raw_parts(src_base.add(row * pitch), out_row_bytes);
            let dst_off = row * out_row_bytes;
            bgra[dst_off..dst_off + out_row_bytes].copy_from_slice(src_row);
        }
        d3d.d3d_context.Unmap(staging_tex, 0);
    }

    let shared_bgra = Arc::new(bgra);
    sess.last_frame = Some((Arc::clone(&shared_bgra), copy_w, copy_h));
    sess.last_frame_mutation = sess.gpu_captured_at_mutation;

    Ok(RawBgraFrame {
        bgra: shared_bgra,
        width: copy_w,
        height: copy_h,
        virtual_rect,
        backend: "wgc",
    })
}

fn grab_subrect_from_session(
    d3d: &SharedD3d,
    sess: &mut ActiveWgcSession,
    local_rect: RectI32,
    min_mutation_seq: u64,
    last_mutation_at: Option<Instant>,
) -> Result<(Vec<u8>, u32, u32), String> {
    ensure_fresh_gpu_frame(d3d, sess, min_mutation_seq, last_mutation_at)?;

    let (copy_w, copy_h) = sess.gpu_content_size;
    if copy_w == 0 || copy_h == 0 {
        return Err("WGC cached frame has empty size".to_string());
    }

    let bx0 = local_rect.left.clamp(0, (copy_w - 1) as i32) as u32;
    let by0 = local_rect.top.clamp(0, (copy_h - 1) as i32) as u32;
    let bx1 = local_rect.right.clamp((bx0 + 1) as i32, copy_w as i32) as u32;
    let by1 = local_rect.bottom.clamp((by0 + 1) as i32, copy_h as i32) as u32;
    let rw = (bx1 - bx0).max(1);
    let rh = (by1 - by0).max(1);
    let row_bytes = (rw as usize) * 4;

    // Fast path: slice directly from an already-fresh CPU frame with zero GPU work.
    if let Some((ref bytes, fw, fh)) = sess.last_frame {
        if sess.last_frame_mutation >= sess.gpu_captured_at_mutation
            && fw == copy_w
            && fh == copy_h
        {
            let mut out = vec![0u8; row_bytes * (rh as usize)];
            let full_stride = (fw as usize) * 4;
            for r in 0..(rh as usize) {
                let src_off = (by0 as usize + r) * full_stride + (bx0 as usize) * 4;
                let dst_off = r * row_bytes;
                if src_off + row_bytes <= bytes.len() {
                    out[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&bytes[src_off..src_off + row_bytes]);
                }
            }
            return Ok((out, rw, rh));
        }
    }

    let (_, _, gpu_tex) = sess
        .last_gpu_tex
        .as_ref()
        .ok_or_else(|| "WGC GPU frame unavailable".to_string())?;

    let needs_new_sub = match &sess.sub_staging {
        Some((sw, sh, _)) => {
            *sw < rw || *sh < rh || *sw > (rw * 4).max(256) || *sh > (rh * 4).max(256)
        }
        None => true,
    };
    if needs_new_sub {
        let alloc_w = rw.max(64);
        let alloc_h = rh.max(64);
        let sub_desc = D3D11_TEXTURE2D_DESC {
            Width: alloc_w,
            Height: alloc_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut sub_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d.d3d_device
                .CreateTexture2D(&sub_desc, None, Some(&mut sub_tex))
                .map_err(|e| format!("CreateTexture2D(sub_staging) failed: {e}"))?;
        }
        sess.sub_staging = Some((alloc_w, alloc_h, sub_tex.unwrap()));
    }

    let sub_tex = &sess.sub_staging.as_ref().unwrap().2;
    let src_box = D3D11_BOX {
        left: bx0,
        top: by0,
        front: 0,
        right: bx1,
        bottom: by1,
        back: 1,
    };
    let mut out = vec![0u8; row_bytes * (rh as usize)];

    unsafe {
        d3d.d3d_context
            .CopySubresourceRegion(sub_tex, 0, 0, 0, 0, gpu_tex, 0, Some(&src_box));
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.d3d_context
            .Map(sub_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("D3D11 Map(sub_staging) failed: {e}"))?;

        let pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData as *const u8;
        for row in 0..(rh as usize) {
            let src_row = std::slice::from_raw_parts(src_base.add(row * pitch), row_bytes);
            let dst_off = row * row_bytes;
            out[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
        }
        d3d.d3d_context.Unmap(sub_tex, 0);
    }

    Ok((out, rw, rh))
}
