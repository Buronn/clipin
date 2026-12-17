//! Clipin: lightweight instant replay for Windows.

// Release builds are GUI applications (no console window at startup).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod autostart;
mod buffer;
mod capture;
mod clock;
mod config;
mod d3d;
mod demux;
mod edit;
mod engine;
mod hotkey;
mod logger;
mod mf;
mod mp4;
mod probe;
mod process;
mod stats;
mod ui;
mod update;
mod video;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::w;

use config::Config;
use engine::Engine;
use mf::ComGuard;
use stats::ProcessSampler;

const USAGE: &str = "\
Usage: clipin [command]

Without a command Clipin runs in the system tray.

Commands:
  --test-clip [seconds]  Record for the given time (default 10), save a clip and exit
  --edit [file.mp4]      Open a clip in the editor (the newest clip without a file)
  --export <file> <mp4|m4a|mp3|wav> [start_s] [end_s] [tracks] [--merge]
                         Cut and convert a clip without the editor
  --probe <file.mp4>     Decode a clip with Media Foundation and print its streams
  --list-devices         List monitors and microphones
  --list-windows         List windows that can be recorded and their executables
  --check-update         Look for a newer release on GitHub
  -h, --help             Show this help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The manifest already declares per-monitor DPI awareness; this only
    // matters when the manifest is missing (e.g. some test runners).
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };

    // Command-line tools print to the console they were started from.
    let console = !args.is_empty()
        && (cfg!(debug_assertions) || unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok());
    logger::init(
        &config::local_data_dir().join("clipin.log"),
        console || cfg!(debug_assertions),
    );

    let result = match args.first().map(String::as_str) {
        None => run_tray(),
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
        Some("--edit") => ui::editor::run_standalone(args.get(1).map(PathBuf::from)),
        Some("--export") => edit::run_cli(&args[1..]),
        Some("--list-devices") => list_devices(),
        Some("--list-windows") => {
            list_windows();
            Ok(())
        }
        Some("--check-update") => check_update(),
        Some(update::AFTER_UPDATE_FLAG) => {
            update::finish(
                args.get(1).and_then(|pid| pid.parse().ok()),
                args.get(2).map(String::as_str) == Some(update::SHOW_SETTINGS_FLAG),
            );
            run_tray()
        }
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

/// Normal mode: tray icon, hotkey and background recording.
fn run_tray() -> Result<()> {
    // One instance per user session; a second launch opens the settings
    // of the running one instead.
    let _mutex = unsafe { CreateMutexW(None, true, w!("Local\\Clipin.SingleInstance")) }
        .context("CreateMutexW failed")?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        ui::signal_existing_instance();
        return Ok(());
    }

    update::cleanup();
    let _com = ComGuard::sta()?;
    let path = Config::path();
    let config = match Config::load_or_create(&path) {
        Ok(config) => config,
        Err(e) => {
            // Keep the broken file for the user to fix; run with defaults.
            log_error!("{e:#}");
            ui::config_error_box(&format!(
                "The configuration file could not be read, so default settings are used \
                 until you save new ones.\n\n{e:#}"
            ));
            Config::default()
        }
    };
    log_info!(
        "Clipin {} starting, config {}",
        env!("CARGO_PKG_VERSION"),
        path.display()
    );
    ui::run(config, path)
}

fn check_update() -> Result<()> {
    println!("Current version: {}", update::CURRENT_VERSION);
    match update::check()? {
        Some(release) => println!(
            "New version {} available: {}",
            release.version, release.page
        ),
        None => println!("Up to date."),
    }
    Ok(())
}

fn list_windows() {
    for w in process::list_windows() {
        println!("  {:<28} {}", w.exe, w.title);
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
