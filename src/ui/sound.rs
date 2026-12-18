//! Short chimes played when a clip is saved, so there is feedback even while
//! a full-screen game hides the notifications.
//!
//! The sounds are synthesized once into in-memory WAV files and played with
//! PlaySound, which mixes them through the default output device.

use std::f32::consts::TAU;
use std::sync::OnceLock;

use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

const SAMPLE_RATE: u32 = 44_100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// Two rising notes (G5, C6).
    Saved,
    /// Two falling notes (E5, B4).
    Failed,
}

/// Plays a chime without waiting for it to finish.
pub fn play(chime: Chime) {
    static SAVED: OnceLock<Vec<u8>> = OnceLock::new();
    static FAILED: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = match chime {
        Chime::Saved => SAVED.get_or_init(|| wav(&synthesize(chime))),
        Chime::Failed => FAILED.get_or_init(|| wav(&synthesize(chime))),
    };
    // The buffers are static, so they outlive the asynchronous playback.
    let _ = unsafe {
        PlaySoundW(
            PCWSTR(wav.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        )
    };
}

/// Mono samples in -1..1.
fn synthesize(chime: Chime) -> Vec<f32> {
    // (frequency in Hz, start in seconds, gain)
    let notes: [(f32, f32, f32); 2] = match chime {
        Chime::Saved => [(783.99, 0.0, 0.8), (1046.50, 0.11, 1.0)],
        Chime::Failed => [(659.25, 0.0, 1.0), (493.88, 0.16, 1.0)],
    };
    let length = 0.75;
    let count = (length * SAMPLE_RATE as f32) as usize;
    let mut samples = vec![0.0f32; count];
    for (frequency, start, gain) in notes {
        let first = (start * SAMPLE_RATE as f32) as usize;
        for (i, sample) in samples.iter_mut().enumerate().skip(first) {
            let t = (i - first) as f32 / SAMPLE_RATE as f32;
            // Quick attack, bell-like exponential decay.
            let envelope = (t / 0.006).min(1.0) * (-t / 0.16).exp();
            let phase = TAU * frequency * t;
            let tone = phase.sin() + 0.18 * (2.0 * phase).sin() + 0.06 * (3.0 * phase).sin();
            *sample += gain * envelope * tone;
        }
    }
    // Fade out the tail so the sound never ends with a click.
    let fade = (0.08 * SAMPLE_RATE as f32) as usize;
    for (i, sample) in samples.iter_mut().rev().take(fade).enumerate() {
        *sample *= i as f32 / fade as f32;
    }
    // A gentle level, well below full scale.
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let scale = if peak > 0.0 { 0.35 / peak } else { 0.0 };
    samples.iter_mut().for_each(|s| *s *= scale);
    samples
}

/// A 16-bit mono PCM WAV file.
fn wav(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chimes_are_soft_and_click_free() {
        for chime in [Chime::Saved, Chime::Failed] {
            let samples = synthesize(chime);
            let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((peak - 0.35).abs() < 1e-3, "{chime:?} peak {peak}");
            assert!(samples[0].abs() < 1e-3);
            assert!(samples.last().unwrap().abs() < 1e-3);
            let bytes = wav(&samples);
            assert_eq!(&bytes[..4], b"RIFF");
            assert_eq!(&bytes[8..16], b"WAVEfmt ");
            let riff = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
            assert_eq!(riff + 8, bytes.len());
            let data = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
            assert_eq!(data, samples.len() * 2);
        }
    }
}
