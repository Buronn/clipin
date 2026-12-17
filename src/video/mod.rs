//! Video pipeline: capture, GPU conversion, hardware encoding, buffering.
//!
//! Runs on its own thread at a constant frame rate. When the screen does not
//! change, the previous NV12 frame is encoded again (cheap for the encoder:
//! it becomes an almost empty P-frame).

pub mod convert;
pub mod encoder;
pub mod h264;
pub mod smartcut;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::buffer::{Packet, ReplayBuffer, VideoParams};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::capture::dxgi::DxgiCapture;
use crate::capture::wgc::{WgcCapture, WgcOptions, WgcTarget};
use crate::capture::{self, Acquired, Backend, CaptureSource};
use crate::clock::{self, TICKS_PER_SECOND};
use crate::engine::{Status, VideoTarget};
use crate::mf::{ComGuard, MfGuard};
use crate::process;
use crate::{d3d, log_error, log_info, log_warn};
use convert::VideoConverter;
use encoder::{EncodedFrame, EncoderConfig, H264Encoder};

#[derive(Clone, Debug, PartialEq)]
pub struct VideoSettings {
    /// GDI device name of the monitor; empty for the primary monitor.
    pub monitor: String,
    /// Executable whose main window is recorded instead of the monitor.
    pub window_app: Option<String>,
    pub backend: Backend,
    pub fps: u32,
    pub bitrate: u32,
    /// Maximum output height; None keeps the native resolution.
    pub max_height: Option<u32>,
    pub capture_cursor: bool,
    pub keyframe_interval_secs: u32,
}

/// Longest wait between two checks of the encoder event queue.
const WAIT_SLICE: Duration = Duration::from_millis(4);
/// How often a captured window is checked for moves, resizes and closing.
const WATCH_INTERVAL: Duration = Duration::from_millis(500);

enum SessionEnd {
    Stopped,
    Restart,
}

/// Thread entry point. Restarts the session on recoverable failures
/// (resolution change, device lost) until `stop` is set.
pub fn run(
    settings: VideoSettings,
    buffer: Arc<ReplayBuffer>,
    stop: Arc<AtomicBool>,
    status: Arc<Status>,
) {
    let _com = match ComGuard::mta() {
        Ok(guard) => guard,
        Err(e) => {
            status.set_error(format!("{e:#}"));
            return;
        }
    };
    let _mf = match MfGuard::start() {
        Ok(guard) => guard,
        Err(e) => {
            status.set_error(format!("{e:#}"));
            return;
        }
    };

    let mut failures = 0u32;
    while !stop.load(Ordering::SeqCst) {
        match session(&settings, &buffer, &stop, &status) {
            Ok(SessionEnd::Stopped) => break,
            Ok(SessionEnd::Restart) => {
                log_info!("video session restarting");
                failures = 0;
            }
            Err(e) => {
                failures += 1;
                log_error!("video pipeline failed: {e:#}");
                status.set_error(format!("{e:#}"));
                // Back off: 1 s, 2 s, ... up to 10 s.
                let wait = Duration::from_secs(u64::from(failures.min(10)));
                let until = Instant::now() + wait;
                while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

fn session(
    settings: &VideoSettings,
    buffer: &ReplayBuffer,
    stop: &AtomicBool,
    status: &Status,
) -> Result<SessionEnd> {
    // Window capture follows an application by executable name. While its
    // window is missing (not started yet, minimized) the monitor is
    // recorded, and the session restarts as soon as the window shows up.
    let window = settings.window_app.as_deref().and_then(|exe| {
        let hwnd = process::find_window(exe)?;
        let rect = capture::window_client_rect(hwnd)?;
        Some((hwnd, rect))
    });
    if let Some(exe) = &settings.window_app
        && window.is_none()
    {
        log_info!("no window of {exe} yet: recording the monitor meanwhile");
    }
    let target = match window {
        Some((hwnd, _)) => d3d::find_monitor_by_handle(unsafe {
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
        })?,
        None => d3d::find_monitor(&settings.monitor)?,
    };
    let gpu = d3d::create_device(&target.adapter)?;

    let monitor_size = (target.width, target.height);
    let mut source: Box<dyn CaptureSource> = match settings.backend {
        Backend::Wgc => {
            let wgc_target = match window {
                Some((hwnd, _)) => WgcTarget::Window(hwnd),
                None => WgcTarget::Monitor(target.hmonitor),
            };
            let capture = WgcCapture::new(
                &gpu.device,
                &gpu.context,
                wgc_target,
                &WgcOptions {
                    capture_cursor: settings.capture_cursor,
                    hide_border: true,
                },
            )?;
            for warning in &capture.warnings {
                log_warn!("{warning}");
            }
            Box::new(capture)
        }
        Backend::Dxgi => Box::new(DxgiCapture::new(
            &gpu.device,
            &gpu.context,
            &target,
            settings.capture_cursor,
        )?),
    };

    let input_size = source.size();
    // Desktop Duplication always captures the whole monitor: a window is
    // cropped out of it (no border, but overlapping windows show through).
    let crop_window = window.filter(|_| settings.backend == Backend::Dxgi);
    let mut crop = match crop_window {
        Some((_, rect)) => capture::clip_to_monitor(rect, target.origin, monitor_size)
            .unwrap_or_else(|| convert::full_rect(input_size)),
        None => convert::full_rect(input_size),
    };
    let crop_size = (
        (crop.right - crop.left) as u32,
        (crop.bottom - crop.top) as u32,
    );
    let output_size = convert::scaled_size(crop_size, settings.max_height);
    let mut converter = VideoConverter::new(
        &gpu.device,
        &gpu.context,
        input_size,
        crop,
        output_size,
        settings.fps,
    )?;
    let mut next_watch = Instant::now() + WATCH_INTERVAL;
    let mut encoder = H264Encoder::new(
        &gpu.device,
        &EncoderConfig {
            width: output_size.0,
            height: output_size.1,
            fps: settings.fps,
            bitrate: settings.bitrate,
            gop: settings.fps * settings.keyframe_interval_secs.max(1),
        },
    )?;

    let what = match (window, &settings.window_app) {
        (Some((hwnd, _)), Some(exe)) => {
            format!("window of {exe} ({})", process::window_title(hwnd))
        }
        _ => target.label(),
    };
    log_info!(
        "video: {what} on {} via {}, {}x{} -> {}x{} @ {} fps, {:.1} Mbps",
        target.adapter_name,
        settings.backend,
        crop_size.0,
        crop_size.1,
        output_size.0,
        output_size.1,
        settings.fps,
        f64::from(settings.bitrate) / 1e6
    );
    status.set_video_info(format!(
        "{}x{} @ {} fps, {}",
        output_size.0, output_size.1, settings.fps, encoder.name
    ));
    status.set_target(VideoTarget {
        monitor: target.output_name.clone(),
        window_exe: window.and(settings.window_app.clone()),
        waiting_for: settings.window_app.clone().filter(|_| window.is_none()),
    });
    status.clear_error();

    buffer.reset_video(VideoParams {
        width: output_size.0,
        height: output_size.1,
        sps: Vec::new(),
        pps: Vec::new(),
    });

    let fps = i64::from(settings.fps);
    let frame_ticks = TICKS_PER_SECOND / fps;
    let start_instant = Instant::now();
    let start_clock = clock::now();
    let tick_instant =
        |n: i64| start_instant + Duration::from_nanos((n as u64) * 1_000_000_000 / fps as u64);
    let tick_pts = |n: i64| start_clock + n * TICKS_PER_SECOND / fps;

    let mut tick: i64 = 1;
    // Whether the capture texture holds at least one frame.
    let mut has_frame = false;
    let mut encoded: Vec<EncodedFrame> = Vec::new();
    let mut parameter_sets: (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
    let mut last_pts = i64::MIN;
    let mut warned_reorder = false;

    while !stop.load(Ordering::SeqCst) {
        // Wait for the next tick in short slices, servicing the encoder in
        // between: an asynchronous encoder asks for input and hands out
        // output at its own pace, and only polling it once per tick would
        // cap it at exactly one frame per tick, leaving no room to catch up.
        let deadline = tick_instant(tick);
        let mut captured = false;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let slice = (deadline - now).min(WAIT_SLICE);
            if captured {
                std::thread::sleep(slice);
            } else {
                match source.acquire(slice)? {
                    Acquired::NewFrame => {
                        has_frame = true;
                        status.frames_captured.fetch_add(1, Ordering::Relaxed);
                        captured = true;
                    }
                    Acquired::NoChange => {}
                    Acquired::Reset => {
                        if source.size() != input_size {
                            return Ok(SessionEnd::Restart);
                        }
                    }
                }
            }
            encoder.pump(&mut encoded)?;
        }

        if has_frame {
            // Convert into a fresh pool texture every tick, even when the
            // screen did not change: resubmitting the same surface makes
            // the encoder wait for its previous use and halves throughput.
            let texture = converter.convert(source.texture())?;
            encoder.encode(&texture, tick_pts(tick), frame_ticks, &mut encoded)?;
        } else {
            encoder.pump(&mut encoded)?;
        }

        for frame in encoded.drain(..) {
            let unit = h264::to_access_unit(&frame.data);
            if let (Some(sps), Some(pps)) = (unit.sps, unit.pps)
                && (parameter_sets.0 != sps || parameter_sets.1 != pps)
            {
                parameter_sets = (sps.clone(), pps.clone());
                buffer.update_parameter_sets(sps, pps);
            }
            if unit.avcc.is_empty() {
                continue;
            }
            if frame.pts <= last_pts && !warned_reorder {
                // B-frames would need a composition offset table in the MP4.
                log_warn!("encoder output is not in presentation order (B-frames?)");
                warned_reorder = true;
            }
            last_pts = frame.pts;
            buffer.push_video(Packet {
                pts: frame.pts,
                duration: if frame.duration > 0 {
                    frame.duration
                } else {
                    frame_ticks
                },
                keyframe: frame.keyframe || unit.idr,
                data: unit.avcc.into(),
            });
            status.frames_encoded.fetch_add(1, Ordering::Relaxed);
        }

        if Instant::now() >= next_watch {
            next_watch = Instant::now() + WATCH_INTERVAL;
            if let Some(exe) = &settings.window_app {
                match window {
                    // Waiting for the application's window to appear.
                    None => {
                        if process::find_window(exe)
                            .and_then(capture::window_client_rect)
                            .is_some()
                        {
                            log_info!("window of {exe} found");
                            return Ok(SessionEnd::Restart);
                        }
                    }
                    Some((hwnd, _)) => {
                        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                            log_info!("window of {exe} closed");
                            return Ok(SessionEnd::Restart);
                        }
                    }
                }
            }
            // Follow a cropped window around the monitor; a new size or
            // another monitor needs a new pipeline.
            if let Some((hwnd, _)) = crop_window
                && let Some(rect) = capture::window_client_rect(hwnd)
            {
                let on_monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                match capture::clip_to_monitor(rect, target.origin, monitor_size) {
                    Some(moved) if on_monitor == target.hmonitor => {
                        let size = (
                            (moved.right - moved.left) as u32,
                            (moved.bottom - moved.top) as u32,
                        );
                        if size != crop_size {
                            return Ok(SessionEnd::Restart);
                        }
                        if moved != crop {
                            crop = moved;
                            converter.set_crop(crop);
                        }
                    }
                    _ => return Ok(SessionEnd::Restart),
                }
            }
        }

        // Next tick; skip ticks we are already late for instead of bursting.
        tick += 1;
        let behind = Instant::now().saturating_duration_since(tick_instant(tick));
        if behind > Duration::from_secs_f64(1.0 / fps as f64) {
            let skipped = (behind.as_secs_f64() * fps as f64) as i64;
            tick += skipped;
            status
                .frames_skipped
                .fetch_add(skipped as u64, Ordering::Relaxed);
        }
    }

    if encoder.dropped_inputs > 0 {
        log_warn!(
            "encoder dropped {} input frames (need-input events {}, output events {})",
            encoder.dropped_inputs,
            encoder.need_input_events,
            encoder.output_events
        );
    }
    drop(encoder);
    unsafe { gpu.context.Flush() };
    Ok(SessionEnd::Stopped)
}
