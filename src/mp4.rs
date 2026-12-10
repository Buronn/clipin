//! Minimal MP4 (ISO BMFF) writer for clips: one H.264 track plus any number
//! of AAC tracks. No re-encoding: packets are copied as they are.
//!
//! Because the whole clip is in memory, all sample sizes are known up front
//! and the index (moov) is written before the data (mdat), which makes the
//! file "fast start" without a second pass.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::buffer::{AudioTrackInfo, Clip, Packet, VideoParams};
use crate::clock::TICKS_PER_SECOND;
use crate::video::h264;

const MOVIE_TIMESCALE: u32 = 1000;
const VIDEO_TIMESCALE: u32 = 90_000;
const IDENTITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

enum TrackKind<'a> {
    Video(&'a VideoParams),
    Audio(&'a AudioTrackInfo),
}

struct Track<'a> {
    kind: TrackKind<'a>,
    timescale: u32,
    packets: &'a [Packet],
    /// Per-sample durations in the media timescale.
    durations: Vec<u32>,
    media_duration: u64,
    /// Offset of the first sample relative to the clip start (100 ns).
    start_offset: i64,
}

impl<'a> Track<'a> {
    fn new(kind: TrackKind<'a>, timescale: u32, packets: &'a [Packet], clip_start: i64) -> Self {
        let first = packets.first().map(|p| p.pts).unwrap_or(clip_start);
        let to_media = |ticks: i64| -> i64 {
            ((i128::from(ticks) * i128::from(timescale) + i128::from(TICKS_PER_SECOND / 2))
                / i128::from(TICKS_PER_SECOND)) as i64
        };
        // Cumulative rounding avoids drift between the tracks.
        let mut durations = Vec::with_capacity(packets.len());
        for (i, packet) in packets.iter().enumerate() {
            let begin = to_media(packet.pts - first);
            let end = match packets.get(i + 1) {
                Some(next) => to_media(next.pts - first),
                None => to_media(packet.pts + packet.duration.max(1) - first),
            };
            durations.push((end - begin).clamp(1, i64::from(u32::MAX)) as u32);
        }
        let media_duration = durations.iter().map(|&d| u64::from(d)).sum();
        Self {
            kind,
            timescale,
            packets,
            durations,
            media_duration,
            start_offset: first - clip_start,
        }
    }

    fn is_video(&self) -> bool {
        matches!(self.kind, TrackKind::Video(_))
    }

    fn to_movie(&self, media: u64) -> u64 {
        media * u64::from(MOVIE_TIMESCALE) / u64::from(self.timescale)
    }

    /// (segment entries, total presentation duration in movie timescale).
    fn edit_list(&self) -> (Vec<(u32, i32)>, u64) {
        let mut entries = Vec::new();
        let movie_duration = self.to_movie(self.media_duration);
        if self.start_offset > 0 {
            // Track starts after the clip: insert an empty edit (silence).
            let gap = (self.start_offset * i64::from(MOVIE_TIMESCALE) / TICKS_PER_SECOND) as u64;
            entries.push((gap as u32, -1));
            entries.push((movie_duration as u32, 0));
            (entries, gap + movie_duration)
        } else {
            // Track starts before the clip: skip the leading part.
            let skip_media =
                (-self.start_offset * i64::from(self.timescale) / TICKS_PER_SECOND) as u64;
            let shown = self.to_movie(self.media_duration.saturating_sub(skip_media));
            entries.push((shown as u32, skip_media as i32));
            (entries, shown)
        }
    }
}

pub fn write_clip(path: &Path, clip: &Clip) -> Result<()> {
    if clip.video_packets.is_empty() {
        bail!("clip has no video");
    }
    let clip_start = clip.video_packets[0].pts;

    let mut tracks = vec![Track::new(
        TrackKind::Video(&clip.video),
        VIDEO_TIMESCALE,
        &clip.video_packets,
        clip_start,
    )];
    for (info, packets) in &clip.audio {
        if !packets.is_empty() {
            tracks.push(Track::new(
                TrackKind::Audio(info),
                info.sample_rate,
                packets,
                clip_start,
            ));
        }
    }

    // Interleave samples by time so players read the file sequentially.
    let mut order: Vec<(i64, usize, usize)> = tracks
        .iter()
        .enumerate()
        .flat_map(|(t, track)| {
            track
                .packets
                .iter()
                .enumerate()
                .map(move |(i, p)| (p.pts, t, i))
        })
        .collect();
    order.sort_by_key(|&(pts, track, index)| (pts, track, index));

    let mut relative_offsets: Vec<Vec<u64>> =
        tracks.iter().map(|t| vec![0u64; t.packets.len()]).collect();
    let mut payload_size = 0u64;
    for &(_, t, i) in &order {
        relative_offsets[t][i] = payload_size;
        payload_size += tracks[t].packets[i].data.len() as u64;
    }

    let ftyp = ftyp_box();
    // The moov size does not depend on the offset values (co64 is fixed
    // width), so build it once to measure and once with real offsets.
    let probe = moov_box(&tracks, &relative_offsets, 0);
    let mdat_header = 16u64;
    let base = ftyp.len() as u64 + probe.len() as u64 + mdat_header;
    let moov = moov_box(&tracks, &relative_offsets, base);
    debug_assert_eq!(moov.len(), probe.len());

    let temp_path = path.with_extension("mp4.part");
    let write = || -> Result<()> {
        let file = File::create(&temp_path)
            .with_context(|| format!("cannot create {}", temp_path.display()))?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        out.write_all(&ftyp)?;
        out.write_all(&moov)?;
        out.write_all(&1u32.to_be_bytes())?; // size 1: 64-bit size follows
        out.write_all(b"mdat")?;
        out.write_all(&(mdat_header + payload_size).to_be_bytes())?;
        for &(_, t, i) in &order {
            out.write_all(&tracks[t].packets[i].data)?;
        }
        out.flush()?;
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&temp_path);
        return Err(e).context("writing the clip failed");
    }
    std::fs::rename(&temp_path, path)
        .with_context(|| format!("cannot rename clip to {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Box construction

fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(4 + body.len());
    content.push(version);
    content.extend_from_slice(&flags.to_be_bytes()[1..]);
    content.extend_from_slice(body);
    make_box(kind, &content)
}

fn container(kind: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    make_box(kind, &children.concat())
}

struct Bytes(Vec<u8>);

impl Bytes {
    fn new() -> Self {
        Self(Vec::new())
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u24(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes()[1..]);
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.extend(std::iter::repeat_n(0u8, n));
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    fn matrix(&mut self) -> &mut Self {
        for v in IDENTITY_MATRIX {
            self.u32(v);
        }
        self
    }
    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }
}

fn ftyp_box() -> Vec<u8> {
    let mut b = Bytes::new();
    b.bytes(b"isom")
        .u32(0x200)
        .bytes(b"isom")
        .bytes(b"iso2")
        .bytes(b"avc1")
        .bytes(b"mp41");
    make_box(b"ftyp", &b.take())
}

fn moov_box(tracks: &[Track<'_>], offsets: &[Vec<u64>], base: u64) -> Vec<u8> {
    let movie_duration = tracks.iter().map(|t| t.edit_list().1).max().unwrap_or(0);

    let mut mvhd = Bytes::new();
    mvhd.u32(0)
        .u32(0)
        .u32(MOVIE_TIMESCALE)
        .u32(movie_duration as u32)
        .u32(0x0001_0000)
        .u16(0x0100)
        .zeros(10)
        .matrix()
        .zeros(24)
        .u32(tracks.len() as u32 + 1);

    let mut children = vec![full_box(b"mvhd", 0, 0, &mvhd.take())];
    for (index, track) in tracks.iter().enumerate() {
        let absolute: Vec<u64> = offsets[index].iter().map(|o| o + base).collect();
        children.push(trak_box(track, index as u32 + 1, &absolute));
    }
    container(b"moov", &children)
}

fn trak_box(track: &Track<'_>, track_id: u32, offsets: &[u64]) -> Vec<u8> {
    let (edits, presented) = track.edit_list();
    let (width, height) = match &track.kind {
        TrackKind::Video(p) => (p.width, p.height),
        TrackKind::Audio(_) => (0, 0),
    };

    let mut tkhd = Bytes::new();
    tkhd.u32(0)
        .u32(0)
        .u32(track_id)
        .u32(0)
        .u32(presented as u32)
        .zeros(8)
        .u16(0) // layer
        .u16(if track.is_video() { 0 } else { 1 }) // alternate group: audio tracks are alternatives
        .u16(if track.is_video() { 0 } else { 0x0100 })
        .u16(0)
        .matrix()
        .u32(width << 16)
        .u32(height << 16);
    // flags: enabled | in movie
    let tkhd = full_box(b"tkhd", 0, 0x3, &tkhd.take());

    let mut elst = Bytes::new();
    elst.u32(edits.len() as u32);
    for (segment, media_time) in &edits {
        elst.u32(*segment).i32(*media_time).u16(1).u16(0);
    }
    let edts = container(b"edts", &[full_box(b"elst", 0, 0, &elst.take())]);

    container(b"trak", &[tkhd, edts, mdia_box(track, offsets)])
}

fn mdia_box(track: &Track<'_>, offsets: &[u64]) -> Vec<u8> {
    let mut mdhd = Bytes::new();
    mdhd.u32(0)
        .u32(0)
        .u32(track.timescale)
        .u32(track.media_duration as u32)
        .u16(0x55c4) // 'und'
        .u16(0);
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd.take());

    let (handler, name) = match &track.kind {
        TrackKind::Video(_) => (b"vide", "Video".to_string()),
        TrackKind::Audio(info) => (b"soun", info.name.clone()),
    };
    let mut hdlr = Bytes::new();
    hdlr.u32(0)
        .bytes(handler)
        .zeros(12)
        .bytes(name.as_bytes())
        .u8(0);
    let hdlr = full_box(b"hdlr", 0, 0, &hdlr.take());

    let media_header = if track.is_video() {
        full_box(b"vmhd", 0, 1, &[0u8; 8])
    } else {
        full_box(b"smhd", 0, 0, &[0u8; 4])
    };
    let url = full_box(b"url ", 0, 1, &[]);
    let mut dref = Bytes::new();
    dref.u32(1).bytes(&url);
    let dinf = container(b"dinf", &[full_box(b"dref", 0, 0, &dref.take())]);

    let minf = container(b"minf", &[media_header, dinf, stbl_box(track, offsets)]);
    container(b"mdia", &[mdhd, hdlr, minf])
}

fn stbl_box(track: &Track<'_>, offsets: &[u64]) -> Vec<u8> {
    let entry = match &track.kind {
        TrackKind::Video(params) => avc1_entry(params),
        TrackKind::Audio(info) => mp4a_entry(info),
    };
    let mut stsd = Bytes::new();
    stsd.u32(1).bytes(&entry);
    let stsd = full_box(b"stsd", 0, 0, &stsd.take());

    // Run-length encoded sample durations.
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &track.durations {
        match runs.last_mut() {
            Some((count, delta)) if *delta == d => *count += 1,
            _ => runs.push((1, d)),
        }
    }
    let mut stts = Bytes::new();
    stts.u32(runs.len() as u32);
    for (count, delta) in runs {
        stts.u32(count).u32(delta);
    }
    let stts = full_box(b"stts", 0, 0, &stts.take());

    // One sample per chunk keeps the index trivial.
    let mut stsc = Bytes::new();
    stsc.u32(1).u32(1).u32(1).u32(1);
    let stsc = full_box(b"stsc", 0, 0, &stsc.take());

    let mut stsz = Bytes::new();
    stsz.u32(0).u32(track.packets.len() as u32);
    for p in track.packets {
        stsz.u32(p.data.len() as u32);
    }
    let stsz = full_box(b"stsz", 0, 0, &stsz.take());

    let mut co64 = Bytes::new();
    co64.u32(offsets.len() as u32);
    for &o in offsets {
        co64.u64(o);
    }
    let co64 = full_box(b"co64", 0, 0, &co64.take());

    let mut children = vec![stsd, stts];
    if track.is_video() {
        let keys: Vec<u32> = track
            .packets
            .iter()
            .enumerate()
            .filter(|(_, p)| p.keyframe)
            .map(|(i, _)| i as u32 + 1)
            .collect();
        let mut stss = Bytes::new();
        stss.u32(keys.len() as u32);
        for k in keys {
            stss.u32(k);
        }
        children.push(full_box(b"stss", 0, 0, &stss.take()));
    }
    children.extend([stsc, stsz, co64]);
    container(b"stbl", &children)
}

fn avc1_entry(params: &VideoParams) -> Vec<u8> {
    let avcc = make_box(b"avcC", &h264::avc_decoder_config(&params.sps, &params.pps));
    // BT.709, limited range: matches the encoder input.
    let mut colr = Bytes::new();
    colr.bytes(b"nclx").u16(1).u16(1).u16(1).u8(0);
    let colr = make_box(b"colr", &colr.take());

    let mut b = Bytes::new();
    b.zeros(6)
        .u16(1) // data_reference_index
        .zeros(16)
        .u16(params.width as u16)
        .u16(params.height as u16)
        .u32(0x0048_0000)
        .u32(0x0048_0000)
        .u32(0)
        .u16(1) // frame_count
        .zeros(32) // compressorname
        .u16(0x0018)
        .u16(0xffff)
        .bytes(&avcc)
        .bytes(&colr);
    make_box(b"avc1", &b.take())
}

fn mp4a_entry(info: &AudioTrackInfo) -> Vec<u8> {
    let asc = &info.audio_specific_config;

    let mut decoder_specific = Bytes::new();
    decoder_specific.u8(0x05).u8(asc.len() as u8).bytes(asc);
    let decoder_specific = decoder_specific.take();

    let mut decoder_config = Bytes::new();
    decoder_config
        .u8(0x40) // MPEG-4 Audio
        .u8(0x15) // AudioStream, upstream=0, reserved=1
        .u24(0) // bufferSizeDB
        .u32(info.bitrate)
        .u32(info.bitrate)
        .bytes(&decoder_specific);
    let decoder_config = decoder_config.take();

    let mut es = Bytes::new();
    es.u16(0) // ES_ID
        .u8(0) // flags
        .u8(0x04)
        .u8(decoder_config.len() as u8)
        .bytes(&decoder_config)
        .u8(0x06) // SLConfigDescriptor
        .u8(1)
        .u8(0x02);
    let es = es.take();

    let mut esds = Bytes::new();
    esds.u8(0x03).u8(es.len() as u8).bytes(&es);
    let esds = full_box(b"esds", 0, 0, &esds.take());

    let mut b = Bytes::new();
    b.zeros(6)
        .u16(1)
        .zeros(8)
        .u16(info.channels)
        .u16(16)
        .u16(0)
        .u16(0)
        .u32(info.sample_rate << 16)
        .bytes(&esds);
    make_box(b"mp4a", &b.take())
}
