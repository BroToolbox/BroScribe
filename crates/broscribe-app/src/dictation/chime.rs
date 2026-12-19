//! Dictation chimes, synthesized in memory: short decaying tones, written
//! for BroScribe (no sampled or third-party audio).

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::Duration;

use broscribe_core::dictation_config::DictationSound;

pub const SAMPLE_RATE: u32 = 48_000;

/// When a chime plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    Start,
    Stop,
}

/// Mono samples of `sound` for `cue`: rising notes to start, falling to stop.
pub fn samples(sound: DictationSound, cue: Cue) -> Arc<[f32]> {
    // (frequency in Hz, start in s, length in s)
    let notes: &[(f32, f32, f32)] = match (sound, cue) {
        (DictationSound::Marimba, Cue::Start) => &[(784.0, 0.0, 0.16), (1046.5, 0.07, 0.2)],
        (DictationSound::Marimba, Cue::Stop) => &[(1046.5, 0.0, 0.16), (784.0, 0.07, 0.2)],
        (DictationSound::Pop, Cue::Start) => &[(880.0, 0.0, 0.09)],
        (DictationSound::Pop, Cue::Stop) => &[(660.0, 0.0, 0.09)],
    };
    let end = notes
        .iter()
        .map(|(_, start, length)| start + length)
        .fold(0.0, f32::max);
    let rate = SAMPLE_RATE as f32;
    let mut out = vec![0.0_f32; (end * rate).ceil() as usize];
    for &(frequency, start, length) in notes {
        let first = (start * rate) as usize;
        let count = (length * rate) as usize;
        for i in 0..count {
            let t = i as f32 / rate;
            // A soft attack, then an exponential decay; the octave partial
            // gives a struck-bar colour.
            let attack = (t / 0.004).min(1.0);
            let decay = (-t * 18.0).exp();
            let tone = (TAU * frequency * t).sin() + 0.25 * (TAU * 2.0 * frequency * t).sin();
            if let Some(sample) = out.get_mut(first + i) {
                *sample += 0.18 * attack * decay * tone;
            }
        }
    }
    out.into()
}

pub fn length(samples: &[f32]) -> Duration {
    Duration::from_secs_f64(samples.len() as f64 / f64::from(SAMPLE_RATE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chimes_are_short_quiet_and_distinct() {
        for sound in [DictationSound::Marimba, DictationSound::Pop] {
            let start = samples(sound, Cue::Start);
            let stop = samples(sound, Cue::Stop);
            assert!(length(&start) <= Duration::from_millis(300));
            assert!(start.iter().all(|s| s.abs() <= 0.5));
            assert_ne!(start, stop);
        }
    }
}
