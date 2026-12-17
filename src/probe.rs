//! `clipin --probe <file>`: decodes every stream of an MP4 with Media
//! Foundation and prints a summary. Used to validate written clips.

use std::path::Path;

use anyhow::{Context, Result};
use windows::Win32::Media::MediaFoundation::{
    IMFSample, MF_E_INVALIDSTREAMNUMBER, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MFAudioFormat_AAC, MFAudioFormat_Float, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFVideoFormat_H264,
    MFVideoFormat_NV12,
};
use windows::core::{GUID, HSTRING};

use crate::clock::TICKS_PER_SECOND;
use crate::mf::{ComGuard, MfGuard};

struct StreamReport {
    description: String,
    samples: u64,
    first: Option<i64>,
    last: i64,
    audio: bool,
    /// Highest absolute decoded sample (audio only).
    peak: f32,
    /// Mean luma of the first frame of every second (video only): shows
    /// frames that decode to flat gray or black.
    luma: Vec<u8>,
    /// Decoder format changes seen while reading.
    format_changes: u32,
}

pub fn run(path: &Path) -> Result<()> {
    let _com = ComGuard::mta()?;
    let _mf = MfGuard::start()?;
    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe { MFCreateSourceReaderFromURL(&url, None) }
        .with_context(|| format!("Media Foundation cannot open {}", path.display()))?;

    let mut reports = Vec::new();
    for index in 0u32.. {
        let native = match unsafe { reader.GetNativeMediaType(index, 0) } {
            Ok(t) => t,
            Err(e) if e.code() == MF_E_INVALIDSTREAMNUMBER => break,
            Err(e) => return Err(e).context("GetNativeMediaType failed"),
        };
        let major = unsafe { native.GetGUID(&MF_MT_MAJOR_TYPE) }?;
        let subtype = unsafe { native.GetGUID(&MF_MT_SUBTYPE) }?;
        let (description, decoded) = if major == MFMediaType_Video {
            let size = unsafe { native.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            (
                format!(
                    "video {} {}x{}",
                    codec_name(subtype),
                    size >> 32,
                    size & 0xffff_ffff
                ),
                MFVideoFormat_NV12,
            )
        } else if major == MFMediaType_Audio {
            let rate = unsafe { native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }.unwrap_or(0);
            let channels = unsafe { native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }.unwrap_or(0);
            (
                format!("audio {} {rate} Hz {channels} ch", codec_name(subtype)),
                MFAudioFormat_Float,
            )
        } else {
            ("other".to_string(), subtype)
        };

        // Ask for decoded output so the bitstream is actually validated.
        let wanted = unsafe { MFCreateMediaType() }?;
        unsafe {
            wanted.SetGUID(&MF_MT_MAJOR_TYPE, &major)?;
            wanted.SetGUID(&MF_MT_SUBTYPE, &decoded)?;
            reader
                .SetCurrentMediaType(index, None, &wanted)
                .with_context(|| format!("no decoder for stream {index} ({description})"))?;
        }
        reports.push(StreamReport {
            description,
            samples: 0,
            first: None,
            last: 0,
            audio: major == MFMediaType_Audio,
            peak: 0.0,
            luma: Vec::new(),
            format_changes: 0,
        });
    }

    unsafe { reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, true) }?;

    let mut finished = vec![false; reports.len()];
    while !finished.iter().all(|&f| f) {
        let mut stream = 0u32;
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample: Option<IMFSample> = None;
        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_ANY_STREAM.0 as u32,
                0,
                Some(&mut stream),
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
        }
        .context("decoding failed")?;
        let Some(report) = reports.get_mut(stream as usize) else {
            continue;
        };
        if sample.is_some() {
            report.samples += 1;
            report.first.get_or_insert(timestamp);
            report.last = timestamp;
            if report.audio
                && let Some(sample) = &sample
            {
                report.peak = report.peak.max(peak_of(sample)?);
            }
            if !report.audio
                && let Some(sample) = &sample
                && timestamp >= report.luma.len() as i64 * TICKS_PER_SECOND
            {
                report.luma.push(mean_luma(sample)?);
            }
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            report.format_changes += 1;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            finished[stream as usize] = true;
        }
    }

    println!("{}", path.display());
    for (i, r) in reports.iter().enumerate() {
        let secs = |t: i64| t as f64 / TICKS_PER_SECOND as f64;
        let level = if r.audio {
            if r.peak > 0.0 {
                format!(", peak {:.1} dBFS", 20.0 * r.peak.log10())
            } else {
                ", silent".to_string()
            }
        } else {
            let luma: Vec<String> = r.luma.iter().map(u8::to_string).collect();
            format!(
                ", {} format change(s), mean luma per second: {}",
                r.format_changes,
                luma.join(" ")
            )
        };
        println!(
            "  stream {i}: {:<32} decoded {:6} samples, {:.3}s .. {:.3}s{level}",
            r.description,
            r.samples,
            secs(r.first.unwrap_or(0)),
            secs(r.last)
        );
    }
    Ok(())
}

fn codec_name(subtype: GUID) -> &'static str {
    if subtype == MFVideoFormat_H264 {
        "H.264"
    } else if subtype == MFAudioFormat_AAC {
        "AAC"
    } else {
        "unknown codec"
    }
}

/// Highest absolute value in a decoded float audio sample.
fn peak_of(sample: &IMFSample) -> Result<f32> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .context("ConvertToContiguousBuffer failed")?;
    let mut data = std::ptr::null_mut();
    let mut len = 0u32;
    unsafe { buffer.Lock(&mut data, None, Some(&mut len)) }
        .context("IMFMediaBuffer::Lock failed")?;
    let floats = unsafe { std::slice::from_raw_parts(data as *const f32, len as usize / 4) };
    let peak = floats.iter().fold(0f32, |p, s| p.max(s.abs()));
    unsafe { buffer.Unlock() }.context("IMFMediaBuffer::Unlock failed")?;
    Ok(peak)
}

/// Mean of the luma plane of a decoded NV12 frame (every 7th byte of the
/// first two thirds of the buffer).
fn mean_luma(sample: &IMFSample) -> Result<u8> {
    let bytes = crate::mf::sample_bytes(sample)?;
    let luma = &bytes[..bytes.len() * 2 / 3];
    let (sum, count) = luma
        .iter()
        .step_by(7)
        .fold((0u64, 0u64), |(s, n), &v| (s + u64::from(v), n + 1));
    Ok((sum / count.max(1)) as u8)
}
