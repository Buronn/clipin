//! Hardware H.264 encoding through a Media Foundation transform (MFT).
//!
//! Hardware encoder MFTs (NVENC, AMF, Quick Sync) are asynchronous: they ask
//! for input and announce output through events. This wrapper drives them
//! from a single thread without blocking, by polling the event queue.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample,
    IMFTransform, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFNominalRange_16_235, MFSampleExtension_CleanPoint,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransferMatrix_BT709,
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{IUnknown, Interface, PWSTR};

use crate::{log_info, log_warn, mf};

/// Frames waiting for the encoder to ask for input. Beyond this the oldest
/// frame is dropped, so a stalled encoder cannot exhaust the texture pool.
const MAX_PENDING_INPUT: usize = 4;

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// Frames between keyframes.
    pub gop: u32,
}

/// One encoded access unit, in Annex B format (start codes).
pub struct EncodedFrame {
    pub pts: i64,
    pub duration: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

pub struct H264Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    need_input: u32,
    pending: VecDeque<IMFSample>,
    provides_samples: bool,
    output_buffer_size: u32,
    pub name: String,
    pub dropped_inputs: u64,
    pub need_input_events: u64,
    pub output_events: u64,
}

impl H264Encoder {
    pub fn new(device: &ID3D11Device, config: &EncoderConfig) -> Result<Self> {
        let mut reset_token = 0u32;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .context("MFCreateDXGIDeviceManager failed")?;
        let manager = manager.context("MFCreateDXGIDeviceManager returned nothing")?;
        unsafe { manager.ResetDevice(device, reset_token) }
            .context("IMFDXGIDeviceManager::ResetDevice failed")?;

        let activates = enum_hardware_encoders()?;
        if activates.is_empty() {
            bail!("no hardware H.264 encoder found (NVENC, AMF or Quick Sync is required)");
        }

        let mut errors = Vec::new();
        for activate in &activates {
            let name = friendly_name(activate).unwrap_or_else(|| "unknown encoder".into());
            match Self::open(activate, &manager, config) {
                Ok((transform, events, provides_samples, output_buffer_size)) => {
                    log_info!("video encoder: {name}");
                    return Ok(Self {
                        transform,
                        events,
                        _manager: manager,
                        need_input: 0,
                        pending: VecDeque::new(),
                        provides_samples,
                        output_buffer_size,
                        name,
                        dropped_inputs: 0,
                        need_input_events: 0,
                        output_events: 0,
                    });
                }
                Err(e) => {
                    log_warn!("encoder '{name}' rejected the configuration: {e:#}");
                    errors.push(format!("{name}: {e:#}"));
                    let _ = unsafe { activate.ShutdownObject() };
                }
            }
        }
        Err(anyhow!(
            "no hardware encoder accepted the configuration: {}",
            errors.join("; ")
        ))
    }

    fn open(
        activate: &IMFActivate,
        manager: &IMFDXGIDeviceManager,
        config: &EncoderConfig,
    ) -> Result<(IMFTransform, IMFMediaEventGenerator, bool, u32)> {
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.context("ActivateObject failed")?;

        let attributes = unsafe { transform.GetAttributes() }.context("GetAttributes failed")?;
        let is_async = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if !is_async {
            bail!("encoder is not asynchronous");
        }
        unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
            .context("cannot unlock async MFT")?;

        let manager_unknown: IUnknown = manager.cast()?;
        unsafe {
            transform.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                manager_unknown.as_raw() as usize,
            )
        }
        .context("encoder does not accept a D3D11 device")?;

        // Encoder tuning. Not every vendor supports every property, so
        // failures are logged and ignored.
        if let Ok(codec) = transform.cast::<ICodecAPI>() {
            let settings = [
                (
                    "rate control",
                    CODECAPI_AVEncCommonRateControlMode,
                    mf::variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
                ),
                (
                    "mean bitrate",
                    CODECAPI_AVEncCommonMeanBitRate,
                    mf::variant_u32(config.bitrate),
                ),
                (
                    "GOP size",
                    CODECAPI_AVEncMPVGOPSize,
                    mf::variant_u32(config.gop),
                ),
                (
                    "B-frames",
                    CODECAPI_AVEncMPVDefaultBPictureCount,
                    mf::variant_u32(0),
                ),
                (
                    "low latency",
                    CODECAPI_AVLowLatencyMode,
                    mf::variant_bool(true),
                ),
            ];
            for (label, key, value) in &settings {
                if let Err(e) = unsafe { codec.SetValue(key, value) } {
                    log_info!("encoder keeps its default {label}: {}", e.message());
                }
            }
        }

        let output_type = unsafe { MFCreateMediaType() }?;
        unsafe {
            output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            output_type.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)?;
            output_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            set_color_attributes(&output_type)?;
        }
        mf::set_pair(&output_type, &MF_MT_FRAME_SIZE, config.width, config.height)?;
        mf::set_pair(&output_type, &MF_MT_FRAME_RATE, config.fps, 1)?;
        mf::set_pair(&output_type, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
        unsafe { transform.SetOutputType(0, &output_type, 0) }
            .context("SetOutputType (H.264) failed")?;

        let input_type = unsafe { MFCreateMediaType() }?;
        unsafe {
            input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            set_color_attributes(&input_type)?;
        }
        mf::set_pair(&input_type, &MF_MT_FRAME_SIZE, config.width, config.height)?;
        mf::set_pair(&input_type, &MF_MT_FRAME_RATE, config.fps, 1)?;
        mf::set_pair(&input_type, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
        unsafe { transform.SetInputType(0, &input_type, 0) }
            .context("SetInputType (NV12) failed")?;

        let info =
            unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo failed")?;
        let provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let output_buffer_size = info.cbSize.max(config.width * config.height * 2);

        let events: IMFMediaEventGenerator = transform
            .cast()
            .context("async encoder has no event generator")?;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        Ok((transform, events, provides_samples, output_buffer_size))
    }

    /// Queues an NV12 texture for encoding and collects any finished frames.
    pub fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        pts: i64,
        duration: i64,
        output: &mut Vec<EncodedFrame>,
    ) -> Result<()> {
        let sample = texture_sample(texture, pts, duration)?;
        if self.pending.len() >= MAX_PENDING_INPUT {
            self.pending.pop_front();
            self.dropped_inputs += 1;
            if self.dropped_inputs == 1 || self.dropped_inputs.is_multiple_of(600) {
                log_warn!(
                    "encoder is not keeping up: {} frame(s) dropped so far (need_input={})",
                    self.dropped_inputs,
                    self.need_input
                );
            }
        }
        self.pending.push_back(sample);
        self.pump(output)
    }

    /// Processes pending encoder events without blocking.
    pub fn pump(&mut self, output: &mut Vec<EncodedFrame>) -> Result<()> {
        loop {
            let mut progressed = false;

            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    progressed = true;
                    let kind = unsafe { event.GetType() }.context("IMFMediaEvent::GetType")?;
                    if kind == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                        self.need_input_events += 1;
                    } else if kind == METransformHaveOutput.0 as u32 {
                        self.output_events += 1;
                        self.collect_output(output)?;
                    } else if kind == METransformDrainComplete.0 as u32 {
                        // Nothing to do: draining only happens on shutdown.
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {}
                Err(e) => return Err(e).context("encoder GetEvent failed"),
            }

            while self.need_input > 0 {
                let Some(sample) = self.pending.pop_front() else {
                    break;
                };
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .context("encoder ProcessInput failed")?;
                self.need_input -= 1;
                progressed = true;
            }

            if !progressed {
                return Ok(());
            }
        }
    }

    fn collect_output(&mut self, output: &mut Vec<EncodedFrame>) -> Result<()> {
        let allocated = if self.provides_samples {
            None
        } else {
            let sample = unsafe { MFCreateSample() }?;
            let buffer = unsafe { MFCreateMemoryBuffer(self.output_buffer_size) }?;
            unsafe { sample.AddBuffer(&buffer) }?;
            Some(sample)
        };

        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(allocated),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
        drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });

        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // The encoder renegotiated its output type: accept its first proposal.
                let new_type = unsafe { self.transform.GetOutputAvailableType(0, 0) }
                    .context("GetOutputAvailableType after stream change failed")?;
                unsafe { self.transform.SetOutputType(0, &new_type, 0) }
                    .context("SetOutputType after stream change failed")?;
                return Ok(());
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(e) => return Err(e).context("encoder ProcessOutput failed"),
        }

        let sample = sample.context("encoder produced no sample")?;
        let pts = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        let duration = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
        let keyframe = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
        let data = mf::sample_bytes(&sample)?;
        if !data.is_empty() {
            output.push(EncodedFrame {
                pts,
                duration,
                keyframe,
                data,
            });
        }
        Ok(())
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        if let Ok(shutdown) = self
            .transform
            .cast::<windows::Win32::Media::MediaFoundation::IMFShutdown>()
        {
            let _ = unsafe { shutdown.Shutdown() };
        }
    }
}

unsafe fn set_color_attributes(
    media_type: &windows::Win32::Media::MediaFoundation::IMFMediaType,
) -> windows::core::Result<()> {
    unsafe {
        media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    }
    Ok(())
}

fn texture_sample(texture: &ID3D11Texture2D, pts: i64, duration: i64) -> Result<IMFSample> {
    let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
        .context("MFCreateDXGISurfaceBuffer failed")?;
    if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>()
        && let Ok(len) = unsafe { buffer_2d.GetContiguousLength() }
    {
        let _ = unsafe { buffer.SetCurrentLength(len) };
    }
    let sample = unsafe { MFCreateSample() }.context("MFCreateSample failed")?;
    unsafe {
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
    }
    Ok(sample)
}

fn enum_hardware_encoders() -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut array,
            &mut count,
        )
    }
    .context("MFTEnumEx failed")?;

    let mut result = Vec::with_capacity(count as usize);
    if !array.is_null() {
        for i in 0..count as usize {
            // Take ownership of each reference, then free the array itself.
            if let Some(activate) = unsafe { std::ptr::read(array.add(i)) } {
                result.push(activate);
            }
        }
        unsafe { CoTaskMemFree(Some(array as *const _)) };
    }
    Ok(result)
}

fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut text = PWSTR::null();
    let mut len = 0u32;
    unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut len) }
        .ok()?;
    let name = unsafe { text.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(text.0 as *const _)) };
    name
}
