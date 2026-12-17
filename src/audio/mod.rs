//! Audio pipeline: one capture thread per source plus a mixer thread that
//! cuts the shared timeline into AAC frames and encodes every track.
//!
//! Track layout in the saved MP4:
//! - one source: a single track with that source;
//! - several sources: track 1 is the mix of all of them (what normal players
//!   play), and with "separate tracks" enabled each source follows in its
//!   own track, for editing.

pub mod aac;
pub mod app;
pub mod capture;
pub mod convert;
pub mod devices;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::buffer::{AudioTrackInfo, Packet, ReplayBuffer};
use crate::clock;
use crate::engine::Status;
use crate::mf::{ComGuard, MfGuard};
use crate::{log_error, log_info};
use aac::AacEncoder;
use capture::{SharedSource, SourceKind};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Samples per channel in one AAC frame.
const FRAME: usize = 1024;
/// How far behind real time the mixer reads, so every source has delivered.
const LATENCY_FRAMES: i64 = SAMPLE_RATE as i64 * 150 / 1000;

/// Live level of one source, read by the settings window.
#[derive(Debug, Default)]
pub struct Meter {
    /// Highest sample magnitude (f32 bits) since the last `take_peak`.
    peak: AtomicU32,
    /// Whether the source is being captured (device open, application running).
    active: AtomicBool,
}

impl Meter {
    fn record(&self, peak: f32) {
        // Non-negative floats order like their bit patterns.
        self.peak
            .fetch_max(peak.max(0.0).to_bits(), Ordering::Relaxed);
    }

    /// Peak magnitude since the previous call (0.0 to about 1.0).
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceSettings {
    pub kind: SourceKind,
    pub name: String,
    pub volume: f32,
    /// Whether the source is added to the mix track. Applications are left
    /// out when system audio is recorded, which already contains them.
    pub in_mix: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSettings {
    pub sources: Vec<SourceSettings>,
    pub separate_tracks: bool,
    pub bitrate: u32,
}

/// Starts the capture and mixer threads. Returns their handles.
pub fn start(
    settings: &AudioSettings,
    buffer: Arc<ReplayBuffer>,
    stop: Arc<AtomicBool>,
    status: Arc<Status>,
) -> Vec<JoinHandle<()>> {
    if settings.sources.is_empty() {
        status.set_meters(Vec::new());
        buffer.set_audio_tracks(Vec::new());
        status.set_audio_info("no audio".into());
        return Vec::new();
    }

    let bitrate = aac::nearest_bitrate(settings.bitrate);
    let asc = aac::audio_specific_config(SAMPLE_RATE, CHANNELS as u16);
    let track = |name: &str| AudioTrackInfo {
        name: name.to_string(),
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS as u16,
        bitrate,
        audio_specific_config: asc.clone(),
    };

    let mut tracks = Vec::new();
    let mixed = settings.sources.len() > 1;
    if mixed {
        tracks.push(track("Mix"));
        if settings.separate_tracks {
            tracks.extend(settings.sources.iter().map(|s| track(&s.name)));
        }
    } else {
        tracks.push(track(&settings.sources[0].name));
    }
    let separate = mixed && settings.separate_tracks;
    buffer.set_audio_tracks(tracks.clone());
    status.set_audio_info(format!(
        "{} source(s), {} track(s), {} kbps",
        settings.sources.len(),
        tracks.len(),
        bitrate / 1000
    ));

    let mut handles = Vec::new();
    let mut shared = Vec::new();
    let mut meters = Vec::new();
    for source in &settings.sources {
        let state = Arc::new(SharedSource::new(
            source.name.clone(),
            source.volume,
            source.in_mix,
        ));
        shared.push(Arc::clone(&state));
        meters.push((source.kind.clone(), Arc::clone(&state.meter)));
        let kind = source.kind.clone();
        let stop = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name(format!("audio-{}", source.name))
            .spawn(move || capture::run(kind, state, stop));
        match spawned {
            Ok(handle) => handles.push(handle),
            Err(e) => log_error!("cannot start audio thread: {e}"),
        }
    }

    status.set_meters(meters);

    let track_count = tracks.len();
    let spawned = std::thread::Builder::new()
        .name("audio-mixer".into())
        .spawn(move || {
            if let Err(e) = mixer(&shared, track_count, separate, bitrate, &buffer, &stop) {
                log_error!("audio mixer failed: {e:#}");
                status.set_error(format!("audio: {e:#}"));
            }
        });
    match spawned {
        Ok(handle) => handles.push(handle),
        Err(e) => log_error!("cannot start audio mixer: {e}"),
    }
    handles
}

fn mixer(
    sources: &[Arc<SharedSource>],
    track_count: usize,
    separate: bool,
    bitrate: u32,
    buffer: &ReplayBuffer,
    stop: &AtomicBool,
) -> Result<()> {
    let _com = ComGuard::mta()?;
    let _mf = MfGuard::start()?;
    let mut encoders = (0..track_count)
        .map(|_| AacEncoder::new(SAMPLE_RATE, CHANNELS as u16, bitrate))
        .collect::<Result<Vec<_>>>()
        .context("cannot create AAC encoders")?;
    log_info!(
        "audio mixer: {} source(s), {track_count} track(s)",
        sources.len()
    );

    let block = FRAME * CHANNELS;
    let block_ticks = clock::samples_to_ticks(FRAME as i64, SAMPLE_RATE);
    let mut source_pcm = vec![vec![0f32; block]; sources.len()];
    let mut mix = vec![0f32; block];
    let mut pcm16 = vec![0i16; block];
    let mut packets = Vec::new();

    let now_frame = || clock::ticks_to_samples(clock::now(), SAMPLE_RATE);
    let mut next = now_frame() - LATENCY_FRAMES;

    while !stop.load(Ordering::SeqCst) {
        let ready_until = now_frame() - LATENCY_FRAMES;
        if ready_until - next > i64::from(SAMPLE_RATE) * 2 {
            // Fell far behind (system suspended or stalled): jump ahead.
            next = ready_until - FRAME as i64;
        }

        while next + FRAME as i64 <= ready_until {
            mix.fill(0.0);
            for (source, pcm) in sources.iter().zip(source_pcm.iter_mut()) {
                source.take(next, FRAME, pcm);
                let volume = source.volume();
                pcm.iter_mut().for_each(|s| *s *= volume);
                source
                    .meter
                    .record(pcm.iter().fold(0.0f32, |m, s| m.max(s.abs())));
                if source.in_mix {
                    mix.iter_mut().zip(pcm.iter()).for_each(|(m, s)| *m += *s);
                }
            }

            let pts = clock::samples_to_ticks(next, SAMPLE_RATE);
            let mut encode_track = |track: usize, samples: &[f32]| -> Result<()> {
                for (dst, &src) in pcm16.iter_mut().zip(samples) {
                    *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
                }
                packets.clear();
                encoders[track].encode(&pcm16, pts, block_ticks, &mut packets)?;
                for p in packets.drain(..) {
                    buffer.push_audio(
                        track,
                        Packet {
                            pts: p.pts,
                            duration: if p.duration > 0 {
                                p.duration
                            } else {
                                block_ticks
                            },
                            keyframe: true,
                            data: p.data.into(),
                        },
                    );
                }
                Ok(())
            };

            encode_track(
                0,
                if sources.len() > 1 {
                    &mix
                } else {
                    &source_pcm[0]
                },
            )?;
            if separate {
                for (i, pcm) in source_pcm.iter().enumerate() {
                    encode_track(i + 1, pcm)?;
                }
            }
            next += FRAME as i64;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
