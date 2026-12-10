//! DXGI Desktop Duplication backend.
//!
//! Unlike WGC it never draws a border on Windows 10. Desktop Duplication
//! does not include the mouse cursor in the image, so it is composited here
//! with GDI onto a separate texture (the clean desktop copy is kept, so the
//! cursor can move without a new desktop frame).

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, IDXGISurface1,
};
use windows::Win32::Graphics::Gdi::DeleteObject;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON,
    ICONINFO,
};
use windows::core::Interface;

use super::{Acquired, CaptureSource};
use crate::d3d::{self, MonitorTarget};

#[derive(Clone, Copy, PartialEq, Eq)]
struct CursorState {
    handle: isize,
    x: i32,
    y: i32,
}

pub struct DxgiCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    origin: (i32, i32),
    /// Clean copy of the desktop.
    desktop: ID3D11Texture2D,
    /// Desktop plus cursor (only used when the cursor is captured).
    composed: Option<ID3D11Texture2D>,
    has_desktop: bool,
    cursor: Option<CursorState>,
    hotspots: HashMap<isize, (i32, i32)>,
    width: u32,
    height: u32,
}

impl DxgiCapture {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &MonitorTarget,
        capture_cursor: bool,
    ) -> Result<Self> {
        let output: IDXGIOutput1 = target
            .output
            .cast::<IDXGIOutput>()?
            .cast()
            .context("output does not support IDXGIOutput1")?;
        let duplication = duplicate(&output, device)?;
        let (width, height) = duplication_size(&duplication);
        let desktop = d3d::create_bgra_texture(device, width, height, false)?;
        let composed = if capture_cursor {
            Some(d3d::create_bgra_texture(device, width, height, true)?)
        } else {
            None
        };

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            output,
            duplication: Some(duplication),
            origin: target.origin,
            desktop,
            composed,
            has_desktop: false,
            cursor: None,
            hotspots: HashMap::new(),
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
            self.desktop = d3d::create_bgra_texture(&self.device, width, height, false)?;
            if self.composed.is_some() {
                self.composed = Some(d3d::create_bgra_texture(&self.device, width, height, true)?);
            }
            self.width = width;
            self.height = height;
            self.has_desktop = false;
        }
        self.duplication = Some(duplication);
        Ok(true)
    }

    fn acquire_desktop(&mut self, timeout: Duration) -> Result<Acquired> {
        let Some(duplication) = self.duplication.clone() else {
            if self.try_recreate()? {
                return Ok(Acquired::Reset);
            }
            std::thread::sleep(timeout);
            return Ok(Acquired::NoChange);
        };

        // Poll instead of passing the timeout: AcquireNextFrame holds the
        // multithread-protected device lock while it waits, which would
        // block the hardware encoder that shares the device.
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { duplication.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                std::thread::sleep(timeout);
                return Ok(Acquired::NoChange);
            }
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
            unsafe { self.context.CopyResource(&self.desktop, &source) };
            self.has_desktop = true;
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

    fn current_cursor(&self) -> Option<CursorState> {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetCursorInfo(&mut info) }.ok()?;
        if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
            return None;
        }
        let POINT { x, y } = info.ptScreenPos;
        Some(CursorState {
            handle: info.hCursor.0 as isize,
            x: x - self.origin.0,
            y: y - self.origin.1,
        })
    }

    fn hotspot(&mut self, handle: isize) -> (i32, i32) {
        if let Some(&spot) = self.hotspots.get(&handle) {
            return spot;
        }
        let mut info = ICONINFO::default();
        let spot = if unsafe { GetIconInfo(HICON(handle as _), &mut info) }.is_ok() {
            unsafe {
                if !info.hbmMask.is_invalid() {
                    let _ = DeleteObject(info.hbmMask.into());
                }
                if !info.hbmColor.is_invalid() {
                    let _ = DeleteObject(info.hbmColor.into());
                }
            }
            (info.xHotspot as i32, info.yHotspot as i32)
        } else {
            (0, 0)
        };
        if self.hotspots.len() > 64 {
            self.hotspots.clear();
        }
        self.hotspots.insert(handle, spot);
        spot
    }

    /// Rebuilds the composed texture: clean desktop plus cursor.
    fn compose(&mut self, cursor: Option<CursorState>) -> Result<()> {
        let Some(composed) = self.composed.clone() else {
            return Ok(());
        };
        unsafe { self.context.CopyResource(&composed, &self.desktop) };
        let Some(cursor) = cursor else { return Ok(()) };

        let (hx, hy) = self.hotspot(cursor.handle);
        let surface: IDXGISurface1 = composed.cast().context("texture is not IDXGISurface1")?;
        let hdc = unsafe { surface.GetDC(false) }.context("IDXGISurface1::GetDC failed")?;
        let draw = unsafe {
            DrawIconEx(
                hdc,
                cursor.x - hx,
                cursor.y - hy,
                HICON(HCURSOR(cursor.handle as _).0),
                0,
                0,
                0,
                None,
                DI_NORMAL,
            )
        };
        unsafe { surface.ReleaseDC(None) }.context("IDXGISurface1::ReleaseDC failed")?;
        // Some cursors can fail to draw; that only affects this frame.
        let _ = draw;
        Ok(())
    }
}

impl CaptureSource for DxgiCapture {
    fn acquire(&mut self, timeout: Duration) -> Result<Acquired> {
        let result = self.acquire_desktop(timeout)?;
        if result == Acquired::Reset || self.composed.is_none() {
            return Ok(result);
        }
        if !self.has_desktop {
            return Ok(Acquired::NoChange);
        }

        let cursor = self.current_cursor();
        let cursor_changed = cursor != self.cursor;
        if result == Acquired::NewFrame || cursor_changed {
            self.cursor = cursor;
            self.compose(cursor)?;
            return Ok(Acquired::NewFrame);
        }
        Ok(Acquired::NoChange)
    }

    fn texture(&self) -> &ID3D11Texture2D {
        self.composed.as_ref().unwrap_or(&self.desktop)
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
