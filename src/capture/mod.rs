//! Screen capture backends.
//!
//! Every backend copies each new desktop image into a texture it owns, so
//! the rest of the pipeline never holds on to capture-owned surfaces (which
//! would stall the capture API). The texture stays on the GPU.

pub mod dxgi;
pub mod wgc;

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Result;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsIconic, IsWindow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Windows Graphics Capture (Windows 10 1903+).
    Wgc,
    /// DXGI Desktop Duplication (Windows 8+).
    Dxgi,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Backend::Wgc => f.write_str("wgc"),
            Backend::Dxgi => f.write_str("dxgi"),
        }
    }
}

impl FromStr for Backend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "wgc" => Ok(Backend::Wgc),
            "dxgi" => Ok(Backend::Dxgi),
            other => Err(format!(
                "unknown capture backend '{other}' (expected wgc or dxgi)"
            )),
        }
    }
}

/// Outcome of a single acquisition attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acquired {
    /// A new desktop image was copied into the backend texture.
    NewFrame,
    /// Nothing changed on screen before the timeout expired.
    NoChange,
    /// The source was reset (resolution change, mode switch, access lost).
    /// The texture may have been recreated with a different size.
    Reset,
}

/// The client area of `hwnd` in screen coordinates, or None when the
/// window is gone or minimized.
pub fn window_client_rect(hwnd: HWND) -> Option<RECT> {
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return None;
    }
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) }.ok()?;
    let mut origin = POINT::default();
    if !unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
        return None;
    }
    let rect = RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + rect.right,
        bottom: origin.y + rect.bottom,
    };
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// Intersects a screen rectangle with a monitor and makes it relative to
/// the monitor's top-left corner. None if they do not overlap.
pub fn clip_to_monitor(rect: RECT, origin: (i32, i32), size: (u32, u32)) -> Option<RECT> {
    let clipped = RECT {
        left: (rect.left - origin.0).max(0),
        top: (rect.top - origin.1).max(0),
        right: (rect.right - origin.0).min(size.0 as i32),
        bottom: (rect.bottom - origin.1).min(size.1 as i32),
    };
    (clipped.right - clipped.left >= 16 && clipped.bottom - clipped.top >= 16).then_some(clipped)
}

pub trait CaptureSource {
    /// Waits up to `timeout` for a new frame and copies it into the texture.
    fn acquire(&mut self, timeout: Duration) -> Result<Acquired>;

    /// The texture holding the most recent frame (BGRA, GPU only).
    #[allow(dead_code, reason = "consumed by the encoder in phase 2")]
    fn texture(&self) -> &ID3D11Texture2D;

    /// Current capture size in pixels.
    fn size(&self) -> (u32, u32);
}
