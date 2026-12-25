use crate::capture::gdi::RawBgraFrame;
use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use win_agent_proto::RectI32;
use windows::Foundation::TypedEventHandler;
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
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::Interface;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WgcTarget {
    Window(isize),
    Monitor(isize),
}

struct SharedD3d {
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
}

struct ActiveWgcSession {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    arrived_signal: Arc<(Mutex<u64>, Condvar)>,
    last_frame: Option<(Arc<Vec<u8>>, u32, u32)>,
    last_used: Instant,
}

impl Drop for ActiveWgcSession {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

enum WgcCommand {
    Warmup,
    Capture(WgcRequest),
}

struct WgcRequest {
    target: WgcTarget,
    virtual_rect: RectI32,
    reply: Sender<Result<RawBgraFrame, String>>,
}

#[derive(Clone)]
pub struct WgcCaptureManager {
    tx: Sender<WgcCommand>,
}

impl WgcCaptureManager {
    pub fn new(idle_release_secs: u64) -> Self {
        let (tx, rx) = mpsc::channel::<WgcCommand>();
        let ttl = Duration::from_secs(idle_release_secs.max(3));

        std::thread::Builder::new()
            .name("win-agent-wgc-worker".to_string())
            .spawn(move || run_wgc_worker(rx, ttl))
            .expect("failed to spawn WGC worker thread");

        Self { tx }
    }

    pub fn warmup(&self) {
        let _ = self.tx.send(WgcCommand::Warmup);
    }

    pub fn capture_target(
        &self,
        target: WgcTarget,
        virtual_rect: RectI32,
    ) -> Result<RawBgraFrame, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WgcCommand::Capture(WgcRequest {
                target,
                virtual_rect,
                reply: reply_tx,
            }))
            .map_err(|_| "WGC worker channel closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "WGC worker dropped response".to_string())?
    }
}

fn run_wgc_worker(rx: mpsc::Receiver<WgcCommand>, ttl: Duration) {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let mut shared_d3d: Option<SharedD3d> = None;
    let mut sessions: HashMap<WgcTarget, ActiveWgcSession> = HashMap::new();

    loop {
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(WgcCommand::Warmup) => {
                if shared_d3d.is_none() {
                    if let Ok((d3d_device, d3d_context, winrt_device)) = create_d3d11_devices() {
                        shared_d3d = Some(SharedD3d {
                            d3d_device,
                            d3d_context,
                            winrt_device,
                        });
                    }
                }
            }
            Ok(WgcCommand::Capture(req)) => {
                if shared_d3d.is_none() {
                    match create_d3d11_devices() {
                        Ok((d3d_device, d3d_context, winrt_device)) => {
                            shared_d3d = Some(SharedD3d {
                                d3d_device,
                                d3d_context,
                                winrt_device,
                            });
                        }
                        Err(e) => {
                            let _ = req.reply.send(Err(e));
                            continue;
                        }
                    }
                }
                let d3d = shared_d3d.as_ref().unwrap();
                let res = capture_on_worker(d3d, &mut sessions, req.target, req.virtual_rect);
                let _ = req.reply.send(res);
                sessions.retain(|_, sess| sess.last_used.elapsed() < ttl);
            }
            Err(RecvTimeoutError::Timeout) => {
                sessions.retain(|_, sess| sess.last_used.elapsed() < ttl);
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn capture_on_worker(
    d3d: &SharedD3d,
    map: &mut HashMap<WgcTarget, ActiveWgcSession>,
    target: WgcTarget,
    virtual_rect: RectI32,
) -> Result<RawBgraFrame, String> {
    if !map.contains_key(&target) {
        let created = create_wgc_session(d3d, target)?;
        map.insert(target, created);
    }

    let sess = map.get_mut(&target).unwrap();
    sess.last_used = Instant::now();

    match grab_latest_from_session(d3d, sess, virtual_rect) {
        Ok(frame) => Ok(frame),
        Err(err) => {
            map.remove(&target);
            let mut fresh = create_wgc_session(d3d, target)?;
            let res = grab_latest_from_session(d3d, &mut fresh, virtual_rect);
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

    let arrived_signal = Arc::new((Mutex::new(0u64), Condvar::new()));
    let sig_clone = Arc::clone(&arrived_signal);
    pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
        let (lock, cvar) = &*sig_clone;
        if let Ok(mut c) = lock.lock() {
            *c += 1;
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
        pool_size: size,
        staging: None,
        arrived_signal,
        last_frame: None,
        last_used: Instant::now(),
    })
}

fn grab_latest_from_session(
    d3d: &SharedD3d,
    sess: &mut ActiveWgcSession,
    virtual_rect: RectI32,
) -> Result<RawBgraFrame, String> {
    let mut latest = None;
    while let Ok(f) = sess.pool.TryGetNextFrame() {
        if let Some(prev) = latest.replace(f) {
            let _ = prev.Close();
        }
    }

    if latest.is_none() {
        if let Some((ref bytes, w, h)) = sess.last_frame {
            return Ok(RawBgraFrame {
                bgra: Arc::clone(bytes),
                width: w,
                height: h,
                virtual_rect,
                backend: "wgc",
            });
        }

        let (lock, cvar) = &*sess.arrived_signal;
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut guard = lock.lock().map_err(|_| "WGC signal mutex poisoned".to_string())?;
        while latest.is_none() {
            if let Ok(f) = sess.pool.TryGetNextFrame() {
                latest = Some(f);
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (ng, _) = cvar
                .wait_timeout(guard, (deadline - now).min(Duration::from_millis(25)))
                .map_err(|_| "WGC condvar wait failed".to_string())?;
            guard = ng;
        }
    }

    let frame = latest.ok_or_else(|| "WGC timed out waiting for initial DWM frame".to_string())?;
    let content_size = frame
        .ContentSize()
        .map_err(|e| format!("frame.ContentSize failed: {e}"))?;
    if content_size.Width <= 0 || content_size.Height <= 0 {
        return Err("WGC frame ContentSize is empty".to_string());
    }

    if content_size.Width != sess.pool_size.Width || content_size.Height != sess.pool_size.Height {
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

    let needs_new_staging = match &sess.staging {
        Some((sw, sh, _)) => *sw != tex_desc.Width || *sh != tex_desc.Height,
        None => true,
    };

    if needs_new_staging {
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: tex_desc.Width,
            Height: tex_desc.Height,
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
        sess.staging = Some((tex_desc.Width, tex_desc.Height, staging_tex.unwrap()));
    }

    let staging_tex = &sess.staging.as_ref().unwrap().2;
    let out_row_bytes = (copy_w as usize) * 4;
    let mut bgra = vec![0u8; out_row_bytes * (copy_h as usize)];

    unsafe {
        d3d.d3d_context.CopyResource(staging_tex, &src_tex);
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

    let _ = frame.Close();
    let shared_bgra = Arc::new(bgra);
    sess.last_frame = Some((Arc::clone(&shared_bgra), copy_w, copy_h));

    Ok(RawBgraFrame {
        bgra: shared_bgra,
        width: copy_w,
        height: copy_h,
        virtual_rect,
        backend: "wgc",
    })
}
