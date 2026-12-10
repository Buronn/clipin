//! Process resource usage (CPU and memory) sampled through Win32.

use std::time::Instant;

use anyhow::{Context, Result};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

const MIB: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy)]
pub struct ProcessUsage {
    /// CPU usage as a share of the whole machine (same scale as Task Manager).
    pub cpu_percent: f64,
    pub working_set_mib: f64,
}

pub struct ProcessSampler {
    logical_cpus: f64,
    last_wall: Instant,
    last_cpu_100ns: u64,
}

impl ProcessSampler {
    pub fn new() -> Result<Self> {
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1) as f64;
        Ok(Self {
            logical_cpus,
            last_wall: Instant::now(),
            last_cpu_100ns: process_cpu_time_100ns()?,
        })
    }

    /// Usage since the previous call to `sample` (or since creation).
    pub fn sample(&mut self) -> Result<ProcessUsage> {
        let now = Instant::now();
        let cpu = process_cpu_time_100ns()?;
        let wall_100ns = now.duration_since(self.last_wall).as_nanos() as f64 / 100.0;
        let cpu_percent = if wall_100ns > 0.0 {
            cpu.saturating_sub(self.last_cpu_100ns) as f64 / (wall_100ns * self.logical_cpus)
                * 100.0
        } else {
            0.0
        };
        self.last_wall = now;
        self.last_cpu_100ns = cpu;

        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) }
            .context("GetProcessMemoryInfo failed")?;
        Ok(ProcessUsage {
            cpu_percent,
            working_set_mib: counters.WorkingSetSize as f64 / MIB,
        })
    }
}

fn process_cpu_time_100ns() -> Result<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .context("GetProcessTimes failed")?;
    Ok(filetime_to_u64(kernel) + filetime_to_u64(user))
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}
