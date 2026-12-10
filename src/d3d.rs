//! Direct3D 11 device creation and monitor/adapter discovery.

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_RESOURCE_MISC_GDI_COMPATIBLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::core::Interface;

/// A D3D11 device plus its immediate context.
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub feature_level: D3D_FEATURE_LEVEL,
}

/// A monitor together with the adapter and DXGI output that drive it.
#[derive(Clone)]
pub struct MonitorTarget {
    pub hmonitor: HMONITOR,
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput,
    pub adapter_name: String,
    /// GDI device name such as `\\.\DISPLAY1`. Stable across sessions.
    pub output_name: String,
    /// Top-left corner on the virtual desktop.
    pub origin: (i32, i32),
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl MonitorTarget {
    /// Human readable label for menus and logs.
    pub fn label(&self) -> String {
        let short = self.output_name.trim_start_matches(r"\\.\");
        let primary = if self.primary { ", primary" } else { "" };
        format!("{short} ({}x{}{primary})", self.width, self.height)
    }
}

/// Returns the handle of the primary monitor.
pub fn primary_monitor() -> HMONITOR {
    // The primary monitor always contains the origin of the virtual desktop.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// Lists every monitor attached to a hardware adapter.
pub fn list_monitors() -> Result<Vec<MonitorTarget>> {
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1 failed")?;
    let primary = primary_monitor();
    let mut monitors = Vec::new();

    let mut adapter_index = 0;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e).context("EnumAdapters1 failed"),
        };
        adapter_index += 1;
        let adapter_desc =
            unsafe { adapter.GetDesc1() }.context("IDXGIAdapter1::GetDesc1 failed")?;

        let mut output_index = 0;
        loop {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e).context("EnumOutputs failed"),
            };
            output_index += 1;

            let desc = unsafe { output.GetDesc() }.context("IDXGIOutput::GetDesc failed")?;
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let rect = desc.DesktopCoordinates;
            monitors.push(MonitorTarget {
                hmonitor: desc.Monitor,
                adapter: adapter.clone(),
                output,
                adapter_name: wide_to_string(&adapter_desc.Description),
                output_name: wide_to_string(&desc.DeviceName),
                origin: (rect.left, rect.top),
                width: (rect.right - rect.left).unsigned_abs(),
                height: (rect.bottom - rect.top).unsigned_abs(),
                primary: desc.Monitor == primary,
            });
        }
    }
    Ok(monitors)
}

/// Finds a monitor by GDI device name; falls back to the primary monitor
/// when `name` is empty or no longer connected.
///
/// The D3D device must be created on the returned adapter: Desktop
/// Duplication fails otherwise, and for WGC it avoids a cross-adapter copy.
pub fn find_monitor(name: &str) -> Result<MonitorTarget> {
    let monitors = list_monitors()?;
    if !name.is_empty() {
        if let Some(found) = monitors
            .iter()
            .find(|m| m.output_name.eq_ignore_ascii_case(name))
        {
            return Ok(found.clone());
        }
    }
    monitors
        .into_iter()
        .find(|m| m.primary)
        .ok_or_else(|| anyhow!("no monitor attached to a hardware adapter was found"))
}

/// Creates a hardware D3D11 device on `adapter`.
///
/// BGRA support is required by Windows Graphics Capture; video support is
/// needed for the GPU color converter and the hardware encoder. The device
/// is multithread-protected because Media Foundation uses it from its own
/// threads.
pub fn create_device(adapter: &IDXGIAdapter1) -> Result<Gpu> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

    let with_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let gpu = match try_create_device(adapter, with_video, &levels) {
        Ok(gpu) => gpu,
        Err(first) => try_create_device(adapter, D3D11_CREATE_DEVICE_BGRA_SUPPORT, &levels)
            .with_context(|| format!("D3D11CreateDevice failed (with video support: {first:#})"))?,
    };

    let multithread: ID3D11Multithread = gpu
        .device
        .cast()
        .context("device does not expose ID3D11Multithread")?;
    // The return value is the previous state, not an error code.
    let _ = unsafe { multithread.SetMultithreadProtected(true) };

    Ok(gpu)
}

fn try_create_device(
    adapter: &IDXGIAdapter1,
    flags: D3D11_CREATE_DEVICE_FLAG,
    levels: &[D3D_FEATURE_LEVEL],
) -> Result<Gpu> {
    let mut device = None;
    let mut context = None;
    let mut feature_level = D3D_FEATURE_LEVEL::default();
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )
    }?;
    Ok(Gpu {
        device: device.context("D3D11CreateDevice returned no device")?,
        context: context.context("D3D11CreateDevice returned no context")?,
        feature_level,
    })
}

/// Creates a BGRA texture usable as a copy destination, video processor
/// input and render target. `gdi_compatible` allows drawing on it with GDI
/// (used to composite the mouse cursor).
pub fn create_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    gdi_compatible: bool,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: if gdi_compatible {
            D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32
        } else {
            0
        },
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .with_context(|| format!("CreateTexture2D {width}x{height} failed"))?;
    texture.context("CreateTexture2D returned no texture")
}

pub fn feature_level_name(level: D3D_FEATURE_LEVEL) -> &'static str {
    match level {
        D3D_FEATURE_LEVEL_11_1 => "11_1",
        D3D_FEATURE_LEVEL_11_0 => "11_0",
        _ => "unknown",
    }
}

fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}
