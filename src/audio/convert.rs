//! Audio conversions for the clip editor, with the Media Foundation codecs
//! that come with Windows: AAC to PCM (decoding) and PCM to MP3.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_MP3, MFAudioFormat_PCM, MFCreateMediaType,
    MFMediaType_Audio, MFT_CATEGORY_AUDIO_DECODER, MFT_CATEGORY_AUDIO_ENCODER,
};
use windows::core::GUID;

use crate::buffer::{AudioTrackInfo, Packet};
use crate::clock::TICKS_PER_SECOND;
use crate::mf::{self, SyncTransform};

fn find_transform(
    category: GUID,
    input: GUID,
    output: GUID,
) -> Result<windows::Win32::Media::MediaFoundation::IMFTransform> {
    mf::find_transform(category, MFMediaType_Audio, input, output)
}

/// Interleaved 16-bit audio.
pub struct Pcm {
    pub sample_rate: u32,
    pub channels: u16,
    /// Time of the first frame (100 ns).
    pub start: i64,
    pub samples: Vec<i16>,
}

impl Pcm {
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }

    /// Keeps only the frames between `start` and `end` (100 ns), padding
    /// with silence where the audio does not reach.
    pub fn trim(&mut self, start: i64, end: i64) {
        let channels = usize::from(self.channels.max(1));
        let frame_at = |t: i64| -> i64 {
            (i128::from(t - self.start) * i128::from(self.sample_rate)
                / i128::from(TICKS_PER_SECOND)) as i64
        };
        let first = frame_at(start);
        let last = frame_at(end);
        let wanted = (last - first).max(0) as usize;
        let mut out = vec![0i16; wanted * channels];
        for i in 0..wanted {
            let source = first + i as i64;
            if source < 0 || source as usize >= self.frames() {
                continue;
            }
            let at = source as usize * channels;
            out[i * channels..(i + 1) * channels].copy_from_slice(&self.samples[at..at + channels]);
        }
        self.samples = out;
        self.start = start;
    }

    /// Converts to `channels` (1 or 2) by averaging or duplicating.
    pub fn to_channels(&self, channels: u16) -> Vec<i16> {
        let from = usize::from(self.channels.max(1));
        let to = usize::from(channels.max(1));
        if from == to {
            return self.samples.clone();
        }
        let mut out = Vec::with_capacity(self.frames() * to);
        for frame in self.samples.chunks_exact(from) {
            if to == 1 {
                let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                out.push((sum / from as i32) as i16);
            } else {
                let left = frame[0];
                let right = if from > 1 { frame[1] } else { frame[0] };
                out.push(left);
                out.push(right);
                out.extend(std::iter::repeat_n(0, to - 2));
            }
        }
        out
    }
}

/// Adds several tracks together into one (clipping at full scale). All of
/// them must have the same sample rate; the result is stereo when any
/// input is.
pub fn mix(tracks: &[Pcm]) -> Result<Pcm> {
    let Some(first) = tracks.first() else {
        bail!("nothing to mix");
    };
    if tracks.iter().any(|t| t.sample_rate != first.sample_rate) {
        bail!("the tracks have different sample rates and cannot be merged");
    }
    let channels = tracks.iter().map(|t| t.channels).max().unwrap_or(2).min(2);
    let converted: Vec<Vec<i16>> = tracks.iter().map(|t| t.to_channels(channels)).collect();
    let len = converted.iter().map(Vec::len).max().unwrap_or(0);
    let mut sum = vec![0i32; len];
    for track in &converted {
        for (slot, &s) in sum.iter_mut().zip(track) {
            *slot += i32::from(s);
        }
    }
    Ok(Pcm {
        sample_rate: first.sample_rate,
        channels,
        start: first.start,
        samples: sum
            .into_iter()
            .map(|s| s.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
            .collect(),
    })
}

/// Decodes AAC packets to PCM. The result starts at the first packet.
pub fn decode_aac(info: &AudioTrackInfo, packets: &[Packet]) -> Result<Pcm> {
    let Some(first) = packets.first() else {
        return Ok(Pcm {
            sample_rate: info.sample_rate,
            channels: info.channels,
            start: 0,
            samples: Vec::new(),
        });
    };
    let mft = find_transform(
        MFT_CATEGORY_AUDIO_DECODER,
        MFAudioFormat_AAC,
        MFAudioFormat_PCM,
    )
    .context("no AAC decoder available (Media Feature Pack missing on Windows N?)")?;

    let input = unsafe { MFCreateMediaType() }?;
    // HEAACWAVEINFO after its WAVEFORMATEX: payload type 0 (raw), profile,
    // struct type 0, two reserved fields; then the AudioSpecificConfig.
    let mut user_data = vec![0u8; 12];
    user_data[2] = 0xfe; // profile level: no preference
    user_data.extend_from_slice(&info.audio_specific_config);
    unsafe {
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, info.sample_rate)?;
        input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(info.channels))?;
        input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        input.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xfe)?;
        input.SetBlob(&MF_MT_USER_DATA, &user_data)?;
    }
    unsafe { mft.SetInputType(0, &input, 0) }.context("AAC decoder SetInputType failed")?;
    let output = pcm_type(info.sample_rate, info.channels)?;
    unsafe { mft.SetOutputType(0, &output, 0) }.context("AAC decoder SetOutputType failed")?;

    let mut transform = SyncTransform::start(mft, MFAudioFormat_PCM)?;
    let mut buffers = Vec::new();
    for packet in packets {
        transform.push(&packet.data, packet.pts, packet.duration, &mut buffers)?;
    }
    transform.finish(&mut buffers)?;

    let samples = buffers
        .concat()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| i16::from_le_bytes(b))
        .collect();
    Ok(Pcm {
        sample_rate: info.sample_rate,
        channels: info.channels,
        start: first.pts,
        samples,
    })
}

/// Encodes PCM to an MP3 file with the Windows MP3 encoder.
pub fn write_mp3(path: &Path, pcm: &Pcm) -> Result<()> {
    if !matches!(pcm.sample_rate, 32_000 | 44_100 | 48_000) {
        bail!(
            "MP3 needs 32, 44.1 or 48 kHz audio, not {} Hz",
            pcm.sample_rate
        );
    }
    let channels = pcm.channels.clamp(1, 2);
    let samples = pcm.to_channels(channels);
    let mft = find_transform(
        MFT_CATEGORY_AUDIO_ENCODER,
        MFAudioFormat_PCM,
        MFAudioFormat_MP3,
    )
    .context("no MP3 encoder available (Media Feature Pack missing on Windows N?)")?;

    // The encoder wants its output type first: the highest bitrate it offers
    // for this rate and channel count (320 kbps for stereo).
    let mut best: Option<(u32, IMFMediaType)> = None;
    for i in 0.. {
        let Ok(t) = (unsafe { mft.GetOutputAvailableType(0, i) }) else {
            break;
        };
        let matches = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFAudioFormat_MP3)
            && unsafe { t.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }.ok()
                == Some(pcm.sample_rate)
            && unsafe { t.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }.ok() == Some(u32::from(channels));
        let bytes = unsafe { t.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND) }.unwrap_or(0);
        if matches && best.as_ref().is_none_or(|(b, _)| bytes > *b) {
            best = Some((bytes, t));
        }
    }
    let Some((_, output)) = best else {
        bail!("the MP3 encoder offers no format for this audio");
    };
    unsafe { mft.SetOutputType(0, &output, 0) }.context("MP3 encoder SetOutputType failed")?;
    let input = pcm_type(pcm.sample_rate, channels)?;
    unsafe { mft.SetInputType(0, &input, 0) }.context("MP3 encoder SetInputType failed")?;

    let mut transform = SyncTransform::start(mft, MFAudioFormat_MP3)?;
    let mut out = Vec::new();
    // Feed about 100 ms at a time.
    let chunk = (pcm.sample_rate as usize / 10) * usize::from(channels);
    let mut time = 0i64;
    for part in samples.chunks(chunk.max(2)) {
        let bytes: Vec<u8> = part.iter().flat_map(|s| s.to_le_bytes()).collect();
        let frames = (part.len() / usize::from(channels)) as i64;
        let duration = frames * TICKS_PER_SECOND / i64::from(pcm.sample_rate);
        transform.push(&bytes, time, duration, &mut out)?;
        time += duration;
    }
    transform.finish(&mut out)?;
    write_file(path, &out.concat())
}

/// Writes PCM as a WAV file.
pub fn write_wav(path: &Path, pcm: &Pcm) -> Result<()> {
    let channels = pcm.channels.max(1);
    let data_len = (pcm.samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&pcm.sample_rate.to_le_bytes());
    out.extend_from_slice(&(pcm.sample_rate * u32::from(channels) * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in &pcm.samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    write_file(path, &out)
}

/// Writes through a temporary file so a failed export leaves nothing half
/// written under the final name.
fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".part");
    let temp = path.with_file_name(temp_name);
    let write = || -> Result<()> {
        let mut file = std::fs::File::create(&temp)
            .with_context(|| format!("cannot create {}", temp.display()))?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    std::fs::rename(&temp, path).with_context(|| format!("cannot create {}", path.display()))
}

fn pcm_type(sample_rate: u32, channels: u16) -> Result<IMFMediaType> {
    let t = unsafe { MFCreateMediaType() }?;
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(channels) * 2)?;
        t.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            sample_rate * u32::from(channels) * 2,
        )?;
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(channels: u16, samples: Vec<i16>) -> Pcm {
        Pcm {
            sample_rate: 48_000,
            channels,
            start: 0,
            samples,
        }
    }

    #[test]
    fn trim_pads_and_cuts() {
        let mut p = pcm(1, (0..48_000).map(|i| (i % 1000) as i16).collect());
        // From -0.5 s to 0.5 s: half silence, then the first half second.
        p.trim(-TICKS_PER_SECOND / 2, TICKS_PER_SECOND / 2);
        assert_eq!(p.frames(), 48_000);
        assert_eq!(p.samples[0], 0);
        assert_eq!(p.samples[24_000 + 5], 5);
        assert_eq!(p.start, -TICKS_PER_SECOND / 2);
    }

    #[test]
    fn mix_clips_and_upmixes() {
        let a = pcm(1, vec![30_000, -30_000]);
        let b = pcm(2, vec![10_000, 0, -10_000, 5]);
        let m = mix(&[a, b]).unwrap();
        assert_eq!(m.channels, 2);
        assert_eq!(m.samples, vec![32_767, 30_000, -32_768, -29_995]);
    }
}
