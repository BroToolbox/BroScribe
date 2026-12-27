use std::path::Path;
use std::sync::Mutex;

use broscribe_core::config::Thresholds;
use broscribe_core::queue::IMPORT_KIND;
use broscribe_core::schema::{Assignment, Person};
use broscribe_core::{Library, SpeakerId};
use broscribe_models::SpeakerEmbedder;
use chrono::DateTime;

use super::*;
use crate::audio::file_sha256;
use crate::import::{ImportOptions, import_file};
use crate::manifest::{ManifestParticipant, ManifestPerson, SpeakerHint};
use crate::testutil::{Fixture, models};

const MODEL: &str = "nemo-titanet-large";

fn sid(n: u32) -> SpeakerId {
    SpeakerId::new(n).unwrap()
}

fn hint(name: Option<&str>, is_self: bool, ranges: &[(f64, f64)]) -> SpeakerHint {
    SpeakerHint {
        name: name.map(str::to_owned),
        email: None,
        is_self,
        ranges: ranges.to_vec(),
    }
}

fn entry(i: usize, path: &Path, day: u32, hints: Vec<SpeakerHint>) -> ManifestMeeting {
    ManifestMeeting {
        index: i,
        audio_path: path.to_owned(),
        sources: Vec::new(),
        per_participant: false,
        source_id: Some(format!("other-tool-{i}")),
        title: Some(format!("Sync {i}")),
        started_at: Some(
            DateTime::parse_from_rfc3339(&format!("2026-10-{day:02}T10:00:00Z")).unwrap(),
        ),
        ended_at: None,
        duration_s: None,
        language: Some("en".into()),
        participants: Vec::new(),
        hints,
    }
}

fn manifest(people: Vec<ManifestPerson>, meetings: Vec<ManifestMeeting>) -> Manifest {
    Manifest {
        id: "test-batch".into(),
        generated_at: None,
        people,
        meetings,
        issues: Vec::new(),
    }
}

/// The user's title in a manifest replaces one a summary suggested, but not a
/// stored title that is no longer the file's.
#[test]
fn a_manifest_title_replaces_a_suggested_one() {
    let fx = Fixture::new();
    let entry = entry(0, &fx.input.join("a.wav"), 1, Vec::new());
    let id = fx.lib.new_meeting_id().unwrap();
    let mut meeting = Meeting::new(id, schema::Source::Import, schema::now());
    meeting.suggest_title("Suggested");
    let mut renamed = meeting.clone();
    renamed.title_source = Some(schema::TitleSource::File);
    for (mut meeting, title) in [(meeting, "Sync 0"), (renamed, "Suggested")] {
        merge_metadata(&mut meeting, &entry, Vec::new(), &[], &[]);
        assert_eq!(meeting.title.as_deref(), Some(title));
    }
}

fn calibrated(fx: &mut Fixture, merge: Option<f32>) {
    let naming =
        broscribe_core::config::SpeakerNaming::custom(Some(90.0), Some(50.0), Some(10.0)).unwrap();
    fx.config.set_speaker_naming(MODEL, naming).unwrap();
    fx.config.identity.insert(
        MODEL.into(),
        Thresholds {
            merge,
            // Re-finishing a `done` meeting never groups, whatever the threshold.
            auto_merge: merge,
            ..fx.config.thresholds(MODEL).unwrap()
        },
    );
}

/// Voices: 0 = the user, 1 = Ana, 2 = Bea, 3 = someone never hinted.
/// Meeting 0 (earlier): Ana and Bea without hints. Meeting 1 (later): the
/// user, Ana and Bea, all hinted.
fn two_meetings(fx: &Fixture) -> Manifest {
    let early = fx.wav(
        "early.wav",
        &[(Some(1), 4.0), (Some(2), 4.0), (Some(1), 2.0)],
    );
    let later = fx.wav(
        "later.wav",
        &[(Some(0), 4.0), (Some(1), 4.0), (Some(2), 4.0)],
    );
    manifest(
        vec![ManifestPerson {
            name: Some("Ana Example".into()),
            email: Some("ana@example.com".into()),
        }],
        vec![
            entry(0, &early, 1, Vec::new()),
            entry(
                1,
                &later,
                2,
                vec![
                    hint(None, true, &[(0.0, 4.0)]),
                    hint(Some("Ana Example"), false, &[(4.0, 8.0)]),
                    hint(Some("Bea Example"), false, &[(8.0, 12.0)]),
                ],
            ),
        ],
    )
}

/// Meetings, people, voiceprints and named speakers in the library.
fn counts(lib: &Library) -> (usize, usize, usize, Vec<(Assignment, Option<String>)>) {
    let people = lib.list_people().unwrap();
    let prints = people
        .iter()
        .map(|p| lib.load_voiceprints(&p.id).unwrap().embeddings.len())
        .sum();
    let mut named = Vec::new();
    for dir in lib.list_meeting_dirs().unwrap() {
        let m = lib.load_meeting_at(&dir).unwrap();
        assert_eq!(m.processing.status, ProcessingStatus::Done);
        for s in &m.speakers {
            let name = s.named_person().map(|p| lib.load_person(p).unwrap().name);
            named.push((s.assignment, name));
        }
    }
    named.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    (
        lib.list_meeting_dirs().unwrap().len(),
        people.len(),
        prints,
        named,
    )
}

fn meeting_by_source(lib: &Library, source_id: &str) -> Meeting {
    lib.list_meeting_dirs()
        .unwrap()
        .into_iter()
        .map(|d| lib.load_meeting_at(&d).unwrap())
        .find(|m| m.source_id.as_deref() == Some(source_id))
        .unwrap()
}

fn queue_jobs(lib: &Library) -> usize {
    Queue::open(lib.root())
        .unwrap()
        .list(MANIFEST_KIND)
        .unwrap()
        .len()
}

#[test]
fn hint_in_a_later_meeting_names_a_speaker_in_an_earlier_one() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.analyzed, 2);
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!(s.people_seeded, 1);
    // Me and Bea are created from hints; Ana was seeded.
    assert_eq!(s.people_created, 2);
    assert_eq!(
        s.people.iter().filter(|p| p.enrolled).count(),
        3,
        "{:?}",
        s.people
    );
    assert!(s.notes.is_empty());

    let ana = fx.lib.find_person_by_name("Ana Example").unwrap().unwrap();
    let bea = fx.lib.find_person_by_name("Bea Example").unwrap().unwrap();
    let me = fx.lib.self_person().unwrap().unwrap();
    assert_eq!(me.name, "Me");
    let prints = fx.lib.load_voiceprints(&ana.id).unwrap();
    let hints: Vec<_> = prints
        .embeddings
        .iter()
        .filter(|e| e.source.kind == VoiceprintKind::Hint)
        .collect();
    assert_eq!(hints.len(), 2);
    assert!(
        hints
            .iter()
            .all(|e| e.strength == Strength::Confirmed && e.model == MODEL)
    );
    // Auto-names add weak samples.
    assert!(
        prints
            .embeddings
            .iter()
            .any(|e| e.source.kind == VoiceprintKind::Auto && e.strength == Strength::Weak)
    );

    let early = meeting_by_source(&fx.lib, "other-tool-0");
    let s1 = early.speaker(sid(1)).unwrap();
    assert_eq!(
        (s1.assignment, s1.person_id.as_ref()),
        (Assignment::Auto, Some(&ana.id))
    );
    let s2 = early.speaker(sid(2)).unwrap();
    assert_eq!(
        (s2.assignment, s2.person_id.as_ref()),
        (Assignment::Auto, Some(&bea.id))
    );
    let md = std::fs::read_to_string(
        fx.lib
            .meeting_dir(&early.id)
            .unwrap()
            .join(broscribe_core::paths::MEETING_MD),
    )
    .unwrap();
    assert!(md.contains("Ana Example:"), "{md}");

    // Completed batch: none of its jobs (nor their hints) remain.
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert!(s.jobs_removed >= 2);

    // Running it again changes nothing.
    let before = counts(&fx.lib);
    let again = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(again.analyzed, 0);
    assert_eq!(again.existing, 2);
    assert_eq!(counts(&fx.lib), before);
    assert_eq!(queue_jobs(&fx.lib), 0);
}

#[test]
fn interrupted_batches_resume_with_identical_counts() {
    let mut reference = Fixture::new();
    calibrated(&mut reference, None);
    let man = two_meetings(&reference);
    import_manifest(
        &reference.env(),
        &mut models(),
        &man,
        &BatchOptions::default(),
    )
    .unwrap();
    let expected = counts(&reference.lib);

    for point in [
        FailPoint::AfterHints,
        FailPoint::AfterPhase1,
        FailPoint::AfterPhase2,
    ] {
        let mut fx = Fixture::new();
        calibrated(&mut fx, None);
        let man = two_meetings(&fx);
        FAIL_AT.set(Some(point));
        let err =
            import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
        assert!(is_failpoint(&err), "{point:?}: {err}");
        if point == FailPoint::AfterHints {
            // hints.json is written, the meeting is not published.
            assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
            let q = Queue::open(fx.lib.root()).unwrap();
            let job = &q.list(MANIFEST_KIND).unwrap()[0];
            assert!(q.job_dir(&job.id).join(HINTS_JSON).is_file());
        } else {
            assert_eq!(queue_jobs(&fx.lib), 2);
        }
        let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
        assert!(s.failed.is_empty(), "{point:?}: {:?}", s.failed);
        if point != FailPoint::AfterHints {
            assert_eq!(s.reused, 2, "{point:?}");
        }
        assert_eq!(counts(&fx.lib), expected, "{point:?}");
        assert_eq!(queue_jobs(&fx.lib), 0);
    }
}

#[test]
fn done_meeting_with_a_confirmation_passes_phase_3_unchanged_after_merge_is_set() {
    let mut fx = Fixture::new();
    let file = fx.wav(
        "call.wav",
        &[(Some(1), 4.0), (Some(2), 4.0), (Some(3), 4.0)],
    );
    let imported = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
    let zed = Person::new(fx.lib.new_person_id(), "Zed Example");
    fx.lib
        .write(|tx| {
            tx.save_person(&zed)?;
            tx.update_meeting(&imported.meeting_id, |m| {
                let s = m.speaker_mut(sid(1)).unwrap();
                s.assignment = Assignment::Confirmed;
                s.person_id = Some(zed.id.clone());
                Ok(())
            })
            .map(|_| ())
        })
        .unwrap();
    let before = fx.lib.load_meeting(&imported.meeting_id).unwrap();
    // A merge threshold that would fold every cluster of an analyzed meeting.
    calibrated(&mut fx, Some(-1.0));
    let man = manifest(
        Vec::new(),
        vec![entry(
            0,
            &file,
            3,
            vec![
                hint(Some("Ana Example"), false, &[(4.0, 8.0)]),
                hint(Some("Bea Example"), false, &[(8.0, 12.0)]),
            ],
        )],
    );
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.existing, 1);
    assert_eq!(s.merged_speakers, 0);
    let after = fx.lib.load_meeting(&imported.meeting_id).unwrap();
    let ids = |m: &Meeting| m.speakers.iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(ids(&after), ids(&before));
    let s1 = after.speaker(sid(1)).unwrap();
    assert_eq!(
        (s1.assignment, s1.person_id.as_ref()),
        (Assignment::Confirmed, Some(&zed.id))
    );
    // Manifest metadata merged into the file-derived meeting.
    assert_eq!(after.source_id.as_deref(), Some("other-tool-0"));
    assert_eq!(after.title.as_deref(), Some("Sync 0"));
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
}

#[test]
fn speaker_confirmed_between_phases_2_and_3_keeps_assignment_and_id() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, Some(-1.0));
    let file = fx.wav("w.wav", &[(Some(1), 4.0), (Some(2), 4.0), (Some(3), 4.0)]);
    let man = manifest(
        Vec::new(),
        vec![entry(
            0,
            &file,
            1,
            vec![
                hint(Some("Ana Example"), false, &[(0.0, 4.0)]),
                hint(Some("Bea Example"), false, &[(4.0, 8.0)]),
            ],
        )],
    );
    FAIL_AT.set(Some(FailPoint::AfterPhase2));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let m = meeting_by_source(&fx.lib, "other-tool-0");
    assert_eq!(m.processing.status, ProcessingStatus::Analyzed);
    let zed = Person::new(fx.lib.new_person_id(), "Zed Example");
    fx.lib
        .write(|tx| {
            tx.save_person(&zed)?;
            tx.update_meeting(&m.id, |m| {
                let s = m.speaker_mut(sid(3)).unwrap();
                s.assignment = Assignment::Confirmed;
                s.person_id = Some(zed.id.clone());
                Ok(())
            })
            .map(|_| ())
        })
        .unwrap();
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    let after = fx.lib.load_meeting(&m.id).unwrap();
    assert_eq!(after.processing.status, ProcessingStatus::Done);
    let s3 = after.speaker(sid(3)).unwrap();
    assert_eq!(
        broscribe_core::ops::effective_speaker(&after, sid(3)),
        sid(3),
        "the confirmed speaker is never grouped under another"
    );
    assert_eq!(
        (s3.assignment, s3.person_id.as_ref()),
        (Assignment::Confirmed, Some(&zed.id))
    );
}

#[test]
fn resuming_reports_forgotten_hints_only_for_the_affected_batch() {
    let fx = Fixture::new();
    let mut first = two_meetings(&fx);
    let mut second = manifest(Vec::new(), vec![first.meetings.remove(0)]);
    second.id = "test-batch-b".into();
    for batch in [&first, &second] {
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), batch, &BatchOptions::default()).unwrap_err();
    }
    // A checkpoint restored after a forget still has the old hint.
    let queue = Queue::open(fx.lib.root()).unwrap();
    let job = JobId::for_key(MANIFEST_KIND, "other-tool-1");
    let (bytes, _) = queue.read_metadata(&job, HINTS_JSON).unwrap().unwrap();
    ops::with_index(&fx.lib, |tx, index| {
        ops::forget_person(tx, index, "Ana Example")
    })
    .unwrap();
    queue.write_metadata(&job, HINTS_JSON, &bytes).unwrap();
    let summary = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(summary.resolved, 2);
    assert_eq!(summary.forgotten, 1);
    assert_eq!(
        summary
            .notes
            .iter()
            .filter(|n| n.contains("forgotten"))
            .count(),
        1
    );
}

#[test]
fn forgetting_a_person_scrubs_an_interrupted_batch() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let ana = fx.lib.find_person_by_name("Ana Example").unwrap().unwrap();
    let q = Queue::open(fx.lib.root()).unwrap();
    let mentions = || {
        q.list(MANIFEST_KIND)
            .unwrap()
            .iter()
            .filter_map(|j| HintsFile::read(&q.job_dir(&j.id).join(HINTS_JSON)).ok())
            .map(|h| {
                h.people
                    .iter()
                    .filter(|p| p.person_key == "ana example")
                    .count()
                    + h.speakers
                        .iter()
                        .filter(|p| p.person_key == "ana example")
                        .count()
            })
            .sum::<usize>()
    };
    assert!(mentions() > 0);
    ops::with_index(&fx.lib, |tx, index| {
        ops::forget_person(tx, index, ana.id.as_str())
    })
    .unwrap();
    assert_eq!(mentions(), 0);
    // The resumed batch does not give Ana her voice back (`people[]` may
    // seed her name again, without voiceprints).
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    if let Some(p) = fx.lib.find_person_by_name("Ana Example").unwrap() {
        assert!(
            fx.lib
                .load_voiceprints(&p.id)
                .unwrap()
                .embeddings
                .is_empty()
        );
    }
}

#[test]
fn self_only_hints_report_insufficient_evidence() {
    let fx = Fixture::new();
    let file = fx.wav("solo.wav", &[(Some(0), 4.0), (Some(3), 4.0)]);
    let man = manifest(
        Vec::new(),
        vec![entry(0, &file, 1, vec![hint(None, true, &[(0.0, 4.0)])])],
    );
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    let me = &s.people[0];
    assert!(me.is_self && !me.enrolled);
    assert_eq!(me.reason, AgreementReason::InsufficientEvidence);
    assert!(s.notes[0].contains("--enroll-me"), "{:?}", s.notes);
}

#[test]
fn move_handling_is_unsupported() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    let err = import_manifest(
        &fx.env(),
        &mut models(),
        &man,
        &BatchOptions {
            handling: Some(Handling::Move),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(err.code(), "unsupported");
}

/// Hint prints as (person name, recording, start ms, end ms, id).
fn hint_prints(lib: &Library) -> BTreeSet<(String, Option<String>, i64, i64, String)> {
    let mut out = BTreeSet::new();
    for p in lib.list_people().unwrap() {
        for e in lib.load_voiceprints(&p.id).unwrap().embeddings {
            if e.source.kind != VoiceprintKind::Hint {
                continue;
            }
            // Keyed by the recording whenever the audio is known.
            let m = lib
                .load_meeting(e.source.meeting_id.as_ref().unwrap())
                .unwrap();
            let sha = m.recording.as_ref().map(|r| r.sha256.clone());
            assert_eq!(e.source.sha256, sha);
            assert_eq!(
                e.id,
                schema::voiceprint_id(
                    &p.id,
                    &e.model,
                    VoiceprintOrigin::of_meeting(&m),
                    e.source.start,
                    e.source.end,
                    e.source.kind,
                )
            );
            out.insert((
                p.name.clone(),
                e.source.sha256.clone(),
                (e.source.start * 1000.0).round() as i64,
                (e.source.end * 1000.0).round() as i64,
                e.id,
            ));
        }
    }
    out
}

#[test]
fn embedding_only_pass_gives_the_phase1_voiceprint_ids() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    let first = hint_prints(&fx.lib);
    assert!(!first.is_empty());

    // The jobs are gone: the second run embeds the hints of the existing
    // meetings again and must find the same IDs.
    let again = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(again.existing, 2);
    assert_eq!(again.voiceprints_added, 0);
    assert_eq!(hint_prints(&fx.lib), first);

    // A meeting imported on its own first, then hinted by a batch: the
    // embedding-only pass keys the same hint ranges by the same recording as
    // the batch analysis did (its stored segments may give fewer clean pieces).
    let mut other = Fixture::new();
    calibrated(&mut other, None);
    let man2 = two_meetings(&other);
    for m in &man2.meetings {
        import_file(
            &other.env(),
            &mut models(),
            &m.audio_path,
            &ImportOptions::default(),
        )
        .unwrap();
    }
    let s = import_manifest(&other.env(), &mut models(), &man2, &BatchOptions::default()).unwrap();
    assert_eq!(s.existing, 2);
    let strip = |set: BTreeSet<(String, Option<String>, i64, i64, String)>| {
        set.into_iter()
            .map(|(n, sha, a, b, _)| (n, sha, a, b))
            .collect::<BTreeSet<_>>()
    };
    let embedded_only = strip(hint_prints(&other.lib));
    assert!(!embedded_only.is_empty());
    assert!(embedded_only.is_subset(&strip(first)), "{embedded_only:?}");
}

#[test]
fn setup_identity_names_me_and_matches_the_user() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    fx.config.setup.name = Some("Bruno Sample".into());
    fx.config.setup.emails = vec!["bruno@example.com".into()];
    let mut man = two_meetings(&fx);
    man.people.push(ManifestPerson {
        name: Some("Bruno Sample".into()),
        email: Some("Bruno@Example.com".into()),
    });
    let later = &mut man.meetings[1];
    // The user's hint carries their e-mail instead of `is_self`.
    later.hints[0] = SpeakerHint {
        name: None,
        email: Some("BRUNO@example.com".into()),
        is_self: false,
        ranges: vec![(0.0, 4.0)],
    };
    later.participants.push(ManifestParticipant {
        name: Some("bruno sample".into()),
        email: None,
        is_self: false,
    });
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    // Only Ana is seeded; the user is not a second, non-self person.
    assert_eq!(s.people_seeded, 1);
    let people = fx.lib.list_people().unwrap();
    assert_eq!(people.len(), 3, "{people:?}");
    let me = fx.lib.self_person().unwrap().unwrap();
    assert_eq!(me.name, "Bruno Sample");
    assert_eq!(me.emails, ["BRUNO@example.com"]);
    assert!(s.people.iter().any(|p| p.is_self && p.enrolled));
    let m = meeting_by_source(&fx.lib, "other-tool-1");
    assert!(m.participants.iter().all(|p| p.is_self));
}

#[test]
fn new_me_falls_back_to_the_hint_name_then_me() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let mut man = two_meetings(&fx);
    man.meetings[1].hints[0].name = Some("Bru".into());
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(fx.lib.self_person().unwrap().unwrap().name, "Bru");
}

fn batch_files(lib: &Library) -> usize {
    std::fs::read_dir(Queue::open(lib.root()).unwrap().dir())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(BATCH_PREFIX)
        })
        .count()
}

#[test]
fn interrupted_single_import_is_finished_on_rerun() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let file = fx.wav("one.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    FAIL_AT.set(Some(FailPoint::ImportAfterSave));
    let err = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap_err();
    assert!(is_failpoint(&err), "{err}");
    let dirs = fx.lib.list_meeting_dirs().unwrap();
    assert_eq!(dirs.len(), 1);
    let saved = fx.lib.load_meeting_at(&dirs[0]).unwrap();
    assert_eq!(saved.processing.status, ProcessingStatus::Analyzed);

    let again = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
    assert!(!again.already_exists);
    assert_eq!(again.meeting_id, saved.id);
    let done = fx.lib.load_meeting(&saved.id).unwrap();
    assert_eq!(done.processing.status, ProcessingStatus::Done);
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
    let q = Queue::open(fx.lib.root()).unwrap();
    assert!(q.list(IMPORT_KIND).unwrap().is_empty());

    let third = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
    assert!(third.already_exists);
    assert_eq!(fx.lib.load_meeting(&saved.id).unwrap(), done);
}

#[test]
fn batches_only_enroll_resolve_and_clean_their_own_jobs() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let mut a = two_meetings(&fx);
    a.id = "batch-a".into();
    // Only batch A hints Caio (voice 2 of the earlier meeting).
    a.meetings[0].hints = vec![hint(Some("Caio Example"), false, &[(4.0, 8.0)])];
    // Batch B: a meeting of its own plus A's later meeting (a shared job).
    let own = fx.wav("own.wav", &[(Some(1), 4.0), (Some(3), 4.0)]);
    let mut b = manifest(
        Vec::new(),
        vec![
            entry(
                5,
                &own,
                3,
                vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])],
            ),
            a.meetings[1].clone(),
        ],
    );
    b.id = "batch-b".into();

    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &a, &BatchOptions::default()).unwrap_err();
    assert_eq!(queue_jobs(&fx.lib), 2);

    let s = import_manifest(&fx.env(), &mut models(), &b, &BatchOptions::default()).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!((s.analyzed, s.reused), (1, 1));
    assert_eq!(s.resolved, 2);
    // B never enrolled from A's hints nor resolved A's own meeting.
    assert!(
        fx.lib
            .find_person_by_name("Caio Example")
            .unwrap()
            .is_none()
    );
    let early = meeting_by_source(&fx.lib, "other-tool-0");
    assert_eq!(early.processing.status, ProcessingStatus::Analyzed);
    let later = meeting_by_source(&fx.lib, "other-tool-1");
    assert_eq!(later.processing.status, ProcessingStatus::Done);
    // B's own job is gone; the shared one stays for A, with its hints.
    assert_eq!(queue_jobs(&fx.lib), 2);
    let q = Queue::open(fx.lib.root()).unwrap();
    assert!(
        q.list(MANIFEST_KIND)
            .unwrap()
            .iter()
            .all(|j| q.job_dir(&j.id).join(HINTS_JSON).is_file())
    );
    assert_eq!(batch_files(&fx.lib), 1);

    // A, run again, finishes with its own hints and cleans up everything.
    let s = import_manifest(&fx.env(), &mut models(), &a, &BatchOptions::default()).unwrap();
    assert_eq!(s.reused, 2);
    assert_eq!(s.resolved, 2);
    assert!(
        fx.lib
            .find_person_by_name("Caio Example")
            .unwrap()
            .is_some()
    );
    let early = meeting_by_source(&fx.lib, "other-tool-0");
    assert_eq!(early.processing.status, ProcessingStatus::Done);
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert_eq!(batch_files(&fx.lib), 0);
}

#[test]
fn enrollment_waits_while_another_process_analyzes_an_entry() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    // Another live process holds the later meeting's job.
    let q = Queue::open(fx.lib.root()).unwrap();
    let job = fx
        .lib
        .write(|tx| q.enqueue(tx, MANIFEST_KIND, "other-tool-1", serde_json::json!({})))
        .unwrap();
    let other = broscribe_platform::fakes::FakeProcessProbe::new(4242);
    fx.probe.set_alive(4242, true);
    let lease = q.claim(&fx.lib, &job, &other).unwrap().unwrap();

    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.busy, 1);
    assert!(
        s.notes.iter().any(|n| n.contains("still being analyzed")),
        "{:?}",
        s.notes
    );
    assert!(s.people.is_empty());
    assert_eq!(s.resolved, 0);
    let early = meeting_by_source(&fx.lib, "other-tool-0");
    assert_eq!(early.processing.status, ProcessingStatus::Analyzed);
    assert!(fx.lib.find_person_by_name("Bea Example").unwrap().is_none());

    // Once the other process lets go, running the batch again finishes it.
    lease.release(&fx.lib).unwrap();
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.resolved, 2);
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert_eq!(batch_files(&fx.lib), 0);
}

/// Runs `hook` once, at the first embedding: a pause before publication in
/// which another process acts.
struct HookEmbedder {
    inner: Box<dyn SpeakerEmbedder + Send>,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl SpeakerEmbedder for HookEmbedder {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn dim(&self) -> usize {
        self.inner.dim()
    }
    fn embed(&self, samples_16k: &[f32]) -> Result<Option<Vec<f32>>> {
        let hook = self.hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.inner.embed(samples_16k)
    }
}

#[test]
fn people_forgotten_during_analysis_are_not_recreated_from_stale_work() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let later = fx.wav(
        "later.wav",
        &[(Some(0), 4.0), (Some(1), 8.0), (Some(2), 4.0)],
    );
    let man = manifest(
        vec![ManifestPerson {
            name: Some("Ana Example".into()),
            email: None,
        }],
        vec![entry(
            0,
            &later,
            2,
            vec![
                hint(None, true, &[(0.0, 4.0)]),
                hint(Some("Ana Example"), false, &[(4.0, 12.0)]),
                hint(Some("Bea Example"), false, &[(12.0, 16.0)]),
            ],
        )],
    );
    let mut m = models();
    let other = Library::open(fx.lib.root()).unwrap();
    m.embedder = Box::new(HookEmbedder {
        inner: m.embedder,
        hook: Mutex::new(Some(Box::new(move || {
            ops::with_index(&other, |tx, index| {
                ops::forget_person(tx, index, "Ana Example")
            })
            .unwrap();
        }))),
    });
    let s = import_manifest(&fx.env(), &mut m, &man, &BatchOptions::default()).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!(s.forgotten, 1);
    assert!(
        s.notes.iter().any(|n| n.contains("forgotten")),
        "{:?}",
        s.notes
    );
    // The stale analysis did not bring Ana back, nor give anyone her voice.
    assert!(fx.lib.find_person_by_name("Ana Example").unwrap().is_none());
    assert_eq!(fx.lib.list_people().unwrap().len(), 2);
    assert!(s.people.iter().all(|p| p.name != "Ana Example"));

    // A new run after the forget uses her hints again (the embedding-only
    // pass of this short meeting gives too few pieces to enroll anyone but
    // the user; what matters is that her hints are not dropped).
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.forgotten, 0);
    let ana = fx.lib.find_person_by_name("Ana Example").unwrap().unwrap();
    assert!(
        s.people
            .iter()
            .any(|p| p.person_id == ana.id && p.samples > 0),
        "{:?}",
        s.people
    );
}

/// A single-file entry whose file changes after the batch hashed it (here
/// during its analysis) is never published with audio other than the hash
/// it records: the entry fails and the original stays as it is. A new run
/// imports the file as it is now, its library copy holding those bytes.
#[test]
fn a_file_changed_after_hashing_is_never_published_as_its_copy() {
    let fx = Fixture::new();
    let path = fx.wav("changing.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let other = fx.wav("other.wav", &[(Some(2), 4.0), (Some(1), 4.0)]);
    let man = manifest(Vec::new(), vec![entry(0, &path, 1, Vec::new())]);
    let mut m = models();
    let changed = path.clone();
    m.embedder = Box::new(HookEmbedder {
        inner: m.embedder,
        hook: Mutex::new(Some(Box::new(move || {
            std::fs::copy(&other, &changed).unwrap();
        }))),
    });
    let s = import_manifest(&fx.env(), &mut m, &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.failed.len(), 1, "{:?}", s.failed);
    assert_eq!(s.failed[0].source_id.as_deref(), Some("other-tool-0"));
    assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
    let current = std::fs::read(&path).unwrap();
    assert_eq!(current, std::fs::read(fx.input.join("other.wav")).unwrap());

    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    let meeting = meeting_by_source(&fx.lib, "other-tool-0");
    let recording = meeting.recording.unwrap();
    let dir = fx.lib.meeting_dir(&meeting.id).unwrap();
    assert_eq!(std::fs::read(dir.join(&recording.path)).unwrap(), current);
    assert_eq!(recording.sha256, file_sha256(&path).unwrap().0);
}

/// A long manifest hashes every file first. One replaced before its turn is
/// neither imported in place nor used to learn a hinted voice.
#[test]
fn a_file_replaced_while_an_earlier_entry_runs_teaches_nothing() {
    for existing in [false, true] {
        let mut fx = Fixture::new();
        calibrated(&mut fx, None);
        let first = fx.wav("first.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
        let second = fx.wav("second.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let other = fx.wav("other.wav", &[(Some(2), 4.0), (Some(3), 4.0)]);
        let options = BatchOptions {
            handling: Some(Handling::Reference),
            ..Default::default()
        };
        if existing {
            let man = manifest(Vec::new(), vec![entry(1, &second, 2, Vec::new())]);
            let s = import_manifest(&fx.env(), &mut models(), &man, &options).unwrap();
            assert!(s.failed.is_empty(), "{:?}", s.failed);
        }
        let hints = vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])];
        let mut man = manifest(
            Vec::new(),
            vec![entry(0, &first, 1, Vec::new()), entry(1, &second, 2, hints)],
        );
        man.id = "second-batch".into();
        let mut m = models();
        m.embedder = Box::new(HookEmbedder {
            inner: m.embedder,
            hook: Mutex::new(Some(Box::new(move || {
                crate::testutil::replace_file(&other, &second);
            }))),
        });
        let s = import_manifest(&fx.env(), &mut m, &man, &options).unwrap();
        assert_eq!(s.failed.len(), 1, "{:?}", s.failed);
        let refused = &s.failed[0].message;
        assert!(refused.ends_with(ops::RECORDING_CHANGED), "{refused}");
        let meetings = fx.lib.list_meeting_dirs().unwrap().len();
        assert_eq!(meetings, 1 + usize::from(existing));
        assert!(fx.lib.find_person_by_name("Ana Example").unwrap().is_none());
    }
}

/// Re-embedding for a new voice model treats a replaced file as a missing one:
/// the retry ends and says to put the recording back.
#[test]
fn a_replaced_reference_is_not_offered_again_for_reembedding() {
    let fx = Fixture::new();
    let file = fx.wav("call.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let copy = fx.input.join("copy.wav");
    std::fs::copy(&file, &copy).unwrap();
    let options = BatchOptions {
        handling: Some(Handling::Reference),
        ..Default::default()
    };
    let run = |path: &Path| {
        let man = manifest(Vec::new(), vec![entry(0, path, 1, Vec::new())]);
        import_manifest(&fx.env(), &mut models(), &man, &options).unwrap()
    };
    assert!(run(&file).failed.is_empty());
    let id = meeting_by_source(&fx.lib, "other-tool-0").id;
    fx.lib
        .write(|tx| {
            tx.update_meeting(&id, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                Ok(())
            })
        })
        .unwrap();
    fx.wav("call.wav", &[(Some(2), 4.0), (Some(3), 4.0)]);
    assert_eq!(run(&copy).reembed_meetings, [id]);
    let s = run(&copy);
    assert!(!s.rerun_requested, "{s:?}");
    assert_eq!(s.reembed_unavailable[0].reason, UnavailableReason::Missing);
}

/// Files left in the queue's job folders that look like staged audio.
fn staged_audio(lib: &Library) -> Vec<std::path::PathBuf> {
    let queue = Queue::open(lib.root()).unwrap();
    let Ok(jobs) = std::fs::read_dir(queue.dir()) else {
        return Vec::new();
    };
    jobs.flatten()
        .filter_map(|job| std::fs::read_dir(job.path()).ok())
        .flat_map(|files| files.flatten().map(|f| f.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("audio."))
        })
        .collect()
}

/// A multi-source entry whose source changes after the batch hashed it
/// (here during its analysis, after decoding) publishes nothing, copied or
/// referenced: no meeting, no staged container left, every source as it
/// is now. A new run imports what the sources hold now, recording their
/// current fingerprint (and, referenced, the per-source hashes of that
/// same pass; owned, the hash of the stored container).
#[test]
fn changed_sources_are_never_published_under_their_old_fingerprint() {
    use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};
    for handling in [Handling::Copy, Handling::Reference] {
        let mut fx = Fixture::new();
        fx.chain.0.push(Box::new(FakeEncodedDecoder));
        let options = BatchOptions {
            handling: Some(handling),
            encoder: std::sync::Arc::new(FakeEncoder::default()),
        };
        let e = sources_entry(&fx, None);
        let first = std::fs::read(&e.sources[0].path).unwrap();
        let other = fx.wav("replacement.wav", &[(Some(3), 4.0)]);
        let replacement = std::fs::read(&other).unwrap();
        let changed = e.sources[1].path.clone();
        let mut m = models();
        m.embedder = Box::new(HookEmbedder {
            inner: m.embedder,
            hook: Mutex::new(Some(Box::new(move || {
                std::fs::copy(&other, &changed).unwrap();
            }))),
        });
        let man = manifest(Vec::new(), vec![e.clone()]);
        let s = import_manifest(&fx.env(), &mut m, &man, &options).unwrap();
        assert_eq!(s.failed.len(), 1, "{handling:?}: {:?}", s.failed);
        assert!(
            fx.lib.list_meeting_dirs().unwrap().is_empty(),
            "{handling:?}"
        );
        assert!(staged_audio(&fx.lib).is_empty(), "{handling:?}");
        assert_eq!(std::fs::read(&e.sources[0].path).unwrap(), first);
        assert_eq!(std::fs::read(&e.sources[1].path).unwrap(), replacement);

        let s = import_manifest(&fx.env(), &mut models(), &man, &options).unwrap();
        assert!(s.failed.is_empty(), "{handling:?}: {:?}", s.failed);
        let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
        let rec = fx.lib.load_meeting_at(&dir).unwrap().recording.unwrap();
        let current = entry_hash(&e).unwrap();
        assert_eq!(rec.source_sha256.as_deref(), Some(current.sha256.as_str()));
        if handling == Handling::Reference {
            let recorded: Vec<_> = rec.sources.iter().map(|s| s.sha256.clone()).collect();
            let files: Vec<_> = e
                .sources
                .iter()
                .map(|s| file_sha256(&s.path).unwrap().0)
                .collect();
            assert_eq!(recorded, files);
        } else {
            assert_eq!(rec.sha256, file_sha256(&dir.join(&rec.path)).unwrap().0);
        }
    }
}

/// Names a manifest would give new people that no person may carry: a
/// bidirectional override, a control character, one character too many.
fn invalid_names() -> [String; 3] {
    [
        "Ana \u{202E}Example".to_owned(),
        "Ana\u{7}Example".to_owned(),
        "x".repeat(broscribe_core::names::NAME_MAX_CHARS + 1),
    ]
}

/// CO15: a `people[]` name no person may carry refuses the whole manifest,
/// parsed or given directly, before anything is written.
#[test]
fn an_invalid_people_name_refuses_the_whole_manifest() {
    let fx = Fixture::new();
    let audio = fx.wav("good.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    for bad in invalid_names() {
        let text = serde_json::json!({
            "format": crate::manifest::FORMAT,
            "version": 2,
            "people": [{"name": "Bea Example"}, {"name": bad}],
            "meetings": [{"audio_path": audio, "source_id": "good"}],
        })
        .to_string();
        let err = crate::manifest::parse(&text).unwrap_err();
        assert_eq!(err.code(), "invalid_manifest", "{err}");

        let man = manifest(
            vec![
                ManifestPerson {
                    name: Some("Bea Example".into()),
                    email: None,
                },
                ManifestPerson {
                    name: Some(bad.clone()),
                    email: None,
                },
            ],
            vec![entry(0, &audio, 1, Vec::new())],
        );
        let err =
            import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
        assert_eq!(err.code(), "invalid_manifest", "{err}");
        assert!(fx.lib.list_people().unwrap().is_empty());
        assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
        assert_eq!(queue_jobs(&fx.lib), 0);
        assert_eq!(batch_files(&fx.lib), 0);
    }
}

/// CO15: a speaker hint or source `person_hint` that would name a new
/// person in a way no person may carry fails its own meeting only, parsed
/// or given directly. The other meetings import, and an e-mail-only
/// `people[]` entry is still named by its e-mail.
#[test]
fn an_invalid_hint_name_fails_only_its_meeting() {
    let fx = Fixture::new();
    let bad_audio = fx.wav("bad.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let good_audio = fx.wav("good.wav", &[(Some(2), 4.0), (Some(1), 4.0)]);
    for bad in invalid_names() {
        let text = serde_json::json!({
            "format": crate::manifest::FORMAT,
            "version": 2,
            "meetings": [
                {"audio_path": bad_audio, "speaker_hints": [{"name": bad, "ranges": [[0, 4]]}]},
                {"sources": [{"path": bad_audio, "role": "participant", "offset_s": 0.0,
                              "person_hint": {"name": bad}}]},
                {"audio_path": good_audio,
                 "speaker_hints": [{"name": "Ana Example", "ranges": [[0, 4]]}]},
            ],
        })
        .to_string();
        let m = crate::manifest::parse(&text).unwrap();
        let issues: Vec<_> = m.issues.iter().map(|i| (i.meeting, i.code)).collect();
        assert_eq!(
            issues,
            [(Some(0), "invalid_manifest"), (Some(1), "invalid_manifest")]
        );
        let kept: Vec<_> = m.meetings.iter().map(|e| e.index).collect();
        assert_eq!(kept, [2]);
    }

    let bad = invalid_names()[0].clone();
    let man = manifest(
        vec![ManifestPerson {
            name: None,
            email: Some("cara@example.com".into()),
        }],
        vec![
            entry(
                0,
                &bad_audio,
                1,
                vec![hint(Some(bad.as_str()), false, &[(0.0, 4.0)])],
            ),
            entry(
                1,
                &good_audio,
                2,
                vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])],
            ),
        ],
    );
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    let failed: Vec<_> = s.failed.iter().map(|f| (f.index, f.code)).collect();
    assert_eq!(failed, [(0, "invalid_manifest")]);
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
    assert_eq!(
        meeting_by_source(&fx.lib, "other-tool-1").processing.status,
        ProcessingStatus::Done
    );
    let names: Vec<String> = fx
        .lib
        .list_people()
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert!(names.iter().any(|n| n == "cara@example.com"), "{names:?}");
    assert!(!names.contains(&bad), "{names:?}");
    assert!(
        names
            .iter()
            .all(|n| broscribe_core::names::validate_name(n).is_ok_and(|v| v == n)),
        "{names:?}"
    );
}

#[test]
fn source_id_and_recording_must_agree_with_the_library() {
    let fx = Fixture::new();
    let a = fx.wav("a.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    let b = fx.wav("b.wav", &[(Some(2), 4.0), (Some(1), 4.0)]);
    let s = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(Vec::new(), vec![entry(0, &a, 1, Vec::new())]),
        &BatchOptions::default(),
    )
    .unwrap();
    assert_eq!(s.analyzed, 1);

    // A copy from before the source_id, sorted first, must not answer for it.
    let dir = fx
        .lib
        .meeting_dir(&meeting_by_source(&fx.lib, "other-tool-0").id)
        .unwrap();
    let copy = dir.with_file_name("0-backup");
    std::fs::create_dir(&copy).unwrap();
    let mut old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("meeting.json")).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("source_id");
    std::fs::write(copy.join("meeting.json"), old.to_string()).unwrap();

    // The same source_id with other audio, and the same audio under another
    // source_id: both conflicts, nothing imported.
    let mut other = manifest(
        Vec::new(),
        vec![entry(0, &b, 1, Vec::new()), entry(7, &a, 1, Vec::new())],
    );
    other.id = "other".into();
    let s = import_manifest(&fx.env(), &mut models(), &other, &BatchOptions::default()).unwrap();
    assert_eq!(s.failed.len(), 2, "{:?}", s.failed);
    assert!(s.failed.iter().all(|f| f.code == "already_exists"));
    assert_eq!(fx.lib.list_meeting_dirs().unwrap(), [copy, dir]);
    assert_eq!(
        meeting_by_source(&fx.lib, "other-tool-0")
            .recording
            .unwrap()
            .original_path
            .unwrap(),
        a
    );
    assert_eq!(queue_jobs(&fx.lib), 0);
}

#[test]
fn self_hint_promotes_a_matching_seeded_person_without_setup() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let mut man = two_meetings(&fx);
    man.people.push(ManifestPerson {
        name: Some("Bruno Sample".into()),
        email: None,
    });
    man.meetings[1].hints[0].name = Some("Bruno Sample".into());
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(s.people_seeded, 2);
    // Only Bea is new; the seeded Bruno became Me.
    assert_eq!(s.people_created, 1);
    let me = fx.lib.self_person().unwrap().unwrap();
    assert_eq!(me.name, "Bruno Sample");
    assert_eq!(fx.lib.list_people().unwrap().len(), 3);
    assert!(s.people.iter().any(|p| p.is_self && p.person_id == me.id));
}

#[test]
fn resume_never_enrolls_a_batch_paused_between_entries() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let mut man = two_meetings(&fx);
    man.meetings[0].hints = vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])];
    FAIL_AT.set(Some(FailPoint::AfterEntry));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let q = Queue::open(fx.lib.root()).unwrap();
    let batch = load_batch(&q, &man.id).unwrap().unwrap();
    assert!(batch.sealed);
    assert_eq!(batch.jobs.len(), 2);
    assert_eq!(batch.entries.len(), 2);
    assert!(!batch.phase1_complete);
    let resumed = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(resumed.resolved, 0);
    assert!(resumed.people.is_empty());
    assert_eq!(batch_files(&fx.lib), 1);
    // Legacy/partially written membership is never resumable either, even
    // if a phase-complete flag is present.
    fx.lib
        .write(|_| {
            let mut unsealed = batch.clone();
            unsealed.sealed = false;
            unsealed.phase1_complete = true;
            fsutil::write_json_atomic(&batch_path(&q, &man.id), &unsealed)
        })
        .unwrap();
    let resumed = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(resumed.resolved, 0);
    assert!(resumed.people.is_empty());
    let finished =
        import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    let ana = finished
        .people
        .iter()
        .find(|p| p.name == "Ana Example")
        .unwrap();
    assert_eq!(ana.meetings, 2);
    assert!(ana.enrolled);
    assert_eq!(finished.resolved, 2);
    assert_eq!(batch_files(&fx.lib), 0);
}

#[test]
fn forget_between_entries_fences_the_whole_interrupted_batch() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let mut man = two_meetings(&fx);
    man.meetings[0].hints = vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])];
    FAIL_AT.set(Some(FailPoint::AfterEntry));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let q = Queue::open(fx.lib.root()).unwrap();
    let started_at = load_batch(&q, &man.id).unwrap().unwrap().created_at;
    ops::with_index(&fx.lib, |tx, index| {
        ops::forget_person(tx, index, "Ana Example")
    })
    .unwrap();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    assert_eq!(
        load_batch(&q, &man.id).unwrap().unwrap().created_at,
        started_at
    );
    for job in q.list(MANIFEST_KIND).unwrap() {
        let hints = HintsFile::read(&q.job_dir(&job.id).join(HINTS_JSON)).unwrap();
        assert_eq!(hints.analysis_started_at, Some(started_at));
        assert!(
            hints
                .people
                .iter()
                .all(|p| p.name.as_deref() != Some("Ana Example"))
        );
    }
    let s = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(s.resolved, 2);
    assert!(fx.lib.find_person_by_name("Ana Example").unwrap().is_none());
}

#[test]
fn import_repairs_interruption_before_indexing_and_legacy_done_candidates() {
    for legacy_done in [false, true] {
        let mut fx = Fixture::new();
        calibrated(&mut fx, None);
        let file = fx.wav("candidate.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
        FAIL_AT.set(Some(FailPoint::FinishBeforeIndex));
        import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap_err();
        let saved = fx
            .lib
            .load_meeting_at(&fx.lib.list_meeting_dirs().unwrap()[0])
            .unwrap();
        assert_eq!(saved.processing.status, ProcessingStatus::Analyzed);
        let ana = Person::new(fx.lib.new_person_id(), "Ana Example");
        let mut enrolled = ops::weak_sample(&saved, sid(1), &ana.id).unwrap().unwrap();
        enrolled.strength = Strength::Confirmed;
        enrolled.source.meeting_id = None;
        enrolled.id = "synthetic-enrollment".into();
        fx.lib
            .write(|tx| {
                tx.save_person(&ana)?;
                tx.upsert_voiceprints(&ana.id, vec![enrolled])
            })
            .unwrap();
        if legacy_done {
            // Reproduce the old save-before-index ordering with a pending job.
            fx.lib
                .write(|tx| {
                    tx.update_meeting(&saved.id, |m| {
                        m.processing.status = ProcessingStatus::Done;
                        let s = m.speaker_mut(sid(1)).unwrap();
                        s.assignment = Assignment::Auto;
                        s.person_id = Some(ana.id.clone());
                        Ok(())
                    })
                    .map(|_| ())
                })
                .unwrap();
        }
        let repaired =
            import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
        assert!(!repaired.already_exists);
        assert_eq!(repaired.meeting_id, saved.id);
        assert_eq!(
            fx.lib.load_meeting(&saved.id).unwrap().processing.status,
            ProcessingStatus::Done
        );
        let done = fx.lib.load_meeting(&saved.id).unwrap();
        let weak_id = ops::weak_sample(&done, sid(1), &ana.id)
            .unwrap()
            .unwrap()
            .id;
        assert!(
            fx.lib
                .load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|v| v.id == weak_id && v.strength == Strength::Weak)
        );
        let index = Index::open(fx.lib.root()).unwrap();
        let hits = index
            .search_meetings(&broscribe_core::index::SearchQuery::default())
            .unwrap();
        assert!(hits.iter().any(|hit| hit.meeting_id == saved.id));
        assert!(
            import_file(&fx.env(), &mut models(), &file, &ImportOptions::default())
                .unwrap()
                .already_exists
        );
    }
}

#[test]
fn changed_entry_regenerates_checkpoint_and_merges_metadata() {
    let fx = Fixture::new();
    let mut man = two_meetings(&fx);
    man.meetings[0].title = None;
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    man.id = "changed-entry".into();
    man.meetings[0].title = Some("Revised metadata".into());
    man.meetings[0].hints = vec![hint(Some("New Example"), false, &[(0.0, 4.0)])];
    let result = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(result.failed.is_empty());
    assert_eq!(result.existing, 1);
    assert!(result.people.iter().any(|p| p.name == "New Example"));
    let meeting = meeting_by_source(&fx.lib, "other-tool-0");
    assert_eq!(meeting.title.as_deref(), Some("Revised metadata"));
    assert_eq!(meeting.title_source, Some(schema::TitleSource::User));
}

#[test]
fn missing_batch_job_does_not_block_finishing_remaining_meetings() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let job = queue.list(MANIFEST_KIND).unwrap().remove(0);
    std::fs::remove_dir_all(queue.job_dir(&job.id)).unwrap();
    let result = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(result.resolved, 1);
    assert_eq!(result.busy, 0);
    assert_eq!(batch_files(&fx.lib), 0);
    assert_eq!(queue_jobs(&fx.lib), 0);
}

#[test]
fn partial_cleanup_prunes_deleted_job_ids_from_batch_membership() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let mut meeting = meeting_by_source(&fx.lib, "other-tool-1");
    meeting.speakers[0].centroid.as_mut().unwrap().model = "foreign".into();
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let result = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(result.resolved, 1);
    let queue = Queue::open(fx.lib.root()).unwrap();
    assert!(result.rerun_requested, "{result:?}");
    assert_eq!(result.busy, 0);
    assert!(result.notes.iter().any(|note| note.contains("re-embed")));
    let batch = load_batch(&queue, &man.id).unwrap().unwrap();
    assert_eq!(batch.jobs.len(), 1);
    assert_eq!(result.retry_reason, Some(BatchRetryReason::ReembedMeetings));
    crate::testutil::assert_job_artifacts_listed(&queue.job_dir(batch.jobs.first().unwrap()));
    assert!(batch.jobs.iter().all(|id| queue.get(id).is_ok()));
}

#[test]
fn failed_manifest_analysis_folders_are_removed_on_batch_completion() {
    let fx = Fixture::new();
    let good = fx.wav("good.wav", &[(Some(0), 3.0)]);
    let bad = fx.input.join("bad.wav");
    std::fs::write(&bad, b"not audio").unwrap();
    let man = manifest(
        Vec::new(),
        vec![
            entry(0, &bad, 1, Vec::new()),
            entry(1, &good, 1, Vec::new()),
        ],
    );
    let result = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.resolved, 1);
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert_eq!(batch_files(&fx.lib), 0);
}

#[test]
fn phase_three_failure_is_reported_and_other_meetings_finish() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let mut broken = meeting_by_source(&fx.lib, "other-tool-0");
    broken.speakers[0].centroid.as_mut().unwrap().vector_b64 = "invalid".into();
    fx.lib.write(|tx| tx.save_meeting(&broken)).unwrap();
    let result = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.failed[0].source_id.as_deref(), Some("other-tool-0"));
    assert_eq!(result.resolved, 1);
    assert_eq!(
        meeting_by_source(&fx.lib, "other-tool-1").processing.status,
        ProcessingStatus::Done
    );
    assert_eq!(queue_jobs(&fx.lib), 0);
}

#[test]
fn r43_resuming_manifest_keeps_staged_audio_referenced_by_another_meeting() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let batch = load_batch(&queue, &man.id).unwrap().unwrap();
    let job = batch.entries[&0].as_ref().unwrap();
    let track = queue.job_dir(job).join("audio.wav");
    std::fs::write(&track, b"synthetic staged track").unwrap();
    let mut peer = meeting_by_source(&fx.lib, "other-tool-1");
    peer.recording.as_mut().unwrap().path = track.clone();
    fx.lib.write(|tx| tx.save_meeting(&peer)).unwrap();

    let result = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(result.jobs_removed, 1, "{result:?}");
    assert!(result.failed.is_empty(), "{result:?}");
    assert!(result.notes.iter().any(|note| note.contains(job.as_str())));
    assert!(track.is_file());
}

#[test]
fn resuming_batch_never_enrolls_another_manifest_entries_hints() {
    let fx = Fixture::new();
    let first = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &first, &BatchOptions::default()).unwrap_err();
    let mut second = first.clone();
    second.id = "replacement-hints".into();
    second.meetings[0].hints = vec![hint(Some("Other Example"), false, &[(0.0, 4.0)])];
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &second, &BatchOptions::default()).unwrap_err();
    // Leave the newer batch paused, so resume only considers the older one's
    // phase-complete membership with the mismatched checkpoint.
    let queue = Queue::open(fx.lib.root()).unwrap();
    let mut batch = load_batch(&queue, &second.id).unwrap().unwrap();
    batch.phase1_complete = false;
    fsutil::write_json_atomic(&batch_path(&queue, &second.id), &batch).unwrap();
    let result = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(result.resolved, 0);
    assert!(
        fx.lib
            .find_person_by_name("Other Example")
            .unwrap()
            .is_none()
    );
    assert!(result.rerun_requested);
    assert!(
        result
            .notes
            .iter()
            .any(|note| note.contains("hints changed"))
    );
    // A replaced checkpoint is no other process's analysis.
    assert_eq!(result.busy, 0);
    assert!(
        !result
            .notes
            .iter()
            .any(|note| note.contains("still being analyzed"))
    );
}

#[test]
fn reordering_a_manifest_keeps_entry_fingerprints() {
    let fx = Fixture::new();
    let m = two_meetings(&fx);
    let mut moved = m.meetings[0].clone();
    moved.index = 7;
    assert_eq!(entry_fingerprint(&m.meetings[0]), entry_fingerprint(&moved));
    moved.title = Some("Another title".into());
    assert_ne!(entry_fingerprint(&m.meetings[0]), entry_fingerprint(&moved));
}

#[test]
fn hints_replaced_after_the_readiness_check_are_not_enrolled() {
    let fx = Fixture::new();
    let first = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &first, &BatchOptions::default()).unwrap_err();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let jobs = load_batch(&queue, &first.id).unwrap().unwrap().jobs;
    let paths: Vec<_> = jobs
        .iter()
        .map(|id| queue.job_dir(id).join(HINTS_JSON))
        .collect();
    let read_all = || -> Vec<Vec<u8>> { paths.iter().map(|p| std::fs::read(p).unwrap()).collect() };
    let mine = read_all();
    let mut second = first.clone();
    second.id = "replacement-hints".into();
    second.meetings[0].hints = vec![hint(Some("Other Example"), false, &[(0.0, 4.0)])];
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &second, &BatchOptions::default()).unwrap_err();
    let theirs = read_all();
    assert_ne!(mine, theirs);
    let mut batch = load_batch(&queue, &second.id).unwrap().unwrap();
    batch.phase1_complete = false;
    fsutil::write_json_atomic(&batch_path(&queue, &second.id), &batch).unwrap();
    // The first batch's checkpoints pass its readiness check; the second
    // batch then replaces them before the first one enrolls.
    for (id, bytes) in jobs.iter().zip(&mine) {
        queue.write_metadata(id, HINTS_JSON, bytes).unwrap();
    }
    let replace_jobs = jobs.clone();
    let replace_queue = Queue::open(fx.lib.root()).unwrap();
    BEFORE_PHASE2.set(Some(Box::new(move || {
        for (id, bytes) in replace_jobs.iter().zip(&theirs) {
            replace_queue.write_metadata(id, HINTS_JSON, bytes).unwrap();
        }
    })));
    let result = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(BEFORE_PHASE2.take().is_none(), "the hook ran");
    assert_eq!(result.resolved, 0);
    assert_eq!(result.voiceprints_added, 0);
    assert!(
        fx.lib
            .find_person_by_name("Other Example")
            .unwrap()
            .is_none()
    );
    assert!(result.rerun_requested);
    assert!(
        result
            .notes
            .iter()
            .any(|note| note.contains("hints changed"))
    );
}

#[test]
fn a_rerun_uses_only_the_current_audio_even_after_interrupted_analysis() {
    for missing in [false, true] {
        let fx = Fixture::new();
        let file = fx.wav("source.wav", &[(Some(1), 4.0)]);
        let mut item = entry(
            0,
            &file,
            1,
            vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])],
        );
        item.source_id = None;
        let man = manifest(Vec::new(), vec![item]);
        let opts = BatchOptions {
            handling: Some(Handling::Copy),
            ..Default::default()
        };
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man, &opts).unwrap_err();
        if missing {
            // Another batch still owns the original checkpoint.
            let mut peer = man.clone();
            peer.id = "peer".into();
            FAIL_AT.set(Some(FailPoint::AfterPhase1));
            import_manifest(&fx.env(), &mut models(), &peer, &opts).unwrap_err();
            std::fs::remove_file(file).unwrap();
        } else {
            fx.wav("source.wav", &[(Some(2), 4.0)]);
        }

        let summary = import_manifest(&fx.env(), &mut models(), &man, &opts).unwrap();
        if missing {
            assert_eq!(summary.failed.len(), 1);
            assert_eq!(summary.resolved, 0);
            assert!(summary.people.is_empty());
            assert!(fx.lib.find_person_by_name("Ana Example").unwrap().is_none());
            assert_eq!(queue_jobs(&fx.lib), 1);
            let resumed = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
            assert_eq!(resumed.resolved, 1);
            assert_eq!(resumed.people.len(), 1);
        } else {
            assert!(summary.failed.is_empty(), "{summary:?}");
            assert_eq!(summary.resolved, 1);
            assert_eq!(summary.people[0].meetings, 1);
        }
        assert_eq!(queue_jobs(&fx.lib), 0);
    }
}

#[test]
fn duplicate_recording_without_source_id_is_reported_per_entry() {
    let fx = Fixture::new();
    let a = fx.wav("a.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    let mut first = entry(
        0,
        &a,
        1,
        vec![hint(Some("Ana Example"), false, &[(0.0, 4.0)])],
    );
    let mut second = entry(
        1,
        &a,
        1,
        vec![hint(Some("Bea Example"), false, &[(4.0, 8.0)])],
    );
    first.source_id = None;
    second.source_id = None;
    let s = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(Vec::new(), vec![first, second]),
        &BatchOptions::default(),
    )
    .unwrap();
    assert_eq!(s.analyzed, 1);
    assert_eq!(s.failed.len(), 1, "{:?}", s.failed);
    assert_eq!(s.failed[0].index, 1);
    assert_eq!(s.failed[0].code, "invalid_manifest");
    assert!(s.failed[0].message.contains("merge their hints"));
    assert!(!s.failed[0].message.contains("source_id"));
    assert!(
        s.failed[0].message.contains("entry 0"),
        "{}",
        s.failed[0].message
    );
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
}

#[test]
fn a_running_import_owns_its_batch_until_it_ends() {
    use broscribe_platform::fakes::FakeProcessProbe;
    let fx = Fixture::new();
    let m = two_meetings(&fx);
    let queue = Queue::open(fx.lib.root()).unwrap();
    let pid = fx.probe.current;
    let seen = std::rc::Rc::new(std::cell::Cell::new(None));
    let during = seen.clone();
    let (hook_queue, id) = (queue.clone(), m.id.clone());
    BEFORE_PHASE2.set(Some(Box::new(move || {
        let probe = FakeProcessProbe::new(pid);
        during.set(Some(batch_active(&hook_queue, &id, &probe).unwrap()));
    })));
    import_manifest(&fx.env(), &mut models(), &m, &BatchOptions::default()).unwrap();
    assert_eq!(seen.get(), Some(true), "active while the import runs");
    assert!(!batch_active(&queue, &m.id, &fx.probe).unwrap());

    // A simulated crash also hands the batch back in this process; a real
    // crash leaves the dead owner's PID, which counts as interrupted.
    let mut again = m.clone();
    again.id = "crashed-owner".into();
    FAIL_AT.set(Some(FailPoint::AfterEntry));
    import_manifest(&fx.env(), &mut models(), &again, &BatchOptions::default()).unwrap_err();
    assert!(!batch_active(&queue, &again.id, &fx.probe).unwrap());
    let mut batch = load_batch(&queue, &again.id).unwrap().unwrap();
    batch.owner = Some(4242);
    fsutil::write_json_atomic(&batch_path(&queue, &again.id), &batch).unwrap();
    assert!(!batch_active(&queue, &again.id, &fx.probe).unwrap());
    fx.probe.set_alive(4242, true);
    assert!(batch_active(&queue, &again.id, &fx.probe).unwrap());
}

/// A v2 entry of two participant sources, without `source_id` (the audio
/// alone identifies it), whose default track is written as `track`.
fn sources_entry(fx: &Fixture, track: Option<usize>) -> ManifestMeeting {
    let a = fx.wav("track-a.wav", &[(Some(1), 4.0)]);
    let b = fx.wav("track-b.wav", &[(Some(2), 4.0)]);
    let source = |path: &Path, offset_s: f64| crate::manifest::ManifestSource {
        path: path.to_owned(),
        audio_track_index: track,
        role: TrackRole::Participant,
        person_hint: None,
        offset_s,
    };
    let mut e = entry(0, &a, 1, Vec::new());
    e.source_id = None;
    e.sources = vec![source(&a, 0.0), source(&b, 2.0)];
    e
}

#[test]
fn simultaneous_hints_keep_the_first_agreeing_track_once_per_voiceprint() {
    let fx = Fixture::new();
    let mut e = sources_entry(&fx, None);
    let mut parallel = e.sources[0].clone();
    parallel.path = fx.wav("parallel.wav", &[(Some(1), 4.0)]);
    e.sources.push(parallel);
    for (source, name) in e
        .sources
        .iter_mut()
        .zip(["Ana Example", "Bea Example", "Ana Example"])
    {
        source.person_hint = Some(crate::manifest::SourcePersonHint {
            name: Some(name.into()),
            email: None,
            is_self: false,
        });
    }
    let opts = BatchOptions {
        handling: Some(Handling::Reference),
        ..Default::default()
    };
    let summary = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(Vec::new(), vec![e]),
        &opts,
    )
    .unwrap();
    assert_eq!(summary.voiceprints_added, 4, "{summary:?}");
    let ana = fx.lib.find_person_by_name("Ana Example").unwrap().unwrap();
    let prints = fx.lib.load_voiceprints(&ana.id).unwrap();
    let hints: Vec<_> = prints
        .embeddings
        .iter()
        .filter(|v| v.source.kind == VoiceprintKind::Hint)
        .collect();
    assert_eq!(hints.len(), 2);
    assert!(
        hints
            .iter()
            .all(|v| v.source.speaker_track.as_deref() == Some("t0"))
    );
}

/// Without its track, a hint of several files stays on the old voice model
/// and cannot be checked. The library keeps an encoded copy here, whose
/// digest is not the one the hints were saved with.
#[test]
fn hints_of_several_files_name_their_track_and_can_be_checked() {
    use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};
    let mut fx = Fixture::new();
    fx.chain.0.push(Box::new(FakeEncodedDecoder));
    let copy = BatchOptions {
        handling: Some(Handling::Copy),
        encoder: std::sync::Arc::new(FakeEncoder::default()),
    };
    let mut e = sources_entry(&fx, None);
    for (source, name) in e.sources.iter_mut().zip(["Ana Example", "Bea Example"]) {
        source.person_hint = Some(crate::manifest::SourcePersonHint {
            name: Some(name.into()),
            email: None,
            is_self: false,
        });
    }
    let m = manifest(Vec::new(), vec![e]);
    import_manifest(&fx.env(), &mut models(), &m, &copy).unwrap();
    let mut tracks = BTreeSet::new();
    for person in fx.lib.list_people().unwrap() {
        for print in fx.lib.load_voiceprints(&person.id).unwrap().embeddings {
            tracks.insert((person.name.clone(), print.source.speaker_track));
        }
    }
    let expected = [("Ana Example", "t0"), ("Bea Example", "t1")];
    let expected = expected.map(|(name, track)| (name.into(), Some(track.into())));
    assert_eq!(tracks, expected.into());

    let check = || ops::check_saved_voices(&fx.lib, None, MODEL).unwrap();
    let found = check();
    assert_eq!((found.checked, found.samples), (4, vec![]));
    let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
    let meeting = fx.lib.load_meeting_at(&dir).unwrap();
    let ana = meeting.speakers.iter().find(|s| s.track == "t0").unwrap();
    ops::with_index(&fx.lib, |tx, index| {
        ops::name_speaker(tx, index, &meeting.id, ana.id, "Cai Example", vec![], MODEL)
    })
    .unwrap();
    let doubts: Vec<_> = check()
        .samples
        .into_iter()
        .map(|s| (s.person_name, s.doubt))
        .collect();
    let hers = ("Ana Example".to_owned(), ops::SavedVoiceDoubt::OtherVoice);
    assert_eq!(doubts, [hers.clone(), hers]);
}

/// Hints of a saved meeting learn what naming would: no voice between two
/// stretches of speech, no music on hold. Bea has speech but no line.
#[test]
fn hints_of_a_saved_meeting_use_its_saved_speech() {
    let fx = Fixture::new();
    let voices = [(Some(1), 6.0), (Some(2), 4.0), (Some(3), 4.0)];
    let file = fx.wav("call.wav", &voices);
    let out = import_file(&fx.env(), &mut models(), &file, &ImportOptions::default()).unwrap();
    let mut meeting = fx.lib.load_meeting(&out.meeting_id).unwrap();
    meeting.segments.truncate(1);
    (meeting.segments[0].start, meeting.segments[0].end) = (0.0, 6.0);
    meeting.segments[0].speaker = Some(sid(1));
    meeting.speakers[0].clean_speech = vec![[0.0, 2.0], [4.0, 6.0], [10.0, 14.0]];
    meeting.speakers[1].clean_speech = vec![[5.0, 10.0]];
    meeting.speakers[2].clean_speech.clear();
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let hints = vec![
        hint(Some("Ana Example"), false, &[(0.0, 6.0), (10.0, 14.0)]),
        hint(Some("Bea Example"), false, &[(6.0, 10.0)]),
    ];
    let mut e = entry(0, &file, 1, hints);
    e.source_id = None;
    let m = manifest(Vec::new(), vec![e]);
    let s = import_manifest(&fx.env(), &mut models(), &m, &BatchOptions::default()).unwrap();
    assert_eq!(s.existing, 1, "{:?}", s.failed);
    let ranges = |name: &str| -> Vec<_> {
        let prints = hint_prints(&fx.lib).into_iter();
        let of = prints.filter(|(person, ..)| person == name);
        of.map(|(_, _, start, end, _)| (start, end)).collect()
    };
    assert_eq!(ranges("Ana Example"), [(0, 2000), (4000, 6000)]);
    assert_eq!(ranges("Bea Example"), [(6000, 8000), (8000, 10000)]);
}

#[test]
fn null_and_zero_default_track_are_one_recording_including_legacy_hashes() {
    let fx = Fixture::new();
    let options = BatchOptions {
        handling: Some(Handling::Reference),
        ..Default::default()
    };
    let null = sources_entry(&fx, None);
    let zero = sources_entry(&fx, Some(0));
    assert_eq!(
        entry_hash(&null).unwrap().sha256,
        entry_hash(&zero).unwrap().sha256
    );
    let run = |id: &str, e: &ManifestMeeting| {
        let mut m = manifest(Vec::new(), vec![e.clone()]);
        m.id = id.into();
        let s = import_manifest(&fx.env(), &mut models(), &m, &options).unwrap();
        assert!(s.failed.is_empty(), "{id}: {:?}", s.failed);
        (s.analyzed, s.existing)
    };
    assert_eq!(run("null-track", &null), (1, 0));
    assert_eq!(run("zero-track", &zero), (0, 1));
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);

    // A meeting an earlier version imported recorded the mapping exactly as
    // written: `null` for the default track.
    let identities: Vec<_> = null
        .sources
        .iter()
        .map(|s| {
            (
                file_sha256(&s.path).unwrap().0,
                s.audio_track_index,
                s.role,
                s.offset_s,
            )
        })
        .collect();
    let legacy = schema::sha256_hex(&serde_json::to_vec(&identities).unwrap());
    assert_ne!(legacy, entry_hash(&zero).unwrap().sha256);
    let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
    let mut meeting = fx.lib.load_meeting_at(&dir).unwrap();
    let rec = meeting.recording.as_mut().unwrap();
    rec.sha256 = legacy.clone();
    rec.source_sha256 = Some(legacy);
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    assert_eq!(run("legacy-null-track", &zero), (0, 1));
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
}

#[test]
fn interrupted_hinted_entry_fails_with_bounded_attempts_instead_of_looping() {
    use broscribe_core::queue::MAX_ATTEMPTS;
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    // Entry 0 wrote its checkpoint, not its meeting; the import died.
    FAIL_AT.set(Some(FailPoint::AfterHints));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let q = Queue::open(fx.lib.root()).unwrap();
    let hinted = q
        .list(MANIFEST_KIND)
        .unwrap()
        .into_iter()
        .find(|j| q.job_dir(&j.id).join(HINTS_JSON).is_file())
        .unwrap();
    // Each resume (one worker run) consumes one attempt and reports it.
    for round in 1..=MAX_ATTEMPTS {
        let s = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
        assert_eq!(s.resolved, 0);
        assert!(
            s.failed
                .iter()
                .any(|f| f.source_id.as_deref() == Some("other-tool-0")),
            "{round}: {:?}",
            s.failed
        );
        let job = q.get(&hinted.id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Failed, round));
    }
    // No attempt left: no worker takes it again, and resume leaves it alone.
    assert!(!q.get(&hinted.id).unwrap().is_claimable());
    let s = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!(q.get(&hinted.id).unwrap().attempts, MAX_ATTEMPTS);
    // Running the manifest again restarts the entry and finishes the batch.
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!(s.resolved, 2);
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert_eq!(batch_files(&fx.lib), 0);
}

#[test]
fn a_checkpoint_without_its_meeting_fails_once_and_the_batch_finishes() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let early = meeting_by_source(&fx.lib, "other-tool-0");
    std::fs::remove_dir_all(fx.lib.meeting_dir(&early.id).unwrap()).unwrap();
    let s = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(s.busy, 0);
    assert!(
        !s.notes.iter().any(|n| n.contains("still being analyzed")),
        "{:?}",
        s.notes
    );
    assert_eq!(s.failed.len(), 1, "{:?}", s.failed);
    assert_eq!(s.failed[0].source_id.as_deref(), Some("other-tool-0"));
    assert_eq!(s.resolved, 1);
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert_eq!(batch_files(&fx.lib), 0);
    let again = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(again, BatchSummary::default());
}

#[test]
fn evidence_changed_during_enrollment_is_compared_again_before_commit() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    let queue = Queue::open(fx.lib.root()).unwrap();
    let id = JobId::for_key(MANIFEST_KIND, "other-tool-1");
    let later = queue.job_dir(&id).join(HINTS_JSON);
    // Between the agreement computation and its commit, another process
    // rewrites the later meeting's checkpoint without Bea's evidence.
    BEFORE_ENROLL_COMMIT.set(Some(Box::new(move || {
        let mut hints = HintsFile::read(&later).unwrap();
        assert!(hints.people.iter().any(|p| p.person_key == "bea example"));
        hints.people.retain(|p| p.person_key != "bea example");
        hints.speakers.retain(|s| s.person_key != "bea example");
        queue
            .write_metadata(
                &id,
                HINTS_JSON,
                &fsutil::json_bytes(&later, &hints).unwrap(),
            )
            .unwrap();
    })));
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(BEFORE_ENROLL_COMMIT.take().is_none(), "the hook ran");
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert!(
        !s.notes.iter().any(|n| n.contains("kept changing")),
        "{:?}",
        s.notes
    );
    // The recomputed enrollment committed, without the withdrawn evidence.
    assert!(!s.people.is_empty());
    let bea = fx.lib.find_person_by_name("Bea Example").unwrap().unwrap();
    assert!(s.people.iter().all(|p| p.person_id != bea.id));
    assert!(
        fx.lib
            .load_voiceprints(&bea.id)
            .unwrap()
            .embeddings
            .iter()
            .all(|e| e.source.kind != VoiceprintKind::Hint)
    );
}

#[test]
fn me_forgotten_during_pair_analysis_is_never_published_from_the_stale_pass() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    // Me with a confirmed print of the voice talking on the mic.
    let mut me = Person::new(fx.lib.new_person_id(), "Me Example");
    me.is_self = true;
    let voice = models()
        .embedder
        .embed(&crate::testutil::conversation(&[(Some(0), 4.0)]))
        .unwrap()
        .unwrap();
    let print = hint_voiceprint(
        &me.id,
        MODEL,
        &PooledSample {
            vector: voice,
            meeting: fx.lib.new_meeting_id().unwrap(),
            sha: "synthetic-me".into(),
            start: 0.0,
            end: 4.0,
            track: None,
        },
    );
    fx.lib
        .write(|tx| {
            tx.save_person(&me)?;
            tx.upsert_voiceprints(&me.id, vec![print])
        })
        .unwrap();
    let mic = fx.wav("pair-mic.wav", &[(Some(0), 4.0)]);
    let system = fx.wav("pair-system.wav", &[(Some(1), 4.0)]);
    let source = |path: &Path, role: TrackRole| crate::manifest::ManifestSource {
        path: path.to_owned(),
        audio_track_index: None,
        role,
        person_hint: None,
        offset_s: 0.0,
    };
    let mut e = entry(0, &mic, 1, Vec::new());
    e.sources = vec![
        source(&mic, TrackRole::Mic),
        source(&system, TrackRole::System),
    ];
    let mut m = models();
    let other = Library::open(fx.lib.root()).unwrap();
    m.embedder = Box::new(HookEmbedder {
        inner: m.embedder,
        hook: Mutex::new(Some(Box::new(move || {
            ops::with_index(&other, |tx, index| {
                ops::forget_person(tx, index, "Me Example")
            })
            .unwrap();
        }))),
    });
    let _beats = crate::testutil::FastHeartbeats::start();
    // The second pass stays at the first one's percent.
    m.asr = crate::testutil::paced(&fx.lib, &[None, Some(0.45), Some(0.9), Some(0.9)]);
    let s = import_manifest(
        &fx.env(),
        &mut m,
        &manifest(Vec::new(), vec![e]),
        &BatchOptions {
            handling: Some(Handling::Reference),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!(s.analyzed, 1);
    assert!(fx.lib.self_person().unwrap().is_none());
    let meeting = meeting_by_source(&fx.lib, "other-tool-0");
    // The pair's echo handling is stored as a recording's is.
    let echo = meeting.processing.echo_report.clone().unwrap();
    serde_json::from_value::<broscribe_dsp::EchoReport>(echo).unwrap();
    assert!(
        meeting
            .speakers
            .iter()
            .all(|s| s.person_id.as_ref() != Some(&me.id)),
        "{:?}",
        meeting.speakers
    );
}

#[test]
fn unreadable_meetings_refuse_only_the_entries_they_may_be() {
    let fx = Fixture::new();
    let a = fx.wav("a.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    let b = fx.wav("b.wav", &[(Some(2), 4.0), (Some(1), 4.0)]);
    let c = fx.wav("c.wav", &[(Some(1), 3.0), (Some(3), 4.0)]);
    let d = fx.wav("d.wav", &[(Some(3), 5.0)]);
    // References: no audio in the library to compare.
    let reference = BatchOptions {
        handling: Some(Handling::Reference),
        ..BatchOptions::default()
    };
    let s = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(
            Vec::new(),
            vec![entry(0, &a, 1, Vec::new()), entry(1, &b, 2, Vec::new())],
        ),
        &reference,
    )
    .unwrap();
    assert_eq!(s.analyzed, 2, "{:?}", s.failed);
    let dir_of = |source_id: &str| {
        fx.lib
            .meeting_dir(&meeting_by_source(&fx.lib, source_id).id)
            .unwrap()
    };
    let (a_dir, b_dir) = (dir_of("other-tool-0"), dir_of("other-tool-1"));
    // Only meeting.md still names a's audio; only the damaged meeting.json
    // still names b's source_id.
    let json = broscribe_core::paths::MEETING_JSON;
    std::fs::write(a_dir.join(json), b"{ not json").unwrap();
    std::fs::write(
        b_dir.join(json),
        b"{\n  \"source_id\" : \"other-tool-1\",\n  \"title\": ",
    )
    .unwrap();

    // a again, other audio under b's source_id, and an unrelated entry.
    let mut again = manifest(
        Vec::new(),
        vec![
            entry(0, &a, 1, Vec::new()),
            entry(1, &d, 3, Vec::new()),
            entry(9, &c, 4, Vec::new()),
        ],
    );
    again.id = "again".into();
    let s = import_manifest(&fx.env(), &mut models(), &again, &reference).unwrap();
    assert_eq!(s.analyzed, 1, "{:?}", s.failed);
    let mut failed: Vec<_> = s.failed.iter().collect();
    failed.sort_by_key(|f| f.index);
    assert_eq!(failed.len(), 2, "{:?}", s.failed);
    for (failure, (index, dir)) in failed.into_iter().zip([(0, &a_dir), (1, &b_dir)]) {
        assert_eq!((failure.index, failure.code), (index, "invalid_input"));
        assert!(
            failure.message.contains(&dir.display().to_string()),
            "{}",
            failure.message
        );
    }
    let published: Vec<_> = fx
        .lib
        .list_meeting_dirs()
        .unwrap()
        .iter()
        .filter_map(|dir| fx.lib.load_meeting_at(dir).ok())
        .collect();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].source_id.as_deref(), Some("other-tool-9"));
    assert_eq!(
        published[0]
            .recording
            .as_ref()
            .unwrap()
            .original_path
            .as_ref(),
        Some(&c)
    );
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 3);
    assert_eq!(queue_jobs(&fx.lib), 1);
    assert!(s.notes.iter().any(|note| note.contains("Restore access")));
}

/// Replaces the whole `meeting.json` of `dir` with bytes that name nothing.
fn destroy_json(dir: &Path) {
    std::fs::write(
        dir.join(broscribe_core::paths::MEETING_JSON),
        b"{ unreadable",
    )
    .unwrap();
}

fn index_rows(lib: &Library) -> Vec<MeetingId> {
    let mut ids = Index::open_readonly(lib.root())
        .unwrap()
        .meeting_ids()
        .unwrap();
    ids.sort();
    ids
}

/// Each failure of `s`, as `(index, code)`, after checking that its message
/// names `dir`.
fn refusals(s: &BatchSummary, dir: &Path) -> Vec<(usize, &'static str)> {
    let mut out: Vec<_> = s
        .failed
        .iter()
        .map(|f| {
            assert!(
                f.message.contains(&dir.display().to_string()),
                "{}",
                f.message
            );
            (f.index, f.code)
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_copied_multi_source_meeting_is_refused_after_its_json_is_destroyed() {
    use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};
    let mut fx = Fixture::new();
    fx.chain.0.push(Box::new(FakeEncodedDecoder));
    let copy = BatchOptions {
        handling: Some(Handling::Copy),
        encoder: std::sync::Arc::new(FakeEncoder::default()),
    };
    // Two sources and their mapping, no source_id: only the original
    // content/mapping fingerprint identifies the meeting.
    let sources = sources_entry(&fx, None);
    let mut first = manifest(Vec::new(), vec![sources.clone()]);
    first.id = "first".into();
    let s = import_manifest(&fx.env(), &mut models(), &first, &copy).unwrap();
    assert_eq!(s.analyzed, 1, "{:?}", s.failed);
    let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
    let original = fx.lib.load_meeting_at(&dir).unwrap();
    let rec = original.recording.as_ref().unwrap();
    let fingerprint = entry_hash(&sources).unwrap().sha256;
    // The library keeps the encoded copy: its hash is not the fingerprint.
    assert_eq!(rec.source_sha256.as_deref(), Some(fingerprint.as_str()));
    assert_ne!(rec.sha256, fingerprint);
    destroy_json(&dir);
    let md = std::fs::read(dir.join(broscribe_core::paths::MEETING_MD)).unwrap();
    let rows = index_rows(&fx.lib);
    assert_eq!(rows, vec![original.id.clone()]);

    let siblings = [
        fx.wav("sibling-0.wav", &[(Some(1), 3.0), (Some(3), 4.0)]),
        fx.wav("sibling-1.wav", &[(Some(3), 5.0), (Some(2), 3.0)]),
    ];
    for (round, sibling) in siblings.iter().enumerate() {
        if round == 1 {
            // Also once the library lost its own copy of the audio.
            let mut removed = 0;
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("audio."))
                {
                    std::fs::remove_file(path).unwrap();
                    removed += 1;
                }
            }
            assert_eq!(removed, 1);
        }
        // The same sources and mapping again, beside unrelated content
        // with its own source_id.
        let mut again = manifest(
            Vec::new(),
            vec![sources.clone(), entry(9 + round, sibling, 4, Vec::new())],
        );
        again.id = format!("again-{round}");
        let before = fx.lib.list_meeting_dirs().unwrap().len();
        let s = import_manifest(&fx.env(), &mut models(), &again, &copy).unwrap();
        assert_eq!(
            refusals(&s, &dir),
            vec![(0, "invalid_input")],
            "round {round}"
        );
        assert_eq!(s.analyzed, 1, "round {round}: {:?}", s.failed);
        let dirs = fx.lib.list_meeting_dirs().unwrap();
        assert_eq!(dirs.len(), before + 1, "round {round}");
        let published: Vec<_> = dirs
            .iter()
            .filter_map(|d| fx.lib.load_meeting_at(d).ok())
            .collect();
        assert_eq!(published.len(), round + 1, "round {round}");
        assert!(
            published.iter().all(|m| {
                m.recording.as_ref().unwrap().source_sha256.as_deref() != Some(fingerprint.as_str())
            }),
            "round {round}: the sources were imported a second time"
        );
        // The index has a row only for the original and the published
        // meetings, each once: the refused entry added none.
        let mut known: Vec<_> = published.iter().map(|m| m.id.clone()).collect();
        known.push(original.id.clone());
        let rows = index_rows(&fx.lib);
        assert!(
            rows.windows(2).all(|w| w[0] != w[1]) && rows.iter().all(|id| known.contains(id)),
            "round {round}: {rows:?} beside {known:?}"
        );
        assert!(
            published.iter().all(|m| rows.contains(&m.id)),
            "round {round}"
        );
    }
    // The damaged meeting itself is left exactly as it was.
    assert_eq!(
        std::fs::read(dir.join(broscribe_core::paths::MEETING_JSON)).unwrap(),
        b"{ unreadable"
    );
    assert_eq!(
        std::fs::read(dir.join(broscribe_core::paths::MEETING_MD)).unwrap(),
        md
    );
}

#[test]
fn a_source_id_is_refused_for_other_audio_after_its_json_is_destroyed() {
    let fx = Fixture::new();
    let reference = BatchOptions {
        handling: Some(Handling::Reference),
        ..BatchOptions::default()
    };
    let a = fx.wav("a.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    let b = fx.wav("b.wav", &[(Some(2), 4.0), (Some(1), 4.0)]);
    let c = fx.wav("c.wav", &[(Some(1), 3.0), (Some(3), 4.0)]);
    // Reference a, source_id X ("other-tool-0").
    let s = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(Vec::new(), vec![entry(0, &a, 1, Vec::new())]),
        &reference,
    )
    .unwrap();
    assert_eq!(s.analyzed, 1, "{:?}", s.failed);
    let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
    destroy_json(&dir);
    let md = std::fs::read(dir.join(broscribe_core::paths::MEETING_MD)).unwrap();
    // Other audio b under X, and unrelated c with its own source_id.
    let mut again = manifest(
        Vec::new(),
        vec![entry(0, &b, 2, Vec::new()), entry(9, &c, 4, Vec::new())],
    );
    again.id = "again".into();
    let s = import_manifest(&fx.env(), &mut models(), &again, &reference).unwrap();
    assert_eq!(refusals(&s, &dir), vec![(0, "invalid_input")]);
    assert_eq!(s.analyzed, 1, "{:?}", s.failed);
    let published: Vec<_> = fx
        .lib
        .list_meeting_dirs()
        .unwrap()
        .iter()
        .filter_map(|d| fx.lib.load_meeting_at(d).ok())
        .collect();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].source_id.as_deref(), Some("other-tool-9"));
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 2);
    assert_eq!(index_rows(&fx.lib).len(), 2);
    assert_eq!(
        std::fs::read(dir.join(broscribe_core::paths::MEETING_JSON)).unwrap(),
        b"{ unreadable"
    );
    assert_eq!(
        std::fs::read(dir.join(broscribe_core::paths::MEETING_MD)).unwrap(),
        md
    );
    assert_eq!(queue_jobs(&fx.lib), 1);
    assert!(s.notes.iter().any(|note| {
        note.contains("Restore access") && note.contains("recover them from a backup")
    }));
}

#[test]
fn a_source_id_a_manifest_adopted_is_refused_for_other_audio_after_its_json_is_destroyed() {
    use broscribe_core::render::{MeetingMdIdentity, read_meeting_md_identity};
    let fx = Fixture::new();
    let a = fx.wav("a.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    let b = fx.wav("b.wav", &[(Some(2), 4.0), (Some(1), 4.0)]);
    let c = fx.wav("c.wav", &[(Some(1), 3.0), (Some(3), 4.0)]);
    let reference = BatchOptions {
        handling: Some(Handling::Reference),
        ..BatchOptions::default()
    };
    // A file import without source_id, then a manifest names its audio X.
    let out = import_file(
        &fx.env(),
        &mut models(),
        &a,
        &ImportOptions {
            handling: Some(Handling::Reference),
            ..ImportOptions::default()
        },
    )
    .unwrap();
    let s = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(Vec::new(), vec![entry(0, &a, 1, Vec::new())]),
        &reference,
    )
    .unwrap();
    assert_eq!((s.analyzed, s.existing), (0, 1), "{:?}", s.failed);
    let adopted = fx.lib.load_meeting(&out.meeting_id).unwrap();
    assert_eq!(adopted.source_id.as_deref(), Some("other-tool-0"));
    // So does the manifest's date, which replaces the file's own.
    assert_eq!(
        adopted.known_start(),
        entry(0, &a, 1, Vec::new()).started_at
    );
    let dir = fx.lib.meeting_dir(&adopted.id).unwrap();
    // The adoption reached the derived meeting.md, complete.
    assert_eq!(
        read_meeting_md_identity(&dir.join(broscribe_core::paths::MEETING_MD)).unwrap(),
        Some(MeetingMdIdentity::of(&adopted))
    );
    destroy_json(&dir);
    let mut again = manifest(
        Vec::new(),
        vec![entry(0, &b, 2, Vec::new()), entry(9, &c, 4, Vec::new())],
    );
    again.id = "again".into();
    let s = import_manifest(&fx.env(), &mut models(), &again, &reference).unwrap();
    assert_eq!(refusals(&s, &dir), vec![(0, "invalid_input")]);
    assert_eq!(s.analyzed, 1, "{:?}", s.failed);
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 2);
}

#[test]
fn an_unreadable_meeting_without_provenance_refuses_entries_until_repaired() {
    let fx = Fixture::new();
    let reference = BatchOptions {
        handling: Some(Handling::Reference),
        ..BatchOptions::default()
    };
    let a = fx.wav("a.wav", &[(Some(1), 4.0), (Some(2), 4.0)]);
    let c = fx.wav("c.wav", &[(Some(1), 3.0), (Some(3), 4.0)]);
    let s = import_manifest(
        &fx.env(),
        &mut models(),
        &manifest(Vec::new(), vec![entry(0, &a, 1, Vec::new())]),
        &reference,
    )
    .unwrap();
    assert_eq!(s.analyzed, 1, "{:?}", s.failed);
    let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
    // An earlier version wrote this meeting.md: it records the recording's
    // hash but not the source fingerprint or source_id, so even content
    // and a source_id it never had cannot be ruled out.
    destroy_json(&dir);
    crate::finish::unreadable_lookup_tests::strip_provenance(&dir);
    let mut unrelated = manifest(Vec::new(), vec![entry(9, &c, 4, Vec::new())]);
    unrelated.id = "unrelated".into();
    let s = import_manifest(&fx.env(), &mut models(), &unrelated, &reference).unwrap();
    assert_eq!(refusals(&s, &dir), vec![(9, "invalid_input")]);
    assert!(
        s.failed[0].message.contains("rule out"),
        "{}",
        s.failed[0].message
    );
    assert_eq!(s.analyzed, 0);
    assert_eq!(fx.lib.list_meeting_dirs().unwrap().len(), 1);
    // Removing the damaged meeting.json, as the refusal says, unblocks it.
    std::fs::remove_file(dir.join(broscribe_core::paths::MEETING_JSON)).unwrap();
    unrelated.id = "unrelated-again".into();
    let s = import_manifest(&fx.env(), &mut models(), &unrelated, &reference).unwrap();
    assert!(s.failed.is_empty(), "{:?}", s.failed);
    assert_eq!(s.analyzed, 1);
}

/// Cleanup class (batch): a finished job's lease that went stale by time
/// only — its holder suspended or stalled, still alive — does not prove the
/// folder free. The batch's cleanup leaves it until the holder is gone (the
/// rule `queue prune` already used); before, time alone let it go.
#[test]
fn batch_cleanup_never_removes_a_folder_a_stalled_live_holder_may_still_write() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    let lib = fx.lib.clone();
    let stalled = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = stalled.clone();
    BEFORE_CLEANUP.set(Some(Box::new(move || {
        let queue = Queue::open(lib.root()).unwrap();
        let job = queue.list(MANIFEST_KIND).unwrap().remove(0);
        let path = queue.job_dir(&job.id).join(broscribe_core::queue::JOB_JSON);
        let mut record: serde_json::Value = broscribe_core::fsutil::read_json(&path).unwrap();
        let stale = chrono::TimeDelta::from_std(queue.stale_after()).unwrap()
            + chrono::TimeDelta::seconds(5);
        record["lease"] = serde_json::json!({
            "pid": 4242,
            "token": "stalled-holder",
            "renewed_at": schema::now() - stale,
        });
        broscribe_core::fsutil::write_json_atomic(&path, &record).unwrap();
        *seen.borrow_mut() = Some(queue.job_dir(&job.id));
    })));
    fx.probe.set_alive(4242, true);
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(BEFORE_CLEANUP.take().is_none(), "the hook ran");
    assert_eq!(s.resolved, 2, "{:?}", s.failed);
    let kept = stalled.borrow().clone().unwrap();
    assert!(kept.is_dir(), "a live holder may still write into it");
    assert_eq!(s.jobs_removed, 1, "only the other job's folder went");
}

#[test]
fn r59_manifest_batch_cleanup_leaves_unlisted_audio_and_reports_it() {
    let fx = Fixture::new();
    let man = two_meetings(&fx);
    let lib = fx.lib.clone();
    let restored = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = restored.clone();
    BEFORE_CLEANUP.set(Some(Box::new(move || {
        let queue = Queue::open(lib.root()).unwrap();
        let job = queue.list(MANIFEST_KIND).unwrap().remove(0);
        let file = queue.job_dir(&job.id).join("restored-audio.wav");
        std::fs::write(&file, b"restored batch audio").unwrap();
        *seen.borrow_mut() = Some(file);
    })));
    let s = import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap();
    assert!(BEFORE_CLEANUP.take().is_none(), "the hook ran");
    assert_eq!(s.resolved, 2, "{:?}", s.failed);
    let file = restored.borrow().clone().unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"restored batch audio");
    assert_eq!(s.jobs_removed, 1, "only the clean job folder went");
    assert!(
        s.notes.iter().any(|n| n.contains("stays in place")),
        "expected kept note: {:?}",
        s.notes
    );
}

#[test]
fn r39_manifest_copies_a_track_from_managed_library_storage() {
    use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};

    for (same_library, index_aside) in [(false, false), (true, false), (false, true)] {
        let mut fx = Fixture::new();
        fx.chain.0.push(Box::new(FakeEncodedDecoder));
        let other = Library::open(fx.input.join("closed-library")).unwrap();
        let source_library = if same_library { &fx.lib } else { &other };
        if index_aside {
            std::fs::rename(other.root().join(".index"), fx.input.join("parked-index")).unwrap();
        }
        let managed = source_library.root().join(".queue/track.wav");
        let mut entry = sources_entry(&fx, None);
        std::fs::rename(&entry.sources[1].path, &managed).unwrap();
        entry.sources[1].path = managed.clone();
        let options = BatchOptions {
            handling: Some(Handling::Reference),
            encoder: std::sync::Arc::new(FakeEncoder::default()),
        };
        let batch = manifest(Vec::new(), vec![entry]);
        let result = import_manifest(&fx.env(), &mut models(), &batch, &options).unwrap();
        assert_eq!(result.analyzed, 1, "{:?}", result.failed);
        assert!(
            result
                .notes
                .iter()
                .any(|note| note.contains("copied into the library"))
        );
        std::fs::remove_file(managed).unwrap();
        let dir = fx.lib.list_meeting_dirs().unwrap().remove(0);
        let rec = fx.lib.load_meeting_at(&dir).unwrap().recording.unwrap();
        assert_eq!(rec.handling, Handling::Copy);
        assert!(rec.sources.is_empty() && dir.join(rec.path).is_file());
    }
}

#[test]
fn r66_manifest_resume_refuses_changed_hints_before_creating_people() {
    let mut fx = Fixture::new();
    calibrated(&mut fx, None);
    let man = two_meetings(&fx);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let id = JobId::for_key(MANIFEST_KIND, "other-tool-1");
    let path = queue.job_dir(&id).join(HINTS_JSON);
    let mut hints = HintsFile::read(&path).unwrap();
    let mut person = hints.people[0].clone();
    person.person_id = None;
    person.person_key = "restored test name".into();
    person.name = Some("Restored Test Name".into());
    person.email = None;
    person.is_self = false;
    hints.people.push(person);
    fsutil::write_json_atomic(&path, &hints).unwrap();
    assert!(
        fx.lib
            .find_person_by_name("Restored Test Name")
            .unwrap()
            .is_none()
    );
    let result = resume_batches(&fx.env(), models().embedder.as_ref());
    assert!(
        fx.lib
            .find_person_by_name("Restored Test Name")
            .unwrap()
            .is_none(),
        "resume must not create people from a changed checkpoint: {result:?}"
    );
}

#[test]
fn reembed_unavailable_worker_resume_bounds_attempts_and_skips_exhausted_scans() {
    use broscribe_core::queue::MAX_ATTEMPTS;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingEmbedder {
        inner: Box<dyn broscribe_models::SpeakerEmbedder + Send>,
        calls: std::sync::Arc<AtomicUsize>,
    }
    impl broscribe_models::SpeakerEmbedder for CountingEmbedder {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn dim(&self) -> usize {
            self.inner.dim()
        }
        fn embed(&self, samples_16k: &[f32]) -> Result<Option<Vec<f32>>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.inner.embed(samples_16k)
        }
    }

    // Part 1: Missing/deleted reference recording bounds worker resume attempts,
    // respects an active live shared batch, skips exhausted entries on later
    // unrelated batch scans, and still resolves on explicit manifest rerun once
    // the recording returns.
    let fx = Fixture::new();
    let file = fx.wav("call.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let backup = fx.input.join("backup.wav");
    std::fs::copy(&file, &backup).unwrap();
    let copy = fx.input.join("copy.wav");
    std::fs::copy(&file, &copy).unwrap();
    let options = BatchOptions {
        handling: Some(Handling::Reference),
        ..Default::default()
    };
    let man_init = manifest(Vec::new(), vec![entry(0, &file, 1, Vec::new())]);
    assert!(
        import_manifest(&fx.env(), &mut models(), &man_init, &options)
            .unwrap()
            .failed
            .is_empty()
    );
    let meeting_id = meeting_by_source(&fx.lib, "other-tool-0").id;
    let sensitive_title = "Synthetic Quarterly Sync";
    fx.lib
        .write(|tx| {
            tx.update_meeting(&meeting_id, |m| {
                m.title = Some(sensitive_title.into());
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                Ok(())
            })
        })
        .unwrap();
    // Remove the referenced recording so re-embedding is unavailable.
    std::fs::remove_file(&file).unwrap();
    let man_reimport = manifest(Vec::new(), vec![entry(0, &copy, 1, Vec::new())]);
    let initial = import_manifest(&fx.env(), &mut models(), &man_reimport, &options).unwrap();
    assert_eq!(
        initial.retry_reason,
        Some(BatchRetryReason::ReembedUnavailable)
    );
    assert!(initial.failed.is_empty());

    let queue = Queue::open(fx.lib.root()).unwrap();
    let job_id = JobId::for_key(MANIFEST_KIND, "other-tool-0");
    assert_eq!(queue.get(&job_id).unwrap().attempts, 0);

    // Shared-batch guard: while another live batch lists this job, worker
    // resume must not fail it.
    let live_batch = BatchFile {
        id: "live-shared-batch".into(),
        created_at: schema::now(),
        jobs: BTreeSet::from([job_id.clone()]),
        entries: BTreeMap::new(),
        sealed: true,
        phase1_complete: false,
        failed_jobs: BTreeSet::new(),
        fingerprints: BTreeMap::new(),
        owner: Some(fx.env().probe.current_pid()),
        reembed: BTreeSet::new(),
    };
    fsutil::write_json_atomic(&batch_path(&queue, &live_batch.id), &live_batch).unwrap();
    let guarded = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(guarded.failed.is_empty(), "{guarded:?}");
    assert_eq!(queue.get(&job_id).unwrap().attempts, 0);
    std::fs::remove_file(batch_path(&queue, &live_batch.id)).unwrap();

    // Unowned worker resumes spend bounded attempts up to MAX_ATTEMPTS while
    // retaining the checkpoint and batch record. User-facing notes keep the
    // title while the persisted queue job error omits it (privacy hygiene).
    for round in 1..=MAX_ATTEMPTS {
        let s = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
        assert_eq!(s.failed.len(), 1, "round {round}: {s:?}");
        assert_eq!(s.failed[0].source_id.as_deref(), Some("other-tool-0"));
        assert!(
            s.notes.iter().any(|n| n.contains(sensitive_title)),
            "summary notes should still name the meeting: {:?}",
            s.notes
        );
        assert!(
            !s.failed[0].message.contains(sensitive_title),
            "failure record must not store meeting title: {}",
            s.failed[0].message
        );
        let job = queue.get(&job_id).unwrap();
        assert_eq!((job.state, job.attempts), (JobState::Failed, round));
        let stored_err = job.error.as_deref().unwrap_or("");
        assert!(
            stored_err.contains(meeting_id.as_str()) && !stored_err.contains(sensitive_title),
            "stored queue job error must identify meeting ID without title: {stored_err}"
        );
        assert!(queue.job_dir(&job_id).join(HINTS_JSON).is_file());
    }
    assert!(!queue.get(&job_id).unwrap().is_claimable());

    // Restore the recording BEFORE the unrelated batch scan so an accidental
    // re-entry into the exhausted batch would now see usable audio and run
    // re-embedding (calling the embedder or resolving the meeting).
    std::fs::copy(&backup, &file).unwrap();
    let unrelated_wav = fx.wav("unrelated.wav", &[(Some(2), 4.0)]);
    let mut unrelated = manifest(Vec::new(), vec![entry(0, &unrelated_wav, 1, Vec::new())]);
    unrelated.id = "unrelated-batch".into();
    unrelated.meetings[0].source_id = Some("other-tool-99".into());
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &unrelated, &options).unwrap_err();
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let counting = CountingEmbedder {
        inner: models().embedder,
        calls: calls.clone(),
    };
    let s = resume_batches(&fx.env(), &counting).unwrap();
    assert_eq!(s.resolved, 1);
    assert!(s.failed.is_empty(), "{s:?}");
    assert!(s.reembed_meetings.is_empty(), "{s:?}");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "exhausted entry must not trigger automatic re-embedding even after audio returns"
    );
    assert_eq!(queue.get(&job_id).unwrap().attempts, MAX_ATTEMPTS);
    assert!(queue.job_dir(&job_id).join(HINTS_JSON).is_file());

    // Rerunning the manifest explicitly reuses the kept checkpoint, re-embeds,
    // and resolves the meeting.
    let rerun = import_manifest(&fx.env(), &mut models(), &man_reimport, &options).unwrap();
    assert!(rerun.failed.is_empty(), "{rerun:?}");
    assert_eq!(rerun.reused, 1);
    assert_eq!(rerun.resolved, 1);
    assert_eq!(queue_jobs(&fx.lib), 0);
    assert_eq!(batch_files(&fx.lib), 0);

    // Part 2: NoUsableSpeech (readable recording whose re-embedding yields no
    // speech): first worker resume records ReembedMeetings (0 attempts), then
    // subsequent resumes hit NoUsableSpeech and stop at MAX_ATTEMPTS, and a
    // later scan (including a mixed batch with an active sibling) does not
    // re-run the embedder on the exhausted entry even after usable speech
    // returns.
    let fx2 = Fixture::new();
    let silent = fx2.wav("silent.wav", &[(Some(0), 4.0)]);
    let man2 = manifest(Vec::new(), vec![entry(0, &silent, 1, Vec::new())]);
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx2.env(), &mut models(), &man2, &BatchOptions::default()).unwrap_err();
    let mid2 = meeting_by_source(&fx2.lib, "other-tool-0").id;
    let saved_segments = fx2.lib.load_meeting(&mid2).unwrap().segments;
    fx2.lib
        .write(|tx| {
            tx.update_meeting(&mid2, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                // Remove spoken segments so re-embedding opens the file but
                // finds no usable speech.
                m.segments.clear();
                Ok(())
            })
        })
        .unwrap();
    let q2 = Queue::open(fx2.lib.root()).unwrap();
    let jid2 = JobId::for_key(MANIFEST_KIND, "other-tool-0");
    // Round 0: first ReembedMeetings request spends 0 attempts.
    let req = resume_batches(&fx2.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(req.retry_reason, Some(BatchRetryReason::ReembedMeetings));
    assert!(req.failed.is_empty());
    assert_eq!(q2.get(&jid2).unwrap().attempts, 0);
    // Rounds 1..=MAX_ATTEMPTS: re-embed runs, hits NoUsableSpeech, bounds retries.
    for round in 1..=MAX_ATTEMPTS {
        let s = resume_batches(&fx2.env(), models().embedder.as_ref()).unwrap();
        assert_eq!(s.retry_reason, Some(BatchRetryReason::ReembedUnavailable));
        assert_eq!(
            s.reembed_unavailable[0].reason,
            UnavailableReason::NoUsableSpeech
        );
        assert_eq!(s.failed.len(), 1);
        assert_eq!(
            (
                q2.get(&jid2).unwrap().state,
                q2.get(&jid2).unwrap().attempts
            ),
            (JobState::Failed, round)
        );
    }
    assert!(!q2.get(&jid2).unwrap().is_claimable());

    // Restore usable speech on mid2 AND place an analyzed claimable sibling
    // job into the SAME mixed batch so finish_batch runs phase 2 + phase 3
    // while phase 3 skips exhausted jid2 without running re-embedding.
    fx2.lib
        .write(|tx| {
            tx.update_meeting(&mid2, |m| {
                m.segments = saved_segments.clone();
                Ok(())
            })
        })
        .unwrap();
    let sibling = fx2.wav("sibling.wav", &[(Some(1), 4.0)]);
    let mut man_sib = manifest(Vec::new(), vec![entry(1, &sibling, 1, Vec::new())]);
    man_sib.id = "mixed-sibling-seed".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(
        &fx2.env(),
        &mut models(),
        &man_sib,
        &BatchOptions::default(),
    )
    .unwrap_err();
    let sib_batch = load_batch(&q2, &man_sib.id).unwrap().unwrap();
    let sib_id = JobId::for_key(MANIFEST_KIND, "other-tool-1");
    let mut mixed_batch = load_batch(&q2, &man2.id).unwrap().unwrap();
    mixed_batch.jobs.insert(sib_id.clone());
    if let Some(fp) = sib_batch.fingerprints.get(&sib_id) {
        mixed_batch.fingerprints.insert(sib_id.clone(), fp.clone());
    }
    fsutil::write_json_atomic(&batch_path(&q2, &mixed_batch.id), &mixed_batch).unwrap();
    std::fs::remove_file(batch_path(&q2, &man_sib.id)).unwrap();
    let calls2 = std::sync::Arc::new(AtomicUsize::new(0));
    let counting2 = CountingEmbedder {
        inner: models().embedder,
        calls: calls2.clone(),
    };
    let after = resume_batches(&fx2.env(), &counting2).unwrap();
    assert_eq!(after.resolved, 1, "active sibling in mixed batch resolves");
    assert!(after.failed.is_empty(), "{after:?}");
    assert!(after.reembed_unavailable.is_empty(), "{after:?}");
    assert_eq!(
        calls2.load(Ordering::Relaxed),
        0,
        "exhausted entry in mixed batch must not re-run embedder"
    );
    assert_eq!(q2.get(&jid2).unwrap().attempts, MAX_ATTEMPTS);
    assert!(q2.job_dir(&jid2).join(HINTS_JSON).is_file());
    // Explicit rerun still resolves the exhausted entry once speech is usable.
    let rerun2 =
        import_manifest(&fx2.env(), &mut models(), &man2, &BatchOptions::default()).unwrap();
    assert!(rerun2.failed.is_empty(), "{rerun2:?}");
    assert_eq!(rerun2.resolved, 1);
}

#[test]
fn reembed_unavailable_defers_while_eligible_peer_waits_and_charges_once_when_all_agree() {
    use broscribe_platform::fakes::FakeProcessProbe;

    let fx = Fixture::new();
    let shared_wav = fx.wav("shared.wav", &[(Some(0), 4.0)]);
    let sibling_wav = fx.wav("sibling.wav", &[(Some(1), 4.0)]);

    // Batch A has only shared job J; Batch B has J plus sibling K.
    let mut man_a = manifest(Vec::new(), vec![entry(0, &shared_wav, 1, Vec::new())]);
    man_a.id = "batch-a".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man_a, &BatchOptions::default()).unwrap_err();

    let mut man_b = manifest(
        Vec::new(),
        vec![
            entry(0, &shared_wav, 1, Vec::new()),
            entry(1, &sibling_wav, 1, Vec::new()),
        ],
    );
    man_b.id = "batch-b".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man_b, &BatchOptions::default()).unwrap_err();

    let mid_j = meeting_by_source(&fx.lib, "other-tool-0").id;
    fx.lib
        .write(|tx| {
            tx.update_meeting(&mid_j, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                m.segments.clear();
                Ok(())
            })
        })
        .unwrap();

    let queue = Queue::open(fx.lib.root()).unwrap();
    let job_j = JobId::for_key(MANIFEST_KIND, "other-tool-0");
    let job_k = JobId::for_key(MANIFEST_KIND, "other-tool-1");

    // Batch A has already asked to re-embed M_J; Batch B has not yet.
    let mut batch_a = load_batch(&queue, &man_a.id).unwrap().unwrap();
    batch_a.reembed.insert(mid_j.clone());
    fsutil::write_json_atomic(&batch_path(&queue, &batch_a.id), &batch_a).unwrap();

    // Another live worker holds sibling K in sealed, phase-complete, unowned
    // Batch B, forcing Batch B to return early due to contention.
    let other_probe = FakeProcessProbe::new(4242);
    fx.probe.set_alive(4242, true);
    let lease_k = queue.claim(&fx.lib, &job_k, &other_probe).unwrap().unwrap();

    // (a) Batch A hits NoUsableSpeech on J, while eligible peer Batch B is
    // deferred on held sibling K: J must NOT be charged.
    let deferred = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(
        deferred.failed.is_empty(),
        "deferred eligible peer batch must protect shared job: {deferred:?}"
    );
    assert!(deferred.busy >= 1, "expected contention note on sibling K");
    assert_eq!(queue.get(&job_j).unwrap().attempts, 0);

    // Release sibling K: Batch B resolves K and registers its first
    // ReembedMeetings request for M_J. Batch A still sees NoUsableSpeech,
    // while Batch B did not agree on unavailability -> still 0 attempts spent.
    lease_k.release(&fx.lib).unwrap();
    let first_b = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(first_b.resolved, 1, "sibling K resolves once released");
    assert!(
        first_b.failed.is_empty(),
        "peer batch's first ReembedMeetings request must defer charging: {first_b:?}"
    );
    assert_eq!(queue.get(&job_j).unwrap().attempts, 0);
    assert!(
        load_batch(&queue, &man_b.id)
            .unwrap()
            .unwrap()
            .reembed
            .contains(&mid_j)
    );

    // (b) Now both eligible batches A and B have M_J in `reembed` and both hit
    // NoUsableSpeech: all eligible batches agree, so J is charged exactly ONCE.
    let agreed = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(
        agreed.failed.len(),
        1,
        "must charge shared job once: {agreed:?}"
    );
    let job = queue.get(&job_j).unwrap();
    assert_eq!((job.state, job.attempts), (JobState::Failed, 1));
}

#[test]
fn reembed_unavailable_does_not_charge_checkpoint_replaced_before_accounting() {
    use broscribe_platform::fakes::FakeProcessProbe;

    let fx = Fixture::new();
    let file = fx.wav("call.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
    let copy = fx.input.join("copy.wav");
    std::fs::copy(&file, &copy).unwrap();
    let options = BatchOptions {
        handling: Some(Handling::Reference),
        ..Default::default()
    };
    let man_init = manifest(Vec::new(), vec![entry(0, &file, 1, Vec::new())]);
    assert!(
        import_manifest(&fx.env(), &mut models(), &man_init, &options)
            .unwrap()
            .failed
            .is_empty()
    );
    let meeting_id = meeting_by_source(&fx.lib, "other-tool-0").id;
    fx.lib
        .write(|tx| {
            tx.update_meeting(&meeting_id, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                Ok(())
            })
        })
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    let man_reimport = manifest(Vec::new(), vec![entry(0, &copy, 1, Vec::new())]);
    let initial = import_manifest(&fx.env(), &mut models(), &man_reimport, &options).unwrap();
    assert_eq!(
        initial.retry_reason,
        Some(BatchRetryReason::ReembedUnavailable)
    );

    let queue = Queue::open(fx.lib.root()).unwrap();
    let job_id = JobId::for_key(MANIFEST_KIND, "other-tool-0");
    let hints_path = queue.job_dir(&job_id).join(HINTS_JSON);
    let (_, old_mark) = queue.read_metadata(&job_id, HINTS_JSON).unwrap().unwrap();

    // Case 1: Between classification and accounting, a fresh run replaces the
    // checkpoint under the same JobId (new content mark + restarted job).
    let replacement_bytes = {
        let mut hints = HintsFile::read(&hints_path).unwrap();
        hints.people.push(crate::hints::HintPerson {
            person_key: "replacement synthetic".into(),
            name: Some("Replacement Synthetic".into()),
            email: None,
            is_self: false,
            person_id: None,
            samples: Vec::new(),
        });
        serde_json::to_vec_pretty(&hints).unwrap()
    };
    let lib_hook = fx.lib.clone();
    let q_hook = Queue::open(fx.lib.root()).unwrap();
    let id_hook = job_id.clone();
    let pid = fx.probe.current;
    BEFORE_FAIL_UNAVAILABLE.set(Some(Box::new(move || {
        let probe = FakeProcessProbe::new(pid);
        let lease = q_hook.claim(&lib_hook, &id_hook, &probe).unwrap().unwrap();
        let mut fresh_input = q_hook.get(&id_hook).unwrap().input;
        fresh_input["replacement"] = serde_json::json!(true);
        lease.restart(&lib_hook, fresh_input).unwrap();
        q_hook
            .write_metadata(&id_hook, HINTS_JSON, &replacement_bytes)
            .unwrap();
        lease
            .commit(&lib_hook, JobState::Analyzed, |_, _| Ok(()))
            .unwrap();
        lease.release(&lib_hook).unwrap();
    })));
    let s1 = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(BEFORE_FAIL_UNAVAILABLE.take().is_none(), "barrier hook ran");
    assert!(
        s1.failed.is_empty(),
        "stale unavailable verdict must not charge replacement checkpoint: {s1:?}"
    );
    let after1 = queue.get(&job_id).unwrap();
    assert_eq!((after1.state, after1.attempts), (JobState::Analyzed, 0));
    let (_, new_mark) = queue.read_metadata(&job_id, HINTS_JSON).unwrap().unwrap();
    assert_ne!(new_mark, old_mark);

    // Case 2: Spend 1 normal attempt so attempts == 1, then on the next resume
    // restart the job under the same JobId reusing the SAME checkpoint bytes.
    // The stale accounting must still see the restarted state/attempts/input
    // and leave the fresh run's budget untouched.
    let s_charge = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(s_charge.failed.len(), 1);
    assert_eq!(queue.get(&job_id).unwrap().attempts, 1);
    let (_, mark_before_case2) = queue.read_metadata(&job_id, HINTS_JSON).unwrap().unwrap();

    let lib_hook2 = fx.lib.clone();
    let q_hook2 = Queue::open(fx.lib.root()).unwrap();
    let id_hook2 = job_id.clone();
    BEFORE_FAIL_UNAVAILABLE.set(Some(Box::new(move || {
        let probe = FakeProcessProbe::new(pid);
        let lease = q_hook2
            .claim(&lib_hook2, &id_hook2, &probe)
            .unwrap()
            .unwrap();
        let mut fresh_input = q_hook2.get(&id_hook2).unwrap().input;
        fresh_input["restarted_same_hints"] = serde_json::json!(true);
        lease.restart(&lib_hook2, fresh_input).unwrap();
        lease
            .commit(&lib_hook2, JobState::Analyzed, |_, _| Ok(()))
            .unwrap();
        lease.release(&lib_hook2).unwrap();
    })));
    let s2 = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(
        BEFORE_FAIL_UNAVAILABLE.take().is_none(),
        "second barrier hook ran"
    );
    assert!(
        s2.failed.is_empty(),
        "restarted job reusing identical hints must keep full attempt budget: {s2:?}"
    );
    let after2 = queue.get(&job_id).unwrap();
    assert_eq!((after2.state, after2.attempts), (JobState::Analyzed, 0));
    assert_eq!(
        queue.read_metadata(&job_id, HINTS_JSON).unwrap().unwrap().1,
        mark_before_case2
    );
}

#[test]
fn reembed_unavailable_rechecks_stale_peer_sibling_checkpoint_under_lock() {
    use broscribe_core::queue::MAX_ATTEMPTS;

    // (a) A stale-only peer B(J, K) whose sibling K is repaired via a verified
    // metadata write before accounting must defer charging J so B keeps its
    // budget, registers its first ReembedMeetings request on the next scan, and
    // charges J once when both eligible batches later agree.
    let fx = Fixture::new();
    let shared_wav = fx.wav("shared.wav", &[(Some(0), 4.0)]);
    let sibling_wav = fx.wav("sibling.wav", &[(Some(1), 4.0)]);

    let mut man_a = manifest(Vec::new(), vec![entry(0, &shared_wav, 1, Vec::new())]);
    man_a.id = "batch-a".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man_a, &BatchOptions::default()).unwrap_err();

    let mut man_b = manifest(
        Vec::new(),
        vec![
            entry(0, &shared_wav, 1, Vec::new()),
            entry(1, &sibling_wav, 1, Vec::new()),
        ],
    );
    man_b.id = "batch-b".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man_b, &BatchOptions::default()).unwrap_err();

    let mid_j = meeting_by_source(&fx.lib, "other-tool-0").id;
    fx.lib
        .write(|tx| {
            tx.update_meeting(&mid_j, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                m.segments.clear();
                Ok(())
            })
        })
        .unwrap();

    let queue = Queue::open(fx.lib.root()).unwrap();
    let job_j = JobId::for_key(MANIFEST_KIND, "other-tool-0");
    let job_k = JobId::for_key(MANIFEST_KIND, "other-tool-1");

    // Batch A already asked to re-embed M_J; Batch B has not yet.
    let mut batch_a = load_batch(&queue, &man_a.id).unwrap().unwrap();
    batch_a.reembed.insert(mid_j.clone());
    fsutil::write_json_atomic(&batch_path(&queue, &batch_a.id), &batch_a).unwrap();

    // Save K's matching checkpoint bytes, then replace K with a stale
    // checkpoint belonging to another manifest entry so B skips as stale-only.
    let k_path = queue.job_dir(&job_k).join(HINTS_JSON);
    let original_k_bytes = std::fs::read(&k_path).unwrap();
    let stale_k_bytes = {
        let mut stale_hints = HintsFile::read(&k_path).unwrap();
        stale_hints.entry_fingerprint = "other-manifest-entry-fp".into();
        serde_json::to_vec_pretty(&stale_hints).unwrap()
    };
    queue
        .write_metadata(&job_k, HINTS_JSON, &stale_k_bytes)
        .unwrap();

    // Restore ONLY K via a verified metadata write between classification and
    // accounting (leaving J and B's expected fingerprints unchanged).
    let q_hook = Queue::open(fx.lib.root()).unwrap();
    let job_k_hook = job_k.clone();
    BEFORE_FAIL_UNAVAILABLE.set(Some(Box::new(move || {
        q_hook
            .write_metadata(&job_k_hook, HINTS_JSON, &original_k_bytes)
            .unwrap();
    })));
    let s1 = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert!(BEFORE_FAIL_UNAVAILABLE.take().is_none(), "barrier hook ran");
    assert!(
        s1.failed.is_empty(),
        "repaired stale peer must defer charging J: {s1:?}"
    );
    assert_eq!(queue.get(&job_j).unwrap().attempts, 0);

    // Next scan: B is now eligible, resolves K, and registers its first
    // ReembedMeetings request for M_J while J still keeps 0 attempts spent.
    let s2 = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(s2.resolved, 1, "repaired sibling K resolves");
    assert!(
        s2.failed.is_empty(),
        "peer B's first ReembedMeetings request must still defer charging: {s2:?}"
    );
    assert_eq!(queue.get(&job_j).unwrap().attempts, 0);
    assert!(
        load_batch(&queue, &man_b.id)
            .unwrap()
            .unwrap()
            .reembed
            .contains(&mid_j)
    );

    // Subsequent unanimous scan: both eligible batches agree on unavailability,
    // charging J exactly once.
    let s3 = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
    assert_eq!(s3.failed.len(), 1, "unanimous scan charges once: {s3:?}");
    let job = queue.get(&job_j).unwrap();
    assert_eq!((job.state, job.attempts), (JobState::Failed, 1));

    // (b) A persistently stale peer remains excluded so it cannot block
    // bounded retries indefinitely.
    let fx2 = Fixture::new();
    let shared2 = fx2.wav("shared2.wav", &[(Some(0), 4.0)]);
    let sibling2 = fx2.wav("sibling2.wav", &[(Some(1), 4.0)]);

    let mut man_a2 = manifest(Vec::new(), vec![entry(0, &shared2, 1, Vec::new())]);
    man_a2.id = "batch-a2".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx2.env(), &mut models(), &man_a2, &BatchOptions::default()).unwrap_err();

    let mut man_b2 = manifest(
        Vec::new(),
        vec![
            entry(0, &shared2, 1, Vec::new()),
            entry(1, &sibling2, 1, Vec::new()),
        ],
    );
    man_b2.id = "batch-b2".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx2.env(), &mut models(), &man_b2, &BatchOptions::default()).unwrap_err();

    let mid_j2 = meeting_by_source(&fx2.lib, "other-tool-0").id;
    fx2.lib
        .write(|tx| {
            tx.update_meeting(&mid_j2, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                m.segments.clear();
                Ok(())
            })
        })
        .unwrap();

    let q2 = Queue::open(fx2.lib.root()).unwrap();
    let job_j2 = JobId::for_key(MANIFEST_KIND, "other-tool-0");
    let job_k2 = JobId::for_key(MANIFEST_KIND, "other-tool-1");
    let mut batch_a2 = load_batch(&q2, &man_a2.id).unwrap().unwrap();
    batch_a2.reembed.insert(mid_j2);
    fsutil::write_json_atomic(&batch_path(&q2, &batch_a2.id), &batch_a2).unwrap();

    let k2_path = q2.job_dir(&job_k2).join(HINTS_JSON);
    let stale_k2_bytes = {
        let mut stale_hints = HintsFile::read(&k2_path).unwrap();
        stale_hints.entry_fingerprint = "persistently-stale-fp".into();
        serde_json::to_vec_pretty(&stale_hints).unwrap()
    };
    q2.write_metadata(&job_k2, HINTS_JSON, &stale_k2_bytes)
        .unwrap();

    for round in 1..=MAX_ATTEMPTS {
        let s = resume_batches(&fx2.env(), models().embedder.as_ref()).unwrap();
        assert_eq!(
            s.failed.len(),
            1,
            "persistently stale peer must stay excluded on round {round}: {s:?}"
        );
        let j = q2.get(&job_j2).unwrap();
        assert_eq!((j.state, j.attempts), (JobState::Failed, round));
    }
    assert!(!q2.get(&job_j2).unwrap().is_claimable());
}

#[test]
fn reembed_unavailable_defers_when_job_restarts_between_agreeing_batches() {
    use broscribe_platform::fakes::FakeProcessProbe;

    for changed_hints in [false, true] {
        let fx = Fixture::new();
        let shared_wav = fx.wav("shared.wav", &[(Some(0), 4.0)]);

        let mut man_a = manifest(Vec::new(), vec![entry(0, &shared_wav, 1, Vec::new())]);
        man_a.id = "batch-a".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_a, &BatchOptions::default()).unwrap_err();

        let mut man_b = manifest(Vec::new(), vec![entry(0, &shared_wav, 1, Vec::new())]);
        man_b.id = "batch-b".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_b, &BatchOptions::default()).unwrap_err();

        let mid_j = meeting_by_source(&fx.lib, "other-tool-0").id;
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid_j, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    m.segments.clear();
                    Ok(())
                })
            })
            .unwrap();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_j = JobId::for_key(MANIFEST_KIND, "other-tool-0");
        // Ensure batch-a runs strictly before batch-b and both already have M_J
        // in `reembed`.
        let mut batch_a = load_batch(&queue, &man_a.id).unwrap().unwrap();
        let mut batch_b = load_batch(&queue, &man_b.id).unwrap().unwrap();
        batch_b.created_at = batch_a.created_at + chrono::TimeDelta::seconds(1);
        batch_a.reembed.insert(mid_j.clone());
        batch_b.reembed.insert(mid_j.clone());
        fsutil::write_json_atomic(&batch_path(&queue, &batch_a.id), &batch_a).unwrap();
        fsutil::write_json_atomic(&batch_path(&queue, &batch_b.id), &batch_b).unwrap();

        // First coherent resume records 1 attempt so J is `(Failed, 1)`.
        let initial = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
        assert_eq!(initial.failed.len(), 1);
        assert_eq!(
            (
                queue.get(&job_j).unwrap().state,
                queue.get(&job_j).unwrap().attempts
            ),
            (JobState::Failed, 1)
        );
        let (_, mark_before) = queue.read_metadata(&job_j, HINTS_JSON).unwrap().unwrap();

        // Restart J via BEFORE_CLEANUP right after batch-a finishes phase 3 and
        // before batch-b runs, testing both identical and changed hint bytes.
        let lib_hook = fx.lib.clone();
        let q_hook = Queue::open(fx.lib.root()).unwrap();
        let id_hook = job_j.clone();
        let pid = fx.probe.current;
        BEFORE_CLEANUP.set(Some(Box::new(move || {
            let probe = FakeProcessProbe::new(pid);
            let lease = q_hook.claim(&lib_hook, &id_hook, &probe).unwrap().unwrap();
            let mut fresh_input = q_hook.get(&id_hook).unwrap().input;
            fresh_input["restarted_between_batches"] = serde_json::json!(true);
            lease.restart(&lib_hook, fresh_input).unwrap();
            if changed_hints {
                let path = q_hook.job_dir(&id_hook).join(HINTS_JSON);
                let mut hints = HintsFile::read(&path).unwrap();
                hints.analysis_started_at = Some(schema::now() + chrono::TimeDelta::seconds(5));
                let updated = serde_json::to_vec_pretty(&hints).unwrap();
                q_hook
                    .write_metadata(&id_hook, HINTS_JSON, &updated)
                    .unwrap();
            }
            lease
                .commit(&lib_hook, JobState::Analyzed, |_, _| Ok(()))
                .unwrap();
            lease.release(&lib_hook).unwrap();
        })));

        let incoherent = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
        assert!(
            BEFORE_CLEANUP.take().is_none(),
            "hook must fire between batch-a and batch-b (changed_hints={changed_hints})"
        );
        assert_eq!(
            incoherent.reembed_unavailable.len(),
            2,
            "both batches must have classified J in this scan (changed_hints={changed_hints})"
        );
        assert!(
            incoherent.failed.is_empty(),
            "votes from two revisions of J must never be combined (changed_hints={changed_hints}): {incoherent:?}"
        );
        let after_restart = queue.get(&job_j).unwrap();
        assert_eq!(
            (after_restart.state, after_restart.attempts),
            (JobState::Analyzed, 0),
            "restarted job must keep 0 attempts (changed_hints={changed_hints})"
        );
        let (_, mark_after) = queue.read_metadata(&job_j, HINTS_JSON).unwrap().unwrap();
        if changed_hints {
            assert_ne!(mark_after, mark_before);
        } else {
            assert_eq!(mark_after, mark_before);
        }

        // A subsequent coherent pass where both batches observe the restarted
        // revision charges J exactly once.
        let coherent = resume_batches(&fx.env(), models().embedder.as_ref()).unwrap();
        assert_eq!(
            coherent.failed.len(),
            1,
            "coherent pass must charge restarted job once (changed_hints={changed_hints}): {coherent:?}"
        );
        let after_coherent = queue.get(&job_j).unwrap();
        assert_eq!(
            (after_coherent.state, after_coherent.attempts),
            (JobState::Failed, 1)
        );
    }
}

#[test]
fn work_job_surfaces_accounting_io_error_without_double_charging_or_charging_deferred_peers() {
    use std::sync::Arc;

    use crate::worker::{WorkerEventKind, WorkerOptions, work_job};
    use broscribe_core::queue::JOB_JSON;
    use broscribe_models::fakes::FakeModelProvider;

    struct ResetDirSync;
    impl Drop for ResetDirSync {
        fn drop(&mut self) {
            fsutil::fail_next_dir_sync_for(None);
        }
    }

    let worker_options = |fx: &Fixture| {
        WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        )
    };

    // (a) Single no-speech job with 1 prior attempt: a post-rename `dir_sync`
    // failure on `job.json` surfaces the I/O error through `work_job` without
    // triggering the group-wide `fail_job` fallback (so the job stays at 2
    // attempts, not 3, keeping its actionable re-embedding error and checkpoint).
    {
        let _reset = ResetDirSync;
        let fx = Fixture::new();
        let silent = fx.wav("silent-a.wav", &[(Some(0), 4.0)]);
        let mut man = manifest(Vec::new(), vec![entry(0, &silent, 1, Vec::new())]);
        man.id = "batch-dirsync-single".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();
        let mid = meeting_by_source(&fx.lib, "other-tool-0").id;
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    m.segments.clear();
                    Ok(())
                })
            })
            .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_id = JobId::for_key(MANIFEST_KIND, "other-tool-0");
        // Round 0 schedules `reembed`; Round 1 spends 1 attempt (`Failed, 1`).
        assert!(
            resume_batches(&fx.env(), models().embedder.as_ref())
                .unwrap()
                .failed
                .is_empty()
        );
        assert_eq!(
            resume_batches(&fx.env(), models().embedder.as_ref())
                .unwrap()
                .failed
                .len(),
            1
        );
        let before = queue.get(&job_id).unwrap();
        assert_eq!((before.state, before.attempts), (JobState::Failed, 1));

        BEFORE_FAIL_UNAVAILABLE.set(Some(Box::new(|| {
            fsutil::fail_next_dir_sync_for(Some(JOB_JSON));
        })));
        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_id,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert!(BEFORE_FAIL_UNAVAILABLE.take().is_none(), "hook ran");
        assert_eq!((summary.failed, summary.requested_failed), (1, 1));
        let failed_event = events
            .iter()
            .find(|e| {
                e.job_id.as_deref() == Some(job_id.as_str())
                    && e.event == WorkerEventKind::JobFailed
            })
            .expect("expected JobFailed event surfacing the accounting I/O error");
        assert!(
            failed_event
                .message
                .as_deref()
                .is_some_and(|m| m.contains("(io)")),
            "expected surfaced (io) error, got {:?}",
            failed_event.message
        );
        assert!(
            failed_event.failure_attempt.is_some(),
            "persisted attempt 2 should surface as a new failure_attempt"
        );
        let after = queue.get(&job_id).unwrap();
        assert_eq!(
            (after.state, after.attempts),
            (JobState::Failed, 2),
            "post-rename dir_sync error must NOT double-charge to 3"
        );
        assert!(
            after
                .error
                .as_deref()
                .is_some_and(|e| e.contains("no speech") && !e.contains("resolving the manifest")),
            "actionable re-embedding error must be preserved: {:?}",
            after.error
        );
        assert!(queue.job_dir(&job_id).join(HINTS_JSON).is_file());
    }

    // (b) Same failing accounting write on `job_fail` alongside BOTH a second
    // shared job `job_defer` deferred by a restored stale sibling `job_k` AND a
    // third resolved meeting `job_ok`, with the deferred `job_defer` selected
    // as the `work_job` target: `job_fail` surfaces its `(io)` error at 2
    // attempts, `job_defer` keeps 0 attempts (`requested_failed == 0` so
    // `broscribe-worker run-one` exits 0), and `job_ok`'s retention and search
    // follow-ups stay intact on `WorkerSummary`.
    {
        let _reset = ResetDirSync;
        let fx = Fixture::new();
        let fail_wav = fx.wav("silent-fail.wav", &[(Some(0), 4.0)]);
        let defer_wav = fx.wav("shared-defer.wav", &[(Some(1), 4.0)]);
        let sibling_wav = fx.wav("sibling-k.wav", &[(Some(2), 4.0)]);
        let ok_wav = fx.wav("resolved-ok.wav", &[(Some(3), 4.0)]);

        // Standalone failing job `job_fail` (1 prior attempt).
        let mut man_fail = manifest(Vec::new(), vec![entry(0, &fail_wav, 1, Vec::new())]);
        man_fail.id = "batch-fail".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(
            &fx.env(),
            &mut models(),
            &man_fail,
            &BatchOptions::default(),
        )
        .unwrap_err();
        let mid_fail = meeting_by_source(&fx.lib, "other-tool-0").id;
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid_fail, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    m.segments.clear();
                    Ok(())
                })
            })
            .unwrap();
        // Spend 1 attempt on `job_fail` before creating the deferred and healthy batches.
        assert!(
            resume_batches(&fx.env(), models().embedder.as_ref())
                .unwrap()
                .failed
                .is_empty()
        );
        assert_eq!(
            resume_batches(&fx.env(), models().embedder.as_ref())
                .unwrap()
                .failed
                .len(),
            1
        );

        // Shared deferred job `job_defer` (0 attempts) in Batch A_defer(J_defer)
        // and stale-peer Batch B_defer(J_defer, K).
        let mut man_defer_a = manifest(Vec::new(), vec![entry(1, &defer_wav, 1, Vec::new())]);
        man_defer_a.id = "batch-defer-a".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(
            &fx.env(),
            &mut models(),
            &man_defer_a,
            &BatchOptions::default(),
        )
        .unwrap_err();

        let mut man_defer_b = manifest(
            Vec::new(),
            vec![
                entry(1, &defer_wav, 1, Vec::new()),
                entry(2, &sibling_wav, 1, Vec::new()),
            ],
        );
        man_defer_b.id = "batch-defer-b".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(
            &fx.env(),
            &mut models(),
            &man_defer_b,
            &BatchOptions::default(),
        )
        .unwrap_err();

        // Healthy batch `batch-ok` that resolves cleanly in the same resume.
        let mut man_ok = manifest(Vec::new(), vec![entry(3, &ok_wav, 1, Vec::new())]);
        man_ok.id = "batch-ok".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_ok, &BatchOptions::default()).unwrap_err();

        let mid_defer = meeting_by_source(&fx.lib, "other-tool-1").id;
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid_defer, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    m.segments.clear();
                    Ok(())
                })
            })
            .unwrap();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_fail = JobId::for_key(MANIFEST_KIND, "other-tool-0");
        let job_defer = JobId::for_key(MANIFEST_KIND, "other-tool-1");
        let job_k = JobId::for_key(MANIFEST_KIND, "other-tool-2");

        let mut batch_defer_a = load_batch(&queue, &man_defer_a.id).unwrap().unwrap();
        batch_defer_a.reembed.insert(mid_defer);
        fsutil::write_json_atomic(&batch_path(&queue, &batch_defer_a.id), &batch_defer_a).unwrap();

        let k_path = queue.job_dir(&job_k).join(HINTS_JSON);
        let original_k_bytes = std::fs::read(&k_path).unwrap();
        let stale_k_bytes = {
            let mut stale_hints = HintsFile::read(&k_path).unwrap();
            stale_hints.entry_fingerprint = "other-manifest-fp".into();
            serde_json::to_vec_pretty(&stale_hints).unwrap()
        };
        queue
            .write_metadata(&job_k, HINTS_JSON, &stale_k_bytes)
            .unwrap();

        assert_eq!(
            (
                queue.get(&job_fail).unwrap().state,
                queue.get(&job_fail).unwrap().attempts
            ),
            (JobState::Failed, 1)
        );
        assert_eq!(
            (
                queue.get(&job_defer).unwrap().state,
                queue.get(&job_defer).unwrap().attempts
            ),
            (JobState::Analyzed, 0)
        );

        // Restore K FIRST (writes K's job.json cleanly), then arm `dir_sync`
        // failure on `job.json` so it fires specifically on `job_fail`'s write
        // (`job_defer` defers inside `allow` without writing `job.json`).
        let q_hook = Queue::open(fx.lib.root()).unwrap();
        let job_k_hook = job_k.clone();
        BEFORE_FAIL_UNAVAILABLE.set(Some(Box::new(move || {
            q_hook
                .write_metadata(&job_k_hook, HINTS_JSON, &original_k_bytes)
                .unwrap();
            fsutil::fail_next_dir_sync_for(Some(JOB_JSON));
        })));

        let mut events = Vec::new();
        // Select the deferred job `job_defer` as the requested target.
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_defer,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert!(BEFORE_FAIL_UNAVAILABLE.take().is_none(), "hook ran");
        assert_eq!(
            (summary.done, summary.failed, summary.requested_failed),
            (1, 1, 0),
            "only sibling job_fail fails while job_ok resolves and selected job_defer defers: {summary:?}"
        );
        assert!(summary.batches_resolved);
        assert!(
            !summary.retention.is_empty() && !summary.search.is_empty(),
            "resolved sibling's retention and search work must survive another job's accounting error"
        );
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_fail.as_str())
                    && e.event == WorkerEventKind::JobFailed
                    && e.message.as_deref().is_some_and(|m| m.contains("(io)"))
            }),
            "expected surfaced (io) failure for job_fail: {events:?}"
        );
        assert!(
            !events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_defer.as_str())
                    && e.event == WorkerEventKind::JobFailed
            }),
            "deferred job_defer must not receive a JobFailed event: {events:?}"
        );
        let after_fail = queue.get(&job_fail).unwrap();
        assert_eq!(
            (after_fail.state, after_fail.attempts),
            (JobState::Failed, 2)
        );
        assert!(
            after_fail
                .error
                .as_deref()
                .is_some_and(|e| e.contains("no speech") && !e.contains("resolving the manifest")),
            "job_fail error overwritten: {:?}",
            after_fail.error
        );
        assert!(queue.job_dir(&job_fail).join(HINTS_JSON).is_file());

        // Deferred shared job `job_defer` must keep 0 attempts and stay Analyzed!
        let after_defer = queue.get(&job_defer).unwrap();
        assert_eq!(
            (after_defer.state, after_defer.attempts),
            (JobState::Analyzed, 0),
            "deferred shared job must keep 0 attempts when another job's accounting write fails"
        );
        assert_eq!(
            (
                queue.get(&job_k).unwrap().state,
                queue.get(&job_k).unwrap().attempts
            ),
            (JobState::Analyzed, 0)
        );
    }

    // (c) Zero fault injection: selected deferred job `J` already at `Failed, 2`
    // (waiting on a held sibling `K`) alongside an ordinary unavailable sibling
    // `F` (missing recording): `J` is treated as waiting (`requested_failed == 0`,
    // keeping `Failed, 2` and its actionable error), while `F` advances once.
    {
        use broscribe_platform::fakes::FakeProcessProbe;

        let fx = Fixture::new();
        let defer_wav = fx.wav("defer-failed2.wav", &[(Some(0), 4.0)]);
        let held_wav = fx.wav("held-sibling.wav", &[(Some(1), 4.0)]);
        let missing_wav = fx.wav("missing-sibling.wav", &[(Some(2), 4.0)]);
        let missing_copy = fx.input.join("missing-copy.wav");
        std::fs::copy(&missing_wav, &missing_copy).unwrap();

        let options = BatchOptions {
            handling: Some(Handling::Reference),
            ..Default::default()
        };
        let mut man_jk = manifest(
            Vec::new(),
            vec![
                entry(0, &defer_wav, 1, Vec::new()),
                entry(1, &held_wav, 1, Vec::new()),
            ],
        );
        man_jk.id = "batch-jk".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_jk, &BatchOptions::default()).unwrap_err();
        let mid_j = meeting_by_source(&fx.lib, "other-tool-0").id;
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid_j, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    m.segments.clear();
                    Ok(())
                })
            })
            .unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_j = JobId::for_key(MANIFEST_KIND, "other-tool-0");
        let job_k = JobId::for_key(MANIFEST_KIND, "other-tool-1");
        let other_probe = FakeProcessProbe::new(4242);
        fx.probe.set_alive(4242, true);

        let mut man_j_only = manifest(Vec::new(), vec![entry(0, &defer_wav, 1, Vec::new())]);
        man_j_only.id = "batch-j-only".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(
            &fx.env(),
            &mut models(),
            &man_j_only,
            &BatchOptions::default(),
        )
        .unwrap_err();
        let mut batch_j_only = load_batch(&queue, &man_j_only.id).unwrap().unwrap();
        batch_j_only.reembed.insert(mid_j.clone());
        fsutil::write_json_atomic(&batch_path(&queue, &batch_j_only.id), &batch_j_only).unwrap();
        let mut batch_jk = load_batch(&queue, &man_jk.id).unwrap().unwrap();
        batch_jk.reembed.insert(mid_j);
        fsutil::write_json_atomic(&batch_path(&queue, &batch_jk.id), &batch_jk).unwrap();

        // Spend 2 attempts on J while batch-jk is temporarily parked, then
        // restore batch-jk with sibling K held by another worker.
        let saved_jk = std::fs::read(batch_path(&queue, &man_jk.id)).unwrap();
        std::fs::remove_file(batch_path(&queue, &man_jk.id)).unwrap();
        for _ in 0..2 {
            assert_eq!(
                resume_batches(&fx.env(), models().embedder.as_ref())
                    .unwrap()
                    .failed
                    .len(),
                1
            );
        }
        std::fs::write(batch_path(&queue, &man_jk.id), saved_jk).unwrap();
        let j_before = queue.get(&job_j).unwrap();
        assert_eq!((j_before.state, j_before.attempts), (JobState::Failed, 2));
        let j_orig_error = j_before.error.clone().unwrap();

        let lease_k = queue.claim(&fx.lib, &job_k, &other_probe).unwrap().unwrap();

        // Ordinary unavailable sibling F (missing referenced recording).
        let mut man_f_init = manifest(Vec::new(), vec![entry(2, &missing_wav, 1, Vec::new())]);
        man_f_init.id = "batch-f-init".into();
        assert!(
            import_manifest(&fx.env(), &mut models(), &man_f_init, &options)
                .unwrap()
                .failed
                .is_empty()
        );
        let mid_f = meeting_by_source(&fx.lib, "other-tool-2").id;
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid_f, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    Ok(())
                })
            })
            .unwrap();
        std::fs::remove_file(&missing_wav).unwrap();
        let mut man_f = manifest(Vec::new(), vec![entry(2, &missing_copy, 1, Vec::new())]);
        man_f.id = "batch-f-unavail".into();
        let f_init = import_manifest(&fx.env(), &mut models(), &man_f, &options).unwrap();
        assert_eq!(
            f_init.retry_reason,
            Some(BatchRetryReason::ReembedUnavailable)
        );
        let job_f = JobId::for_key(MANIFEST_KIND, "other-tool-2");
        assert_eq!(queue.get(&job_f).unwrap().attempts, 0);

        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_j,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        lease_k.release(&fx.lib).unwrap();

        assert_eq!(
            (summary.failed, summary.requested_failed),
            (1, 0),
            "unchanged deferred Failed,2 J must not set requested_failed when sibling F fails: {summary:?}"
        );
        let j_after = queue.get(&job_j).unwrap();
        assert_eq!(
            (j_after.state, j_after.attempts, j_after.error),
            (JobState::Failed, 2, Some(j_orig_error))
        );
        let f_after = queue.get(&job_f).unwrap();
        assert_eq!((f_after.state, f_after.attempts), (JobState::Failed, 1));
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_f.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "sibling F should emit JobFailed: {events:?}"
        );
        assert!(
            !events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "unchanged deferred Failed,2 J must not emit JobFailed: {events:?}"
        );
    }
}

#[test]
fn worker_matches_removed_manifest_failures_by_job_id_not_source_id_and_index() {
    use std::sync::Arc;

    use crate::worker::{WorkerEventKind, WorkerOptions, work_job};
    use broscribe_models::fakes::FakeModelProvider;

    let worker_options = |fx: &Fixture| {
        WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        )
    };

    // (a) Two separate single-entry manifests with `source_id: None`, both at
    // index 0: healthy J resolves and is cleaned up while unavailable F fails.
    // J must NOT inherit F's failure despite sharing `(None, 0)`.
    {
        let fx = Fixture::new();
        let healthy_wav = fx.wav("healthy-nosrc.wav", &[(Some(0), 4.0)]);
        let unavail_wav = fx.wav("unavail-nosrc.wav", &[(Some(1), 4.0)]);
        let unavail_copy = fx.input.join("unavail-nosrc-copy.wav");
        std::fs::copy(&unavail_wav, &unavail_copy).unwrap();

        let ref_opts = BatchOptions {
            handling: Some(Handling::Reference),
            ..Default::default()
        };
        // Seed F first as a referenced meeting with old-model centroids and a
        // missing recording, using `source_id: None` and index 0.
        let mut f_seed_entry = entry(0, &unavail_wav, 1, Vec::new());
        f_seed_entry.source_id = None;
        let mut man_f_seed = manifest(Vec::new(), vec![f_seed_entry]);
        man_f_seed.id = "batch-f-seed-nosrc".into();
        assert!(
            import_manifest(&fx.env(), &mut models(), &man_f_seed, &ref_opts)
                .unwrap()
                .failed
                .is_empty()
        );
        let mid_f = fx.lib.list_meeting_ids().unwrap().remove(0);
        fx.lib
            .write(|tx| {
                tx.update_meeting(&mid_f, |m| {
                    for speaker in &mut m.speakers {
                        speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                    }
                    Ok(())
                })
            })
            .unwrap();
        std::fs::remove_file(&unavail_wav).unwrap();

        let mut f_entry = entry(0, &unavail_copy, 1, Vec::new());
        f_entry.source_id = None;
        let mut man_f = manifest(Vec::new(), vec![f_entry]);
        man_f.id = "batch-f-unavail-nosrc".into();
        let f_init = import_manifest(&fx.env(), &mut models(), &man_f, &ref_opts).unwrap();
        assert_eq!(
            f_init.retry_reason,
            Some(BatchRetryReason::ReembedUnavailable)
        );

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_f = queue.list(MANIFEST_KIND).unwrap().remove(0).id;

        // Seed healthy J in a separate single-entry manifest, also with
        // `source_id: None` and index 0, interrupted after phase 1.
        let mut j_entry = entry(0, &healthy_wav, 1, Vec::new());
        j_entry.source_id = None;
        let mut man_j = manifest(Vec::new(), vec![j_entry]);
        man_j.id = "batch-j-healthy-nosrc".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_j, &BatchOptions::default()).unwrap_err();

        let job_j = queue
            .list(MANIFEST_KIND)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .find(|id| *id != job_f)
            .unwrap();
        assert_ne!(job_j, job_f);
        for id in [&job_j, &job_f] {
            let rec = queue.get(id).unwrap();
            assert!(rec.input["source_id"].is_null());
            assert_eq!(rec.input["index"], serde_json::json!(0));
        }

        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_j,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert_eq!(
            (summary.done, summary.failed, summary.requested_failed),
            (1, 1, 0),
            "healthy J must succeed while unavailable F fails: {summary:?}"
        );
        assert!(
            matches!(queue.get(&job_j), Err(Error::NotFound(_))),
            "healthy J's job folder should be cleaned up"
        );
        assert!(
            !summary.retention.is_empty() && !summary.search.is_empty(),
            "healthy J's retention and search follow-ups must survive"
        );
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str())
                    && e.event == WorkerEventKind::JobDone
                    && e.message.as_deref() == Some("resolved")
            }),
            "expected resolved JobDone for J: {events:?}"
        );
        assert!(
            !events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "healthy J must not inherit sibling F's failure: {events:?}"
        );
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_f.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "sibling F should emit JobFailed: {events:?}"
        );
        let f_after = queue.get(&job_f).unwrap();
        assert_eq!((f_after.state, f_after.attempts), (JobState::Failed, 1));
    }

    // (b) Complementary test: an entry that genuinely failed and was cleaned
    // up when its batch finished still reports its failure via `failed_by_job`.
    {
        let fx = Fixture::new();
        let ok_wav = fx.wav("batch-ok-nosrc.wav", &[(Some(0), 4.0)]);
        let gone_wav = fx.wav("batch-gone-nosrc.wav", &[(Some(1), 4.0)]);
        let mut e0 = entry(0, &ok_wav, 1, Vec::new());
        let mut e1 = entry(1, &gone_wav, 1, Vec::new());
        e0.source_id = None;
        e1.source_id = None;
        let mut man = manifest(Vec::new(), vec![e0, e1]);
        man.id = "batch-failed-and-removed".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man, &BatchOptions::default()).unwrap_err();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let jobs = queue.list(MANIFEST_KIND).unwrap();
        let job_x = jobs
            .iter()
            .find(|j| j.input["index"] == serde_json::json!(1))
            .unwrap()
            .id
            .clone();
        let hints_x = HintsFile::read(&queue.job_dir(&job_x).join(HINTS_JSON)).unwrap();
        std::fs::remove_dir_all(fx.lib.meeting_dir(&hints_x.meeting_id).unwrap()).unwrap();

        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_x,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert!(
            matches!(queue.get(&job_x), Err(Error::NotFound(_))),
            "finished batch cleanup should remove failed job X"
        );
        assert_eq!(
            (summary.done, summary.failed, summary.requested_failed),
            (1, 1, 1),
            "genuinely failed-and-removed job X must report failure: {summary:?}"
        );
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_x.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "expected JobFailed for removed failing job X: {events:?}"
        );
    }
}

#[test]
fn worker_bounds_unchanged_failed_job_in_open_batch_failed_jobs() {
    use std::sync::Arc;

    use broscribe_core::queue::MAX_ATTEMPTS;
    use broscribe_models::fakes::FakeModelProvider;

    use crate::worker::{WorkerOptions, runnable, work_job};

    let worker_options = |fx: &Fixture| {
        WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        )
    };

    // One batch with U (missing referenced recording, keeping the batch open)
    // and X (meeting folder deleted after phase 1 -> `Failed, 1` recorded in
    // `batch.failed_jobs` with its checkpoint still on disk). Repeated worker
    // runs on X must advance X to MAX_ATTEMPTS, stop scheduling it, and
    // preserve its actionable error rather than looping forever.
    let fx = Fixture::new();
    let u_wav = fx.wav("open-u.wav", &[(Some(0), 4.0)]);
    let x_wav = fx.wav("failed-x.wav", &[(Some(1), 4.0)]);
    let options = BatchOptions {
        handling: Some(Handling::Reference),
        ..Default::default()
    };

    let mut man = manifest(
        Vec::new(),
        vec![
            entry(0, &u_wav, 1, Vec::new()),
            entry(1, &x_wav, 1, Vec::new()),
        ],
    );
    man.id = "batch-open-with-failed-x".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx.env(), &mut models(), &man, &options).unwrap_err();

    let mid_u = meeting_by_source(&fx.lib, "other-tool-0").id;
    let mid_x = meeting_by_source(&fx.lib, "other-tool-1").id;
    fx.lib
        .write(|tx| {
            tx.update_meeting(&mid_u, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                Ok(())
            })
        })
        .unwrap();
    // Remove U's referenced recording so U stays ReembedUnavailable and keeps
    // the batch open, and remove X's meeting folder so fail_interrupted puts X
    // into `batch.failed_jobs` at `Failed, 1`.
    std::fs::remove_file(&u_wav).unwrap();
    std::fs::remove_dir_all(fx.lib.meeting_dir(&mid_x).unwrap()).unwrap();

    let queue = Queue::open(fx.lib.root()).unwrap();
    let job_x = JobId::for_key(MANIFEST_KIND, "other-tool-1");

    let mut original_error: Option<String> = None;
    for round in 1..=MAX_ATTEMPTS {
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_x,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            summary.requested_failed, 1,
            "round {round}: X must count as a failure instead of looping as Busy: {summary:?}"
        );
        let stored = queue.get(&job_x).unwrap();
        assert_eq!(
            (stored.state, stored.attempts),
            (JobState::Failed, round),
            "round {round}: X must advance one attempt per worker run"
        );
        assert!(
            stored
                .error
                .as_deref()
                .is_some_and(|e| e.contains("interrupted before it was published")),
            "round {round}: X must preserve its actionable error: {:?}",
            stored.error
        );
        if let Some(prev) = &original_error {
            assert_eq!(stored.error.as_deref(), Some(prev.as_str()));
        } else {
            original_error = stored.error.clone();
        }
        assert!(
            load_batch(&queue, &man.id)
                .unwrap()
                .unwrap()
                .failed_jobs
                .contains(&job_x),
            "X must remain listed in open batch's failed_jobs"
        );
    }
    let final_x = queue.get(&job_x).unwrap();
    assert!(!final_x.is_claimable());
    assert!(!runnable(&queue, &final_x, &fx.probe));

    // (b) Same open batch B(U, X) PLUS an abandoned, unowned second manifest
    // A interrupted in phase 1 (`AfterEntry`, `phase1_complete == false`) that
    // shares X: unowned incomplete A must NOT defer X into an endless loop; X
    // still advances once per run with its original error through MAX_ATTEMPTS.
    let fx2 = Fixture::new();
    let u2_wav = fx2.wav("open-u2.wav", &[(Some(0), 4.0)]);
    let x2_wav = fx2.wav("failed-x2.wav", &[(Some(1), 4.0)]);
    let extra_wav = fx2.wav("incomplete-y2.wav", &[(Some(2), 4.0)]);
    let mut man_b = manifest(
        Vec::new(),
        vec![
            entry(0, &u2_wav, 1, Vec::new()),
            entry(1, &x2_wav, 1, Vec::new()),
        ],
    );
    man_b.id = "batch-b-open-failed-x".into();
    FAIL_AT.set(Some(FailPoint::AfterPhase1));
    import_manifest(&fx2.env(), &mut models(), &man_b, &options).unwrap_err();

    // Start manifest A sharing X (same source_id and hints) and interrupt it
    // after X's entry so A stays sealed with `phase1_complete == false` and no
    // live owner.
    let mut man_a = manifest(
        Vec::new(),
        vec![
            entry(1, &x2_wav, 1, Vec::new()),
            entry(2, &extra_wav, 1, Vec::new()),
        ],
    );
    man_a.id = "batch-a-abandoned-phase1".into();
    FAIL_AT.set(Some(FailPoint::AfterEntry));
    import_manifest(&fx2.env(), &mut models(), &man_a, &options).unwrap_err();

    let q2 = Queue::open(fx2.lib.root()).unwrap();
    let batch_a = load_batch(&q2, &man_a.id).unwrap().unwrap();
    assert!(batch_a.sealed && !batch_a.phase1_complete && batch_a.owner.is_none());

    let mid_u2 = meeting_by_source(&fx2.lib, "other-tool-0").id;
    let mid_x2 = meeting_by_source(&fx2.lib, "other-tool-1").id;
    fx2.lib
        .write(|tx| {
            tx.update_meeting(&mid_u2, |m| {
                for speaker in &mut m.speakers {
                    speaker.centroid.as_mut().unwrap().model = "earlier-model".into();
                }
                Ok(())
            })
        })
        .unwrap();
    std::fs::remove_file(&u2_wav).unwrap();
    std::fs::remove_dir_all(fx2.lib.meeting_dir(&mid_x2).unwrap()).unwrap();

    let job_x2 = JobId::for_key(MANIFEST_KIND, "other-tool-1");
    assert!(batch_a.jobs.contains(&job_x2));

    let mut orig_err2: Option<String> = None;
    for round in 1..=MAX_ATTEMPTS {
        let summary = work_job(
            &fx2.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx2),
            &job_x2,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            summary.requested_failed, 1,
            "round {round}: abandoned incomplete peer A must not defer X: {summary:?}"
        );
        let stored = q2.get(&job_x2).unwrap();
        assert_eq!(
            (stored.state, stored.attempts),
            (JobState::Failed, round),
            "round {round}: X must advance exactly once per run"
        );
        assert!(
            stored
                .error
                .as_deref()
                .is_some_and(|e| e.contains("interrupted before it was published")),
            "round {round}: X must keep its original error: {:?}",
            stored.error
        );
        if let Some(prev) = &orig_err2 {
            assert_eq!(stored.error.as_deref(), Some(prev.as_str()));
        } else {
            orig_err2 = stored.error.clone();
        }
    }
    let final_x2 = q2.get(&job_x2).unwrap();
    assert!(!final_x2.is_claimable());
    assert!(!runnable(&q2, &final_x2, &fx2.probe));
}

#[test]
fn worker_rechecks_repaired_stale_sibling_before_charging_abandoned_failed_job() {
    use std::sync::Arc;

    use broscribe_core::queue::MAX_ATTEMPTS;
    use broscribe_models::fakes::FakeModelProvider;

    use crate::worker::{WorkerEventKind, WorkerOptions, runnable, work_job};

    let worker_options = |fx: &Fixture| {
        WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        )
    };

    // Helper: create a single sealed phase-complete batch B(J, K) where J is
    // at `Failed, 2` (usable meeting, prior model-load error) and K has a
    // mismatched checkpoint fingerprint.
    let setup = |restore_k_hook: bool| {
        let fx = Fixture::new();
        let j_wav = fx.wav("healthy-j.wav", &[(Some(0), 4.0)]);
        let k_wav = fx.wav("sibling-k.wav", &[(Some(1), 4.0)]);
        let mut man_b = manifest(
            Vec::new(),
            vec![
                entry(0, &j_wav, 1, Vec::new()),
                entry(1, &k_wav, 1, Vec::new()),
            ],
        );
        man_b.id = "batch-b-stale-fallback".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_b, &BatchOptions::default()).unwrap_err();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_j = JobId::for_key(MANIFEST_KIND, "other-tool-0");
        let job_k = JobId::for_key(MANIFEST_KIND, "other-tool-1");
        let prior_err = "resolving the manifest batch failed: temporary embedder load error";
        for _ in 0..2 {
            let lease = queue.claim(&fx.lib, &job_j, &fx.probe).unwrap().unwrap();
            lease.fail(&fx.lib, prior_err).unwrap();
            lease.release(&fx.lib).unwrap();
        }
        assert_eq!(
            (
                queue.get(&job_j).unwrap().state,
                queue.get(&job_j).unwrap().attempts
            ),
            (JobState::Failed, 2)
        );

        let k_path = queue.job_dir(&job_k).join(HINTS_JSON);
        let original_k_bytes = std::fs::read(&k_path).unwrap();
        let stale_k_bytes = {
            let mut stale = HintsFile::read(&k_path).unwrap();
            stale.entry_fingerprint = "mismatched-other-manifest-fp".into();
            serde_json::to_vec_pretty(&stale).unwrap()
        };
        queue
            .write_metadata(&job_k, HINTS_JSON, &stale_k_bytes)
            .unwrap();

        if restore_k_hook {
            let q_hook = Queue::open(fx.lib.root()).unwrap();
            let job_k_hook = job_k.clone();
            BEFORE_FAIL_UNAVAILABLE.set(Some(Box::new(move || {
                q_hook
                    .write_metadata(&job_k_hook, HINTS_JSON, &original_k_bytes)
                    .unwrap();
            })));
        }
        (fx, queue, job_j, job_k, prior_err)
    };

    // (a) K is repaired via verified metadata write before worker accounting:
    // J must NOT be charged its final attempt (no JobFailed event, keeps
    // Failed, 2 + prior error), and the next scan resolves both J and K.
    {
        let (fx, queue, job_j, job_k, prior_err) = setup(true);
        let mut events = Vec::new();
        let s1 = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_j,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert!(BEFORE_FAIL_UNAVAILABLE.take().is_none(), "hook ran");
        assert_eq!(
            (s1.failed, s1.requested_failed),
            (0, 0),
            "repaired K must defer charging J: {s1:?}"
        );
        assert!(
            !events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "J must not emit JobFailed when K was repaired: {events:?}"
        );
        let after1 = queue.get(&job_j).unwrap();
        assert_eq!(
            (after1.state, after1.attempts, after1.error.as_deref()),
            (JobState::Failed, 2, Some(prior_err))
        );

        // Next scan resolves both J and K cleanly!
        let s2 = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_j,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((s2.done, s2.failed, s2.requested_failed), (2, 0, 0));
        assert!(matches!(queue.get(&job_j), Err(Error::NotFound(_))));
        assert!(matches!(queue.get(&job_k), Err(Error::NotFound(_))));
    }

    // (b) Persistently stale control: when K remains mismatched, J advances to
    // MAX_ATTEMPTS preserving its prior error and drops out of scheduling.
    {
        let (fx, queue, job_j, _job_k, prior_err) = setup(false);
        let s = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_j,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((s.failed, s.requested_failed), (1, 1));
        let after = queue.get(&job_j).unwrap();
        assert_eq!(
            (after.state, after.attempts, after.error.as_deref()),
            (JobState::Failed, MAX_ATTEMPTS, Some(prior_err))
        );
        assert!(!after.is_claimable());
        assert!(!runnable(&queue, &after, &fx.probe));
    }
}

#[test]
fn worker_reports_last_batch_outcome_for_shared_job() {
    use std::sync::Arc;

    use broscribe_models::fakes::FakeModelProvider;

    use crate::worker::{WorkerEventKind, WorkerOptions, work_job};

    let worker_options = |fx: &Fixture| {
        WorkerOptions::new(
            fx._tmp.path().join("cache"),
            Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            fx._tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        )
    };

    let run_case = |start_corrupted: bool| {
        let fx = Fixture::new();
        let shared_wav = fx.wav("shared-order.wav", &[(Some(0), 4.0)]);

        let mut man_a = manifest(Vec::new(), vec![entry(0, &shared_wav, 1, Vec::new())]);
        man_a.id = "batch-order-a".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_a, &BatchOptions::default()).unwrap_err();

        let mut man_b = manifest(Vec::new(), vec![entry(0, &shared_wav, 1, Vec::new())]);
        man_b.id = "batch-order-b".into();
        FAIL_AT.set(Some(FailPoint::AfterPhase1));
        import_manifest(&fx.env(), &mut models(), &man_b, &BatchOptions::default()).unwrap_err();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_j = JobId::for_key(MANIFEST_KIND, "other-tool-0");
        // Guarantee batch-order-a runs strictly before batch-order-b.
        let batch_a = load_batch(&queue, &man_a.id).unwrap().unwrap();
        let mut batch_b = load_batch(&queue, &man_b.id).unwrap().unwrap();
        batch_b.created_at = batch_a.created_at + chrono::TimeDelta::seconds(1);
        fsutil::write_json_atomic(&batch_path(&queue, &batch_b.id), &batch_b).unwrap();

        let mid_j = meeting_by_source(&fx.lib, "other-tool-0").id;
        let valid_b64 = meeting_by_source(&fx.lib, "other-tool-0").speakers[0]
            .centroid
            .as_ref()
            .unwrap()
            .vector_b64
            .clone();

        if start_corrupted {
            fx.lib
                .write(|tx| {
                    tx.update_meeting(&mid_j, |m| {
                        m.speakers[0].centroid.as_mut().unwrap().vector_b64 = "invalid".into();
                        Ok(())
                    })
                })
                .unwrap();
        }

        let lib_hook = fx.lib.clone();
        let mid_hook = mid_j.clone();
        let next_b64 = if start_corrupted {
            valid_b64
        } else {
            "invalid".into()
        };
        BEFORE_CLEANUP.set(Some(Box::new(move || {
            lib_hook
                .write(|tx| {
                    tx.update_meeting(&mid_hook, |m| {
                        m.speakers[0].centroid.as_mut().unwrap().vector_b64 = next_b64.clone();
                        Ok(())
                    })
                })
                .unwrap();
        })));

        let mut events = Vec::new();
        let summary = work_job(
            &fx.env(),
            &FakeModelProvider::default(),
            &worker_options(&fx),
            &job_j,
            &mut |ev| events.push(ev.clone()),
        )
        .unwrap();
        assert!(
            BEFORE_CLEANUP.take().is_none(),
            "hook must fire between batch-order-a and batch-order-b"
        );
        assert!(
            matches!(queue.get(&job_j), Err(Error::NotFound(_))),
            "finished cleanup should remove shared job J"
        );
        assert_eq!(batch_files(&fx.lib), 0);
        (fx, job_j, summary, events)
    };

    // (a) Resolve in batch A, then fail in batch B: the later failure must be
    // preserved (not erased by A's earlier resolution).
    {
        let (_fx, job_j, summary, events) = run_case(false);
        assert_eq!(
            (summary.done, summary.failed, summary.requested_failed),
            (0, 1, 1),
            "resolve -> fail must report J as failed: {summary:?}"
        );
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "expected JobFailed for J: {events:?}"
        );
        assert!(
            !events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str()) && e.event == WorkerEventKind::JobDone
            }),
            "resolve -> fail must not emit JobDone for J: {events:?}"
        );
    }

    // (b) Fail in batch A, then resolve in batch B: the later resolution must
    // clear A's earlier failure and report J resolved.
    {
        let (fx, job_j, summary, events) = run_case(true);
        assert_eq!(
            (summary.done, summary.failed, summary.requested_failed),
            (1, 0, 0),
            "fail -> resolve must report J as resolved: {summary:?}"
        );
        assert!(
            events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str())
                    && e.event == WorkerEventKind::JobDone
                    && e.message.as_deref() == Some("resolved")
            }),
            "expected resolved JobDone for J: {events:?}"
        );
        assert!(
            !events.iter().any(|e| {
                e.job_id.as_deref() == Some(job_j.as_str()) && e.event == WorkerEventKind::JobFailed
            }),
            "fail -> resolve must not emit JobFailed for J: {events:?}"
        );
        assert_eq!(
            meeting_by_source(&fx.lib, "other-tool-0").processing.status,
            ProcessingStatus::Done
        );
    }
}
