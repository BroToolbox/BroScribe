//! Echo-handling chain for the mic track (design §6.2, plan §4, §12.6, §14.5).
//!
//! align → (full AEC | residue gating | nothing) per setup. Full AEC is
//! accepted only when its measured ERLE reaches [`AEC_MIN_ERLE_DB`] on frames
//! shown to carry the system's sound; otherwise the chain gates the residue
//! and reports **degraded** mode (never an AEC pass). Gating requested for a
//! speakerphone with device echo cancellation is the designed mode for that
//! setup and is not degraded.
//!
//! Energy alone cannot tell echo from the user talking over continuous system
//! sound (music, a remote side that never pauses): the canceller's suppressor
//! and the gate would both take the user for echo. So the frames an ERLE is
//! measured on, and the frames to gate, must also correlate with the aligned
//! system track. An AEC pass without that proof is dropped (its output is not
//! kept). Gating without it, or without any mic sound where the system plays
//! (a muted mic), returns the mic untouched and reported as not processed; an
//! AEC output that missed the bar is not kept either.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::DspError;
use crate::activity::{VadConfig, energy_vad, frame_energies, frame_len};
use crate::aec::{AEC_MIN_ERLE_DB, measured_erle_from_energies, run_aec_aligned};
use crate::align::{AlignConfig, AlignedReference, Alignment, estimate_alignment};
use crate::fft::Correlator;
use crate::gate::{GateConfig, apply_gate, apply_gate_copy, gate_decisions_with_energies};
use crate::setup::Setup;

/// Echo handling for the mic track; also the audio-check recommendation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EchoHandling {
    None,
    ResidueGating,
    FullAec,
}

impl EchoHandling {
    /// Default handling per setup (design §5).
    pub fn for_setup(setup: Setup) -> Self {
        match setup {
            Setup::Headphones | Setup::BluetoothCall | Setup::InPerson => Self::None,
            Setup::SpeakerphoneAec => Self::ResidueGating,
            // A hybrid room hears the remote side through room speakers.
            Setup::SpeakersMic | Setup::HybridRoom => Self::FullAec,
        }
    }
}

/// Chain settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EchoConfig {
    /// Alignment settings; `min_peak` also bounds the normalised amplitude
    /// evidence used to accept echo processing.
    pub align: AlignConfig,
    /// Echo placed this long after the aligned reference (AEC causality).
    pub render_lead_ms: f64,
    /// Minimum ERLE to accept full AEC.
    pub min_erle_db: f32,
    /// AEC convergence time excluded from the ERLE estimate.
    pub convergence_s: f64,
    /// Mic frames quieter than this are excluded from the ERLE estimate.
    pub min_mic_dbfs: f32,
    pub vad: VadConfig,
    pub gate: GateConfig,
}

impl Default for EchoConfig {
    fn default() -> Self {
        Self {
            align: AlignConfig::default(),
            render_lead_ms: 10.0,
            min_erle_db: AEC_MIN_ERLE_DB,
            convergence_s: 2.0,
            min_mic_dbfs: -60.0,
            vad: VadConfig::default(),
            gate: GateConfig::default(),
        }
    }
}

/// What the chain did (stored with the processing metadata).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EchoReport {
    pub requested: EchoHandling,
    /// The handling whose effect is in [`EchoResult::mic`]; `None` when the
    /// mic is returned untouched.
    pub applied: EchoHandling,
    /// Full AEC was requested but not achieved.
    pub degraded: bool,
    /// Measured or the zero alignment (see [`Alignment::is_measured`]).
    pub alignment: Alignment,
    /// AEC ERLE estimate (dB), when AEC ran and the system track had speech.
    pub erle_db: Option<f32>,
    /// Fraction of system-active frames gated (0 when gating did not run).
    pub gated_fraction: f32,
    /// Fraction of 10 ms frames where the system track had sound.
    pub system_active_fraction: f32,
    /// Human-readable reason for a fallback.
    pub reason: Option<String>,
}

/// Processed mic track + report. The mic is borrowed from the input when the
/// chain left it untouched.
#[derive(Debug, Clone, PartialEq)]
pub struct EchoResult<'a> {
    pub mic: Cow<'a, [f32]>,
    pub report: EchoReport,
}

/// Runs the chain on mono `mic` and `system` tracks at one `rate` on one
/// timeline (the capture finalizer's output). The result has `mic.len()`
/// samples.
pub fn process_echo<'a>(
    mic: &'a [f32],
    system: &[f32],
    rate: u32,
    requested: EchoHandling,
    cfg: &EchoConfig,
) -> Result<EchoResult<'a>, DspError> {
    let frame = frame_len(rate);
    let mut sys_e = frame_energies(system, frame);
    sys_e.resize(mic.len().div_ceil(frame), 0.0);
    let system_active = energy_vad(&sys_e, &cfg.vad);
    let system_active_fraction = if system_active.is_empty() {
        0.0
    } else {
        system_active.iter().filter(|a| **a).count() as f32 / system_active.len() as f32
    };
    let mut report = EchoReport {
        requested,
        applied: EchoHandling::None,
        degraded: false,
        alignment: Alignment::zero(),
        erle_db: None,
        gated_fraction: 0.0,
        system_active_fraction,
        reason: None,
    };
    if requested == EchoHandling::None {
        return Ok(EchoResult {
            mic: Cow::Borrowed(mic),
            report,
        });
    }
    if system_active_fraction == 0.0 {
        report.reason = Some("system track has no sound: nothing to cancel".into());
        return Ok(EchoResult {
            mic: Cow::Borrowed(mic),
            report,
        });
    }

    let alignment = estimate_alignment(mic, system, rate, &cfg.align).unwrap_or_else(|| {
        report.reason = Some("system track does not correlate with the mic; zero alignment".into());
        Alignment::zero()
    });
    let lead_s = cfg.render_lead_ms / 1000.0;
    let ref_alignment = alignment.for_reference(cfg.align.outlier_s);
    let reference = AlignedReference::new(system, mic.len(), rate, &ref_alignment, lead_s);
    report.alignment = alignment;

    struct PrecomputedEnergies {
        mic: Vec<f32>,
        captured: Option<Vec<f32>>,
        reference: Vec<f32>,
        aligned_active: Option<Vec<bool>>,
    }

    // The track to gate: the mic itself, or the AEC output that missed the
    // bar (owned, so it is gated in place), plus any precomputed frame
    // energies from the AEC pass so gating avoids rescanning any track.
    let mut precomputed_energies: Option<PrecomputedEnergies> = None;
    let mut disproven_echo_mask: Option<Vec<bool>> = None;
    let try_direct = report.alignment.is_measured();
    let gate_input: Cow<'a, [f32]> = match requested {
        EchoHandling::None => unreachable!("returned above"),
        EchoHandling::ResidueGating => Cow::Borrowed(mic),
        EchoHandling::FullAec => {
            let track_len_s = mic.len() as f64 / f64::from(rate);
            let consistent_alignment = report
                .alignment
                .is_consistent_linear_fit(track_len_s, cfg.align.window_s);
            match run_aec_aligned(
                mic,
                &reference,
                rate,
                cfg.render_lead_ms.round() as i32,
                consistent_alignment,
                &system_active,
            ) {
                Ok(aec_out) => {
                    // Measure ERLE against the *aligned* system activity so
                    // large acoustic lags (up to 500 ms) align accurately with
                    // mic echo frames.
                    let aligned_active = energy_vad(&aec_out.ref_e, &cfg.vad);
                    let erle_m = measured_erle_from_energies(
                        &aec_out.before_e,
                        &aec_out.after_e,
                        &aligned_active,
                        cfg.convergence_s,
                        cfg.min_mic_dbfs,
                    );
                    report.erle_db = erle_m.erle_db;
                    match erle_m.erle_db {
                        Some(e) if e >= cfg.min_erle_db => {
                            if frames_carry_echo(
                                mic,
                                &reference,
                                &erle_m.measured,
                                rate,
                                cfg,
                                try_direct,
                            ) {
                                report.applied = EchoHandling::FullAec;
                                return Ok(EchoResult {
                                    mic: Cow::Owned(aec_out.cancelled),
                                    report,
                                });
                            }
                            disproven_echo_mask = Some(erle_m.measured);
                            // The canceller removed sound that is not the
                            // system's (near-end it took for echo): its output
                            // is dropped and the captured mic is gated.
                            report.degraded = true;
                            report.reason = Some(format!(
                                "AEC removed {e:.1} dB of mic sound that does not carry the \
                                 system track's sound: residue gating"
                            ));
                            precomputed_energies = Some(PrecomputedEnergies {
                                mic: aec_out.before_e,
                                captured: None,
                                reference: aec_out.ref_e,
                                aligned_active: Some(aligned_active),
                            });
                            Cow::Borrowed(mic)
                        }
                        other => {
                            report.degraded = true;
                            report.reason = Some(match other {
                                Some(e) => format!(
                                    "AEC ERLE {e:.1} dB below {:.1} dB: residue gating",
                                    cfg.min_erle_db
                                ),
                                // No echo-bearing frames to measure: never counts as a pass.
                                None => "AEC ERLE could not be measured: residue gating".into(),
                            });
                            precomputed_energies = Some(PrecomputedEnergies {
                                mic: aec_out.after_e,
                                captured: Some(aec_out.before_e),
                                reference: aec_out.ref_e,
                                aligned_active: Some(aligned_active),
                            });
                            Cow::Owned(aec_out.cancelled)
                        }
                    }
                }
                Err(e) => {
                    report.degraded = true;
                    report.reason = Some(format!("{e}: residue gating"));
                    Cow::Borrowed(mic)
                }
            }
        }
    };
    let decisions = match precomputed_energies.take() {
        Some(e) => gate_decisions_with_energies(
            &e.mic,
            e.captured.as_deref(),
            e.reference,
            e.aligned_active,
            &cfg.vad,
            &cfg.gate,
        ),
        None => {
            // `precomputed_energies` is `None` only when `gate_input` is the
            // unmodified `mic` (ResidueGating or FullAec error).
            let mic_e = frame_energies(&gate_input, frame);
            let ref_e = reference.frame_energies(frame);
            gate_decisions_with_energies(&mic_e, None, ref_e, None, &cfg.vad, &cfg.gate)
        }
    };
    let unproven = if decisions.erl_db.is_none() {
        Some("no mic sound where the system track plays")
    } else if !decisions.gated.contains(&true) {
        Some("no mic frame is explained by the system track")
    } else if disproven_echo_mask.as_deref() == Some(decisions.gated.as_slice()) {
        Some("the mic frames to gate do not carry the system track's sound")
    } else if frames_carry_echo(mic, &reference, &decisions.gated, rate, cfg, try_direct) {
        None
    } else {
        Some("the mic frames to gate do not carry the system track's sound")
    };
    if let Some(why) = unproven {
        return Ok(left_unprocessed(mic, report, why));
    }
    report.applied = EchoHandling::ResidueGating;
    report.gated_fraction = decisions.gated_fraction();
    // Avoid an extra full-track copy when gating the borrowed mic directly.
    let gated = match gate_input {
        Cow::Borrowed(src) => apply_gate_copy(src, &decisions.gated, rate, &cfg.gate),
        Cow::Owned(mut owned) => {
            apply_gate(&mut owned, &decisions.gated, rate, &cfg.gate);
            owned
        }
    };
    Ok(EchoResult {
        mic: Cow::Owned(gated),
        report,
    })
}

/// The mic as captured, reported as not processed because of `why` (after any
/// earlier reason).
fn left_unprocessed<'a>(mic: &'a [f32], mut report: EchoReport, why: &str) -> EchoResult<'a> {
    let why = format!("{why}: mic left unprocessed");
    report.reason = Some(match report.reason.take() {
        Some(prior) => format!("{prior}; {why}"),
        None => why,
    });
    EchoResult {
        mic: Cow::Borrowed(mic),
        report,
    }
}

/// Walks `ms` (starting at sample `start`) in contiguous per-frame slices so
/// callers avoid dividing `(start + n) / frame` per sample.
fn for_each_frame_slice(
    start: usize,
    mut rem: &[f32],
    frame: usize,
    frames: &[bool],
    mut f: impl FnMut(bool, &[f32]),
) {
    let mut pos = start;
    while !rem.is_empty() {
        let take = (frame - (pos % frame)).min(rem.len());
        f(frames[pos / frame], &rem[..take]);
        pos += take;
        rem = &rem[take..];
    }
}

#[inline]
fn dot_f64_8(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (ac, ar) = a[..n].as_chunks::<8>();
    let (bc, br) = b[..n].as_chunks::<8>();
    let mut acc = [0.0f64; 8];
    for (x, y) in ac.iter().zip(bc) {
        for lane in 0..8 {
            acc[lane] += f64::from(x[lane]) * f64::from(y[lane]);
        }
    }
    let mut sum = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    for (&x, &y) in ar.iter().zip(br) {
        sum += f64::from(x) * f64::from(y);
    }
    sum
}

/// Checks whether a single centered window carries echo at a causal lag in
/// `[min_lag, max_lag]`: tries a fast direct dot-product neighborhood around
/// the aligned `render_lead` lag first (exact lower bound on the full max),
/// falling back to the full FFT amplitude correlation when needed.
#[allow(clippy::too_many_arguments)]
fn window_carries_echo(
    mic: &[f32],
    reference: &AlignedReference<'_>,
    frames: &[bool],
    frame: usize,
    start: usize,
    end: usize,
    min_lag: isize,
    max_lag: usize,
    lead_lag: isize,
    min_peak: f64,
    try_direct: bool,
    correlator: &mut Correlator,
    m: &mut Vec<f32>,
    r: &mut Vec<f32>,
) -> bool {
    let ms = &mic[start..end];
    let win_len = ms.len();
    let mut count = 0usize;
    let mut mic_sum = 0.0f64;
    for_each_frame_slice(start, ms, frame, frames, |selected, slice| {
        if selected {
            count += slice.len();
            mic_sum += slice.iter().map(|&x| f64::from(x)).sum::<f64>();
        }
    });
    if count == 0 {
        return false;
    }
    r.resize(win_len, 0.0);
    reference.fill_range(start, r);
    let reference_sum: f64 = r.iter().map(|&y| f64::from(y)).sum();
    let mic_mean = (mic_sum / count as f64) as f32;
    let reference_mean = (reference_sum / win_len as f64) as f32;
    m.resize(win_len, 0.0);
    let mut m_energy = 0.0f64;
    let mut write_pos = 0usize;
    for_each_frame_slice(start, ms, frame, frames, |selected, slice| {
        let dst = &mut m[write_pos..write_pos + slice.len()];
        if selected {
            for (slot, &x) in dst.iter_mut().zip(slice) {
                let centered = x - mic_mean;
                m_energy += f64::from(centered) * f64::from(centered);
                *slot = centered;
            }
        } else {
            dst.fill(0.0);
        }
        write_pos += slice.len();
    });
    let mut r_energy = 0.0f64;
    for y in r.iter_mut() {
        *y -= reference_mean;
        r_energy += f64::from(*y) * f64::from(*y);
    }
    let scale = (r_energy * m_energy).sqrt();
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    // Fast direct check around the aligned render lead (±4 samples) when an
    // alignment was measured: any single lag reaching `min_peak` guarantees
    // the full lag max does too, skipping the FFT on echo-bearing tracks while
    // avoiding wasted speculative dot products on unaligned non-echo tracks.
    if try_direct {
        let max_lag_i = (max_lag as isize).min(win_len as isize - 1);
        let eff_min = min_lag.max(-max_lag_i);
        for delta in [0isize, -1, 1, -2, 2, -3, 3, -4, 4] {
            let lag = lead_lag + delta;
            if lag < eff_min || lag > max_lag_i {
                continue;
            }
            let dot = if lag >= 0 {
                let d = lag as usize;
                dot_f64_8(&r[..win_len - d], &m[d..])
            } else {
                let d = lag.unsigned_abs();
                dot_f64_8(&r[d..], &m[..win_len - d])
            };
            if dot.abs() / scale >= min_peak {
                return true;
            }
        }
    }
    correlator
        .amplitude_correlation_with_scale(r, m, min_lag, max_lag, scale)
        .is_some_and(|peak| peak >= min_peak)
}

/// Whether selected captured mic frames carry the system's sound at a
/// causal lag. Only the mic is masked: common mask edges and whitening
/// must not turn unrelated narrow-band signals into echo evidence.
fn frames_carry_echo(
    mic: &[f32],
    reference: &AlignedReference<'_>,
    frames: &[bool],
    rate: u32,
    cfg: &EchoConfig,
    try_direct: bool,
) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};

    let fs = f64::from(rate);
    let frame = frame_len(rate);
    let len = mic.len().min(reference.len());
    if len == 0 {
        return false;
    }
    let window = ((cfg.align.window_s * fs) as usize).clamp(1, len.max(1));
    let max_lag = (cfg.align.max_lag_s * fs) as usize;
    let min_lag = ((cfg.render_lead_ms / 1000.0 - 0.001) * fs).ceil() as isize;
    let lead_lag = (cfg.render_lead_ms / 1000.0 * fs).round() as isize;
    let min_peak = f64::from(cfg.align.min_peak);
    let spans: Vec<(usize, usize)> = (0..len)
        .step_by(window)
        .map(|s| {
            let end = (s + window).min(len);
            // A tiny tail cannot vouch for the whole recording. Overlap the
            // previous coverage so every evidence window has the same length.
            (end.saturating_sub(window), end)
        })
        .collect();
    // Check the first window inline: on real echo tracks it returns `true`
    // immediately without spawning worker threads.
    let mut correlator = Correlator::new();
    let (mut m, mut r) = (Vec::with_capacity(window), Vec::with_capacity(window));
    if let Some(&(start, end)) = spans.first()
        && window_carries_echo(
            mic,
            reference,
            frames,
            frame,
            start,
            end,
            min_lag,
            max_lag,
            lead_lag,
            min_peak,
            try_direct,
            &mut correlator,
            &mut m,
            &mut r,
        )
    {
        return true;
    }
    let rest = &spans[1..];
    if rest.is_empty() {
        return false;
    }
    let workers = if rest.len() >= 2 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 8)
            .min(rest.len())
    } else {
        1
    };
    if workers <= 1 {
        return rest.iter().any(|&(start, end)| {
            window_carries_echo(
                mic,
                reference,
                frames,
                frame,
                start,
                end,
                min_lag,
                max_lag,
                lead_lag,
                min_peak,
                try_direct,
                &mut correlator,
                &mut m,
                &mut r,
            )
        });
    }
    let found = AtomicBool::new(false);
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers {
            let found = &found;
            let next_idx = &next_idx;
            s.spawn(move || {
                let mut local_corr = Correlator::new();
                let mut local_m = Vec::with_capacity(window);
                let mut local_r = Vec::with_capacity(window);
                while !found.load(Ordering::Relaxed) {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some(&(start, end)) = rest.get(idx) else {
                        break;
                    };
                    if window_carries_echo(
                        mic,
                        reference,
                        frames,
                        frame,
                        start,
                        end,
                        min_lag,
                        max_lag,
                        lead_lag,
                        min_peak,
                        try_direct,
                        &mut local_corr,
                        &mut local_m,
                        &mut local_r,
                    ) {
                        found.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
    });
    found.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handling_per_setup() {
        assert_eq!(
            EchoHandling::for_setup(Setup::Headphones),
            EchoHandling::None
        );
        assert_eq!(
            EchoHandling::for_setup(Setup::SpeakerphoneAec),
            EchoHandling::ResidueGating
        );
        assert_eq!(
            EchoHandling::for_setup(Setup::SpeakersMic),
            EchoHandling::FullAec
        );
    }

    #[test]
    fn none_returns_input_unchanged() {
        let mic = vec![0.1f32; 1600];
        let out = process_echo(
            &mic,
            &mic,
            16_000,
            EchoHandling::None,
            &EchoConfig::default(),
        )
        .unwrap();
        assert_eq!(out.mic, mic);
        assert!(matches!(out.mic, Cow::Borrowed(_)));
        assert_eq!(out.report.applied, EchoHandling::None);
    }

    #[test]
    fn silent_system_track_skips_processing() {
        let mic = vec![0.1f32; 1600];
        let sys = vec![0.0f32; 1600];
        let out = process_echo(
            &mic,
            &sys,
            16_000,
            EchoHandling::FullAec,
            &EchoConfig::default(),
        )
        .unwrap();
        assert_eq!(out.mic, mic);
        assert!(matches!(out.mic, Cow::Borrowed(_)));
        assert!(!out.report.degraded);
    }

    #[test]
    fn unmeasurable_erle_is_degraded_not_a_pass() {
        // A silent mic leaves no frame to measure the echo reduction on, and
        // no echo path for the gate: nothing is applied.
        let mic = vec![0.0f32; 16_000 * 4];
        let mut seed = 1u32;
        let sys: Vec<f32> = (0..mic.len())
            .map(|n| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Half-second bursts of noise between silences.
                if (n / 8_000) % 2 == 0 {
                    (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
                } else {
                    0.0
                }
            })
            .collect();
        let out = process_echo(
            &mic,
            &sys,
            16_000,
            EchoHandling::FullAec,
            &EchoConfig::default(),
        )
        .unwrap();
        assert_eq!(out.report.erle_db, None);
        assert!(out.report.degraded, "{:?}", out.report);
        assert_eq!(out.report.applied, EchoHandling::None);
        assert_eq!(out.report.gated_fraction, 0.0);
        assert!(matches!(out.mic, Cow::Borrowed(_)));
        assert_eq!(out.mic, mic);
    }

    const RATE: u32 = 16_000;
    /// 37.5 ms, as a laptop speaker → mic path.
    const DELAY: usize = 600;

    /// The system track delayed by [`DELAY`] at -10.5 dB plus a noise floor.
    fn echo_of(system: &[f32], seed: u64) -> Vec<f32> {
        let mut mic = crate::synth::noise(system.len(), -75.0, seed);
        for (m, s) in mic[DELAY..].iter_mut().zip(system) {
            *m += 0.3 * s;
        }
        mic
    }

    #[test]
    fn muted_mic_gating_reports_nothing_applied() {
        // Exact digital zeros on the mic while the system track plays.
        let system = crate::synth::noise(4 * RATE as usize, -20.0, 31);
        let mic = vec![0.0f32; system.len()];
        let out = process_echo(
            &mic,
            &system,
            RATE,
            EchoHandling::ResidueGating,
            &EchoConfig::default(),
        )
        .unwrap();
        assert_eq!(out.report.requested, EchoHandling::ResidueGating);
        assert_eq!(out.report.applied, EchoHandling::None, "{:?}", out.report);
        assert!(!out.report.degraded);
        assert_eq!(out.report.gated_fraction, 0.0);
        let reason = out.report.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("mic left unprocessed"), "{reason}");
        assert!(matches!(out.mic, Cow::Borrowed(_)));
    }

    #[test]
    fn continuous_system_sound_is_handled_not_taken_for_silence() {
        // Music-like system sound with no pause at all.
        let system = crate::synth::noise(6 * RATE as usize, -20.0, 32);
        let mic = echo_of(&system, 33);
        let out = process_echo(
            &mic,
            &system,
            RATE,
            EchoHandling::ResidueGating,
            &EchoConfig::default(),
        )
        .unwrap();
        let report = &out.report;
        assert!(report.system_active_fraction > 0.95, "{report:?}");
        assert_eq!(report.applied, EchoHandling::ResidueGating, "{report:?}");
        assert!(report.alignment.is_measured());
        let err = (report.alignment.lag_s_at(3.0) - DELAY as f64 / f64::from(RATE)).abs();
        assert!(err < 1e-3, "alignment off by {err} s");
        assert!(report.gated_fraction > 0.8, "{report:?}");
        assert!(matches!(out.mic, Cow::Owned(_)));
        assert_eq!(out.mic.len(), mic.len());
    }

    /// The mic must come back as captured, with nothing reported applied.
    fn assert_untouched(mic: &[f32], system: &[f32], requested: EchoHandling) {
        let out = process_echo(mic, system, RATE, requested, &EchoConfig::default()).unwrap();
        let report = &out.report;
        assert!(report.system_active_fraction > 0.95, "{report:?}");
        assert_eq!(report.applied, EchoHandling::None, "{report:?}");
        assert_eq!(report.gated_fraction, 0.0);
        let reason = report.reason.as_deref().unwrap_or_default();
        assert!(reason.contains("mic left unprocessed"), "{reason}");
        assert!(matches!(out.mic, Cow::Borrowed(_)));
        assert_eq!(out.mic, mic);
    }

    #[test]
    fn user_talking_over_continuous_system_sound_is_never_gated() {
        // No echo at all and no echo-only frame: every system-active mic
        // frame is the user, whose level alone looks like an echo path.
        let system = crate::synth::noise(6 * RATE as usize, -20.0, 34);
        let mic = crate::synth::noise(system.len(), -22.0, 35);
        assert_untouched(&mic, &system, EchoHandling::ResidueGating);
        assert_untouched(&mic, &system, EchoHandling::FullAec);
    }

    #[test]
    fn a_short_tail_does_not_turn_unrelated_audio_into_echo() {
        let system = crate::synth::noise(RATE as usize * 61 / 10, -20.0, 34);
        let mic = crate::synth::noise(system.len(), -22.0, 35);
        let cfg = EchoConfig {
            align: AlignConfig {
                window_s: 2.0,
                hop_s: 2.0,
                ..AlignConfig::default()
            },
            ..EchoConfig::default()
        };
        for handling in [EchoHandling::FullAec, EchoHandling::ResidueGating] {
            let out = process_echo(&mic, &system, RATE, handling, &cfg).unwrap();
            assert_eq!(out.report.applied, EchoHandling::None, "{:?}", out.report);
            assert_eq!(out.report.gated_fraction, 0.0);
            assert!(matches!(out.mic, Cow::Borrowed(_)));
            assert_eq!(out.mic, mic);
        }
    }

    /// One sample of a 0.5-amplitude tone at 16 kHz.
    fn tone(hz: f32, n: usize) -> f32 {
        0.5 * (2.0 * std::f32::consts::PI * hz * n as f32 / 16e3).sin()
    }

    #[test]
    fn independent_tones_after_padding_keep_the_mic() {
        // A gap-free system tone; the mic is 1 s of offset padding, then
        // another tone that is not its echo.
        let len = 4 * RATE as usize;
        let system: Vec<f32> = (0..len).map(|n| tone(220.0, n)).collect();
        let mut mic = vec![0.0f32; len];
        for (n, m) in mic.iter_mut().enumerate().skip(RATE as usize) {
            *m = tone(330.0, n);
        }
        assert_untouched(&mic, &system, EchoHandling::FullAec);
        assert_untouched(&mic, &system, EchoHandling::ResidueGating);
    }

    #[test]
    fn a_delayed_tone_echo_is_still_reduced() {
        let system: Vec<f32> = (0..4 * RATE as usize).map(|n| tone(220.0, n)).collect();
        let mic = echo_of(&system, 36);
        let power = |samples: &[f32]| samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
        for handling in [EchoHandling::FullAec, EchoHandling::ResidueGating] {
            let out = process_echo(&mic, &system, RATE, handling, &EchoConfig::default()).unwrap();
            assert_ne!(out.report.applied, EchoHandling::None, "{:?}", out.report);
            assert!(power(&out.mic) < power(&mic), "{:?}", out.report);
        }
    }

    #[test]
    fn erle_measures_short_bursts_at_large_acoustic_lag() {
        // Short 250 ms system bursts with a 350 ms acoustic lag: unaligned
        // `system_active` would miss every burst in the mic, whereas measuring
        // ERLE against `aligned_active` aligns accurately and passes AEC.
        let mut spec = crate::synth::EchoSceneSpec::laptop(12.0);
        spec.echo_delay_s = 0.35;
        spec.far_spans = vec![
            (0.2, 2.6),
            (3.0, 3.25),
            (4.5, 4.75),
            (6.0, 6.25),
            (7.5, 7.75),
            (9.0, 9.25),
            (10.5, 10.75),
        ];
        spec.near_spans.clear();
        let scene = crate::synth::echo_scene(&spec);
        let out = process_echo(
            &scene.mic,
            &scene.system,
            scene.rate,
            EchoHandling::FullAec,
            &EchoConfig::default(),
        )
        .unwrap();
        assert_eq!(
            out.report.applied,
            EchoHandling::FullAec,
            "{:?}",
            out.report
        );
        let erle = out.report.erle_db.expect("measured aligned ERLE");
        assert!(erle >= AEC_MIN_ERLE_DB, "ERLE {erle:.1} dB");
    }

    fn make_delay_jump(
        total_s: usize,
        jump_s: usize,
        d_first: usize,
        d_second: usize,
        seed: u64,
    ) -> (Vec<f32>, Vec<f32>) {
        let total_samples = total_s * RATE as usize;
        let jump_sample = jump_s * RATE as usize;
        let system = crate::synth::noise(total_samples, -20.0, seed);
        let mut mic = crate::synth::noise(total_samples, -65.0, seed + 1);
        for i in d_first..jump_sample {
            mic[i] += 0.45 * system[i - d_first];
        }
        for i in jump_sample.max(d_second)..total_samples {
            mic[i] += 0.45 * system[i - d_second];
        }
        (system, mic)
    }

    fn assert_span_erle(label: &str, mic: &[f32], out: &[f32], from_frame: usize, to_frame: usize) {
        let n_frames = mic.len() / frame_len(RATE);
        let mut mask = vec![false; n_frames];
        mask[from_frame..to_frame].fill(true);
        let erle = crate::aec::erle_db(mic, out, RATE, &mask).expect(label);
        assert!(
            erle >= AEC_MIN_ERLE_DB,
            "{label} ERLE {erle:.1} dB < {AEC_MIN_ERLE_DB}"
        );
    }

    #[test]
    fn mid_call_delay_jump_keeps_adaptive_aec_and_cancels_both_halves() {
        let delay1 = (0.025 * f64::from(RATE)) as usize;
        let delay2 = (0.205 * f64::from(RATE)) as usize;
        let (system, mic) = make_delay_jump(36, 18, delay1, delay2, 91);
        let cfg = EchoConfig {
            align: AlignConfig {
                window_s: 10.0,
                hop_s: 10.0,
                ..AlignConfig::default()
            },
            ..EchoConfig::default()
        };
        let out = process_echo(&mic, &system, RATE, EchoHandling::FullAec, &cfg).unwrap();
        assert!(
            !out.report
                .alignment
                .is_consistent_linear_fit(36.0, cfg.align.window_s),
            "discontinuous delay jump must not bypass adaptive delay estimator: {:?}",
            out.report.alignment
        );
        assert_eq!(
            out.report.applied,
            EchoHandling::FullAec,
            "{:?}",
            out.report
        );
        assert_span_erle("first_half", &mic, &out.mic, 300, 1700);
        assert_span_erle("second_half", &mic, &out.mic, 2300, 3500);
    }

    #[test]
    fn mid_call_delay_jump_with_default_config_keeps_adaptive_aec_across_1_2_and_3_window_tracks() {
        // Production-default 30 s windows across 1-, 2-, and 3-window tracks with
        // upward (25 -> 205 ms) and downward (205 -> 25 ms) mid-call delay jumps.
        let delay1 = (0.025 * f64::from(RATE)) as usize;
        let delay2 = (0.205 * f64::from(RATE)) as usize;
        let cfg = EchoConfig::default();

        for (label, total_s, jump_s, d1, d2, seed, want_wins, span1, span2, check_6k_ppm) in [
            (
                "36s_1win_up",
                36,
                18,
                delay1,
                delay2,
                111u64,
                1,
                (300, 1700),
                (2300, 3500),
                false,
            ),
            (
                "60s_2win_up",
                60,
                30,
                delay1,
                delay2,
                121,
                2,
                (300, 2900),
                (3500, 5900),
                true,
            ),
            (
                "60s_2win_down",
                60,
                30,
                delay2,
                delay1,
                125,
                2,
                (300, 2900),
                (3500, 5900),
                true,
            ),
            (
                "90s_3win_up",
                90,
                60,
                delay1,
                delay2,
                131,
                3,
                (300, 5900),
                (6500, 8900),
                false,
            ),
            (
                "90s_3win_down",
                90,
                60,
                delay2,
                delay1,
                135,
                3,
                (300, 5900),
                (6500, 8900),
                false,
            ),
        ] {
            let (system, mic) = make_delay_jump(total_s, jump_s, d1, d2, seed);
            let out = process_echo(&mic, &system, RATE, EchoHandling::FullAec, &cfg).unwrap();
            assert_eq!(out.report.alignment.windows.len(), want_wins, "{label}");
            if check_6k_ppm {
                assert!(
                    out.report.alignment.windows.iter().all(|w| w.used),
                    "{label}"
                );
                assert!(
                    out.report.alignment.drift_ppm.abs() > 5_000.0,
                    "{label}: {:?}",
                    out.report.alignment
                );
            }
            assert!(
                !out.report
                    .alignment
                    .is_consistent_linear_fit(total_s as f64, cfg.align.window_s),
                "{label}: must not bypass adaptive delay estimator: {:?}",
                out.report.alignment
            );
            assert_eq!(
                out.report.applied,
                EchoHandling::FullAec,
                "{label}: {:?}",
                out.report
            );
            assert_span_erle(&format!("{label} before"), &mic, &out.mic, span1.0, span1.1);
            assert_span_erle(&format!("{label} after"), &mic, &out.mic, span2.0, span2.1);
        }
    }
}
