//! Recording engine: owns the replay buffer and the worker threads.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, bail};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::audio::capture::SourceKind;
use crate::audio::{self, AudioSettings, Meter};
use crate::buffer::ReplayBuffer;
use crate::video::{self, VideoSettings};
use crate::{log_error, log_info, mp4};

/// Live information shown in the tray tooltip and logs.
#[derive(Default)]
pub struct Status {
    error: Mutex<Option<String>>,
    video_info: Mutex<String>,
    audio_info: Mutex<String>,
    target: Mutex<VideoTarget>,
    meters: Mutex<Vec<(SourceKind, Arc<Meter>)>>,
    pub frames_captured: AtomicU64,
    pub frames_encoded: AtomicU64,
    pub frames_skipped: AtomicU64,
}

impl Status {
    pub fn set_error(&self, message: String) {
        if let Ok(mut e) = self.error.lock() {
            *e = Some(message);
        }
    }
    pub fn clear_error(&self) {
        if let Ok(mut e) = self.error.lock() {
            *e = None;
        }
    }
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
    pub fn set_video_info(&self, info: String) {
        if let Ok(mut v) = self.video_info.lock() {
            *v = info;
        }
    }
    pub fn video_info(&self) -> String {
        self.video_info
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }
    pub fn set_audio_info(&self, info: String) {
        if let Ok(mut a) = self.audio_info.lock() {
            *a = info;
        }
    }
    pub fn audio_info(&self) -> String {
        self.audio_info
            .lock()
            .map(|a| a.clone())
            .unwrap_or_default()
    }
    pub fn set_target(&self, target: VideoTarget) {
        if let Ok(mut t) = self.target.lock() {
            *t = target;
        }
    }
    /// What the video pipeline is capturing right now.
    pub fn target(&self) -> VideoTarget {
        self.target.lock().map(|t| t.clone()).unwrap_or_default()
    }
    pub fn set_meters(&self, meters: Vec<(SourceKind, Arc<Meter>)>) {
        if let Ok(mut m) = self.meters.lock() {
            *m = meters;
        }
    }
    /// Level meters of the audio sources being recorded.
    pub fn meters(&self) -> Vec<(SourceKind, Arc<Meter>)> {
        self.meters.lock().map(|m| m.clone()).unwrap_or_default()
    }
}

/// The source of the current video session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoTarget {
    /// GDI device name of the monitor the capture runs on.
    pub monitor: String,
    /// Executable whose window is captured; None records the whole monitor.
    pub window_exe: Option<String>,
    /// Application set for window capture whose window is missing (the
    /// monitor is recorded meanwhile).
    pub waiting_for: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EngineSettings {
    pub video: VideoSettings,
    pub audio: AudioSettings,
    pub buffer_secs: u32,
}

pub struct SavedClip {
    pub path: PathBuf,
    pub duration_secs: f64,
    pub bytes: u64,
}

pub struct Engine {
    pub settings: EngineSettings,
    pub buffer: Arc<ReplayBuffer>,
    pub status: Arc<Status>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn start(settings: EngineSettings) -> Result<Self> {
        let buffer = Arc::new(ReplayBuffer::new(settings.buffer_secs));
        let status = Arc::new(Status::default());
        let stop = Arc::new(AtomicBool::new(false));

        let mut threads = audio::start(
            &settings.audio,
            Arc::clone(&buffer),
            Arc::clone(&stop),
            Arc::clone(&status),
        );

        let video_settings = settings.video.clone();
        let (b, s, st) = (Arc::clone(&buffer), Arc::clone(&stop), Arc::clone(&status));
        threads.push(
            std::thread::Builder::new()
                .name("video".into())
                .spawn(move || video::run(video_settings, b, s, st))
                .context("cannot start the video thread")?,
        );

        log_info!("engine started ({} s buffer)", settings.buffer_secs);
        Ok(Self {
            settings,
            buffer,
            status,
            stop,
            threads,
        })
    }

    /// Settings that can change without restarting the pipeline.
    pub fn apply_live(&mut self, buffer_secs: u32) {
        self.settings.buffer_secs = buffer_secs;
        self.buffer.set_duration_secs(buffer_secs);
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for handle in self.threads.drain(..) {
            if handle.join().is_err() {
                log_error!("a worker thread panicked");
            }
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Writes the last `secs` seconds of `buffer` to a new file in `dir`.
pub fn save_clip(buffer: &ReplayBuffer, secs: u32, dir: &Path) -> Result<SavedClip> {
    let Some(clip) = buffer.snapshot(secs) else {
        bail!("nothing recorded yet");
    };
    std::fs::create_dir_all(dir)
        .with_context(|| format!("cannot create the output folder {}", dir.display()))?;
    let path = unique_clip_path(dir);
    mp4::write_clip(&path, &clip)?;
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let duration_secs = clip.duration_secs();
    log_info!(
        "clip saved: {} ({duration_secs:.1} s, {:.1} MiB, {} audio track(s))",
        path.display(),
        bytes as f64 / (1024.0 * 1024.0),
        clip.audio.iter().filter(|(_, p)| !p.is_empty()).count()
    );
    Ok(SavedClip {
        path,
        duration_secs,
        bytes,
    })
}

fn unique_clip_path(dir: &Path) -> PathBuf {
    let t = unsafe { GetLocalTime() };
    let base = format!(
        "Clip_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let mut path = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{base}_{n}.mp4"));
        n += 1;
    }
    path
}
