//! DXGI Desktop Duplication backend.
//!
//! Unlike WGC it never draws a border on Windows 10, but it does not include
//! the mouse cursor in the image (it has to be composited separately) and
//! only captures whole monitors.

use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use super::{Acquired, CaptureSource};
use crate::d3d;

pub struct DxgiCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

impl DxgiCapture {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        output: &IDXGIOutput,
    ) -> Result<Self> {
        let output: IDXGIOutput1 = output
            .cast()
            .context("output does not support IDXGIOutput1")?;
        let duplication = duplicate(&output, device)?;
        let (width, height) = duplication_size(&duplication);
        let texture = d3d::create_bgra_texture(device, width, height)?;

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            output,
            duplication: Some(duplication),
            texture,
            width,
            height,
        })
    }

    /// Recreates the duplication after it was lost (mode change, secure
    /// desktop, fullscreen switch). Returns false if it is not possible yet.
    fn try_recreate(&mut self) -> Result<bool> {
        self.duplication = None;
        let duplication = match duplicate(&self.output, &self.device) {
            Ok(duplication) => duplication,
            // Typical while the secure desktop (UAC, lock screen) is shown.
            Err(_) => return Ok(false),
        };
        let (width, height) = duplication_size(&duplication);
        if (width, height) != (self.width, self.height) {
            self.texture = d3d::create_bgra_texture(&self.device, width, height)?;
            self.width = width;
            self.height = height;
        }
        self.duplication = Some(duplication);
        Ok(true)
    }
}

impl CaptureSource for DxgiCapture {
    fn acquire(&mut self, timeout: Duration) -> Result<Acquired> {
        let Some(duplication) = self.duplication.clone() else {
            if self.try_recreate()? {
                return Ok(Acquired::Reset);
            }
            std::thread::sleep(timeout);
            return Ok(Acquired::NoChange);
        };

        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquired::NoChange),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.try_recreate()?;
                return Ok(Acquired::Reset);
            }
            Err(e) => return Err(e).context("AcquireNextFrame failed"),
        }

        let result = (|| -> Result<Acquired> {
            // LastPresentTime == 0 means only the mouse moved.
            if info.LastPresentTime == 0 {
                return Ok(Acquired::NoChange);
            }
            let resource = resource.context("AcquireNextFrame returned no resource")?;
            let source: ID3D11Texture2D = resource
                .cast()
                .context("desktop resource is not a texture")?;
            unsafe { self.context.CopyResource(&self.texture, &source) };
            Ok(Acquired::NewFrame)
        })();

        match unsafe { duplication.ReleaseFrame() } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.try_recreate()?;
                return Ok(Acquired::Reset);
            }
            Err(e) => return Err(e).context("ReleaseFrame failed"),
        }

        result
    }

    fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

fn duplicate(output: &IDXGIOutput1, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    unsafe { output.DuplicateOutput(device) }.context("DuplicateOutput failed")
}

fn duplication_size(duplication: &IDXGIOutputDuplication) -> (u32, u32) {
    let desc = unsafe { duplication.GetDesc() };
    (desc.ModeDesc.Width.max(1), desc.ModeDesc.Height.max(1))
}
