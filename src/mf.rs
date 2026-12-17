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

/// Finds and activates the first synchronous MFT of `category` that turns
/// `input` into `output` (subtypes of `major`).
pub fn find_transform(
    category: GUID,
    major: GUID,
    input: GUID,
    output: GUID,
) -> Result<windows::Win32::Media::MediaFoundation::IMFTransform> {
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
        MFTEnumEx,
    };
    use windows::Win32::System::Com::CoTaskMemFree;

    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: input,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: output,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            category,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut array,
            &mut count,
        )
    }
    .context("MFTEnumEx failed")?;
    let mut activates = Vec::new();
    if !array.is_null() {
        for i in 0..count as usize {
            if let Some(activate) = unsafe { std::ptr::read(array.add(i)) } {
                activates.push(activate);
            }
        }
        unsafe { CoTaskMemFree(Some(array as *const _)) };
    }
    let Some(first) = activates.first() else {
        anyhow::bail!("no codec found");
    };
    unsafe { first.ActivateObject() }.context("cannot activate the codec")
}

/// Drives a synchronous MFT whose input and output types are set: one
/// buffer in, any number of buffers out.
pub struct SyncTransform {
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    /// Subtype to keep when the codec changes its output format.
    output_subtype: GUID,
    output_size: u32,
}

impl SyncTransform {
    pub fn start(
        mft: windows::Win32::Media::MediaFoundation::IMFTransform,
        output_subtype: GUID,
    ) -> Result<Self> {
        use windows::Win32::Media::MediaFoundation::{
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        };
        let info = unsafe { mft.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo failed")?;
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(Self {
            mft,
            output_subtype,
            output_size: info.cbSize.max(1 << 16),
        })
    }

    pub fn transform(&self) -> &windows::Win32::Media::MediaFoundation::IMFTransform {
        &self.mft
    }

    pub fn push(
        &mut self,
        data: &[u8],
        time: i64,
        duration: i64,
        out: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::{
            MF_E_NOTACCEPTING, MFCreateMemoryBuffer, MFCreateSample,
        };
        let buffer = unsafe { MFCreateMemoryBuffer(data.len().max(1) as u32) }?;
        let mut ptr = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut ptr, None, None) }?;
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len()) };
        unsafe {
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
        }
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
        }
        match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(out)?;
                unsafe { self.mft.ProcessInput(0, &sample, 0) }
                    .context("ProcessInput failed after draining")?;
            }
            Err(e) => return Err(e).context("ProcessInput failed"),
        }
        self.drain(out)
    }

    /// Flushes what the codec still holds.
    pub fn finish(&mut self, out: &mut Vec<Vec<u8>>) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::{
            MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
        };
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            self.mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                .context("drain failed")?;
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut Vec<Vec<u8>>) -> Result<()> {
        use windows::Win32::Media::MediaFoundation::{
            MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_SUBTYPE,
            MFCreateMemoryBuffer, MFCreateSample, MFT_OUTPUT_DATA_BUFFER,
        };
        loop {
            let sample = unsafe { MFCreateSample() }?;
            let buffer = unsafe { MFCreateMemoryBuffer(self.output_size) }?;
            unsafe { sample.AddBuffer(&buffer) }?;
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(sample)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = unsafe { self.mft.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // Take the codec's new format, with the same subtype.
                    let mut chosen = None;
                    for i in 0.. {
                        let Ok(t) = (unsafe { self.mft.GetOutputAvailableType(0, i) }) else {
                            break;
                        };
                        if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(self.output_subtype) {
                            chosen = Some(t);
                            break;
                        }
                    }
                    let t = chosen.context("the codec no longer offers the output format")?;
                    unsafe { self.mft.SetOutputType(0, &t, 0) }
                        .context("SetOutputType after a format change failed")?;
                    let info = unsafe { self.mft.GetOutputStreamInfo(0) }?;
                    self.output_size = self.output_size.max(info.cbSize);
                    continue;
                }
                Err(e) => return Err(e).context("ProcessOutput failed"),
            }
            if let Some(sample) = sample {
                out.push(sample_bytes(&sample)?);
            }
        }
    }
}
