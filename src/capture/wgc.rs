//! Windows Graphics Capture backend.

use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use super::{Acquired, CaptureSource};
use crate::d3d;

const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const POOL_BUFFERS: i32 = 2;

#[derive(Clone, Copy)]
pub enum WgcTarget {
    Monitor(HMONITOR),
    Window(HWND),
}

pub struct WgcOptions {
    pub capture_cursor: bool,
    /// Ask Windows to hide the yellow capture border. Only honored on
    /// Windows 11 / Server 2022 and later.
    pub hide_border: bool,
}

pub struct WgcCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_arrived_token: i64,
    frame_signal: Receiver<()>,
    pool_size: SizeInt32,
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    /// Warnings collected during setup, for the caller to report.
    pub warnings: Vec<String>,
}

impl WgcCapture {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: WgcTarget,
        options: &WgcOptions,
    ) -> Result<Self> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            bail!("Windows Graphics Capture is not supported on this system");
        }

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("cannot get IGraphicsCaptureItemInterop")?;
        let item: GraphicsCaptureItem = match target {
            WgcTarget::Monitor(hmonitor) => unsafe { interop.CreateForMonitor(hmonitor) }
                .context("GraphicsCaptureItem::CreateForMonitor failed")?,
            WgcTarget::Window(hwnd) => unsafe { interop.CreateForWindow(hwnd) }
                .context("GraphicsCaptureItem::CreateForWindow failed")?,
        };
        let pool_size = item.Size().context("GraphicsCaptureItem::Size failed")?;

        let dxgi_device: IDXGIDevice = device.cast().context("device is not an IDXGIDevice")?;
        let inspectable: IInspectable =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("WinRT device is not an IDirect3DDevice")?;

        // Free-threaded pool: FrameArrived fires on a system thread, so no
        // dispatcher queue or message loop is needed.
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            PIXEL_FORMAT,
            POOL_BUFFERS,
            pool_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        // Capacity 1: we only need to know that "something arrived".
        let (signal_tx, frame_signal): (SyncSender<()>, Receiver<()>) = sync_channel(1);
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                let _ = signal_tx.try_send(());
                Ok(())
            });
        let frame_arrived_token = pool
            .FrameArrived(&handler)
            .context("cannot subscribe to FrameArrived")?;

        let session = pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession failed")?;

        let mut warnings = Vec::new();
        if let Err(e) = session.SetIsCursorCaptureEnabled(options.capture_cursor) {
            warnings.push(format!("cannot change cursor capture: {e}"));
        }
        if options.hide_border
            && let Err(e) = session.SetIsBorderRequired(false)
        {
            warnings.push(format!(
                "cannot hide the capture border (requires Windows 11): {}",
                e.message()
            ));
        }

        let width = pool_size.Width.max(1) as u32;
        let height = pool_size.Height.max(1) as u32;
        let texture = d3d::create_bgra_texture(device, width, height, false)?;

        session.StartCapture().context("StartCapture failed")?;

        let mut capture = Self {
            device: device.clone(),
            context: context.clone(),
            winrt_device,
            _item: item,
            pool,
            session,
            frame_arrived_token,
            frame_signal,
            pool_size,
            texture,
            width,
            height,
            warnings,
        };
        capture.settle_size()?;
        Ok(capture)
    }

    /// The item size is only an estimate (a window's first frame usually
    /// differs by its invisible resize borders). Waits briefly for the first
    /// frames so the reported size is the real one before the pipeline is
    /// built around it.
    fn settle_size(&mut self) -> Result<()> {
        for _ in 0..3 {
            match self.acquire(Duration::from_millis(250))? {
                Acquired::Reset => continue,
                Acquired::NewFrame | Acquired::NoChange => break,
            }
        }
        Ok(())
    }

    /// Takes the newest pending frame, dropping older ones.
    fn latest_frame(&self) -> Option<Direct3D11CaptureFrame> {
        let mut latest = None;
        // TryGetNextFrame reports "no frame" as an error (null result).
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            if let Some(previous) = latest.replace(frame) {
                let _ = previous.Close();
            }
        }
        latest
    }

    fn process_frame(&mut self, frame: &Direct3D11CaptureFrame) -> Result<Acquired> {
        let content_size = frame.ContentSize().context("ContentSize failed")?;
        if content_size.Width != self.pool_size.Width
            || content_size.Height != self.pool_size.Height
        {
            // Monitor resolution changed: resize the pool and our texture.
            self.pool
                .Recreate(&self.winrt_device, PIXEL_FORMAT, POOL_BUFFERS, content_size)
                .context("frame pool Recreate failed")?;
            self.pool_size = content_size;
            self.width = content_size.Width.max(1) as u32;
            self.height = content_size.Height.max(1) as u32;
            self.texture = d3d::create_bgra_texture(&self.device, self.width, self.height, false)?;
            return Ok(Acquired::Reset);
        }

        let surface = frame.Surface().context("frame Surface failed")?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .context("surface is not IDirect3DDxgiInterfaceAccess")?;
        let source: ID3D11Texture2D =
            unsafe { access.GetInterface() }.context("surface has no ID3D11Texture2D")?;
        unsafe { self.context.CopyResource(&self.texture, &source) };
        Ok(Acquired::NewFrame)
    }
}

impl CaptureSource for WgcCapture {
    fn acquire(&mut self, timeout: Duration) -> Result<Acquired> {
        let frame = match self.latest_frame() {
            Some(frame) => frame,
            None => {
                match self.frame_signal.recv_timeout(timeout) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => return Ok(Acquired::NoChange),
                    Err(RecvTimeoutError::Disconnected) => {
                        bail!("capture frame pool was closed")
                    }
                }
                match self.latest_frame() {
                    Some(frame) => frame,
                    // The signal can be stale (frame already consumed).
                    None => return Ok(Acquired::NoChange),
                }
            }
        };

        let result = self.process_frame(&frame);
        // Return the buffer to the pool as soon as possible.
        let _ = frame.Close();
        result
    }

    fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
