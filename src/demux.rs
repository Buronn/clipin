//! MP4 reader for the clip editor: the inverse of `mp4::write`.
//!
//! Reads an H.264 track and AAC tracks into packets on one timeline where
//! 0 is the first shown frame (after the edit lists). Packets that the edit
//! lists hide get negative times: they are kept, since a cut needs the
//! frames from the previous keyframe on.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::buffer::{AudioTrackInfo, Packet, VideoParams};
use crate::clock::TICKS_PER_SECOND;

/// A clip read from disk.
pub struct Media {
    pub video: Option<(VideoParams, Vec<Packet>)>,
    pub audio: Vec<(AudioTrackInfo, Vec<Packet>)>,
    /// Shown length (100 ns).
    pub duration: i64,
}

impl Media {
    /// Average frame length (100 ns), for frame stepping.
    pub fn frame_duration(&self) -> i64 {
        match &self.video {
            Some((_, packets)) if packets.len() > 1 => {
                let span = packets[packets.len() - 1].pts - packets[0].pts;
                (span / (packets.len() as i64 - 1)).max(1)
            }
            _ => TICKS_PER_SECOND / 30,
        }
    }
}

pub fn read(path: &Path) -> Result<Media> {
    let data = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse(&data).with_context(|| format!("{} is not a clip Clipin can edit", path.display()))
}

fn parse(data: &[u8]) -> Result<Media> {
    let moov = find_child(data, b"moov").context("no moov box")?;
    let movie_timescale = {
        let mvhd = find_child(moov, b"mvhd").context("no mvhd box")?;
        let version = *mvhd.first().context("empty mvhd")?;
        let offset = if version == 1 { 20 } else { 12 };
        be32(mvhd, offset)?
    };

    let mut video = None;
    let mut audio = Vec::new();
    let mut duration = 0i64;
    for (kind, body) in children(moov) {
        if &kind != b"trak" {
            continue;
        }
        let Some(track) = read_track(data, body, movie_timescale)? else {
            continue;
        };
        duration = duration.max(track.shown);
        match track.kind {
            Kind::Video(params) => {
                if video.is_none() {
                    video = Some((params, track.packets));
                }
            }
            Kind::Audio(info) => audio.push((info, track.packets)),
        }
    }
    if video.is_none() && audio.is_empty() {
        bail!("no H.264 or AAC track");
    }
    if let Some((_, packets)) = &video {
        // The shown length follows the video when there is one.
        let last = packets
            .iter()
            .map(|p| p.pts + p.duration)
            .max()
            .unwrap_or(0);
        duration = duration.min(last.max(0)).max(0);
    }
    Ok(Media {
        video,
        audio,
        duration,
    })
}

enum Kind {
    Video(VideoParams),
    Audio(AudioTrackInfo),
}

struct TrackData {
    kind: Kind,
    packets: Vec<Packet>,
    /// Shown length (100 ns).
    shown: i64,
}

fn read_track(file: &[u8], trak: &[u8], movie_timescale: u32) -> Result<Option<TrackData>> {
    let mdia = find_child(trak, b"mdia").context("no mdia box")?;
    let mdhd = find_child(mdia, b"mdhd").context("no mdhd box")?;
    let timescale = if mdhd.first() == Some(&1) {
        be32(mdhd, 20)?
    } else {
        be32(mdhd, 12)?
    };
    if timescale == 0 {
        bail!("track with timescale 0");
    }
    let hdlr = find_child(mdia, b"hdlr").context("no hdlr box")?;
    let handler: [u8; 4] = hdlr.get(8..12).context("short hdlr")?.try_into()?;
    let name = hdlr
        .get(24..)
        .map(|n| {
            let end = n.iter().position(|&b| b == 0).unwrap_or(n.len());
            String::from_utf8_lossy(&n[..end]).trim().to_string()
        })
        .unwrap_or_default();
    let stbl = find_child(mdia, b"minf")
        .and_then(|minf| find_child(minf, b"stbl"))
        .context("no stbl box")?;
    let stsd = find_child(stbl, b"stsd").context("no stsd box")?;
    // version/flags, entry count, then the first sample entry.
    let (entry_kind, entry) = children(stsd.get(8..).context("short stsd")?)
        .next()
        .context("empty stsd")?;

    let kind = match (&handler, &entry_kind) {
        (b"vide", b"avc1" | b"avc3") => Kind::Video(read_avc1(entry)?),
        (b"soun", b"mp4a") => Kind::Audio(read_mp4a(entry, name)?),
        _ => return Ok(None),
    };

    // Sample table.
    let durations = read_stts(find_child(stbl, b"stts").context("no stts box")?)?;
    let count = durations.len();
    let sizes = read_stsz(find_child(stbl, b"stsz").context("no stsz box")?, count)?;
    let chunk_offsets = match find_child(stbl, b"co64") {
        Some(co64) => read_table(co64, 8)?,
        None => read_table(find_child(stbl, b"stco").context("no stco box")?, 4)?,
    };
    let offsets = sample_offsets(
        find_child(stbl, b"stsc").context("no stsc box")?,
        &chunk_offsets,
        &sizes,
    )?;
    let keyframes = match find_child(stbl, b"stss") {
        Some(stss) => {
            let mut keys = vec![false; count];
            for k in read_table(stss, 4)? {
                if let Some(slot) = (k as usize).checked_sub(1).and_then(|i| keys.get_mut(i)) {
                    *slot = true;
                }
            }
            keys
        }
        None => vec![true; count],
    };
    if let Some(ctts) = find_child(stbl, b"ctts") {
        // Composition offsets mean reordered frames (B-frames): a stream
        // copy could not keep their order. Clipin never writes them.
        let offsets = read_pairs(ctts)?;
        if offsets.iter().any(|&(_, offset)| offset != offsets[0].1) {
            bail!("videos with B-frames are not supported");
        }
    }

    // Edit list: an optional empty edit, then the first media edit.
    let mut gap_movie = 0u64;
    let mut media_start = 0i64;
    let mut shown_movie: Option<u64> = None;
    if let Some(elst) = find_child(trak, b"edts").and_then(|e| find_child(e, b"elst")) {
        let version = *elst.first().context("empty elst")?;
        let entries = be32(elst, 4)? as usize;
        let size = if version == 1 { 20 } else { 12 };
        for i in 0..entries {
            let at = 8 + i * size;
            let (segment, media_time) = if version == 1 {
                (be64(elst, at)?, be64(elst, at + 8)? as i64)
            } else {
                (
                    u64::from(be32(elst, at)?),
                    i64::from(be32(elst, at + 4)? as i32),
                )
            };
            if media_time == -1 {
                gap_movie += segment;
            } else {
                media_start = media_time;
                shown_movie = Some(segment);
                break;
            }
        }
    }

    let to_ticks = |media: i64| -> i64 {
        (i128::from(media) * i128::from(TICKS_PER_SECOND) / i128::from(timescale)) as i64
    };
    let gap = (i128::from(gap_movie) * i128::from(TICKS_PER_SECOND)
        / i128::from(movie_timescale.max(1))) as i64;

    let mut packets = Vec::with_capacity(count);
    let mut dts = 0i64;
    for i in 0..count {
        let (offset, size) = (offsets[i] as usize, sizes[i] as usize);
        let bytes = file
            .get(offset..offset + size)
            .context("sample outside the file")?;
        packets.push(Packet {
            pts: gap + to_ticks(dts - media_start),
            duration: to_ticks(i64::from(durations[i])),
            keyframe: keyframes[i],
            data: Arc::from(bytes),
        });
        dts += i64::from(durations[i]);
    }
    let media_end = gap + to_ticks(dts - media_start);
    let shown = match shown_movie {
        // A zero-length edit means "the whole media".
        Some(segment) if segment > 0 => {
            gap + (i128::from(segment) * i128::from(TICKS_PER_SECOND)
                / i128::from(movie_timescale.max(1))) as i64
        }
        _ => media_end,
    };
    Ok(Some(TrackData {
        kind,
        packets,
        shown: shown.min(media_end),
    }))
}

fn read_avc1(entry: &[u8]) -> Result<VideoParams> {
    // SampleEntry (8) + VisualSampleEntry fields up to width at 24.
    let width = u32::from(be16(entry, 24)?);
    let height = u32::from(be16(entry, 26)?);
    let avcc = children(entry.get(78..).context("short avc1")?)
        .find(|(kind, _)| kind == b"avcC")
        .map(|(_, body)| body)
        .context("no avcC box")?;
    // AVCDecoderConfigurationRecord: 5 header bytes, then SPS and PPS lists.
    let mut at = 5;
    let sps_count = *avcc.get(at).context("short avcC")? & 0x1f;
    at += 1;
    let mut sps = Vec::new();
    for _ in 0..sps_count {
        let len = usize::from(be16(avcc, at)?);
        let unit = avcc.get(at + 2..at + 2 + len).context("short avcC")?;
        if sps.is_empty() {
            sps = unit.to_vec();
        }
        at += 2 + len;
    }
    let pps_count = *avcc.get(at).context("short avcC")?;
    at += 1;
    let mut pps = Vec::new();
    for _ in 0..pps_count {
        let len = usize::from(be16(avcc, at)?);
        let unit = avcc.get(at + 2..at + 2 + len).context("short avcC")?;
        if pps.is_empty() {
            pps = unit.to_vec();
        }
        at += 2 + len;
    }
    if sps.is_empty() || pps.is_empty() {
        bail!("avcC without SPS or PPS");
    }
    Ok(VideoParams {
        width,
        height,
        sps,
        pps,
    })
}

fn read_mp4a(entry: &[u8], name: String) -> Result<AudioTrackInfo> {
    let channels = be16(entry, 16)?;
    let sample_rate = be32(entry, 24)? >> 16;
    let esds = children(entry.get(28..).context("short mp4a")?)
        .find(|(kind, _)| kind == b"esds")
        .map(|(_, body)| body)
        .context("no esds box")?;
    let mut bitrate = 0;
    let mut asc = Vec::new();
    // Walk the descriptors: ES (3) > DecoderConfig (4) > DecoderSpecific (5).
    let mut at = 4; // version and flags
    while at < esds.len() {
        let tag = esds[at];
        at += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let byte = *esds.get(at).context("short esds")?;
            at += 1;
            len = (len << 7) | usize::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
        match tag {
            0x03 => {
                let flags = *esds.get(at + 2).context("short esds")?;
                at += 3;
                if flags & 0x80 != 0 {
                    at += 2;
                }
                if flags & 0x40 != 0 {
                    at += 1 + usize::from(*esds.get(at).context("short esds")?);
                }
                if flags & 0x20 != 0 {
                    at += 2;
                }
            }
            0x04 => {
                bitrate = be32(esds, at + 9)?;
                at += 13;
            }
            0x05 => {
                asc = esds.get(at..at + len).context("short esds")?.to_vec();
                break;
            }
            _ => at += len,
        }
    }
    if asc.len() < 2 {
        bail!("AAC track without AudioSpecificConfig");
    }
    // The config is the authority on the layout (the entry often says 2).
    let config_channels = u16::from((asc[1] >> 3) & 0x0f);
    Ok(AudioTrackInfo {
        name: if name.is_empty() {
            "Audio".into()
        } else {
            name
        },
        sample_rate,
        channels: if config_channels > 0 {
            config_channels
        } else {
            channels
        },
        bitrate,
        audio_specific_config: asc,
    })
}

fn read_stts(stts: &[u8]) -> Result<Vec<u32>> {
    let mut durations = Vec::new();
    for (count, delta) in read_pairs(stts)? {
        durations.extend(std::iter::repeat_n(delta as u32, count as usize));
    }
    Ok(durations)
}

fn read_stsz(stsz: &[u8], count: usize) -> Result<Vec<u32>> {
    let fixed = be32(stsz, 4)?;
    let entries = be32(stsz, 8)? as usize;
    if entries != count {
        bail!("stsz and stts disagree on the sample count");
    }
    if fixed != 0 {
        return Ok(vec![fixed; count]);
    }
    (0..count).map(|i| be32(stsz, 12 + i * 4)).collect()
}

/// A full box holding a count and then `width`-byte values.
fn read_table(body: &[u8], width: usize) -> Result<Vec<u64>> {
    let count = be32(body, 4)? as usize;
    (0..count)
        .map(|i| {
            let at = 8 + i * width;
            if width == 8 {
                be64(body, at)
            } else {
                be32(body, at).map(u64::from)
            }
        })
        .collect()
}

/// A full box holding a count and then pairs of 32-bit values.
fn read_pairs(body: &[u8]) -> Result<Vec<(u32, i64)>> {
    let count = be32(body, 4)? as usize;
    (0..count)
        .map(|i| {
            let at = 8 + i * 8;
            Ok((be32(body, at)?, i64::from(be32(body, at + 4)? as i32)))
        })
        .collect()
}

/// File offset of every sample from the chunk tables.
fn sample_offsets(stsc: &[u8], chunks: &[u64], sizes: &[u32]) -> Result<Vec<u64>> {
    let count = be32(stsc, 4)? as usize;
    let runs: Vec<(u32, u32)> = (0..count)
        .map(|i| Ok((be32(stsc, 8 + i * 12)?, be32(stsc, 12 + i * 12)?)))
        .collect::<Result<_>>()?;
    let mut offsets = Vec::with_capacity(sizes.len());
    let mut sample = 0usize;
    for (chunk_index, &chunk_offset) in chunks.iter().enumerate() {
        let chunk_number = chunk_index as u32 + 1;
        let per_chunk = runs
            .iter()
            .rev()
            .find(|(first, _)| *first <= chunk_number)
            .map(|&(_, n)| n)
            .unwrap_or(1);
        let mut offset = chunk_offset;
        for _ in 0..per_chunk {
            let Some(&size) = sizes.get(sample) else {
                break;
            };
            offsets.push(offset);
            offset += u64::from(size);
            sample += 1;
        }
    }
    if offsets.len() != sizes.len() {
        bail!("chunk tables do not cover every sample");
    }
    Ok(offsets)
}

// ---------------------------------------------------------------------------
// Box walking

/// The child boxes of a container body: (type, body).
fn children(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        if data.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes(data[0..4].try_into().ok()?) as u64;
        let kind: [u8; 4] = data[4..8].try_into().ok()?;
        let (header, size) = match size {
            0 => (8, data.len() as u64),
            1 => (16, u64::from_be_bytes(data.get(8..16)?.try_into().ok()?)),
            n => (8, n),
        };
        if size < header as u64 || size > data.len() as u64 {
            return None;
        }
        let body = &data[header..size as usize];
        data = &data[size as usize..];
        Some((kind, body))
    })
}

fn find_child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(data).find(|(k, _)| k == kind).map(|(_, b)| b)
}

fn be16(data: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(
        data.get(at..at + 2).context("box too short")?.try_into()?,
    ))
}

fn be32(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(
        data.get(at..at + 4).context("box too short")?.try_into()?,
    ))
}

fn be64(data: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(
        data.get(at..at + 8).context("box too short")?.try_into()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::aac;

    fn packet(pts: i64, duration: i64, keyframe: bool, byte: u8) -> Packet {
        Packet {
            pts,
            duration,
            keyframe,
            data: Arc::from(vec![byte; 10 + byte as usize]),
        }
    }

    /// Writing a cut and reading it back gives the same packets on a
    /// timeline that starts at the cut.
    #[test]
    fn cut_round_trip() {
        let frame = TICKS_PER_SECOND / 30;
        let video: Vec<Packet> = (0..90)
            .map(|i| packet(i * frame, frame, i % 30 == 0, (i % 200) as u8))
            .collect();
        let aac_frame = 1024 * TICKS_PER_SECOND / 48_000;
        let audio: Vec<Packet> = (0..140)
            .map(|i| packet(i * aac_frame, aac_frame, true, 7))
            .collect();
        let params = VideoParams {
            width: 1920,
            height: 1080,
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xac],
            pps: vec![0x68, 0xee, 0x3c, 0x80],
        };
        let info = AudioTrackInfo {
            name: "Mix".into(),
            sample_rate: 48_000,
            channels: 2,
            bitrate: 160_000,
            audio_specific_config: aac::audio_specific_config(48_000, 2),
        };

        // Cut from frame 40 to frame 70: the file starts at keyframe 30.
        let start = 40 * frame;
        let end = 70 * frame;
        let dir = std::env::temp_dir().join(format!("clipin-demux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cut.mp4");
        let video_part = &video[30..70];
        let audio_part: Vec<Packet> = audio
            .iter()
            .filter(|p| p.pts + p.duration > start && p.pts < end)
            .cloned()
            .collect();
        crate::mp4::write(
            &path,
            Some((&params, video_part)),
            &[(&info, &audio_part)],
            start,
            end,
        )
        .unwrap();

        let media = read(&path).unwrap();
        let (read_params, packets) = media.video.as_ref().unwrap();
        assert_eq!(read_params.width, 1920);
        assert_eq!(read_params.sps, params.sps);
        assert_eq!(packets.len(), 40);
        assert!(packets[0].keyframe);
        // Frame 40 is at 0; the ten before are hidden (negative).
        let tolerance = TICKS_PER_SECOND / 1000;
        assert!((packets[10].pts).abs() <= tolerance, "{}", packets[10].pts);
        assert!((packets[0].pts + 10 * frame).abs() <= tolerance);
        assert_eq!(&packets[5].data[..], &video[35].data[..]);
        assert!((media.duration - (end - start)).abs() <= tolerance);

        let (read_info, audio_read) = &media.audio[0];
        assert_eq!(read_info.name, "Mix");
        assert_eq!(read_info.channels, 2);
        assert_eq!(read_info.audio_specific_config, info.audio_specific_config);
        assert_eq!(audio_read.len(), audio_part.len());
        assert!((audio_read[0].pts - (audio_part[0].pts - start)).abs() <= tolerance);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
