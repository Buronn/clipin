//! Exports for the clip editor: cut a range, keep some audio tracks, change
//! the format. Video and AAC are copied without re-encoding; only MP3, WAV
//! and merged tracks decode the audio.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::audio::aac::AacEncoder;
use crate::audio::convert::{self, Pcm};
use crate::buffer::{AudioTrackInfo, Packet};
use crate::clock::TICKS_PER_SECOND;
use crate::demux::Media;
use crate::log_info;
use crate::mp4;
use crate::video::smartcut;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    /// Video with the chosen audio tracks (stream copy).
    Mp4,
    /// AAC audio (stream copy unless merged).
    M4a,
    Mp3,
    Wav,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Mp4, Format::M4a, Format::Mp3, Format::Wav];

    pub fn label(self) -> &'static str {
        match self {
            Format::Mp4 => "MP4",
            Format::M4a => "M4A",
            Format::Mp3 => "MP3",
            Format::Wav => "WAV",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Mp4 => "mp4",
            Format::M4a => "m4a",
            Format::Mp3 => "mp3",
            Format::Wav => "wav",
        }
    }

    pub fn parse(text: &str) -> Option<Format> {
        Format::ALL
            .into_iter()
            .find(|f| f.extension().eq_ignore_ascii_case(text))
    }
}

pub struct Export {
    /// Range on the media timeline (100 ns).
    pub start: i64,
    pub end: i64,
    /// Indexes into `Media::audio`.
    pub tracks: Vec<usize>,
    pub format: Format,
    /// Audio formats: one file with the tracks added together instead of
    /// one file per track.
    pub merge: bool,
}

/// AAC packets before the cut that are decoded or copied as well: the
/// first frame of AAC needs the previous one to sound right.
const AAC_PREROLL: usize = 2;

/// Writes the export next to `source` and returns the files written.
pub fn export(source: &Path, media: &Media, job: &Export) -> Result<Vec<PathBuf>> {
    let start = job.start.clamp(0, media.duration);
    let end = job.end.clamp(0, media.duration);
    if end - start < TICKS_PER_SECOND / 100 {
        bail!("the selection is empty");
    }
    let mut tracks = job.tracks.clone();
    tracks.sort_unstable();
    tracks.dedup();
    tracks.retain(|&i| i < media.audio.len());

    let dir = source.parent().unwrap_or(Path::new("."));
    let stem = source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    let ext = job.format.extension();

    match job.format {
        Format::Mp4 => {
            let Some((params, packets)) = &media.video else {
                bail!("this file has no video: pick an audio format");
            };
            let cut = smartcut::cut(params, packets, start, end)?;
            if cut.reencoded > 0 {
                log_info!(
                    "smart cut: {} frame(s) re-encoded up to the next keyframe",
                    cut.reencoded
                );
            }
            let audio: Vec<(&AudioTrackInfo, &[Packet])> = tracks
                .iter()
                .map(|&i| {
                    let (info, packets) = &media.audio[i];
                    (info, copy_range(packets, cut.start, end))
                })
                .collect();
            let path = unique_path(dir, &format!("{stem}_cut"), ext);
            mp4::write(
                &path,
                Some((&cut.params, &cut.packets)),
                &audio,
                cut.start,
                end,
            )?;
            Ok(vec![path])
        }
        format => {
            if tracks.is_empty() {
                bail!("choose at least one audio track");
            }
            let mut written = Vec::new();
            if job.merge && tracks.len() > 1 {
                let decoded = tracks
                    .iter()
                    .map(|&i| decode_track(&media.audio[i], start, end))
                    .collect::<Result<Vec<_>>>()?;
                let pcm = convert::mix(&decoded)?;
                let path = unique_path(dir, &format!("{stem}_audio"), ext);
                write_audio(&path, format, &pcm, None, start, end)?;
                written.push(path);
            } else {
                for &i in &tracks {
                    let track = &media.audio[i];
                    let name = format!("{stem}_{}", file_safe(&track.0.name));
                    let path = unique_path(dir, &name, ext);
                    if format == Format::M4a {
                        write_audio(&path, format, &Pcm::empty(), Some(track), start, end)?;
                    } else {
                        let pcm = decode_track(track, start, end)?;
                        write_audio(&path, format, &pcm, None, start, end)?;
                    }
                    written.push(path);
                }
            }
            Ok(written)
        }
    }
}

/// `copy`: an AAC track to copy as it is (M4A only); otherwise `pcm` is
/// encoded.
fn write_audio(
    path: &Path,
    format: Format,
    pcm: &Pcm,
    copy: Option<&(AudioTrackInfo, Vec<Packet>)>,
    start: i64,
    end: i64,
) -> Result<()> {
    match format {
        Format::Wav => convert::write_wav(path, pcm),
        Format::Mp3 => convert::write_mp3(path, pcm),
        Format::M4a => match copy {
            Some((info, packets)) => {
                let part = copy_range(packets, start, end);
                mp4::write(path, None, &[(info, part)], start, end)
            }
            None => {
                let (info, packets) = encode_aac(pcm)?;
                mp4::write(path, None, &[(&info, &packets)], start, end)
            }
        },
        Format::Mp4 => unreachable!("MP4 is written with the video"),
    }
}

impl Pcm {
    fn empty() -> Self {
        Pcm {
            sample_rate: 48_000,
            channels: 2,
            start: 0,
            samples: Vec::new(),
        }
    }
}

fn decode_track(track: &(AudioTrackInfo, Vec<Packet>), start: i64, end: i64) -> Result<Pcm> {
    let (info, packets) = track;
    let mut pcm = convert::decode_aac(info, decode_range(packets, start, end))
        .with_context(|| format!("cannot decode the track \"{}\"", info.name))?;
    pcm.trim(start, end);
    Ok(pcm)
}

/// Re-encodes PCM to AAC (for merged M4A files).
fn encode_aac(pcm: &Pcm) -> Result<(AudioTrackInfo, Vec<Packet>)> {
    let bitrate = 192_000;
    let mut encoder = AacEncoder::new(pcm.sample_rate, pcm.channels, bitrate)?;
    let mut out = Vec::new();
    let frame = 1024 * usize::from(pcm.channels);
    let mut time = pcm.start;
    for part in pcm.samples.chunks(frame) {
        let frames = (part.len() / usize::from(pcm.channels)) as i64;
        let duration = frames * TICKS_PER_SECOND / i64::from(pcm.sample_rate);
        encoder.encode(part, time, duration, &mut out)?;
        time += duration;
    }
    let info = AudioTrackInfo {
        name: "Audio".into(),
        sample_rate: pcm.sample_rate,
        channels: pcm.channels,
        bitrate,
        audio_specific_config: crate::audio::aac::audio_specific_config(
            pcm.sample_rate,
            pcm.channels,
        ),
    };
    let packets = out
        .into_iter()
        .map(|p| Packet {
            pts: p.pts,
            duration: p.duration,
            keyframe: true,
            data: p.data.into(),
        })
        .collect();
    Ok((info, packets))
}

/// The audio packets to copy into a cut: those that begin within it. A
/// packet that begins before the start would need an edit list to skip its
/// first part, which Windows players get wrong; the cut starts with up to
/// one AAC frame (21 ms) of silence instead.
pub fn copy_range(packets: &[Packet], start: i64, end: i64) -> &[Packet] {
    let first = packets
        .iter()
        .position(|p| p.pts >= start)
        .unwrap_or(packets.len());
    let last = packets
        .iter()
        .rposition(|p| p.pts < end)
        .map(|i| i + 1)
        .unwrap_or(first);
    &packets[first..last.max(first)]
}

/// The audio packets to decode for a cut: those that overlap it, plus a
/// little pre-roll (the decoded audio is trimmed exactly afterwards).
pub fn decode_range(packets: &[Packet], start: i64, end: i64) -> &[Packet] {
    let first = packets
        .iter()
        .position(|p| p.pts + p.duration > start)
        .unwrap_or(packets.len());
    let first = first.saturating_sub(AAC_PREROLL);
    let last = packets
        .iter()
        .rposition(|p| p.pts < end)
        .map(|i| i + 1)
        .unwrap_or(first);
    &packets[first..last.max(first)]
}

fn file_safe(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    let short: String = cleaned.chars().take(40).collect();
    if short.is_empty() {
        "track".into()
    } else {
        short
    }
}

fn unique_path(dir: &Path, base: &str, ext: &str) -> PathBuf {
    let mut path = dir.join(format!("{base}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base} ({n}).{ext}"));
        n += 1;
    }
    path
}

/// `clipin --export`: exports from the command line (for testing).
pub fn run_cli(args: &[String]) -> Result<()> {
    let usage =
        "usage: --export <file> <mp4|m4a|mp3|wav> [start_s] [end_s] [tracks e.g. 1,3] [--merge]";
    let path = PathBuf::from(args.first().context(usage)?);
    let format = args.get(1).and_then(|f| Format::parse(f)).context(usage)?;
    let media = crate::demux::read(&path)?;
    let seconds = |i: usize, default: i64| -> Result<i64> {
        match args.get(i) {
            Some(s) if !s.starts_with("--") => {
                let v: f64 = s.parse().with_context(|| format!("bad time '{s}'"))?;
                Ok((v * TICKS_PER_SECOND as f64) as i64)
            }
            _ => Ok(default),
        }
    };
    let start = seconds(2, 0)?;
    let end = seconds(3, media.duration)?;
    let tracks = match args.get(4) {
        Some(list) if !list.starts_with("--") => list
            .split(',')
            .map(|n| {
                n.trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .with_context(|| format!("bad track '{n}'"))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => (0..media.audio.len()).collect(),
    };
    let job = Export {
        start,
        end,
        tracks,
        format,
        merge: args.iter().any(|a| a == "--merge"),
    };
    let _com = crate::mf::ComGuard::mta()?;
    let _mf = crate::mf::MfGuard::start()?;
    let began = std::time::Instant::now();
    let written = export(&path, &media, &job)?;
    for file in &written {
        println!("wrote {}", file.display());
    }
    println!("took {} ms", began.elapsed().as_millis());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn packets(n: i64, step: i64, key_every: i64) -> Vec<Packet> {
        (0..n)
            .map(|i| Packet {
                pts: i * step,
                duration: step,
                keyframe: i % key_every == 0,
                data: Arc::from(vec![0u8; 4]),
            })
            .collect()
    }

    #[test]
    fn copy_range_starts_inside_the_cut() {
        let p = packets(100, 10, 1);
        let r = copy_range(&p, 455, 705);
        assert_eq!(r.first().unwrap().pts, 460);
        assert_eq!(r.last().unwrap().pts, 700);
    }

    #[test]
    fn decode_range_has_preroll() {
        let p = packets(100, 10, 1);
        let r = decode_range(&p, 455, 705);
        // 450 overlaps the start; two more before it.
        assert_eq!(r.first().unwrap().pts, 430);
        assert_eq!(r.last().unwrap().pts, 700);
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(file_safe("Mic: Yeti/USB"), "Mic_ Yeti_USB");
        assert_eq!(file_safe("..."), "track");
    }
}
