//! DXGI Desktop Duplication of one monitor: the OS hands over a new desktop
//! image only when something on that monitor changed, with the rectangles
//! that changed ("dirty") and the ones that moved. That is the active
//! stream's source (D5: video while a task runs) and its change signal.
//!
//! Why Desktop Duplication and not Windows Graphics Capture (Sentinel
//! b2c9d764 asked for duplication, WGC only if it fails): duplication works
//! on whole monitors, which is what LiteHands perceives; it reports dirty and
//! move rectangles, which WGC does not (WGC only says "a frame arrived"); and
//! it draws no yellow capture border. It does fail in two known places, and
//! both are handled where they happen: a per-monitor-DPI-aware process gets
//! `DXGI_ERROR_UNSUPPORTED` from `DuplicateOutput`, so `DuplicateOutput1` is
//! tried first; the duplication is lost on a mode change, the secure desktop
//! (UAC) or a full-screen exclusive app, and is opened again.
//!
//! Only the changed rectangles are copied off the GPU, into one staging
//! texture that persists: after the first full copy it always holds the
//! whole current desktop, so the grid (`grid`) can recompute any cell a
//! change touches from it.

use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use crate::grid::SrcRect;
use crate::monitors::Monitor;

/// What one wait for the desktop gave.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// Nothing changed within the wait.
    Quiet,
    /// Only the mouse pointer moved; the picture did not change.
    PointerOnly,
    /// The picture changed in `rects` (source pixels). `frames` desktop
    /// updates were folded into this one.
    Changed { rects: Vec<SrcRect>, frames: u32 },
}

/// Why a wait failed.
#[derive(Debug)]
pub enum Lost {
    /// The duplication must be opened again (mode change, secure desktop).
    Reopen(String),
    /// Anything else.
    Failed(String),
}

pub struct Duplication {
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// The staging texture holds a whole desktop image.
    primed: bool,
    /// Metadata buffer; u32 so the rect structs in it are aligned.
    meta: Vec<u32>,
    // Kept alive for the duplication's lifetime.
    _device: ID3D11Device,
}

fn hr(what: &str, e: windows::core::Error) -> String {
    format!("{what}: {e} ({:#010x})", e.code().0 as u32)
}

impl Duplication {
    /// Duplicate the output that shows `monitor` (matched by its desktop
    /// rectangle), on the adapter that drives it.
    pub fn open(monitor: &Monitor) -> Result<Duplication, String> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| hr("CreateDXGIFactory1", e))?;
            let mut ai = 0;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                ai += 1;
                let mut oi = 0;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    oi += 1;
                    let desc = output.GetDesc().map_err(|e| hr("IDXGIOutput::GetDesc", e))?;
                    let r = desc.DesktopCoordinates;
                    let same = r.left == monitor.left
                        && r.top == monitor.top
                        && (r.right - r.left) as u32 == monitor.width
                        && (r.bottom - r.top) as u32 == monitor.height;
                    if !same {
                        continue;
                    }
                    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                        return Err(format!("monitor {} is rotated; the stream reads unrotated monitors only", monitor.id));
                    }
                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                    .map_err(|e| hr("D3D11CreateDevice", e))?;
                    let device = device.ok_or("D3D11CreateDevice gave no device")?;
                    let context = context.ok_or("D3D11CreateDevice gave no context")?;
                    // DuplicateOutput1 first: DuplicateOutput refuses a
                    // per-monitor-DPI-aware process (this one is).
                    let dupl = match output.cast::<IDXGIOutput5>() {
                        Ok(o5) => o5.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]),
                        Err(_) => output.cast::<IDXGIOutput1>().and_then(|o1| o1.DuplicateOutput(&device)),
                    }
                    .map_err(|e| hr(&format!("DuplicateOutput (monitor {})", monitor.id), e))?;
                    let mode = dupl.GetDesc().ModeDesc;
                    if (mode.Width, mode.Height) != (monitor.width, monitor.height) {
                        return Err(format!(
                            "monitor {} duplicates at {}x{}, not its {}x{}",
                            monitor.id, mode.Width, mode.Height, monitor.width, monitor.height
                        ));
                    }
                    let tex = D3D11_TEXTURE2D_DESC {
                        Width: mode.Width,
                        Height: mode.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging: Option<ID3D11Texture2D> = None;
                    device.CreateTexture2D(&tex, None, Some(&mut staging)).map_err(|e| hr("CreateTexture2D", e))?;
                    return Ok(Duplication {
                        context,
                        dupl,
                        staging: staging.ok_or("CreateTexture2D gave no texture")?,
                        width: mode.Width,
                        height: mode.Height,
                        primed: false,
                        meta: Vec::new(),
                        _device: device,
                    });
                }
            }
            Err(format!("no display output shows monitor {} at ({}, {})", monitor.id, monitor.left, monitor.top))
        }
    }

    /// Wait up to `timeout_ms` for the desktop to change. On a change, the
    /// changed rectangles are copied into the staging texture and `read`
    /// gets the whole current desktop (BGRA, `pitch` bytes per row) and the
    /// rectangles. The first change after opening is the whole monitor.
    pub fn next(&mut self, timeout_ms: u32, read: impl FnOnce(&[u8], usize, &[SrcRect])) -> Result<Next, Lost> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        if let Err(e) = unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            return match e.code() {
                c if c == DXGI_ERROR_WAIT_TIMEOUT => Ok(Next::Quiet),
                c if c == DXGI_ERROR_ACCESS_LOST => Err(Lost::Reopen(hr("AcquireNextFrame", e))),
                _ => Err(Lost::Failed(hr("AcquireNextFrame", e))),
            };
        }
        // Every path from here releases the frame.
        let result = self.take(&info, resource, read);
        unsafe {
            let _ = self.dupl.ReleaseFrame();
        }
        result
    }

    fn take(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
        read: impl FnOnce(&[u8], usize, &[SrcRect]),
    ) -> Result<Next, Lost> {
        if info.LastPresentTime == 0 {
            return Ok(Next::PointerOnly);
        }
        let frame: ID3D11Texture2D = resource
            .ok_or_else(|| Lost::Failed("AcquireNextFrame gave no image".into()))?
            .cast()
            .map_err(|e| Lost::Failed(hr("desktop image as a texture", e)))?;
        let whole = SrcRect { x0: 0, y0: 0, x1: self.width, y1: self.height };
        let rects = if self.primed { self.changed_rects(info).unwrap_or_else(|| vec![whole]) } else { vec![whole] };
        unsafe {
            if rects == [whole] {
                self.context.CopyResource(&self.staging, &frame);
            } else {
                for r in &rects {
                    let b = D3D11_BOX { left: r.x0, top: r.y0, front: 0, right: r.x1, bottom: r.y1, back: 1 };
                    self.context.CopySubresourceRegion(&self.staging, 0, r.x0, r.y0, 0, &frame, 0, Some(&b));
                }
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| Lost::Failed(hr("Map", e)))?;
            let pitch = mapped.RowPitch as usize;
            let len = pitch * (self.height as usize - 1) + self.width as usize * 4;
            let pixels = std::slice::from_raw_parts(mapped.pData as *const u8, len);
            read(pixels, pitch, &rects);
            self.context.Unmap(&self.staging, 0);
        }
        self.primed = true;
        Ok(Next::Changed { rects, frames: info.AccumulatedFrames })
    }

    /// The moved and dirty rectangles of the acquired frame, clipped to the
    /// monitor. `None` when the OS gave none (then the whole monitor counts).
    fn changed_rects(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Option<Vec<SrcRect>> {
        let size = info.TotalMetadataBufferSize as usize;
        if size == 0 {
            return None;
        }
        self.meta.resize(size.div_ceil(4), 0);
        let size = self.meta.len() * 4;
        let mut out = Vec::new();
        unsafe {
            let mut used = 0u32;
            let moves = self.meta.as_mut_ptr() as *mut DXGI_OUTDUPL_MOVE_RECT;
            self.dupl.GetFrameMoveRects(size as u32, moves, &mut used).ok()?;
            let n = used as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
            for i in 0..n {
                out.push((*moves.add(i)).DestinationRect);
            }
            let dirty = self.meta.as_mut_ptr() as *mut RECT;
            self.dupl.GetFrameDirtyRects(size as u32, dirty, &mut used).ok()?;
            let n = used as usize / std::mem::size_of::<RECT>();
            for i in 0..n {
                out.push(*dirty.add(i));
            }
        }
        let clipped: Vec<SrcRect> = out
            .into_iter()
            .filter_map(|r| {
                let x0 = r.left.clamp(0, self.width as i32) as u32;
                let y0 = r.top.clamp(0, self.height as i32) as u32;
                let x1 = r.right.clamp(0, self.width as i32) as u32;
                let y1 = r.bottom.clamp(0, self.height as i32) as u32;
                (x1 > x0 && y1 > y0).then_some(SrcRect { x0, y0, x1, y1 })
            })
            .collect();
        (!clipped.is_empty()).then_some(clipped)
    }
}
