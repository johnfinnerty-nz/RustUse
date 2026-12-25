use crate::capture::gdi::RawBgraFrame;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use win_agent_proto::RectI32;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::core::Interface;

struct ActiveDupl {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    last_frame: Option<(Arc<Vec<u8>>, u32, u32)>,
    last_dirty_rects: Vec<RectI32>,
    last_used: Instant,
}

struct DxgiReq {
    hmonitor: isize,
    virtual_rect: RectI32,
    reply: Sender<Result<(RawBgraFrame, Vec<RectI32>), String>>,
}

struct DxgiWorkerInner {
    tx: Option<Sender<DxgiReq>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DxgiWorkerInner {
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
pub struct DxgiCaptureManager {
    inner: Arc<DxgiWorkerInner>,
}

impl DxgiCaptureManager {
    pub fn new(idle_release_secs: u64) -> Self {
        let (tx, rx) = mpsc::channel::<DxgiReq>();
        let ttl = Duration::from_secs(idle_release_secs.max(3));
        let handle = std::thread::Builder::new()
            .name("win-agent-dxgi-worker".to_string())
            .spawn(move || run_dxgi_worker(rx, ttl))
            .expect("failed to spawn DXGI worker");
        Self {
            inner: Arc::new(DxgiWorkerInner {
                tx: Some(tx),
                handle: Some(handle),
            }),
        }
    }

    pub fn capture_monitor(
        &self,
        hmonitor: isize,
        virtual_rect: RectI32,
    ) -> Result<(RawBgraFrame, Vec<RectI32>), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .as_ref()
            .ok_or_else(|| "DXGI worker closed".to_string())?
            .send(DxgiReq {
                hmonitor,
                virtual_rect,
                reply: reply_tx,
            })
            .map_err(|_| "DXGI worker closed".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "DXGI worker dropped response".to_string())?
    }
}

fn run_dxgi_worker(rx: mpsc::Receiver<DxgiReq>, ttl: Duration) {
    let mut sessions: HashMap<isize, ActiveDupl> = HashMap::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(req) => {
                let res = capture_monitor_on_worker(&mut sessions, req.hmonitor, req.virtual_rect);
                let _ = req.reply.send(res);
                sessions.retain(|_, s| s.last_used.elapsed() < ttl);
            }
            Err(RecvTimeoutError::Timeout) => {
                sessions.retain(|_, s| s.last_used.elapsed() < ttl);
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn create_dupl_for_monitor(target_hmon: isize) -> Result<ActiveDupl, String> {
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            adapter_idx += 1;
            let mut out_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(out_idx) {
                out_idx += 1;
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if desc.Monitor != HMONITOR(target_hmon as *mut _) {
                    continue;
                }
                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| format!("IDXGIOutput1 cast failed: {e}"))?;

                let levels = [D3D_FEATURE_LEVEL_11_0];
                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                let base_adapter: windows::Win32::Graphics::Dxgi::IDXGIAdapter = adapter
                    .cast::<IDXGIAdapter1>()
                    .and_then(|a| a.cast())
                    .map_err(|e| format!("IDXGIAdapter cast failed: {e}"))?;

                D3D11CreateDevice(
                    &base_adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice(adapter) failed: {e}"))?;

                let dev = device.ok_or_else(|| "DXGI D3D11 device null".to_string())?;
                let ctx = context.ok_or_else(|| "DXGI D3D11 context null".to_string())?;
                let dupl = output1
                    .DuplicateOutput(&dev)
                    .map_err(|e| format!("DuplicateOutput failed (possible hybrid GPU limit): {e}"))?;

                return Ok(ActiveDupl {
                    device: dev,
                    context: ctx,
                    dupl,
                    staging: None,
                    last_frame: None,
                    last_dirty_rects: Vec::new(),
                    last_used: Instant::now(),
                });
            }
        }
        Err(format!("No DXGI output matched HMONITOR {target_hmon:#x}"))
    }
}

fn capture_monitor_on_worker(
    sessions: &mut HashMap<isize, ActiveDupl>,
    hmonitor: isize,
    virtual_rect: RectI32,
) -> Result<(RawBgraFrame, Vec<RectI32>), String> {
    if !sessions.contains_key(&hmonitor) {
        let created = create_dupl_for_monitor(hmonitor)?;
        sessions.insert(hmonitor, created);
    }

    let sess = sessions.get_mut(&hmonitor).unwrap();
    sess.last_used = Instant::now();

    match grab_dupl_frame(sess, virtual_rect) {
        Ok(res) => Ok(res),
        Err(err) => {
            sessions.remove(&hmonitor);
            let mut fresh = create_dupl_for_monitor(hmonitor)?;
            let retry = grab_dupl_frame(&mut fresh, virtual_rect);
            if retry.is_ok() {
                sessions.insert(hmonitor, fresh);
            }
            retry.map_err(|e| format!("{err}; retry failed: {e}"))
        }
    }
}

fn grab_dupl_frame(
    sess: &mut ActiveDupl,
    virtual_rect: RectI32,
) -> Result<(RawBgraFrame, Vec<RectI32>), String> {
    unsafe {
        let timeout_ms = if sess.last_frame.is_none() { 150 } else { 0 };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        match sess.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if let Some((ref bytes, w, h)) = sess.last_frame {
                    return Ok((
                        RawBgraFrame {
                            bgra: Arc::clone(bytes),
                            width: w,
                            height: h,
                            virtual_rect,
                            backend: "dxgi",
                        },
                        Vec::new(),
                    ));
                }
                return Err("DXGI AcquireNextFrame timed out on initial capture".to_string());
            }
            Err(e) => return Err(format!("AcquireNextFrame failed: {e}")),
        }

        // Read compositor dirty rectangles before releasing frame
        let mut dirty_rects = Vec::new();
        if info.TotalMetadataBufferSize > 0 {
            let max_rects = (info.TotalMetadataBufferSize as usize / std::mem::size_of::<RECT>()).max(4);
            let mut rect_buf = vec![RECT::default(); max_rects];
            let mut req_bytes = 0u32;
            if sess
                .dupl
                .GetFrameDirtyRects(
                    (rect_buf.len() * std::mem::size_of::<RECT>()) as u32,
                    rect_buf.as_mut_ptr(),
                    &mut req_bytes,
                )
                .is_ok()
            {
                let count = req_bytes as usize / std::mem::size_of::<RECT>();
                for r in rect_buf.iter().take(count) {
                    dirty_rects.push(RectI32::new(r.left, r.top, r.right, r.bottom));
                }
            }
        }

        let res_result = (|| -> Result<(Vec<u8>, u32, u32), String> {
            let res_obj = resource.ok_or_else(|| "DXGI desktop resource was null".to_string())?;
            let src_tex: ID3D11Texture2D = res_obj
                .cast()
                .map_err(|e| format!("ID3D11Texture2D cast failed: {e}"))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            src_tex.GetDesc(&mut desc);

            let needs_staging = match &sess.staging {
                Some((sw, sh, _)) => *sw != desc.Width || *sh != desc.Height,
                None => true,
            };
            if needs_staging {
                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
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
                let mut st_tex: Option<ID3D11Texture2D> = None;
                sess.device
                    .CreateTexture2D(&st_desc, None, Some(&mut st_tex))
                    .map_err(|e| format!("CreateTexture2D(DXGI staging) failed: {e}"))?;
                sess.staging = Some((desc.Width, desc.Height, st_tex.unwrap()));
            }

            let st_tex = &sess.staging.as_ref().unwrap().2;
            sess.context.CopyResource(st_tex, &src_tex);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            sess.context
                .Map(st_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("DXGI D3D11 Map failed: {e}"))?;

            let row_bytes = (desc.Width as usize) * 4;
            let pitch = mapped.RowPitch as usize;
            let mut bgra = vec![0u8; row_bytes * (desc.Height as usize)];
            let base = mapped.pData as *const u8;
            for r in 0..(desc.Height as usize) {
                let src_slice = std::slice::from_raw_parts(base.add(r * pitch), row_bytes);
                let dst_off = r * row_bytes;
                bgra[dst_off..dst_off + row_bytes].copy_from_slice(src_slice);
            }
            sess.context.Unmap(st_tex, 0);
            Ok((bgra, desc.Width, desc.Height))
        })();

        let _ = sess.dupl.ReleaseFrame();

        let (bgra, w, h) = res_result?;
        let shared_bgra = Arc::new(bgra);
        sess.last_frame = Some((Arc::clone(&shared_bgra), w, h));
        sess.last_dirty_rects = dirty_rects.clone();

        Ok((
            RawBgraFrame {
                bgra: shared_bgra,
                width: w,
                height: h,
                virtual_rect,
                backend: "dxgi",
            },
            dirty_rects,
        ))
    }
}
