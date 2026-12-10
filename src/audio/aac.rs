//! AAC-LC encoding with the Media Foundation AAC encoder (synchronous MFT).

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Audio, MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::mf;

/// Bitrates supported by the Windows AAC encoder, in bits per second.
pub const SUPPORTED_BITRATES: [u32; 4] = [96_000, 128_000, 160_000, 192_000];

pub struct AacPacket {
    pub pts: i64,
    pub duration: i64,
    pub data: Vec<u8>,
}

pub struct AacEncoder {
    transform: IMFTransform,
    output_buffer_size: u32,
}

impl AacEncoder {
    pub fn new(sample_rate: u32, channels: u16, bitrate: u32) -> Result<Self> {
        let transform = create_transform()?;
        let bitrate = nearest_bitrate(bitrate);

        let input = unsafe { MFCreateMediaType() }?;
        unsafe {
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(channels) * 2)?;
            input.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                sample_rate * u32::from(channels) * 2,
            )?;
        }
        let output = unsafe { MFCreateMediaType() }?;
        unsafe {
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw AAC
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?; // AAC-LC
        }
        unsafe { transform.SetInputType(0, &input, 0) }.context("AAC SetInputType failed")?;
        unsafe { transform.SetOutputType(0, &output, 0) }.context("AAC SetOutputType failed")?;

        let info = unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(Self {
            transform,
            output_buffer_size: info.cbSize.max(8192),
        })
    }

    /// Encodes interleaved 16-bit PCM starting at `pts` (100 ns units).
    pub fn encode(
        &mut self,
        pcm: &[i16],
        pts: i64,
        duration: i64,
        out: &mut Vec<AacPacket>,
    ) -> Result<()> {
        let bytes = std::mem::size_of_val(pcm) as u32;
        let buffer = unsafe { MFCreateMemoryBuffer(bytes) }?;
        let mut data = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut data, None, None) }?;
        unsafe { std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, data, bytes as usize) };
        unsafe {
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes)?;
        }
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(duration)?;
        }

        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(out)?;
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .context("AAC ProcessInput failed after draining")?;
            }
            Err(e) => return Err(e).context("AAC ProcessInput failed"),
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut Vec<AacPacket>) -> Result<()> {
        loop {
            let sample = unsafe { MFCreateSample() }?;
            let buffer = unsafe { MFCreateMemoryBuffer(self.output_buffer_size) }?;
            unsafe { sample.AddBuffer(&buffer) }?;
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(sample)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => return Err(e).context("AAC ProcessOutput failed"),
            }
            let Some(sample) = sample else { continue };
            let data = mf::sample_bytes(&sample)?;
            if data.is_empty() {
                continue;
            }
            out.push(AacPacket {
                pts: unsafe { sample.GetSampleTime() }.unwrap_or(0),
                duration: unsafe { sample.GetSampleDuration() }.unwrap_or(0),
                data,
            });
        }
    }
}

fn create_transform() -> Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_PCM,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut array,
            &mut count,
        )
    }
    .context("MFTEnumEx (AAC) failed")?;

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
        bail!("no AAC encoder available (Media Feature Pack missing on Windows N?)");
    };
    unsafe { first.ActivateObject() }.context("cannot activate the AAC encoder")
}

pub fn nearest_bitrate(bitrate: u32) -> u32 {
    *SUPPORTED_BITRATES
        .iter()
        .min_by_key(|&&b| b.abs_diff(bitrate))
        .unwrap_or(&160_000)
}

/// AudioSpecificConfig for AAC-LC.
pub fn audio_specific_config(sample_rate: u32, channels: u16) -> Vec<u8> {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let index = RATES.iter().position(|&r| r == sample_rate).unwrap_or(3) as u8;
    let object_type = 2u8; // AAC-LC
    vec![
        (object_type << 3) | (index >> 1),
        ((index & 1) << 7) | ((channels as u8 & 0x0f) << 3),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asc_for_48k_stereo() {
        assert_eq!(audio_specific_config(48000, 2), vec![0x11, 0x90]);
    }
}
