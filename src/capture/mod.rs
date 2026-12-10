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
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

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

pub trait CaptureSource {
    /// Waits up to `timeout` for a new frame and copies it into the texture.
    fn acquire(&mut self, timeout: Duration) -> Result<Acquired>;

    /// The texture holding the most recent frame (BGRA, GPU only).
    #[allow(dead_code, reason = "consumed by the encoder in phase 2")]
    fn texture(&self) -> &ID3D11Texture2D;

    /// Current capture size in pixels.
    fn size(&self) -> (u32, u32);
}
