//! WASAPI capture of one audio source (system loopback or microphone).
//!
//! Each source runs on its own thread and writes 48 kHz stereo float
//! samples into a buffer indexed by absolute sample position on the shared
//! QPC timeline. The mixer reads fixed blocks from that timeline, so sources
//! that deliver nothing (loopback during silence, unplugged microphone)
//! simply read as silence.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDevice, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CLSCTX_ALL, CoTaskMemFree};
use windows::core::HSTRING;

use super::{CHANNELS, Meter, SAMPLE_RATE};
use super::{app, devices};
use crate::clock;
use crate::mf::ComGuard;
use crate::{log_info, log_warn};

/// Timestamps closer than this to the expected position are treated as
/// contiguous (absorbs jitter); larger gaps insert silence.
const TOLERANCE_FRAMES: i64 = SAMPLE_RATE as i64 / 50; // 20 ms
/// Gaps longer than this restart the buffer instead of padding.
const MAX_GAP_FRAMES: i64 = SAMPLE_RATE as i64 * 5;
/// Never hold more than this many frames (the mixer should drain far sooner).
const MAX_BUFFER_FRAMES: usize = SAMPLE_RATE as usize * 5;
/// WASAPI buffer length (100 ns units).
const WASAPI_BUFFER: i64 = 1_000_000;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq)]
pub enum SourceKind {
    /// Loopback of the default output device.
    System,
    /// A capture device; empty id means the default microphone.
    Microphone { id: String },
    /// What one application plays, by executable name (e.g. "discord.exe").
    Application { exe: String },
}

/// State shared between a capture thread and the mixer.
pub struct SharedSource {
    pub name: String,
    pub in_mix: bool,
    pub meter: Arc<Meter>,
    volume: AtomicU32,
    timeline: Mutex<Timeline>,
}

impl SharedSource {
    pub fn new(name: String, volume: f32, in_mix: bool) -> Self {
        Self {
            name,
            in_mix,
            meter: Arc::new(Meter::default()),
            volume: AtomicU32::new(volume.to_bits()),
            timeline: Mutex::new(Timeline::default()),
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    #[allow(dead_code, reason = "volume changes currently restart the engine")]
    pub fn set_volume(&self, volume: f32) {
        self.volume.store(volume.to_bits(), Ordering::Relaxed);
    }

    fn push(&self, frame_index: i64, samples: &[f32]) {
        if let Ok(mut t) = self.timeline.lock() {
            t.push(frame_index, samples);
        }
    }

    /// Reads `frames` frames starting at `frame_index`, filling gaps with zeros.
    pub fn take(&self, frame_index: i64, frames: usize, out: &mut [f32]) {
        out.fill(0.0);
        if let Ok(mut t) = self.timeline.lock() {
            t.take(frame_index, frames, out);
        }
    }
}

/// Interleaved stereo samples anchored at an absolute frame index.
#[derive(Default)]
struct Timeline {
    start: Option<i64>,
    data: VecDeque<f32>,
}

impl Timeline {
    fn frames(&self) -> i64 {
        (self.data.len() / CHANNELS) as i64
    }

    fn push(&mut self, index: i64, samples: &[f32]) {
        let Some(start) = self.start else {
            self.start = Some(index);
            self.data.extend(samples);
            return;
        };
        let expected = start + self.frames();
        let diff = index - expected;
        let mut skip = 0usize;
        if !(-MAX_GAP_FRAMES..=MAX_GAP_FRAMES).contains(&diff) {
            // Discontinuity (device restarted, system resumed): start over.
            self.data.clear();
            self.start = Some(index);
        } else if diff > TOLERANCE_FRAMES {
            self.data
                .extend(std::iter::repeat_n(0.0, diff as usize * CHANNELS));
        } else if diff < -TOLERANCE_FRAMES {
            // Overlaps data already queued or consumed: drop the overlap.
            skip = ((-diff) as usize * CHANNELS).min(samples.len());
        }
        self.data.extend(&samples[skip..]);

        let excess = self.data.len().saturating_sub(MAX_BUFFER_FRAMES * CHANNELS);
        if excess > 0 {
            let excess = excess - excess % CHANNELS;
            self.data.drain(..excess);
            if let Some(s) = self.start.as_mut() {
                *s += (excess / CHANNELS) as i64;
            }
        }
    }

    fn take(&mut self, index: i64, frames: usize, out: &mut [f32]) {
        let Some(mut start) = self.start else { return };
        let end_wanted = index + frames as i64;

        // Discard samples before the block.
        if start < index {
            let drop = (index - start).min(self.frames());
            self.data.drain(..drop as usize * CHANNELS);
            start += drop;
        }
        if start >= index && start < end_wanted {
            let offset = (start - index) as usize;
            let count = (frames - offset).min(self.frames() as usize);
            for (i, sample) in self.data.drain(..count * CHANNELS).enumerate() {
                out[offset * CHANNELS + i] = sample;
            }
            start += count as i64;
        }
        if self.data.is_empty() {
            start = start.max(end_wanted);
        }
        self.start = Some(start);
    }
}

/// Capture thread entry point. Reopens the device on errors and follows
/// changes of the default device for default sources.
pub fn run(kind: SourceKind, shared: Arc<SharedSource>, stop: Arc<AtomicBool>) {
    let _com = match ComGuard::mta() {
        Ok(guard) => guard,
        Err(e) => {
            log_warn!("audio '{}': {e:#}", shared.name);
            return;
        }
    };
    let mut announced_error = false;
    while !stop.load(Ordering::SeqCst) {
        match capture_session(&kind, &shared, &stop) {
            Ok(()) => announced_error = false,
            Err(e) => {
                if !announced_error {
                    log_warn!("audio '{}' unavailable: {e:#}", shared.name);
                    announced_error = true;
                }
                let until = Instant::now() + Duration::from_secs(2);
                while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

fn open_device(kind: &SourceKind) -> Result<IMMDevice> {
    match kind {
        SourceKind::System => devices::default_device(eRender),
        SourceKind::Microphone { id } if id.is_empty() => devices::default_device(eCapture),
        SourceKind::Microphone { id } => {
            unsafe { devices::enumerator()?.GetDevice(&HSTRING::from(id.as_str())) }
                .context("microphone not found")
        }
        SourceKind::Application { .. } => {
            anyhow::bail!("applications are not audio endpoints")
        }
    }
}

fn follows_default(kind: &SourceKind) -> bool {
    match kind {
        SourceKind::System => true,
        SourceKind::Microphone { id } => id.is_empty(),
        SourceKind::Application { .. } => false,
    }
}

/// Format conversion needed when the device does not accept our format.
struct Converter {
    channels: usize,
    rate: u32,
    /// Fractional read position for linear resampling.
    position: f64,
    previous: [f32; CHANNELS],
}

impl Converter {
    fn convert(&mut self, input: &[f32], out: &mut Vec<f32>) {
        // Channel mapping to stereo.
        let frames = input.len() / self.channels;
        let mut stereo = Vec::with_capacity(frames * CHANNELS);
        for frame in input.chunks_exact(self.channels) {
            let left = frame[0];
            let right = if self.channels > 1 {
                frame[1]
            } else {
                frame[0]
            };
            stereo.push(left);
            stereo.push(right);
        }
        if self.rate == SAMPLE_RATE {
            out.extend_from_slice(&stereo);
            return;
        }
        // Linear resampling, continuous across packets.
        let step = f64::from(self.rate) / f64::from(SAMPLE_RATE);
        let sample_at = |i: isize, c: usize, prev: &[f32; CHANNELS]| -> f32 {
            if i < 0 {
                prev[c]
            } else {
                stereo[i as usize * CHANNELS + c]
            }
        };
        while self.position < frames as f64 - 1.0 {
            let i = self.position.floor() as isize;
            let frac = (self.position - i as f64) as f32;
            for c in 0..CHANNELS {
                let a = sample_at(i, c, &self.previous);
                let b = sample_at(i + 1, c, &self.previous);
                out.push(a + (b - a) * frac);
            }
            self.position += step;
        }
        self.position -= frames as f64;
        if frames > 0 {
            for c in 0..CHANNELS {
                self.previous[c] = stereo[(frames - 1) * CHANNELS + c];
            }
        }
    }
}

fn capture_session(kind: &SourceKind, shared: &SharedSource, stop: &AtomicBool) -> Result<()> {
    if let SourceKind::Application { exe } = kind {
        return app_session(exe, shared, stop);
    }
    let device = open_device(kind)?;
    let device_id = devices::device_id(&device)?;
    let loopback = if *kind == SourceKind::System {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        0
    };

    // Prefer letting Windows convert to 48 kHz stereo float; fall back to the
    // device mix format (always float in shared mode) and convert here.
    let (client, mut converter) = match init_converted(&device, loopback) {
        Ok(client) => (client, None),
        Err(first) => {
            let (client, converter) = init_mix_format(&device, loopback)
                .with_context(|| format!("auto-conversion failed ({first:#})"))?;
            (client, Some(converter))
        }
    };
    run_stream(
        &client,
        kind,
        shared,
        stop,
        &device_id,
        converter.as_mut(),
        None,
    )
}

fn init_converted(device: &IMMDevice, loopback: u32) -> Result<IAudioClient> {
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.context("IAudioClient activation failed")?;
    initialize_float(&client, loopback)?;
    Ok(client)
}

/// Initializes a shared-mode client delivering 48 kHz stereo float,
/// letting Windows convert from whatever the source produces.
fn initialize_float(client: &IAudioClient, loopback: u32) -> Result<()> {
    let wanted = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 4,
        nBlockAlign: (CHANNELS * 4) as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags =
        loopback | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            WASAPI_BUFFER,
            0,
            &wanted,
            None,
        )
    }
    .context("IAudioClient::Initialize (48 kHz float) failed")
}

/// Captures one application. The audio of its whole process tree is
/// recorded, so multi-process apps (browsers, Discord) work from the root.
fn app_session(exe: &str, shared: &SharedSource, stop: &AtomicBool) -> Result<()> {
    let pid = *crate::process::root_processes(exe)
        .first()
        .ok_or_else(|| anyhow::anyhow!("{exe} is not running"))?;
    let client = app::activate(pid)?;
    initialize_float(&client, AUDCLNT_STREAMFLAGS_LOOPBACK)?;
    log_info!("audio '{}': capturing {exe} (pid {pid})", shared.name);
    run_stream(
        &client,
        &SourceKind::Application { exe: exe.into() },
        shared,
        stop,
        "",
        None,
        Some(pid),
    )
}

fn init_mix_format(device: &IMMDevice, loopback: u32) -> Result<(IAudioClient, Converter)> {
    // A client cannot be initialized twice, so always start from a new one.
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.context("IAudioClient activation failed")?;
    let mix = unsafe { client.GetMixFormat() }.context("GetMixFormat failed")?;
    let format = unsafe { std::ptr::read_unaligned(mix) };
    let tag = u32::from(format.wFormatTag);
    let is_float = tag == WAVE_FORMAT_IEEE_FLOAT
        || (tag == WAVE_FORMAT_EXTENSIBLE && {
            let ext = unsafe { std::ptr::read_unaligned(mix as *const WAVEFORMATEXTENSIBLE) };
            let sub_format = ext.SubFormat;
            sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        });
    let bits = format.wBitsPerSample;
    let init = if is_float && bits == 32 {
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                loopback,
                WASAPI_BUFFER,
                0,
                mix,
                None,
            )
        }
        .context("IAudioClient::Initialize (mix format) failed")
    } else {
        Err(anyhow::anyhow!(
            "unsupported device mix format ({bits}-bit, tag {tag})"
        ))
    };
    unsafe { CoTaskMemFree(Some(mix as *const _)) };
    init?;
    Ok((
        client,
        Converter {
            channels: usize::from(format.nChannels.max(1)),
            rate: format.nSamplesPerSec,
            position: 0.0,
            previous: [0.0; CHANNELS],
        },
    ))
}

fn run_stream(
    client: &IAudioClient,
    kind: &SourceKind,
    shared: &SharedSource,
    stop: &AtomicBool,
    device_id: &str,
    mut converter: Option<&mut Converter>,
    app_pid: Option<u32>,
) -> Result<()> {
    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.context("IAudioCaptureClient unavailable")?;
    unsafe { client.Start() }.context("IAudioClient::Start failed")?;
    log_info!("audio '{}' started", shared.name);
    shared.meter.set_active(true);

    let channels = converter.as_ref().map(|c| c.channels).unwrap_or(CHANNELS);
    let mut converted = Vec::new();
    let mut next_default_check = Instant::now() + DEFAULT_CHECK_INTERVAL;

    let result = (|| -> Result<()> {
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(POLL_INTERVAL);
            loop {
                let pending =
                    unsafe { capture.GetNextPacketSize() }.context("GetNextPacketSize failed")?;
                if pending == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                unsafe {
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                }
                .context("GetBuffer failed")?;

                let count = frames as usize * channels;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let input: Vec<f32> = if silent {
                    vec![0.0; count]
                } else {
                    unsafe { std::slice::from_raw_parts(data as *const f32, count) }.to_vec()
                };
                unsafe { capture.ReleaseBuffer(frames) }.context("ReleaseBuffer failed")?;

                // QPC position is the time of the first frame, in 100 ns
                // units. Fall back to "now" if the source gives none.
                let ticks = if qpc != 0 {
                    qpc as i64
                } else {
                    clock::now() - clock::samples_to_ticks(i64::from(frames), SAMPLE_RATE)
                };
                let index = clock::ticks_to_samples(ticks, SAMPLE_RATE);
                match converter.as_deref_mut() {
                    Some(conv) => {
                        converted.clear();
                        conv.convert(&input, &mut converted);
                        shared.push(index, &converted);
                    }
                    None => shared.push(index, &input),
                }
            }

            if let Some(pid) = app_pid
                && Instant::now() >= next_default_check
            {
                next_default_check = Instant::now() + DEFAULT_CHECK_INTERVAL;
                if !crate::process::is_running(pid) {
                    log_info!("audio '{}': application closed", shared.name);
                    return Ok(());
                }
            }
            if follows_default(kind) && Instant::now() >= next_default_check {
                next_default_check = Instant::now() + DEFAULT_CHECK_INTERVAL;
                let flow = if *kind == SourceKind::System {
                    eRender
                } else {
                    eCapture
                };
                if let Ok(current) = devices::default_device(flow)
                    && devices::device_id(&current).ok().as_deref() != Some(device_id)
                {
                    log_info!("audio '{}': default device changed", shared.name);
                    return Ok(());
                }
            }
        }
        Ok(())
    })();

    let _ = unsafe { client.Stop() };
    shared.meter.set_active(false);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_pads_gaps_and_reads_silence() {
        let mut t = Timeline::default();
        t.push(1000, &[1.0; 2 * 10]);
        // Gap of 1000 frames (> tolerance) gets zero padded.
        t.push(2010, &[2.0; 2 * 10]);
        let mut out = vec![9.0; 2 * 20];
        t.take(1000, 20, &mut out);
        assert!(out[..20].iter().all(|&s| s == 1.0));
        assert!(out[20..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn timeline_block_before_data_is_silent() {
        let mut t = Timeline::default();
        t.push(500, &[1.0; 2 * 4]);
        let mut out = vec![9.0; 2 * 4];
        out.fill(0.0);
        t.take(498, 4, &mut out);
        assert_eq!(out, vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0]);
    }
}
