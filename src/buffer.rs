//! In-memory replay buffer of already-encoded packets.
//!
//! Video is kept as whole GOPs: the oldest GOP is only dropped once the
//! remaining ones still cover the configured duration, so a clip can always
//! start on a keyframe. Audio packets are kept for the span the video covers.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::clock::TICKS_PER_SECOND;

#[derive(Clone)]
pub struct Packet {
    /// Presentation time on the shared timeline (100 ns units).
    pub pts: i64,
    pub duration: i64,
    pub keyframe: bool,
    pub data: Arc<[u8]>,
}

#[derive(Clone, Debug, Default)]
pub struct VideoParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct AudioTrackInfo {
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate: u32,
    /// AudioSpecificConfig for the esds box.
    pub audio_specific_config: Vec<u8>,
}

/// A consistent copy of the buffer contents, ready to be muxed.
pub struct Clip {
    pub video: VideoParams,
    pub video_packets: Vec<Packet>,
    pub audio: Vec<(AudioTrackInfo, Vec<Packet>)>,
}

impl Clip {
    pub fn duration_secs(&self) -> f64 {
        match (self.video_packets.first(), self.video_packets.last()) {
            (Some(first), Some(last)) => {
                (last.pts + last.duration - first.pts) as f64 / TICKS_PER_SECOND as f64
            }
            _ => 0.0,
        }
    }
}

struct AudioTrack {
    info: AudioTrackInfo,
    packets: VecDeque<Packet>,
}

#[derive(Default)]
struct Inner {
    video_params: Option<VideoParams>,
    video: VecDeque<Packet>,
    audio: Vec<AudioTrack>,
    bytes: usize,
}

pub struct ReplayBuffer {
    inner: Mutex<Inner>,
    /// Configured replay length in 100 ns units; can change at runtime.
    duration: AtomicI64,
}

impl ReplayBuffer {
    pub fn new(duration_secs: u32) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            duration: AtomicI64::new(i64::from(duration_secs) * TICKS_PER_SECOND),
        }
    }

    pub fn set_duration_secs(&self, secs: u32) {
        self.duration
            .store(i64::from(secs) * TICKS_PER_SECOND, Ordering::Relaxed);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves plain data; keep going.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Starts a new video stream (new encoder session). Old video packets
    /// are discarded because they belong to different parameter sets.
    pub fn reset_video(&self, params: VideoParams) {
        let mut inner = self.lock();
        let freed: usize = inner.video.iter().map(|p| p.data.len()).sum();
        inner.bytes -= freed;
        inner.video.clear();
        inner.video_params = Some(params);
    }

    pub fn update_parameter_sets(&self, sps: Vec<u8>, pps: Vec<u8>) {
        let mut inner = self.lock();
        if let Some(params) = inner.video_params.as_mut() {
            params.sps = sps;
            params.pps = pps;
        }
    }

    /// Declares the audio tracks; existing audio packets are discarded.
    pub fn set_audio_tracks(&self, tracks: Vec<AudioTrackInfo>) {
        let mut inner = self.lock();
        let freed: usize = inner
            .audio
            .iter()
            .flat_map(|t| t.packets.iter())
            .map(|p| p.data.len())
            .sum();
        inner.bytes -= freed;
        inner.audio = tracks
            .into_iter()
            .map(|info| AudioTrack {
                info,
                packets: VecDeque::new(),
            })
            .collect();
    }

    pub fn push_video(&self, packet: Packet) {
        let keep = self.duration.load(Ordering::Relaxed);
        let mut inner = self.lock();
        if inner.video.is_empty() && !packet.keyframe {
            // A stream must start with a keyframe.
            return;
        }
        inner.bytes += packet.data.len();
        let newest = packet.pts;
        inner.video.push_back(packet);

        // Drop the oldest GOP while the next keyframe still leaves `keep` covered.
        loop {
            let next_key = inner
                .video
                .iter()
                .skip(1)
                .position(|p| p.keyframe)
                .map(|i| i + 1);
            let Some(index) = next_key else { break };
            if newest - inner.video[index].pts < keep {
                break;
            }
            for _ in 0..index {
                if let Some(old) = inner.video.pop_front() {
                    inner.bytes -= old.data.len();
                }
            }
        }

        // Audio older than the oldest video (minus a margin) is useless.
        let horizon = inner.video.front().map(|p| p.pts).unwrap_or(newest) - TICKS_PER_SECOND;
        let mut freed = 0;
        for track in &mut inner.audio {
            while track
                .packets
                .front()
                .is_some_and(|p| p.pts + p.duration < horizon)
            {
                if let Some(old) = track.packets.pop_front() {
                    freed += old.data.len();
                }
            }
        }
        inner.bytes -= freed;
    }

    pub fn push_audio(&self, track: usize, packet: Packet) {
        let mut inner = self.lock();
        let len = packet.data.len();
        if let Some(t) = inner.audio.get_mut(track) {
            t.packets.push_back(packet);
            inner.bytes += len;
        }
        // Without video (encoder restarting), keep audio bounded anyway.
        if inner.video.is_empty() {
            let keep = self.duration.load(Ordering::Relaxed) + 2 * TICKS_PER_SECOND;
            let mut freed = 0;
            for t in &mut inner.audio {
                let newest = t.packets.back().map(|p| p.pts).unwrap_or(0);
                while t.packets.front().is_some_and(|p| newest - p.pts > keep) {
                    if let Some(old) = t.packets.pop_front() {
                        freed += old.data.len();
                    }
                }
            }
            inner.bytes -= freed;
        }
    }

    /// Bytes of encoded data currently held.
    pub fn memory_bytes(&self) -> usize {
        self.lock().bytes
    }

    /// Seconds of video currently held.
    pub fn video_secs(&self) -> f64 {
        let inner = self.lock();
        match (inner.video.front(), inner.video.back()) {
            (Some(a), Some(b)) => (b.pts - a.pts) as f64 / TICKS_PER_SECOND as f64,
            _ => 0.0,
        }
    }

    /// Copies the last `duration_secs` seconds (starting on a keyframe).
    /// Returns None when there is no complete video yet.
    pub fn snapshot(&self, duration_secs: u32) -> Option<Clip> {
        let inner = self.lock();
        let params = inner.video_params.clone()?;
        if params.sps.is_empty() || params.pps.is_empty() {
            return None;
        }
        let newest = inner.video.back()?.pts;
        let wanted_start = newest - i64::from(duration_secs) * TICKS_PER_SECOND;

        // Latest keyframe at or before the wanted start, else the first one.
        let start_index = inner
            .video
            .iter()
            .enumerate()
            .filter(|(_, p)| p.keyframe && p.pts <= wanted_start)
            .map(|(i, _)| i)
            .last()
            .unwrap_or(0);
        let video_packets: Vec<Packet> = inner.video.iter().skip(start_index).cloned().collect();
        let first = video_packets.first()?;
        let start = first.pts;
        let end = newest + video_packets.last().map(|p| p.duration).unwrap_or(0);

        let audio = inner
            .audio
            .iter()
            .map(|track| {
                let packets = track
                    .packets
                    .iter()
                    .filter(|p| p.pts + p.duration > start && p.pts < end)
                    .cloned()
                    .collect();
                (track.info.clone(), packets)
            })
            .collect();

        Some(Clip {
            video: params,
            video_packets,
            audio,
        })
    }
}
