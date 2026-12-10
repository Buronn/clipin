# Clipium

A lightweight, native instant replay recorder for Windows, written in Rust.

Clipium keeps recording your screen in the background into an in-memory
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
- System audio (WASAPI loopback) and any number of microphones, mixed into
  one track and optionally also stored as separate tracks for editing
  (DaVinci Resolve, Premiere, Vegas and Audacity show each track).
- Configurable replay length, resolution (downscaling on the GPU), frame
  rate, bitrates, monitor and capture method.
- Global hotkey (default `Alt+F10`), tray icon with menu, notification when a
  clip is saved (click it to show the file).
- Settings window built from native Win32 controls; settings are stored in a
  readable TOML file.
- Start with Windows (optional).

## Requirements

- Windows 10 version 1903 or later, 64-bit
- A GPU with a hardware H.264 encoder (NVENC, AMF or Quick Sync)
- To build: Rust stable with the MSVC toolchain (`x86_64-pc-windows-msvc`)
  and the Visual Studio Build Tools (C++ workload, Windows SDK)

## Building

```powershell
cargo build --release
```

The executable is `target\release\clipium.exe` (about 1 MB, no runtime
dependencies besides Windows).

## Usage

Run `clipium.exe`. It starts recording and adds a red dot icon to the
notification area.

- Press the hotkey (`Alt+F10` by default) to save the last N seconds.
- Right-click the tray icon for: Save clip, Open clips folder, Settings, Exit.
- Left-click the tray icon (or launch `clipium.exe` again) to open Settings.

Clips are saved to `%USERPROFILE%\Videos\Clips` by default, named
`Clip_YYYY-MM-DD_HH-MM-SS.mp4`.

### Audio tracks

| Sources enabled | Tracks in the MP4 |
|---|---|
| One | 1: that source |
| Several, "separate tracks" off | 1: mix of all sources |
| Several, "separate tracks" on | 1: mix, 2: system audio, 3+: one per microphone |

Regular players play track 1 (the mix); editors show all of them.

### Capture methods

| Method | Notes |
|---|---|
| Desktop Duplication (default) | No border. Monitors only. The cursor is drawn by Clipium. |
| Windows Graphics Capture | Windows 10 always draws a yellow border around the captured monitor (Windows 11 lets Clipium hide it). |

## Configuration

Settings live in `%APPDATA%\Clipium\config.toml` and can also be edited by
hand (restart Clipium afterwards). Example:

```toml
buffer_seconds = 30
hotkey = "Alt+F10"            # e.g. "Ctrl+Shift+F12", "Win+Alt+R", "PrintScreen"
output_dir = 'C:\Users\me\Videos\Clips'
start_with_windows = false

[video]
monitor = ""                  # "" = primary, or e.g. "\\.\DISPLAY2"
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
```

The log is written to `%LOCALAPPDATA%\Clipium\clipium.log`.

## Command line

These commands are meant for testing and troubleshooting:

```text
clipium --test-clip [seconds]  Record for the given time, save a clip, print CPU/RAM usage
clipium --probe <file.mp4>     Decode a clip with Media Foundation and print its streams
clipium --list-devices         List monitors and microphones (with their ids)
```

Release builds are GUI applications; from PowerShell, pipe the output
(`clipium --list-devices | Out-Host`) so the prompt waits for it.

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
- Window capture is not implemented yet (monitors only).
- If a game changes the display mode, recording restarts and the buffer is
  cleared.

## License

MIT. See [LICENSE](LICENSE).
