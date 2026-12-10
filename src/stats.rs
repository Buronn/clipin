//! Process resource usage (CPU and memory) sampled through Win32.

use std::time::Instant;

use anyhow::{Context, Result};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

const MIB: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy)]
pub struct ProcessUsage {
    /// CPU usage as a share of the whole machine (same scale as Task Manager).
    pub cpu_percent: f64,
    pub working_set_mib: f64,
    pub peak_working_set_mib: f64,
    pub private_mib: f64,
}

pub struct ProcessSampler {
    logical_cpus: f64,
    start_wall: Instant,
    start_cpu_100ns: u64,
    last_wall: Instant,
    last_cpu_100ns: u64,
}

impl ProcessSampler {
    pub fn new() -> Result<Self> {
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1) as f64;
        let now = Instant::now();
        let cpu = process_cpu_time_100ns()?;
        Ok(Self {
            logical_cpus,
            start_wall: now,
            start_cpu_100ns: cpu,
            last_wall: now,
            last_cpu_100ns: cpu,
        })
    }

    /// Usage since the previous call to `sample`.
    pub fn sample(&mut self) -> Result<ProcessUsage> {
        let now = Instant::now();
        let cpu = process_cpu_time_100ns()?;
        let cpu_percent = self.cpu_percent(self.last_wall, self.last_cpu_100ns, now, cpu);
        self.last_wall = now;
        self.last_cpu_100ns = cpu;
        memory_usage(cpu_percent)
    }

    /// Average usage since the sampler was created.
    pub fn overall(&self) -> Result<ProcessUsage> {
        let now = Instant::now();
        let cpu = process_cpu_time_100ns()?;
        let cpu_percent = self.cpu_percent(self.start_wall, self.start_cpu_100ns, now, cpu);
        memory_usage(cpu_percent)
    }

    fn cpu_percent(&self, from_wall: Instant, from_cpu: u64, to_wall: Instant, to_cpu: u64) -> f64 {
        let wall_100ns = to_wall.duration_since(from_wall).as_nanos() as f64 / 100.0;
        if wall_100ns <= 0.0 {
            return 0.0;
        }
        let cpu_100ns = to_cpu.saturating_sub(from_cpu) as f64;
        cpu_100ns / (wall_100ns * self.logical_cpus) * 100.0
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

fn memory_usage(cpu_percent: f64) -> Result<ProcessUsage> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    }
    .context("GetProcessMemoryInfo failed")?;
    Ok(ProcessUsage {
        cpu_percent,
        working_set_mib: counters.WorkingSetSize as f64 / MIB,
        peak_working_set_mib: counters.PeakWorkingSetSize as f64 / MIB,
        private_mib: counters.PrivateUsage as f64 / MIB,
    })
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}
