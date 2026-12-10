//! Small helpers around COM and Media Foundation.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, VARIANT_BOOL};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSample, MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::GUID;

/// Keeps COM initialized on the current thread.
pub struct ComGuard {
    owned: bool,
}

impl ComGuard {
    /// Multithreaded apartment: used by worker threads (capture, audio, MF).
    pub fn mta() -> Result<Self> {
        Self::init(COINIT_MULTITHREADED.0 as u32)
    }

    /// Single-threaded apartment: used by the UI thread (shell dialogs).
    pub fn sta() -> Result<Self> {
        Self::init(COINIT_APARTMENTTHREADED.0 as u32)
    }

    fn init(flags: u32) -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, windows::Win32::System::Com::COINIT(flags as i32)) };
        if hr == RPC_E_CHANGED_MODE {
            // Already initialized with another model; usable but not ours.
            return Ok(Self { owned: false });
        }
        hr.ok().context("CoInitializeEx failed")?;
        Ok(Self { owned: true })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owned {
            unsafe { CoUninitialize() };
        }
    }
}

/// Keeps Media Foundation started (reference counted by the OS).
pub struct MfGuard(());

impl MfGuard {
    pub fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup failed")?;
        Ok(Self(()))
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

pub fn variant_u32(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

pub fn variant_bool(value: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL(if value { -1 } else { 0 }),
                },
            }),
        },
    }
}

/// Packs two 32-bit values the way MFSetAttributeSize / MFSetAttributeRatio do.
pub fn set_pair(attrs: &IMFAttributes, key: &GUID, high: u32, low: u32) -> Result<()> {
    let value = (u64::from(high) << 32) | u64::from(low);
    unsafe { attrs.SetUINT64(key, value) }.context("IMFAttributes::SetUINT64 failed")
}

/// Copies the payload of a sample into a byte vector.
pub fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .context("ConvertToContiguousBuffer failed")?;
    let mut data = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }
        .context("IMFMediaBuffer::Lock failed")?;
    let bytes = if data.is_null() || len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec()
    };
    unsafe { buffer.Unlock() }.context("IMFMediaBuffer::Unlock failed")?;
    Ok(bytes)
}
