//! Shared timeline for audio and video.
//!
//! All timestamps in Clipium are in 100 ns units derived from
//! QueryPerformanceCounter. This is the same clock WASAPI uses for its QPC
//! positions and Windows Graphics Capture uses for SystemRelativeTime, so
//! audio and video can be synchronized without any conversion.

use std::sync::OnceLock;

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// 100 ns units per second.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

fn frequency() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut freq = 0i64;
        // Cannot fail on Windows XP and later.
        let _ = unsafe { QueryPerformanceFrequency(&mut freq) };
        freq.max(1)
    })
}

/// Current time on the shared timeline, in 100 ns units.
pub fn now() -> i64 {
    let mut counter = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    (i128::from(counter) * i128::from(TICKS_PER_SECOND) / i128::from(frequency())) as i64
}

/// Converts a count of samples at `rate` Hz to 100 ns units.
pub fn samples_to_ticks(samples: i64, rate: u32) -> i64 {
    (i128::from(samples) * i128::from(TICKS_PER_SECOND) / i128::from(rate)) as i64
}

/// Converts 100 ns units to a sample index at `rate` Hz (floor).
pub fn ticks_to_samples(ticks: i64, rate: u32) -> i64 {
    (i128::from(ticks) * i128::from(rate)).div_euclid(i128::from(TICKS_PER_SECOND)) as i64
}
