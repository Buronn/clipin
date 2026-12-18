# Clipin

A lightweight, native instant replay recorder for Windows, written in Rust.

Clipin keeps recording your screen in the background into an in-memory
buffer of already-encoded video. When you press a hotkey, it saves the last
N seconds to an `.mp4` file. Everything uses Windows APIs directly (DXGI
Desktop Duplication / Windows Graphics Capture, Direct3D 11, Media
Foundation, WASAPI): no `ffmpeg.exe`, no external processes.

## Features

- Hardware H.264 encoding (NVIDIA NVENC, AMD AMF or Intel Quick Sync through
  Media Foundation). Frames never leave the GPU: capture, color conversion,
  scaling and encoding all happen in video memory.
- In-memory replay buffer of encoded packets, trimmed by whole GOPs, so every
  clip starts on a keyframe. Saving is a copy, never a re-encode.
- Records a whole monitor or only the window of one application (a game,
  for example), followed by executable name.
- System audio (WASAPI loopback), any number of microphones and the audio
  of individual applications (process loopback), mixed into one track and
  optionally also stored as separate tracks for editing (DaVinci Resolve,
  Premiere, Vegas and Audacity show each track).
- Configurable replay length, resolution (downscaling on the GPU), frame
  rate, bitrates, monitor and capture method.
- Global hotkey (default `Alt+F10`), tray icon with menu, notification when a
  clip is saved (click it to edit the clip) and a short chime, which is
  heard even in full-screen games where Windows hides notifications (it can be
  turned off in the settings).
- Built-in clip editor, in the spirit of LosslessCut: frame-exact trimming
  that re-encodes only the frames up to the next keyframe (at most about a
  second) and copies the rest, a waveform per audio track, and export to
  MP4 (video with the chosen tracks), M4A, MP3 or WAV, one file per track or
  all tracks mixed into one. A gallery of the clips folder (thumbnails,
  durations, exports included) sits beside it to open, rename or delete clips.
- Settings window in the style of the Windows 11 settings app (native
  Win32, no web runtime); settings are stored in a readable TOML file.
- Capture page with everything in one place: a live preview of the chosen
  source, what is being recorded right now, a gallery of monitors and
  running applications (with their icons) to switch the source in one
  click, and the audio sources with live level meters. "Apply" switches
  the recording without closing the window.
- Light and dark theme; by default it follows the app mode chosen in the
  Windows settings (dark title bar, lists and menus included).
- Updates itself from the GitHub releases, after asking.
- Start with Windows (optional).

## Requirements

- Windows 10 version 1903 or later, 64-bit (application audio needs
  Windows 10 2004 or later)
- A GPU with a hardware H.264 encoder (NVENC, AMF or Quick Sync)
- To build: Rust stable with the MSVC toolchain (`x86_64-pc-windows-msvc`)
  and the Visual Studio Build Tools (C++ workload, Windows SDK)

## Building

```powershell
cargo build --release
```

The executable is `target\release\clipin.exe` (about 1 MB, no runtime
dependencies besides Windows).

Prebuilt executables are attached to every
[GitHub release](https://github.com/Buronn/clipin/releases).

## Usage

Run `clipin.exe`. It starts recording and adds a red dot icon to the
notification area.

- Press the hotkey (`Alt+F10` by default) to save the last N seconds.
- Right-click the tray icon for: Save clip, Clips, Open clips folder,
  Settings, Check for updates, Exit.
- Left-click the tray icon (or launch `clipin.exe` again) to open Settings.
- Click the "Clip saved" notification to open the clip in the editor.

Clips are saved to `%USERPROFILE%\Videos\Clips` by default, named
`Clip_YYYY-MM-DD_HH-MM-SS.mp4`.

### Editing a clip

The editor opens from the "Clip saved" notification or from **Clips...** in
the tray menu. On its left, a gallery lists the clips folder, newest first:
the clips and everything exported from them (MP4, M4A, MP3, WAV), with a
thumbnail, the duration and the size; it follows the folder as files come
and go. Click a clip to edit it (MP3 and WAV open in the default player),
or right-click it to rename it, show it in the folder or move it to the
Recycle Bin. `F2` renames and `Delete` recycles the open clip;
`Page Up`/`Page Down` open the previous or next one.

The editor plays the clip and shows a timeline with one waveform row per
audio track. Set the start and end with `I` and `O` (or drag the handles),
untick the tracks to leave out (`1`-`9`), pick a format and press Export
(`Enter`). Exports are saved next to the clip (`Clip_..._cut.mp4`, or one
audio file per track) and never replace it.

- **MP4**: the video and the ticked tracks. The cut is exact to the frame:
  only the frames from the start to the next keyframe are encoded again.
- **M4A**: each ticked track, copied without re-encoding.
- **MP3** (320 kbps) and **WAV**: each ticked track decoded and converted.
- **Mix into one file** puts the ticked tracks in a single audio file.

Other keys: `Space` play/pause, `Left`/`Right` one frame, `Shift` with an
arrow one second, `M` next format, `Ctrl+O` open another clip, `Esc` close.
The preview plays the Mix track when it is ticked (it already holds every
source), otherwise all the ticked tracks together.

### Audio tracks

| Sources enabled | Tracks in the MP4 |
|---|---|
| One | 1: that source |
| Several, "separate tracks" off | 1: mix of all sources |
| Several, "separate tracks" on | 1: mix, then one track per source (system audio, microphones, applications) |

Regular players play track 1 (the mix); editors show all of them.

Applications are always stored in their own tracks. When system audio is
also recorded they are left out of the mix, because system audio already
contains them; without system audio they are part of the mix. Audio of an
application that is not running reads as silence, and capture starts as
soon as it launches.

### Capture methods

| Method | Notes |
|---|---|
| Desktop Duplication (default) | No border. A window is cropped out of its monitor, so windows on top of it show up too. The cursor is drawn by Clipin. |
| Windows Graphics Capture | Records a window's own content, even when covered. Windows 10 always draws a yellow border around what is captured (Windows 11 lets Clipin hide it). |

### Recording one application

In Settings > Capture, click the application in the "Video source" gallery
and press Apply (a red dot marks what is being recorded; Refresh lists
newly opened applications). Clipin records its largest window,
follows it when it moves and restarts the recording when it is resized.
While the application is not running, or minimized, the monitor is
recorded instead.

## Configuration

Settings live in `%APPDATA%\Clipin\config.toml` and can also be edited by
hand (restart Clipin afterwards). Example:

```toml
buffer_seconds = 30
hotkey = "Alt+F10"            # e.g. "Ctrl+Shift+F12", "Win+Alt+R", "PrintScreen"
output_dir = 'C:\Users\me\Videos\Clips'
start_with_windows = false
check_updates = true          # look for a new release once a day

[video]
monitor = ""                  # "" = primary, or e.g. "\\.\DISPLAY2"
window_app = ""               # "" = whole monitor, or e.g. "game.exe"
capture_method = "dxgi"       # "dxgi" or "wgc"
fps = 60
bitrate_mbps = 20
max_height = 0                # 0 = native, or 1080, 720, ...
capture_cursor = true
keyframe_interval = 1         # seconds; clips start on a keyframe

[audio]
system_audio = true
system_volume = 100           # percent, 0-200
separate_tracks = true
bitrate_kbps = 160            # 96, 128, 160 or 192

[[audio.microphones]]
id = ""                       # "" = default microphone, or an endpoint id
name = "Default microphone"
volume = 100

[[audio.applications]]
exe = "discord.exe"           # executable name
name = ""                     # track name; "" = executable name
volume = 100
```

The log is written to `%LOCALAPPDATA%\Clipin\clipin.log`.

## Command line

These commands are meant for testing and troubleshooting:

```text
clipin --test-clip [seconds]  Record for the given time, save a clip, print CPU/RAM usage
clipin --probe <file.mp4>     Decode a clip with Media Foundation and print its streams
clipin --edit [file.mp4]      Open a clip (by default the newest one) and its folder in the editor
clipin --export <file.mp4> <mp4|m4a|mp3|wav> [start_s] [end_s] [tracks] [--merge]
                              Export part of a clip without the window
clipin --list-devices         List monitors and microphones (with their ids)
clipin --list-windows         List windows that can be recorded, with their executables
clipin --check-update         Look for a newer release on GitHub
```

Release builds are GUI applications; from PowerShell, pipe the output
(`clipin --list-devices | Out-Host`) so the prompt waits for it.

## Resource usage

Measured on Windows 10 22H2, i7-13700F, RTX 3060 Ti, 1080p monitor at 60 fps,
20 Mbps, 30 s buffer, system audio:

| | |
|---|---|
| CPU | about 0.02-0.1 % of the machine (0.5 % of one core) |
| RAM | about 45 MB plus the buffer (bitrate x length; 75 MB for 30 s at 20 Mbps) |
| GPU | video encoder about 20 %, 3D engine about 9 % (copy, cursor, color conversion) |

## Architecture

```text
capture (DXGI DD / WGC) -> BGRA texture -> D3D11 video processor (NV12, scaling)
  -> Media Foundation H.264 MFT (async, hardware) -> Annex B -> AVCC
  -> replay buffer (GOPs in memory)
WASAPI capture threads -> 48 kHz timeline per source -> mixer -> AAC MFT per track
  -> replay buffer
hotkey -> snapshot of the buffer -> MP4 muxer (moov first) -> file
```

All timestamps share the QueryPerformanceCounter clock, which is also what
WASAPI reports, so audio and video stay in sync.

## Known limitations

- HDR monitors are captured without HDR metadata.
- If a game changes the display mode, recording restarts and the buffer is
  cleared.

## Updates and releases

Clipin checks `https://api.github.com/repos/Buronn/clipin/releases/latest`
once a day (can be turned off in Settings > Updates). When a newer version
exists, an "Update" button appears at the bottom of the settings sidebar
(the tray menu also offers it). It downloads `clipin.exe` with a progress
bar, verifies it against the `clipin.exe.sha256` of the release, swaps it in
place of the running executable and restarts, opening the settings again to
show the result. Updates never show desktop notifications.

Releases are built by GitHub Actions: pushing a tag `vX.Y.Z` that matches
the version in `Cargo.toml` runs `.github/workflows/release.yml`, which
tests, builds and publishes the release with both files. Every push to
`main` runs formatting, clippy, tests and a build (`ci.yml`), and keeps the
executable as a workflow artifact.

```powershell
# after bumping version in Cargo.toml and committing
git tag v0.2.0
git push origin v0.2.0
```

## License

MIT. See [LICENSE](LICENSE).
