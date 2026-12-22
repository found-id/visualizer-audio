//! GPU screen capture (DXGI Desktop Duplication) for the backdrop blur.
//!
//! The desktop picture is cropped and shrunk on the GPU; only a thumbnail is read back. That makes a
//! capture cheap enough to follow the refresh rate of the monitor, which a GDI copy never manages.

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;

use super::win::RectI;

struct Thumb {
    w: u32,
    h: u32,
    level: u32,
    /// Crop of the desktop with its mip chain; mips are exact 2x2 averages.
    crop: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    /// CPU-readable copy of the requested mip level.
    staging: ID3D11Texture2D,
}

pub struct Duplicator {
    ctx: ID3D11DeviceContext,
    device: ID3D11Device,
    dup: IDXGIOutputDuplication,
    pub monitor: RectI,
    frame: Option<ID3D11Texture2D>,
    thumb: Option<Thumb>,
}

pub enum Next {
    Fresh,
    Unchanged,
    /// Display mode, GPU or desktop changed: create a new duplicator.
    Lost,
}

impl Duplicator {
    /// Opens the monitor showing the given screen point, on the GPU that drives it.
    pub fn open(x: i32, y: i32) -> Option<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            for adapter in (0..).map_while(|i| factory.EnumAdapters1(i).ok()) {
                for output in (0..).map_while(|i| adapter.EnumOutputs(i).ok()) {
                    let desc = output.GetDesc().ok()?;
                    let r = desc.DesktopCoordinates;
                    let rotated = [DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270]
                        .contains(&desc.Rotation);
                    if rotated || x < r.left || x >= r.right || y < r.top || y >= r.bottom {
                        continue;
                    }
                    let (mut device, mut ctx) = (None, None);
                    let made = D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut ctx),
                    );
                    if made.is_err() {
                        continue;
                    }
                    let (device, ctx) = (device?, ctx?);
                    let Ok(dup) = output.cast::<IDXGIOutput1>().and_then(|o| o.DuplicateOutput(&device)) else {
                        continue;
                    };
                    let monitor = RectI { left: r.left, top: r.top, right: r.right, bottom: r.bottom };
                    return Some(Self { ctx, device, dup, monitor, frame: None, thumb: None });
                }
            }
            None
        }
    }

    /// Waits for the desktop to change.
    pub fn next(&mut self, timeout_ms: u32) -> Next {
        unsafe {
            if self.frame.take().is_some() && self.dup.ReleaseFrame().is_err() {
                return Next::Lost;
            }
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Next::Unchanged,
                Err(_) => return Next::Lost,
            }
            self.frame = res.and_then(|r| r.cast().ok());
            // A moving mouse pointer alone does not present a new picture.
            if info.LastPresentTime == 0 {
                Next::Unchanged
            } else {
                Next::Fresh
            }
        }
    }

    pub fn has_frame(&self) -> bool {
        self.frame.is_some()
    }

    fn thumb(&mut self, w: u32, h: u32, level: u32) -> Option<&Thumb> {
        if !self.thumb.as_ref().is_some_and(|t| (t.w, t.h, t.level) == (w, h, level)) {
            self.thumb = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: level + 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
            };
            let small = D3D11_TEXTURE2D_DESC {
                Width: w >> level,
                Height: h >> level,
                MipLevels: 1,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let (mut crop, mut staging, mut view) = (None, None, None);
            unsafe {
                self.device.CreateTexture2D(&desc, None, Some(&mut crop)).ok()?;
                self.device.CreateTexture2D(&small, None, Some(&mut staging)).ok()?;
                self.device.CreateShaderResourceView(crop.as_ref()?, None, Some(&mut view)).ok()?;
            }
            self.thumb = Some(Thumb { w, h, level, crop: crop?, view: view?, staging: staging? });
        }
        self.thumb.as_ref()
    }

    /// Hands the current picture of `r` (screen pixels, multiple of 8), shrunk by 2^level, to `f` as
    /// BGRA bytes plus stride.
    pub fn read<T>(&mut self, r: RectI, level: u32, f: impl FnOnce(&[u8], usize) -> T) -> Option<T> {
        let frame = self.frame.clone()?;
        let (ctx, m) = (self.ctx.clone(), self.monitor);
        let t = self.thumb(r.w() as u32, r.h() as u32, level)?;
        let src = D3D11_BOX {
            left: (r.left - m.left) as u32,
            top: (r.top - m.top) as u32,
            front: 0,
            right: (r.right - m.left) as u32,
            bottom: (r.bottom - m.top) as u32,
            back: 1,
        };
        unsafe {
            ctx.CopySubresourceRegion(&t.crop, 0, 0, 0, 0, &frame, 0, Some(&src));
            ctx.GenerateMips(&t.view);
            ctx.CopySubresourceRegion(&t.staging, 0, 0, 0, 0, &t.crop, level, None);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&t.staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).ok()?;
            let stride = map.RowPitch as usize;
            let bytes = std::slice::from_raw_parts(map.pData as *const u8, stride * (t.h >> level) as usize);
            let out = f(bytes, stride);
            ctx.Unmap(&t.staging, 0);
            Some(out)
        }
    }
}
