//! Primary monitor capture via DXGI Desktop Duplication into an I420 buffer.
use crate::h264::I420;
use anyhow::{Context, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_USAGE_DEFAULT, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIDevice,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

pub struct Capturer {
    pub device: ID3D11Device,
    frame: ID3D11Texture2D,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    pub width: usize,
    pub height: usize,
}

impl Capturer {
    pub fn new() -> Result<Self> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let device = device.context("no D3D11 device")?;
            let context = context.context("no D3D11 context")?;

            let dxgi_device: IDXGIDevice = device.cast()?;
            let adapter = dxgi_device.GetAdapter()?;
            let output: IDXGIOutput1 = adapter.EnumOutputs(0).context("EnumOutputs(0)")?.cast()?;
            let dup = output.DuplicateOutput(&device).context("DuplicateOutput (another app may be duplicating)")?;
            let desc = dup.GetDesc();
            let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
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
            device.CreateTexture2D(&tex_desc, None, Some(&mut staging))?;
            let staging = staging.context("no staging texture")?;
            let mut gdesc = tex_desc;
            gdesc.Usage = D3D11_USAGE_DEFAULT;
            gdesc.BindFlags = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
            gdesc.CPUAccessFlags = 0;
            let mut frame: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&gdesc, None, Some(&mut frame))?;
            let frame = frame.context("no frame texture")?;

            Ok(Self { device, frame, context, dup, staging, width: width as usize, height: height as usize })
        }
    }

    /// Bench helper: overwrites the GPU frame with moving test content.
    pub fn fill_test(&self, n: u32) -> Vec<u8> {
        let (w, h) = (self.width, self.height);
        let mut buf = vec![0u8; w * h * 4];
        let mut s = n.wrapping_mul(2654435761).wrapping_add(1);
        for y in 0..h {
            for x in 0..w {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                let p = (y * w + x) * 4;
                let v = ((x as u32 + n * 7) / 6 + y as u32 / 4) as u8;
                buf[p] = v;
                buf[p + 1] = v.wrapping_mul(2) ^ ((s >> 28) as u8);
                buf[p + 2] = (x as u32 / 8 + n) as u8;
                buf[p + 3] = 255;
            }
        }
        unsafe {
            self.context.UpdateSubresource(&self.frame, 0, None, buf.as_ptr().cast(), (w * 4) as u32, 0);
        }
        buf
    }

    pub fn frame(&self) -> &ID3D11Texture2D {
        &self.frame
    }

    /// Like `capture`, but keeps the image on the GPU in `frame()`.
    pub fn capture_gpu(&mut self, timeout_ms: u32) -> Result<bool> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => anyhow::bail!("desktop duplication access lost"),
                Err(e) => return Err(e.into()),
            }
            let updated = info.LastPresentTime != 0;
            if updated {
                if let Some(res) = res {
                    let tex: ID3D11Texture2D = res.cast()?;
                    self.context.CopyResource(&self.frame, &tex);
                }
            }
            self.dup.ReleaseFrame()?;
            Ok(updated)
        }
    }

    /// Waits up to `timeout_ms` for a new desktop image and converts it into `yuv`.
    /// Returns Ok(true) if `yuv` was updated. Err means the capturer must be recreated.
    pub fn capture(&mut self, timeout_ms: u32, yuv: &mut I420) -> Result<bool> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => anyhow::bail!("desktop duplication access lost"),
                Err(e) => return Err(e.into()),
            }
            // LastPresentTime == 0: only the mouse moved, no new image.
            let updated = info.LastPresentTime != 0;
            if updated {
                if let Some(res) = res {
                    let tex: ID3D11Texture2D = res.cast()?;
                    self.context.CopyResource(&self.staging, &tex);
                }
            }
            self.dup.ReleaseFrame()?;
            if !updated {
                return Ok(false);
            }

            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let pitch = map.RowPitch as usize;
            let bytes = std::slice::from_raw_parts(map.pData as *const u8, pitch * self.height);
            yuv.fill_from_bgra(bytes, pitch);
            self.context.Unmap(&self.staging, 0);
            Ok(true)
        }
    }
}
