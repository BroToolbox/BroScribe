use super::metrics::{normalize_words as words, *};
use super::worker::{WORKER_SCHEMA_VERSION, WorkerOptions, WorkerReport, run_worker};
use super::*;
use crate::testutil::Fixture;
use broscribe_core::config::Config;
use broscribe_core::schema::{Segment, Source, Speaker, Word};
use broscribe_core::{PersonId, SpeakerId};
use broscribe_models::DiarSegment;
use broscribe_models::fakes::FakeModelProvider;
use broscribe_platform::ProcessUsage;
use broscribe_platform::fakes::FakeResourceUsage;

fn turn(start: f64, end: f64, label: &str) -> LabelledTurn {
    LabelledTurn {
        start,
        end,
        label: label.to_owned(),
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

// ---- WER ----

#[test]
fn normalisation_drops_case_and_punctuation_and_keeps_numbers_as_written() {
    assert_eq!(
        words("Hello, World! It's 3.5 percent of 1,000 — well-known."),
        [
            "hello", "world", "its", "3.5", "percent", "of", "1,000", "well", "known"
        ]
    );
    assert_eq!(words("Olá, ÉPOCA"), ["olá", "época"]);
    // Numbers are never spelled out.
    assert_ne!(words("three"), words("3"));
}

#[test]
fn wer_counts_substitutions_deletions_and_insertions() {
    let e = word_errors(&words("a b c d"), &words("a x c d e"));
    assert_eq!(
        (
            e.substitutions,
            e.deletions,
            e.insertions,
            e.reference_words
        ),
        (1, 0, 1, 4)
    );
    assert_eq!(e.wer().get(), Some(0.5));
    let e = word_errors(&words("a b c"), &words(""));
    assert_eq!((e.deletions, e.edits()), (3, 3));
    assert_eq!(e.wer().get(), Some(1.0));
    let e = word_errors(&words("one two"), &words("One, two."));
    assert_eq!(e.wer().get(), Some(0.0));
    // No reference words: unavailable, never zero.
    let e = word_errors(&[], &words("noise"));
    assert!(e.wer().get().is_none());
}

#[test]
fn corpus_wer_sums_edits_over_reference_words() {
    let mut total = WordErrors::default();
    total.add(&word_errors(&words("a b"), &words("a b")));
    total.add(&word_errors(&words("c d e f"), &words("c x e")));
    // 2 edits over 6 words.
    assert!(close(total.wer().get().unwrap(), 2.0 / 6.0));
}

// ---- DER / JER ----

#[test]
fn der_is_zero_for_a_perfect_hypothesis_under_any_labels() {
    let reference = [turn(0.0, 10.0, "A"), turn(10.0, 20.0, "B")];
    let swapped = [turn(0.0, 10.0, "S2"), turn(10.0, 20.0, "S1")];
    for collar in [0.0, COLLAR_S] {
        let e = diarization_errors(&reference, &swapped, (0.0, 20.0), collar);
        assert!(close(e.der().get().unwrap(), 0.0), "{e:?}");
        assert!(close(e.jer().get().unwrap(), 0.0));
    }
}

#[test]
fn der_components_on_synthetic_references() {
    let reference = [turn(0.0, 10.0, "A"), turn(10.0, 20.0, "B")];
    // One cluster for both people: half the speech is confused.
    let one = [turn(0.0, 20.0, "S1")];
    let e = diarization_errors(&reference, &one, (0.0, 20.0), 0.0);
    assert!(close(e.confusion_s, 10.0) && close(e.reference_s, 20.0));
    assert!(close(e.der().get().unwrap(), 0.5));
    // With the 0.25 s collar around 0, 10 and 20: 1 s is not scored, and
    // 9.5 s of each person remain.
    let e = diarization_errors(&reference, &one, (0.0, 20.0), COLLAR_S);
    assert!(close(e.reference_s, 19.0), "{e:?}");
    assert!(close(e.confusion_s, 9.5));
    // Missed speech.
    let half = [turn(0.0, 10.0, "S1")];
    let e = diarization_errors(&reference, &half, (0.0, 20.0), 0.0);
    assert!(close(e.missed_s, 10.0) && close(e.der().get().unwrap(), 0.5));
    // False alarm beyond the reference speech.
    let extra = [
        turn(0.0, 10.0, "S1"),
        turn(10.0, 20.0, "S2"),
        turn(20.0, 25.0, "S3"),
    ];
    let e = diarization_errors(&reference, &extra, (0.0, 25.0), 0.0);
    assert!(close(e.false_alarm_s, 5.0) && close(e.der().get().unwrap(), 0.25));
}

#[test]
fn overlapping_reference_speech_is_scored_per_speaker() {
    let reference = [turn(0.0, 10.0, "A"), turn(5.0, 10.0, "B")];
    let hyp = [turn(0.0, 10.0, "S1")];
    let e = diarization_errors(&reference, &hyp, (0.0, 10.0), 0.0);
    assert!(close(e.reference_s, 15.0));
    assert!(close(e.missed_s, 5.0));
    assert!(close(e.der().get().unwrap(), 1.0 / 3.0));
}

#[test]
fn jer_averages_reference_speakers() {
    let reference = [turn(0.0, 10.0, "A"), turn(10.0, 20.0, "B")];
    let hyp = [turn(0.0, 5.0, "S1"), turn(10.0, 20.0, "S2")];
    let e = diarization_errors(&reference, &hyp, (0.0, 20.0), 0.0);
    // A: 1 - 5/10; B: 0.
    assert_eq!(e.jer_speakers, 2);
    assert!(close(e.jer().get().unwrap(), 0.25));
    // No reference speech: unavailable, never zero.
    let e = diarization_errors(&[], &hyp, (0.0, 20.0), 0.0);
    assert!(e.der().get().is_none() && e.jer().get().is_none());
}

#[test]
fn assignment_maximises_total_overlap() {
    // Greedy would take (0,0)=5 and then (1,1)=1: total 6; optimal 4 + 4.
    let w = vec![vec![5.0, 4.0], vec![4.0, 1.0]];
    assert_eq!(max_assignment(&w), vec![Some(1), Some(0)]);
    // More rows than columns; zero-weight pairs stay unmapped.
    let w = vec![vec![1.0], vec![3.0], vec![0.0]];
    assert_eq!(max_assignment(&w), vec![None, Some(0), None]);
    let w = vec![vec![0.0, 0.0]];
    assert_eq!(max_assignment(&w), vec![None]);
    assert!(max_assignment(&[]).is_empty());
}

#[test]
fn clusters_per_true_speaker_counts_over_segmentation() {
    let reference = [turn(0.0, 10.0, "A"), turn(10.0, 20.0, "B")];
    let hyp = [
        turn(0.0, 5.0, "S1"),
        turn(5.0, 10.0, "S2"),
        turn(10.0, 19.5, "S3"),
        turn(19.5, 20.0, "S4"),
    ];
    let c = clusters_per_speaker(&reference, &hyp, (0.0, 20.0));
    assert_eq!(c.get("A"), Some(&2));
    // S4 overlaps B by under a second.
    assert_eq!(c.get("B"), Some(&1));
}

#[test]
fn naming_accuracy_and_estimated_fixes() {
    let ana = "p-00000a";
    let reference = [
        turn(0.0, 10.0, ana),
        turn(10.0, 20.0, "hint:bo"),
        turn(20.0, 30.0, ana),
    ];
    let hyp = [
        turn(0.0, 10.0, "S1"),
        turn(10.0, 20.0, "S2"),
        turn(20.0, 30.0, "S3"),
    ];
    let id = |label: &str, assignment, person: Option<&str>, suggested: Option<&str>| HypIdentity {
        label: label.into(),
        assignment,
        person: person.map(Into::into),
        suggested: suggested.map(Into::into),
    };
    let identities = [
        id("S1", Assignment::Auto, Some(ana), None),
        // Someone outside the library left unnamed: right, but still a fix.
        id("S2", Assignment::None, None, None),
        // Over-split cluster wrongly suggested.
        id("S3", Assignment::Suggested, None, Some("p-00000b")),
    ];
    let known = |l: &str| l == ana;
    let out = naming(&reference, &hyp, &identities, &known, (0.0, 30.0));
    assert!(close(out.reference_s, 30.0));
    // S1 right; S2 right (not named); S3 not named while Ana is known.
    assert!(close(out.correct_s, 20.0));
    assert_eq!((out.speakers, out.fixes), (3, 2));
}

// ---- unavailable never zero ----

#[test]
fn unavailable_metrics_serialise_with_a_reason_and_never_as_zero() {
    let m = Metric::unavailable("no reference text");
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v, serde_json::json!({ "unavailable": "no reference text" }));
    let back: Metric = serde_json::from_value(v).unwrap();
    assert_eq!(back, m);
    assert!(Metric::ratio(0.0, 0.0, "x", "none").get().is_none());
    let v = serde_json::to_value(Metric::value(0.0, 3.0, "reference words")).unwrap();
    assert_eq!(v["value"], 0.0);
    assert_eq!(v["of"], 3.0);
}

// ---- set, candidates ----

fn data_dir(fx: &Fixture) -> PathBuf {
    let d = fx._tmp.path().join("data");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sid(n: u32) -> SpeakerId {
    SpeakerId::new(n).unwrap()
}

fn seg(id: u32, speaker: u32, start: f64, text: &[&str]) -> Segment {
    let words: Vec<Word> = text
        .iter()
        .enumerate()
        .map(|(i, w)| Word {
            text: (*w).to_owned(),
            start: start + i as f64,
            end: start + i as f64 + 0.8,
        })
        .collect();
    Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id,
        track: "t0".into(),
        speaker: Some(sid(speaker)),
        start,
        end: words.last().map_or(start, |w| w.end),
        text: text.join(" "),
        words,
    }
}

#[test]
fn excerpt_add_copies_text_and_confirmed_turns_only() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    let ana = PersonId::parse("p-00000a").unwrap();
    let mut m = Meeting::new(
        MeetingId::parse("m-0000aa").unwrap(),
        Source::Import,
        schema::now(),
    );
    m.duration_s = 20.0;
    let mut s1 = Speaker::new(sid(1), "t0");
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(ana.clone());
    m.speakers = vec![s1, Speaker::new(sid(2), "t0")];
    m.segments = vec![
        seg(0, 1, 0.0, &["alpha", "beta", "gamma"]),
        seg(1, 1, 3.0, &["delta"]),
        seg(2, 2, 10.0, &["epsilon", "zeta"]),
    ];
    fx.lib
        .write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();

    let added = add_excerpt(&fx.env(), &data, "s", &m.id, 1.0, 5.0).unwrap();
    assert_eq!(added.excerpt_id, "e1");
    assert_eq!(added.reference_words, 3);
    assert_eq!(added.reference_turns, Some(1));
    let set = load_set(&data, "s").unwrap();
    let e = &set.excerpts[0];
    assert_eq!(e.reference_text.as_deref(), Some("beta gamma delta"));
    assert!(!e.reference_checked);
    assert_eq!(e.turns_source, Some(ReferenceSource::Confirmed));
    let turns = e.reference_turns.as_ref().unwrap();
    assert_eq!(turns[0].label, ana.to_string());
    assert!(close(turns[0].start, 1.0) && close(turns[0].end, 3.8));

    // Unconfirmed speech in the range: no reference turns.
    let added = add_excerpt(&fx.env(), &data, "s", &m.id, 2.0, 12.0).unwrap();
    assert_eq!(added.excerpt_id, "e2");
    assert_eq!(added.reference_turns, None);
    assert_eq!(load_set(&data, "s").unwrap().excerpts.len(), 2);

    assert!(add_excerpt(&fx.env(), &data, "../x", &m.id, 0.0, 1.0).is_err());
    assert!(add_excerpt(&fx.env(), &data, "s", &m.id, 5.0, 1.0).is_err());

    let mut full = load_set(&data, "s").unwrap();
    full.excerpts[0].id = "e0".into();
    full.excerpts[1].id = format!("e{}", u32::MAX);
    save_set(&data, "s", &full).unwrap();
    assert!(matches!(
        add_excerpt(&fx.env(), &data, "s", &m.id, 0.0, 1.0),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(load_set(&data, "s").unwrap(), full);
}

#[test]
fn candidate_specs_replace_models_by_role() {
    let registry = Registry::builtin().unwrap();
    let active = Profile::default();
    assert_eq!(
        candidate_profile("active", &active, &registry).unwrap(),
        active
    );
    let p = candidate_profile(
        "whisper-large-v3-turbo+wespeaker-resnet34-lm",
        &active,
        &registry,
    )
    .unwrap();
    assert_eq!(p.asr, "whisper-large-v3-turbo");
    assert_eq!(p.speaker_embedding, "wespeaker-resnet34-lm");
    assert_eq!(p.diarization, active.diarization);
    // A duplicate role can fail before the remaining IDs are validated.
    let duplicate = candidate_profile(
        "parakeet-tdt-0.6b-v3+whisper-large-v3-turbo+/private/model",
        &active,
        &registry,
    )
    .unwrap_err();
    assert_eq!(duplicate.code(), "invalid_input");
    assert!(!duplicate.to_string().contains("/private/"));
    assert!(candidate_profile("multilingual-e5-small", &active, &registry).is_err());
    assert!(candidate_profile("no-such-model", &active, &registry).is_err());
}

// ---- worker contract and run ----

/// A set with one audio-file excerpt of two synthetic voices (4 s each)
/// and hand-written turns for two people outside the library.
fn audio_set(fx: &Fixture, data: &Path, checked: bool) {
    let wav = fx.wav("talk.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let set = BenchSet {
        vocabulary: vec![],
        schema_version: SET_SCHEMA_VERSION,
        excerpts: vec![Excerpt {
            id: "e1".into(),
            meeting_id: None,
            audio_path: Some(wav),
            start: 0.0,
            end: 8.0,
            reference_text: Some("hello world".into()),
            reference_checked: checked,
            reference_words: None,
            reference_turns: Some(vec![turn(0.0, 4.0, "hint:ana"), turn(4.0, 8.0, "hint:bo")]),
            turns_source: None,
            created_at: None,
        }],
    };
    save_set(data, "s", &set).unwrap();
}

fn provider() -> FakeModelProvider {
    FakeModelProvider {
        schedule: vec![
            DiarSegment {
                start_s: 0.0,
                end_s: 4.0,
                speaker: 0,
            },
            DiarSegment {
                start_s: 4.0,
                end_s: 8.0,
                speaker: 1,
            },
        ],
        ..FakeModelProvider::default()
    }
}

const USAGE: FakeResourceUsage = FakeResourceUsage {
    usage: Some(ProcessUsage {
        peak_rss_bytes: 123_456_789,
        user_cpu_s: 1.0,
        system_cpu_s: 0.5,
    }),
};

// Wall-clock samples can lose a bit on JSON input. Use exact binary fractions
// for these persistence checks, including the factor over the 8 s fixture.
fn set_fixture_times(report: &mut WorkerReport) {
    let set = |seconds: &mut f64, value| {
        assert!(seconds.is_finite() && *seconds >= 0.0);
        *seconds = value;
    };
    set(&mut report.load_s, 0.25);
    set(&mut report.decode_s, 0.125);
    for excerpt in &mut report.excerpts {
        set(&mut excerpt.processing_s, 0.5);
        if let Some(seconds) = &mut excerpt.evidence.displayed_processing_s {
            set(seconds, 0.625);
        }
    }
}

#[test]
fn worker_report_round_trips_as_json() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let opts = WorkerOptions {
        set: "s".into(),
        candidate: "active".into(),
        manifest: None,
        thresholds: None,
        calibrate_only: false,
    };
    let mut report = run_worker(&fx.env(), &provider(), &data, &opts, &USAGE).unwrap();
    assert_eq!(report.schema_version, WORKER_SCHEMA_VERSION);
    assert_eq!(report.peak_rss_bytes, Some(123_456_789));
    assert_eq!(report.thresholds_source, "config");
    assert_eq!(report.people_with_voiceprints, 0);
    let x = &report.excerpts[0];
    assert!(x.error.is_none(), "{x:?}");
    assert!(close(x.audio_s, 8.0));
    assert_eq!(x.speakers.len(), 2);
    assert!(x.turns.iter().all(|t| t.label.starts_with('S')));

    set_fixture_times(&mut report);
    let text = serde_json::to_string(&report).unwrap();
    let back: WorkerReport = serde_json::from_str(&text).unwrap();
    assert_eq!(back, report);
    back.check("active").unwrap();
    assert!(back.check("other").is_err());
    let mut old = back.clone();
    old.schema_version = WORKER_SCHEMA_VERSION + 1;
    assert!(old.check("active").is_err());

    // A platform that cannot measure: no figure, a reason.
    let none = FakeResourceUsage { usage: None };
    let report = run_worker(&fx.env(), &provider(), &data, &opts, &none).unwrap();
    assert_eq!(report.peak_rss_bytes, None);
    assert!(report.usage_error.is_some());
}

#[test]
fn benchmark_analyzes_every_source_on_the_meeting_timeline() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let first = fx.wav("first.wav", &[(Some(0), 4.0)]);
    let second = fx.wav("second.wav", &[(Some(1), 4.0)]);
    let id = fx.lib.new_meeting_id().unwrap();
    let mut meeting = Meeting::new(id.clone(), Source::Import, schema::now());
    meeting.recording = Some(schema::Recording {
        state: schema::RecordingState::Available,
        handling: schema::Handling::Reference,
        path: "not-a-primary-file.wav".into(),
        original_path: None,
        sha256: "test".into(),
        bytes: 0,
        source_sha256: None,
        retention_override: None,
        delete_after: None,
        sources: vec![
            schema::RecordingSource {
                sha256: crate::audio::file_sha256(&first).unwrap().0,
                path: first,
                track_index: 0,
                offset_s: 2.0,
            },
            schema::RecordingSource {
                sha256: crate::audio::file_sha256(&second).unwrap().0,
                path: second,
                track_index: 0,
                offset_s: 6.0,
            },
        ],
    });
    fx.lib
        .write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
    let mut set = load_set(&data, "s").unwrap();
    set.excerpts[0].meeting_id = Some(id);
    set.excerpts[0].audio_path = None;
    set.excerpts[0].start = 3.0;
    set.excerpts[0].end = 10.0;
    // A missing file with the same spelling must not reuse meeting audio.
    let mut file = set.excerpts[0].clone();
    file.id = "e2".into();
    file.audio_path = Some(file.meeting_id.take().unwrap().as_str().into());
    set.excerpts.push(file);
    save_set(&data, "s", &set).unwrap();
    let report = bench_active(&fx, &data);
    let excerpt = &report.excerpts[0];
    assert!(excerpt.error.is_none(), "{:?}", excerpt.error);
    assert_eq!(excerpt.audio_s, 7.0);
    assert_eq!(excerpt.speakers.len(), 2);
    assert_eq!(
        excerpt
            .turns
            .iter()
            .map(|t| (t.start, t.end))
            .collect::<Vec<_>>(),
        [(3.0, 6.0), (6.0, 10.0)]
    );
    assert_ne!(excerpt.turns[0].label, excerpt.turns[1].label);
    assert!(report.excerpts[1].error.is_some());

    set.excerpts.truncate(1);
    set.excerpts[0].start = 6.0;
    save_set(&data, "s", &set).unwrap();
    let cut = bench_excerpt(&fx, &data);
    assert_eq!(cut.evidence.sources, ["t0", "t1"]);
    assert_eq!(cut.speakers.len(), 1);
}

#[test]
fn benchmark_naming_excludes_confirmed_and_weak_samples_from_its_meeting() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let file = fx.wav("named.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let imported = crate::import::import_file(
        &fx.env(),
        &mut crate::testutil::models(),
        &file,
        &crate::import::ImportOptions::default(),
    )
    .unwrap();
    let meeting = fx.lib.load_meeting(&imported.meeting_id).unwrap();
    let person = schema::Person::new(fx.lib.new_person_id(), "Ari Example");
    let mut vps = schema::Voiceprints::empty(person.id.clone());
    for (i, speaker) in meeting.speakers.iter().enumerate() {
        let centroid = speaker.centroid.as_ref().unwrap();
        vps.embeddings.push(schema::Voiceprint {
            id: format!("sample-{i}"),
            model: centroid.model.clone(),
            dim: centroid.dim,
            vector_b64: centroid.vector_b64.clone(),
            source: schema::VoiceprintSource {
                kind: schema::VoiceprintKind::Hint,
                meeting_id: Some(meeting.id.clone()),
                sha256: None,
                start: 0.0,
                end: 8.0,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: if i == 0 {
                schema::Strength::Confirmed
            } else {
                schema::Strength::Weak
            },
            created_at: schema::now(),
        });
    }
    fx.lib
        .write(|tx| {
            tx.save_person(&person)?;
            tx.save_voiceprints(&vps)
        })
        .unwrap();
    fx.config.identity.insert(
        meeting.speakers[0].centroid.as_ref().unwrap().model.clone(),
        Thresholds {
            auto_name: Some(0.1),
            suggest: Some(0.05),
            margin: Some(0.0),
            merge: None,
            auto_merge: None,
        },
    );
    // Held out by meeting ID, and by content hash when the excerpt names the
    // previously imported audio file instead.
    for by_meeting in [true, false] {
        let mut set = load_set(&data, "s").unwrap();
        if by_meeting {
            set.excerpts[0].meeting_id = Some(meeting.id.clone());
            set.excerpts[0].audio_path = None;
        } else {
            set.excerpts[0].meeting_id = None;
            set.excerpts[0].audio_path = Some(file.clone());
        }
        save_set(&data, "s", &set).unwrap();
        let excerpt = bench_excerpt(&fx, &data);
        assert_eq!(excerpt.people_with_voiceprints, 0);
        let view = excerpt.evidence.displayed.as_ref().unwrap();
        assert!(view.named.is_empty() && view.pending_names == 0);
        assert!(
            excerpt
                .speakers
                .iter()
                .all(|s| s.person.is_none() && s.suggested.is_none()),
            "by_meeting={by_meeting}: {:?}",
            excerpt.speakers
        );
    }

    // m-000000 is a real source ID. A different file must keep its
    // evidence in both the sample count and the naming pool.
    vps.embeddings.truncate(1);
    let sample = &mut vps.embeddings[0];
    sample.source.kind = schema::VoiceprintKind::Auto;
    sample.source.meeting_id = Some(MeetingId::parse("m-000000").unwrap());
    sample.strength = schema::Strength::Weak;
    fx.lib.write(|tx| tx.save_voiceprints(&vps)).unwrap();
    let mut set = load_set(&data, "s").unwrap();
    set.excerpts[0].audio_path = Some(fx.wav(
        "distinct.wav",
        &[(Some(0), 4.0), (Some(1), 4.0), (None, 0.5)],
    ));
    save_set(&data, "s", &set).unwrap();
    let report = bench_active(&fx, &data);
    assert_eq!(report.people_with_voiceprints, 1);
    assert_eq!(report.excerpts[0].people_with_voiceprints, 1);
    assert!(
        report.excerpts[0]
            .speakers
            .iter()
            .any(|s| s.suggested.as_deref() == Some(person.id.as_str()))
    );
}

/// The meetings held out are found by the file's hash, so a file replaced
/// while it is read is not scored.
#[test]
fn a_benchmark_file_replaced_while_it_is_read_fails_its_excerpt() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let other = fx.wav("replacement.wav", &[(Some(2), 4.0), (Some(3), 4.0)]);
    let replaced = Box::new(crate::testutil::ReplacedOnRead(other));
    fx.chain = broscribe_platform::DecoderChain::new(vec![replaced]);
    let report = bench_active(&fx, &data);
    let error = report.excerpts[0].error.as_ref().unwrap();
    assert!(
        error
            .message
            .ends_with(broscribe_core::ops::RECORDING_CHANGED),
        "{error:?}"
    );
}

/// A headphones meeting recorded as a mic + system pair (the system track
/// starting 2 s in, one remote voice), set as the only excerpt (0–8 s).
fn paired_meeting(
    fx: &Fixture,
    data: &Path,
    mic_turns: &[(Option<usize>, f64)],
) -> (MeetingId, PathBuf, PathBuf) {
    use broscribe_core::schema::{Track, TrackRole};
    audio_set(fx, data, true);
    let mic = fx.wav("mic.wav", mic_turns);
    let system = fx.wav("system.wav", &[(Some(2), 6.0)]);
    let id = fx.lib.new_meeting_id().unwrap();
    let mut meeting = Meeting::new(id.clone(), Source::Import, schema::now());
    meeting.setup = Some("headphones".into());
    meeting.processing.echo_report = Some(serde_json::json!({"requested": "none"}));
    meeting.tracks = vec![
        Track {
            id: "t0".into(),
            role: TrackRole::Mic,
        },
        Track {
            id: "t1".into(),
            role: TrackRole::System,
        },
    ];
    meeting.recording = Some(schema::Recording {
        state: schema::RecordingState::Available,
        handling: schema::Handling::Reference,
        path: mic.clone(),
        original_path: None,
        sha256: "mic".into(),
        bytes: 0,
        source_sha256: None,
        retention_override: None,
        delete_after: None,
        sources: [(&mic, 0.0), (&system, 2.0)]
            .into_iter()
            .map(|(path, offset_s)| schema::RecordingSource {
                path: path.clone(),
                track_index: 0,
                offset_s,
                sha256: crate::audio::file_sha256(path).unwrap().0,
            })
            .collect(),
    });
    fx.lib
        .write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
    let mut set = load_set(data, "s").unwrap();
    set.excerpts[0].meeting_id = Some(id.clone());
    set.excerpts[0].audio_path = None;
    set.excerpts[0].start = 0.0;
    set.excerpts[0].end = 8.0;
    save_set(data, "s", &set).unwrap();
    (id, mic, system)
}

fn bench_active(fx: &Fixture, data: &Path) -> WorkerReport {
    run_worker(
        &fx.env(),
        &provider(),
        data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "active".into(),
            ..Default::default()
        },
        &USAGE,
    )
    .unwrap()
}

/// The active candidate's only excerpt, which must not have failed.
fn bench_excerpt(fx: &Fixture, data: &Path) -> super::worker::WorkerExcerpt {
    let report = bench_active(fx, data);
    let excerpt = report.excerpts.into_iter().next().unwrap();
    assert!(excerpt.error.is_none(), "{excerpt:?}");
    excerpt
}

/// Saves `person` with one confirmed sample: the candidate embedder's
/// voiceprint of `wav`, derived from `meeting` when given. Returns the
/// embedder's model.
fn enroll(fx: &Fixture, person: &Person, wav: &Path, meeting: Option<&MeetingId>) -> String {
    use broscribe_models::ModelProvider;
    let models = provider().load(&fx.config.profile).unwrap();
    let samples = crate::audio::decode_16k(&fx.chain, wav).unwrap().samples;
    let v = models.embedder.embed(&samples).unwrap().unwrap();
    let model = models.embedder.model_id().to_owned();
    let mut vps = schema::Voiceprints::empty(person.id.clone());
    vps.embeddings.push(schema::Voiceprint {
        id: format!("sample-{}", person.id),
        model: model.clone(),
        dim: v.len(),
        vector_b64: schema::encode_vector(&v),
        source: schema::VoiceprintSource {
            kind: schema::VoiceprintKind::Enrollment,
            meeting_id: meeting.cloned(),
            sha256: None,
            start: 0.0,
            end: 8.0,
            ranges: Vec::new(),
            speaker_id: None,
            speaker_track: None,
            speaker_namespace: String::new(),
            line: None,
        },
        device: None,
        strength: schema::Strength::Confirmed,
        created_at: schema::now(),
    });
    fx.lib
        .write(|tx| {
            tx.save_person(person)?;
            tx.save_voiceprints(&vps)
        })
        .unwrap();
    model
}

fn calibrated(fx: &mut Fixture, model: String) {
    fx.config.identity.insert(
        model,
        Thresholds {
            auto_name: Some(0.8),
            suggest: Some(0.7),
            margin: Some(0.0),
            merge: None,
            auto_merge: None,
        },
    );
}

#[test]
fn benchmark_paired_me_verification_holds_out_samples_from_the_evaluated_meeting() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, mic, _) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    let mut me = Person::new(fx.lib.new_person_id(), "Me");
    me.is_self = true;
    let me_id = me.id.to_string();
    // Control: an enrollment outside the set verifies Me on the microphone,
    // as production does.
    let model = enroll(&fx, &me, &mic, None);
    calibrated(&mut fx, model);
    let excerpt = bench_excerpt(&fx, &data);
    assert!(!excerpt.paired_mic_without_me_verification);
    assert!(
        excerpt
            .speakers
            .iter()
            .any(|s| s.person.as_deref() == Some(&me_id) && s.assignment == Assignment::Auto),
        "{:?}",
        excerpt.speakers
    );
    let saved = fx.config.clone();
    let disabled = run_worker(
        &fx.env(),
        &provider(),
        &data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "active@auto:empty".into(),
            thresholds: Some(Thresholds {
                auto_name: Some(1.1),
                ..Default::default()
            }),
            ..Default::default()
        },
        &USAGE,
    )
    .unwrap();
    let view = disabled.excerpts[0].evidence.displayed.as_ref().unwrap();
    assert!(view.named.is_empty());
    assert!(disabled.excerpts[0].paired_mic_without_me_verification);
    assert_eq!(fx.config, saved);
    // The same sample taken from the benchmarked meeting is evaluation data:
    // the paired analysis must not verify Me with it.
    enroll(&fx, &me, &mic, Some(&id));
    let excerpt = bench_excerpt(&fx, &data);
    assert!(excerpt.paired_mic_without_me_verification);
    assert!(
        excerpt
            .speakers
            .iter()
            .all(|s| s.person.is_none() && s.suggested.is_none()),
        "{:?}",
        excerpt.speakers
    );
}

#[test]
fn benchmark_keeps_the_pair_when_the_excerpt_ends_before_the_system_track() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, mic, _) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    // The system source starts after the excerpt (0–8 s) ends: its part of
    // the excerpt is empty, but the meeting is still a mic + system pair.
    let mut meeting = fx.lib.load_meeting(&id).unwrap();
    meeting.recording.as_mut().unwrap().sources[1].offset_s = 9.0;
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let mut me = Person::new(fx.lib.new_person_id(), "Me");
    me.is_self = true;
    let me_id = me.id.to_string();
    let model = enroll(&fx, &me, &mic, None);
    calibrated(&mut fx, model);
    let excerpt = bench_excerpt(&fx, &data);
    // Production analyzes the pair (silent system side) and verifies Me on
    // the microphone; the benchmark must do the same.
    assert!(
        excerpt
            .speakers
            .iter()
            .any(|s| s.person.as_deref() == Some(&me_id) && s.assignment == Assignment::Auto),
        "{:?}",
        excerpt.speakers
    );
}

#[test]
fn benchmark_keeps_the_pair_when_the_excerpt_ends_before_the_mic_track() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, mic, system) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    // The microphone source starts after the excerpt (0–8 s) ends: its part
    // of the excerpt is empty, but the meeting is still a mic + system pair.
    let mut meeting = fx.lib.load_meeting(&id).unwrap();
    meeting.recording.as_mut().unwrap().sources[0].offset_s = 9.0;
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let mut me = Person::new(fx.lib.new_person_id(), "Me");
    me.is_self = true;
    let me_id = me.id.to_string();
    let model = enroll(&fx, &me, &mic, None);
    let bo = Person::new(fx.lib.new_person_id(), "Bo Example");
    let bo_id = bo.id.to_string();
    enroll(&fx, &bo, &system, None);
    calibrated(&mut fx, model);
    let excerpt = bench_excerpt(&fx, &data);
    // Production analyzes the pair (silent microphone side): the system
    // voice is resolved and nobody is taken for Me.
    assert!(
        excerpt
            .speakers
            .iter()
            .any(|s| s.person.as_deref() == Some(&bo_id)),
        "{:?}",
        excerpt.speakers
    );
    assert!(
        excerpt
            .speakers
            .iter()
            .all(|s| s.person.as_deref() != Some(&me_id) && s.suggested.as_deref() != Some(&me_id)),
        "{:?}",
        excerpt.speakers
    );
}

#[test]
fn benchmark_leaves_unknown_paired_mic_speech_unnamed_like_finalization() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    let (_, mic, system) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    // No Me enrolled: the microphone's speech is Unknown. A non-Me person
    // matching its centroid must not name it; production finalization
    // protects the paired microphone's speakers.
    let ari = Person::new(fx.lib.new_person_id(), "Ari Example");
    let model = enroll(&fx, &ari, &mic, None);
    // Control: the system track's speaker is still resolved.
    let bo = Person::new(fx.lib.new_person_id(), "Bo Example");
    enroll(&fx, &bo, &system, None);
    calibrated(&mut fx, model);
    let excerpt = bench_excerpt(&fx, &data);
    let ari_id = ari.id.to_string();
    assert!(
        excerpt.speakers.iter().all(
            |s| s.person.as_deref() != Some(&ari_id) && s.suggested.as_deref() != Some(&ari_id)
        ),
        "{:?}",
        excerpt.speakers
    );
    let bo_id = bo.id.to_string();
    assert!(
        excerpt
            .speakers
            .iter()
            .any(|s| s.person.as_deref() == Some(&bo_id)),
        "{:?}",
        excerpt.speakers
    );
}

#[test]
fn benchmark_routes_a_mic_system_pair_through_the_production_analyzer() {
    use crate::manifest::ManifestSource;
    use broscribe_core::schema::TrackRole;
    use broscribe_models::ModelProvider;
    let fx = Fixture::new();
    let data = data_dir(&fx);
    // Two voices on the microphone: a non-room mic is one person (plus
    // unverified speech), never diarized like a room.
    let (_, mic, system) = paired_meeting(&fx, &data, &[(Some(0), 4.0), (Some(1), 4.0)]);
    let excerpt = bench_excerpt(&fx, &data);

    let sources = [
        (mic.clone(), TrackRole::Mic, 0.0),
        (system.clone(), TrackRole::System, 2.0),
    ]
    .map(|(path, role, offset_s)| ManifestSource {
        path,
        audio_track_index: Some(0),
        role,
        person_hint: None,
        offset_s,
    });
    let mut models = provider().load(&fx.config.profile).unwrap();
    let expected = crate::multitrack::analyze_sources_with_setup(
        &fx.env(),
        &sources,
        &mut models,
        &[],
        Some(broscribe_dsp::Setup::Headphones),
        Some(broscribe_dsp::EchoHandling::None),
    )
    .unwrap();
    assert_eq!(excerpt.speakers.len(), expected.speakers.len());
    let spans = |turns: Vec<(f64, f64)>| {
        let mut turns = turns;
        turns.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        turns
    };
    assert_eq!(
        spans(excerpt.turns.iter().map(|t| (t.start, t.end)).collect()),
        spans(
            expected
                .diar_segments
                .iter()
                .map(|t| (t.start, t.end))
                .collect()
        )
    );
    // Plain per-track analysis (the old bench path) would diarize the
    // microphone like a room and count more speakers.
    let plain: usize = [&mic, &system]
        .iter()
        .map(|path| {
            crate::analyze::analyze(
                &crate::audio::decode_16k(&fx.chain, path).unwrap().samples,
                &mut models,
                crate::analyze::AnalyzeOptions::default(),
            )
            .unwrap()
            .speakers
            .len()
        })
        .sum();
    assert!(
        excerpt.speakers.len() < plain,
        "{} vs {plain}",
        excerpt.speakers.len()
    );
}

fn empty_manifest(data: &Path) -> PathBuf {
    let manifest = data.join("empty.json");
    fsutil::write_json_atomic(
        &manifest,
        &serde_json::json!({
            "format": "broscribe-import-manifest", "version": 1, "meetings": []
        }),
    )
    .unwrap();
    manifest
}

#[test]
fn calibration_only_worker_never_runs_benchmark_excerpts() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let manifest = empty_manifest(&data);
    let no_asr = AsrProvider(|| -> Box<broscribe_models::fakes::FakeAsr> {
        panic!("calibration must not load ASR")
    });
    let report = run_worker(
        &fx.env(),
        &no_asr,
        &data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "whisper-large-v3+webrtc-vad".into(),
            manifest: Some(manifest),
            thresholds: None,
            calibrate_only: true,
        },
        &USAGE,
    )
    .unwrap();
    assert!(report.models.asr.is_empty() && report.models.vad.is_empty());
    assert_eq!(report.models.diarization, fx.config.profile.diarization);
    assert_eq!(
        report.models.speaker_embedding,
        fx.config.profile.speaker_embedding
    );
    assert!(report.calibration.is_some());
    assert!(report.excerpts.is_empty());
    assert_eq!(report.decode_s, 0.0);
}

#[test]
fn run_scores_candidates_and_stores_figures_only() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, false);
    let opts = RunOptions {
        set: "s".into(),
        candidates: vec!["active".into(), "wespeaker-resnet34-lm".into()],
        manifest: None,
        calibrate: false,
    };
    let env = fx.env();
    let mut requests = Vec::new();
    let mut launch = |req: &WorkerRequest| -> Result<WorkerReport> {
        requests.push(req.clone());
        let usage = if req.candidate == "active" {
            USAGE
        } else {
            FakeResourceUsage { usage: None }
        };
        let mut report = run_worker(
            &env,
            &provider(),
            &data,
            &WorkerOptions {
                set: req.set.clone(),
                candidate: req.candidate.clone(),
                manifest: req.manifest.clone(),
                thresholds: req.thresholds,
                calibrate_only: req.calibrate_only,
            },
            &usage,
        )?;
        // Through JSON, as from a child process.
        set_fixture_times(&mut report);
        Ok(serde_json::from_str(&serde_json::to_string(&report).unwrap()).unwrap())
    };
    let out = run(&env, &data, &opts, &mut launch).unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| !r.calibrate_only));
    assert_eq!(out.results.candidates.len(), 2);
    let a = out.results.candidates[0].metrics.as_ref().unwrap();
    // Unchecked text: WER unavailable, not zero.
    assert!(a.wer.get().is_none());
    assert!(a.der.get().unwrap() < 0.05, "{:?}", a.der);
    assert_eq!(a.diarization_reference.as_deref(), Some("manual"));
    assert!(close(a.clusters_per_true_speaker.get().unwrap(), 1.0));
    // Nobody has voiceprints: naming unavailable.
    assert!(a.naming_accuracy.get().is_none());
    assert!(a.estimated_manual_fixes_per_meeting.get().is_none());
    assert_eq!(a.peak_rss_bytes.get(), Some(123_456_789.0));
    assert_eq!(a.time_to_transcript_s.get(), Some(0.5));
    assert_eq!(a.real_time_factor.get(), Some(0.0625));
    let b = &out.results.candidates[1];
    assert_eq!(b.models.speaker_embedding, "wespeaker-resnet34-lm");
    assert!(b.metrics.as_ref().unwrap().peak_rss_bytes.get().is_none());

    assert!(out.path.starts_with(results_dir(&data)));
    let stored = std::fs::read_to_string(&out.path).unwrap();
    assert!(!stored.contains("hello"), "results must not hold text");
    let back: BenchResults = serde_json::from_str(&stored).unwrap();
    assert_eq!(back, out.results);

    // A failed worker is reported, not fatal.
    let mut failing =
        |_: &WorkerRequest| -> Result<WorkerReport> { Err(Error::ModelMissing("whisper".into())) };
    let out = run(&env, &data, &opts, &mut failing).unwrap();
    assert!(
        out.results
            .candidates
            .iter()
            .all(|c| c.error.is_some() && c.metrics.is_none())
    );
}

#[test]
fn calibrate_needs_a_manifest_and_set_names_are_checked() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    let mut never = |_: &WorkerRequest| -> Result<WorkerReport> { unreachable!() };
    let opts = RunOptions {
        set: "s".into(),
        candidates: vec!["active".into()],
        manifest: None,
        calibrate: true,
    };
    assert!(run(&fx.env(), &data, &opts, &mut never).is_err());
    for bad in ["", "results", "a/b", ".."] {
        assert!(validate_set_name(bad).is_err(), "{bad}");
    }
    // A missing set is not found.
    let opts = RunOptions {
        calibrate: false,
        ..opts
    };
    assert!(matches!(
        run(&fx.env(), &data, &opts, &mut never),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn absent_turn_references_are_unavailable_and_manifest_turns_are_labelled() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let mut set = load_set(&data, "s").unwrap();
    set.excerpts[0].reference_turns = None;
    save_set(&data, "s", &set).unwrap();
    let env = fx.env();
    let mut launch = |req: &WorkerRequest| {
        run_worker(
            &env,
            &provider(),
            &data,
            &WorkerOptions {
                set: req.set.clone(),
                candidate: req.candidate.clone(),
                manifest: req.manifest.clone(),
                thresholds: req.thresholds,
                calibrate_only: false,
            },
            &USAGE,
        )
    };
    let mut opts = RunOptions {
        set: "s".into(),
        candidates: vec!["active".into()],
        ..RunOptions::default()
    };
    let out = run(&env, &data, &opts, &mut launch).unwrap();
    let metrics = out.results.candidates[0].metrics.as_ref().unwrap();
    assert!(metrics.der.get().is_none());
    assert!(metrics.jer.get().is_none());
    assert!(metrics.clusters_per_true_speaker.get().is_none());
    assert!(metrics.naming_accuracy.get().is_none());
    assert!(metrics.estimated_manual_fixes_per_meeting.get().is_none());
    let manifest = data.join("hints.json");
    fsutil::write_json_atomic(
        &manifest,
        &serde_json::json!({
            "format": "broscribe-import-manifest", "version": 1,
            "meetings": [{
                "audio_path": set.excerpts[0].audio_path,
                "speaker_hints": [
                    {"name": "Ari Example", "ranges": [[0.0, 4.0]]},
                    {"name": "Bea Example", "ranges": [[4.0, 8.0]]}
                ]
            }]
        }),
    )
    .unwrap();
    opts.manifest = Some(manifest);
    let out = run(&env, &data, &opts, &mut launch).unwrap();
    assert!(out.results.manifest_hints);
    let metrics = out.results.candidates[0].metrics.as_ref().unwrap();
    assert_eq!(
        metrics.diarization_reference.as_deref(),
        Some("hint-referenced")
    );
    assert!(metrics.der.get().unwrap() < 0.05);
}

fn fitted(model: &str) -> Thresholds {
    Thresholds {
        auto_name: Some(if model == "wespeaker-resnet34-lm" {
            0.85
        } else {
            0.9
        }),
        suggest: Some(0.7),
        margin: Some(0.1),
        merge: Some(0.95),
        auto_merge: None,
    }
}

// Stand in for the worker's fitting step, not for the parent: its
// thresholds are a JSON protocol input and stay in memory per model.
fn calibration_report(env: &Env<'_>, data: &Path, req: &WorkerRequest) -> Result<WorkerReport> {
    let mut report = run_worker(
        env,
        &provider(),
        data,
        &WorkerOptions {
            set: req.set.clone(),
            candidate: req.candidate.clone(),
            manifest: req.manifest.clone(),
            thresholds: req.thresholds,
            calibrate_only: req.calibrate_only,
        },
        &USAGE,
    )?;
    if req.calibrate_only {
        assert!(req.thresholds.is_none());
        assert_eq!(req.candidate, report.models.speaker_embedding);
        let thresholds = fitted(&report.models.speaker_embedding);
        report.calibration = Some(worker::WorkerCalibration {
            thresholds: Some(thresholds),
            report: serde_json::json!({"thresholds": thresholds, "fitted_thresholds": thresholds}),
            ..worker::WorkerCalibration::default()
        });
    }
    Ok(report)
}

#[test]
fn calibration_is_run_local_even_on_worker_failure_and_in_reverse_order() {
    let mut fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, _, _) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    let mut me = Person::new(fx.lib.new_person_id(), "Me Synthetic");
    me.is_self = true;
    let model = enroll(&fx, &me, &fx.wav("enrollment.wav", &[(Some(0), 5.0)]), None);
    let guest = Person::new(fx.lib.new_person_id(), "Guest Synthetic");
    enroll(&fx, &guest, &fx.wav("guest.wav", &[(Some(2), 5.0)]), None);
    let people = fx.lib.list_people().unwrap();
    let prints = || {
        people
            .iter()
            .map(|p| fx.lib.load_voiceprints(&p.id).unwrap())
            .collect::<Vec<_>>()
    };
    let original_prints = prints();
    let mut meeting = fx.lib.load_meeting(&id).unwrap();
    meeting.processing.status = schema::ProcessingStatus::Done;
    meeting.models.speaker_embedding = Some(model.clone());
    meeting.duration_s = 8.0;
    // The guest's voice has a stale automatic name. Re-resolving the
    // stored library would change this fixture.
    let mut speaker = Speaker::new(sid(1), "t1");
    speaker.assignment = schema::Assignment::Auto;
    speaker.auto_source = Some(schema::AutoNameSource::Voice);
    speaker.person_id = Some(me.id.clone());
    speaker.talk_s = 6.0;
    let voice = fx.lib.load_voiceprints(&guest.id).unwrap().embeddings[0]
        .vector()
        .unwrap();
    speaker.centroid = Some(schema::Centroid::new(&model, &voice, 1));
    meeting.speakers.push(speaker);
    let mut segment = seg(0, 1, 2.0, &["ready"]);
    segment.track = "t1".into();
    meeting.segments.push(segment);
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let before = fx.lib.load_meeting(&id).unwrap();
    let mut set = load_set(&data, "s").unwrap();
    set.excerpts[0].reference_words = Some(vec![
        annotated_word("t0", 0.0, "hello", "A"),
        annotated_word("t0", 4.0, "world", "A"),
        annotated_word("t1", 2.0, "hello", "B"),
        annotated_word("t1", 5.0, "world", "B"),
    ]);
    for word in set.excerpts[0].reference_words.as_mut().unwrap() {
        word.unregistered = false;
        word.person_id = Some(if word.track == "t0" {
            me.id.clone()
        } else {
            guest.id.clone()
        });
    }
    save_set(&data, "s", &set).unwrap();
    fx.config.save(&data).unwrap();
    let config = std::fs::read(Config::path(&data)).unwrap();
    let original = fx.config.clone();
    let env = fx.env();
    let mut opts = RunOptions {
        set: "s".into(),
        candidates: vec![
            "wespeaker-resnet34-lm".into(),
            "active".into(),
            "whisper-large-v3-turbo".into(),
        ],
        manifest: Some(empty_manifest(&data)),
        calibrate: true,
    };
    let compare = |opts: &RunOptions, fail: bool| {
        let mut scores = BTreeMap::new();
        let mut requests = Vec::new();
        let mut launch = |req: &WorkerRequest| {
            requests.push(req.clone());
            if fail && !req.calibrate_only {
                return Err(Error::Internal("private failure text".into()));
            }
            let mut report = calibration_report(&env, &data, req)?;
            set_fixture_times(&mut report);
            Ok(report)
        };
        let out = run(&env, &data, opts, &mut launch).unwrap();
        assert_eq!(requests.iter().filter(|r| r.calibrate_only).count(), 2);
        for c in &out.results.candidates {
            if let Some(cal) = &c.calibration {
                assert!(!cal.written);
                assert_eq!(cal.re_resolved_changes, None);
                assert_eq!(
                    cal.report["fitted_thresholds"],
                    serde_json::json!(fitted(&c.models.speaker_embedding))
                );
            }
            if fail {
                assert!(c.error.is_some() && c.metrics.is_none());
            } else {
                assert_eq!(c.thresholds_source, "calibrated");
                let metrics = c.metrics.as_ref().unwrap();
                assert_eq!(metrics.excerpts_failed, 0);
                assert_eq!(metrics.annotated_excerpts, 1);
                if c.candidate == "active" {
                    let stages = c.excerpts[0].stages.as_ref().unwrap();
                    assert!(stages.displayed.as_ref().unwrap().named > 0);
                }
                scores.insert(
                    c.candidate.clone(),
                    (c.thresholds, metrics.clone(), c.excerpts.clone()),
                );
                assert_eq!(
                    c.thresholds,
                    Some(env.config.clone().set_calibrated_thresholds(
                        &c.models.speaker_embedding,
                        fitted(&c.models.speaker_embedding)
                    ))
                );
            }
        }
        assert!(
            !std::fs::read_to_string(out.path)
                .unwrap()
                .contains("private failure")
        );
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), before);
        assert_eq!(fx.lib.list_people().unwrap(), people);
        assert_eq!(prints(), original_prints);
        assert_eq!(fx.config, original);
        assert_eq!(std::fs::read(Config::path(&data)).unwrap(), config);
        scores
    };
    let forward = compare(&opts, false);
    assert_eq!(forward.len(), 3);
    opts.candidates.reverse();
    assert_eq!(compare(&opts, false), forward);
    assert!(compare(&opts, true).is_empty());
}

#[test]
fn jer_optimises_speaker_jaccard_instead_of_total_overlap() {
    let reference = [turn(0.0, 100.0, "A"), turn(100.0, 110.0, "B")];
    let hypothesis = [
        turn(0.0, 59.0, "X"),
        turn(100.0, 110.0, "X"),
        turn(59.0, 100.0, "Y"),
    ];
    let errors = diarization_errors(&reference, &hypothesis, (0.0, 110.0), 0.0);
    // DER maximises overlap: A→X (59 s), leaving B unmatched.
    assert!(close(errors.der().get().unwrap(), 51.0 / 110.0));
    // JER maximises per-speaker IoU: A→Y (41/100), B→X (10/69).
    assert!(close(
        errors.jer().get().unwrap(),
        (0.59 + 59.0 / 69.0) / 2.0
    ));
}

// ---- merge remap, calibration people, hotwords ----

#[test]
fn merged_wordless_cluster_scores_as_the_kept_speaker() {
    use broscribe_core::schema::Centroid;
    let mut talker = Speaker::new(sid(1), "t0");
    talker.talk_s = 50.0;
    talker.centroid = Some(Centroid::new("fake", &[1.0, 0.0], 2));
    // Diarized but no recognised words: no segment carries this speaker.
    let mut wordless = Speaker::new(sid(2), "t0");
    wordless.talk_s = 5.0;
    wordless.centroid = Some(Centroid::new("fake", &[0.99, 0.05], 2));
    let mut m = Meeting::new(
        MeetingId::parse("m-000001").unwrap(),
        Source::Import,
        schema::now(),
    );
    m.segments.push(seg(1, 1, 0.0, &["synthetic", "words"]));
    m.speakers = vec![talker, wordless];
    let diar = [
        crate::Turn {
            start: 0.0,
            end: 2.0,
            speaker: sid(1),
        },
        crate::Turn {
            start: 2.0,
            end: 3.0,
            speaker: sid(2),
        },
    ];
    let (turns, _) = super::worker::merge_turns(&mut m, "fake", Some(0.9), None, &diar).unwrap();
    assert_eq!(m.speakers.len(), 1, "the clusters merge");
    let kept = m.speakers[0].id.to_string();
    assert!(
        turns.iter().all(|t| t.label == kept),
        "every turn, the wordless cluster's included, is the kept speaker: {turns:?}"
    );
}

#[test]
fn calibration_library_links_hints_to_existing_people_without_touching_the_library() {
    let fx = Fixture::new();
    let mut ana = Person::new(fx.lib.new_person_id(), "Ana Synthetic");
    ana.aliases = vec!["Annie Fictional".into()];
    ana.emails = vec!["ana@example.test".into()];
    let wav = fx.wav("ana.wav", &[(Some(0), 4.0)]);
    enroll(&fx, &ana, &wav, None);
    let people_before = fx.lib.list_people().unwrap();
    let vps_path = fx.lib.person_dir(&ana.id).join("voiceprints.json");
    let vps_before = std::fs::read(&vps_path).ok();

    let tmp = tempfile::tempdir().unwrap();
    let iso = super::worker::isolated_library(&fx.lib, &tmp.path().join("library")).unwrap();
    let copied = iso.list_people().unwrap();
    let by_email = crate::manifest::match_person(&copied, None, Some("ANA@example.test"));
    assert_eq!(by_email.map(|p| &p.id), Some(&ana.id));
    let by_alias = crate::manifest::match_person(&copied, Some("annie fictional"), None);
    assert_eq!(by_alias.map(|p| &p.id), Some(&ana.id));
    assert!(
        !iso.person_dir(&ana.id).join("voiceprints.json").exists(),
        "voiceprints are not copied"
    );

    // Calibration writes stay in the scratch library.
    iso.write(|tx| tx.save_person(&Person::new(iso.new_person_id(), "Bo Invented")))
        .unwrap();
    assert_eq!(fx.lib.list_people().unwrap(), people_before);
    assert_eq!(std::fs::read(&vps_path).ok(), vps_before);
}

struct AsrProvider<F>(F);
impl<F, A> broscribe_models::ModelProvider for AsrProvider<F>
where
    F: Fn() -> Box<A> + Send + Sync,
    A: broscribe_models::Asr + Send + 'static,
{
    fn load(&self, profile: &Profile) -> Result<broscribe_models::ModelSet> {
        let mut set = provider().load(profile)?;
        set.asr = (self.0)();
        Ok(set)
    }
    fn load_speakers(
        &self,
        profile: &Profile,
    ) -> Result<broscribe_models::adapters::SpeakerModels> {
        provider().load_speakers(profile)
    }
    fn load_vad(&self, id: &str) -> Result<Box<dyn broscribe_models::Vad + Send>> {
        provider().load_vad(id)
    }
    fn load_asr(&self, _: &str) -> Result<Box<dyn broscribe_models::Asr + Send>> {
        Ok((self.0)())
    }
    fn load_embedder(&self, id: &str) -> Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        provider().load_embedder(id)
    }
}

#[test]
fn invalid_worker_thresholds_are_rejected_before_loading_models() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let models = AsrProvider(|| -> Box<broscribe_models::fakes::FakeAsr> {
        panic!("invalid thresholds must not load a model")
    });
    let opts = WorkerOptions {
        set: "s".into(),
        candidate: "active".into(),
        thresholds: Some(Thresholds {
            merge: Some(0.8),
            auto_merge: Some(0.5),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(matches!(
        run_worker(&fx.env(), &models, &data, &opts, &USAGE),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn english_timing_is_specific_to_each_word_and_track() {
    use broscribe_models::{Asr, AsrOutput, AsrToken};
    use evidence::Timing::{Estimated, Measured};

    struct RepeatedNo(std::cell::Cell<bool>);
    impl Asr for RepeatedNo {
        fn accepts_hotwords(&self) -> bool {
            false
        }
        fn transcribe(&self, _: &[f32]) -> Result<AsrOutput> {
            let first = self.0.replace(false);
            Ok(AsrOutput {
                text: "no no".into(),
                tokens: vec![
                    AsrToken {
                        inferred_start: false,
                        inferred_end: false,
                        text: " no".into(),
                        start_s: 0.25,
                        duration_s: Some(0.08),
                    },
                    AsrToken {
                        inferred_start: false,
                        inferred_end: false,
                        text: " no".into(),
                        start_s: 2.25,
                        duration_s: (!first).then_some(0.08),
                    },
                ],
            })
        }
    }

    let fx = Fixture::new();
    let data = data_dir(&fx);
    paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    let report = run_worker(
        &fx.env(),
        &AsrProvider(|| Box::new(RepeatedNo(true.into()))),
        &data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "active".into(),
            ..Default::default()
        },
        &USAGE,
    )
    .unwrap();
    let e = &report.excerpts[0];
    assert!(e.error.is_none());
    let timings = |track: &str| {
        e.evidence
            .words
            .iter()
            .filter(|w| w.track == track)
            .map(|w| w.timing)
            .collect::<Vec<_>>()
    };
    assert_eq!(timings("t0"), [Measured, Estimated]);
    assert_eq!(timings("t1"), [Measured, Measured]);
}

#[test]
fn every_excerpt_sets_its_own_hotwords() {
    use broscribe_core::schema::Participant;
    use broscribe_models::{Asr, AsrOutput};
    use std::sync::{Arc, Mutex};

    struct HotwordAsr {
        inner: broscribe_models::fakes::FakeAsr,
        log: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl Asr for HotwordAsr {
        fn transcribe(&self, samples_16k: &[f32]) -> broscribe_core::Result<AsrOutput> {
            self.inner.transcribe(samples_16k)
        }
        fn transcribe_with_language(
            &self,
            samples: &[f32],
            hint: Option<&str>,
        ) -> Result<(AsrOutput, broscribe_models::AsrLanguage)> {
            let language = match hint {
                Some(lang) => broscribe_models::AsrLanguage::Accepted(lang.into()),
                None => broscribe_models::AsrLanguage::Detected("en".into()),
            };
            Ok((self.inner.transcribe(samples)?, language))
        }
        fn accepts_hotwords(&self) -> bool {
            true
        }
        fn hotword_counts(&self) -> Option<broscribe_models::adapters::HotwordCounts> {
            let log = self.log.lock().unwrap();
            let terms = log.last()?;
            Some(broscribe_models::adapters::HotwordCounts {
                received_terms: terms.len(),
                applied_terms: terms.len().min(1),
                prompt_tokens: terms.first().map_or(0, String::len),
            })
        }
        fn set_hotwords(&mut self, terms: &[String]) -> broscribe_core::Result<()> {
            self.log.lock().unwrap().push(terms.to_vec());
            Ok(())
        }
    }
    let fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, _, _) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    let mut meeting = fx.lib.load_meeting(&id).unwrap();
    meeting.languages.push(schema::LanguageSpan {
        lang: "fr".into(),
        from_s: 0.0,
        to_s: 8.0,
    });
    meeting.hotwords.push("private phrase".into());
    meeting.participants.push(Participant {
        name: Some("Zed Quillon".into()),
        ..Participant::default()
    });
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    // A second excerpt from an audio file outside the library.
    let mut set = load_set(&data, "s").unwrap();
    let mut outside = set.excerpts[0].clone();
    outside.id = "e2".into();
    outside.meeting_id = None;
    outside.audio_path = Some(fx.wav("other.wav", &[(Some(1), 4.0)]));
    outside.end = 4.0;
    set.vocabulary = vec!["approved term".into()];
    set.excerpts.push(outside);
    save_set(&data, "s", &set).unwrap();

    let log = Arc::new(Mutex::new(Vec::new()));
    let models = AsrProvider(|| {
        Box::new(HotwordAsr {
            inner: broscribe_models::fakes::FakeAsr::new(&["hello", "world"]),
            log: log.clone(),
        })
    });
    let report = run_worker(
        &fx.env(),
        &models,
        &data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "active".into(),
            ..Default::default()
        },
        &USAGE,
    )
    .unwrap();
    assert!(
        report.excerpts.iter().all(|x| x.error.is_none()),
        "{report:?}"
    );
    let original = log.lock().unwrap().clone();
    assert_eq!(
        original.len(),
        2,
        "hotwords are set once per excerpt: {log:?}"
    );
    let has_zed = |terms: &Vec<String>| terms.iter().any(|t| t == "Zed Quillon");
    assert_eq!(
        original.iter().filter(|t| has_zed(t)).count(),
        1,
        "only the meeting's excerpt sees its attendee: {log:?}"
    );
    for suffix in ["en:empty", "en:approved", "preserve:empty", "auto:empty"] {
        log.lock().unwrap().clear();
        let report = run_worker(
            &fx.env(),
            &models,
            &data,
            &WorkerOptions {
                set: "s".into(),
                candidate: format!("whisper-large-v3-turbo@{suffix}"),
                ..Default::default()
            },
            &USAGE,
        )
        .unwrap();
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let expected = if suffix.ends_with("approved") {
            set.vocabulary.clone()
        } else {
            vec![]
        };
        assert!(calls.iter().all(|c| c == &expected));
        let result = &report.excerpts[0];
        assert!(result.prompt.verified);
        assert_eq!(result.prompt.received_terms, Some(expected.len()));
        assert_eq!(result.prompt.applied_terms, Some(expected.len()));
        assert_eq!(result.prompt.discarded_terms, Some(0));
        assert_eq!(
            result.prompt.prompt_tokens,
            Some(expected.iter().map(String::len).sum())
        );
        let l = result.language;
        assert!(l.regions > 0);
        if suffix.starts_with("en") {
            assert_eq!(l.accepted_en, l.regions);
        }
        if suffix.starts_with("auto") {
            assert_eq!((l.requested, l.detected), (0, l.regions));
        }
        if suffix.starts_with("preserve") {
            assert_eq!((l.accepted_en, l.accepted), (0, l.regions));
        }
        assert_eq!(fx.lib.load_meeting(&id).unwrap(), meeting);
    }

    // Preserve automatic spans as detection, including alongside a forced span.
    meeting.languages[0].to_s = 2.0;
    for (from_s, lang) in [(2.0, "auto"), (5.0, "und")] {
        meeting.languages.push(schema::LanguageSpan {
            lang: lang.into(),
            from_s,
            to_s: from_s + 3.0,
        });
    }
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let report = run_worker(
        &fx.env(),
        &models,
        &data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "whisper-large-v3@preserve:empty".into(),
            ..Default::default()
        },
        &USAGE,
    )
    .unwrap();
    let l = report.excerpts[0].language;
    assert!(l.detected >= 2 && l.accepted > 0);
    assert_eq!(
        (l.requested, l.regions),
        (l.accepted, l.detected + l.accepted)
    );

    // Receiving every term is insufficient when the decoder drops one.
    set.vocabulary.push("another term".into());
    save_set(&data, "s", &set).unwrap();
    let report = run_worker(
        &fx.env(),
        &models,
        &data,
        &WorkerOptions {
            set: "s".into(),
            candidate: "whisper-large-v3-turbo@en:approved".into(),
            ..Default::default()
        },
        &USAGE,
    )
    .unwrap();
    let prompt = report.excerpts[0].prompt;
    assert_eq!(prompt.received_terms, Some(2));
    assert_eq!(prompt.applied_terms, Some(1));
    assert_eq!(prompt.discarded_terms, Some(1));
    assert!(!prompt.verified);
}

#[test]
fn calibration_rejects_a_copy_of_evaluation_audio_before_launch() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let copy = data.join("copy.wav");
    std::fs::copy(
        load_set(&data, "s").unwrap().excerpts[0]
            .audio_path
            .as_ref()
            .unwrap(),
        &copy,
    )
    .unwrap();
    let manifest = empty_manifest(&data);
    fsutil::write_json_atomic(
        &manifest,
        &serde_json::json!({
            "format":manifest::FORMAT, "version":1, "meetings":[{"audio_path":copy}]
        }),
    )
    .unwrap();
    let opts = RunOptions {
        set: "s".into(),
        candidates: vec!["active".into()],
        manifest: Some(manifest),
        calibrate: true,
    };
    let err = run(&fx.env(), &data, &opts, &mut |_| unreachable!()).unwrap_err();
    assert!(err.to_string().contains("recordings overlap"), "{err}");
    std::fs::remove_file(&copy).unwrap();
    let err = run(&fx.env(), &data, &opts, &mut |_| unreachable!()).unwrap_err();
    assert!(!err.to_string().contains("copy.wav"), "{err}");
    assert!(
        !err.to_string().contains(&data.display().to_string()),
        "{err}"
    );
}

fn annotated_word(track: &str, start: f64, word: &str, speaker: &str) -> ReferenceWord {
    ReferenceWord {
        track: track.into(),
        start,
        end: start + 0.8,
        word: word.into(),
        speaker: Some(speaker.into()),
        uncertain: false,
        overlap: false,
        person_id: None,
        unregistered: true,
    }
}

#[test]
fn english_author_swap_at_zero_wer_is_visible_and_results_are_private() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let mut set = load_set(&data, "s").unwrap();
    set.vocabulary = vec!["confidential-term".into()];
    let e = &mut set.excerpts[0];
    e.id = "private-excerpt".into();
    e.reference_words = Some(vec![
        annotated_word("t0", 0.0, "hello", "private-A"),
        annotated_word("t0", 4.0, "world", "private-B"),
    ]);
    save_set(&data, "s", &set).unwrap();
    let env = fx.env();
    let mut worker = bench_active(&fx, &data);
    let original = worker.excerpts[0].evidence.words[0].speaker;
    let other = worker.excerpts[0].evidence.words[1].speaker;
    assert_ne!(original, other);
    let options = RunOptions {
        set: "s".into(),
        candidates: vec!["active".into()],
        ..Default::default()
    };
    for (speaker, correct, wrong, absent) in
        [(original, 2, 0, 0), (other, 1, 1, 0), (None, 1, 0, 1)]
    {
        worker.excerpts[0].evidence.words[0].speaker = speaker;
        let result = run(&env, &data, &options, &mut |_| Ok(worker.clone())).unwrap();
        let metrics = result.results.candidates[0].metrics.as_ref().unwrap();
        assert_eq!(metrics.wer.get(), Some(0.0));
        let words = metrics.annotated.as_ref().unwrap();
        assert_eq!(words.wer.get(), Some(0.0));
        let shown = words.counts.displayed.unwrap();
        // There are no independent enrollments to test naming against.
        assert!(shown.names.is_none());
        assert!(words.counts.calibration.names.is_none());
        assert_eq!(
            (
                shown.recognized.correct,
                shown.recognized.wrong,
                shown.recognized.absent
            ),
            (correct, wrong, absent)
        );
        assert_eq!(shown.human_time.correct, 2);
        assert_eq!(
            words.displayed_text_and_voice.get(),
            Some(correct as f64 / 2.0)
        );
        assert_eq!(metrics.der_no_collar.as_ref().unwrap().get(), Some(0.0));
        for json in [
            serde_json::to_string(&result).unwrap(),
            std::fs::read_to_string(result.path).unwrap(),
        ] {
            for forbidden in [
                "private-",
                "confidential-term",
                "hello",
                "world",
                "talk.wav",
                "hint:ana",
                "/home/",
            ] {
                assert!(!json.contains(forbidden), "leaked {forbidden}");
            }
        }
    }
}

fn word_evidence(words: &[ReferenceWord]) -> evidence::Evidence {
    let mut m = Meeting::new(
        MeetingId::parse("m-000001").unwrap(),
        Source::Import,
        schema::now(),
    );
    let mut turns = vec![];
    let mut sources = BTreeSet::new();
    for (i, w) in words.iter().enumerate() {
        let n = match w.speaker.as_deref() {
            Some("A") => 1,
            Some("C") => 3,
            _ => 2,
        };
        if m.speaker(sid(n)).is_none() {
            m.speakers.push(Speaker::new(sid(n), &w.track));
        }
        let mut segment = seg(i as u32, n, w.start, &[&w.word]);
        segment.track.clone_from(&w.track);
        sources.insert(w.track.clone());
        m.segments.push(segment);
        turns.push(crate::Turn {
            start: w.start,
            end: w.end,
            speaker: sid(n),
        });
    }
    let mut e = evidence::Evidence::raw(&m, turns, &Default::default());
    e.sources = sources.into_iter().collect();
    e.displayed = Some(evidence::View::default());
    e
}

fn evaluate_words(reference: &[ReferenceWord], evidence: &evidence::Evidence) -> WordScore {
    let mut total = None;
    annotated::evaluate(reference, evidence, true, &mut total).unwrap();
    total.unwrap().score()
}

#[test]
fn english_two_tracks_ignore_cross_track_order_and_detect_same_track_overlap() {
    let mut reference = vec![
        annotated_word("mic", 0.0, "We’ll", "A"),
        annotated_word("sys", 0.0, "No", "B"),
        annotated_word("mic", 1.0, "ship", "A"),
        annotated_word("mic", 2.0, "Friday", "A"),
    ];
    let mut e = word_evidence(&reference);
    e.words.reverse();
    let score = evaluate_words(&reference, &e);
    assert_eq!(score.wer.get(), Some(0.0));
    assert_eq!(score.counts.cross_track_overlap, 2);
    assert_eq!(score.counts.same_track_overlap, 0);
    assert_eq!(score.counts.raw.near_switch.correct, 3);
    assert_eq!(score.counts.raw.recognized.correct, 4);
    assert_eq!(score.displayed_text_and_voice.get(), Some(1.0));
    e.words[3].track = "sys".into();
    assert!(evaluate_words(&reference, &e).wer.get().unwrap() > 0.0);
    reference[1].track = "mic".into();
    let score = evaluate_words(&reference, &word_evidence(&reference));
    assert_eq!(score.counts.cross_track_overlap, 0);
    assert_eq!(score.counts.same_track_overlap, 2);
    assert_eq!(score.counts.raw.human_time.uncertain, 2);
}

#[test]
fn english_repetitions_timing_uncertainty_and_omissions_keep_the_denominator() {
    let mut reference: Vec<_> = [
        "We’ll", "ship", "on", "Friday", "we", "can’t", "ship", "on", "Friday",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, w)| annotated_word("t0", i as f64, w, "A"))
    .collect();
    reference[4].uncertain = true;
    let mut e = word_evidence(&reference);
    e.words[0].text = "well".into();
    e.words[1].timing = evidence::Timing::Estimated;
    e.words[2].timing = evidence::Timing::Region;
    e.words[3].start = 3.9;
    e.words[3].end = 3.95;
    e.words[5].text = "can".into();
    e.words.pop();
    let score = evaluate_words(&reference, &e);
    let c = score.counts;
    assert_eq!(c.edits.substitutions, 2);
    assert_eq!(c.edits.deletions, 1);
    assert_eq!(c.uncertain_reference, 1);
    assert_eq!(
        (c.estimated_time, c.missing_time, c.disjoint_time),
        (1, 1, 1)
    );
    assert_eq!(c.raw.recognized.uncertain, 4);
    assert_eq!(score.displayed_text_and_voice.get(), Some(2.0 / 9.0));
    assert_eq!(words("we’ll"), words("well"));
    let repeated = [
        annotated_word("t0", 0.0, "yes", "A"),
        annotated_word("t0", 1.0, "yes", "B"),
    ];
    let mut h = word_evidence(&repeated);
    h.words.remove(0);
    let score = evaluate_words(&repeated, &h);
    assert_eq!(score.counts.raw.recognized.correct, 1);
    assert_eq!(score.counts.edits.deletions, 1);
    assert_eq!(score.displayed_text_and_voice.get(), Some(0.5));
    h.words.push(h.words[0].clone());
    h.words.push(h.words[0].clone());
    assert_eq!(evaluate_words(&repeated, &h).counts.edits.insertions, 1);
}

#[test]
fn english_named_and_anonymous_outcomes_require_independent_truth() {
    let mut reference = [
        annotated_word("t0", 0.0, "can", "A"),
        annotated_word("t0", 1.0, "ship", "B"),
    ];
    reference[0].unregistered = false;
    reference[0].person_id = Some(PersonId::parse("p-000001").unwrap());
    let mut e = word_evidence(&reference);
    let names = |e: &evidence::Evidence| {
        evaluate_words(&reference, e)
            .counts
            .displayed
            .unwrap()
            .names
            .unwrap()
    };
    assert_eq!(names(&e).missing, 1);
    assert_eq!(names(&e).kept_anonymous, 1);
    e.displayed
        .as_mut()
        .unwrap()
        .named
        .insert(sid(1), "p-000001".into());
    e.displayed
        .as_mut()
        .unwrap()
        .named
        .insert(sid(2), "p-000001".into());
    assert_eq!(names(&e).correct, 1);
    assert_eq!(names(&e).wrong, 1);
    e.displayed = None;
    let unavailable = evaluate_words(&reference, &e);
    assert!(unavailable.counts.displayed.is_none());
    assert_eq!(unavailable.displayed_text_and_voice.get(), None);
}

#[test]
fn english_display_matches_saved_meeting_while_calibration_folds_at_point_five() {
    use broscribe_core::{index::Index, ops};
    use schema::{Centroid, ProcessingStatus, Track, TrackRole};
    let fx = Fixture::new();
    let people = [
        Person::new(fx.lib.new_person_id(), "Aster Example"),
        Person::new(fx.lib.new_person_id(), "Birch Example"),
    ];
    fx.lib
        .write(|tx| {
            for p in &people {
                tx.save_person(p)?;
            }
            Ok(())
        })
        .unwrap();
    let before = fx.lib.list_people().unwrap();
    for (similarity, auto_merge, conflict, mic, groups, pending) in [
        (0.65f32, Some(0.8), false, false, 2, 1),
        (0.90, Some(0.8), false, false, 1, 0),
        (0.90, None, false, false, 2, 1),
        (0.90, Some(0.8), true, false, 2, 0),
        (0.90, Some(0.8), false, true, 2, 0),
    ] {
        let thresholds = Thresholds {
            merge: Some(0.5),
            auto_merge,
            ..Default::default()
        };
        let mut m = Meeting::new(
            fx.lib.new_meeting_id().unwrap(),
            Source::Import,
            schema::now(),
        );
        m.processing.status = ProcessingStatus::Analyzed;
        m.duration_s = 6.0;
        m.tracks = vec![Track {
            id: "sys".into(),
            role: TrackRole::System,
        }];
        if mic {
            m.tracks.push(Track {
                id: "mic".into(),
                role: TrackRole::Mic,
            });
            m.setup = Some("headphones".into());
        }
        for (i, person) in people.iter().enumerate() {
            let n = i as u32 + 1;
            let track = if i == 1 && mic { "mic" } else { "sys" };
            let mut s = Speaker::new(sid(n), track);
            let cos = if i == 0 { 1.0 } else { similarity };
            s.centroid = Some(Centroid::new("fake", &[cos, (1.0 - cos * cos).sqrt()], 1));
            s.talk_s = 3.0;
            if conflict {
                s.assignment = Assignment::Confirmed;
                s.person_id = Some(person.id.clone());
            }
            m.speakers.push(s);
            let mut segment = seg(n, n, i as f64 * 3.0, &["ready"]);
            segment.track = track.into();
            m.segments.push(segment);
        }
        let mut engine = m.clone();
        let mut displayed = m.clone();
        let view = evidence::display(
            &mut displayed,
            "fake",
            &Default::default(),
            &[],
            Some(&thresholds),
            true,
        )
        .unwrap();
        assert_eq!(view.pending_merges, pending);
        assert_eq!(ops::effective_speakers(&displayed).count(), groups);
        assert_eq!(displayed.segments, m.segments);
        let (_, remap) =
            worker::merge_turns(&mut engine, "fake", thresholds.merge, None, &[]).unwrap();
        if similarity == 0.65 {
            assert_eq!(engine.speakers.len(), 1);
            assert_eq!(remap.len(), 1);
            assert_eq!(view.group(sid(2)), sid(2));
        }
        fx.lib
            .write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                let mut index = Index::open(tx.root())?;
                crate::finish::finish_meeting(
                    tx,
                    &mut index,
                    &m.id,
                    "fake",
                    Some(&thresholds),
                    broscribe_core::config::UiSpeakerNaming::Off,
                )?;
                Ok(())
            })
            .unwrap();
        let saved = fx.lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            ops::effective_attribution(&saved),
            ops::effective_attribution(&displayed)
        );
        assert_eq!(ops::effective_speakers(&saved).count(), groups);
        assert_eq!(
            ops::duplicate_suggestions(&saved, "fake", Some(&thresholds), &BTreeMap::new())
                .unwrap()
                .len(),
            pending
        );
        assert_eq!(view.group(sid(2)), ops::effective_speaker(&saved, sid(2)));
        assert_eq!(view.named.len(), if conflict { 2 } else { 0 });
    }
    assert_eq!(fx.lib.list_people().unwrap(), before);
}

#[test]
fn english_helper_cost_is_incomplete_and_unsupported_choices_are_not_run() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let env = fx.env();
    let opts = RunOptions {
        set: "s".into(),
        candidates: vec![
            "cohere-transcribe-2.0@auto:empty".into(),
            "cohere-transcribe-2.0@en:empty".into(),
            "active@en:empty".into(),
            "active@auto:approved".into(),
            "active@auto:empty".into(),
            "whisper-large-v3-turbo@auto:empty".into(),
        ],
        ..Default::default()
    };
    let mut launches = 0;
    let out = run(&env, &data, &opts, &mut |req| {
        launches += 1;
        calibration_report(&env, &data, req)
    })
    .unwrap();
    assert_eq!(launches, 4);
    let results = &out.results.candidates;
    for c in &results[..2] {
        let m = c.metrics.as_ref().unwrap();
        assert_eq!(m.wer.get(), Some(0.0));
        assert!(m.annotated.is_none());
        let usage = m.execution.as_ref().unwrap();
        assert!(!usage.cost_complete);
        assert_eq!(usage.worker_cpu_s.get(), Some(1.5));
        assert!(usage.cpu_s.get().is_none());
        assert!(m.peak_rss_bytes.get().is_none());
    }
    // A fake adapter accepting the call but reporting no hint cannot
    // validate the explicit-English condition.
    assert!(
        !results[1]
            .metrics
            .as_ref()
            .unwrap()
            .execution
            .as_ref()
            .unwrap()
            .language_verified
    );
    assert!(results[2].metrics.is_none() && results[3].metrics.is_none());
    assert!(
        results[4]
            .metrics
            .as_ref()
            .unwrap()
            .execution
            .as_ref()
            .unwrap()
            .cost_complete
    );
    let whisper = results[5].metrics.as_ref().unwrap();
    let usage = whisper.execution.as_ref().unwrap();
    assert_eq!(usage.worker_cpu_s.get(), Some(1.5));
    assert!(usage.worker_peak_rss_bytes.get().is_some());
    let registry = Registry::builtin().unwrap();
    if registry
        .require(&results[5].models.asr)
        .unwrap()
        .may_use_metal()
    {
        assert!(!usage.cost_complete);
        assert_eq!(
            usage.cpu_s,
            Metric::unavailable("incomplete cost: Metal GPU usage unavailable")
        );
        assert!(whisper.peak_rss_bytes.get().is_none());
    } else {
        assert!(usage.cost_complete);
        assert_eq!(usage.cpu_s, usage.worker_cpu_s);
        assert_eq!(whisper.peak_rss_bytes, usage.worker_peak_rss_bytes);
    }
}

#[test]
fn english_annotations_require_review_and_valid_tracks_and_intervals() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, false);
    let mut set = load_set(&data, "s").unwrap();
    let opts = RunOptions {
        set: "s".into(),
        candidates: vec!["active".into()],
        ..Default::default()
    };
    set.schema_version = 1;
    save_set(&data, "s", &set).unwrap();
    let old = load_set(&data, "s").unwrap();
    assert_eq!(old.schema_version, 1);
    assert!(old.excerpts[0].reference_words.is_none());
    for (checked, track) in [(false, "t0"), (true, "unknown")] {
        set.excerpts[0].reference_checked = checked;
        set.excerpts[0].reference_words = Some(vec![annotated_word(track, 0.0, "hello", "A")]);
        save_set(&data, "s", &set).unwrap();
        let out = run(&fx.env(), &data, &opts, &mut |_| {
            Ok(bench_active(&fx, &data))
        })
        .unwrap();
        assert!(
            out.results.candidates[0]
                .metrics
                .as_ref()
                .unwrap()
                .annotated
                .is_none()
        );
    }
    set.excerpts[0].reference_words = Some(vec![annotated_word("t0", 8.0, "secret", "A")]);
    save_set(&data, "s", &set).unwrap();
    assert!(
        !load_set(&data, "s")
            .unwrap_err()
            .to_string()
            .contains("secret")
    );
}

#[test]
fn english_alignment_recovers_minimum_edit_counts_and_keeps_internal_apostrophes() {
    use super::alignment::{Token, pairs};
    let tokens = |words: &[String]| {
        words
            .iter()
            .enumerate()
            .map(|(i, w)| Token::new(w, i as f64, i as f64 + 0.5))
            .collect::<Vec<_>>()
    };
    for text in [
        "",
        "one",
        "one two",
        "one two three",
        "three two one",
        "one one two two",
    ] {
        for other in [
            "",
            "one",
            "one two two",
            "three one",
            "one two three four",
            "two one two one",
        ] {
            let (r, h) = (words(text), words(other));
            let indices = pairs(&tokens(&r), &tokens(&h));
            let aligned = indices.iter().flatten().count();
            let sub = indices
                .iter()
                .enumerate()
                .filter(|(i, p)| p.is_some_and(|j| r[*i] != h[j]))
                .count();
            assert_eq!(
                r.len() + h.len() - 2 * aligned + sub,
                word_errors(&r, &h).edits()
            );
        }
    }
    let token = |text| Token::new(text, 0.0, 1.0).text;
    assert_ne!(token("we’ll"), token("well"));
    assert_ne!(token("we’ll"), token("we will"));
    assert_eq!(token("can't"), token("can’t"));
    assert_ne!(token("can’t"), token("can"));
    assert_eq!(token("U.S."), "u.s");
    assert_eq!(token("1,000.50"), "1,000.50");
    assert_eq!(token("Jean-Luc"), "jean-luc");
    assert_eq!(token("你好"), "你好");
}

#[test]
fn english_saved_caption_evidence_is_never_silently_discarded() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, _, _) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    let dir = fx.lib.meeting_dir(&id).unwrap();
    std::fs::write(dir.join("captions.jsonl"), "synthetic unverified evidence").unwrap();
    let excerpt = bench_excerpt(&fx, &data);
    assert!(excerpt.evidence.displayed.is_none());
    assert!(!excerpt.turns.is_empty());
    assert!(!excerpt.text.is_empty());
}

#[test]
fn english_unavailable_timing_keeps_text_without_certifying_authorship() {
    let reference = [annotated_word("t0", 0.0, "ship", "A")];
    let mut e = word_evidence(&reference);
    e.words[0].timing = evidence::Timing::Region;
    let score = evaluate_words(&reference, &e);
    assert_eq!(score.wer.get(), Some(0.0));
    assert_eq!(score.counts.raw.recognized.uncertain, 1);
    assert!(score.displayed_text_and_voice.get().is_none());
    let turns = [turn(0.0, 0.8, "A")];
    let stages = e.stages(Some(&turns), (0.0, 1.0));
    assert_eq!(stages.reference_turns_under_1s, Some(1));
    assert_eq!(stages.reference_speakers_under_1s, Some(1));
    assert_eq!(stages.reference_turns_up_to_1_5s, Some(1));
    assert_eq!(
        stages.raw.clusters_per_speaker.unwrap(),
        Vec::<usize>::new()
    );
}

#[test]
fn english_simultaneous_identical_words_do_not_inherit_reference_order() {
    let mut reference = [
        annotated_word("t0", 0.0, "shipping", "A"),
        annotated_word("t0", 1.0, "ready", "B"),
        annotated_word("t0", 2.0, "yes", "A"),
        annotated_word("t0", 2.0, "yes", "B"),
    ];
    let mut evidence = word_evidence(&reference);
    evidence.words.pop();
    for _ in 0..2 {
        let score = evaluate_words(&reference, &evidence);
        assert_eq!(score.wer.get(), Some(0.25));
        assert_eq!(score.counts.edits.deletions, 1);
        assert_eq!(score.counts.correct_text, 3);
        assert_eq!(score.counts.ambiguous_alignment, 1);
        let voice = score.counts.displayed.unwrap().recognized;
        assert_eq!(
            voice,
            annotated::VoiceCounts {
                correct: 2,
                uncertain: 1,
                ..Default::default()
            }
        );
        reference.swap(2, 3);
    }
}

#[test]
fn english_global_assignment_resolves_a_local_duration_tie() {
    // A overlaps S1 and S2 for three seconds each, B only S1 for three.
    let mut reference = [
        annotated_word("t0", 0.0, "can", "A"),
        annotated_word("t0", 3.0, "ship", "A"),
        annotated_word("t0", 6.0, "today", "B"),
    ];
    for r in &mut reference {
        r.end = r.start + 3.0;
    }
    let mut e = word_evidence(&reference);
    for (i, group) in [1, 2, 1].into_iter().enumerate() {
        e.turns[i].speaker = sid(group);
        e.words[i].speaker = Some(sid(group));
    }
    let score = evaluate_words(&reference, &e);
    let counts = score.counts.displayed.unwrap().recognized;
    assert_eq!((counts.correct, counts.wrong, counts.uncertain), (2, 1, 0));
    assert_eq!(score.displayed_text_and_voice.get(), Some(2.0 / 3.0));
}

#[test]
fn english_balanced_collapse_has_invariant_aggregate_loss() {
    let reference = ["we", "can", "ship", "no", "we", "can’t"]
        .into_iter()
        .enumerate()
        .map(|(i, text)| annotated_word("t0", i as f64, text, if i < 3 { "A" } else { "B" }))
        .collect::<Vec<_>>();
    let mut e = word_evidence(&reference);
    e.displayed.as_mut().unwrap().remap.insert(sid(2), sid(1));
    let score = evaluate_words(&reference, &e);
    assert_eq!(score.wer.get(), Some(0.0));
    assert_eq!(score.counts.raw.recognized.correct, 6);
    let displayed = score.counts.displayed.unwrap();
    for counts in [displayed.recognized, displayed.human_time] {
        assert_eq!((counts.correct, counts.wrong, counts.uncertain), (3, 3, 0));
    }
    assert_eq!(score.displayed_text_and_voice.get(), Some(0.5));

    // The overlap tie remains, but there are now either two or three
    // correct attributions among five recognized words.
    e.words.pop();
    let score = evaluate_words(&reference, &e);
    let counts = score.counts.displayed.unwrap().recognized;
    assert_eq!((counts.correct, counts.wrong, counts.uncertain), (0, 0, 5));
    assert_eq!(
        score.counts.displayed.unwrap().recognized_correct_range,
        Some([2, 3])
    );
    assert!(score.displayed_text_and_voice.get().is_none());

    // A separate voice has an unambiguous attribution even when the
    // collapsed pair has no single aggregate score.
    let mut extended = reference;
    extended.push(annotated_word("t0", 6.0, "later", "C"));
    let mut e = word_evidence(&extended);
    e.displayed.as_mut().unwrap().remap.insert(sid(2), sid(1));
    e.words.remove(5);
    let shown = evaluate_words(&extended, &e).counts.displayed.unwrap();
    assert_eq!(shown.recognized.correct, 1);
    assert_eq!(shown.recognized.uncertain, 5);
    assert_eq!(shown.recognized_correct_range, Some([3, 4]));
}

#[test]
fn benchmark_excludes_standalone_enrollment_by_track_hash_for_me_and_guests() {
    for own in [true, false] {
        let mut fx = Fixture::new();
        let data = data_dir(&fx);
        let (_, mic, system) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
        let wav = if own { mic } else { system };
        let mut person = Person::new(fx.lib.new_person_id(), "Synthetic Voice");
        person.is_self = own;
        let model = enroll(&fx, &person, &wav, None);
        calibrated(&mut fx, model);
        let mut prints = fx.lib.load_voiceprints(&person.id).unwrap();
        for (hash, named) in [
            ("b".repeat(64), true),
            (crate::audio::file_sha256(&wav).unwrap().0, false),
        ] {
            prints.embeddings[0].source.sha256 = Some(hash);
            fx.lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
            let e = bench_excerpt(&fx, &data);
            assert_eq!(
                e.speakers
                    .iter()
                    .any(|s| s.person.as_deref() == Some(person.id.as_str())),
                named
            );
            assert_eq!(
                e.evidence
                    .displayed
                    .unwrap()
                    .named
                    .values()
                    .any(|p| p == person.id.as_str()),
                named
            );
            assert_eq!(fx.lib.load_voiceprints(&person.id).unwrap(), prints);
        }
    }
}

#[test]
fn english_coactive_clusters_contribute_once_after_grouping() {
    let mut reference = [
        annotated_word("t0", 0.0, "ship", "A"),
        annotated_word("t0", 0.4, "no", "B"),
    ];
    reference[0].end = 0.4;
    reference[1].end = 1.0;
    let mut e = word_evidence(&reference);
    e.words.remove(0);
    e.words[0].speaker = Some(sid(1));
    e.turns[1].speaker = sid(1);
    e.turns.push(crate::Turn {
        speaker: sid(2),
        start: 0.0,
        end: 0.4,
    });
    e.displayed.as_mut().unwrap().remap.insert(sid(2), sid(1));
    e.calibration.remap.insert(sid(2), sid(1));
    let counts = evaluate_words(&reference, &e).counts;
    assert_eq!(counts.raw.human_time.uncertain, 1);
    for stage in [counts.calibration, counts.displayed.unwrap()] {
        assert_eq!(stage.recognized.correct, 1);
        assert_eq!(stage.human_time.uncertain, 0);
    }
}

#[test]
fn english_decimal_ties_are_invariant_to_recording_offset() {
    for (shift, start) in [(0.0, 0.25), (1.0, 8.19), (500.0, 20.20), (2700.0, 0.25)] {
        let mut words = [
            annotated_word("t0", shift + start - 0.05, "yes", "A"),
            annotated_word("t0", shift + start + 0.05, "yes", "B"),
        ];
        words[0].end = shift + start + 0.20;
        words[1].end = shift + start + 0.30;
        let mut e = word_evidence(&words);
        e.words.truncate(1);
        e.words[0].start = shift + f64::from(start as f32);
        e.words[0].end = e.words[0].start + 0.25;
        for _ in 0..2 {
            let counts = evaluate_words(&words, &e).counts;
            assert_eq!(counts.ambiguous_alignment, 1);
            assert_eq!(counts.raw.recognized.uncertain, 1);
            words.reverse();
        }
    }
}

#[test]
fn english_equal_start_uses_end_time_and_unknown_authors_do_not_prove_a_switch() {
    let mut words = [
        annotated_word("t0", 2.0, "okay", "A"),
        annotated_word("t0", 2.0, "sure", "B"),
    ];
    words[0].end = 2.6;
    words[1].end = 2.4;
    let mut e = word_evidence(&words);
    e.words[0].start = 2.3;
    e.words[0].end = 2.6;
    e.words[1].end = 2.3;
    assert_eq!(evaluate_words(&words, &e).wer.get(), Some(0.0));
    words.reverse();
    assert_eq!(evaluate_words(&words, &e).wer.get(), Some(0.0));
    words[0].speaker = None;
    words[0].uncertain = true;
    assert_eq!(
        evaluate_words(&words, &e).counts.raw.near_switch,
        Default::default()
    );
}

#[test]
fn english_text_edit_omits_only_publication_preview() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    let (id, _, _) = paired_meeting(&fx, &data, &[(Some(0), 8.0)]);
    let mut m = fx.lib.load_meeting(&id).unwrap();
    let mut line = seg(1, 1, 1.0, &["can't"]);
    line.original_text = Some("can".into());
    m.speakers.push(Speaker::new(sid(1), "t0"));
    m.segments.push(line);
    fx.lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let e = bench_excerpt(&fx, &data);
    assert!(e.evidence.displayed.is_none());
    assert!(!e.turns.is_empty() && !e.evidence.words.is_empty());
    assert_eq!(fx.lib.load_meeting(&id).unwrap(), m);
}

#[test]
fn english_checked_silence_is_neutral_but_cannot_verify_conditions_alone() {
    let fx = Fixture::new();
    let data = data_dir(&fx);
    audio_set(&fx, &data, true);
    let mut set = load_set(&data, "s").unwrap();
    set.excerpts.push(Excerpt {
        id: "e2".into(),
        audio_path: Some(fx.wav("silence.wav", &[(None, 8.0)])),
        reference_text: Some(String::new()),
        reference_words: Some(vec![]),
        reference_turns: None,
        ..set.excerpts[0].clone()
    });
    let opts = RunOptions {
        set: "s".into(),
        candidates: vec!["active@auto:empty".into()],
        ..Default::default()
    };
    for (speech, checked, expected) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        set.excerpts.last_mut().unwrap().reference_checked = checked;
        if !speech {
            set.excerpts.remove(0);
        }
        save_set(&data, "s", &set).unwrap();
        let out = run(&fx.env(), &data, &opts, &mut |req| {
            calibration_report(&fx.env(), &data, req)
        })
        .unwrap();
        let c = &out.results.candidates[0];
        let execution = c.metrics.as_ref().unwrap().execution.as_ref().unwrap();
        assert_eq!(execution.language_verified, expected);
        assert_eq!(execution.vocabulary_verified, expected);
        assert!(!c.excerpts.last().unwrap().prompt.unwrap().verified);
    }
}
