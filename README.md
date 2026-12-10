# Clipium

A lightweight, native instant replay recorder for Windows, written in Rust.

Clipium keeps recording your screen in the background into an in-memory buffer
of already-encoded video. When you press a hotkey, it saves the last N seconds
to an `.mp4` file. Everything uses Windows APIs directly (Windows Graphics
Capture / DXGI, Direct3D 11, Media Foundation): no external `ffmpeg.exe`.

## Status

Early development. Planned phases:

1. [x] Capture the primary monitor and report FPS and resource usage
2. [ ] Hardware H.264 encoding (Media Foundation) and a 10 s test `.mp4`
3. [ ] In-memory ring buffer of encoded GOPs and a global save hotkey
4. [ ] Tray icon, TOML configuration and save notification
5. [ ] System audio via WASAPI loopback
6. [ ] Microphone, monitor/window selection, start with Windows

## Requirements

- Windows 10 version 1903 or later (Windows 11 recommended)
- A GPU with a hardware H.264 encoder (NVENC, AMF or Quick Sync)
- Rust stable with the MSVC toolchain (`x86_64-pc-windows-msvc`)

## Building

```powershell
cargo build --release
```

## Usage (phase 1)

```text
clipium [options]

  --backend <wgc|dxgi>   Capture API (default: wgc)
  --fps <n>              Target output frame rate, 1-240 (default: 60)
  --duration <seconds>   Stop after this many seconds (default: until Ctrl+C)
  --no-cursor            Do not capture the mouse cursor (wgc only)
  --hide-border          Try to hide the yellow capture border (wgc, Windows 11 only)
```

The console prints, once per second, the rate of new frames delivered by the
capture API, the constant output rate, and the process CPU and memory usage.

## License

MIT. See [LICENSE](LICENSE).
