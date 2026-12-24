//! Echo-handling acceptance on synthetic fixtures (plan M4 §4, §9):
//! alignment error ≤ 1 ms, AEC ERLE ≥ 15 dB (or a documented degraded
//! fallback), residue-gating precision.

use broscribe_dsp::synth::{EchoSceneSpec, echo_scene};
use broscribe_dsp::{
    AEC_MIN_ERLE_DB, AlignConfig, EchoConfig, EchoHandling, erle_db, estimate_alignment,
    frame_energies, frame_len, process_echo,
};

fn db(e: f32) -> f32 {
    10.0 * e.max(1e-12).log10()
}

#[test]
fn alignment_error_within_1ms_with_drift_and_double_talk() {
    let mut spec = EchoSceneSpec::laptop(30.0);
    spec.drift_ppm = 100.0;
    spec.near_spans = vec![(6.0, 9.0), (16.0, 19.0), (25.0, 27.0)];
    let scene = echo_scene(&spec);
    let cfg = AlignConfig {
        window_s: 5.0,
        hop_s: 5.0,
        ..AlignConfig::default()
    };
    let a = estimate_alignment(&scene.mic, &scene.system, scene.rate, &cfg).expect("aligned");
    for t in [0.0, 7.5, 15.0, 22.5, 30.0] {
        let truth = spec.echo_delay_s - spec.drift_ppm * 1e-6 * t;
        let err_ms = (a.lag_s_at(t) - truth).abs() * 1000.0;
        assert!(
            err_ms <= 1.0,
            "t={t}: lag {:.4} s vs {truth:.4} s ({err_ms:.3} ms)",
            a.lag_s_at(t)
        );
    }
    assert!(
        (a.drift_ppm + spec.drift_ppm).abs() < 10.0,
        "drift {} ppm",
        a.drift_ppm
    );
}

#[test]
fn alignment_without_drift_is_sample_accurate() {
    let mut spec = EchoSceneSpec::laptop(20.0);
    spec.echo_delay_s = 0.0912;
    let scene = echo_scene(&spec);
    let a = estimate_alignment(
        &scene.mic,
        &scene.system,
        scene.rate,
        &AlignConfig::default(),
    )
    .expect("aligned");
    let err_ms = (a.lag_s_at(10.0) - 0.0912).abs() * 1000.0;
    assert!(err_ms <= 0.1, "{err_ms} ms");
}

#[test]
fn aec_erle_meets_bar_or_falls_back_degraded() {
    let mut spec = EchoSceneSpec::laptop(16.0);
    spec.near_spans = vec![(6.5, 8.5), (11.5, 13.5)];
    let scene = echo_scene(&spec);
    let rate = scene.rate;
    let cfg = EchoConfig::default();

    let result =
        process_echo(&scene.mic, &scene.system, rate, EchoHandling::FullAec, &cfg).unwrap();
    let erle = result.report.erle_db.expect("far-end-only ERLE measured");
    eprintln!("sonora AEC3 ERLE on the synthetic laptop fixture: {erle:.1} dB");
    eprintln!("chain report: {:?}", result.report);

    // Ground truth: far-end-only frames after 3 s of convergence.
    let frame = frame_len(rate);
    let far = frame_energies(&scene.system, frame);
    let near = frame_energies(&scene.near, frame);
    let mask: Vec<bool> = (0..far.len())
        .map(|k| k >= 300 && db(far[k]) > -50.0 && near[k] == 0.0)
        .collect();

    if erle >= AEC_MIN_ERLE_DB {
        assert_eq!(result.report.applied, EchoHandling::FullAec);
        assert!(!result.report.degraded);
        let gt_erle = erle_db(&scene.mic, &result.mic, rate, &mask).expect("far-end-only frames");
        assert!(
            gt_erle >= AEC_MIN_ERLE_DB,
            "ground-truth ERLE {gt_erle:.1} dB"
        );
    } else {
        // Documented fallback: AEC below the bar → residue gating, degraded.
        // Cross-check against ground-truth ERLE so a regression that
        // under-reports ERLE and falsely falls back cannot pass silently.
        assert_eq!(result.report.applied, EchoHandling::ResidueGating);
        assert!(result.report.degraded);
        // Without a bar the chain keeps the canceller's output.
        let no_bar = EchoConfig {
            min_erle_db: f32::NEG_INFINITY,
            ..cfg
        };
        let aec = process_echo(
            &scene.mic,
            &scene.system,
            rate,
            EchoHandling::FullAec,
            &no_bar,
        )
        .unwrap();
        assert_eq!(aec.report.applied, EchoHandling::FullAec);
        let gt_erle = erle_db(&scene.mic, &aec.mic, rate, &mask).expect("far-end-only frames");
        assert!(
            gt_erle < AEC_MIN_ERLE_DB,
            "reported ERLE {erle:.1} dB triggered fallback, but ground-truth ERLE was {gt_erle:.1} dB"
        );
    }
    // Near-end speech survives: energy over near-end frames stays within 6 dB.
    let near_mask: Vec<bool> = near.iter().map(|&e| db(e) > -40.0).collect();
    let loss = erle_db(&scene.mic, &result.mic, rate, &near_mask).expect("near-end frames");
    assert!(loss < 6.0, "near-end attenuated by {loss:.1} dB");
}

#[test]
fn residue_gating_precision_on_speakerphone_fixture() {
    let mut spec = EchoSceneSpec::laptop(20.0);
    // Device AEC leaves a residue 30 dB down.
    spec.echo_gain_db = -36.0;
    spec.far_spans = vec![(0.0, 6.0), (8.0, 14.0), (15.5, 20.0)];
    spec.near_spans = vec![(5.0, 9.0), (13.0, 16.5), (18.0, 19.0)];
    let scene = echo_scene(&spec);
    let rate = scene.rate;
    let result = process_echo(
        &scene.mic,
        &scene.system,
        rate,
        EchoHandling::ResidueGating,
        &EchoConfig::default(),
    )
    .unwrap();
    assert_eq!(result.report.applied, EchoHandling::ResidueGating);
    assert!(!result.report.degraded);

    let frame = frame_len(rate);
    let near = frame_energies(&scene.near, frame);
    let echo = frame_energies(&scene.echo, frame);
    let mic_in = frame_energies(&scene.mic, frame);
    let mic_out = frame_energies(&result.mic, frame);
    let gated: Vec<bool> = mic_in
        .iter()
        .zip(&mic_out)
        .map(|(i, o)| db(*i) - db(*o) > 10.0)
        .collect();

    // Precision: gated frames that carry clear user speech (10 dB over the residue).
    let n_gated = gated.iter().filter(|g| **g).count();
    let wrong = (0..gated.len())
        .filter(|&k| gated[k] && near[k] > 10.0 * (echo[k] + 1e-9))
        .count();
    let precision = 1.0 - wrong as f32 / n_gated.max(1) as f32;
    // Recall: residue-only frames (echo audible, no user) that were gated.
    let residue_only: Vec<usize> = (0..gated.len())
        .filter(|&k| near[k] == 0.0 && db(echo[k]) > -65.0)
        .collect();
    let recall = residue_only.iter().filter(|&&k| gated[k]).count() as f32
        / residue_only.len().max(1) as f32;
    eprintln!("gating: {n_gated} frames gated, precision {precision:.3}, recall {recall:.3}");
    assert!(precision >= 0.95, "precision {precision}");
    assert!(recall >= 0.7, "recall {recall}");
}

#[test]
fn headphones_setup_leaves_mic_untouched() {
    let scene = echo_scene(&EchoSceneSpec::laptop(5.0));
    let out = process_echo(
        &scene.mic,
        &scene.system,
        scene.rate,
        EchoHandling::for_setup(broscribe_dsp::Setup::Headphones),
        &EchoConfig::default(),
    )
    .unwrap();
    assert_eq!(out.mic, scene.mic);
}
