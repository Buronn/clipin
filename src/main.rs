//! Clipium: lightweight instant replay for Windows.

mod audio;
mod buffer;
mod capture;
mod clock;
mod config;
mod d3d;
mod engine;
mod hotkey;
mod logger;
mod mf;
mod mp4;
mod probe;
mod stats;
mod video;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use config::Config;
use engine::Engine;
use mf::ComGuard;
use stats::ProcessSampler;

const USAGE: &str = "\
Usage: clipium [command]

Without a command Clipium runs in the system tray.

Commands:
  --test-clip [seconds]  Record for the given time (default 10), save a clip and exit
  --probe <file.mp4>     Decode a clip with Media Foundation and print its streams
  --list-devices         List monitors and microphones
  -h, --help             Show this help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    logger::init(&config::local_data_dir().join("clipium.log"), true);

    let result = match args.first().map(String::as_str) {
        None => Err(anyhow::anyhow!(
            "the tray application is not implemented yet"
        )),
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("--test-clip") => {
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
            test_clip(secs)
        }
        Some("--probe") => match args.get(1) {
            Some(path) => probe::run(&PathBuf::from(path)),
            None => Err(anyhow::anyhow!("--probe needs a file")),
        },
        Some("--list-devices") => list_devices(),
        Some(other) => {
            eprintln!("unknown argument '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log_error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn list_devices() -> Result<()> {
    let _com = ComGuard::mta()?;
    println!("Monitors:");
    for m in d3d::list_monitors()? {
        println!(
            "  {:<16} {}  [{}]",
            m.output_name,
            m.label(),
            m.adapter_name
        );
    }
    println!("Microphones:");
    for d in audio::devices::list_microphones()? {
        println!("  {}  [{}]", d.name, d.id);
    }
    Ok(())
}

/// Records for `secs` seconds with the current configuration, then saves a
/// clip of that length. Prints resource usage once per second.
fn test_clip(secs: u32) -> Result<()> {
    let _com = ComGuard::mta()?;
    let mut config = Config::load_or_create(&Config::path())?;
    config.buffer_seconds = secs.max(config::MIN_BUFFER_SECS);
    let settings = config.engine_settings();

    let running = Arc::new(AtomicBool::new(true));
    {
        let running = Arc::clone(&running);
        ctrlc::set_handler(move || running.store(false, Ordering::SeqCst))
            .context("cannot install Ctrl+C handler")?;
    }

    let engine = Engine::start(settings)?;
    let mut sampler = ProcessSampler::new()?;
    let start = Instant::now();
    // Extra time so the buffer holds a keyframe at or before the clip start.
    let total = Duration::from_secs(u64::from(secs) + 2);
    let mut peak_ram: f64 = 0.0;
    let mut cpu_samples = Vec::new();
    while start.elapsed() < total && running.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_secs(1));
        let usage = sampler.sample()?;
        peak_ram = peak_ram.max(usage.working_set_mib);
        cpu_samples.push(usage.cpu_percent);
        println!(
            "t={:4.0}s | captured {:5} | encoded {:5} | buffer {:5.1}s {:6.1} MiB | CPU {:5.2}% | RAM {:6.1} MiB",
            start.elapsed().as_secs_f64(),
            engine.status.frames_captured.load(Ordering::Relaxed),
            engine.status.frames_encoded.load(Ordering::Relaxed),
            engine.buffer.video_secs(),
            engine.buffer.memory_bytes() as f64 / (1024.0 * 1024.0),
            usage.cpu_percent,
            usage.working_set_mib,
        );
        if let Some(error) = engine.status.error() {
            println!("  error: {error}");
        }
    }

    println!("video: {}", engine.status.video_info());
    println!("audio: {}", engine.status.audio_info());
    let saved = engine::save_clip(&engine.buffer, secs, &config.output_dir)?;
    engine.stop();

    let avg_cpu =
        cpu_samples.iter().skip(2).sum::<f64>() / cpu_samples.len().saturating_sub(2).max(1) as f64;
    println!(
        "saved {} ({:.1} s, {:.1} MiB)",
        saved.path.display(),
        saved.duration_secs,
        saved.bytes as f64 / (1024.0 * 1024.0)
    );
    println!("CPU avg {avg_cpu:.2}% of machine (after warm-up), RAM peak {peak_ram:.1} MiB");
    Ok(())
}
