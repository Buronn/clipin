//! User configuration stored as TOML in %APPDATA%\Clipin\config.toml.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

use crate::audio::capture::SourceKind;
use crate::audio::{AudioSettings, SourceSettings};
use crate::capture::Backend;
use crate::engine::EngineSettings;
use crate::hotkey::Hotkey;
use crate::video::VideoSettings;

pub const MIN_BUFFER_SECS: u32 = 5;
pub const MAX_BUFFER_SECS: u32 = 1200;
pub const DEFAULT_HOTKEY: &str = "Alt+F10";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Length of the replay buffer (and of saved clips), in seconds.
    pub buffer_seconds: u32,
    /// Global hotkey that saves a clip, e.g. "Alt+F10" or "Ctrl+Shift+F12".
    pub hotkey: String,
    /// Folder where clips are written.
    pub output_dir: PathBuf,
    /// Play a short chime when a clip is saved (or fails to save).
    pub save_sound: bool,
    pub start_with_windows: bool,
    /// Look for a new release on GitHub once a day.
    pub check_updates: bool,
    /// Appearance: "system" (follow Windows), "light" or "dark".
    pub theme: String,
    pub video: VideoConfig,
    pub audio: AudioConfig,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// GDI device name such as "\\.\DISPLAY2"; empty for the primary monitor.
    pub monitor: String,
    /// Executable (e.g. "game.exe") whose window is recorded instead of the
    /// monitor; empty records the whole monitor.
    pub window_app: String,
    /// "dxgi" (Desktop Duplication, no border) or "wgc" (Windows Graphics Capture).
    pub capture_method: String,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// Maximum output height in pixels (e.g. 1080); 0 keeps the native resolution.
    pub max_height: u32,
    pub capture_cursor: bool,
    /// Seconds between keyframes; clips start on a keyframe.
    pub keyframe_interval: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Record what plays on the default output device.
    pub system_audio: bool,
    /// Volume in percent (0-200).
    pub system_volume: u32,
    pub microphones: Vec<MicrophoneConfig>,
    /// Applications recorded on their own (what they play), each one a
    /// separate source and, with `separate_tracks`, a separate track.
    pub applications: Vec<ApplicationConfig>,
    /// With several sources: also store each source in its own track.
    pub separate_tracks: bool,
    /// AAC bitrate: 96, 128, 160 or 192.
    pub bitrate_kbps: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MicrophoneConfig {
    /// Endpoint id; empty for the default microphone.
    pub id: String,
    pub name: String,
    pub volume: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApplicationConfig {
    /// Executable name, e.g. "discord.exe".
    pub exe: String,
    /// Track name; defaults to the executable name.
    pub name: String,
    pub volume: u32,
}

impl Default for ApplicationConfig {
    fn default() -> Self {
        Self {
            exe: String::new(),
            name: String::new(),
            volume: 100,
        }
    }
}

impl ApplicationConfig {
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        let exe = self.exe.trim();
        exe.strip_suffix(".exe")
            .or_else(|| exe.strip_suffix(".EXE"))
            .unwrap_or(exe)
            .to_string()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            buffer_seconds: 30,
            hotkey: DEFAULT_HOTKEY.into(),
            output_dir: default_output_dir(),
            save_sound: true,
            start_with_windows: false,
            check_updates: true,
            theme: "system".into(),
            video: VideoConfig::default(),
            audio: AudioConfig::default(),
        }
    }
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            monitor: String::new(),
            window_app: String::new(),
            capture_method: "dxgi".into(),
            fps: 60,
            bitrate_mbps: 20,
            max_height: 0,
            capture_cursor: true,
            keyframe_interval: 1,
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            system_audio: true,
            system_volume: 100,
            microphones: Vec::new(),
            applications: Vec::new(),
            separate_tracks: true,
            bitrate_kbps: 160,
        }
    }
}

impl Default for MicrophoneConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Default microphone".into(),
            volume: 100,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        app_data_dir().join("config.toml")
    }

    /// Loads the configuration, creating it with defaults if missing.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if !path.exists() {
            let config = Config::default();
            config.save(path)?;
            return Ok(config);
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let mut config: Config = toml::from_str(&text)
            .with_context(|| format!("invalid configuration in {}", path.display()))?;
        config.sanitize();
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let body = toml::to_string_pretty(self).context("cannot serialize the configuration")?;
        let text = format!(
            "# Clipin configuration. Edit from the tray menu (Settings) or by hand.\n\n{body}"
        );
        std::fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
    }

    /// Clamps out-of-range values instead of refusing to start.
    pub fn sanitize(&mut self) {
        self.buffer_seconds = self.buffer_seconds.clamp(MIN_BUFFER_SECS, MAX_BUFFER_SECS);
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = "system".into();
        }
        if self.hotkey.parse::<Hotkey>().is_err() {
            self.hotkey = DEFAULT_HOTKEY.into();
        }
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = default_output_dir();
        }
        let v = &mut self.video;
        if v.capture_method.parse::<Backend>().is_err() {
            v.capture_method = "dxgi".into();
        }
        v.fps = v.fps.clamp(10, 240);
        v.bitrate_mbps = v.bitrate_mbps.clamp(1, 150);
        if v.max_height != 0 {
            v.max_height = v.max_height.clamp(240, 4320);
        }
        v.keyframe_interval = v.keyframe_interval.clamp(1, 10);
        let a = &mut self.audio;
        a.system_volume = a.system_volume.min(200);
        for mic in &mut a.microphones {
            mic.volume = mic.volume.min(200);
        }
        a.applications.retain(|app| !app.exe.trim().is_empty());
        for app in &mut a.applications {
            app.exe = app.exe.trim().to_string();
            app.volume = app.volume.min(200);
        }
        a.bitrate_kbps = crate::audio::aac::nearest_bitrate(a.bitrate_kbps * 1000) / 1000;
    }

    pub fn hotkey(&self) -> Hotkey {
        self.hotkey
            .parse()
            .unwrap_or_else(|_| DEFAULT_HOTKEY.parse().expect("default hotkey is valid"))
    }

    pub fn engine_settings(&self) -> EngineSettings {
        let mut sources = Vec::new();
        if self.audio.system_audio {
            sources.push(SourceSettings {
                kind: SourceKind::System,
                name: "System audio".into(),
                volume: self.audio.system_volume as f32 / 100.0,
                in_mix: true,
            });
        }
        for mic in &self.audio.microphones {
            sources.push(SourceSettings {
                kind: SourceKind::Microphone { id: mic.id.clone() },
                name: if mic.name.is_empty() {
                    "Microphone".into()
                } else {
                    mic.name.clone()
                },
                volume: mic.volume as f32 / 100.0,
                in_mix: true,
            });
        }
        for app in &self.audio.applications {
            sources.push(SourceSettings {
                kind: SourceKind::Application {
                    exe: app.exe.clone(),
                },
                name: app.display_name(),
                volume: app.volume as f32 / 100.0,
                in_mix: !self.audio.system_audio,
            });
        }

        EngineSettings {
            buffer_secs: self.buffer_seconds,
            video: VideoSettings {
                monitor: self.video.monitor.clone(),
                window_app: Some(self.video.window_app.trim().to_string())
                    .filter(|exe| !exe.is_empty()),
                backend: self.video.capture_method.parse().unwrap_or(Backend::Dxgi),
                fps: self.video.fps,
                bitrate: self.video.bitrate_mbps * 1_000_000,
                max_height: (self.video.max_height > 0).then_some(self.video.max_height),
                capture_cursor: self.video.capture_cursor,
                keyframe_interval_secs: self.video.keyframe_interval,
            },
            audio: AudioSettings {
                sources,
                // Applications left out of the mix only exist as their own tracks.
                separate_tracks: self.audio.separate_tracks
                    || (self.audio.system_audio && !self.audio.applications.is_empty()),
                bitrate: self.audio.bitrate_kbps * 1000,
            },
        }
    }
}

/// %APPDATA%\Clipin
pub fn app_data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Clipin")
}

/// %LOCALAPPDATA%\Clipin (logs)
pub fn local_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(app_data_dir)
        .join("Clipin")
}

/// The user's Videos folder (honors relocation) plus "Clips".
pub fn default_output_dir() -> PathBuf {
    let videos = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) }
        .ok()
        .and_then(|p| {
            let path = unsafe { p.to_string() }.ok().map(PathBuf::from);
            unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
            path
        })
        .or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."));
    videos.join("Clips")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_round_trips_through_toml() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(config, parsed);
    }

    #[test]
    fn partial_file_uses_defaults_and_sanitizes() {
        let mut config: Config =
            toml::from_str("buffer_seconds = 2\n[video]\nfps = 1000\n").unwrap();
        config.sanitize();
        assert_eq!(config.buffer_seconds, MIN_BUFFER_SECS);
        assert_eq!(config.video.fps, 240);
        assert_eq!(config.hotkey, DEFAULT_HOTKEY);
    }
}
