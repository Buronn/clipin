//! Clipium - phase 1: capture the primary monitor and report statistics.

mod capture;
mod d3d;
mod stats;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use thiserror::Error;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use capture::dxgi::DxgiCapture;
use capture::wgc::{WgcCapture, WgcOptions};
use capture::{Acquired, Backend, CaptureSource};
use stats::ProcessSampler;

const USAGE: &str = "\
Usage: clipium [options]

Options:
  --backend <wgc|dxgi>   Capture API (default: wgc)
  --fps <n>              Target output frame rate, 1-240 (default: 60)
  --duration <seconds>   Stop after this many seconds (default: until Ctrl+C)
  --no-cursor            Do not capture the mouse cursor (wgc only)
  --hide-border          Try to hide the yellow capture border (wgc, Windows 11 only)
  -h, --help             Show this help";

#[derive(Debug, Error)]
enum ArgsError {
    #[error("missing value for {0}")]
    MissingValue(&'static str),
    #[error("invalid value '{value}' for {flag}: {reason}")]
    InvalidValue {
        flag: &'static str,
        value: String,
        reason: String,
    },
    #[error("unknown argument '{0}'")]
    Unknown(String),
}

struct Args {
    backend: Backend,
    fps: u32,
    duration: Option<Duration>,
    capture_cursor: bool,
    hide_border: bool,
}

enum Command {
    Run(Args),
    Help,
}

fn parse_args() -> Result<Command, ArgsError> {
    let mut args = Args {
        backend: Backend::Wgc,
        fps: 60,
        duration: None,
        capture_cursor: true,
        hide_border: false,
    };

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--backend" => {
                let value = iter.next().ok_or(ArgsError::MissingValue("--backend"))?;
                args.backend = value.parse().map_err(|reason| ArgsError::InvalidValue {
                    flag: "--backend",
                    value: value.clone(),
                    reason,
                })?;
            }
            "--fps" => {
                let value = iter.next().ok_or(ArgsError::MissingValue("--fps"))?;
                let fps: u32 = value.parse().map_err(|_| ArgsError::InvalidValue {
                    flag: "--fps",
                    value: value.clone(),
                    reason: "not an integer".into(),
                })?;
                if !(1..=240).contains(&fps) {
                    return Err(ArgsError::InvalidValue {
                        flag: "--fps",
                        value,
                        reason: "must be between 1 and 240".into(),
                    });
                }
                args.fps = fps;
            }
            "--duration" => {
                let value = iter.next().ok_or(ArgsError::MissingValue("--duration"))?;
                let secs: f64 = value.parse().map_err(|_| ArgsError::InvalidValue {
                    flag: "--duration",
                    value: value.clone(),
                    reason: "not a number".into(),
                })?;
                if !secs.is_finite() || secs <= 0.0 {
                    return Err(ArgsError::InvalidValue {
                        flag: "--duration",
                        value,
                        reason: "must be greater than zero".into(),
                    });
                }
                args.duration = Some(Duration::from_secs_f64(secs));
            }
            "--no-cursor" => args.capture_cursor = false,
            "--hide-border" => args.hide_border = true,
            other => return Err(ArgsError::Unknown(other.to_string())),
        }
    }
    Ok(Command::Run(args))
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Command::Run(args)) => args,
        Ok(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<()> {
    // Physical pixel sizes; required for correct capture on scaled displays.
    // Fails harmlessly if the awareness was already set (e.g. by a manifest).
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.context("RoInitialize failed")?;

    let hmonitor = d3d::primary_monitor();
    let target = d3d::find_monitor_target(hmonitor)?;
    let gpu = d3d::create_device(&target.adapter)?;

    println!("Clipium {} - phase 1 (capture test)", env!("CARGO_PKG_VERSION"));
    println!("  adapter : {}", target.adapter_name);
    println!(
        "  monitor : {} ({}x{}, primary)",
        target.output_name, target.width, target.height
    );
    println!("  D3D11   : feature level {}", d3d::feature_level_name(gpu.feature_level));
    println!("  backend : {}", args.backend);
    println!("  target  : {} fps", args.fps);

    let mut source: Box<dyn CaptureSource> = match args.backend {
        Backend::Wgc => {
            let capture = WgcCapture::new(
                &gpu.device,
                &gpu.context,
                target.hmonitor,
                &WgcOptions {
                    capture_cursor: args.capture_cursor,
                    hide_border: args.hide_border,
                },
            )?;
            for warning in &capture.warnings {
                println!("  warning : {warning}");
            }
            Box::new(capture)
        }
        Backend::Dxgi => Box::new(DxgiCapture::new(&gpu.device, &gpu.context, &target.output)?),
    };

    let (w, h) = source.size();
    println!("  capture : {w}x{h}");
    println!("Press Ctrl+C to stop.\n");

    let running = Arc::new(AtomicBool::new(true));
    {
        let running = Arc::clone(&running);
        ctrlc::set_handler(move || running.store(false, Ordering::SeqCst))
            .context("cannot install Ctrl+C handler")?;
    }

    capture_loop(source.as_mut(), args, &running)
}

#[derive(Default, Clone, Copy)]
struct Counters {
    /// Distinct desktop images received from the capture API.
    captured: u64,
    /// Frames emitted at the target rate (what the encoder will receive).
    output: u64,
    /// Output frames that repeat the previous image (screen did not change).
    repeated: u64,
    /// Output ticks skipped because the loop fell behind.
    late: u64,
    /// Capture resets (resolution change, access lost).
    resets: u64,
}

impl Counters {
    fn add(&mut self, other: &Counters) {
        self.captured += other.captured;
        self.output += other.output;
        self.repeated += other.repeated;
        self.late += other.late;
        self.resets += other.resets;
    }
}

/// Runs a constant-rate loop: every 1/fps seconds one output frame is
/// produced, reusing the last image when the screen did not change. This is
/// the cadence the encoder will be fed with in phase 2.
fn capture_loop(source: &mut dyn CaptureSource, args: &Args, running: &AtomicBool) -> Result<()> {
    let interval = Duration::from_secs_f64(1.0 / f64::from(args.fps));
    let report_every = Duration::from_secs(1);

    let mut sampler = ProcessSampler::new()?;
    let start = Instant::now();
    let mut next_tick = start + interval;
    let mut next_report = start + report_every;
    let mut window = Counters::default();
    let mut total = Counters::default();
    let mut window_start = start;
    let mut peak_working_set: f64 = 0.0;

    while running.load(Ordering::SeqCst) {
        if let Some(limit) = args.duration {
            if start.elapsed() >= limit {
                break;
            }
        }

        // Wait for a new image, but never past the next output tick.
        let timeout = next_tick.saturating_duration_since(Instant::now());
        let got_new = match source.acquire(timeout)? {
            Acquired::NewFrame => {
                window.captured += 1;
                true
            }
            Acquired::NoChange => false,
            Acquired::Reset => {
                window.resets += 1;
                let (w, h) = source.size();
                println!("capture reset, size is now {w}x{h}");
                false
            }
        };

        let now = Instant::now();
        if now < next_tick {
            std::thread::sleep(next_tick - now);
        }

        // Emit one output frame for this tick.
        window.output += 1;
        if !got_new {
            window.repeated += 1;
        }
        next_tick += interval;

        // If we fell more than one tick behind, skip ahead instead of
        // bursting to catch up.
        let now = Instant::now();
        if now > next_tick + interval {
            let behind = now.duration_since(next_tick).as_secs_f64() / interval.as_secs_f64();
            window.late += behind as u64;
            next_tick = now + interval;
        }

        if now >= next_report {
            let elapsed = now.duration_since(window_start).as_secs_f64();
            let usage = sampler.sample()?;
            peak_working_set = peak_working_set.max(usage.working_set_mib);
            println!(
                "capture {:6.1} fps | output {:6.1} fps | repeated {:4} | late {:3} | CPU {:5.2}% | RAM {:6.1} MiB (private {:6.1} MiB)",
                window.captured as f64 / elapsed,
                window.output as f64 / elapsed,
                window.repeated,
                window.late,
                usage.cpu_percent,
                usage.working_set_mib,
                usage.private_mib,
            );
            total.add(&window);
            window = Counters::default();
            window_start = now;
            next_report = now + report_every;
        }
    }
    total.add(&window);

    let elapsed = start.elapsed().as_secs_f64();
    let overall = sampler.overall()?;
    println!("\nSummary over {elapsed:.1} s");
    println!(
        "  captured {} frames ({:.1} fps avg), output {} frames ({:.1} fps avg)",
        total.captured,
        total.captured as f64 / elapsed,
        total.output,
        total.output as f64 / elapsed
    );
    println!(
        "  repeated {}, late ticks {}, resets {}",
        total.repeated, total.late, total.resets
    );
    println!(
        "  CPU avg {:.2}% of machine | RAM now {:.1} MiB, peak {:.1} MiB, private {:.1} MiB",
        overall.cpu_percent,
        overall.working_set_mib,
        overall.peak_working_set_mib.max(peak_working_set),
        overall.private_mib
    );
    Ok(())
}
