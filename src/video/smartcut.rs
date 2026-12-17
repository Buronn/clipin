//! Frame-exact cuts with as little re-encoding as possible ("smart cut").
//!
//! A clip can only start on a keyframe. When the cut falls inside a group
//! of pictures, the frames from the cut to the next keyframe are decoded
//! and encoded again (at most one keyframe interval, about a second); the
//! rest of the video is copied as it is.
//!
//! The re-encoded part usually decodes with the original parameter sets
//! (SPS/PPS). When it does not, each keyframe carries its own in-band, so
//! decoders switch at the first copied keyframe and seeks land right. Edit
//! lists are not used to hide frames: Windows' own players do not honor them.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    ICodecAPI, IMFMediaType, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MFCreateMediaType, MFMediaType_Video,
    MFNominalRange_16_235, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High,
};
use windows::core::Interface;

use crate::buffer::{Packet, VideoParams};
use crate::clock::TICKS_PER_SECOND;
use crate::mf::{self, SyncTransform};
use crate::video::h264;

/// The video of a cut.
pub struct VideoCut {
    pub params: VideoParams,
    pub packets: Vec<Packet>,
    /// Time of the first frame (100 ns): the real start of the cut.
    pub start: i64,
    /// Frames that were encoded again.
    pub reencoded: usize,
}

/// Cuts `packets` to the frames shown between `start` and `end`.
pub fn cut(params: &VideoParams, packets: &[Packet], start: i64, end: i64) -> Result<VideoCut> {
    let frame = typical_duration(packets);
    // The first frame on screen at `start`, and the last that begins before `end`.
    let first = packets
        .iter()
        .position(|p| p.pts + frame / 2 > start)
        .context("the cut starts after the end of the video")?;
    let stop = packets
        .iter()
        .rposition(|p| p.pts + frame / 2 <= end)
        .map(|i| i + 1)
        .unwrap_or(0);
    if stop <= first {
        bail!("the selection holds no video frame");
    }
    let real_start = packets[first].pts;

    if packets[first].keyframe {
        return Ok(VideoCut {
            params: params.clone(),
            packets: packets[first..stop].to_vec(),
            start: real_start,
            reencoded: 0,
        });
    }

    let keyframe = packets[..first]
        .iter()
        .rposition(|p| p.keyframe)
        .context("no keyframe before the cut")?;
    let next_key = packets[first..stop]
        .iter()
        .position(|p| p.keyframe)
        .map(|i| first + i)
        .unwrap_or(stop);

    let bitrate = reencode_bitrate(packets);
    let decoded = decode(params, &packets[keyframe..next_key])?;
    // Decoding starts at the keyframe; keep the frames from the cut on.
    let skip = first - keyframe;
    if decoded.len() < next_key - keyframe {
        bail!(
            "the decoder returned {} of {} frames",
            decoded.len(),
            next_key - keyframe
        );
    }
    let frames: Vec<(&Packet, &[u8])> = packets[first..next_key]
        .iter()
        .zip(decoded[skip..].iter().map(Vec::as_slice))
        .collect();
    let (encoded, sps, pps) = encode(params, &frames, frame, bitrate)?;

    let reencoded = encoded.len();
    // Usually the re-encoded frames also decode with the original parameter
    // sets (they differ only in the VUI): then nothing changes mid-stream.
    if h264::compatible_parameter_sets(&params.sps, &params.pps, &sps, &pps) {
        let mut out = encoded;
        out.extend(packets[next_key..stop].iter().cloned());
        return Ok(VideoCut {
            params: params.clone(),
            packets: out,
            start: real_start,
            reencoded,
        });
    }
    // Otherwise every keyframe carries its own parameter sets in-band:
    // Windows' decoder starts from the header's ones when it seeks straight
    // to a later keyframe, and would decode the copied frames as gray.
    let mut out: Vec<Packet> = encoded
        .into_iter()
        .map(|p| with_parameter_sets(p, &sps, &pps))
        .collect();
    out.extend(
        packets[next_key..stop]
            .iter()
            .map(|p| with_parameter_sets(p.clone(), &params.sps, &params.pps)),
    );
    Ok(VideoCut {
        params: VideoParams {
            width: params.width,
            height: params.height,
            sps,
            pps,
        },
        packets: out,
        start: real_start,
        reencoded,
    })
}

/// Puts SPS and PPS (length-prefixed) in front of a keyframe.
fn with_parameter_sets(packet: Packet, sps: &[u8], pps: &[u8]) -> Packet {
    if !packet.keyframe {
        return packet;
    }
    let mut data = Vec::with_capacity(packet.data.len() + sps.len() + pps.len() + 8);
    for nal in [sps, pps] {
        data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        data.extend_from_slice(nal);
    }
    data.extend_from_slice(&packet.data);
    Packet {
        data: Arc::from(data),
        ..packet
    }
}

fn typical_duration(packets: &[Packet]) -> i64 {
    let mut durations: Vec<i64> = packets.iter().take(120).map(|p| p.duration).collect();
    durations.sort_unstable();
    durations
        .get(durations.len() / 2)
        .copied()
        .filter(|&d| d > 0)
        .unwrap_or(TICKS_PER_SECOND / 60)
}

/// Twice the clip's own bitrate, so the re-encoded second looks the same.
fn reencode_bitrate(packets: &[Packet]) -> u32 {
    let bytes: u64 = packets.iter().map(|p| p.data.len() as u64).sum();
    let span = match (packets.first(), packets.last()) {
        (Some(a), Some(b)) => (b.pts + b.duration - a.pts).max(1),
        _ => TICKS_PER_SECOND,
    };
    let bits_per_second = bytes as f64 * 8.0 * TICKS_PER_SECOND as f64 / span as f64;
    (bits_per_second * 2.0).clamp(8e6, 100e6) as u32
}

/// AVCC (length prefixes) to Annex B (start codes).
fn to_annex_b(avcc: &[u8], out: &mut Vec<u8>) {
    let mut at = 0;
    while at + 4 <= avcc.len() {
        let len = u32::from_be_bytes([avcc[at], avcc[at + 1], avcc[at + 2], avcc[at + 3]]) as usize;
        at += 4;
        let Some(nal) = avcc.get(at..at + len) else {
            break;
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        at += len;
    }
}

fn set_common(t: &IMFMediaType, params: &VideoParams, fps: u32) -> Result<()> {
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    mf::set_pair(t, &MF_MT_FRAME_SIZE, params.width, params.height)?;
    mf::set_pair(t, &MF_MT_FRAME_RATE, fps, 1)?;
    mf::set_pair(t, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;
    Ok(())
}

/// Decodes a run of packets that starts on a keyframe to tightly packed
/// NV12 frames, in order.
fn decode(params: &VideoParams, packets: &[Packet]) -> Result<Vec<Vec<u8>>> {
    let mft = mf::find_transform(
        MFT_CATEGORY_VIDEO_DECODER,
        MFMediaType_Video,
        MFVideoFormat_H264,
        MFVideoFormat_NV12,
    )
    .context("no H.264 decoder available")?;
    let input = unsafe { MFCreateMediaType() }?;
    set_common(&input, params, 60)?;
    unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) }?;
    unsafe { mft.SetInputType(0, &input, 0) }.context("H.264 decoder SetInputType failed")?;
    set_nv12_output(&mft)?;

    let mut transform = SyncTransform::start(mft, MFVideoFormat_NV12)?;
    let mut raw = Vec::new();
    let mut annex_b = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        annex_b.clear();
        if i == 0 {
            for nal in [&params.sps, &params.pps] {
                annex_b.extend_from_slice(&[0, 0, 0, 1]);
                annex_b.extend_from_slice(nal);
            }
        }
        to_annex_b(&packet.data, &mut annex_b);
        transform.push(&annex_b, packet.pts, packet.duration, &mut raw)?;
    }
    transform.finish(&mut raw)?;

    // The decoder may pad the height (1080 is coded as 1088) and the rows.
    let current = unsafe { transform.transform().GetOutputCurrentType(0) }
        .context("decoder has no output type")?;
    let size = unsafe { current.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    let coded_width = (size >> 32) as usize;
    let stride = unsafe { current.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|s| (s as i32).unsigned_abs() as usize)
        .unwrap_or(coded_width)
        .max(params.width as usize);
    let (width, height) = (params.width as usize, params.height as usize);
    raw.iter()
        .map(|frame| {
            let rows = frame.len() * 2 / 3 / stride;
            if rows < height {
                bail!("decoded frame is smaller than the video");
            }
            let mut packed = Vec::with_capacity(width * height * 3 / 2);
            for y in 0..height {
                packed.extend_from_slice(&frame[y * stride..y * stride + width]);
            }
            let chroma = rows * stride;
            for y in 0..height / 2 {
                let at = chroma + y * stride;
                packed.extend_from_slice(&frame[at..at + width]);
            }
            Ok(packed)
        })
        .collect()
}

fn set_nv12_output(mft: &windows::Win32::Media::MediaFoundation::IMFTransform) -> Result<()> {
    for i in 0.. {
        let Ok(t) = (unsafe { mft.GetOutputAvailableType(0, i) }) else {
            break;
        };
        if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
            unsafe { mft.SetOutputType(0, &t, 0) }.context("decoder SetOutputType failed")?;
            return Ok(());
        }
    }
    bail!("the H.264 decoder cannot output NV12")
}

/// Encodes NV12 frames with the Windows software H.264 encoder. Returns
/// the packets (the first is a keyframe) and the encoder's SPS and PPS.
fn encode(
    params: &VideoParams,
    frames: &[(&Packet, &[u8])],
    frame: i64,
    bitrate: u32,
) -> Result<(Vec<Packet>, Vec<u8>, Vec<u8>)> {
    let fps = ((TICKS_PER_SECOND + frame / 2) / frame.max(1)).clamp(1, 1000) as u32;
    let mft = mf::find_transform(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFMediaType_Video,
        MFVideoFormat_NV12,
        MFVideoFormat_H264,
    )
    .context("no H.264 encoder available")?;
    if let Ok(codec) = mft.cast::<ICodecAPI>() {
        let settings = [
            (
                CODECAPI_AVEncCommonRateControlMode,
                mf::variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
            ),
            (CODECAPI_AVEncCommonMeanBitRate, mf::variant_u32(bitrate)),
            // One keyframe at the start and none after it.
            (
                CODECAPI_AVEncMPVGOPSize,
                mf::variant_u32(frames.len() as u32 + 1),
            ),
            (CODECAPI_AVEncMPVDefaultBPictureCount, mf::variant_u32(0)),
            // Match the hardware encoders (CABAC) so their parameter sets
            // can usually be kept.
            (CODECAPI_AVEncH264CABACEnable, mf::variant_bool(true)),
        ];
        for (key, value) in &settings {
            let _ = unsafe { codec.SetValue(key, value) };
        }
    }
    let output = unsafe { MFCreateMediaType() }?;
    set_common(&output, params, fps)?;
    unsafe {
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
    }
    unsafe { mft.SetOutputType(0, &output, 0) }.context("H.264 encoder SetOutputType failed")?;
    let input = unsafe { MFCreateMediaType() }?;
    set_common(&input, params, fps)?;
    unsafe { input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) }?;
    unsafe { mft.SetInputType(0, &input, 0) }.context("H.264 encoder SetInputType failed")?;

    let mut transform = SyncTransform::start(mft, MFVideoFormat_H264)?;
    let mut encoded = Vec::new();
    for (packet, nv12) in frames {
        transform.push(nv12, packet.pts, packet.duration, &mut encoded)?;
    }
    transform.finish(&mut encoded)?;
    if encoded.len() != frames.len() {
        bail!(
            "the encoder returned {} of {} frames",
            encoded.len(),
            frames.len()
        );
    }

    let (mut sps, mut pps) = (None, None);
    let mut packets = Vec::with_capacity(frames.len());
    for (i, (data, (source, _))) in encoded.iter().zip(frames).enumerate() {
        let unit = h264::to_access_unit(data);
        if sps.is_none() {
            sps = unit.sps;
            pps = unit.pps;
        }
        if i == 0 && !unit.idr {
            bail!("the encoder did not start with a keyframe");
        }
        packets.push(Packet {
            pts: source.pts,
            duration: source.duration,
            keyframe: unit.idr,
            data: Arc::from(unit.avcc),
        });
    }
    if sps.is_none() || pps.is_none() {
        // Some encoders only put them in the output type.
        let current = unsafe { transform.transform().GetOutputCurrentType(0) }?;
        let mut size = 0u32;
        let header = unsafe { current.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }
            .ok()
            .map(|n| {
                let mut buffer = vec![0u8; n as usize];
                let _ = unsafe {
                    current.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buffer, Some(&mut size))
                };
                buffer
            });
        if let Some(header) = header {
            let unit = h264::to_access_unit(&header);
            sps = sps.or(unit.sps);
            pps = pps.or(unit.pps);
        }
    }
    match (sps, pps) {
        (Some(sps), Some(pps)) => Ok((packets, sps, pps)),
        _ => bail!("the encoder gave no SPS/PPS"),
    }
}
