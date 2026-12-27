use chrono::DateTime;
use tempfile::TempDir;

use super::*;
use crate::identity::testutil::{DIM, Rng, basis};
use crate::index::SearchQuery;
use crate::schema::{Centroid, GroupOrigin, Participant, Segment, Source, SpeakerGroup};

const MODEL: &str = "test-embedder";
const ANA: &str = "p-a1a1a1";
const BIA: &str = "p-b2b2b2";
const CAI: &str = "p-c3c3c3";
const MA: &str = "m-0000a1";
const MB: &str = "m-0000b2";
const MC: &str = "m-0000c3";
const MD: &str = "m-0000d4";
const ME: &str = "m-0000e5";
const MF: &str = "m-0000f6";

fn pid(s: &str) -> PersonId {
    PersonId::parse(s).unwrap()
}

fn mid(s: &str) -> MeetingId {
    MeetingId::parse(s).unwrap()
}

fn sid(n: u32) -> SpeakerId {
    SpeakerId::new(n).unwrap()
}

fn spk(n: u32, voice: Option<Vec<f32>>) -> Speaker {
    let mut s = Speaker::new(sid(n), "t0");
    s.talk_s = 10.0 * f64::from(n);
    s.centroid = voice.map(|v| Centroid::new(MODEL, &v, 3));
    s
}

fn seg(id: u32, speaker: u32, start: f64, text: &str) -> Segment {
    Segment::new(id, "t0", Some(sid(speaker)), start, start + 2.0, text)
}

/// Without saved clean speech, new samples stop at a long silence. Finding
/// the samples a speaker already has still bridges it, so a removal misses
/// none learned across one.
#[test]
fn only_learnable_word_runs_end_at_a_long_silence() {
    let mut m = meeting("m-0000a1", 1, vec![Speaker::new(sid(1), "t0")]);
    let mut first = seg(0, 1, 0.0, "One");
    first.end = 0.6;
    // Written as half a second, stored a little longer.
    assert!(1.1 - first.end > 0.5);
    m.segments = vec![first, seg(1, 1, 1.1, "Two"), seg(2, 1, 3.7, "Three")];
    assert_eq!(learnable_speech(&m, sid(1)), [(0.0, 3.1), (3.7, 5.7)]);
    assert_eq!(speaker_runs(&m, sid(1), false), [(0.0, 5.7)]);
}

/// The analysis knows voices the transcript has no words for, and stretches
/// whose words have a gap.
#[test]
fn voices_learn_from_saved_clean_speech() {
    let mut m = meeting(
        "m-0000a2",
        1,
        vec![Speaker::new(sid(1), "t0"), Speaker::new(sid(2), "t0")],
    );
    // Speaker 2 talks at 2-4 s inside speaker 1's only segment there.
    let mut around = seg(0, 1, 0.0, "Before and after");
    around.end = 6.0;
    m.segments = vec![around, seg(1, 1, 10.0, "One"), seg(2, 1, 13.0, "stretch")];
    m.speakers[0].clean_speech = vec![[0.0, 2.0], [4.0, 6.0], [10.0, 15.0]];
    m.speakers[1].clean_speech = vec![[2.0, 4.0]];
    let mine = [(0.0, 2.0), (4.0, 6.0), (10.0, 15.0)];
    assert_eq!(learnable_speech(&m, sid(1)), mine);
    // Music on hold has no words. A late first word keeps its whole stretch,
    // and is all there is on a track taken as one voice.
    let mut held = m.clone();
    held.speakers[1]
        .clean_speech
        .extend([[20.0, 24.0], [30.0, 70.0]]);
    held.speakers.push(Speaker::new(sid(3), "t1"));
    held.segments.push(seg(3, 2, 22.2, "Late"));
    let mut alone = seg(4, 3, 2.2, "Late");
    alone.track = "t1".into();
    held.segments.push(alone);
    assert_eq!(learnable_speech(&held, sid(2)), [(20.0, 24.0)]);
    assert_eq!(learnable_speech(&held, sid(3)), [(2.2, 4.2)]);
    // A line of someone else inside the stretch, or one with two voices.
    for (speaker, overlap) in [(2, vec![]), (1, vec![[12.5, 12.8]])] {
        let mut line = seg(3, speaker, 12.0, "Someone else");
        line.end = 13.0;
        line.speech_overlap = overlap;
        m.segments.push(line);
        let cut = [(0.0, 2.0), (4.0, 6.0), (10.0, 12.0), (13.0, 15.0)];
        assert_eq!(learnable_speech(&m, sid(1)), cut);
        m.segments.pop();
    }
    // With the track analysed, no clean speech means nothing to learn.
    m.speakers[0].clean_speech.clear();
    assert!(learnable_speech(&m, sid(1)).is_empty());
}

fn meeting(id: &str, day: u32, speakers: Vec<Speaker>) -> Meeting {
    let started = DateTime::parse_from_rfc3339(&format!("2026-11-{day:02}T10:00:00Z")).unwrap();
    let mut m = Meeting::new(mid(id), Source::Import, started);
    m.title = Some(format!("Sync {day}"));
    m.duration_s = 60.0;
    m.processing.status = ProcessingStatus::Done;
    m.segments = speakers
        .iter()
        .enumerate()
        .map(|(i, s)| {
            seg(
                i as u32,
                s.id.number(),
                i as f64 * 5.0,
                &format!("words of speaker {}", s.id),
            )
        })
        .collect();
    m.speakers = speakers;
    m
}

fn confirmed_print(person: &PersonId, v: &[f32], start: f64) -> Voiceprint {
    let mut vp = new_voiceprint(
        person,
        MODEL,
        &meeting(MC, 1, Vec::new()),
        v,
        start,
        start + 2.0,
        VoiceprintKind::Hint,
        Strength::Confirmed,
    );
    vp.source.meeting_id = None;
    vp
}

pub(super) fn kept_enrollment(lib: &Library, person: &PersonId, bytes: &[u8]) -> String {
    let sha = schema::sha256_hex(bytes);
    let name = format!("{sha}.wav");
    let enrollment = lib.person_dir(person).join(ENROLLMENT_DIR);
    fs::create_dir_all(&enrollment).unwrap();
    fs::write(enrollment.join(&name), bytes).unwrap();
    let mut print = confirmed_print(person, &basis(0), 12.0);
    print.source.kind = VoiceprintKind::Enrollment;
    print.id = print.source.id_for(
        person,
        MODEL,
        schema::VoiceprintOrigin::Recording { sha256: &sha },
    );
    print.source.sha256 = Some(sha);
    lib.write(|tx| tx.upsert_voiceprints(person, vec![print]))
        .unwrap();
    name
}

/// A library holding `people` (with optional voices) and `meetings`, indexed.
fn setup(people: Vec<(Person, Vec<Vec<f32>>)>, meetings: Vec<Meeting>) -> (TempDir, Library) {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    lib.write(|tx| {
        for (p, voices) in &people {
            tx.save_person(p)?;
            if !voices.is_empty() {
                let prints = voices
                    .iter()
                    .enumerate()
                    .map(|(i, v)| confirmed_print(&p.id, v, i as f64 * 3.0))
                    .collect();
                tx.upsert_voiceprints(&p.id, prints)?;
            }
        }
        for m in &meetings {
            tx.create_meeting_dir(m)?;
            tx.save_meeting(m)?;
        }
        Index::rebuild(tx)?;
        Ok(())
    })
    .unwrap();
    (tmp, lib)
}

fn thresholds() -> Thresholds {
    Thresholds {
        auto_name: Some(0.8),
        suggest: Some(0.5),
        margin: Some(0.1),
        merge: None,
        auto_merge: None,
    }
}

#[test]
fn identity_checks_revisit_old_and_new_names_without_changing_them() {
    let ana = pid(ANA);
    let mut me = Person::new(ana.clone(), "");
    me.is_self = true;
    let (_tmp, lib) = setup(
        vec![(me, vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(0)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(1)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(1)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(1)))]),
            meeting(ME, 6, vec![spk(1, Some(basis(1)))]),
        ],
    );
    let name = |meeting: &str, name: &str| {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(meeting), sid(1), name, vec![], MODEL)
        })
        .unwrap()
    };
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let check = || identity_checks(&lib, Some(&ana), &config).unwrap();
    name(MA, ANA);
    assert_eq!(check().compared, 0, "a speaker cannot corroborate itself");
    name(MB, ANA);
    assert_eq!(check().compared, 0, "one reference does not suffice");
    name(MC, ANA);
    assert_eq!(check().compared, 0, "two references do not suffice");
    name(MD, ANA);
    let results = check();
    assert_eq!(results.compared, 4);
    assert_eq!(results.alerts.len(), 1);
    assert!(results.alerts.iter().all(|alert| alert.person_name == "Me"));
    let historical = results.alerts[0].decision.clone();
    assert_eq!(historical.meeting_id, mid(MA));
    let keep = || lib.write(|tx| keep_identification(tx, &historical, &config));
    keep().unwrap();
    keep().unwrap();
    assert!(check().alerts.is_empty());
    assert!(check().groups.is_empty());
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 4);

    name(ME, ANA);
    let results = check();
    assert_eq!(results.compared, 5);
    assert_eq!(results.alerts.len(), 1);
    assert_eq!(results.alerts[0].decision.meeting_id, mid(MA));
    assert_ne!(results.alerts[0].decision.revision, historical.revision);
    assert!(
        keep().is_err(),
        "a decision cannot acknowledge new evidence"
    );
    for id in [MA, MB, MC, MD, ME] {
        let meeting = lib.load_meeting(&mid(id)).unwrap();
        let speaker = meeting.speaker(sid(1)).unwrap();
        assert_eq!(speaker.assignment, Assignment::Confirmed);
        assert_eq!(speaker.person_id.as_ref(), Some(&ana));
    }

    name(MA, "Bia Example");
    assert!(check().alerts.is_empty());
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 4);
    with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).unwrap();
    assert!(!lib.person_dir(&ana).join("identity-checks.json").exists());
    assert_eq!(check().compared, 0);
}

#[test]
fn identity_checks_count_each_confirmed_recording_once() {
    let ana = pid(ANA);
    let mut current = meeting(MA, 2, vec![spk(1, Some(basis(0)))]);
    current.speakers[0].assignment = Assignment::Confirmed;
    current.speakers[0].person_id = Some(ana.clone());
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![current],
    );
    let print = |origin, start, direction| {
        new_voiceprint(
            &ana,
            MODEL,
            &meeting(origin, 3, vec![]),
            &basis(direction),
            start,
            start + 1.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        )
    };
    let mut same_recording = print(MB, 1.0, 0);
    same_recording.source.sha256 = Some("b".repeat(64));
    let mut reimport = print(ME, 0.0, 0);
    reimport
        .source
        .sha256
        .clone_from(&same_recording.source.sha256);
    let mut weak = print("m-0000f5", 0.0, 0);
    weak.strength = Strength::Weak;
    let mut other_model = print("m-0000f6", 0.0, 0);
    other_model.model = "other-model".into();
    let wrong_dimension = new_voiceprint(
        &ana,
        MODEL,
        &meeting("m-0000f7", 3, vec![]),
        &[1.0, 0.0],
        0.0,
        1.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    let prints = vec![
        print(MB, 0.0, 0),
        same_recording,
        reimport,
        print(MC, 0.0, 1),
        print(MA, 0.0, 1),
        weak,
        other_model,
        wrong_dimension,
    ];
    lib.write(|tx| tx.upsert_voiceprints(&ana, prints)).unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let check = || identity_checks(&lib, None, &config).unwrap();
    assert_eq!(check().compared, 0, "only two independent recordings");

    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![print(MD, 0.0, 1)]))
        .unwrap();
    let checks = check();
    assert_eq!(checks.compared, 1);
    assert_eq!(checks.alerts.len(), 1);
    assert_eq!(checks.alerts[0].decision.meeting_id, mid(MA));
    assert!(checks.alerts[0].score.abs() < f32::EPSILON);
    assert_eq!(checks.alerts[0].reference_recordings, 3);
    assert_eq!(checks.alerts[0].recordings_below_floor, 2);

    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![print("m-0000f8", 0.0, 0)]))
        .unwrap();
    assert_eq!(check().compared, 1);
    assert!(check().alerts.is_empty(), "ties do not flag a name");
}

#[test]
fn identity_checks_apply_minimum_speech_and_group_distinct_meetings_by_person_id() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let confirmed = |id, voice, talk_s, person: &PersonId| {
        let mut speaker = spk(id, Some(voice));
        speaker.assignment = Assignment::Confirmed;
        speaker.person_id = Some(person.clone());
        speaker.talk_s = talk_s;
        speaker
    };
    let moderate = basis(0)
        .into_iter()
        .zip(basis(1))
        .map(|(a, b)| 3.0 * a + 4.0 * b)
        .collect();
    let mut unnamed = spk(5, None);
    unnamed.talk_s = 3.0;
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Ana Example"), vec![]),
        ],
        vec![
            meeting(
                MA,
                2,
                vec![
                    confirmed(1, basis(1), 2.99, &ana),
                    confirmed(2, basis(1), 3.0, &ana),
                    confirmed(3, basis(1), 4.0, &ana),
                    confirmed(4, basis(1), 7.0, &bia),
                    unnamed,
                ],
            ),
            meeting(
                MB,
                3,
                vec![
                    confirmed(1, basis(1), 6.0, &ana),
                    confirmed(2, moderate, 3.0, &ana),
                ],
            ),
        ],
    );
    lib.write(|tx| {
        for (person, direction) in [(&ana, 0), (&bia, 2)] {
            let prints = [MC, MD, ME]
                .into_iter()
                .map(|id| {
                    new_voiceprint(
                        person,
                        MODEL,
                        &meeting(id, 4, vec![]),
                        &basis(direction),
                        0.0,
                        3.0,
                        VoiceprintKind::Confirmation,
                        Strength::Confirmed,
                    )
                })
                .collect();
            tx.upsert_voiceprints(person, prints)?;
        }
        Ok(())
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, None, &config).unwrap();
    assert_eq!(checks.compared, 5);
    assert_eq!(checks.alerts.len(), 4, "only strong mismatches alert");
    assert_eq!(checks.alerts[0].talk_s, 3.0);
    assert_eq!(checks.alerts[0].decision.speaker_id, sid(2));
    assert_eq!(
        checks.groups.len(),
        2,
        "equal names still have distinct IDs"
    );
    assert_eq!(checks.groups[0].person_id, ana);
    assert_eq!(checks.groups[0].meeting_count, 2);
    assert_eq!(checks.groups[0].alert_indices, [0, 1, 3]);
    assert_eq!(checks.groups[1].person_id, bia);
    assert_eq!(checks.groups[1].meeting_count, 1);
    assert_eq!(checks.groups[1].alert_indices, [2]);
    assert_eq!(
        review_count(&lib, &config).unwrap(),
        3,
        "two confirmed-name groups and one unnamed voice"
    );

    let decision = &checks.alerts[0].decision;
    config.set_review_min_speech_s(3.01).unwrap();
    let checks = identity_checks(&lib, None, &config).unwrap();
    assert_eq!(checks.alerts.len(), 3);
    assert_eq!(
        review_count(&lib, &config).unwrap(),
        2,
        "the unnamed voice is now too short"
    );
    assert!(
        lib.write(|tx| keep_identification(tx, decision, &config))
            .is_err()
    );

    config.set_review_min_speech_s(6.01).unwrap();
    assert_eq!(
        review_count(&lib, &config).unwrap(),
        1,
        "only one person's group remains"
    );

    // The moderate score is 0.6, so it only alerts when the floor exceeds it.
    config.set_review_min_speech_s(3.0).unwrap();
    config.identity_checks.similarity_floor = 0.6;
    let checks = identity_checks(&lib, None, &config).unwrap();
    assert_eq!(checks.alerts.len(), 4);
    config.identity_checks.similarity_floor = 0.7;
    let checks = identity_checks(&lib, None, &config).unwrap();
    assert_eq!(checks.alerts.len(), 5);
    assert_eq!(checks.alerts[4].decision.speaker_id, sid(2));
}

#[test]
fn indexed_checks_report_unreadable_pending_meetings_without_voice_profiles() {
    let m = meeting(MA, 1, vec![spk(1, None)]);
    let (_tmp, lib) = setup(Vec::new(), vec![m.clone()]);
    lib.write(|tx| tx.mark_meetings([&m.id])).unwrap();
    fs::write(
        lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_JSON),
        b"{",
    )
    .unwrap();
    let checks = identity_checks_indexed(&lib, None, &Config::default()).unwrap();
    assert_eq!(checks.unreadable_meetings, 1);
}

#[test]
fn review_checks_replace_pending_reassignments_and_reanalysis_with_canonical_evidence() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let confirmed = |id, person: &PersonId, direction| {
        let mut speaker = spk(id, Some(basis(direction)));
        speaker.assignment = Assignment::Confirmed;
        speaker.person_id = Some(person.clone());
        speaker
    };
    let a = meeting(MA, 1, vec![confirmed(1, &ana, 1)]);
    let b = meeting(MB, 2, Vec::new());
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![a.clone(), b.clone()],
    );
    lib.write(|tx| {
        for (person, direction) in [(&ana, 0), (&bia, 1)] {
            let prints = [MC, MD, ME]
                .into_iter()
                .map(|reference| {
                    new_voiceprint(
                        person,
                        MODEL,
                        &meeting(reference, 3, Vec::new()),
                        &basis(direction),
                        1.0,
                        5.0,
                        VoiceprintKind::Confirmation,
                        Strength::Confirmed,
                    )
                })
                .collect();
            tx.upsert_voiceprints(person, prints)?;
        }
        Ok(())
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let detail = || {
        let work = review_work(&lib, &config).unwrap();
        assert_eq!(review_count(&lib, &config).unwrap(), work.decision_count());
        work.identity_checks.unwrap()
    };
    assert_eq!(detail().alerts[0].decision.person_id, ana);
    // An identity check is a Review decision, not a voice to name.
    assert!(review_count(&lib, &config).unwrap() > 0);
    assert_eq!(voices_needing_names(&lib, &config).unwrap(), 0);

    let mut reassigned = a;
    reassigned.speakers[0].person_id = Some(bia.clone());
    lib.write(|tx| tx.save_meeting(&reassigned)).unwrap();
    assert!(
        detail().alerts.is_empty(),
        "the newly assigned voice matches its own references"
    );

    let mut reanalyzed = b;
    reanalyzed.speaker_namespace = "synthetic-reanalysis".into();
    reanalyzed.speakers.push(confirmed(1, &bia, 2));
    reanalyzed
        .segments
        .push(seg(1, 1, 8.0, "Synthetic new speaker clip"));
    reanalyzed.recording = Some(schema::Recording {
        state: RecordingState::Available,
        handling: schema::Handling::Copy,
        path: "audio.m4a".into(),
        original_path: None,
        sha256: "bc".repeat(32),
        bytes: 1,
        source_sha256: None,
        sources: Vec::new(),
        retention_override: None,
        delete_after: None,
    });
    lib.write(|tx| tx.save_meeting(&reanalyzed)).unwrap();
    let pending = Index::pending_review_meetings(lib.root()).unwrap();
    assert_eq!(pending, BTreeSet::from([mid(MA), mid(MB)]));
    let index = Index::open_unmigrated(lib.root()).unwrap();
    assert_eq!(
        index
            .identity_check_evidence(&BTreeSet::new())
            .unwrap()
            .len(),
        1
    );
    let checks = detail();
    assert_eq!(checks, identity_checks(&lib, None, &config).unwrap());
    assert_eq!(checks.groups[0].person_id, bia);
    assert_eq!(checks.alerts.len(), 1);
    let alert = &checks.alerts[0];
    assert_eq!(alert.decision.meeting_id, mid(MB));
    assert_eq!(alert.decision.person_id, bia);
    let sample = alert.occurrence_sample.as_ref().unwrap();
    assert_eq!(sample.speaker_namespace, reanalyzed.speaker_namespace);
    assert_eq!(sample.start, 8.0);
}

#[test]
fn unconfirm_speaker_clears_confirmation_drops_samples_reresolves_and_replays() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let mut near_bia: Vec<f32> = basis(1)
        .into_iter()
        .zip(basis(2))
        .map(|(a, b)| 3.0 * a + 4.0 * b)
        .collect();
    identity::l2_normalize(&mut near_bia);
    let mut m1 = meeting(
        MA,
        2,
        vec![
            spk(1, Some(near_bia.clone())),
            spk(2, Some(near_bia.clone())),
        ],
    );
    m1.speakers[0].assignment = Assignment::Confirmed;
    m1.speakers[0].person_id = Some(ana.clone());
    m1.speakers[1].assignment = Assignment::Confirmed;
    m1.speakers[1].person_id = Some(ana.clone());
    m1.speaker_groups = vec![schema::SpeakerGroup::new(
        sid(1),
        [sid(2)],
        schema::GroupOrigin::User,
    )];
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![m1],
    );
    // Ana has samples from MA S1/S2 plus 3 reference meetings of basis(0).
    // Bia has 2 confirmed samples of basis(1) so re-resolving suggests Bia.
    lib.write(|tx| {
        let mut ana_prints: Vec<_> = [MC, MD, ME]
            .into_iter()
            .map(|id| {
                new_voiceprint(
                    &ana,
                    MODEL,
                    &meeting(id, 4, vec![]),
                    &basis(0),
                    0.0,
                    3.0,
                    VoiceprintKind::Confirmation,
                    Strength::Confirmed,
                )
            })
            .collect();
        let m_ref = lib.load_meeting(&mid(MA))?;
        for turn in &m_ref.segments {
            let mut vp = new_voiceprint(
                &ana,
                MODEL,
                &m_ref,
                &basis(1),
                turn.start,
                turn.end,
                VoiceprintKind::Confirmation,
                Strength::Confirmed,
            );
            vp.source.set_speaker(&m_ref, turn.speaker.unwrap());
            ana_prints.push(vp);
        }
        tx.upsert_voiceprints(&ana, ana_prints)?;
        let bia_prints: Vec<_> = [MC, MD]
            .into_iter()
            .map(|id| {
                new_voiceprint(
                    &bia,
                    MODEL,
                    &meeting(id, 4, vec![]),
                    &basis(1),
                    0.0,
                    3.0,
                    VoiceprintKind::Confirmation,
                    Strength::Confirmed,
                )
            })
            .collect();
        tx.upsert_voiceprints(&bia, bia_prints)?;
        Ok(())
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let thresholds = Thresholds {
        suggest: Some(0.5),
        auto_name: Some(0.95),
        margin: Some(0.1),
        merge: None,
        auto_merge: None,
    };

    // Keep the alert first so we verify unconfirm clears identity-checks.json too.
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(checks.alerts.len(), 1);
    let decision = checks.alerts[0].decision.clone();
    lib.write(|tx| keep_identification(tx, &decision, &config))
        .unwrap();
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .len(),
        1
    );

    // Mismatched expected person is refused.
    let wrong_expected = with_index(&lib, |tx, index| {
        unconfirm_speaker(
            tx,
            index,
            &mid(MA),
            sid(1),
            Some(BIA),
            MODEL,
            Some(&thresholds),
        )
    });
    assert!(wrong_expected.is_err());

    // Unconfirm inside record_review_edit.
    let (outcome, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            unconfirm_speaker(
                tx,
                index,
                &mid(MA),
                sid(1),
                Some(ANA),
                MODEL,
                Some(&thresholds),
            )
        })
    })
    .unwrap();
    assert_eq!(outcome.previous_person_id, ana);
    assert_eq!(outcome.samples_removed, 2);
    assert_eq!(outcome.after.assignment, Assignment::Suggested);
    assert_eq!(outcome.after.person_id, Some(bia.clone()));

    let updated = lib.load_meeting(&mid(MA)).unwrap();
    assert!(check_overlay(&updated, None).is_ok());
    let s1 = updated.speaker(sid(1)).unwrap();
    assert_eq!(s1.assignment, Assignment::Suggested);
    assert!(s1.rejected_person_ids.contains(&ana));
    assert!(s1.live_speaker_override);
    let s2 = updated.speaker(sid(2)).unwrap();
    assert_eq!(s2.assignment, Assignment::None);
    assert!(s2.rejected_person_ids.contains(&ana));
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 3);
    assert!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .is_empty(),
        "kept check entry cleared on unconfirm"
    );

    // Undo restores confirmation, samples, and kept check; Redo unconfirms again.
    let mut edit = edit.expect("undo receipt captured");
    edit.replay(&lib, false).unwrap();
    let restored = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(
        restored.speaker(sid(1)).unwrap().assignment,
        Assignment::Confirmed
    );
    assert_eq!(
        restored.speaker(sid(1)).unwrap().person_id,
        Some(ana.clone())
    );
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 5);
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .len(),
        1
    );

    edit.replay(&lib, true).unwrap();
    let redone = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(
        redone.speaker(sid(1)).unwrap().assignment,
        Assignment::Suggested
    );
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 3);
}

#[test]
fn keep_reopen_undo_and_closer_person_reopening() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(checks.alerts.len(), 1);
    assert!(checks.alerts[0].closer_person.is_none());
    let decision = checks.alerts[0].decision.clone();

    // Keep with Undo/Redo support.
    let ((), edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            keep_identification(tx, &decision, &config)
        })
    })
    .unwrap();
    let after_keep = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert!(after_keep.alerts.is_empty());
    assert_eq!(after_keep.kept.len(), 1);
    assert_eq!(after_keep.kept[0].decision, decision);

    let mut edit = edit.expect("keep_identification produces undo receipt");
    edit.replay(&lib, false).unwrap();
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .len(),
        1
    );
    assert!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .is_empty()
    );

    edit.replay(&lib, true).unwrap();
    assert!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .is_empty()
    );
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .len(),
        1
    );

    // Explicit reopen clears the kept decision and is also undoable.
    let (removed, reopen_edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            reopen_identification(tx, &ana, Some(&mid(MA)), Some(sid(1)), MODEL)
        })
    })
    .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .len(),
        1
    );
    let mut reopen_edit = reopen_edit.expect("reopen produces undo receipt");
    reopen_edit.replay(&lib, false).unwrap();
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .len(),
        1
    );

    // Learning Bia's voice (matching MA's basis(1)) automatically reopens the kept alert!
    lib.write(|tx| {
        let bia_prints: Vec<_> = [MC, MD]
            .into_iter()
            .map(|id| {
                new_voiceprint(
                    &bia,
                    MODEL,
                    &meeting(id, 6, vec![]),
                    &basis(1),
                    0.0,
                    3.0,
                    VoiceprintKind::Confirmation,
                    Strength::Confirmed,
                )
            })
            .collect();
        tx.upsert_voiceprints(&bia, bia_prints)
    })
    .unwrap();
    let reopened = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(reopened.alerts.len(), 1);
    assert!(reopened.kept.is_empty());
    let closer = reopened.alerts[0]
        .closer_person
        .as_ref()
        .expect("closer person detected");
    assert_eq!(closer.person_id, bia);
    assert_eq!(closer.person_name, "Bia Example");
    assert!((closer.score - 1.0).abs() < 1e-5);
}

#[test]
fn identity_checks_flag_strong_closer_person_with_fewer_than_three_self_references() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    lib.write(|tx| {
        let bia_prints: Vec<_> = [MC, MD]
            .into_iter()
            .map(|id| {
                new_voiceprint(
                    &bia,
                    MODEL,
                    &meeting(id, 4, vec![]),
                    &basis(1),
                    0.0,
                    3.0,
                    VoiceprintKind::Confirmation,
                    Strength::Confirmed,
                )
            })
            .collect();
        tx.upsert_voiceprints(&bia, bia_prints)
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let direct = identity_checks(&lib, None, &config).unwrap();
    assert_eq!(direct.alerts.len(), 1);
    assert_eq!(direct.alerts[0].decision.meeting_id, mid(MA));
    assert_eq!(direct.alerts[0].reference_recordings, 1);
    assert_eq!(
        direct.alerts[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&bia)
    );
    let indexed = review_work(&lib, &config).unwrap().identity_checks.unwrap();
    assert_eq!(indexed, direct);
}

#[test]
fn sample_outliers_catch_bad_enrollment_and_corrupted_clip_and_remove_with_undo() {
    let ana = pid(ANA);
    let mut m1 = meeting(MA, 2, vec![spk(1, Some(basis(0)))]);
    m1.speakers[0].assignment = Assignment::Confirmed;
    m1.speakers[0].person_id = Some(ana.clone());
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![m1],
    );
    let enrollment = Voiceprint {
        id: "vp-bad-enrollment".into(),
        model: MODEL.into(),
        dim: basis(1).len(),
        vector_b64: schema::encode_vector(&basis(1)),
        source: VoiceprintSource {
            sha256: Some("ee".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 5.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    let m1_loaded = lib.load_meeting(&mid(MA)).unwrap();
    let mut bad_clip = new_voiceprint(
        &ana,
        MODEL,
        &m1_loaded,
        &basis(1),
        10.0,
        15.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    bad_clip.id = "vp-bad-clip".into();
    bad_clip.source.set_speaker(&m1_loaded, sid(1));
    lib.write(|tx| {
        let mut prints: Vec<_> = [MB, MC, MD]
            .into_iter()
            .map(|id| {
                new_voiceprint(
                    &ana,
                    MODEL,
                    &meeting(id, 4, vec![]),
                    &basis(0),
                    0.0,
                    3.0,
                    VoiceprintKind::Confirmation,
                    Strength::Confirmed,
                )
            })
            .collect();
        prints.push(enrollment.clone());
        prints.push(bad_clip.clone());
        tx.upsert_voiceprints(&ana, prints)
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    let checks = identity_checks(&lib, None, &config).unwrap();
    assert!(
        checks.alerts.is_empty(),
        "MA centroid matches Ana so no speaker alert fires"
    );
    assert_eq!(checks.sample_outliers.len(), 2);
    assert_eq!(checks.groups.len(), 1);
    assert_eq!(checks.groups[0].person_id, ana);
    assert_eq!(checks.groups[0].sample_outlier_indices.len(), 2);
    assert_eq!(review_count(&lib, &config).unwrap(), 1);

    // Removing the bad enrollment sample works and supports Undo/Redo.
    let (removed, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            remove_voice_sample(tx, &ana, "vp-bad-enrollment")
        })
    })
    .unwrap();
    assert_eq!(removed.sample_id, "vp-bad-enrollment");
    assert_eq!(removed.kind, VoiceprintKind::Enrollment);
    assert_eq!(
        identity_checks(&lib, None, &config)
            .unwrap()
            .sample_outliers
            .len(),
        1
    );

    let mut edit = edit.expect("remove_voice_sample produces undo receipt");
    edit.replay(&lib, false).unwrap();
    assert_eq!(
        identity_checks(&lib, None, &config)
            .unwrap()
            .sample_outliers
            .len(),
        2
    );
    edit.replay(&lib, true).unwrap();
    assert_eq!(
        identity_checks(&lib, None, &config)
            .unwrap()
            .sample_outliers
            .len(),
        1
    );
}

fn md(lib: &Library, id: &str) -> String {
    let dir = lib.meeting_dir(&mid(id)).unwrap();
    fs::read_to_string(dir.join(paths::MEETING_MD)).unwrap()
}

/// `basis(0)` tilted towards `basis(1)`: second-best match for a voice near `basis(0)`.
fn tilted() -> Vec<f32> {
    let mut v: Vec<f32> = basis(0)
        .iter()
        .zip(basis(1))
        .map(|(a, b)| a + 0.8 * b)
        .collect();
    identity::l2_normalize(&mut v);
    v
}

/// Re-resolves every speaker of every `done` meeting from its centroid, as
/// the pipeline's library re-resolution does without caption replay: the
/// core pieces (`resolve_meeting`, `sync_weak_samples`) under one lock.
fn re_resolve_all(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<Vec<SpeakerChange>> {
    let lib = tx.library().clone();
    let people = load_person_samples(&lib, model)?;
    let mut all = Vec::new();
    for dir in lib.list_meeting_dirs()? {
        let mut meeting = lib.load_meeting_at(&dir)?;
        if meeting.processing.status != ProcessingStatus::Done {
            continue;
        }
        let before = meeting.clone();
        let roster = meeting.roster_person_ids(true);
        let changes = resolve_meeting(&mut meeting, model, &people, thresholds, Some(&roster))?;
        if meeting != before {
            save_and_index(tx, index, &mut meeting)?;
        }
        sync_weak_samples(tx, &meeting, &changes)?;
        all.extend(changes);
    }
    Ok(all)
}

#[test]
fn name_creates_person_and_requests_reevaluation() {
    let mut rng = Rng::new(7);
    let a = meeting(
        MA,
        10,
        vec![
            spk(1, Some(rng.voice(0, 0.03))),
            spk(2, Some(rng.voice(1, 0.03))),
        ],
    );
    let b = meeting(
        MB,
        11,
        vec![
            spk(1, Some(rng.voice(0, 0.03))),
            spk(2, Some(rng.voice(2, 0.03))),
        ],
    );
    let mut c = meeting(MC, 12, vec![spk(1, Some(rng.voice(0, 0.03)))]);
    c.processing.status = ProcessingStatus::Analyzed;
    let (_tmp, lib) = setup(Vec::new(), vec![a, b, c]);
    let t = thresholds();
    let job = crate::learning::job_id(MODEL);

    let sample = ConfirmationSample {
        vector: rng.voice(0, 0.03),
        start: 0.0,
        end: 2.0,
        namespace: None,
    };
    let out = with_index(&lib, |tx, idx| {
        name_speaker(
            tx,
            idx,
            &mid(MA),
            sid(1),
            "Ana Example",
            vec![sample],
            MODEL,
        )
    })
    .unwrap();
    assert!(out.created && out.voiceprint_added);
    assert_eq!(out.previous_person_id, None);
    let ana = out.person_id.clone();
    // Naming scans nothing: it records a reevaluation request, this
    // meeting first, and leaves the other speakers for the worker.
    assert_eq!(out.learning.job_id, job);
    assert_eq!(out.learning.generation, 1);
    assert_eq!(out.learning.source_meeting, Some(mid(MA)));
    let status = crate::learning::status(&lib, MODEL).unwrap().unwrap();
    assert_eq!(status.state, crate::queue::JobState::Queued);
    assert_eq!(status.source_meetings, vec![mid(MA)]);
    assert_eq!(
        lib.load_meeting(&mid(MB))
            .unwrap()
            .speaker(sid(1))
            .unwrap()
            .assignment,
        Assignment::None
    );

    let m = lib.load_meeting(&mid(MA)).unwrap();
    let s1 = m.speaker(sid(1)).unwrap();
    assert_eq!(s1.assignment, Assignment::Confirmed);
    assert_eq!(s1.person_id.as_ref(), Some(&ana));
    assert!(md(&lib, MA).contains("Ana Example"));
    let vps = lib.load_voiceprints(&ana).unwrap();
    assert_eq!(vps.embeddings.len(), 1);
    assert_eq!(vps.embeddings[0].source.kind, VoiceprintKind::Confirmation);
    assert_eq!(vps.embeddings[0].strength, Strength::Confirmed);

    // What the reevaluation's planner does to every `done` meeting.
    let changes = with_index(&lib, |tx, idx| re_resolve_all(tx, idx, MODEL, Some(&t))).unwrap();
    assert_eq!(changes.len(), 1, "{changes:?}");
    let b = lib.load_meeting(&mid(MB)).unwrap();
    let s1 = b.speaker(sid(1)).unwrap();
    assert_eq!(s1.assignment, Assignment::Auto);
    assert_eq!(s1.person_id.as_ref(), Some(&ana));
    assert_eq!(b.speaker(sid(2)).unwrap().assignment, Assignment::None);
    // The auto-name added one weak sample.
    let vps = lib.load_voiceprints(&ana).unwrap();
    assert_eq!(
        vps.embeddings
            .iter()
            .filter(|e| e.strength == Strength::Weak)
            .count(),
        1
    );
    // The analyzed meeting was not touched.
    let c = lib.load_meeting(&mid(MC)).unwrap();
    assert_eq!(c.speaker(sid(1)).unwrap().assignment, Assignment::None);

    let review = review_queue(&lib, None).unwrap();
    assert!(
        !review
            .iter()
            .any(|r| r.item.meeting_id == mid(MB) && r.item.speaker_id == sid(1))
    );

    // Optional manual confirmation still promotes the automatic name's weak sample.
    let out = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MB), sid(1), ana.as_str(), Vec::new(), MODEL)
    })
    .unwrap();
    assert!(!out.created);
    assert_eq!(out.promoted, 1);
    let vps = lib.load_voiceprints(&ana).unwrap();
    assert!(
        vps.embeddings
            .iter()
            .all(|e| e.strength == Strength::Confirmed)
    );
}

#[test]
fn samples_from_an_earlier_analysis_are_refused_under_the_lock() {
    let mut rng = Rng::new(7);
    let mut m = meeting(MA, 10, vec![spk(1, Some(rng.voice(0, 0.03)))]);
    m.speaker_namespace = "after-reanalysis".into();
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    let mut sample = |namespace: &str| ConfirmationSample {
        vector: rng.voice(0, 0.03),
        start: 0.0,
        end: 2.0,
        namespace: Some(namespace.into()),
    };
    let stale = vec![sample("before-reanalysis")];
    let err = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(1), "Ana Example", stale, MODEL)
    })
    .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(err.to_string().contains("reanalysed"), "{err}");
    // Nothing changed: no person, the speaker still unnamed.
    assert!(lib.list_people().unwrap().is_empty());
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.speaker(sid(1)).unwrap().assignment, Assignment::None);

    let current = vec![sample("after-reanalysis")];
    let out = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(1), "Ana Example", current, MODEL)
    })
    .unwrap();
    assert!(out.voiceprint_added);
}

#[test]
fn name_validation_and_no_voice() {
    let dup1 = Person::new(pid(ANA), "Dup Name");
    let dup2 = Person::new(pid(BIA), " dup name ");
    let m = meeting(MA, 10, vec![spk(1, None)]);
    let (_tmp, lib) = setup(vec![(dup1, Vec::new()), (dup2, Vec::new())], vec![m]);

    let err = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(1), "DUP NAME", Vec::new(), MODEL)
    })
    .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(err.to_string().contains(ANA) && err.to_string().contains(BIA));

    let err = with_index(&lib, |tx, idx| {
        name_speaker(
            tx,
            idx,
            &mid(MA),
            sid(1),
            "nobody@example.com",
            Vec::new(),
            MODEL,
        )
    })
    .unwrap_err();
    assert_eq!(err.code(), "not_found");

    let err = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(9), ANA, Vec::new(), MODEL)
    })
    .unwrap_err();
    assert_eq!(err.code(), "not_found");

    let out = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(1), ANA, Vec::new(), MODEL)
    })
    .unwrap();
    assert!(!out.voiceprint_added);
    assert!(
        !lib.person_dir(&pid(ANA))
            .join(paths::VOICEPRINTS_JSON)
            .exists()
    );
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.speaker(sid(1)).unwrap().assignment, Assignment::Confirmed);
}

#[test]
fn rejection_persists_through_rebuild_and_confirmed_is_kept() {
    let mut rng = Rng::new(11);
    let ana = Person::new(pid(ANA), "Ana Example");
    let bia = Person::new(pid(BIA), "Bia Sample");
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Suggested;
    s1.suggestion = Some(Suggestion {
        person_id: pid(ANA),
        score: 0.9,
    });
    // Confirmed as Bia although Ana scores higher: never changed.
    let mut s2 = spk(2, Some(rng.voice(0, 0.03)));
    s2.assignment = Assignment::Confirmed;
    s2.person_id = Some(pid(BIA));
    let m = meeting(MA, 10, vec![s1, s2]);
    let (_tmp, lib) = setup(
        vec![
            (ana, rng.voices(0, 3, 0.03)),
            (bia, vec![tilted(), tilted()]),
        ],
        vec![m],
    );

    let out = with_index(&lib, |tx, idx| {
        reject_suggestion(tx, idx, &mid(MA), sid(1), None, MODEL, None)
    })
    .unwrap();
    assert_eq!(out.rejected, pid(ANA));
    assert_eq!(out.after.assignment, Assignment::Suggested);
    assert_eq!(out.after.person_id, Some(pid(BIA)));

    // Rejecting the confirmed person is refused.
    let err = with_index(&lib, |tx, idx| {
        reject_suggestion(tx, idx, &mid(MA), sid(2), Some(BIA), MODEL, None)
    })
    .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    lib.write(|tx| Index::rebuild(tx)).unwrap();
    let review = review_queue(&lib, None).unwrap();
    let item = review.iter().find(|r| r.item.speaker_id == sid(1)).unwrap();
    assert_eq!(item.item.suggested_person_id, Some(pid(BIA)));
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(
        m.speaker(sid(1)).unwrap().rejected_person_ids,
        vec![pid(ANA)]
    );

    let changes = with_index(&lib, |tx, idx| re_resolve_all(tx, idx, MODEL, None)).unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    let m = lib.load_meeting(&mid(MA)).unwrap();
    let s2 = m.speaker(sid(2)).unwrap();
    assert_eq!(s2.assignment, Assignment::Confirmed);
    assert_eq!(s2.person_id, Some(pid(BIA)));

    // With thresholds the suggestion drops below `suggest`… still never Ana.
    let strict = Thresholds {
        auto_name: Some(0.99),
        suggest: Some(0.95),
        margin: None,
        merge: None,
        auto_merge: None,
    };
    let changes = with_index(&lib, |tx, idx| {
        re_resolve_all(tx, idx, MODEL, Some(&strict))
    })
    .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].after.assignment, Assignment::None);
    assert_eq!(changes[0].after.person_id, None);
}

fn write_hints(lib: &Library) -> std::path::PathBuf {
    let hints = serde_json::json!({
        "schema_version": 1,
        "meeting_id": MB,
        "people": [
            {"person_key": "ana@example.com", "person_id": ANA, "email": "ana@example.com",
             "samples": [{"start": 0.0, "end": 2.0}]},
            {"person_key": "ana example", "person_id": null, "name": "Ana Example", "email": null},
            {"person_key": "bia sample", "person_id": BIA, "name": "Bia Sample", "email": null}
        ],
        "speakers": [
            {"speaker": "S1", "majority_key": "ana example"},
            {"speaker": "S2", "majority_key": "bia sample"}
        ]
    });
    let (_, path) = write_hint_job(lib, "readable", &serde_json::to_vec(&hints).unwrap());
    path
}

fn write_hint_job(lib: &Library, key: &str, bytes: &[u8]) -> (crate::queue::JobId, PathBuf) {
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| queue.enqueue(tx, crate::queue::MANIFEST_KIND, key, serde_json::json!({})))
        .unwrap();
    queue.write_metadata(&job, HINTS_JSON, bytes).unwrap();
    let path = queue.job_dir(&job).join(HINTS_JSON);
    (job, path)
}

#[test]
fn r65_forget_voice_keeps_and_reports_hints_without_job() {
    let ana = Person::new(pid(ANA), "Ana Example");
    let (_tmp, lib) = setup(vec![(ana, Vec::new())], Vec::new());
    let id = "j-0123456789abcdef";
    let path = lib.root().join(paths::QUEUE_DIR).join(id).join(HINTS_JSON);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let notes = format!(r#"{{"unrelated_project":[{{"person_id":"{ANA}","note":"personal"}}]}}"#);
    fs::write(&path, &notes).unwrap();
    let out = with_index(&lib, |tx, idx| forget_voice(tx, idx, ANA)).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), notes);
    assert_eq!(out.hints_removed, 0);
    assert!(out.hints_unscrubbed.iter().any(|entry| entry.contains(id)));
    assert!(forgotten_since(&lib, ANA).unwrap().is_some());
}

#[test]
fn forget_voice_clears_centroids_and_hints() {
    let mut rng = Rng::new(3);
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails.push("Ana@Example.com".into());
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(ANA));
    let mut s2 = spk(2, Some(rng.voice(0, 0.03)));
    s2.assignment = Assignment::Suggested;
    s2.suggestion = Some(Suggestion {
        person_id: pid(ANA),
        score: 0.7,
    });
    let s3 = spk(3, Some(rng.voice(1, 0.03)));
    let (_tmp, lib) = setup(
        vec![(ana, rng.voices(0, 2, 0.03))],
        vec![meeting(MA, 10, vec![s1, s2, s3])],
    );
    let hints = write_hints(&lib);

    let out = with_index(&lib, |tx, idx| forget_voice(tx, idx, "ana@example.com")).unwrap();
    assert!(out.voiceprints_deleted && !out.person_deleted);
    assert_eq!(out.meetings_changed, vec![mid(MA)]);
    assert_eq!(out.hints_removed, 3);
    assert!(
        !lib.person_dir(&pid(ANA))
            .join(paths::VOICEPRINTS_JSON)
            .exists()
    );

    let m = lib.load_meeting(&mid(MA)).unwrap();
    let s1 = m.speaker(sid(1)).unwrap();
    assert!(s1.centroid.is_none());
    assert_eq!(s1.assignment, Assignment::Confirmed);
    let s2 = m.speaker(sid(2)).unwrap();
    assert_eq!(s2.assignment, Assignment::None);
    assert!(s2.suggestion.is_none() && s2.centroid.is_some());
    assert!(m.speaker(sid(3)).unwrap().centroid.is_some());

    let v: Value = fsutil::read_json(&hints).unwrap();
    assert_eq!(v["people"].as_array().unwrap().len(), 1);
    assert_eq!(v["people"][0]["person_id"], BIA);
    assert_eq!(v["speakers"].as_array().unwrap().len(), 1);
    assert_eq!(v["speakers"][0]["speaker"], "S2");
    assert_eq!(v["meeting_id"], MB);

    // Re-resolving cannot bring the forgotten voice back.
    with_index(&lib, |tx, idx| re_resolve_all(tx, idx, MODEL, None)).unwrap();
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert!(m.speaker(sid(1)).unwrap().centroid.is_none());
    assert!(
        !lib.person_dir(&pid(ANA))
            .join(paths::VOICEPRINTS_JSON)
            .exists()
    );
}

#[test]
fn forget_person_anonymises() {
    let mut rng = Rng::new(5);
    let ana = Person::new(pid(ANA), "Ana Example");
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(ANA));
    let mut s2 = spk(2, Some(rng.voice(1, 0.03)));
    s2.rejected_person_ids = vec![pid(ANA)];
    let mut m = meeting(MA, 10, vec![s1, s2]);
    m.participants.push(Participant {
        email: Some("ana@example.com".into()),
        person_id: Some(pid(ANA)),
        ..Participant::default()
    });
    m.review_notes.push(schema::ReviewNote {
        source: schema::ReviewSource::SpeakerIdentity,
        text: "Voice 1 sounds like Ana Example.".into(),
    });
    m.review_notes.push(schema::ReviewNote {
        source: schema::ReviewSource::Grouping,
        text: "Voice 1 and Voice 2 may be the same person.".into(),
    });
    let mut stale_only = meeting(MB, 11, vec![spk(1, None)]);
    stale_only.review_notes.push(schema::ReviewNote {
        source: schema::ReviewSource::SpeakerIdentity,
        text: "Voice 1 sounds like Ana Example.".into(),
    });
    stale_only.review_notes.push(schema::ReviewNote {
        source: schema::ReviewSource::Grouping,
        text: "Voice 1 and Voice 2 may be the same person.".into(),
    });
    let (_tmp, lib) = setup(vec![(ana, rng.voices(0, 2, 0.03))], vec![m, stale_only]);
    assert!(md(&lib, MA).contains("Ana Example"));
    let hints = write_hints(&lib);

    let out = with_index(&lib, |tx, idx| forget_person(tx, idx, "ana example")).unwrap();
    assert!(out.person_deleted && out.voiceprints_deleted);
    assert_eq!(out.speakers_changed, 2);
    assert!(!lib.person_dir(&pid(ANA)).exists());

    let m = lib.load_meeting(&mid(MA)).unwrap();
    let s1 = m.speaker(sid(1)).unwrap();
    assert_eq!(s1.assignment, Assignment::None);
    assert!(s1.person_id.is_none() && s1.centroid.is_none() && s1.suggestion.is_none());
    assert!(m.speaker(sid(2)).unwrap().rejected_person_ids.is_empty());
    assert!(m.participants[0].person_id.is_none());
    assert_eq!(m.review_notes.len(), 1);
    assert_eq!(m.review_notes[0].source, schema::ReviewSource::Grouping);
    let stale_after = lib.load_meeting(&mid(MB)).unwrap();
    assert_eq!(stale_after.review_notes.len(), 1);
    assert_eq!(
        stale_after.review_notes[0].source,
        schema::ReviewSource::Grouping
    );
    assert!(!md(&lib, MA).contains("Ana Example"));

    // The name-keyed hint entry (no person_id) is gone too.
    let v: Value = fsutil::read_json(&hints).unwrap();
    assert_eq!(v["people"].as_array().unwrap().len(), 1);

    let idx = Index::open_readonly(lib.root()).unwrap();
    let by_person = SearchQuery {
        person: Some(ANA.into()),
        ..SearchQuery::default()
    };
    assert!(idx.search_meetings(&by_person).unwrap().is_empty());

    // Same result after a rebuild from the files.
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    let idx = Index::open_readonly(lib.root()).unwrap();
    assert!(idx.search_meetings(&by_person).unwrap().is_empty());
}

#[test]
fn forget_person_clears_identity_conflict_lines_on_confirmed_speaker() {
    let mut rng = Rng::new(71);
    let ana = Person::new(pid(ANA), "Ana Example");
    let bia = Person::new(pid(BIA), "Bia Example");
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(BIA));
    // Speaker is confirmed as Bia, so guard_automatic_names does not touch it,
    // yet its identity_conflict.lines still names Ana.
    s1.identity_conflict = Some(IdentityConflict {
        candidate: Some(pid(BIA)),
        lines: vec![identity_conflict::NamedLine {
            segment_id: 1,
            person_id: pid(ANA),
            start: 0.0,
            end: 5.0,
            live_decision: None,
        }],
        rejected: false,
        unlinked_caption: None,
    });
    let m = meeting(MA, 10, vec![s1]);
    let (_tmp, lib) = setup(
        vec![(ana, rng.voices(0, 2, 0.03)), (bia, rng.voices(1, 2, 0.03))],
        vec![m],
    );
    let out = with_index(&lib, |tx, idx| forget_person(tx, idx, "ana example")).unwrap();
    assert!(out.person_deleted);
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let s1 = loaded.speaker(sid(1)).unwrap();
    assert_eq!(s1.person_id, Some(pid(BIA)));
    assert!(
        s1.identity_conflict.is_none(),
        "forgotten person ID must not survive in identity_conflict.lines"
    );
}

/// Cleanup class (forget): a hint file that cannot be read or is damaged
/// keeps the forget pending. Tombstones fence its hints while each
/// inaccessible job is reported and waits for retry.
#[test]
fn forget_reports_hint_files_it_could_not_scrub() {
    let mut rng = Rng::new(7);
    let ana = Person::new(pid(ANA), "Ana Example");
    let (_tmp, lib) = setup(
        vec![(ana, rng.voices(0, 2, 0.03))],
        vec![meeting(MA, 10, Vec::new())],
    );
    let readable = write_hints(&lib);
    let (torn_job, torn) = write_hint_job(&lib, "torn", b"{ torn");
    let (closed_job, closed_path) = write_hint_job(&lib, "closed", &fs::read(readable).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(
            closed_path.parent().unwrap(),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
    }
    #[cfg(windows)]
    let closed = {
        use std::os::windows::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&closed_path)
            .unwrap()
    };
    let out = with_index(&lib, |tx, idx| forget_voice(tx, idx, ANA));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(
            closed_path.parent().unwrap(),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    #[cfg(windows)]
    drop(closed);
    let out = out.unwrap();
    assert!(!out.voiceprints_deleted, "the forget is still pending");
    assert_eq!(out.hints_removed, 3, "the readable file was scrubbed");
    let mut expected = [
        format!("hints of job {torn_job}: schema"),
        format!("hints of job {closed_job}: io"),
    ];
    let mut reported = out.hints_unscrubbed.clone();
    reported.sort();
    expected.sort();
    assert_eq!(reported, expected);
    let target = crate::cleanup::Target::Voice(pid(ANA));
    let entry = crate::cleanup::pending_entry(lib.root(), &target)
        .unwrap()
        .unwrap();
    assert!(!entry.untouched);
    assert!(
        forgotten_since(&lib, ANA).unwrap().is_some(),
        "fenced by its tombstone"
    );

    // Readable again: forgetting again removes its entries.
    let again = with_index(&lib, |tx, idx| forget_voice(tx, idx, ANA)).unwrap();
    assert_eq!(
        again.hints_unscrubbed,
        [format!("hints of job {torn_job}: schema")]
    );
    assert_eq!(again.hints_removed, 3);
    fs::remove_file(torn).unwrap();
    let finished = with_index(&lib, |tx, idx| forget_voice(tx, idx, ANA)).unwrap();
    assert!(finished.voiceprints_deleted && finished.hints_unscrubbed.is_empty());
    assert!(
        crate::cleanup::pending_entry(lib.root(), &target)
            .unwrap()
            .is_none()
    );
}

#[test]
fn tags_show_in_index_search() {
    let (_tmp, lib) = setup(Vec::new(), vec![meeting(MA, 10, vec![spk(1, None)])]);
    let tags = with_index(&lib, |tx, idx| {
        tag(
            tx,
            idx,
            &mid(MA),
            &[
                " decision ".into(),
                "Sprint".into(),
                "sprint".into(),
                "".into(),
            ],
            &[],
        )
    })
    .unwrap();
    assert_eq!(tags, vec!["decision".to_owned(), "Sprint".to_owned()]);
    let by_tag = |t: &str| SearchQuery {
        tag: Some(t.into()),
        ..SearchQuery::default()
    };
    let idx = Index::open_readonly(lib.root()).unwrap();
    let hits = idx.search_meetings(&by_tag("decision")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].meeting_id, mid(MA));
    drop(idx);

    let tags = with_index(&lib, |tx, idx| {
        tag(tx, idx, &mid(MA), &[], &["DECISION".into()])
    })
    .unwrap();
    assert_eq!(tags, vec!["Sprint".to_owned()]);
    let idx = Index::open_readonly(lib.root()).unwrap();
    assert!(idx.search_meetings(&by_tag("decision")).unwrap().is_empty());
    assert!(md(&lib, MA).contains("Sprint"));
    drop(idx);

    // The removal is recorded and hides an enrichment tag of the same name.
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.tags_removed, vec!["DECISION".to_owned()]);
    lib.write(|tx| {
        let mut m = tx.library().load_meeting(&mid(MA))?;
        m.enrichment = Some(schema::Enrichment {
            provider: "test".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: schema::now(),
            stale: false,
            revision: String::new(),
            attribution_revision: String::new(),
            line_people: Default::default(),
            summary: String::new(),
            topics: Vec::new(),
            keywords: Vec::new(),
            tags: vec!["decision".into(), "roadmap".into()],
            decisions: Vec::new(),
            actions: Vec::new(),
            instructions: None,
            template_id: None,
            template_name: None,
        });
        tx.save_meeting(&m)
    })
    .unwrap();
    let tags = with_index(&lib, |tx, idx| tag(tx, idx, &mid(MA), &[], &[])).unwrap();
    assert_eq!(tags, vec!["Sprint".to_owned(), "roadmap".to_owned()]);

    // `tag +decision` clears the removal.
    let tags = with_index(&lib, |tx, idx| {
        tag(tx, idx, &mid(MA), &["Decision".into()], &[])
    })
    .unwrap();
    assert_eq!(
        tags,
        vec![
            "Sprint".to_owned(),
            "Decision".to_owned(),
            "roadmap".to_owned()
        ]
    );
    assert!(lib.load_meeting(&mid(MA)).unwrap().tags_removed.is_empty());
}

#[test]
fn pending_review_uses_current_candidates_before_grouping_and_counting() {
    let ana = pid(ANA);
    let mut first = meeting(MA, 1, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    first.speakers[0].assignment = Assignment::Confirmed;
    first.speakers[0].person_id = Some(ana.clone());
    let second = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![first.clone(), second],
    );
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    assert_eq!(voices_needing_names(&lib, &config).unwrap(), 2);

    // Publish without the index upsert. The new candidate recurs in MB.
    first.speakers[0].assignment = Assignment::None;
    first.speakers[0].person_id = None;
    first.speakers[1].assignment = Assignment::Confirmed;
    first.speakers[1].person_id = Some(ana);
    lib.write(|tx| tx.save_meeting(&first)).unwrap();
    let pending = Index::pending_review_state(lib.root()).unwrap();
    assert!(!pending.rebuild && pending.meetings.contains(&first.id));
    let queue = configured_review_queue(&lib, &config).unwrap();
    let keys: Vec<_> = queue
        .entries
        .iter()
        .map(|e| (e.item.meeting_id.clone(), e.item.speaker_id))
        .collect();
    assert_eq!(keys, [(mid(MB), sid(1)), (mid(MA), sid(1))]);
    assert_eq!(queue.groups.unwrap()[0].occurrences.len(), 2);
    assert_eq!(review_count(&lib, &config).unwrap(), 1);
    assert_eq!(voices_needing_names(&lib, &config).unwrap(), 1);
    assert_eq!(
        meeting_voice_review(&lib, &config, &first)
            .unwrap()
            .needs_names,
        [sid(1)]
    );
}

#[test]
fn review_queue_includes_sample_text() {
    let mut m = meeting(MA, 10, vec![spk(1, None), spk(2, None)]);
    m.segments = vec![
        seg(0, 1, 0.0, "first line"),
        seg(1, 2, 3.0, "other speaker"),
        seg(2, 1, 6.0, "second line"),
        seg(3, 1, 9.0, "third line"),
    ];
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    let review = review_queue(&lib, None).unwrap();
    assert_eq!(review.len(), 2);
    let s1 = review.iter().find(|r| r.item.speaker_id == sid(1)).unwrap();
    assert_eq!(s1.sample_text, vec!["first line", "second line"]);
    let json = serde_json::to_value(s1).unwrap();
    assert_eq!(json["speaker_id"], "S1");
    assert_eq!(json["sample_text"][1], "second line");
}

#[test]
fn review_separates_untranscribed_clusters_without_resolving_them() {
    let mut m = meeting(
        MA,
        10,
        vec![
            spk(1, None),
            spk(2, None),
            spk(3, None),
            spk(4, Some(basis(0))),
        ],
    );
    m.segments = vec![seg(0, 1, 0.0, "yes"), seg(1, 3, 1.0, "")];
    m.segments[0].end = 0.1;
    m.speakers[0].talk_s = 0.1;
    let original = m.clone();
    let (_tmp, lib) = setup(Vec::new(), vec![m.clone()]);
    let rows = review_queue(&lib, Some(1)).unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| !r.without_transcript && !r.too_short)
            .count(),
        1
    );
    assert_eq!(rows.iter().filter(|r| r.without_transcript).count(), 2);
    assert_eq!(rows.iter().filter(|r| r.too_short).count(), 1);
    assert_eq!(review_naming_count(&lib).unwrap(), 1);
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap(), original);

    // The index still lacks this word: only canonical evidence can classify it.
    m.segments
        .push(seg(2, 2, 4.0, "a word missed by the index"));
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let rows = review_queue(&lib, None).unwrap();
    assert!(
        !rows
            .iter()
            .find(|r| r.item.speaker_id == sid(2))
            .unwrap()
            .without_transcript
    );

    for status in [
        ProcessingStatus::Queued,
        ProcessingStatus::Analyzed,
        ProcessingStatus::Provisional,
        ProcessingStatus::Failed,
    ] {
        m.processing.status = status;
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert!(
            review_queue(&lib, None)
                .unwrap()
                .iter()
                .all(|r| !r.without_transcript)
        );
    }
    m.processing.status = ProcessingStatus::Done;
    m.speaker_namespace.push_str("-reanalysis");
    // A reused ID now settled/automatic in the canonical namespace is never
    // moved to quality, even while the index still describes its old identity.
    for assignment in [Assignment::Auto, Assignment::Confirmed] {
        m.speakers[3].assignment = assignment;
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        assert!(
            review_queue(&lib, None)
                .unwrap()
                .iter()
                .all(|r| !r.without_transcript)
        );
    }
    m.speakers[3].assignment = Assignment::None;
    m.speakers[3].talk_s = 123.0;
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let rows = review_queue(&lib, None).unwrap();
    let current = rows.iter().find(|r| r.item.speaker_id == sid(4)).unwrap();
    assert!(current.without_transcript);
    assert_eq!(current.item.talk_s, 123.0);
    m.speakers.retain(|s| s.id != sid(4));
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    assert!(
        review_queue(&lib, None)
            .unwrap()
            .iter()
            .all(|r| r.item.speaker_id != sid(4))
    );
    let dir = lib.list_meeting_dirs().unwrap().pop().unwrap();
    std::fs::write(dir.join(crate::paths::MEETING_JSON), b"not-json").unwrap();
    let rows = review_queue(&lib, None).unwrap();
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| !r.without_transcript && !r.too_short && r.sample_text_error.is_some())
    );
    assert_eq!(review_naming_count(&lib).unwrap(), rows.len());
}

#[test]
fn weak_samples_are_capped() {
    let mut vps = Voiceprints::empty(pid(ANA));
    let m = meeting(MA, 10, Vec::new());
    let prints: Vec<Voiceprint> = (0..MAX_WEAK + 3)
        .map(|i| {
            let mut v = vec![0.0; DIM];
            v[i % DIM] = 1.0;
            new_voiceprint(
                &pid(ANA),
                MODEL,
                &m,
                &v,
                i as f64,
                i as f64 + 1.0,
                VoiceprintKind::Auto,
                Strength::Weak,
            )
        })
        .collect();
    vps.upsert(prints);
    cap_voiceprints(&mut vps, MODEL).unwrap();
    assert_eq!(vps.embeddings.len(), MAX_WEAK);
}

#[test]
fn reconciled_weak_samples_keep_the_meeting_date_so_the_cap_stays_by_age() {
    let mut rng = Rng::new(5);
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Auto;
    s1.person_id = Some(pid(ANA));
    let a = meeting(MA, 1, vec![s1]);
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![a.clone()],
    );
    // Repairing a missing sample dates it by the meeting.
    lib.write(|tx| sync_weak_samples(tx, &a, &[])).unwrap();
    let vps = lib.load_voiceprints(&pid(ANA)).unwrap();
    assert_eq!(vps.embeddings.len(), 1);
    assert_eq!(vps.embeddings[0].created_at, a.started_at);
    let old_id = vps.embeddings[0].id.clone();

    // Newer weak samples fill the cap and evict it as the oldest.
    let b = meeting(MB, 2, Vec::new());
    lib.write(|tx| {
        let mut vps = tx.library().load_voiceprints(&pid(ANA))?;
        vps.upsert(
            (0..MAX_WEAK)
                .map(|i| {
                    new_voiceprint(
                        &pid(ANA),
                        MODEL,
                        &b,
                        &rng.voice(0, 0.03),
                        i as f64,
                        i as f64 + 1.0,
                        VoiceprintKind::Auto,
                        Strength::Weak,
                    )
                })
                .collect(),
        );
        cap_voiceprints(&mut vps, MODEL)?;
        tx.save_voiceprints(&vps)
    })
    .unwrap();
    let ids = |lib: &Library| -> BTreeSet<String> {
        let vps = lib.load_voiceprints(&pid(ANA)).unwrap();
        vps.embeddings.into_iter().map(|e| e.id).collect()
    };
    let capped = ids(&lib);
    assert_eq!(capped.len(), MAX_WEAK);
    assert!(!capped.contains(&old_id));

    // Reconciling again neither brings it back nor evicts a newer one.
    lib.write(|tx| sync_weak_samples(tx, &a, &[])).unwrap();
    assert_eq!(ids(&lib), capped);
}

#[test]
fn speaker_is_not_scored_against_its_own_auto_sample() {
    let mut rng = Rng::new(21);
    let ana = Person::new(pid(ANA), "Ana Example");
    let s1 = spk(1, Some(rng.voice(0, 0.05)));
    let raw = identity::cosine(&s1.centroid.as_ref().unwrap().vector().unwrap(), &basis(0));
    let (_tmp, lib) = setup(vec![(ana, vec![basis(0)])], vec![meeting(MA, 10, vec![s1])]);
    let loose = Thresholds {
        auto_name: Some(raw - 0.01),
        suggest: Some(0.5),
        margin: None,
        merge: None,
        auto_merge: None,
    };
    with_index(&lib, |tx, idx| re_resolve_all(tx, idx, MODEL, Some(&loose))).unwrap();
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.speaker(sid(1)).unwrap().assignment, Assignment::Auto);
    // The auto-name left a weak sample (the centroid itself) on Ana.
    let vps = lib.load_voiceprints(&pid(ANA)).unwrap();
    assert!(
        vps.embeddings
            .iter()
            .any(|e| e.source.kind == VoiceprintKind::Auto)
    );

    // Above the raw score, the speaker must not lift itself with its own sample.
    let strict = Thresholds {
        auto_name: Some(raw + 0.001),
        ..loose
    };
    with_index(&lib, |tx, idx| {
        re_resolve_all(tx, idx, MODEL, Some(&strict))
    })
    .unwrap();
    let m = lib.load_meeting(&mid(MA)).unwrap();
    let s = m.speaker(sid(1)).unwrap();
    assert_eq!(s.assignment, Assignment::Suggested);
    assert_eq!(s.suggestion.as_ref().unwrap().person_id, pid(ANA));
}

#[test]
fn forget_is_pending_on_an_unreadable_meeting_and_changes_nothing() {
    let mut rng = Rng::new(9);
    let ana = Person::new(pid(ANA), "Ana Example");
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(ANA));
    let (_tmp, lib) = setup(
        vec![(ana, rng.voices(0, 2, 0.03))],
        vec![meeting(MA, 10, vec![s1]), meeting(MB, 11, Vec::new())],
    );
    let bad = lib.meeting_dir(&mid(MB)).unwrap().join(paths::MEETING_JSON);
    fs::write(&bad, "{ not json").unwrap();

    // The meeting may name the person: the forget is pending on it, with
    // the one instruction, and nothing changes.
    let err = with_index(&lib, |tx, idx| forget_person(tx, idx, ANA)).unwrap_err();
    assert_eq!(err.code(), crate::cleanup::PENDING, "{err}");
    assert!(err.to_string().contains("is damaged"), "{err}");
    assert!(
        lib.person_dir(&pid(ANA))
            .join(paths::VOICEPRINTS_JSON)
            .exists()
    );
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.speaker(sid(1)).unwrap().person_id, Some(pid(ANA)));
    assert_eq!(forgotten_since(&lib, ANA).unwrap(), None);
    let target = crate::cleanup::Target::Person(pid(ANA));
    let entry = crate::cleanup::pending_entry(lib.root(), &target)
        .unwrap()
        .unwrap();
    assert_eq!(entry.items[0].path, bad);
    // Following the instruction lets Try again (the same forget) finish.
    fs::rename(&bad, _tmp.path().join("kept-meeting.json")).unwrap();
    let out = with_index(&lib, |tx, idx| forget_person(tx, idx, ANA)).unwrap();
    assert!(out.person_deleted);
    assert!(
        crate::cleanup::pending_entry(lib.root(), &target)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_forgotten_name_is_found_whatever_stands_around_its_words() {
    let mut bea = Person::new(pid(BIA), "Bea Invented");
    let long = ["Ab".repeat(30), "Cd".repeat(30)];
    bea.aliases = vec![
        long.join(" "),
        "Jean-Luc O'Exemple".into(),
        "One Two Three Four Five Six Seven Eight Nine".into(),
        "Sample, Mary-Ann".into(),
    ];
    let (_tmp, lib) = setup(vec![(bea, Vec::new())], Vec::new());
    let holds = |text: &str| ForgottenNames::read(&lib).unwrap().held_in(text);
    assert!(!holds("Bea Invented"), "nobody was forgotten yet");
    with_index(&lib, |tx, idx| forget_person(tx, idx, "Bea Invented")).unwrap();
    // As versions without the letter key left them.
    for old in ["ana exemple jr.", "@bea_acorn"] {
        let old = tombstone_path(lib.root(), old);
        fs::write(old, schema::now().to_rfc3339()).unwrap();
    }
    for text in [
        &format!("Bea{}Invented", " ".repeat(190)),
        // Signs do not count towards the length of a name.
        &long.join(&"-".repeat(90)),
        &format!("Bea{}Invented", "-".repeat(190)),
        // Too much to compare: as if it held one.
        &"x ".repeat(101),
        &"-".repeat(4_000),
        "@bea_acorn",
        "Juniper (@Bea_Acorn)!",
        "Mary Ann Sample",
        "Sample Mary Ann",
        "bea  invented",
        "Bea Invented's team",
        "Bea Invented\u{2019}s team",
        "Acorn/Bea Invented",
        "Acorn(Bea Invented)",
        "Bea-Invented\u{2014}CFO",
        "Invented, Bea",
        "Jean Luc O\u{2019}Exemple",
        "the one two three four five six seven eight nine plan",
        "projet d\u{2019}Ana Exemple Jr.",
    ] {
        assert!(holds(text), "{text}");
    }
    for text in [
        "Beatrice Invented",
        "Bea Inventedly",
        "Invented Labs",
        "Ana",
        "@bea",
        &format!("Bea{}Sample", "-".repeat(90)),
    ] {
        assert!(!holds(text), "{text}");
    }
}

#[test]
fn forget_person_deletes_unreadable_person_and_writes_tombstones() {
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails.push("Ana@Example.com".into());
    let (_tmp, lib) = setup(vec![(ana, Vec::new())], vec![meeting(MA, 10, Vec::new())]);
    let before = schema::now();
    with_index(&lib, |tx, idx| forget_person(tx, idx, "ana example")).unwrap();
    for key in [ANA, "ana@example.com", " Ana Example "] {
        let t = forgotten_since(&lib, key).unwrap().expect(key);
        assert!(t.timestamp() >= before.timestamp(), "{key}");
    }
    assert_eq!(forgotten_since(&lib, "someone else").unwrap(), None);

    // R15A-3: a person.md that is there but does not read holds the names
    // a queued hint may know the person by only. Forget by ID is pending
    // on it, changing nothing, until it reads again (it used to delete the
    // profile and report nothing pending, so no retry could find those
    // hints); restored, the forget goes through.
    let bia = Person::new(pid(BIA), "Bia Sample");
    lib.write(|tx| tx.save_person(&bia)).unwrap();
    let assigned = with_index(&lib, |tx, idx| {
        crate::manual_actions::create(
            tx,
            idx,
            crate::manual_actions::Create {
                text: "Bring the draft".into(),
                owner: Some(pid(BIA)),
                ..Default::default()
            },
        )
    })
    .unwrap();
    let md = lib.person_dir(&pid(BIA)).join(paths::PERSON_MD);
    let good = fs::read(&md).unwrap();
    fs::write(&md, "---\nnot: [valid\n").unwrap();
    // A new assignment requires a readable profile. Existing assignments
    // keep their IDs so unrelated actions can still be saved and indexed.
    let saved = fs::read(lib.root().join(paths::ACTIONS_JSON)).unwrap();
    assert!(
        with_index(&lib, |tx, idx| crate::manual_actions::create(
            tx,
            idx,
            crate::manual_actions::Create {
                text: "Confirm the venue".into(),
                owner: Some(pid(BIA)),
                ..Default::default()
            }
        ))
        .is_err()
    );
    assert_eq!(
        fs::read(lib.root().join(paths::ACTIONS_JSON)).unwrap(),
        saved
    );
    with_index(&lib, |tx, idx| {
        crate::manual_actions::create(
            tx,
            idx,
            crate::manual_actions::Create {
                text: "Confirm the venue".into(),
                ..Default::default()
            },
        )
    })
    .unwrap();
    assert_eq!(crate::manual_actions::load(&lib).unwrap().len(), 2);
    let refused = with_index(&lib, |tx, idx| forget_person(tx, idx, BIA)).unwrap_err();
    assert_eq!(refused.code(), crate::cleanup::PENDING, "{refused}");
    let entry =
        crate::cleanup::pending_entry(lib.root(), &crate::cleanup::Target::Person(pid(BIA)))
            .unwrap()
            .unwrap();
    assert_eq!(entry.items[0].path, md);
    assert_eq!(entry.identity.forget_action_ids, [assigned.id]);
    assert!(md.exists(), "nothing changed");
    assert_eq!(forgotten_since(&lib, BIA).unwrap(), None);
    fs::write(&md, good).unwrap();
    let out = with_index(&lib, |tx, idx| forget_person(tx, idx, BIA)).unwrap();
    assert!(out.person_deleted);
    assert!(!lib.person_dir(&pid(BIA)).exists());
    assert!(name_forgotten_since(&lib, "Bia Sample").unwrap().is_some());
    assert_eq!(
        crate::manual_actions::load(&lib).unwrap()[0].owner_person_id,
        None
    );
}

#[test]
fn forgotten_names_match_caption_spellings() {
    let mut ana = Person::new(pid(ANA), "Dária Solís");
    ana.aliases.push("Niko Example".into());
    let (_tmp, lib) = setup(vec![(ana, Vec::new())], vec![meeting(MA, 10, Vec::new())]);
    with_index(&lib, |tx, idx| forget_person(tx, idx, ANA)).unwrap();
    for name in [
        "Daria Solis",
        "Solis, Daria",
        "SOLÍS, Dária (External)",
        "Niko  Example (Guest)",
    ] {
        assert!(
            name_forgotten_since(&lib, name).unwrap().is_some(),
            "{name}"
        );
    }
    assert_eq!(name_forgotten_since(&lib, "Daria").unwrap(), None);
}

#[test]
fn confirming_one_auto_speaker_does_not_promote_another_speakers_sample() {
    let ana = Person::new(pid(ANA), "Ana Example");
    let m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(0)))]);
    let (_tmp, lib) = setup(vec![(ana, vec![basis(0)])], vec![m]);
    with_index(&lib, |tx, idx| {
        re_resolve_all(tx, idx, MODEL, Some(&thresholds()))
    })
    .unwrap();
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert!(m.speakers.iter().all(|s| s.assignment == Assignment::Auto));
    let second = weak_sample(&m, sid(2), &pid(ANA)).unwrap().unwrap().id;
    let out = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &m.id, sid(1), ANA, Vec::new(), MODEL)
    })
    .unwrap();
    assert_eq!(out.promoted, 1);
    assert_eq!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .iter()
            .find(|v| v.id == second)
            .unwrap()
            .strength,
        Strength::Weak
    );
    with_index(&lib, |tx, idx| {
        reject_suggestion(
            tx,
            idx,
            &m.id,
            sid(2),
            Some(ANA),
            MODEL,
            Some(&thresholds()),
        )
    })
    .unwrap();
    assert!(
        !lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .iter()
            .any(|v| v.id == second)
    );
}

#[test]
fn correcting_one_speaker_removes_only_its_samples_from_previous_person() {
    for assignment in [Assignment::Auto, Assignment::Confirmed] {
        let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
        for s in &mut m.speakers {
            s.assignment = assignment;
            s.person_id = Some(pid(ANA));
        }
        let (_tmp, lib) = setup(
            vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
            vec![m.clone()],
        );
        let mut prints = Vec::new();
        for speaker in [sid(1), sid(2)] {
            prints.push(weak_sample(&m, speaker, &pid(ANA)).unwrap().unwrap());
            let (start, end) = speaker_span(&m, speaker);
            for kind in [VoiceprintKind::Confirmation, VoiceprintKind::Captions] {
                prints.push(new_voiceprint(
                    &pid(ANA),
                    MODEL,
                    &m,
                    &basis(speaker.number() as usize - 1),
                    start,
                    end,
                    kind,
                    if kind == VoiceprintKind::Confirmation {
                        Strength::Confirmed
                    } else {
                        Strength::Weak
                    },
                ));
            }
        }
        let preserved: BTreeSet<_> = prints
            .iter()
            .filter(|p| p.source.start == 5.0)
            .map(|p| p.id.clone())
            .collect();
        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), prints))
            .unwrap();
        with_index(&lib, |tx, idx| {
            name_speaker(tx, idx, &m.id, sid(1), "Bia Example", Vec::new(), MODEL)
        })
        .unwrap();
        let remaining: BTreeSet<_> = lib
            .load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(remaining, preserved, "{assignment:?}");
    }
}

#[test]
fn caption_samples_cannot_self_match_and_rejection_removes_them() {
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    for s in &mut m.speakers {
        s.assignment = Assignment::Auto;
        s.person_id = Some(pid(ANA));
    }
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![m.clone()],
    );
    let prints = [0.0, 5.0]
        .into_iter()
        .map(|start| {
            new_voiceprint(
                &pid(ANA),
                MODEL,
                &m,
                &basis(0),
                start,
                start + 2.0,
                VoiceprintKind::Captions,
                Strength::Weak,
            )
        })
        .collect();
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), prints))
        .unwrap();
    let people = load_person_samples(&lib, MODEL).unwrap();
    assert!(people.for_meeting(&m.id).is_empty());
    assert_eq!(people.for_meeting(&mid(MB)).len(), 1);
    with_index(&lib, |tx, idx| {
        reject_suggestion(tx, idx, &m.id, sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    let prints = lib.load_voiceprints(&pid(ANA)).unwrap().embeddings;
    assert_eq!(prints.len(), 2); // other speaker's caption and reconciled auto sample
    assert!(prints.iter().all(|p| p.source.start == 5.0));
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    let job = queue.get(&crate::learning::job_id(MODEL)).unwrap();
    let recheck = crate::learning::ReidentifyInput::of(&job).unwrap();
    assert_eq!(recheck.requested, 1);
    assert_eq!(recheck.source_meetings, [m.id]);
}

#[test]
fn rejection_and_group_rejection_preserve_confirmed_reader_samples_while_excluding_matching() {
    // Direct rejection of an automatic name removes weak samples only, leaving
    // promoted Confirmed Captions & UiActivity samples stored while excluding
    // them from matching via `allows_voiceprint`.
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    m.speakers[0].assignment = Assignment::Auto;
    m.speakers[0].person_id = Some(pid(ANA));
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m.clone()],
    );
    let weak_auto = weak_sample(&m, sid(1), &pid(ANA)).unwrap().unwrap();
    let mut confirmed_caption = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m,
        &basis(0),
        0.0,
        1.0,
        VoiceprintKind::Captions,
        Strength::Confirmed,
    );
    confirmed_caption.source.set_speaker(&m, sid(1));
    let mut confirmed_activity = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m,
        &basis(0),
        1.0,
        2.0,
        VoiceprintKind::UiActivity,
        Strength::Confirmed,
    );
    confirmed_activity.source.set_speaker(&m, sid(1));
    let caption_id = confirmed_caption.id.clone();
    let activity_id = confirmed_activity.id.clone();
    let auto_id = weak_auto.id.clone();
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &pid(ANA),
            vec![weak_auto, confirmed_caption, confirmed_activity],
        )
    })
    .unwrap();
    // Positive control: before rejection, BOTH Confirmed reader samples load
    // for another meeting.
    assert_eq!(
        load_person_samples(&lib, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))[0]
            .confirmed
            .len(),
        2,
        "both caption and activity samples must be eligible before rejection"
    );

    with_index(&lib, |tx, idx| {
        reject_suggestion(tx, idx, &m.id, sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();

    let remaining: BTreeSet<String> = lib
        .load_voiceprints(&pid(ANA))
        .unwrap()
        .embeddings
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert!(!remaining.contains(&auto_id), "weak auto sample removed");
    assert!(
        remaining.contains(&caption_id),
        "confirmed caption sample preserved on rejection"
    );
    assert!(
        remaining.contains(&activity_id),
        "confirmed activity sample preserved on rejection"
    );
    // Excluded from matching for another meeting while rejected.
    assert!(
        load_person_samples(&lib, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty(),
        "rejected confirmed reader samples must not match other meetings"
    );

    // Same preservation when a grouped speaker's automatic name is cleared via
    // a grouped member's rejection (both through redirected `reject_suggestion`
    // and inherited member rejection in `sync_weak_samples`).
    let mut gm = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    gm.speakers[0].assignment = Assignment::Auto;
    gm.speakers[0].person_id = Some(pid(ANA));
    gm.speakers[0].talk_s = 20.0;
    let (_tmp2, lib2) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![gm.clone()],
    );
    let g_auto = weak_sample(&gm, sid(1), &pid(ANA)).unwrap().unwrap();
    let mut g_caption = new_voiceprint(
        &pid(ANA),
        MODEL,
        &gm,
        &basis(0),
        0.0,
        1.0,
        VoiceprintKind::Captions,
        Strength::Confirmed,
    );
    g_caption.source.set_speaker(&gm, sid(1));
    let mut g_activity = new_voiceprint(
        &pid(ANA),
        MODEL,
        &gm,
        &basis(0),
        1.0,
        2.0,
        VoiceprintKind::UiActivity,
        Strength::Confirmed,
    );
    g_activity.source.set_speaker(&gm, sid(1));
    let (g_auto_id, g_cap_id, g_act_id) = (
        g_auto.id.clone(),
        g_caption.id.clone(),
        g_activity.id.clone(),
    );
    lib2.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![g_auto, g_caption, g_activity]))
        .unwrap();
    assert_eq!(
        load_person_samples(&lib2, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))[0]
            .confirmed
            .len(),
        2,
        "both grouped caption and activity samples must be eligible before rejection"
    );
    with_index(&lib2, |tx, idx| {
        group_speakers(
            tx,
            idx,
            &gm.id,
            sid(1),
            &[sid(2)],
            GroupOrigin::User,
            &SpeakerFence::of(&gm),
            MODEL,
            None,
        )
    })
    .unwrap();
    // Inherited member rejection cleared via `guard_automatic_names` + `sync_weak_samples`.
    let mut inherited = lib2.load_meeting(&gm.id).unwrap();
    inherited
        .speaker_mut(sid(2))
        .unwrap()
        .rejected_person_ids
        .push(pid(ANA));
    let guard_changes = guard_automatic_names(&mut inherited);
    assert_eq!(guard_changes.len(), 1);
    assert_eq!(
        inherited.speaker(sid(1)).unwrap().assignment,
        Assignment::None
    );
    with_index(&lib2, |tx, idx| {
        sync_weak_samples(tx, &inherited, &guard_changes)?;
        save_and_index(tx, idx, &mut inherited)
    })
    .unwrap();
    let remaining2: BTreeSet<String> = lib2
        .load_voiceprints(&pid(ANA))
        .unwrap()
        .embeddings
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert!(!remaining2.contains(&g_auto_id));
    assert!(remaining2.contains(&g_cap_id));
    assert!(remaining2.contains(&g_act_id));
    assert!(
        load_person_samples(&lib2, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty()
    );

    // Counter-check: genuine contradictory line evidence DOES drop conflicting
    // confirmed reader samples when clearing the automatic name.
    let mut lm = meeting(MA, 10, vec![spk(1, Some(basis(0)))]);
    lm.speakers[0].assignment = Assignment::Auto;
    lm.speakers[0].person_id = Some(pid(ANA));
    let (_tmp3, lib3) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![lm.clone()],
    );
    let mut l_caption = new_voiceprint(
        &pid(ANA),
        MODEL,
        &lm,
        &basis(0),
        0.0,
        2.0,
        VoiceprintKind::Captions,
        Strength::Confirmed,
    );
    l_caption.source.set_speaker(&lm, sid(1));
    lib3.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![l_caption]))
        .unwrap();
    let line_fp = segment_fingerprint(&lm.segments[0]);
    with_index(&lib3, |tx, idx| {
        set_utterance_people(tx, idx, &lm.id, &[line_fp], Some(BIA), MODEL)
    })
    .unwrap();
    assert!(
        lib3.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty(),
        "contradictory line evidence must drop conflicting confirmed reader samples"
    );
}

#[test]
fn reject_and_group_remove_weak_samples_before_late_failures_and_repeat_cleans_orphans() {
    let make_auto_lib = |with_member_rejection: bool| {
        let mut s1 = spk(1, Some(basis(0)));
        s1.assignment = Assignment::Auto;
        s1.person_id = Some(pid(ANA));
        s1.talk_s = 20.0;
        let mut s2 = spk(2, Some(basis(1)));
        if with_member_rejection {
            s2.rejected_person_ids.push(pid(ANA));
        }
        let m = meeting(MA, 10, vec![s1, s2]);
        let (tmp, lib) = setup(
            vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
            vec![m.clone()],
        );
        let auto_vp = weak_sample(&m, sid(1), &pid(ANA)).unwrap().unwrap();
        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![auto_vp]))
            .unwrap();
        (tmp, lib, m)
    };

    // 1) reject_suggestion with FAIL_AFTER_MEETING_JSON: weak Auto sample is
    // already gone before rename and does not influence another meeting.
    let (_tmp1, lib1, m1) = make_auto_lib(false);
    crate::library::FAIL_AFTER_MEETING_JSON.set(true);
    let out1 = with_index(&lib1, |tx, idx| {
        reject_suggestion(tx, idx, &m1.id, sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(out1.followup_warnings, ["meeting_save_incomplete"]);
    assert!(
        lib1.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    assert!(
        load_person_samples(&lib1, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty()
    );

    // 2) reject_suggestion with failed SQLite index upsert: weak Auto sample is
    // already gone and does not influence another meeting.
    let (_tmp2, lib2, m2) = make_auto_lib(false);
    {
        let conn = rusqlite::Connection::open(Index::path(lib2.root())).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_upsert BEFORE INSERT ON meetings
             BEGIN SELECT RAISE(ABORT, 'injected index failure'); END;",
        )
        .unwrap();
    }
    let out2 = with_index(&lib2, |tx, idx| {
        reject_suggestion(tx, idx, &m2.id, sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(out2.followup_warnings, ["index_refresh_failed"]);
    assert!(
        lib2.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    assert!(
        load_person_samples(&lib2, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty()
    );

    // 3) Idempotent cleanup on explicit repeat rejection for an already-orphaned
    // weak Auto sample (e.g., left by an older interrupted save).
    let (_tmp3, lib3, mut m3) = make_auto_lib(false);
    m3.speakers[0].assignment = Assignment::None;
    m3.speakers[0].person_id = None;
    m3.speakers[0].rejected_person_ids.push(pid(ANA));
    lib3.write(|tx| tx.save_meeting(&m3)).unwrap();
    assert_eq!(
        lib3.load_voiceprints(&pid(ANA)).unwrap().embeddings.len(),
        1
    );
    let out3 = with_index(&lib3, |tx, idx| {
        reject_suggestion(tx, idx, &m3.id, sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert!(out3.followup_warnings.is_empty());
    assert!(
        lib3.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty(),
        "explicit repeat rejection must remove orphaned weak sample"
    );
    assert!(
        load_person_samples(&lib3, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty()
    );

    // 4) group_speakers clearing a kept Auto name under a member's rejection
    // removes weak samples BEFORE FAIL_AFTER_MEETING_JSON and SQLite failures.
    let (_tmp4, lib4, m4) = make_auto_lib(true);
    crate::library::FAIL_AFTER_MEETING_JSON.set(true);
    let gout4 = with_index(&lib4, |tx, idx| {
        group_speakers(
            tx,
            idx,
            &m4.id,
            sid(1),
            &[sid(2)],
            GroupOrigin::User,
            &SpeakerFence::of(&m4),
            MODEL,
            None,
        )
    })
    .unwrap();
    assert_eq!(gout4.followup_warnings, ["meeting_save_incomplete"]);
    assert!(
        lib4.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    assert!(
        load_person_samples(&lib4, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty()
    );

    let (_tmp4b, lib4b, m4b) = make_auto_lib(true);
    {
        let conn = rusqlite::Connection::open(Index::path(lib4b.root())).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_upsert BEFORE INSERT ON meetings
             BEGIN SELECT RAISE(ABORT, 'injected index failure'); END;",
        )
        .unwrap();
    }
    let gout4b = with_index(&lib4b, |tx, idx| {
        group_speakers(
            tx,
            idx,
            &m4b.id,
            sid(1),
            &[sid(2)],
            GroupOrigin::User,
            &SpeakerFence::of(&m4b),
            MODEL,
            None,
        )
    })
    .unwrap();
    assert_eq!(gout4b.followup_warnings, ["index_refresh_failed"]);
    assert!(
        lib4b
            .load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    assert!(
        load_person_samples(&lib4b, MODEL)
            .unwrap()
            .for_meeting(&mid(MB))
            .is_empty()
    );

    // 5) Pre-rename failure during reject_suggestion rolls back the weak sample
    // so an unchanged meeting keeps its profile intact.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp5, lib5, m5) = make_auto_lib(false);
        let dir5 = lib5.meeting_dir(&m5.id).unwrap();
        let before_vps = lib5.load_voiceprints(&pid(ANA)).unwrap();
        std::fs::set_permissions(&dir5, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = with_index(&lib5, |tx, idx| {
            reject_suggestion(tx, idx, &m5.id, sid(1), Some(ANA), MODEL, None)
        });
        std::fs::set_permissions(&dir5, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(err.is_err());
        assert_eq!(lib5.load_voiceprints(&pid(ANA)).unwrap(), before_vps);
    }
}

#[test]
fn weak_sample_retains_exact_contributing_turns() {
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    m.segments = vec![
        seg(0, 1, 0.0, "first"),
        seg(1, 2, 3.0, "other"),
        seg(2, 1, 7.0, "last"),
    ];
    m.speaker_mut(sid(1))
        .unwrap()
        .centroid
        .as_mut()
        .unwrap()
        .ranges = vec![[0.0, 2.0], [7.0, 9.0]];
    let sample = weak_sample(&m, sid(1), &pid(ANA)).unwrap().unwrap();
    assert_eq!((sample.source.start, sample.source.end), (0.0, 9.0));
    assert_eq!(
        sample.source.audio_ranges().collect::<Vec<_>>(),
        vec![[0.0, 2.0], [7.0, 9.0]]
    );
}

#[test]
fn forgetting_deletes_enrollment_audio_under_write_transaction() {
    for anonymise in [false, true] {
        let (_tmp, lib) = setup(
            vec![(Person::new(pid(ANA), "Ana Example"), vec![basis(0)])],
            Vec::new(),
        );
        let dir = lib.person_dir(&pid(ANA)).join("enrollment");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("synthetic.wav"), b"synthetic").unwrap();
        fs::write(dir.join("take.WAV"), b"synthetic").unwrap();
        let preview = preview_forget(&lib, ANA, anonymise, |_, _| {}).unwrap();
        assert_eq!(preview.kept_readings, 2);
        assert_eq!(
            preview.kept_readings,
            enrollment_files(&lib, &pid(ANA)).unwrap().len()
        );
        let out = with_index(&lib, |tx, idx| {
            if anonymise {
                forget_person(tx, idx, ANA)
            } else {
                forget_voice(tx, idx, ANA)
            }
        })
        .unwrap();
        assert_eq!(out.person_id, pid(ANA));
        assert!(!dir.exists());
        assert_eq!(lib.person_dir(&pid(ANA)).exists(), !anonymise);
    }
}

#[test]
fn caption_only_people_surface_in_review_even_when_speaker_is_confirmed() {
    let mut person = Person::new(pid(ANA), "Caption Guest");
    person.needs_review = true;
    let mut m = meeting(MA, 10, vec![spk(1, None)]);
    m.speaker_mut(sid(1)).unwrap().assignment = Assignment::Confirmed;
    m.speaker_mut(sid(1)).unwrap().person_id = Some(pid(ANA));
    let (_tmp, lib) = setup(vec![(person, Vec::new())], vec![m]);
    let items = review_queue(&lib, None).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].item.person_id, Some(pid(ANA)));
    with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(1), ANA, Vec::new(), MODEL)
    })
    .unwrap();
    assert!(!lib.load_person(&pid(ANA)).unwrap().needs_review);
    assert!(review_queue(&lib, None).unwrap().is_empty());
}

#[test]
fn benchmark_pool_excludes_all_samples_from_held_out_meeting() {
    let mut m = meeting(MA, 10, vec![spk(1, None)]);
    m.segments[0].end = 10.0;
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), vec![basis(1)])],
        vec![m.clone()],
    );
    let mut prints = Vec::new();
    for strength in [Strength::Confirmed, Strength::Weak] {
        for kind in [
            VoiceprintKind::Auto,
            VoiceprintKind::Captions,
            VoiceprintKind::Hint,
            VoiceprintKind::Enrollment,
            VoiceprintKind::Confirmation,
        ] {
            let start = prints.len() as f64;
            prints.push(new_voiceprint(
                &pid(ANA),
                MODEL,
                &m,
                &basis(0),
                start,
                start + 1.0,
                kind,
                strength,
            ));
        }
    }
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), prints))
        .unwrap();
    let people = load_person_samples(&lib, MODEL).unwrap();
    assert_eq!(people.all()[0].confirmed.len(), 6);
    assert_eq!(people.all()[0].weak.len(), 5);
    let held_out = people.for_benchmark(&m.id);
    assert_eq!(held_out.all()[0].confirmed, vec![basis(1)]);
    assert!(held_out.all()[0].weak.is_empty());
    assert_eq!(held_out.for_meeting(&m.id).len(), 1);
}

#[test]
fn meeting_resolver_uses_only_independent_roster_evidence() {
    let cosine = |x: f32| vec![x, (1.0 - x * x).sqrt()];
    let mut m = meeting(MA, 10, vec![spk(1, Some(vec![1.0, 0.0]))]);
    m.participants = vec![
        Participant {
            person_id: Some(pid(ANA)),
            evidence: vec!["captions".into()],
            ..Default::default()
        },
        Participant {
            person_id: Some(pid(BIA)),
            evidence: vec!["calendar".into()],
            ..Default::default()
        },
    ];
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![cosine(0.79)]),
            (Person::new(pid(BIA), "Bia Example"), vec![cosine(0.78)]),
        ],
        Vec::new(),
    );
    let roster = m.roster_person_ids(true);
    assert_eq!(roster, BTreeSet::from([pid(BIA)]));
    resolve_meeting(
        &mut m,
        MODEL,
        &load_person_samples(&lib, MODEL).unwrap(),
        Some(&thresholds()),
        Some(&roster),
    )
    .unwrap();
    assert_eq!(
        m.speaker(sid(1))
            .unwrap()
            .suggestion
            .as_ref()
            .unwrap()
            .person_id,
        pid(BIA)
    );
    assert_eq!(m.speaker(sid(1)).unwrap().assignment, Assignment::Suggested);
}

/// A meeting on `day` with a recording: S1, confirmed as Ana, says `ana` on
/// the microphone and S2 (Bruno, unnamed) says `bruno` on system audio.
fn ana_and_bruno(id: &str, day: u32, ana: &[(f64, f64)], bruno: &[(f64, f64)]) -> Meeting {
    let mut s1 = spk(1, None);
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(ANA));
    let mut s2 = spk(2, None);
    s2.track = "t1".into();
    let mut m = meeting(id, day, vec![s1, s2]);
    let lines = ana.iter().map(|&r| (1, "t0", r));
    let lines = lines.chain(bruno.iter().map(|&r| (2, "t1", r)));
    m.segments = lines
        .enumerate()
        .map(|(i, (speaker, track, (start, end)))| Segment {
            track: track.into(),
            end,
            ..seg(i as u32, speaker, start, "line")
        })
        .collect();
    m.segments.sort_by(|a, b| a.start.total_cmp(&b.start));
    m.recording = Some(schema::tests::sample_meeting().recording.unwrap());
    m
}

/// A library of Ana and `meetings`, each recording on disk unless deleted.
/// As in use, a speaker confirmed as Ana left a confirmed sample of that
/// meeting, and an automatic name only a weak one; samples are added in
/// meeting order, so the newest meeting's sample is the newest.
fn known_voice_library(meetings: Vec<Meeting>) -> (TempDir, Library) {
    let ana = Person::new(pid(ANA), "Ana Example");
    let (tmp, lib) = setup(vec![(ana, vec![])], meetings.clone());
    let mut ordered: Vec<&Meeting> = meetings.iter().collect();
    ordered.sort_by_key(|m| m.started_at);
    for (i, m) in ordered.into_iter().enumerate() {
        if let Some(audio) = lib.meeting_audio_path(m).unwrap() {
            fs::write(audio, b"audio").unwrap();
        }
        let strength = match m.speaker(sid(1)).map(|s| s.assignment) {
            Some(Assignment::Confirmed) => Strength::Confirmed,
            Some(Assignment::Auto) => Strength::Weak,
            _ => continue,
        };
        let print = new_voiceprint(
            &pid(ANA),
            MODEL,
            m,
            &basis(0),
            // The fixtures share one recording, and a sample's ID is its
            // recording and range: a distinct range keeps one per meeting.
            i as f64,
            i as f64 + 1.0,
            VoiceprintKind::Confirmation,
            strength,
        );
        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![print]))
            .unwrap();
    }
    (tmp, lib)
}

/// Ana's known voice in `lib`, as the meeting and seconds it plays.
fn known_voice(tmp: &TempDir, lib: &Library, exclude: &[&str]) -> Option<(String, f64, f64)> {
    let exclude: Vec<_> = exclude.iter().map(|m| mid(m)).collect();
    let clip = reference_clip(lib, tmp.path(), &pid(ANA), &exclude)?;
    let source = match clip.source {
        ClipSource::Meeting { meeting_id, .. } => meeting_id.to_string(),
        ClipSource::Enrollment { .. } => "enrollment".into(),
    };
    Some((source, clip.start_s, clip.end_s))
}

#[test]
fn reference_clip_finds_a_confirmed_meeting_behind_many_automatic_names() {
    // Ana was confirmed once; BroScribe then named her automatically in
    // more meetings than the search reads. Only confirmed meetings count.
    let mut meetings = vec![ana_and_bruno(MA, 1, &[(5.0, 9.0)], &[])];
    for day in 2..14 {
        let mut auto = ana_and_bruno(&format!("m-00f0{day:02x}"), day, &[(0.0, 12.0)], &[]);
        auto.speakers[0].assignment = Assignment::Auto;
        meetings.push(auto);
    }
    let (tmp, lib) = known_voice_library(meetings);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MA.into(), 5.0, 9.0)));
}

#[test]
fn reference_clip_counts_speech_without_a_transcript_line_as_overlap() {
    // Bruno's speech at 2–8 s was detected but recognised as no words: it
    // has saved speech and no line, and still overlaps Ana's 0–10 s line.
    let mut m = ana_and_bruno(MA, 12, &[(0.0, 10.0), (20.0, 24.0)], &[]);
    m.speakers[1].clean_speech = vec![[2.0, 8.0]];
    let (tmp, lib) = known_voice_library(vec![m.clone()]);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MA.into(), 20.0, 24.0)));
    // The meeting's own Play sample skips the overlapped line too.
    assert_eq!(sample_clips(&m, sid(1))[0].start, 20.0);

    // With only the overlapped line, the meeting gives no known voice.
    m.segments.retain(|s| s.start < 20.0);
    let (tmp, lib) = known_voice_library(vec![m]);
    assert_eq!(known_voice(&tmp, &lib, &[]), None);
}

#[test]
fn reference_clip_takes_the_newest_confirmation_after_a_profile_merge() {
    // A merge appends the other profile's older samples after the newer
    // one; their recordings are on a disconnected drive.
    let recent = ana_and_bruno(MA, 20, &[(5.0, 9.0)], &[]);
    let old: Vec<Meeting> = (1..=10)
        .map(|day| ana_and_bruno(&format!("m-00e0{day:02x}"), day, &[(0.0, 4.0)], &[]))
        .collect();
    let ana = Person::new(pid(ANA), "Ana Example");
    let mut all = vec![recent.clone()];
    all.extend(old.iter().cloned());
    let (tmp, lib) = setup(vec![(ana, vec![])], all);
    fs::write(lib.meeting_audio_path(&recent).unwrap().unwrap(), b"audio").unwrap();
    let sample = |m: &Meeting, i: usize, day: u32| {
        let mut print = new_voiceprint(
            &pid(ANA),
            MODEL,
            m,
            &basis(0),
            i as f64,
            i as f64 + 1.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        print.created_at =
            DateTime::parse_from_rfc3339(&format!("2026-11-{day:02}T12:00:00Z")).unwrap();
        print
    };
    let mut prints = vec![sample(&recent, 0, 20)];
    prints.extend(
        old.iter()
            .enumerate()
            .map(|(i, m)| sample(m, i + 1, i as u32 + 1)),
    );
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), prints))
        .unwrap();
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MA.into(), 5.0, 9.0)));
}

#[test]
fn reference_clip_never_takes_an_enrollment_from_the_meeting_under_review() {
    // Setup enrolled Ana from a stretch of meeting A; when A is under
    // review, that stretch must not be her known voice.
    let a = ana_and_bruno(MA, 12, &[(0.0, 4.0)], &[]);
    let b = ana_and_bruno(MB, 10, &[(30.0, 33.0)], &[]);
    let enrolled = |lib: &Library| {
        let mut print = new_voiceprint(
            &pid(ANA),
            MODEL,
            &a,
            &basis(0),
            0.0,
            4.0,
            VoiceprintKind::Enrollment,
            Strength::Confirmed,
        );
        print.created_at = DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z").unwrap();
        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![print]))
            .unwrap();
    };
    let (tmp, lib) = known_voice_library(vec![a.clone(), b]);
    enrolled(&lib);
    assert_eq!(
        known_voice(&tmp, &lib, &[MA]),
        Some((MB.into(), 30.0, 33.0))
    );
    let (tmp, lib) = known_voice_library(vec![a.clone()]);
    enrolled(&lib);
    assert_eq!(known_voice(&tmp, &lib, &[MA]), None);
}

#[test]
fn reference_clip_plays_a_clean_line_of_another_meeting_newest_first() {
    let mut older = ana_and_bruno(MB, 10, &[(0.0, 10.0), (20.0, 24.0)], &[(2.0, 8.0)]);
    // Overlapping voices on the system track have no assigned speaker.
    older.segments[1].speaker = None;
    older.segments[1].speech_overlap = vec![[2.0, 8.0]];
    let samples = sample_clips(&older, sid(1));
    let (tmp, lib) = known_voice_library(vec![older, ana_and_bruno(MA, 12, &[(30.0, 33.0)], &[])]);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MA.into(), 30.0, 33.0)));
    assert_eq!(
        known_voice(&tmp, &lib, &[MA]),
        Some((MB.into(), 20.0, 24.0))
    );
    assert_eq!(known_voice(&tmp, &lib, &[MA, MB]), None);
    assert_eq!((samples[0].start, samples[0].end), (20.0, 24.0));
}

#[test]
fn reference_clip_skips_saved_ranges_without_a_transcript_line() {
    let mut newer = ana_and_bruno(MA, 12, &[], &[(2.0, 8.0)]);
    let mut centroid = Centroid::new(MODEL, &basis(0), 1);
    centroid.ranges = vec![[0.0, 10.0]];
    newer.speakers[0].centroid = Some(centroid);
    let samples = sample_clips(&newer, sid(1));
    let (tmp, lib) = known_voice_library(vec![newer, ana_and_bruno(MB, 10, &[(20.0, 24.0)], &[])]);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MB.into(), 20.0, 24.0)));
    assert_eq!((samples[0].start, samples[0].end), (0.0, 10.0));
}

#[test]
fn reference_clip_prefers_an_enrollment_capped_to_max_sample() {
    let (tmp, lib) = known_voice_library(vec![ana_and_bruno(MA, 12, &[(30.0, 33.0)], &[])]);
    kept_enrollment(&lib, &pid(ANA), b"synthetic enrollment");
    lib.write(|tx| {
        let mut prints = lib.load_voiceprints(&pid(ANA))?;
        let enrollment = prints
            .embeddings
            .iter_mut()
            .find(|print| print.source.kind == VoiceprintKind::Enrollment)
            .unwrap();
        enrollment.source.end = 40.0;
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    assert_eq!(
        known_voice(&tmp, &lib, &[]),
        Some(("enrollment".into(), 12.0, 12.0 + MAX_SAMPLE_S))
    );
}

#[test]
fn reference_clip_skips_meetings_without_their_recording_or_confirmed_voice() {
    let mut deleted = ana_and_bruno(MA, 14, &[(30.0, 33.0)], &[]);
    deleted.recording.as_mut().unwrap().state = RecordingState::Deleted;
    let mut auto = ana_and_bruno(MC, 13, &[(30.0, 33.0)], &[]);
    auto.speakers[0].assignment = Assignment::Auto;
    // Ana's confirmed voice is grouped into Bruno's.
    let mut grouped = ana_and_bruno(MD, 12, &[(30.0, 33.0)], &[]);
    grouped.speakers[1].track = "t0".into();
    grouped.speaker_groups = vec![schema::SpeakerGroup::new(
        sid(2),
        [sid(1)],
        schema::GroupOrigin::User,
    )];
    let (tmp, lib) = known_voice_library(vec![
        deleted,
        auto,
        grouped,
        ana_and_bruno(MB, 10, &[(20.0, 24.0)], &[]),
    ]);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MB.into(), 20.0, 24.0)));
}

#[test]
fn reference_clip_tries_the_next_meeting_when_every_line_is_overlapped() {
    let overlapped = ana_and_bruno(MA, 12, &[(0.0, 10.0)], &[(2.0, 8.0)]);
    let (tmp, lib) = known_voice_library(vec![
        overlapped.clone(),
        ana_and_bruno(MB, 10, &[(20.0, 24.0)], &[]),
    ]);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MB.into(), 20.0, 24.0)));
    let (tmp, lib) = known_voice_library(vec![overlapped]);
    assert_eq!(known_voice(&tmp, &lib, &[]), None);
}

/// Removes the index, as when it is missing or cannot be read.
fn without_index(lib: &Library) {
    fs::remove_file(Index::path(lib.root())).unwrap();
}

#[test]
fn reference_clip_skips_line_corrections_when_choosing_meetings() {
    // Ana was confirmed in B; since then, single lines in ten newer
    // meetings were corrected to her. A line correction names a line, not
    // a speaker, so those meetings never take B's place in the search.
    let (tmp, lib) = known_voice_library(vec![ana_and_bruno(MB, 1, &[(20.0, 24.0)], &[])]);
    let lines: Vec<Voiceprint> = (2..12)
        .map(|day| {
            let mut m = ana_and_bruno(&format!("m-00c0{day:02x}"), day, &[(0.0, 4.0)], &[]);
            m.speakers[0].assignment = Assignment::None;
            m.speakers[0].person_id = None;
            let mut print = new_voiceprint(
                &pid(ANA),
                MODEL,
                &m,
                &basis(0),
                f64::from(day),
                f64::from(day) + 1.0,
                VoiceprintKind::Confirmation,
                Strength::Confirmed,
            );
            print.source.line = Some(schema::SegmentFingerprint {
                track: "t0".into(),
                start: 0.0,
                end: 4.0,
                text_sha256: schema::sha256_hex(b"line"),
            });
            print.created_at =
                DateTime::parse_from_rfc3339(&format!("2026-12-{day:02}T12:00:00Z")).unwrap();
            print
        })
        .collect();
    lib.write(|tx| {
        let mut existing = lib.load_voiceprints(&pid(ANA))?;
        let earlier = DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z").unwrap();
        for print in &mut existing.embeddings {
            print.created_at = earlier;
        }
        tx.save_voiceprints(&existing)?;
        tx.upsert_voiceprints(&pid(ANA), lines)
    })
    .unwrap();
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MB.into(), 20.0, 24.0)));
    without_index(&lib);
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MB.into(), 20.0, 24.0)));
}

#[test]
fn reference_clip_finds_a_kept_recording_when_every_retained_sample_lost_its_audio() {
    // "Delete recordings after N days" removed the audio of every meeting
    // Ana's retained samples come from (chosen by voice spread, not date);
    // her newest confirmed meeting kept its recording but no sample.
    let mut meetings: Vec<Meeting> = (1..=12)
        .map(|day| {
            let mut m = ana_and_bruno(&format!("m-00d0{day:02x}"), day, &[(0.0, 4.0)], &[]);
            m.recording.as_mut().unwrap().state = RecordingState::Deleted;
            m
        })
        .collect();
    meetings.push(ana_and_bruno(MA, 20, &[(30.0, 33.0)], &[]));
    let (tmp, lib) = known_voice_library(meetings);
    lib.write(|tx| {
        let mut prints = lib.load_voiceprints(&pid(ANA))?;
        prints
            .embeddings
            .retain(|print| print.source.meeting_id != Some(mid(MA)));
        assert_eq!(prints.embeddings.len(), 12);
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MA.into(), 30.0, 33.0)));
    assert_eq!(known_voice(&tmp, &lib, &[MA]), None);
    // Only the index knows that meeting; the retained samples alone don't.
    without_index(&lib);
    assert_eq!(known_voice(&tmp, &lib, &[]), None);
}

#[test]
fn reference_clip_index_exclusions_fallback_and_corrupt_voiceprints() {
    // 11 meetings with available audio: the newest 10 have no clean line
    // (overlapping speech) and the 11th (oldest) has a clean line.
    // Excluding the newest must not consume one of the 10 indexed slots.
    let mut meetings: Vec<Meeting> = (2..=11)
        .map(|day| {
            ana_and_bruno(
                &format!("m-00e0{day:02x}"),
                day,
                &[(0.0, 4.0)],
                &[(0.0, 4.0)],
            )
        })
        .collect();
    meetings.push(ana_and_bruno(MA, 1, &[(20.0, 24.0)], &[]));
    let (tmp, lib) = known_voice_library(meetings);

    // Without exclusion, the 10 indexed meetings have no clean line, so the
    // lookup falls back to untried retained voiceprints and finds MA.
    assert_eq!(known_voice(&tmp, &lib, &[]), Some((MA.into(), 20.0, 24.0)));

    // Corrupt voiceprints.json: only the index remains; without exclusion the
    // newest 10 have no clean line, and excluding the newest lets MA enter the
    // 10 indexed slots and succeed.
    std::fs::write(
        lib.person_dir(&pid(ANA)).join("voiceprints.json"),
        b"{not valid json",
    )
    .unwrap();
    assert_eq!(known_voice(&tmp, &lib, &[]), None);
    assert_eq!(
        known_voice(&tmp, &lib, &["m-00e00b"]),
        Some((MA.into(), 20.0, 24.0))
    );
}

#[test]
fn clip_of_sample_narrows_a_range_less_sample_to_one_turn_of_its_speaker() {
    // An earlier version saved Ana's 10–103 s span without ranges: Bruno
    // speaks for most of it. Players narrow it to her longest turn in it.
    let person = pid(ANA);
    let mut m = ana_around_bruno();
    m.speaker_namespace = "analysis-2".into();
    let print = new_voiceprint(
        &person,
        MODEL,
        &m,
        &basis(0),
        10.0,
        103.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    let mut src = print.source.clone();
    src.set_speaker(&m, sid(1));
    let span = |clip: Option<Clip>| clip.map(|c| (c.start_s, c.end_s));
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&m), &person, &src)),
        Some((100.0, 103.0))
    );
    let (_tmp, lib) = setup(Vec::new(), vec![m.clone()]);
    assert_eq!(
        span(clip_of_sample(&lib, &person, &src)),
        Some((100.0, 103.0))
    );
    // Without a recorded speaker, the one speaker named as Ana.
    let mut unnamed = print.source.clone();
    unnamed.speaker_id = None;
    let mut named = m.clone();
    named.speakers[0].person_id = Some(person.clone());
    named.speakers[0].assignment = Assignment::Confirmed;
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&named), &person, &unnamed)),
        Some((100.0, 103.0))
    );
    // A reanalysed meeting (or none named as Ana) keeps the stored span.
    let mut reanalysed = m.clone();
    reanalysed.speaker_namespace = "analysis-3".into();
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&reanalysed), &person, &src)),
        Some((10.0, 103.0))
    );
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&m), &person, &unnamed)),
        Some((10.0, 103.0))
    );
    assert_eq!(
        span(clip_of_sample_in_meeting(None, &person, &src)),
        Some((10.0, 103.0))
    );
    // Non-finite segment bounds must be ignored rather than clamped to (from, to).
    let mut non_finite = m.clone();
    non_finite.segments.push(Segment {
        start: f64::NAN,
        end: f64::INFINITY,
        ..seg(3, 1, 0.0, "corrupt")
    });
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&non_finite), &person, &src)),
        Some((100.0, 103.0))
    );
    // Grouping two speakers confirmed as Ana still narrows an ID-less legacy sample.
    let mut grouped = named.clone();
    grouped.speakers[1].person_id = Some(person.clone());
    grouped.speakers[1].assignment = Assignment::Confirmed;
    grouped.speaker_groups.push(schema::SpeakerGroup::new(
        sid(1),
        [sid(2)],
        schema::GroupOrigin::User,
    ));
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&grouped), &person, &unnamed)),
        Some((12.0, 100.0))
    );
    // Centroid fallback rejects a turn whose line was reassigned to someone else.
    let mut reassigned = m.clone();
    reassigned.segments = vec![Segment {
        end: 50.0,
        ..seg(0, 1, 10.0, "actually Bruno")
    }];
    let line = segment_fingerprint(&reassigned.segments[0]);
    reassigned.utterance_people.push(schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(BIA),
        at: schema::now(),
        live_decision: None,
    });
    reassigned.speakers[0].centroid.as_mut().unwrap().ranges = vec![[10.0, 50.0], [60.0, 64.0]];
    assert_eq!(
        span(clip_of_sample_in_meeting(Some(&reassigned), &person, &src)),
        Some((60.0, 64.0))
    );
}

#[test]
fn confirmation_sample_saves_its_range_so_players_keep_the_full_turn() {
    let mut m = ana_around_bruno();
    m.segments = vec![
        Segment {
            end: 12.0,
            ..seg(0, 1, 10.0, "first half")
        },
        Segment {
            end: 14.0,
            ..seg(1, 1, 12.0, "second half")
        },
    ];
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    let sample = ConfirmationSample {
        vector: basis(0),
        start: 10.0,
        end: 14.0,
        namespace: Some(String::new()),
    };
    let out = with_index(&lib, |tx, idx| {
        name_speaker(
            tx,
            idx,
            &mid(MA),
            sid(1),
            "Ana Example",
            vec![sample],
            MODEL,
        )
    })
    .unwrap();
    let prints = lib.load_voiceprints(&out.person_id).unwrap();
    let [print] = prints.embeddings.as_slice() else {
        panic!("one confirmed sample: {prints:?}");
    };
    assert_eq!(print.source.ranges, vec![[10.0, 14.0]]);
    assert!(!sample_reads_meeting(&print.source));
    let clip = clip_of_sample(&lib, &out.person_id, &print.source).unwrap();
    assert_eq!((clip.start_s, clip.end_s), (10.0, 14.0));
}

#[test]
fn clip_of_never_spans_across_a_samples_ranges() {
    let person = pid(ANA);
    let m = meeting(MA, 10, Vec::new());
    let mut print = new_voiceprint(
        &person,
        MODEL,
        &m,
        &basis(0),
        10.0,
        120.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    print.source.ranges = vec![[10.0, 12.0], [100.0, 120.0]];
    let clip = clip_of(&person, &print.source).unwrap();
    // Every player of stored samples (People, duplicates, checks, export)
    // plays one turn, uncapped; only the known-voice comparison caps it.
    assert_eq!((clip.start_s, clip.end_s), (100.0, 120.0));
    print.source.ranges.clear();
    let clip = clip_of(&person, &print.source).unwrap();
    assert_eq!((clip.start_s, clip.end_s), (10.0, 120.0));
}

/// Ana speaks at 10–12 and 100–103 s, Bruno in between; Ana's centroid
/// comes from an older analysis without ranges.
fn ana_around_bruno() -> Meeting {
    let mut rng = Rng::new(11);
    let mut m = meeting(
        MA,
        10,
        vec![
            spk(1, Some(rng.voice(0, 0.03))),
            spk(2, Some(rng.voice(1, 0.03))),
        ],
    );
    m.duration_s = 120.0;
    m.segments = vec![
        seg(0, 1, 10.0, "first"),
        Segment {
            end: 100.0,
            ..seg(1, 2, 12.0, "other")
        },
        Segment {
            end: 103.0,
            ..seg(2, 1, 100.0, "last")
        },
    ];
    m.recording = Some(schema::tests::sample_meeting().recording.unwrap());
    m
}

#[test]
fn confirming_a_centroid_without_ranges_stores_the_speakers_own_turns() {
    let (_tmp, lib) = setup(Vec::new(), vec![ana_around_bruno()]);
    let out = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(1), "Ana Example", Vec::new(), MODEL)
    })
    .unwrap();
    let prints = lib.load_voiceprints(&out.person_id).unwrap();
    let [print] = prints.embeddings.as_slice() else {
        panic!("one confirmed sample: {prints:?}");
    };
    assert_eq!(print.strength, Strength::Confirmed);
    assert_eq!((print.source.start, print.source.end), (10.0, 103.0));
    assert_eq!(print.source.ranges, vec![[10.0, 12.0], [100.0, 103.0]]);
}

#[test]
fn recording_restore_requires_current_missing_snapshot() {
    let mut m = meeting(MA, 10, Vec::new());
    let mut recording = schema::tests::sample_meeting().recording.unwrap();
    recording.state = schema::RecordingState::Missing;
    m.recording = Some(recording.clone());
    let (_tmp, lib) = setup(Vec::new(), vec![m.clone()]);
    let mut stale = recording.clone();
    stale.sha256 = "different".into();
    assert!(
        !with_index(&lib, |tx, idx| restore_recording_available(
            tx, idx, &m.id, &stale
        ))
        .unwrap()
    );
    assert_eq!(
        lib.load_meeting(&m.id).unwrap().recording.unwrap().state,
        schema::RecordingState::Missing
    );
    assert!(
        with_index(&lib, |tx, idx| restore_recording_available(
            tx, idx, &m.id, &recording
        ))
        .unwrap()
    );
    assert_eq!(
        lib.load_meeting(&m.id).unwrap().recording.unwrap().state,
        schema::RecordingState::Available
    );
    assert!(
        !with_index(&lib, |tx, idx| restore_recording_available(
            tx, idx, &m.id, &recording
        ))
        .unwrap()
    );
}

#[test]
fn correction_attributes_legacy_confirmation_ranges_without_precision_loss() {
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    m.segments[0].start = 0.2;
    m.segments[0].end = 2.2;
    for s in &mut m.speakers {
        s.assignment = Assignment::Confirmed;
        s.person_id = Some(pid(ANA));
    }
    let print = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m,
        &basis(0),
        0.2,
        2.2,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![m.clone()],
    );
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![print]))
        .unwrap();
    with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &m.id, sid(1), "Bia Example", Vec::new(), MODEL)
    })
    .unwrap();
    assert!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
}

/// Alex (speaker 1), Bob (speaker 2), Alex again.
fn interleaved() -> Meeting {
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    m.segments = vec![
        seg(0, 1, 0.0, "first"),
        seg(1, 2, 3.0, "other"),
        seg(2, 1, 7.0, "last"),
    ];
    m
}

fn weak_print(m: &Meeting, model: &str, kind: VoiceprintKind, ranges: &[[f32; 2]]) -> Voiceprint {
    let mut vp = new_voiceprint(
        &pid(ANA),
        model,
        m,
        &basis(0),
        f64::from(ranges[0][0]),
        f64::from(ranges[ranges.len() - 1][1]),
        kind,
        Strength::Weak,
    );
    vp.source.ranges = ranges.to_vec();
    vp
}

fn rename_speaker_1(lib: &Library, m: &Meeting, to: &str) {
    with_index(lib, |tx, idx| {
        name_speaker(tx, idx, &m.id, sid(1), to, Vec::new(), MODEL)
    })
    .unwrap();
}

#[test]
fn correction_removes_the_speakers_auto_samples_of_every_model() {
    let mut m = interleaved();
    for s in &mut m.speakers {
        s.assignment = Assignment::Auto;
        s.person_id = Some(pid(ANA));
    }
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![m.clone()],
    );
    // Old-model auto samples kept by a model switch: a legacy one (ranges
    // only) and a recorded one, plus the other speaker's.
    let legacy = weak_print(
        &m,
        "old-model",
        VoiceprintKind::Auto,
        &[[0.0, 2.0], [7.0, 9.0]],
    );
    let mut recorded = weak_print(&m, "older-model", VoiceprintKind::Auto, &[[0.0, 2.0]]);
    recorded.source.speaker_id = Some(sid(1));
    let other = weak_print(&m, "old-model", VoiceprintKind::Auto, &[[3.0, 5.0]]);
    let keep = other.id.clone();
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![legacy, recorded, other]))
        .unwrap();
    rename_speaker_1(&lib, &m, "Bia Example");
    let left: BTreeSet<_> = lib
        .load_voiceprints(&pid(ANA))
        .unwrap()
        .embeddings
        .into_iter()
        .filter(|v| v.model != MODEL)
        .map(|v| v.id)
        .collect();
    assert_eq!(left, BTreeSet::from([keep]));
}

#[test]
fn caption_samples_of_interleaved_turns_follow_confirmation_and_correction() {
    let m = interleaved();
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![m.clone()],
    );
    // Caption-agreeing ASR spans run past the diarized segments, though
    // never into Bob's turn.
    let mut alex = weak_print(
        &m,
        MODEL,
        VoiceprintKind::Captions,
        &[[0.0, 2.3], [6.8, 9.0]],
    );
    alex.source.speaker_id = Some(sid(1));
    let mut bob = weak_print(&m, MODEL, VoiceprintKind::Captions, &[[3.0, 5.0]]);
    bob.source.speaker_id = Some(sid(2));
    let (alex_id, bob_id) = (alex.id.clone(), bob.id.clone());
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![alex, bob]))
        .unwrap();
    let strength = |id: &str| {
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .into_iter()
            .find(|v| v.id == id)
            .map(|v| v.strength)
    };

    rename_speaker_1(&lib, &m, "Ana Example");
    assert_eq!(strength(&alex_id), Some(Strength::Confirmed));
    assert_eq!(strength(&bob_id), Some(Strength::Weak));

    rename_speaker_1(&lib, &m, "Bia Example");
    assert_eq!(strength(&alex_id), None);
    assert_eq!(strength(&bob_id), Some(Strength::Weak));
}

#[test]
fn correction_attributes_stale_and_legacy_speaker_ids_by_ranges() {
    for namespace in ["previous-analysis", ""] {
        let mut m = interleaved();
        m.speaker_namespace = "current-analysis".into();
        for speaker in &mut m.speakers {
            speaker.assignment = Assignment::Confirmed;
            speaker.person_id = Some(pid(ANA));
        }
        let (_tmp, lib) = setup(
            vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
            vec![m.clone()],
        );
        // The stale IDs are the reverse of the published analysis' labels.
        let mut alex = weak_print(&m, MODEL, VoiceprintKind::Captions, &[[0.0, 2.0]]);
        alex.source.speaker_id = Some(sid(2));
        alex.source.speaker_namespace = namespace.into();
        let mut bob = weak_print(&m, MODEL, VoiceprintKind::Captions, &[[3.0, 5.0]]);
        bob.source.speaker_id = Some(sid(1));
        bob.source.speaker_namespace = namespace.into();
        let keep = bob.id.clone();
        // Even a coincidentally equal auto-sample ID must not bypass stale
        // provenance: its actual contributing ranges belong to Bob.
        let mut auto = weak_sample(&m, sid(1), &pid(ANA)).unwrap().unwrap();
        auto.source.speaker_id = Some(sid(2));
        auto.source.speaker_namespace = namespace.into();
        auto.source.ranges = vec![[3.0, 5.0]];
        let keep_auto = auto.id.clone();
        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![alex, bob, auto]))
            .unwrap();

        rename_speaker_1(&lib, &m, "Bia Example");
        let left: BTreeSet<_> = lib
            .load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .into_iter()
            .map(|vp| vp.id)
            .collect();
        assert_eq!(
            left,
            BTreeSet::from([keep, keep_auto]),
            "sample namespace {namespace:?}"
        );
    }
}

#[test]
fn remapping_moves_every_persons_meeting_samples_and_clears_unmapped_speakers() {
    let mut m = interleaved();
    m.speaker_forget_revisions.insert(sid(1), "reset".into());
    let other = meeting(MB, 11, vec![spk(1, Some(basis(0)))]);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m.clone(), other.clone()],
    );
    let tagged = |mut vp: Voiceprint, person: &str, speaker: Option<u32>| {
        vp.source.speaker_id = speaker.map(sid);
        vp.id = format!("{person}-{}-{speaker:?}", vp.id);
        vp
    };
    let caption = tagged(
        weak_print(&m, MODEL, VoiceprintKind::Captions, &[[0.0, 2.0]]),
        ANA,
        Some(1),
    );
    let mut confirmation = tagged(
        weak_print(&m, "old-model", VoiceprintKind::Confirmation, &[[3.0, 5.0]]),
        ANA,
        Some(2),
    );
    confirmation.strength = Strength::Confirmed;
    // Not an auto sample: those go with their earlier auto naming (see
    // `moved_auto_samples_follow_the_new_resolution`).
    let vanished = tagged(
        weak_print(&m, MODEL, VoiceprintKind::Captions, &[[7.0, 9.0]]),
        ANA,
        Some(3),
    );
    let legacy = tagged(
        weak_print(&m, MODEL, VoiceprintKind::Auto, &[[7.0, 8.0]]),
        ANA,
        None,
    );
    let elsewhere = tagged(
        weak_print(&other, MODEL, VoiceprintKind::Auto, &[[0.0, 2.0]]),
        ANA,
        Some(1),
    );
    let bia = tagged(
        weak_print(&m, MODEL, VoiceprintKind::Captions, &[[3.0, 5.0]]),
        BIA,
        Some(2),
    );
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &pid(ANA),
            vec![caption, confirmation, vanished, legacy, elsewhere],
        )?;
        tx.upsert_voiceprints(&pid(BIA), vec![bia])?;
        Ok(())
    })
    .unwrap();

    let mut migrated = m.clone();
    let published = [sid(1), sid(2), sid(3)];
    let changed = lib
        .write(|tx| {
            migrate_sample_speakers(tx, &mut migrated, &published, |s| match s.number() {
                1 => Some(sid(2)),
                2 => Some(sid(1)),
                _ => None,
            })
        })
        .unwrap();
    assert_eq!(changed, 4);
    assert_eq!(
        migrated.speaker_forget_revisions,
        BTreeMap::from([(sid(2), "reset".into())])
    );
    assert!(!migrated.speaker_namespace.is_empty());
    let migrated_namespace = migrated.speaker_namespace.clone();
    // Publication did not happen. Retrying from the still-published meeting
    // must not reverse the swap or move the already-cleared sample again.
    let mut retry = lib.load_meeting(&m.id).unwrap();
    assert!(retry.speaker_namespace.is_empty());
    let changed_again = lib
        .write(|tx| {
            migrate_sample_speakers(tx, &mut retry, &[sid(3), sid(2), sid(1)], |s| {
                match s.number() {
                    1 => Some(sid(2)),
                    2 => Some(sid(1)),
                    _ => None,
                }
            })
        })
        .unwrap();
    assert_eq!(changed_again, 0);
    assert_eq!(retry.speaker_namespace, migrated_namespace);
    assert_eq!(
        retry.speaker_forget_revisions,
        migrated.speaker_forget_revisions
    );
    for person in [ANA, BIA] {
        for vp in lib.load_voiceprints(&pid(person)).unwrap().embeddings {
            if vp.source.meeting_id.as_ref() == Some(&m.id)
                && (vp.source.speaker_id.is_some() || vp.source.ranges == [[7.0, 9.0]])
            {
                assert_eq!(vp.source.speaker_namespace, migrated_namespace);
            } else {
                assert!(vp.source.speaker_namespace.is_empty());
            }
        }
    }
    let speakers = |person: &str| -> Vec<(MeetingId, String, Option<u32>)> {
        lib.load_voiceprints(&pid(person))
            .unwrap()
            .embeddings
            .into_iter()
            .map(|v| {
                (
                    v.source.meeting_id.unwrap(),
                    v.model,
                    v.source.speaker_id.map(SpeakerId::number),
                )
            })
            .collect()
    };
    assert_eq!(
        speakers(ANA),
        vec![
            (mid(MA), MODEL.to_owned(), Some(2)),
            (mid(MA), "old-model".to_owned(), Some(1)),
            (mid(MA), MODEL.to_owned(), None),
            (mid(MA), MODEL.to_owned(), None),
            (mid(MB), MODEL.to_owned(), Some(1)),
        ]
    );
    assert_eq!(speakers(BIA), vec![(mid(MA), MODEL.to_owned(), Some(1))]);
}

#[test]
fn remapping_rewrites_only_the_files_whose_samples_change() {
    let m = interleaved();
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m.clone()],
    );
    let of = |speaker: u32, ranges: &[[f32; 2]]| {
        let mut vp = weak_print(&m, MODEL, VoiceprintKind::Captions, ranges);
        vp.source.speaker_id = Some(sid(speaker));
        vp
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(&pid(ANA), vec![of(1, &[[0.0, 2.0]])])?;
        tx.upsert_voiceprints(&pid(BIA), vec![of(2, &[[3.0, 5.0]])])
    })
    .unwrap();
    let path = |person: &str| lib.person_dir(&pid(person)).join(paths::VOICEPRINTS_JSON);
    // Stored compactly, so any rewrite (always pretty-printed) shows.
    let compact = |person: &str| {
        let v: serde_json::Value = fsutil::read_json(&path(person)).unwrap();
        std::fs::write(path(person), serde_json::to_vec(&v).unwrap()).unwrap();
        std::fs::read(path(person)).unwrap()
    };
    let (ana, bia) = (compact(ANA), compact(BIA));
    let published = [sid(1), sid(2)];

    // Every published speaker keeps its ID: nothing changes or is written.
    let mut same = m.clone();
    let changed = lib
        .write(|tx| migrate_sample_speakers(tx, &mut same, &published, Some))
        .unwrap();
    assert_eq!(changed, 0);
    assert_eq!(same.speaker_namespace, m.speaker_namespace);
    assert_eq!(std::fs::read(path(ANA)).unwrap(), ana);
    assert_eq!(std::fs::read(path(BIA)).unwrap(), bia);

    // Speaker 2 vanishes: only Bia's sample changes speaker; Ana's keeps
    // its speaker and takes the new namespace.
    let mut renumbered = m.clone();
    let changed = lib
        .write(|tx| {
            migrate_sample_speakers(tx, &mut renumbered, &published, |s| {
                (s == sid(1)).then_some(s)
            })
        })
        .unwrap();
    assert_eq!(changed, 1);
    assert_ne!(renumbered.speaker_namespace, m.speaker_namespace);
    let sample = |person: &str| lib.load_voiceprints(&pid(person)).unwrap().embeddings[0].clone();
    assert_eq!(sample(ANA).source.speaker_id, Some(sid(1)));
    assert_eq!(
        sample(ANA).source.speaker_namespace,
        renumbered.speaker_namespace
    );
    assert_eq!(sample(BIA).source.speaker_id, None);
    assert_ne!(std::fs::read(path(ANA)).unwrap(), ana);
}

#[test]
fn moved_auto_samples_follow_the_new_resolution() {
    let mut m = interleaved();
    for (speaker, person) in m.speakers.iter_mut().zip([ANA, BIA]) {
        speaker.assignment = Assignment::Auto;
        speaker.person_id = Some(pid(person));
    }
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m.clone()],
    );
    // S1 auto-named Ana, S2 Bia, each with its weak auto sample.
    lib.write(|tx| sync_weak_samples(tx, &m, &[])).unwrap();
    let auto_speakers = |person: &str| -> Vec<Option<SpeakerId>> {
        lib.load_voiceprints(&pid(person))
            .unwrap()
            .embeddings
            .into_iter()
            .filter(|v| v.source.kind == VoiceprintKind::Auto)
            .map(|v| v.source.speaker_id)
            .collect()
    };
    assert_eq!(auto_speakers(ANA), [Some(sid(1))]);
    assert_eq!(auto_speakers(BIA), [Some(sid(2))]);

    // A new analysis swaps the speakers. Bia's new speaker already carries
    // her naming; Ana's is not named yet.
    let mut renamed = m.clone();
    for speaker in &mut renamed.speakers {
        let (assignment, person) = if speaker.id == sid(1) {
            (Assignment::Auto, Some(pid(BIA)))
        } else {
            (Assignment::None, None)
        };
        speaker.assignment = assignment;
        speaker.person_id = person;
    }
    lib.write(|tx| {
        migrate_sample_speakers(tx, &mut renamed, &[sid(1), sid(2)], |s| {
            Some(sid(3 - s.number()))
        })
    })
    .unwrap();
    // Ana's sample went with her earlier naming of the old S1; Bia's moved.
    assert!(auto_speakers(ANA).is_empty());
    assert_eq!(auto_speakers(BIA), [Some(sid(1))]);

    // Resolution names the new S2 Bia as well: Ana gets nothing back.
    let mut resolved = renamed.clone();
    let s2 = resolved.speaker_mut(sid(2)).unwrap();
    s2.assignment = Assignment::Auto;
    s2.person_id = Some(pid(BIA));
    let change = SpeakerChange {
        meeting_id: resolved.id.clone(),
        speaker_id: sid(2),
        before: SpeakerState::of(renamed.speaker(sid(2)).unwrap()),
        after: SpeakerState::of(resolved.speaker(sid(2)).unwrap()),
    };
    lib.write(|tx| sync_weak_samples(tx, &resolved, std::slice::from_ref(&change)))
        .unwrap();
    assert!(auto_speakers(ANA).is_empty());
    assert_eq!(auto_speakers(BIA).len(), 2);

    // Resolving it as Ana again instead gives her the speaker's sample back.
    let s2 = resolved.speaker_mut(sid(2)).unwrap();
    s2.person_id = Some(pid(ANA));
    let change = SpeakerChange {
        after: SpeakerState::of(resolved.speaker(sid(2)).unwrap()),
        ..change
    };
    lib.write(|tx| sync_weak_samples(tx, &resolved, &[change]))
        .unwrap();
    assert_eq!(auto_speakers(ANA), [Some(sid(2))]);
}

// ---- line corrections ----

const BIA_NAME: &str = "Bia Example";

/// MA: S1 (confirmed Ana) says segments 0 and 2 in a row, S2 (unnamed) says
/// segment 1 afterwards; Ana has stored voiceprints.
fn corrected_setup() -> (TempDir, Library) {
    let mut rng = Rng::new(11);
    let ana = Person::new(pid(ANA), "Ana Example");
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(ANA));
    let mut m = meeting(MA, 10, vec![s1, spk(2, None)]);
    m.segments.push(seg(2, 1, 2.0, "and another thought"));
    setup(vec![(ana, rng.voices(0, 2, 0.03))], vec![m])
}

fn fingerprints(lib: &Library, ids: &[u32]) -> Vec<SegmentFingerprint> {
    let m = lib.load_meeting(&mid(MA)).unwrap();
    ids.iter()
        .map(|id| segment_fingerprint(m.segments.iter().find(|s| s.id == *id).unwrap()))
        .collect()
}

fn attribute(lib: &Library, ids: &[u32], person: Option<&str>) -> Result<Meeting> {
    let f = fingerprints(lib, ids);
    with_index(lib, |tx, idx| {
        set_utterance_people(tx, idx, &mid(MA), &f, person, MODEL)
    })
}

fn person_hits(lib: &Library, person: &str) -> Vec<(String, u32, String)> {
    let idx = Index::open_readonly(lib.root()).unwrap();
    idx.search(&SearchQuery {
        person: Some(person.into()),
        ..SearchQuery::default()
    })
    .unwrap()
    .into_iter()
    .map(|h| (h.meeting_id.to_string(), h.segment_id, h.speaker_name))
    .collect()
}

fn queued_jobs(lib: &Library) -> usize {
    match fs::read_dir(lib.root().join(paths::QUEUE_DIR)) {
        Ok(entries) => entries
            .filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().starts_with("j-"))
            })
            .count(),
        Err(_) => 0,
    }
}

/// Undoes `edit`. `returned` gives the samples of `person` it must bring back;
/// without it, Undo must refuse and leave the meeting and the profile alone.
fn check_sample_undo(
    lib: &Library,
    person: &PersonId,
    mut edit: ReviewEdit,
    returned: Option<&[Voiceprint]>,
    case: &str,
) {
    let files = [
        lib.meeting_dir(&mid(MA)).unwrap().join(paths::MEETING_JSON),
        lib.person_dir(person).join(paths::VOICEPRINTS_JSON),
    ];
    let read = || files.each_ref().map(|file| fs::read(file).ok());
    let prints = || lib.load_voiceprints(person).unwrap().embeddings;
    assert!(prints().is_empty(), "{case}");
    let before = read();
    let undone = edit.replay(lib, false);
    if let Some(returned) = returned {
        undone.unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(prints(), returned, "{case}");
        edit.replay(lib, true).unwrap();
        assert!(prints().is_empty(), "{case}");
    } else {
        let code = undone.map_err(|e| e.code());
        assert_eq!(code, Err("identity_edit_changed"), "{case}");
        assert!(read() == before, "{case}: files changed");
    }
}

/// What the recheck after a naming writes on a speaker it matches, or stops
/// matching.
fn set_automatic_name(speaker: &mut Speaker, person: Option<&str>) {
    speaker.person_id = person.map(pid);
    speaker.assignment = person.map_or(Assignment::None, |_| Assignment::Auto);
    speaker.auto_source = person.map(|_| schema::AutoNameSource::Voice);
}

fn recorded_removal(lib: &Library, person: &PersonId, sample: &str) -> ReviewEdit {
    let removed = with_index(lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            remove_voice_sample(tx, person, sample)
        })
    });
    removed.unwrap().1.unwrap()
}

/// A line correction leaves the speaker's earlier sample in place. An edit
/// that then withdraws it gives it back on Undo, but only under exactly the
/// same decisions about who speaks. The text and the notes do not matter.
#[test]
fn undo_returns_a_contradicted_sample_only_under_the_same_decisions() {
    for between in [
        "nothing",
        "text",
        "note",
        "bookmark",
        "another voice named by the recheck",
        "another voice's automatic name gone",
        "line given to someone else",
        "line cleared",
        "line's person forgotten",
        "line's voice forgotten",
        "voice forgotten",
        "audio moved to another voice",
    ] {
        for rename in [true, false] {
            let case = format!("{between}, rename: {rename}");
            let mut speaker = Speaker::new(sid(1), "t0");
            let mut voice = Centroid::new(MODEL, &basis(0), 2);
            if between == "audio moved to another voice" {
                // Taken from more than the lines, so no line explains all of it.
                voice.ranges = vec![[0.0, 4.5]];
            }
            speaker.centroid = Some(voice);
            let mut other = Speaker::new(sid(2), "t0");
            if between == "another voice's automatic name gone" {
                set_automatic_name(&mut other, Some(CAI));
            }
            let mut m = meeting(MA, 1, vec![speaker, other]);
            m.segments.push(seg(2, 1, 2.0, "Two words"));
            let (_tmp, lib) = setup(Vec::new(), vec![m]);
            let name = |person: &str| {
                with_index(&lib, |tx, index| {
                    record_review_edit(tx, index, MODEL, |tx, index| {
                        name_speaker(tx, index, &mid(MA), sid(1), person, Vec::new(), MODEL)
                    })
                })
                .unwrap()
            };
            let blair = name("Blair Example").0.person_id;
            let alex = attribute(&lib, &[0], Some("Alex Example")).unwrap();
            let alex = alex.utterance_people[0].person_id.clone();
            let before = lib.load_voiceprints(&blair).unwrap().embeddings;
            assert_eq!(before.len(), 1, "{case}");
            let edit = if rename {
                name("Casey Example").1.unwrap()
            } else {
                recorded_removal(&lib, &blair, &before[0].id)
            };
            with_index(&lib, |tx, index| {
                let meeting = tx.load_meeting(&mid(MA))?;
                let line = segment_fingerprint(&meeting.segments[0]);
                match between {
                    "text" => {
                        let edit = SegmentTextEdit {
                            fingerprint: line,
                            text: "Other words".into(),
                        };
                        edit_transcript_text(tx, index, &mid(MA), &[edit], None, None)?;
                    }
                    "note" => {
                        set_meeting_notes(tx, index, &mid(MA), Some("A note"), None)?;
                    }
                    "bookmark" => {
                        let bookmark = schema::Bookmark {
                            at_s: 1.0,
                            label: None,
                        };
                        tx.update_meeting(&mid(MA), |m| {
                            m.bookmarks.push(bookmark);
                            Ok(())
                        })?;
                    }
                    "another voice named by the recheck"
                    | "another voice's automatic name gone" => {
                        let named = between == "another voice named by the recheck";
                        tx.update_meeting(&mid(MA), |m| {
                            set_automatic_name(&mut m.speakers[1], named.then_some(CAI));
                            Ok(())
                        })?;
                    }
                    "line given to someone else" => {
                        let devon = Some("Devon Example");
                        set_utterance_people(tx, index, &mid(MA), &[line], devon, MODEL)?;
                    }
                    "line cleared" => {
                        set_utterance_people(tx, index, &mid(MA), &[line], None, MODEL)?;
                    }
                    "line's person forgotten" => {
                        forget_person(tx, index, alex.as_str())?;
                    }
                    "line's voice forgotten" => {
                        forget_voice(tx, index, alex.as_str())?;
                    }
                    "voice forgotten" => {
                        forget_voice(tx, index, blair.as_str())?;
                    }
                    "audio moved to another voice" => {
                        let target = SplitSpeakerTarget::Speaker { speaker_id: sid(2) };
                        let own = meeting.segments.iter().find(|s| s.start == 2.0).unwrap();
                        let mut spec = plan_line_split(&meeting, &[own.id], 1, target)?;
                        spec.split_segment.as_mut().unwrap().split_at_s = Some(3.0);
                        split_transcript_line(tx, index, &mid(MA), &spec, MODEL)?;
                    }
                    _ => {}
                }
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{case}: {e}"));
            let allowed = ["nothing", "text", "note", "bookmark"].contains(&between)
                || between.starts_with("another voice");
            check_sample_undo(&lib, &blair, edit, allowed.then_some(&before[..]), &case);
        }
    }
}

/// The same for a caption sample whose speaker is unnamed, named as someone
/// else or merged into another one, and for a sample that no single speaker
/// explains.
#[test]
fn undo_of_a_removed_sample_sees_groups_rejections_and_missing_speakers() {
    for (start, between) in [
        ("unnamed", "nothing"),
        ("unnamed", "named by the recheck"),
        ("unnamed", "rejected"),
        ("unnamed", "dismissed"),
        ("automatic name", "automatic name gone"),
        ("merged by the recheck", "group gone"),
        ("named someone else", "nothing"),
        ("named someone else", "that voice forgotten"),
        ("merged into someone else", "nothing"),
        ("merged into someone else", "that voice forgotten"),
        ("merged into someone else", "group renamed"),
        ("line of a merged voice", "nothing"),
        ("line of a merged voice", "line given to someone else"),
        ("no single speaker", "nothing"),
    ] {
        let case = format!("{start}: {between}");
        let [blair, bo] = [(ANA, "Blair Example"), (BIA, "Bo Example")]
            .map(|(id, name)| Person::new(pid(id), name));
        let mut m = meeting(
            MA,
            1,
            vec![Speaker::new(sid(1), "t0"), Speaker::new(sid(2), "t0")],
        );
        let mut sample = confirmed_print(&blair.id, &basis(0), 5.0);
        sample.source.kind = VoiceprintKind::Captions;
        sample.source.meeting_id = Some(m.id.clone());
        sample.source.speaker_id = Some(sid(2));
        let mut given = Some("Alex Example");
        match start {
            "automatic name" => {
                set_automatic_name(&mut m.speakers[1], Some(ANA));
                // More audio than the words explain.
                sample.source.end = 7.5;
                given = None;
            }
            "merged into someone else" | "merged by the recheck" | "line of a merged voice" => {
                let merged = start == "line of a merged voice";
                m.speakers[0].assignment = Assignment::Confirmed;
                m.speakers[0].person_id = Some(if merged { &blair.id } else { &bo.id }.clone());
                let origin = if start == "merged by the recheck" {
                    GroupOrigin::Auto { score: 0.9 }
                } else {
                    GroupOrigin::User
                };
                let group = SpeakerGroup::new(sid(1), [sid(2)], origin);
                m.speaker_groups.push(group);
                if merged {
                    sample.source.speaker_id = Some(sid(1));
                    sample.source.start = 0.0;
                    sample.source.ranges = vec![[0.0, 2.0], [5.0, 7.0]];
                } else {
                    given = None;
                }
            }
            "named someone else" => {
                m.speakers[1].assignment = Assignment::Confirmed;
                m.speakers[1].person_id = Some(bo.id.clone());
                given = None;
            }
            "no single speaker" => {
                sample.source.kind = VoiceprintKind::Confirmation;
                sample.source.speaker_id = None;
                sample.source.start = 0.0;
            }
            _ => {}
        }
        let person = blair.id.clone();
        let (_tmp, lib) = setup(vec![(blair, Vec::new()), (bo, Vec::new())], vec![m]);
        lib.write(|tx| tx.upsert_voiceprints(&person, vec![sample.clone()]))
            .unwrap();
        if given.is_some() {
            attribute(&lib, &[1], given).unwrap();
        }
        let before = lib.load_voiceprints(&person).unwrap().embeddings;
        assert_eq!(before.len(), 1, "{case}");
        let edit = recorded_removal(&lib, &person, &sample.id);
        with_index(&lib, |tx, index| {
            let id = &mid(MA);
            match between {
                "rejected" => {
                    let who = Some(person.as_str());
                    reject_suggestion(tx, index, id, sid(2), who, MODEL, None)?;
                }
                "dismissed" => {
                    let fence = SpeakerFence::of(&tx.load_meeting(id)?);
                    dismiss_review(tx, index, id, sid(2), &fence)?;
                }
                "named by the recheck" | "automatic name gone" => {
                    let named = between == "named by the recheck";
                    tx.update_meeting(id, |m| {
                        set_automatic_name(&mut m.speakers[1], named.then_some(BIA));
                        Ok(())
                    })?;
                }
                "group gone" => {
                    tx.update_meeting(id, |m| {
                        m.speaker_groups.clear();
                        Ok(())
                    })?;
                }
                "that voice forgotten" => {
                    forget_voice(tx, index, BIA)?;
                }
                "group renamed" => {
                    name_speaker(tx, index, id, sid(1), "Casey Example", Vec::new(), MODEL)?;
                }
                _ => {}
            }
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{case}: {e}"));
        if between == "line given to someone else" {
            attribute(&lib, &[1], Some("Devon Example")).unwrap();
        }
        let recheck = ["named by the recheck", "automatic name gone", "group gone"];
        let allowed =
            (between == "nothing" && start != "no single speaker") || recheck.contains(&between);
        check_sample_undo(&lib, &person, edit, allowed.then_some(&before[..]), &case);
    }
}

#[test]
fn line_correction_names_one_line_without_touching_identity() {
    let (_tmp, lib) = corrected_setup();
    let vp_path = lib.person_dir(&pid(ANA)).join(paths::VOICEPRINTS_JSON);
    let voiceprints = fs::read(&vp_path).unwrap();
    let before = lib.load_meeting(&mid(MA)).unwrap();
    assert!(md(&lib, MA).contains("Ana Example: words of speaker S1 and another thought"));

    let m = attribute(&lib, &[2], Some(BIA_NAME)).unwrap();
    // The typed name created the person.
    let bia_id = find_person(&lib, BIA_NAME).unwrap().unwrap().id;
    assert_eq!(m.utterance_people.len(), 1);
    assert_eq!(m.utterance_people[0].person_id, bia_id);
    // Speakers, namespace, samples and the queue are untouched.
    assert_eq!(m.speakers, before.speakers);
    assert_eq!(m.speaker_namespace, before.speaker_namespace);
    assert_eq!(fs::read(&vp_path).unwrap(), voiceprints);
    assert_eq!(queued_jobs(&lib), 0);
    assert!(
        !lib.person_dir(&bia_id)
            .join(paths::VOICEPRINTS_JSON)
            .exists()
    );

    let who: Vec<(u32, Option<String>, bool)> = effective_attribution(&m)
        .into_iter()
        .map(|a| (a.segment_id, a.person_id.map(|p| p.to_string()), a.line))
        .collect();
    let bia = m.utterance_people[0].person_id.to_string();
    assert_eq!(
        who,
        [
            (0, Some(ANA.to_owned()), false),
            (1, None, false),
            (2, Some(bia.clone()), true)
        ]
    );
    // meeting.md splits the turn and names the line.
    let text = md(&lib, MA);
    assert!(
        text.contains("[00:00:00] Ana Example: words of speaker S1\n"),
        "{text}"
    );
    assert!(
        text.contains("[00:00:02] Bia Example: and another thought\n"),
        "{text}"
    );

    // The index follows: utterances, windows and meeting filters.
    let ana_hits = person_hits(&lib, "ana example");
    let bia_hits = person_hits(&lib, "bia example");
    assert_eq!(ana_hits, [(MA.to_owned(), 0, "Ana Example".to_owned())]);
    assert_eq!(bia_hits, [(MA.to_owned(), 2, BIA_NAME.to_owned())]);
    let idx = Index::open_readonly(lib.root()).unwrap();
    let windows = crate::index::meeting_windows(&m);
    assert_eq!(windows.len(), 3, "the corrected line is its own window");
    assert_eq!(
        windows[1].person_id.as_ref().map(PersonId::to_string),
        Some(bia.clone())
    );
    assert_eq!(
        idx.window_revision(&mid(MA)).unwrap(),
        Some(crate::index::window_revision(&windows))
    );
    let meetings = idx
        .search_meetings(&SearchQuery {
            person: Some("bia example".into()),
            ..SearchQuery::default()
        })
        .unwrap();
    assert_eq!(meetings.len(), 1);
    drop(idx);

    // A rebuild from the files gives the same rows.
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!(person_hits(&lib, "ana example"), ana_hits);
    assert_eq!(person_hits(&lib, "bia example"), bia_hits);
    assert_eq!(
        Index::open_readonly(lib.root())
            .unwrap()
            .window_revision(&mid(MA))
            .unwrap(),
        Some(crate::index::window_revision(&windows))
    );

    // Clearing restores the speaker's attribution.
    let m = attribute(&lib, &[2], None).unwrap();
    assert!(m.utterance_people.is_empty());
    assert!(md(&lib, MA).contains("Ana Example: words of speaker S1 and another thought"));
    assert!(person_hits(&lib, "bia example").is_empty());
    assert_eq!(fs::read(&vp_path).unwrap(), voiceprints);
    assert_eq!(queued_jobs(&lib), 0);
}

#[test]
fn line_corrections_are_refused_before_done_while_enriching_or_when_stale() {
    let (_tmp, lib) = corrected_setup();
    let set_status = |status: ProcessingStatus| {
        lib.write(|tx| {
            tx.update_meeting(&mid(MA), |m| {
                m.processing.status = status;
                Ok(())
            })
            .map(|_| ())
        })
        .unwrap();
    };
    set_status(ProcessingStatus::Analyzed);
    let err = attribute(&lib, &[2], Some(ANA)).unwrap_err();
    assert_eq!(err.code(), "library_busy");
    set_status(ProcessingStatus::Done);

    // An enrichment of the meeting is queued: refused until it ends.
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            queue.enqueue(
                tx,
                crate::queue::ENRICH_KIND,
                MA,
                serde_json::json!({ "meeting_id": MA }),
            )
        })
        .unwrap();
    let err = attribute(&lib, &[2], Some(ANA)).unwrap_err();
    assert_eq!(err.code(), "library_busy");
    lib.write(|tx| queue.set_state(tx, &job, crate::queue::JobState::Done, None))
        .unwrap();
    attribute(&lib, &[2], Some(ANA)).unwrap();

    // A fingerprint that no longer matches a segment changes nothing.
    let mut stale = fingerprints(&lib, &[1]);
    stale[0].text_sha256 = schema::sha256_hex(b"words said before reprocessing");
    let err = with_index(&lib, |tx, idx| {
        set_utterance_people(tx, idx, &mid(MA), &stale, Some(BIA_NAME), MODEL)
    })
    .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(err.to_string().contains("the transcript changed; reload"));
    let mut moved = fingerprints(&lib, &[1]);
    moved[0].start += 0.001;
    let err = with_index(&lib, |tx, idx| {
        set_utterance_people(tx, idx, &mid(MA), &moved, Some(BIA_NAME), MODEL)
    })
    .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(
        find_person(&lib, BIA_NAME).unwrap().is_none(),
        "no person created"
    );
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.utterance_people.len(), 1);
    assert_eq!(m.utterance_people[0].person_id, pid(ANA));
    // An unknown e-mail is not a new person.
    let err = attribute(&lib, &[1], Some("nobody@example.com")).unwrap_err();
    assert_eq!(err.code(), "not_found");
}

#[test]
fn line_label_allocation_reuses_a_gap_after_the_largest_number() {
    let mut labels = BTreeMap::from([
        ("P1".into(), pid(ANA)),
        (format!("P{}", u32::MAX), pid(BIA)),
    ]);
    let label = attribution::person_label(&mut labels, &pid(CAI));
    assert_eq!(label, "P2");
    assert_eq!(labels["P1"], pid(ANA));
    assert_eq!(labels[&label], pid(CAI));
}

#[test]
fn forgetting_a_person_removes_their_line_corrections_and_line_references() {
    let (_tmp, lib) = corrected_setup();
    attribute(&lib, &[2], Some(BIA_NAME)).unwrap();
    attribute(&lib, &[1], Some(ANA)).unwrap();
    let bia = find_person(&lib, BIA_NAME).unwrap().unwrap().id;
    lib.write(|tx| {
        tx.update_meeting(&mid(MA), |m| {
            m.enrichment = Some(schema::Enrichment {
                provider: "test".into(),
                model: None,
                requested_model: None,
                model_reported: false,
                created_at: schema::now(),
                stale: false,
                revision: crate::index::meeting_window_revision(m),
                attribution_revision: attribution_revision(m),
                line_people: [("P1".to_owned(), bia.clone()), ("P2".to_owned(), pid(ANA))]
                    .into_iter()
                    .collect(),
                summary: "{{P1}} agreed with {{P2}}.".into(),
                topics: Vec::new(),
                keywords: Vec::new(),
                tags: Vec::new(),
                decisions: vec![schema::Decision {
                    id: "d1".into(),
                    text: "{{P1}} decides".into(),
                    at_s: 0.0,
                    by_speaker: None,
                    by_name: Some("P1".into()),
                }],
                actions: Vec::new(),
                instructions: None,
                template_id: None,
                template_name: None,
            });
            Ok(())
        })
        .map(|_| ())
    })
    .unwrap();
    assert!(md(&lib, MA).contains("Bia Example agreed with Ana Example."));
    assert!(!md(&lib, MA).contains("predates"));
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert!(meeting_references_person(&m, &bia) && meeting_references_person(&m, &pid(ANA)));
    assert!(!meeting_references_person(&m, &pid(BIA)));

    with_index(&lib, |tx, idx| forget_person(tx, idx, BIA_NAME)).unwrap();
    let m = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(m.utterance_people.len(), 1);
    assert_eq!(m.utterance_people[0].person_id, pid(ANA));
    assert!(!meeting_references_person(&m, &bia));
    let e = m.enrichment.as_ref().unwrap();
    assert_eq!(e.line_people.keys().collect::<Vec<_>>(), ["P2"]);
    // The label itself is gone, so it can never name someone else later.
    assert_eq!(e.summary, "Unknown agreed with {{P2}}.");
    // Markdown, the MCP resource (same renderer) and the index say stale.
    assert!(e.stale && enrichment_is_stale(&m));
    let text = md(&lib, MA);
    assert!(text.contains("Unknown agreed with Ana Example."), "{text}");
    assert!(
        text.contains("predates changes to the transcript"),
        "{text}"
    );
    assert!(!text.contains(BIA_NAME), "{text}");
    assert!(person_hits(&lib, bia.as_str()).is_empty());
    let idx = Index::open_readonly(lib.root()).unwrap();
    let decisions = idx
        .list_decisions(&crate::index::DecisionQuery::default())
        .unwrap();
    assert_eq!(decisions.len(), 1);
    assert!(decisions[0].enrichment_stale);
    assert_eq!(decisions[0].text, "Unknown decides");
    assert_eq!(decisions[0].by.as_deref(), Some("Unknown"));
    assert_eq!(decisions[0].by_person_id, None);
}

#[test]
fn line_corrections_change_the_attribution_revision_and_stale_the_enrichment() {
    // A one-segment meeting: windows cannot split, only the attribution changes.
    let (_tmp, lib) = setup(Vec::new(), vec![meeting(MA, 10, vec![spk(1, None)])]);
    lib.write(|tx| tx.save_person(&Person::new(pid(ANA), "Ana Example")))
        .unwrap();
    lib.write(|tx| tx.save_person(&Person::new(pid(BIA), BIA_NAME)))
        .unwrap();
    let enrich_now = || {
        lib.write(|tx| {
            tx.update_meeting(&mid(MA), |m| {
                m.enrichment = Some(schema::Enrichment {
                    provider: "test".into(),
                    model: None,
                    requested_model: None,
                    model_reported: false,
                    created_at: schema::now(),
                    stale: false,
                    revision: crate::index::meeting_window_revision(m),
                    attribution_revision: attribution_revision(m),
                    line_people: Default::default(),
                    summary: "{{S1}} spoke.".into(),
                    topics: Vec::new(),
                    keywords: Vec::new(),
                    tags: Vec::new(),
                    decisions: Vec::new(),
                    actions: Vec::new(),
                    instructions: None,
                    template_id: None,
                    template_name: None,
                });
                Ok(())
            })
            .map(|_| ())
        })
        .unwrap();
        assert!(!enrichment_is_stale(&lib.load_meeting(&mid(MA)).unwrap()));
    };
    enrich_now();
    let before = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(attribution_revision(&before), "");

    let m = attribute(&lib, &[0], Some(ANA)).unwrap();
    assert_eq!(
        crate::index::meeting_window_revision(&m),
        crate::index::meeting_window_revision(&before)
    );
    assert_ne!(attribution_revision(&m), "");
    assert!(enrichment_is_stale(&m) && m.enrichment.as_ref().unwrap().stale);
    assert!(md(&lib, MA).contains("predates changes to the transcript"));

    // A → B on the same line stales a fresh enrichment again.
    enrich_now();
    let a = attribution_revision(&lib.load_meeting(&mid(MA)).unwrap());
    let m = attribute(&lib, &[0], Some(BIA)).unwrap();
    assert_ne!(attribution_revision(&m), a);
    assert!(enrichment_is_stale(&m));
    // Setting the same person again writes nothing.
    let again = attribute(&lib, &[0], Some(BIA)).unwrap();
    assert_eq!(again.updated_at, m.updated_at);
}

fn entry(seg: &Segment, person: &str) -> schema::UtterancePerson {
    let f = segment_fingerprint(seg);
    schema::UtterancePerson {
        track: f.track,
        start: f.start,
        end: f.end,
        text_sha256: f.text_sha256,
        person_id: pid(person),
        at: schema::now(),
        live_decision: None,
    }
}

#[test]
fn line_samples_allow_storage_rounding_in_long_recordings() {
    let start = 4096.256;
    let end = 4098.0003;
    let person = pid(ANA);
    let mut m = meeting(MA, 10, vec![spk(1, None)]);
    m.duration_s = end;
    m.segments[0].start = start;
    m.segments[0].end = end;
    m.speakers[0].clean_speech = vec![[start, end]];
    m.utterance_people = vec![entry(&m.segments[0], ANA)];
    let mut print = confirmed_print(&person, &basis(0), start);
    print.source.line = Some(segment_fingerprint(&m.segments[0]));
    print.source.ranges = vec![[start as f32, end as f32]];

    assert!(super::attribution::line_sample_supported(
        &m, &print, &person
    ));
    for bounds in [[start + 0.001, end], [start, end - 0.001]] {
        m.speakers[0].clean_speech = vec![bounds];
        assert!(!super::attribution::line_sample_supported(
            &m, &print, &person
        ));
    }
}

#[test]
fn reprocessing_moves_line_corrections_by_overlap_and_text_or_drops_them() {
    let mut m = meeting(MA, 10, vec![spk(1, None), spk(2, None), spk(1, None)]);
    m.segments[2].text = "third line".into();
    m.utterance_people = vec![
        entry(&m.segments[0], ANA),
        entry(&m.segments[1], BIA),
        entry(&m.segments[2], ANA),
    ];
    // New analysis: renumbered IDs; segment 0 unchanged, segment 1 shifted
    // by under half its length, segment 2 with other words.
    let mut new = m.segments.clone();
    for (i, s) in new.iter_mut().enumerate() {
        s.id = 10 + i as u32;
        s.speaker = None;
    }
    new[1].start += 0.8;
    new[1].end += 0.8;
    new[2].text = "third line, reworded".into();
    m.segments = new;
    let notes = reapply_utterance_people(&mut m);
    let kept: Vec<(u32, String)> = effective_attribution(&m)
        .into_iter()
        .filter(|a| a.line)
        .map(|a| (a.segment_id, a.person_id.unwrap().to_string()))
        .collect();
    assert_eq!(kept, [(10, ANA.to_owned()), (11, BIA.to_owned())]);
    assert_eq!(m.utterance_people[1].start, m.segments[1].start);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains(ANA) && notes[0].contains("00:00:10"),
        "{notes:?}"
    );

    // Shifted by more than half of either span: dropped.
    let mut far = m.clone();
    far.segments[1].start += 1.5;
    far.segments[1].end += 1.5;
    let notes = reapply_utterance_people(&mut far);
    assert_eq!(notes.len(), 1);
    assert_eq!(far.utterance_people.len(), 1);
}

/// [`voice_matches`] for `s` as a speaker of `m` (replacing the speaker
/// with its ID, or added to the meeting).
fn matches_of(
    people: &PeopleSamples,
    m: &Meeting,
    s: &Speaker,
    roster: Option<&BTreeSet<PersonId>>,
    t: Option<&Thresholds>,
    model: &str,
    limit: usize,
) -> Result<Vec<VoiceMatch>> {
    let mut m = m.clone();
    match m.speaker_mut(s.id) {
        Some(slot) => *slot = s.clone(),
        None => m.speakers.push(s.clone()),
    }
    voice_matches(people, &m, s.id, roster, t, model, limit)
}

#[test]
fn voice_matches_top_is_resolve_pick_with_and_without_roster() {
    let cid = "p-c3c3c3";
    let mut rng = Rng::new(31);
    let speakers: Vec<Speaker> = (1..=6)
        .map(|n| spk(n, Some(rng.voice((n % 3) as usize, 0.35))))
        .collect();
    let mut m = meeting(MA, 10, speakers);
    m.participants = vec![Participant {
        person_id: Some(pid(BIA)),
        evidence: vec!["calendar".into()],
        ..Default::default()
    }];
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), rng.voices(0, 3, 0.35)),
            (Person::new(pid(BIA), "Bia Example"), rng.voices(1, 3, 0.35)),
            (Person::new(pid(cid), "Cid Example"), rng.voices(2, 3, 0.35)),
        ],
        Vec::new(),
    );
    let people = load_person_samples(&lib, MODEL).unwrap();
    let roster = m.roster_person_ids(true);
    assert_eq!(roster, BTreeSet::from([pid(BIA)]));
    let t = Thresholds {
        margin: Some(0.06),
        ..thresholds()
    };
    for roster in [None, Some(&roster)] {
        for t in [None, Some(&t)] {
            let mut resolved = m.clone();
            resolve_meeting(&mut resolved, MODEL, &people, t, roster).unwrap();
            for s in &m.speakers {
                let matches = matches_of(&people, &m, s, roster, t, MODEL, 3).unwrap();
                assert_eq!(matches.len(), 3);
                let after = SpeakerState::of(resolved.speaker(s.id).unwrap());
                let res = identity::resolve(
                    &s.centroid.as_ref().unwrap().vector().unwrap(),
                    &people.for_meeting(&m.id),
                    &[],
                    t,
                    roster,
                );
                assert_eq!(Some(&matches[0].person_id), res.person_id.as_ref());
                assert_eq!(Some(matches[0].score), res.score);
                assert_eq!(matches[0].likely, res.assignment == Assignment::Auto);
                if after.assignment != Assignment::None {
                    assert_eq!(after.person_id.as_ref(), Some(&matches[0].person_id));
                }
                assert!(matches[1..].iter().all(|v| !v.likely));
            }
        }
    }
    let mut rejecting = m.speakers[0].clone();
    let top = matches_of(&people, &m, &rejecting, None, None, MODEL, 3).unwrap()[0]
        .person_id
        .clone();
    rejecting.rejected_person_ids.push(top.clone());
    let matches = matches_of(&people, &m, &rejecting, None, None, MODEL, 3).unwrap();
    assert_eq!(matches.len(), 2);
    assert!(matches.iter().all(|v| v.person_id != top));
    let silent = spk(9, None);
    assert!(
        matches_of(&people, &m, &silent, None, None, MODEL, 3)
            .unwrap()
            .is_empty()
    );
    assert!(
        matches_of(&people, &m, &m.speakers[0], None, None, "other-model", 3)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn voice_matches_likely_needs_auto_name_and_margin_over_the_full_pool() {
    let cosine = |x: f32| vec![x, (1.0 - x * x).sqrt()];
    let mut s = spk(1, Some(vec![1.0, 0.0]));
    s.assignment = Assignment::Suggested;
    s.suggestion = Some(Suggestion {
        person_id: pid(BIA),
        score: 0.93,
    });
    let m = meeting(MA, 10, vec![s.clone()]);
    let lib_with = |bia: f32| {
        setup(
            vec![
                (Person::new(pid(ANA), "Ana Example"), vec![cosine(0.95)]),
                (Person::new(pid(BIA), "Bia Example"), vec![cosine(bia)]),
            ],
            Vec::new(),
        )
    };
    let t = thresholds();
    let likely = |people: &PeopleSamples, t: Option<&Thresholds>, limit| {
        matches_of(people, &m, &s, None, t, MODEL, limit)
            .unwrap()
            .iter()
            .map(|v| v.likely)
            .collect::<Vec<_>>()
    };

    // Two near ties above auto_name: no badge, even when only one is shown.
    let (_tmp, lib) = lib_with(0.93);
    let people = load_person_samples(&lib, MODEL).unwrap();
    assert_eq!(likely(&people, Some(&t), 3), [false, false]);
    assert_eq!(likely(&people, Some(&t), 1), [false]);
    let matches = matches_of(&people, &m, &s, None, Some(&t), MODEL, 3).unwrap();
    assert_eq!(
        matches
            .iter()
            .map(|v| (v.person_id.clone(), v.current_suggestion))
            .collect::<Vec<_>>(),
        [(pid(ANA), false), (pid(BIA), true)]
    );
    assert!((matches[0].score - 0.95).abs() < 1e-5);

    // A clear lead: the top row only, also behind --limit 1; never without thresholds.
    let (_tmp, lib) = lib_with(0.5);
    let people = load_person_samples(&lib, MODEL).unwrap();
    assert_eq!(likely(&people, Some(&t), 3), [true, false]);
    assert_eq!(likely(&people, Some(&t), 1), [true]);
    assert_eq!(likely(&people, None, 3), [false, false]);
    let suggest_only = Thresholds {
        auto_name: None,
        ..t
    };
    assert_eq!(likely(&people, Some(&suggest_only), 3), [false, false]);
}

#[test]
fn confirmed_speaker_does_not_match_its_own_samples() {
    let mut s1 = spk(1, Some(basis(0)));
    s1.assignment = Assignment::Confirmed;
    s1.person_id = Some(pid(ANA));
    let m = meeting(MA, 10, vec![s1.clone()]);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![tilted()]),
            (Person::new(pid(BIA), "Bia Example"), vec![basis(1)]),
        ],
        vec![m.clone()],
    );
    let own = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m,
        &basis(0),
        0.0,
        2.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![own]))
        .unwrap();
    let people = load_person_samples(&lib, MODEL).unwrap();
    let tilt = identity::cosine(&basis(0), &tilted());

    let matches = matches_of(&people, &m, &s1, None, None, MODEL, 3).unwrap();
    assert_eq!(matches[0].person_id, pid(ANA));
    assert!(
        (matches[0].score - tilt).abs() < 1e-5,
        "only samples from other meetings: {}",
        matches[0].score
    );
    assert!(matches.iter().all(|v| !v.current_suggestion));

    // The same voice unconfirmed is matched against the meeting's pool, own sample included.
    let mut open = s1;
    open.assignment = Assignment::None;
    open.person_id = None;
    let matches = matches_of(&people, &m, &open, None, None, MODEL, 3).unwrap();
    assert!((matches[0].score - (1.0 + tilt) / 2.0).abs() < 1e-5);
}

#[test]
fn forgetting_requests_reevaluation_for_every_affected_model() {
    let mut rng = Rng::new(3);
    let mut s1 = spk(1, Some(rng.voice(0, 0.03)));
    s1.assignment = Assignment::Auto;
    s1.person_id = Some(pid(ANA));
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), rng.voices(0, 2, 0.03))],
        vec![meeting(MA, 10, vec![s1])],
    );
    // A pending pass of another model must not keep the forgotten voice.
    lib.write(|tx| crate::learning::request(tx, "other-embedder", Some(&mid(MB))))
        .unwrap();
    let out = with_index(&lib, |tx, idx| forget_person(tx, idx, ANA)).unwrap();
    let jobs: Vec<_> = out.learning.iter().map(|r| r.job_id.clone()).collect();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert!(jobs.contains(&crate::learning::job_id(MODEL)));
    assert!(out.learning.iter().all(|r| r.source_meeting.is_none()));
    let mine = crate::learning::status(&lib, MODEL).unwrap().unwrap();
    assert_eq!(mine.requested, 1);
    assert!(mine.source_meetings.is_empty());
    let other = crate::learning::status(&lib, "other-embedder")
        .unwrap()
        .unwrap();
    assert_eq!(other.requested, 2);
    assert_eq!(other.source_meetings, vec![mid(MB)]);
}

#[test]
fn a_line_only_correction_requests_no_reevaluation() {
    let (_tmp, lib) = corrected_setup();
    attribute(&lib, &[2], Some(BIA_NAME)).unwrap();
    assert!(crate::learning::status(&lib, MODEL).unwrap().is_none());
    // Naming the speaker does.
    let out = with_index(&lib, |tx, idx| {
        name_speaker(tx, idx, &mid(MA), sid(2), BIA_NAME, Vec::new(), MODEL)
    })
    .unwrap();
    assert_eq!(out.learning.generation, 1);
    assert_eq!(out.learning.source_meeting, Some(mid(MA)));
}

/// The picker's "likely" badge is the publication policy: a voice known
/// only from weak samples is no likely match although the ordinary pool
/// would auto-name it, and resolution then suggests rather than names.
#[test]
fn likely_and_resolution_follow_the_confirmed_evidence_gate() {
    let s = spk(1, Some(basis(0)));
    let m = meeting(MA, 10, vec![s.clone()]);
    let mut other = meeting(MB, 11, vec![spk(1, None)]);
    other.segments[0].end = 5.0;
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![other.clone()],
    );
    let weak: Vec<Voiceprint> = [0.0, 3.0]
        .into_iter()
        .map(|start| {
            new_voiceprint(
                &pid(ANA),
                MODEL,
                &other,
                &basis(0),
                start,
                start + 2.0,
                VoiceprintKind::Captions,
                Strength::Weak,
            )
        })
        .collect();
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), weak))
        .unwrap();
    let people = load_person_samples(&lib, MODEL).unwrap();
    let t = thresholds();
    let ordinary = identity::resolve(&basis(0), &people.for_meeting(&m.id), &[], Some(&t), None);
    assert_eq!(ordinary.assignment, Assignment::Auto);
    let matches = matches_of(&people, &m, &s, None, Some(&t), MODEL, 3).unwrap();
    assert_eq!(matches[0].person_id, pid(ANA));
    assert!(!matches[0].likely);
    let mut resolved = m.clone();
    resolve_meeting(&mut resolved, MODEL, &people, Some(&t), None).unwrap();
    let r = resolved.speaker(sid(1)).unwrap();
    assert_eq!(r.assignment, Assignment::Suggested);
    assert_eq!(r.suggestion.as_ref().unwrap().person_id, pid(ANA));
    // Already auto-named Ana: kept, and shown as likely.
    let mut named = s.clone();
    named.assignment = Assignment::Auto;
    named.person_id = Some(pid(ANA));
    let matches = matches_of(&people, &m, &named, None, Some(&t), MODEL, 3).unwrap();
    assert!(matches[0].likely);
}

mod global_identity;
mod grouping;
mod live;
mod person;
mod review;
mod saved_voices;
mod templates;
mod transcript;
fn seed_search_approval(lib: &Library, id: &MeetingId, state: crate::queue::JobState) {
    lib.write(|tx| {
        let queue = crate::queue::Queue::open(tx.root())?;
        let job = crate::queue::request_vectors(tx, id, Some("original-narrow-destination"))?;
        queue.set_state(tx, &job, state, Some("synthetic previous attempt".into()))
    })
    .unwrap();
}

fn assert_search_refresh_preserved(lib: &Library, id: &MeetingId) {
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    let job = queue
        .get(&crate::queue::JobId::for_key(
            crate::queue::VECTORS_KIND,
            id.as_str(),
        ))
        .unwrap();
    assert_eq!(job.state, crate::queue::JobState::Queued);
    assert_eq!(
        job.input["search_confirmation"],
        "original-narrow-destination"
    );
    let index = crate::index::Index::open_readonly(lib.root()).unwrap();
    assert_eq!(
        job.input["search_revision"].as_str(),
        index.window_revision(id).unwrap().as_deref()
    );
}

#[test]
fn review_history_requeues_finished_search_without_widening_approval() {
    use crate::queue::JobState;
    for state in [JobState::Failed, JobState::Done] {
        let a = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
        let line = segment_fingerprint(&a.segments[0]);
        let (_tmp, lib) = setup(
            vec![(Person::new(pid(ANA), "Rina Example"), vec![])],
            vec![a],
        );
        let (_, edit) = with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, index| {
                set_utterance_people(tx, index, &mid(MA), &[line], Some(ANA), MODEL)
            })
        })
        .unwrap();
        seed_search_approval(&lib, &mid(MA), state);
        edit.unwrap().replay(&lib, false).unwrap();
        assert_search_refresh_preserved(&lib, &mid(MA));
    }
}

#[test]
fn kept_revision_hash_matches_legacy_v040_nine_tuple_when_no_closer_person() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let m_a = lib.load_meeting(&mid(MA)).unwrap();
    let s1 = m_a.speaker(sid(1)).unwrap();
    let mut prints = lib.load_voiceprints(&ana).unwrap().embeddings;
    prints.sort_by(|a, b| a.id.cmp(&b.id));
    let evidence: Vec<_> = prints
        .iter()
        .filter(|p| p.source.meeting_id.as_ref() != Some(&m_a.id))
        .map(|p| (&p.id, &p.vector_b64, &p.source))
        .collect();
    // Exact v0.4.0 9-tuple serialization before `closer_person` existed.
    let legacy_revision = crate::ops::identity_review::review_revision(&(
        &m_a.id,
        &m_a.speaker_namespace,
        &m_a.recording.as_ref().map(|r| r.sha256.clone()),
        s1.id,
        &ana,
        s1.centroid.as_ref().unwrap(),
        &super::group_of(&m_a, s1.id).cloned(),
        0.35_f32,
        evidence,
    ))
    .unwrap();
    let mut kept = BTreeMap::new();
    kept.insert(format!("{MA}/S1/{MODEL}"), legacy_revision.clone());
    crate::fsutil::write_json_atomic(&lib.person_dir(&ana).join(IDENTITY_CHECKS_FILE), &kept)
        .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert!(
        checks.alerts.is_empty(),
        "v0.4.0 kept decision must not reopen on upgrade"
    );
    assert_eq!(checks.kept.len(), 1);
    assert_eq!(checks.kept[0].decision.revision, legacy_revision);
}

#[test]
fn unconfirm_speaker_preflights_before_dropping_samples_when_touched_profile_unreadable() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let mut ma = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    ma.speakers[1].assignment = Assignment::Auto;
    ma.speakers[1].person_id = Some(bia.clone());
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            ma,
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let alert = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .alerts
        .remove(0);
    lib.write(|tx| keep_identification(tx, &alert.decision, &config))
        .unwrap();

    let before_meeting = lib.load_meeting(&mid(MA)).unwrap();
    let before_vps = lib.load_voiceprints(&ana).unwrap();
    let kept_path = lib.person_dir(&ana).join(IDENTITY_CHECKS_FILE);
    let before_kept = std::fs::read(&kept_path).unwrap();

    // Corrupt Bia's profile, which `stage_weak_samples_with_base` touches
    // because S2 in MA is Auto-named as Bia, so preflight fails after
    // staging Ana's cleanup and before writing any file.
    std::fs::write(
        lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON),
        "{not valid json",
    )
    .unwrap();

    let err = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(!err.to_string().is_empty());

    // Meeting confirmation, voiceprints, and kept decision all remain intact.
    assert_eq!(
        lib.load_meeting(&mid(MA))
            .unwrap()
            .speaker(sid(1))
            .unwrap()
            .assignment,
        before_meeting.speaker(sid(1)).unwrap().assignment
    );
    assert_eq!(lib.load_voiceprints(&ana).unwrap(), before_vps);
    assert_eq!(std::fs::read(&kept_path).unwrap(), before_kept);
}

#[test]
fn remove_voice_sample_rejects_embedded_person_id_mismatch_without_touching_files() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![],
    );
    let vp_a = Voiceprint {
        id: "vp-in-a".into(),
        model: MODEL.into(),
        dim: basis(0).len(),
        vector_b64: schema::encode_vector(&basis(0)),
        source: VoiceprintSource {
            sha256: Some("aa".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    let vp_b = Voiceprint {
        id: "vp-in-b".into(),
        ..vp_a.clone()
    };
    lib.write(|tx| tx.upsert_voiceprints(&bia, vec![vp_b]))
        .unwrap();
    // Write a malformed voiceprints.json inside Ana's folder claiming person_id = Bia.
    let mut forged = Voiceprints::empty(bia.clone());
    forged.embeddings.push(vp_a);
    let a_path = lib.person_dir(&ana).join(crate::paths::VOICEPRINTS_JSON);
    let b_path = lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON);
    crate::fsutil::write_json_atomic(&a_path, &forged).unwrap();
    let a_bytes = std::fs::read(&a_path).unwrap();
    let b_bytes = std::fs::read(&b_path).unwrap();

    let err = lib
        .write(|tx| remove_voice_sample(tx, &ana, "vp-in-a"))
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert_eq!(std::fs::read(&a_path).unwrap(), a_bytes);
    assert_eq!(std::fs::read(&b_path).unwrap(), b_bytes);
}

#[test]
fn sample_outlier_keep_reopen_undo_and_auto_reopen_on_closer_person() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![],
    );
    let mk_enroll = |id: &str, sha: &str, vec: &[f32]| Voiceprint {
        id: id.into(),
        model: MODEL.into(),
        dim: vec.len(),
        vector_b64: schema::encode_vector(vec),
        source: VoiceprintSource {
            sha256: Some(sha.repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &ana,
            vec![
                mk_enroll("vp-good-1", "11", &basis(0)),
                mk_enroll("vp-good-2", "22", &basis(0)),
                mk_enroll("vp-good-3", "33", &basis(0)),
                mk_enroll("vp-bad", "44", &basis(1)),
            ],
        )
    })
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(checks.sample_outliers.len(), 1);
    assert_eq!(checks.groups.len(), 1);
    assert_eq!(review_count(&lib, &config).unwrap(), 1);
    let decision = checks.sample_outliers[0].decision();

    // Keep sample clears it from active outliers, groups, and review_count.
    let ((), edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            keep_sample_outlier(tx, &decision, &config)
        })
    })
    .unwrap();
    let after_keep = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert!(after_keep.sample_outliers.is_empty());
    assert!(after_keep.groups.is_empty());
    assert_eq!(after_keep.kept_sample_outliers.len(), 1);
    assert_eq!(review_count(&lib, &config).unwrap(), 0);

    // Undo restores the active outlier, Redo keeps it again.
    let mut edit = edit.expect("keep_sample_outlier yields undo receipt");
    edit.replay(&lib, false).unwrap();
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .sample_outliers
            .len(),
        1
    );
    edit.replay(&lib, true).unwrap();
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept_sample_outliers
            .len(),
        1
    );

    // Explicit reopen_sample_outlier brings it back.
    let reopened = lib
        .write(|tx| reopen_sample_outlier(tx, &ana, "vp-bad", MODEL))
        .unwrap();
    assert_eq!(reopened, 1);
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .sample_outliers
            .len(),
        1
    );

    // Keep again, then teach Bia the outlier's voice -> auto-reopens with closer_person!
    lib.write(|tx| keep_sample_outlier(tx, &decision, &config))
        .unwrap();
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &bia,
            vec![
                mk_enroll("vp-bia-1", "55", &basis(1)),
                mk_enroll("vp-bia-2", "66", &basis(1)),
            ],
        )
    })
    .unwrap();
    let auto_reopened = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(auto_reopened.sample_outliers.len(), 1);
    assert!(auto_reopened.kept_sample_outliers.is_empty());
    assert_eq!(
        auto_reopened.sample_outliers[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&bia)
    );
}

#[test]
fn remove_voice_sample_refuses_live_auto_sample_and_allows_non_live_weak_sample() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    m.speakers[0].assignment = Assignment::Auto;
    m.speakers[0].person_id = Some(ana.clone());
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let weak = weak_sample(&loaded, sid(1), &ana).unwrap().unwrap();
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![weak.clone()]))
        .unwrap();

    // Live weak auto sample is refused.
    let err = lib
        .write(|tx| remove_voice_sample(tx, &ana, &weak.id))
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 1);

    // Once the speaker is no longer auto-named as Ana, removal succeeds and stays gone
    // even after another speaker in the same meeting changes and runs sync_weak_samples.
    with_index(&lib, |tx, index| {
        let mut m = tx.library().load_meeting(&mid(MA))?;
        m.speaker_mut(sid(1)).unwrap().assignment = Assignment::None;
        m.speaker_mut(sid(1)).unwrap().person_id = None;
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)
    })
    .unwrap();
    lib.write(|tx| remove_voice_sample(tx, &ana, &weak.id))
        .unwrap();
    assert!(lib.load_voiceprints(&ana).unwrap().embeddings.is_empty());

    // Unrelated speaker edit runs sync_weak_samples; the removed weak sample stays gone.
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(2), BIA, vec![], MODEL)
    })
    .unwrap();
    assert!(lib.load_voiceprints(&ana).unwrap().embeddings.is_empty());
}

#[test]
fn closer_person_strong_trigger_ignores_single_recording_shadow_candidate() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid("p-c3c3c3");
    let v_query = [0.0, 1.0, 0.0, 0.0];
    let v_self = [1.0, 0.0, 0.0, 0.0];
    // Candidate B: cos = 0.99 but only 1 recording; Candidate C: cos = 0.95 with 2 recordings.
    let v_b = [0.0, 0.99, (1.0_f32 - 0.99 * 0.99).sqrt(), 0.0];
    let v_c = [0.0, 0.95, 0.0, (1.0_f32 - 0.95 * 0.95).sqrt()];
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(v_query.to_vec()))]),
            meeting(MB, 3, vec![spk(1, Some(v_self.to_vec()))]),
        ],
    );
    for id in [MA, MB] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mk_vp = |_person: &PersonId, id: &str, sha: &str, v: &[f32]| Voiceprint {
        id: id.into(),
        model: MODEL.into(),
        dim: v.len(),
        vector_b64: schema::encode_vector(v),
        source: VoiceprintSource {
            sha256: Some(sha.repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(&bia, vec![mk_vp(&bia, "vp-b1", "b1", &v_b)])?;
        tx.upsert_voiceprints(
            &cai,
            vec![
                mk_vp(&cai, "vp-c1", "c1", &v_c),
                mk_vp(&cai, "vp-c2", "c2", &v_c),
            ],
        )?;
        Ok(())
    })
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(checks.alerts.len(), 1);
    assert_eq!(
        checks.alerts[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&cai),
        "single-recording candidate B must not shadow 2-recording candidate C"
    );

    // Replace MA's confirmation sample with a standalone enrollment outlier on Ana
    // (1 self reference MB + 1 enrollment outlier) and verify the same candidate rule.
    with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![mk_vp(&ana, "vp-a-outlier", "a9", &v_query)]))
        .unwrap();
    let outlier_checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    let enroll_outlier = outlier_checks
        .sample_outliers
        .iter()
        .find(|o| o.sample_id == "vp-a-outlier")
        .expect("enrollment sample outlier should also trigger for C");
    assert_eq!(
        enroll_outlier.closer_person.as_ref().map(|c| &c.person_id),
        Some(&cai)
    );
}

#[test]
fn closer_person_respects_speaker_and_group_rejections_including_legacy_index() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let mut m_a = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(1)))]);
    // Reject Bia on member S2 only, and group S2 under kept S1.
    m_a.speakers[1].rejected_person_ids.push(bia.clone());
    m_a.speaker_groups.push(schema::SpeakerGroup {
        id: "G1".into(),
        kept: sid(1),
        members: vec![sid(2)],
        origin: schema::GroupOrigin::User,
        at: schema::now(),
    });
    let mut m_own = meeting(MB, 3, vec![spk(1, Some(basis(1)))]);
    m_own.speakers[0].rejected_person_ids.push(bia.clone());

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            m_a,
            m_own,
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
            meeting(ME, 6, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD, ME] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    lib.write(|tx| {
        let bia_prints: Vec<_> = ["m-009101", "m-009102"]
            .into_iter()
            .map(|id| {
                new_voiceprint(
                    &bia,
                    MODEL,
                    &meeting(id, 7, vec![]),
                    &basis(1),
                    0.0,
                    3.0,
                    VoiceprintKind::Confirmation,
                    Strength::Confirmed,
                )
            })
            .collect();
        tx.upsert_voiceprints(&bia, bia_prints)
    })
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let direct = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(direct.alerts.len(), 2);
    for alert in &direct.alerts {
        assert!(
            alert.closer_person.is_none(),
            "rejected candidate Bia must not be offered for {} {}",
            alert.decision.meeting_id,
            alert.decision.speaker_id
        );
    }
    let indexed = review_work(&lib, &config).unwrap().identity_checks.unwrap();
    assert_eq!(indexed, direct);

    // Strip `rejected` and `grouping_revision` from indexed `check_evidence` JSON
    // to simulate an un-rebuilt v0.4.0 index, and verify legacy fallback still
    // honours rejections and populates `speaker_fence`.
    let conn = rusqlite::Connection::open(crate::index::Index::path(lib.root())).unwrap();
    let rows: Vec<(String, String, String)> = {
        let mut stmt = conn
            .prepare("SELECT meeting_id, speaker_id, check_evidence FROM speakers WHERE check_evidence IS NOT NULL")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    for (m_id, s_id, raw) in rows {
        let mut v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("rejected");
        obj.remove("grouping_revision");
        conn.execute(
            "UPDATE speakers SET check_evidence = ?1 WHERE meeting_id = ?2 AND speaker_id = ?3",
            rusqlite::params![v.to_string(), m_id, s_id],
        )
        .unwrap();
    }
    drop(conn);

    let legacy_indexed = review_work(&lib, &config).unwrap().identity_checks.unwrap();
    assert_eq!(legacy_indexed, direct);
    for alert in &legacy_indexed.alerts {
        let m = lib.load_meeting(&alert.decision.meeting_id).unwrap();
        assert_eq!(alert.speaker_fence, SpeakerFence::of(&m));
    }
    let grouped_alert = legacy_indexed
        .alerts
        .iter()
        .find(|a| a.decision.meeting_id == mid(MA))
        .unwrap();
    assert!(!grouped_alert.speaker_fence.grouping_revision.is_empty());
}

#[test]
fn a_person_whose_voice_matches_is_checked_without_the_other_profiles() {
    let ids = [MA, MB, MC, MD];
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![]),
            (Person::new(pid(CAI), "Cai Example"), vec![basis(1)]),
        ],
        ids.map(|id| meeting(id, 2, vec![spk(1, Some(basis(0)))]))
            .into(),
    );
    for id in ids {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let voice = lib.person_dir(&pid(CAI)).join(paths::VOICEPRINTS_JSON);
    std::fs::write(voice, "{broken").unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks_for_person_indexed(&lib, &pid(ANA), &config).unwrap();
    assert_eq!((checks.compared, checks.unreadable_profiles), (4, 0));
}

#[test]
fn identity_checks_fast_empty_person_and_skips_unreadable_unrelated_profile() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid("p-c3c3c3");
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    // Corrupt Cai's voiceprints.json.
    std::fs::write(
        lib.person_dir(&cai).join(crate::paths::VOICEPRINTS_JSON),
        "{broken",
    )
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    // Bia has no voice samples: returns empty immediately without failing on Cai.
    let empty_direct = identity_checks(&lib, Some(&bia), &config).unwrap();
    assert!(empty_direct.alerts.is_empty());
    assert_eq!(empty_direct.unreadable_profiles, 0);
    let empty_indexed = identity_checks_for_person_indexed(&lib, &bia, &config).unwrap();
    assert_eq!(empty_indexed, empty_direct);

    // Ana's checks and keep_identification succeed despite Cai being unreadable.
    let ana_checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(ana_checks.alerts.len(), 1);
    assert_eq!(ana_checks.unreadable_profiles, 1);
    let ana_indexed = identity_checks_for_person_indexed(&lib, &ana, &config).unwrap();
    assert_eq!(ana_indexed, ana_checks);

    lib.write(|tx| keep_identification(tx, &ana_checks.alerts[0].decision, &config))
        .unwrap();
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .kept
            .len(),
        1
    );
}

#[test]
fn closer_person_threshold_boundaries_uncalibrated_and_calibrated() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    // Ana has 1 reference at [1, 0], speaker in MA has [0, 1] (self score = 0.0).
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(vec![0.0, 1.0, 0.0]))]),
            meeting(MB, 3, vec![spk(1, Some(vec![1.0, 0.0, 0.0]))]),
        ],
    );
    for id in [MA, MB] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let set_bia_cos = |cos: f32| {
        let v = [0.0_f32, cos, (1.0 - cos * cos).sqrt()];
        let mk = |id: &str, sha: &str| Voiceprint {
            id: id.into(),
            model: MODEL.into(),
            dim: 3,
            vector_b64: schema::encode_vector(&v),
            source: VoiceprintSource {
                sha256: Some(sha.repeat(32)),
                ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        lib.write(|tx| {
            let mut vps = Voiceprints::empty(bia.clone());
            vps.embeddings = vec![mk("vp-b1", "b1"), mk("vp-b2", "b2")];
            tx.save_voiceprints(&vps)
        })
        .unwrap();
    };

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    // Uncalibrated strong_floor = 0.65: 0.64 does NOT trigger, 0.65 DOES trigger.
    set_bia_cos(0.64);
    assert!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .is_empty()
    );
    set_bia_cos(0.65);
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .len(),
        1
    );

    // Calibrated auto_name = 0.60 lowers strong_floor to 0.60 so 0.64 triggers.
    config.identity.insert(
        MODEL.into(),
        crate::config::Thresholds {
            suggest: Some(0.50),
            auto_name: Some(0.60),
            margin: Some(0.12),
            ..Default::default()
        },
    );
    set_bia_cos(0.64);
    assert_eq!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .len(),
        1
    );
    set_bia_cos(0.59);
    assert!(
        identity_checks(&lib, Some(&ana), &config)
            .unwrap()
            .alerts
            .is_empty()
    );
}

#[test]
fn unconfirm_speaker_redirects_group_separates_caption_proven_and_drops_multi_model() {
    let ana = pid(ANA);
    // S1 (kept, confirmed as Ana) grouped with S2 (confirmed as Ana) and S3 (caption-proven as Ana).
    let mut m = meeting(
        MA,
        2,
        vec![
            spk(1, Some(basis(0))),
            spk(2, Some(basis(0))),
            spk(3, Some(basis(0))),
        ],
    );
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());
    m.speakers[1].assignment = Assignment::Confirmed;
    m.speakers[1].person_id = Some(ana.clone());
    m.speakers[2].assignment = Assignment::Auto;
    m.speakers[2].person_id = Some(ana.clone());
    m.speaker_groups.push(schema::SpeakerGroup {
        id: "G1".into(),
        kept: sid(1),
        members: vec![sid(2), sid(3)],
        origin: schema::GroupOrigin::User,
        at: schema::now(),
    });
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let other_model = "other-embed-model";
    let mut s1_m1 = new_voiceprint(
        &ana,
        MODEL,
        &loaded,
        &basis(0),
        0.0,
        2.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    s1_m1.source.set_speaker(&loaded, sid(1));
    let mut s1_m2 = new_voiceprint(
        &ana,
        other_model,
        &loaded,
        &basis(0),
        0.0,
        2.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    s1_m2.source.set_speaker(&loaded, sid(1));
    let mut s3_cap = new_voiceprint(
        &ana,
        MODEL,
        &loaded,
        &basis(0),
        0.0,
        2.0,
        VoiceprintKind::Captions,
        Strength::Weak,
    );
    s3_cap.source.set_speaker(&loaded, sid(3));
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![s1_m1, s1_m2, s3_cap]))
        .unwrap();

    // Unconfirm through grouped member S2 -> redirects to S1, separates caption-proven S3,
    // drops S1's samples on BOTH models, and requests reidentify for both models.
    let outcome = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(2), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(outcome.speaker_id, sid(1));
    assert_eq!(outcome.redirected_from, Some(sid(2)));
    assert_eq!(outcome.samples_removed, 2);
    assert_eq!(outcome.separated.len(), 1);
    assert_eq!(outcome.separated[0].speaker_id, sid(3));
    assert_eq!(outcome.separated[0].reason, SeparationReason::Captions);

    let after = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(after.speaker(sid(1)).unwrap().assignment, Assignment::None);
    assert_eq!(after.speaker(sid(2)).unwrap().assignment, Assignment::None);
    assert_eq!(after.speaker(sid(3)).unwrap().assignment, Assignment::Auto);
    assert!(!is_grouped_member(&after, sid(3)));
    // S1's samples on both models were removed; only separated caption-proven S3's samples remain on Ana.
    let remaining = lib.load_voiceprints(&ana).unwrap().embeddings;
    assert!(!remaining.is_empty());
    assert!(
        remaining
            .iter()
            .all(|e| e.source.speaker_id == Some(sid(3))),
        "only separated S3 should keep samples on Ana, got {remaining:?}"
    );

    // Both MODEL and other_model got reidentify requests.
    let jobs = crate::queue::Queue::open(lib.root())
        .unwrap()
        .list(crate::learning::REIDENTIFY_KIND)
        .unwrap();
    let models: BTreeSet<String> = jobs
        .iter()
        .filter_map(|j| crate::learning::ReidentifyInput::of(j).map(|i| i.model))
        .collect();
    assert!(models.contains(MODEL));
    assert!(models.contains(other_model));
}

#[test]
fn remove_voice_sample_learning_reports_removed_samples_model() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![],
    );
    // Queue an alphabetically earlier model first.
    lib.write(|tx| crate::learning::request(tx, "aaa-earlier-model", None))
        .unwrap();
    let vp = Voiceprint {
        id: "vp-zzz".into(),
        model: "zzz-sample-model".into(),
        dim: 2,
        vector_b64: schema::encode_vector(&[1.0, 0.0]),
        source: VoiceprintSource {
            sha256: Some("cc".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![vp]))
        .unwrap();

    let outcome = lib
        .write(|tx| remove_voice_sample(tx, &ana, "vp-zzz"))
        .unwrap();
    let job = crate::queue::Queue::open(lib.root())
        .unwrap()
        .get(&outcome.learning.job_id)
        .unwrap();
    assert_eq!(
        crate::learning::ReidentifyInput::of(&job).unwrap().model,
        "zzz-sample-model"
    );
}

#[test]
fn group_checks_respects_speaker_namespace_and_group_members() {
    let ana = pid(ANA);
    let mut m_outlier = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(1)))]);
    m_outlier.speaker_namespace = "ns-new".into();
    m_outlier.speakers[0].assignment = Assignment::Confirmed;
    m_outlier.speakers[0].person_id = Some(ana.clone());
    m_outlier.speakers[1].assignment = Assignment::Confirmed;
    m_outlier.speakers[1].person_id = Some(ana.clone());
    m_outlier.speaker_groups.push(schema::SpeakerGroup {
        id: "G1".into(),
        kept: sid(1),
        members: vec![sid(2)],
        origin: schema::GroupOrigin::User,
        at: schema::now(),
    });
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            m_outlier,
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let loaded_a = lib.load_meeting(&mid(MA)).unwrap();
    // Member S2 clip in the CURRENT namespace ("ns-new") must be covered by kept S1's alert.
    let mut member_current = new_voiceprint(
        &ana,
        MODEL,
        &loaded_a,
        &basis(1),
        0.0,
        2.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    member_current.id = "vp-member-current".into();
    member_current.source.speaker_id = Some(sid(2));
    member_current.source.speaker_namespace = "ns-new".into();

    // Stale S1 clip from an OLD namespace ("ns-old") must NOT be suppressed by S1's "ns-new" alert.
    let mut stale_old_ns = new_voiceprint(
        &ana,
        MODEL,
        &loaded_a,
        &basis(1),
        2.0,
        4.0,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    stale_old_ns.id = "vp-stale-old-ns".into();
    stale_old_ns.source.speaker_id = Some(sid(1));
    stale_old_ns.source.speaker_namespace = "ns-old".into();

    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![member_current, stale_old_ns]))
        .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(checks.alerts.len(), 1);
    assert_eq!(checks.groups.len(), 1);
    let standalone_ids: Vec<&str> = checks.groups[0]
        .sample_outlier_indices
        .iter()
        .map(|&ix| checks.sample_outliers[ix].sample_id.as_str())
        .collect();
    assert!(
        !standalone_ids.contains(&"vp-member-current"),
        "grouped member sample in current namespace must be deduplicated by kept alert: {standalone_ids:?}"
    );
    assert!(
        standalone_ids.contains(&"vp-stale-old-ns"),
        "stale sample from an older diarization namespace must surface as standalone outlier: {standalone_ids:?}"
    );
}

#[test]
fn unconfirm_refuses_mismatched_candidate_owner_leaving_three_profiles_and_meeting_unchanged() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());
    // Also place S2 as Auto -> Bia so we exercise weak-sample reconciliation preflight too.
    m.speakers[1].assignment = Assignment::Auto;
    m.speakers[1].person_id = Some(bia.clone());

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let ana_vp = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded, sid(1));
        p
    };
    let cai_vp = Voiceprint {
        id: "vp-cai-legit".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: schema::encode_vector(&basis(3)),
        source: VoiceprintSource {
            sha256: Some("ca".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(&ana, vec![ana_vp])?;
        tx.upsert_voiceprints(&cai, vec![cai_vp])?;
        Ok(())
    })
    .unwrap();

    // Tamper Bia's voiceprints.json so its embedded person_id points at Cai
    // while carrying a vector matching S1 (so unconfirm would auto-name S1 as Bia).
    let tampered_bia = Voiceprints {
        schema_version: schema::VOICEPRINTS_SCHEMA_VERSION,
        person_id: cai.clone(),
        removed_confirmations: Default::default(),
        embeddings: vec![Voiceprint {
            id: "vp-bia-tampered".into(),
            model: MODEL.into(),
            dim: DIM,
            vector_b64: schema::encode_vector(&basis(1)),
            source: VoiceprintSource {
                sha256: Some("b1".repeat(32)),
                ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        }],
    };
    fsutil::write_json_atomic(
        &lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON),
        &tampered_bia,
    )
    .unwrap();

    let meeting_before = lib.load_meeting(&mid(MA)).unwrap();
    let ana_before = lib.load_voiceprints(&ana).unwrap();
    let bia_before = lib.load_voiceprints(&bia).unwrap();
    let cai_before = lib.load_voiceprints(&cai).unwrap();

    let thresholds = Thresholds {
        suggest: Some(0.5),
        auto_name: Some(0.6),
        margin: Some(0.1),
        ..Default::default()
    };
    let err = with_index(&lib, |tx, index| {
        unconfirm_speaker(
            tx,
            index,
            &mid(MA),
            sid(1),
            Some(ANA),
            MODEL,
            Some(&thresholds),
        )
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("different profile") && err.to_string().contains(BIA),
        "expected owner mismatch error naming {BIA}, got: {err}"
    );
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap(), meeting_before);
    assert_eq!(lib.load_voiceprints(&ana).unwrap(), ana_before);
    assert_eq!(lib.load_voiceprints(&bia).unwrap(), bia_before);
    assert_eq!(lib.load_voiceprints(&cai).unwrap(), cai_before);
}

#[test]
fn load_person_samples_skips_mismatched_owner_and_still_ranks_other_people() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(1)))]);
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let ana_vp = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded, sid(1));
        p
    };
    let cai_vp = Voiceprint {
        id: "vp-cai-valid".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: schema::encode_vector(&basis(1)),
        source: VoiceprintSource {
            sha256: Some("c1".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(&ana, vec![ana_vp])?;
        tx.upsert_voiceprints(&cai, vec![cai_vp])?;
        Ok(())
    })
    .unwrap();

    // Tamper Bia's voiceprints.json so its embedded person_id points at Cai.
    // Read-only voice matching must skip Bia with a warning rather than
    // failing the entire library, allowing Cai to still match S1.
    let tampered_bia = Voiceprints {
        schema_version: schema::VOICEPRINTS_SCHEMA_VERSION,
        person_id: cai.clone(),
        removed_confirmations: Default::default(),
        embeddings: vec![Voiceprint {
            id: "vp-bia-tampered".into(),
            model: MODEL.into(),
            dim: DIM,
            vector_b64: schema::encode_vector(&basis(2)),
            source: VoiceprintSource {
                sha256: Some("b2".repeat(32)),
                ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        }],
    };
    fsutil::write_json_atomic(
        &lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON),
        &tampered_bia,
    )
    .unwrap();

    let samples = load_person_samples(&lib, MODEL).unwrap();
    assert!(
        samples.is_degraded(),
        "skipped mismatched-owner profile must mark pool degraded"
    );
    assert!(
        load_person_samples_strict(&lib, MODEL).is_err(),
        "strict loader must refuse mismatched-owner profile"
    );
    let for_ma = samples.for_meeting(&mid(MA));
    let sample_people: BTreeSet<&PersonId> = for_ma.iter().map(|p| &p.person_id).collect();
    assert!(!sample_people.contains(&bia));
    assert!(sample_people.contains(&cai));

    let thresholds = Thresholds {
        suggest: Some(0.5),
        auto_name: Some(0.6),
        margin: Some(0.1),
        ..Default::default()
    };
    let outcome = with_index(&lib, |tx, index| {
        unconfirm_speaker(
            tx,
            index,
            &mid(MA),
            sid(1),
            Some(ANA),
            MODEL,
            Some(&thresholds),
        )
    })
    .unwrap();
    assert_eq!(
        outcome.after.assignment,
        Assignment::Suggested,
        "degraded pool must downgrade new automatic promotion to Suggested"
    );
    assert_eq!(outcome.after.person_id, Some(cai.clone()));
    assert!(
        !lib.load_voiceprints(&cai)
            .unwrap()
            .embeddings
            .iter()
            .any(|v| v.strength == Strength::Weak),
        "downgraded suggestion must not teach a weak Auto sample"
    );
}

#[test]
fn load_person_samples_skips_corrupt_profile_and_malformed_sample_while_strict_fails() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(1)))]);
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let ana_vp = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded, sid(1));
        p
    };
    let cai_good = Voiceprint {
        id: "vp-cai-valid".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: schema::encode_vector(&basis(1)),
        source: VoiceprintSource {
            sha256: Some("c1".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    let cai_bad = Voiceprint {
        id: "vp-cai-bad-b64".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: "!!!not-base64!!!".into(),
        source: VoiceprintSource {
            sha256: Some("c2".repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 4.0, 8.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(&ana, vec![ana_vp])?;
        tx.upsert_voiceprints(&cai, vec![cai_good, cai_bad])?;
        Ok(())
    })
    .unwrap();

    // Corrupt unrelated Bia's voiceprints.json completely.
    std::fs::write(
        lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON),
        "{not valid json",
    )
    .unwrap();

    // Tolerant loader skips Bia's unreadable file and Cai's undecodable sample,
    // still ranking Cai's valid sample, and marks tracked loads degraded & not cacheable.
    let tracked = load_person_samples_tracked(&lib, MODEL).unwrap();
    assert!(tracked.degraded);
    assert!(tracked.samples.is_degraded());
    assert!(!tracked.cacheable, "skipped profile/sample must not cache");
    assert!(!tracked.reader_sources_current(&lib));
    let for_ma = tracked.samples.for_meeting(&mid(MA));
    let sample_people: BTreeSet<&PersonId> = for_ma.iter().map(|p| &p.person_id).collect();
    assert!(!sample_people.contains(&bia));
    assert!(sample_people.contains(&cai));

    // Strict loader fails on the corrupt profile so sweeps cannot withdraw names.
    assert!(load_person_samples_strict(&lib, MODEL).is_err());

    // Removing Bia's corrupt file still leaves Cai's malformed sample: tolerant
    // succeeds with degraded=true & cacheable=false, while strict still refuses.
    std::fs::remove_file(lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON)).unwrap();
    let tracked = load_person_samples_tracked(&lib, MODEL).unwrap();
    assert!(tracked.degraded);
    assert!(!tracked.cacheable, "malformed sample must not cache");
    assert!(load_person_samples_strict(&lib, MODEL).is_err());

    // Put Bia's corrupt file back and confirm unconfirm + reject succeed,
    // downgrading Cai to Suggested without teaching a weak Auto sample.
    std::fs::write(
        lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON),
        "{not valid json",
    )
    .unwrap();
    let thresholds = Thresholds {
        suggest: Some(0.5),
        auto_name: Some(0.6),
        margin: Some(0.1),
        ..Default::default()
    };
    let outcome = with_index(&lib, |tx, index| {
        unconfirm_speaker(
            tx,
            index,
            &mid(MA),
            sid(1),
            Some(ANA),
            MODEL,
            Some(&thresholds),
        )
    })
    .unwrap();
    assert_eq!(outcome.after.assignment, Assignment::Suggested);
    assert_eq!(outcome.after.person_id, Some(cai.clone()));
    assert!(
        !lib.load_voiceprints(&cai)
            .unwrap()
            .embeddings
            .iter()
            .any(|v| v.strength == Strength::Weak)
    );

    let rejected = with_index(&lib, |tx, index| {
        reject_suggestion(
            tx,
            index,
            &mid(MA),
            sid(1),
            Some(CAI),
            MODEL,
            Some(&thresholds),
        )
    })
    .unwrap();
    assert_eq!(rejected.after.assignment, Assignment::None);
}

#[test]
fn degraded_voice_pool_suppresses_auto_promotion_for_close_pair_and_recovers_after_repair() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    // Unit vectors giving exact cosines against basis(0): Ana = 0.91, Bia = 0.89.
    let unit_cos = |cos: f32| {
        let mut v = vec![0.0_f32; DIM];
        v[0] = cos;
        v[1] = (1.0 - cos * cos).sqrt();
        v
    };
    let v_ana = unit_cos(0.91);
    let v_bia = unit_cos(0.89);
    let thresholds = Thresholds {
        suggest: Some(0.70),
        auto_name: Some(0.80),
        margin: Some(0.10),
        ..Default::default()
    };

    let m = meeting(MA, 2, vec![spk(1, Some(basis(0)))]);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![v_ana]),
            (Person::new(bia.clone(), "Bia Example"), vec![v_bia]),
        ],
        vec![m.clone()],
    );

    // 1) Healthy close pair (0.91 vs 0.89, margin 0.02 < 0.10): Suggested, not Auto.
    let healthy = load_person_samples(&lib, MODEL).unwrap();
    assert!(!healthy.is_degraded());
    let mut r1 = m.clone();
    resolve_meeting(&mut r1, MODEL, &healthy, Some(&thresholds), None).unwrap();
    assert_eq!(
        r1.speaker(sid(1)).unwrap().assignment,
        Assignment::Suggested
    );
    assert_eq!(
        r1.speaker(sid(1))
            .unwrap()
            .suggestion
            .as_ref()
            .map(|s| &s.person_id),
        Some(&ana)
    );

    // 2) Corrupt competitor Bia: Ana alone scores 0.91 >= 0.80 with infinite
    // margin, yet degraded evidence suppresses Auto promotion and weak learning.
    let bia_vp_path = lib.person_dir(&bia).join(crate::paths::VOICEPRINTS_JSON);
    let bia_vp_saved = std::fs::read(&bia_vp_path).unwrap();
    std::fs::write(&bia_vp_path, "{corrupt json").unwrap();

    let degraded = load_person_samples(&lib, MODEL).unwrap();
    assert!(degraded.is_degraded());
    let mut r2 = m.clone();
    let changes = resolve_meeting(&mut r2, MODEL, &degraded, Some(&thresholds), None).unwrap();
    assert_eq!(
        r2.speaker(sid(1)).unwrap().assignment,
        Assignment::Suggested
    );
    assert_eq!(
        r2.speaker(sid(1))
            .unwrap()
            .suggestion
            .as_ref()
            .map(|s| &s.person_id),
        Some(&ana)
    );
    lib.write(|tx| sync_weak_samples(tx, &r2, &changes))
        .unwrap();
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|v| v.strength == Strength::Weak),
        "degraded resolution must not teach weak Auto samples"
    );

    // 3) Corrupt competitor Bia's `person.md` (folder-level skipped person)
    // while `voiceprints.json` is valid: pool MUST also be degraded so Ana
    // cannot auto-promote over the skipped competitor.
    std::fs::write(&bia_vp_path, &bia_vp_saved).unwrap();
    let bia_md_path = lib.person_dir(&bia).join(crate::paths::PERSON_MD);
    let bia_md_saved = std::fs::read(&bia_md_path).unwrap();
    std::fs::write(&bia_md_path, "---\nunterminated frontmatter").unwrap();
    let degraded_md = load_person_samples(&lib, MODEL).unwrap();
    assert!(
        degraded_md.is_degraded(),
        "skipped person.md profile must mark voice pool degraded"
    );
    let mut r_md = m.clone();
    resolve_meeting(&mut r_md, MODEL, &degraded_md, Some(&thresholds), None).unwrap();
    assert_eq!(
        r_md.speaker(sid(1)).unwrap().assignment,
        Assignment::Suggested,
        "skipped person.md competitor must suppress new Auto promotion"
    );
    std::fs::write(&bia_md_path, bia_md_saved).unwrap();

    // 4) Repair Bia: healthy pool restores normal behavior (0.91 vs 0.89 stays
    // Suggested, while an uncontested clear match on basis(2) promotes to Auto).
    let repaired = load_person_samples(&lib, MODEL).unwrap();
    assert!(!repaired.is_degraded());
    let mut r3 = m.clone();
    resolve_meeting(&mut r3, MODEL, &repaired, Some(&thresholds), None).unwrap();
    assert_eq!(
        r3.speaker(sid(1)).unwrap().assignment,
        Assignment::Suggested
    );

    let cai = pid(CAI);
    let clear_vp = Voiceprint {
        id: "vp-cai-clear".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: schema::encode_vector(&basis(2)),
        source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 2.0),
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.save_person(&Person::new(cai.clone(), "Cai Example"))?;
        tx.upsert_voiceprints(&cai, vec![clear_vp])
    })
    .unwrap();
    let repaired_full = load_person_samples(&lib, MODEL).unwrap();
    assert!(!repaired_full.is_degraded());
    let mut r4 = meeting(MB, 3, vec![spk(1, Some(basis(2)))]);
    resolve_meeting(&mut r4, MODEL, &repaired_full, Some(&thresholds), None).unwrap();
    assert_eq!(r4.speaker(sid(1)).unwrap().assignment, Assignment::Auto);
    assert_eq!(r4.speaker(sid(1)).unwrap().person_id.as_ref(), Some(&cai));
}

#[test]
fn forget_fences_and_legacy_voice_mark_respect_metadata_eligibility() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let bad_yaml = PersonId::parse("p-e5e5e5").unwrap();
    let wrong_id = PersonId::parse("p-f6f6f6").unwrap();
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(0)))]);
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![basis(1)]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
            (Person::new(bad_yaml.clone(), "Bad Yaml"), vec![]),
            (Person::new(wrong_id.clone(), "Wrong Id"), vec![]),
        ],
        vec![m.clone()],
    );

    // Seed real meeting-linked samples on valid Ana and on the two invalid folders,
    // plus unusable samples on valid Bia and on the two invalid folders.
    let make_meeting_vp = |owner: &PersonId, id: &str| {
        let mut p = new_voiceprint(
            owner,
            MODEL,
            &m,
            &basis(0),
            0.0,
            2.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.id = id.into();
        p.source.set_speaker(&m, sid(1));
        p
    };
    let make_bad_vp = |id: &str| Voiceprint {
        id: id.into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: "!!!bad!!!".into(),
        source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 2.0),
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(&ana, vec![make_meeting_vp(&ana, "vp-ana-meeting")])?;
        tx.upsert_voiceprints(&bia, vec![make_bad_vp("vp-bia-bad")])?;
        tx.upsert_voiceprints(
            &bad_yaml,
            vec![
                make_meeting_vp(&bad_yaml, "vp-bad-yaml-meeting"),
                make_bad_vp("vp-bad-yaml-bad"),
            ],
        )?;
        tx.upsert_voiceprints(
            &wrong_id,
            vec![
                make_meeting_vp(&wrong_id, "vp-wrong-id-meeting"),
                make_bad_vp("vp-wrong-id-bad"),
            ],
        )?;
        Ok(())
    })
    .unwrap();
    let bad_yaml_vp_before = lib.load_voiceprints(&bad_yaml).unwrap();
    let wrong_id_vp_before = lib.load_voiceprints(&wrong_id).unwrap();

    // Corrupt bad_yaml's person.md and rewrite wrong_id's person.md with Ana's internal ID.
    std::fs::write(
        lib.person_dir(&bad_yaml).join(crate::paths::PERSON_MD),
        "---\nunterminated frontmatter",
    )
    .unwrap();
    let ana_md =
        std::fs::read_to_string(lib.person_dir(&ana).join(crate::paths::PERSON_MD)).unwrap();
    std::fs::write(
        lib.person_dir(&wrong_id).join(crate::paths::PERSON_MD),
        ana_md,
    )
    .unwrap();

    // Legacy tombstones: non-matching mark parses zero person.md files; marks
    // matching malformed or wrong-ID folders are NOT classified as voice-only
    // (preserving full-person name protection); a valid matching profile IS.
    let dir = lib.root().join(FORGOTTEN_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    let ana_mark = "2026-01-01T00:00:00+00:00 aaaa0001\n";
    let bad_yaml_mark = "2026-01-01T00:00:00+00:00 bbbb0002\n";
    let wrong_id_mark = "2026-01-01T00:00:00+00:00 cccc0003\n";
    let unmatched_mark = "2026-01-01T00:00:00+00:00 dddd0004\n";
    std::fs::write(tombstone_path(lib.root(), ana.as_str()), ana_mark).unwrap();
    std::fs::write(tombstone_path(lib.root(), bad_yaml.as_str()), bad_yaml_mark).unwrap();
    std::fs::write(tombstone_path(lib.root(), wrong_id.as_str()), wrong_id_mark).unwrap();

    let reads_before = crate::library::person_reads();
    assert!(!is_old_voice_mark(&lib, unmatched_mark).unwrap());
    let _ = crate::live_identity::forget_fences(&lib).unwrap();
    assert_eq!(
        crate::library::person_reads() - reads_before,
        0,
        "forget_fences and non-matching is_old_voice_mark must not parse person.md"
    );
    assert!(
        !is_old_voice_mark(&lib, bad_yaml_mark).unwrap(),
        "malformed person.md folder must not downgrade a legacy full-person forget mark"
    );
    assert!(
        !is_old_voice_mark(&lib, wrong_id_mark).unwrap(),
        "wrong-ID person.md folder must not downgrade a legacy full-person forget mark"
    );
    assert!(is_old_voice_mark(&lib, ana_mark).unwrap());

    // identity_check & approved repair skip malformed/wrong-ID profiles cleanly
    // instead of deadlocking approved repair with IdentityRepairPreviewChanged.
    let check = identity_check(&lib).unwrap();
    assert_eq!(check.people, 3);
    assert_eq!(check.unusable.len(), 1);
    assert_eq!(check.repair_targets.len(), 1);
    assert_eq!(check.repair_targets[0].person, bia);
    let repaired = lib
        .write(|tx| repair_identity_with_search(tx, None, Some(&check.repair_targets)))
        .unwrap();
    assert_eq!(repaired.samples_removed, 1);
    assert_eq!(lib.load_voiceprints(&bad_yaml).unwrap(), bad_yaml_vp_before);
    assert_eq!(lib.load_voiceprints(&wrong_id).unwrap(), wrong_id_vp_before);

    // migrate_sample_speakers migrates valid Ana's meeting-linked sample and
    // leaves malformed/wrong-ID folders untouched (even with unreadable prints).
    let mut next = lib.load_meeting(&mid(MA)).unwrap();
    let migrated = lib
        .write(|tx| migrate_sample_speakers(tx, &mut next, &[sid(1)], |_| Some(sid(2))))
        .unwrap();
    assert_eq!(migrated, 1);
    assert_eq!(
        lib.load_voiceprints(&ana).unwrap().embeddings[0]
            .source
            .speaker_id,
        Some(sid(2))
    );
    assert_eq!(lib.load_voiceprints(&bad_yaml).unwrap(), bad_yaml_vp_before);
    assert_eq!(lib.load_voiceprints(&wrong_id).unwrap(), wrong_id_vp_before);
}

#[test]
fn unconfirm_interrupted_after_meeting_save_finishes_cleanup_on_retry() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let alert = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .alerts
        .into_iter()
        .next()
        .unwrap();
    lib.write(|tx| keep_identification(tx, &alert.decision, &config))
        .unwrap();
    assert!(lib.person_dir(&ana).join("identity-checks.json").exists());

    // Simulate a failure immediately after `tx.save_meeting` (before index and
    // voiceprint writes).
    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal(
                "simulated failure immediately after meeting save".into(),
            ))
        }));
    });
    let err = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(err.to_string().contains("simulated failure"));

    // Meeting was already saved as unconfirmed + rejected, while Ana still owns
    // MA's sample and kept check, and the pending marker exists.
    let partial = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(
        partial.speaker(sid(1)).unwrap().assignment,
        Assignment::None
    );
    assert!(
        partial
            .speaker(sid(1))
            .unwrap()
            .rejected_person_ids
            .contains(&ana)
    );
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
    assert!(
        lib.root()
            .join(crate::paths::PEOPLE_DIR)
            .join(".unconfirm-pending.json")
            .exists()
    );

    // Retrying finishes the pending index, voiceprint, and kept-check cleanup.
    let resumed = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(resumed.previous_person_id, ana);
    assert_eq!(resumed.samples_removed, 1);
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
    assert!(!lib.person_dir(&ana).join("identity-checks.json").exists());
    assert!(
        !lib.root()
            .join(crate::paths::PEOPLE_DIR)
            .join(".unconfirm-pending.json")
            .exists()
    );
    // Index must agree with the canonical meeting (only MB, MC, MD remain confirmed for Ana).
    let idx = Index::open_readonly(lib.root()).unwrap();
    let indexed = idx
        .identity_check_evidence_for_person(&ana, &BTreeSet::new())
        .unwrap();
    assert_eq!(
        indexed.len(),
        3,
        "SQLite index should no longer hold MA/S1 as confirmed for Ana"
    );
}

#[test]
fn sample_outlier_rejections_match_across_indexed_direct_legacy_and_keep_for_short_and_grouped_speakers()
 {
    let ana = pid(ANA);
    let bia = pid(BIA);
    // Short speaker S1 (< 3s default review_min_speech_s) confirmed as Ana with Bia rejected,
    // plus grouped member S2 in S1's group.
    let mut m_short = meeting(
        MA,
        2,
        vec![
            {
                let mut s = spk(1, Some(basis(1)));
                s.talk_s = 1.5;
                s
            },
            {
                let mut s = spk(2, Some(basis(1)));
                s.talk_s = 1.0;
                s
            },
        ],
    );
    m_short.speaker_namespace = "ns-current".into();
    m_short.speakers[0].assignment = Assignment::Confirmed;
    m_short.speakers[0].person_id = Some(ana.clone());
    m_short.speakers[0].rejected_person_ids.push(bia.clone());
    m_short.speakers[1].assignment = Assignment::Confirmed;
    m_short.speakers[1].person_id = Some(ana.clone());
    m_short.speaker_groups.push(SpeakerGroup {
        id: "g-short".into(),
        kept: sid(1),
        members: vec![sid(2)],
        origin: GroupOrigin::User,
        at: schema::now(),
    });

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            m_short,
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
            meeting(ME, 6, vec![spk(1, Some(basis(1)))]),
            meeting(MF, 7, vec![spk(1, Some(basis(1)))]),
        ],
    );
    for id in [MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    for id in [ME, MF] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), BIA, vec![], MODEL)
        })
        .unwrap();
    }
    let loaded_a = lib.load_meeting(&mid(MA)).unwrap();
    // 1) Sample from short kept speaker S1 in ns-current (should exclude rejected Bia).
    let mut vp_s1 = new_voiceprint(
        &ana,
        MODEL,
        &loaded_a,
        &basis(1),
        0.0,
        1.5,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    vp_s1.id = "vp-short-s1".into();
    vp_s1.source.speaker_id = Some(sid(1));
    vp_s1.source.speaker_namespace = "ns-current".into();

    // 2) Sample from grouped member S2 in ns-current (must inherit S1's rejection of Bia).
    let mut vp_s2 = new_voiceprint(
        &ana,
        MODEL,
        &loaded_a,
        &basis(1),
        1.5,
        2.5,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    vp_s2.id = "vp-member-s2".into();
    vp_s2.source.speaker_id = Some(sid(2));
    vp_s2.source.speaker_namespace = "ns-current".into();

    // 3) Sample from an OLD namespace on S1 (must NOT inherit ns-current's rejection of Bia).
    let mut vp_old_ns = new_voiceprint(
        &ana,
        MODEL,
        &loaded_a,
        &basis(1),
        2.5,
        3.5,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    vp_old_ns.id = "vp-old-ns-s1".into();
    vp_old_ns.source.speaker_id = Some(sid(1));
    vp_old_ns.source.speaker_namespace = "ns-old".into();

    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![vp_s1, vp_s2, vp_old_ns]))
        .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    let direct = identity_checks(&lib, Some(&ana), &config).unwrap();
    let indexed = identity_checks_for_person_indexed(&lib, &ana, &config).unwrap();
    assert_eq!(indexed.sample_outliers, direct.sample_outliers);

    let find = |checks: &IdentityChecks, id: &str| {
        checks
            .sample_outliers
            .iter()
            .find(|s| s.sample_id == id)
            .expect("outlier present")
            .clone()
    };
    let out_s1 = find(&indexed, "vp-short-s1");
    let out_s2 = find(&indexed, "vp-member-s2");
    let out_old = find(&indexed, "vp-old-ns-s1");
    assert!(out_s1.closer_person.is_none(), "S1 rejected Bia");
    assert!(
        out_s2.closer_person.is_none(),
        "grouped member S2 inherits S1's rejection of Bia"
    );
    assert_eq!(
        out_old.closer_person.as_ref().map(|c| &c.person_id),
        Some(&bia),
        "sample from old speaker_namespace must not inherit new namespace's rejection"
    );

    // Every decision returned by the indexed scan must succeed directly in keep_sample_outlier!
    lib.write(|tx| keep_sample_outlier(tx, &out_s1.decision(), &config))
        .unwrap();
    lib.write(|tx| keep_sample_outlier(tx, &out_s2.decision(), &config))
        .unwrap();
    lib.write(|tx| keep_sample_outlier(tx, &out_old.decision(), &config))
        .unwrap();

    // Reopen all, then simulate legacy v12 SQLite index (missing `rejected` and `grouping_revision`).
    lib.write(|tx| reopen_identification(tx, &ana, None, None, MODEL))
        .unwrap();
    let conn = rusqlite::Connection::open(Index::path(lib.root())).unwrap();
    let rows: Vec<(String, String, String)> = {
        let mut stmt = conn
            .prepare("SELECT meeting_id, speaker_id, check_evidence FROM speakers WHERE check_evidence IS NOT NULL")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    };
    for (meeting_id, speaker_id, raw) in rows {
        let mut v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        if let Some(obj) = v.as_object_mut() {
            obj.remove("rejected");
            obj.remove("grouping_revision");
        }
        conn.execute(
            "UPDATE speakers SET check_evidence = ?1 WHERE meeting_id = ?2 AND speaker_id = ?3",
            rusqlite::params![serde_json::to_string(&v).unwrap(), meeting_id, speaker_id],
        )
        .unwrap();
    }
    drop(conn);

    // Even on legacy index rows, indexed checks (with and without clips, and
    // review_count with include_clips=false) must match direct checks and allow
    // keep_sample_outlier to succeed!
    let legacy_indexed = identity_checks_for_person_indexed(&lib, &ana, &config).unwrap();
    assert_eq!(legacy_indexed.sample_outliers, direct.sample_outliers);
    let legacy_with_clips = identity_checks_indexed_with_clips(&lib, None, &config, true).unwrap();
    let legacy_without_clips =
        identity_checks_indexed_with_clips(&lib, None, &config, false).unwrap();
    let outlier_summary = |checks: &IdentityChecks| {
        checks
            .sample_outliers
            .iter()
            .map(|o| {
                (
                    o.sample_id.clone(),
                    o.revision.clone(),
                    o.closer_person.as_ref().map(|c| c.person_id.clone()),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        outlier_summary(&legacy_without_clips),
        outlier_summary(&legacy_with_clips)
    );
    assert!(
        legacy_without_clips
            .sample_outliers
            .iter()
            .all(|o| o.source_clip.is_none() && o.reference_clip.is_none())
    );
    let legacy_out_s1 = find(&legacy_indexed, "vp-short-s1");
    lib.write(|tx| keep_sample_outlier(tx, &legacy_out_s1.decision(), &config))
        .unwrap();
    let work = review_work(&lib, &config).unwrap();
    let count_only = review_count(&lib, &config).unwrap();
    assert_eq!(count_only, work.decision_count());
}

#[test]
fn unreadable_unrelated_person_md_is_skipped_and_counted_on_indexed_checks() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Corrupt"), vec![]),
            (Person::new(cai.clone(), "Cai Valid"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(vec![0.0, 1.0, 0.0]))]),
            meeting(MB, 3, vec![spk(1, Some(vec![1.0, 0.0, 0.0]))]),
            meeting(MC, 4, vec![spk(1, Some(vec![1.0, 0.0, 0.0]))]),
            meeting(MD, 5, vec![spk(1, Some(vec![1.0, 0.0, 0.0]))]),
            // Bia matches S1 perfectly (1.0), Cai matches at 0.85.
            meeting(ME, 6, vec![spk(1, Some(vec![0.0, 1.0, 0.0]))]),
            meeting(
                MF,
                7,
                vec![spk(
                    1,
                    Some(vec![0.0, 0.85, (1.0 - 0.85_f32 * 0.85).sqrt()]),
                )],
            ),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(ME), sid(1), BIA, vec![], MODEL)
    })
    .unwrap();
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MF), sid(1), CAI, vec![], MODEL)
    })
    .unwrap();

    // Corrupt Bia's person.md while keeping Bia's voiceprints.json valid.
    std::fs::write(
        lib.person_dir(&bia).join(crate::paths::PERSON_MD),
        "---\nunterminated frontmatter",
    )
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    let direct = identity_checks(&lib, Some(&ana), &config).unwrap();
    let indexed = identity_checks_for_person_indexed(&lib, &ana, &config).unwrap();
    let work = review_work(&lib, &config).unwrap();

    let work_checks = work.identity_checks.as_ref().unwrap();
    for checks in [&direct, &indexed, work_checks] {
        assert_eq!(checks.unreadable_profiles, 1);
        assert_eq!(checks.alerts.len(), 1);
        assert_eq!(
            checks.alerts[0]
                .closer_person
                .as_ref()
                .map(|c| &c.person_id),
            Some(&cai),
            "corrupt Bia must be skipped so valid lower-ranked Cai wins"
        );
    }
}

#[test]
fn closer_thresholds_preserve_disabled_above_one_and_zero_margin() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    // Ana has 3 refs at [1, 0, 0], speaker in MA has [0.30, 0.9539, 0] (self score 0.30 < 0.35).
    // Bia has 2 refs giving cosine ~0.42 + wait: let's set self score 0.30 and Bia score 0.67
    // vs 0.42 to test both >1.0 disabling and margin=0.0 -> 0.10.
    let ana_v = [1.0_f32, 0.0, 0.0];
    let spk_v = [0.30_f32, (1.0 - 0.30_f32 * 0.30).sqrt(), 0.0];
    // Vector whose cosine with spk_v is 0.42 (margin over self 0.30 is 0.12: >= 0.10, < 0.15).
    // Let bia_v = [a, b, c]: dot(bia_v, spk_v) = 0.42. Pick a=0.0, b = 0.42 / spk_v[1], c = sqrt(1 - b^2).
    let b_y = 0.42_f32 / spk_v[1];
    let bia_margin_v = [0.0_f32, b_y, (1.0 - b_y * b_y).sqrt()];

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(spk_v.to_vec()))]),
            meeting(MB, 3, vec![spk(1, Some(ana_v.to_vec()))]),
            meeting(MC, 4, vec![spk(1, Some(ana_v.to_vec()))]),
            meeting(MD, 5, vec![spk(1, Some(ana_v.to_vec()))]),
            meeting(ME, 6, vec![spk(1, Some(spk_v.to_vec()))]),
            meeting(MF, 7, vec![spk(1, Some(spk_v.to_vec()))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    for id in [ME, MF] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), BIA, vec![], MODEL)
        })
        .unwrap();
    }

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    // 1) Thresholds > 1.0 disable closer-person recommendations (even for a 1.0 match).
    config.identity.insert(
        MODEL.into(),
        Thresholds {
            suggest: Some(1.1),
            auto_name: Some(1.2),
            margin: Some(0.1),
            ..Default::default()
        },
    );
    let disabled = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(disabled.alerts.len(), 1);
    assert!(
        disabled.alerts[0].closer_person.is_none(),
        "suggest > 1.0 must disable closer_person rather than falling back to 0.55"
    );

    // 2) Valid margin = Some(0.0) clamps to MIN_CLOSER_MARGIN (0.10), NOT DEFAULT_CLOSER_MARGIN (0.15).
    lib.write(|tx| {
        let mut vps = Voiceprints::empty(bia.clone());
        vps.embeddings = vec![Voiceprint {
            id: "vp-bia-margin".into(),
            model: MODEL.into(),
            dim: 3,
            vector_b64: schema::encode_vector(&bia_margin_v),
            source: VoiceprintSource {
                sha256: Some("bb".repeat(32)),
                ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        }];
        tx.save_voiceprints(&vps)
    })
    .unwrap();
    config.identity.insert(
        MODEL.into(),
        Thresholds {
            suggest: Some(0.40),
            auto_name: Some(0.50),
            margin: Some(0.0),
            ..Default::default()
        },
    );
    let with_zero_margin = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(
        with_zero_margin.alerts[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&bia),
        "margin = Some(0.0) must clamp to 0.10 so a 0.12 margin qualifies"
    );
    // Contrast with margin = None -> DEFAULT_CLOSER_MARGIN (0.15): 0.12 does NOT qualify.
    config.identity.insert(
        MODEL.into(),
        Thresholds {
            suggest: Some(0.40),
            auto_name: Some(0.50),
            margin: None,
            ..Default::default()
        },
    );
    let with_default_margin = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert!(with_default_margin.alerts[0].closer_person.is_none());
}

#[test]
fn corrupt_identity_checks_json_does_not_block_recorded_naming_unconfirm_or_sample_removal() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![meeting(MA, 2, vec![spk(1, Some(basis(0)))])],
    );
    let kept_path = lib.person_dir(&ana).join("identity-checks.json");
    std::fs::write(&kept_path, "{corrupt json").unwrap();

    // 1) Recorded name_speaker onto Ana succeeds and Undo works without touching corrupt kept file.
    let (_, mut edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
        })
    })
    .unwrap();
    let edit = edit.as_mut().expect("undo edit recorded");
    edit.replay(&lib, false).unwrap();
    edit.replay(&lib, true).unwrap();
    assert_eq!(
        std::fs::read_to_string(&kept_path).unwrap(),
        "{corrupt json"
    );

    // 2) Recorded rename away from Ana to Bia succeeds.
    with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            name_speaker(tx, index, &mid(MA), sid(1), BIA, vec![], MODEL)
        })
    })
    .unwrap();

    // 3) Rename back to Ana, then recorded unconfirm_speaker succeeds.
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
    })
    .unwrap();
    let (unconfirmed, mut unconfirm_edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
        })
    })
    .unwrap();
    assert_eq!(unconfirmed.samples_removed, 1);
    unconfirm_edit
        .as_mut()
        .unwrap()
        .replay(&lib, false)
        .unwrap();

    // 4) Recorded remove_voice_sample succeeds despite corrupt identity-checks.json.
    let sample_id = lib.load_voiceprints(&ana).unwrap().embeddings[0].id.clone();
    let (_, mut rm_edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            remove_voice_sample(tx, &ana, &sample_id)
        })
    })
    .unwrap();
    rm_edit.as_mut().unwrap().replay(&lib, false).unwrap();
    assert_eq!(
        std::fs::read_to_string(&kept_path).unwrap(),
        "{corrupt json"
    );
}

#[test]
fn kept_check_stays_kept_when_closer_person_disappears_and_reopens_on_different_closer() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
            meeting(ME, 6, vec![spk(1, Some(basis(1)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(ME), sid(1), BIA, vec![], MODEL)
    })
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let initial = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(initial.alerts.len(), 1);
    assert_eq!(
        initial.alerts[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&bia)
    );
    let sample_outlier = initial
        .sample_outliers
        .iter()
        .find(|s| s.source.meeting_id.as_ref() == Some(&mid(MA)))
        .unwrap()
        .clone();
    assert_eq!(
        sample_outlier.closer_person.as_ref().map(|c| &c.person_id),
        Some(&bia)
    );

    // Keep both the meeting alert and the sample outlier while Bia is the closer person.
    lib.write(|tx| keep_identification(tx, &initial.alerts[0].decision, &config))
        .unwrap();
    lib.write(|tx| keep_sample_outlier(tx, &sample_outlier.decision(), &config))
        .unwrap();

    // Now Bia's voice disappears (`closer_person` becomes None): both must STAY kept.
    lib.write(|tx| tx.save_voiceprints(&Voiceprints::empty(bia.clone())))
        .unwrap();
    let after_weaker = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert!(
        after_weaker.alerts.is_empty(),
        "alert kept with closer Bia must stay kept when Bia disappears"
    );
    assert_eq!(after_weaker.kept.len(), 1);
    assert!(
        after_weaker.sample_outliers.is_empty(),
        "sample outlier kept with closer Bia must stay kept when Bia disappears"
    );
    assert_eq!(after_weaker.kept_sample_outliers.len(), 1);

    // Now a DIFFERENT closer person (Cai) appears: both must automatically reopen!
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &cai,
            vec![Voiceprint {
                id: "vp-cai-closer".into(),
                model: MODEL.into(),
                dim: DIM,
                vector_b64: schema::encode_vector(&basis(1)),
                source: VoiceprintSource {
                    sha256: Some("cc".repeat(32)),
                    ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
                },
                device: None,
                strength: Strength::Confirmed,
                created_at: schema::now(),
            }],
        )
    })
    .unwrap();
    let after_new_closer = identity_checks(&lib, Some(&ana), &config).unwrap();
    assert_eq!(after_new_closer.alerts.len(), 1);
    assert_eq!(
        after_new_closer.alerts[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&cai)
    );
    assert_eq!(after_new_closer.sample_outliers.len(), 1);
    assert_eq!(
        after_new_closer.sample_outliers[0]
            .closer_person
            .as_ref()
            .map(|c| &c.person_id),
        Some(&cai)
    );
}

#[test]
fn kept_key_parsing_handles_model_ids_containing_slashes() {
    let ana = pid(ANA);
    let slash_model = "org/voice-v1";
    let suffix_model = "voice-v1";
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![],
    );
    let mk = |id: &str, model: &str, sha: &str, v: &[f32]| Voiceprint {
        id: id.into(),
        model: model.into(),
        dim: v.len(),
        vector_b64: schema::encode_vector(v),
        source: VoiceprintSource {
            sha256: Some(sha.repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &ana,
            vec![
                mk("vp-slash-out", slash_model, "a1", &basis(1)),
                mk("vp-slash-r1", slash_model, "a2", &basis(0)),
                mk("vp-slash-r2", slash_model, "a3", &basis(0)),
                mk("vp-slash-r3", slash_model, "a4", &basis(0)),
            ],
        )
    })
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = slash_model.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    let outlier = checks
        .sample_outliers
        .iter()
        .find(|s| s.sample_id == "vp-slash-out")
        .expect("outlier found");
    lib.write(|tx| keep_sample_outlier(tx, &outlier.decision(), &config))
        .unwrap();

    // Reopening suffix_model ("voice-v1") must NOT match "org/voice-v1"!
    let wrong_reopen = lib
        .write(|tx| reopen_identification(tx, &ana, None, None, suffix_model))
        .unwrap();
    assert_eq!(wrong_reopen, 0);

    // Removing the sample clears its "sample/vp-slash-out/org/voice-v1" kept entry.
    lib.write(|tx| remove_voice_sample(tx, &ana, "vp-slash-out"))
        .unwrap();
    assert!(!lib.person_dir(&ana).join("identity-checks.json").exists());
}

#[test]
fn unconfirm_recovers_after_fail_after_meeting_json() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let alert = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .alerts
        .into_iter()
        .next()
        .unwrap();
    lib.write(|tx| keep_identification(tx, &alert.decision, &config))
        .unwrap();

    // Fail right after `meeting.json` is written (before `meeting.md`, templates,
    // ledger, SQLite index, and profile cleanup).
    crate::library::FAIL_AFTER_MEETING_JSON.with(|flag| flag.set(true));
    let err = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(err.to_string().contains("failpoint after meeting.json"));

    // Canonical `meeting.json` already unconfirmed S1, so the pending marker
    // MUST survive (not be discarded by the save_meeting error path).
    assert_eq!(
        lib.load_meeting(&mid(MA))
            .unwrap()
            .speaker(sid(1))
            .unwrap()
            .assignment,
        Assignment::None
    );
    assert!(has_pending_unconfirms(&lib));
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
    let md_path = lib
        .meeting_dir(&mid(MA))
        .unwrap()
        .join(crate::paths::MEETING_MD);
    let stale_md = std::fs::read_to_string(&md_path).unwrap();
    assert!(
        stale_md.contains("Ana Example"),
        "meeting.md should still show stale pre-unconfirm identity before retry: {stale_md}"
    );

    // Retry repairs `meeting.md`, index, voiceprints, kept checks, and clears marker.
    let preview = check_unconfirm_request(&lib, &mid(MA), sid(1), Some(ANA), None, None).unwrap();
    assert!(preview.resuming_pending);
    let resumed = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(resumed.previous_person_id, ana);
    assert_eq!(resumed.samples_removed, 1);
    assert!(!has_pending_unconfirms(&lib));
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
    assert!(!lib.person_dir(&ana).join("identity-checks.json").exists());
    let repaired_md = std::fs::read_to_string(&md_path).unwrap();
    assert!(
        !repaired_md.contains("Ana Example"),
        "retry must repair meeting.md after FAIL_AFTER_MEETING_JSON: {repaired_md}"
    );
    let idx = Index::open_readonly(lib.root()).unwrap();
    assert_eq!(
        idx.identity_check_evidence_for_person(&ana, &BTreeSet::new())
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn unconfirm_a_interrupted_then_name_b_then_unconfirm_b_cleans_a() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let alert = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .alerts
        .into_iter()
        .next()
        .unwrap();
    lib.write(|tx| keep_identification(tx, &alert.decision, &config))
        .unwrap();

    // 1. Unconfirm Ana fails after meeting save, stranding Ana's samples & kept check.
    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted after meeting save".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(has_pending_unconfirms(&lib));
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );

    // 2. User names S1 as Bia (inside record_review_edit): Ana's pending cleanup
    // MUST finish automatically before naming Bia, and undoing Bia must NOT
    // resurrect Ana's rejected samples.
    let (_, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            name_speaker(tx, index, &mid(MA), sid(1), BIA, vec![], MODEL)
        })
    })
    .unwrap();
    assert!(!has_pending_unconfirms(&lib));
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA))),
        "Ana's samples must be cleaned up when naming Bia"
    );
    assert!(!lib.person_dir(&ana).join("identity-checks.json").exists());
    assert!(
        lib.load_voiceprints(&bia)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );

    // Undo + Redo of naming Bia leaves Ana completely clean.
    let mut edit = edit.expect("naming Bia captured an Undo receipt");
    edit.replay(&lib, false).unwrap();
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA))),
        "undoing Bia must not resurrect Ana's already-unconfirmed samples"
    );
    edit.replay(&lib, true).unwrap();

    // 3. Unconfirm Bia succeeds cleanly; neither Ana nor Bia retains MA samples.
    with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(BIA), MODEL, None)
    })
    .unwrap();
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
    assert!(
        !lib.load_voiceprints(&bia)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
}

#[test]
fn unconfirm_exact_fenced_retry_succeeds_with_separated_members_and_refuses_stale_fence() {
    let ana = pid(ANA);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());
    // Caption-proven S2 grouped under kept speaker S1: unconfirm separates S2.
    m.speakers[1].assignment = Assignment::Auto;
    m.speakers[1].person_id = Some(ana.clone());
    m.speaker_groups.push(SpeakerGroup {
        id: "G1".into(),
        kept: sid(1),
        members: vec![sid(2)],
        origin: GroupOrigin::User,
        at: schema::now(),
    });
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let vp_s1 = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded, sid(1));
        p
    };
    let vp_s2_caption = Voiceprint {
        id: "vp-s2-captions".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: schema::encode_vector(&basis(2)),
        source: VoiceprintSource {
            meeting_id: Some(mid(MA)),
            sha256: loaded.recording.as_ref().map(|r| r.sha256.clone()),
            speaker_id: Some(sid(2)),
            speaker_namespace: loaded.speaker_namespace.clone(),
            ..VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Weak,
        created_at: schema::now(),
    };
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![vp_s1, vp_s2_caption]))
        .unwrap();

    let original_fence = SpeakerFence::of(&loaded);
    let rev_s1 = speaker_revision(&loaded, loaded.speaker(sid(1)).unwrap());
    let rev_s2 = speaker_revision(&loaded, loaded.speaker(sid(2)).unwrap());

    // Fail immediately after meeting save (S2 is now separated, changing grouping_revision
    // and both speaker revisions on disk).
    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal(
                "interrupted after grouped meeting save".into(),
            ))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        check_unconfirm_request(
            tx.library(),
            &mid(MA),
            sid(2),
            Some(ANA),
            Some(&original_fence),
            Some(&rev_s2),
        )?;
        unconfirm_speaker(tx, index, &mid(MA), sid(2), Some(ANA), MODEL, None)
    })
    .unwrap_err();

    // A stale/different fence or revision MUST still be refused.
    let wrong_fence = SpeakerFence {
        speaker_namespace: original_fence.speaker_namespace.clone(),
        grouping_revision: "different-grouping-rev".into(),
    };
    assert_eq!(
        check_unconfirm_request(
            &lib,
            &mid(MA),
            sid(1),
            Some(ANA),
            Some(&wrong_fence),
            Some(&rev_s1),
        )
        .unwrap_err()
        .code(),
        "speakers_regrouped"
    );
    assert_eq!(
        check_unconfirm_request(
            &lib,
            &mid(MA),
            sid(2),
            Some(ANA),
            Some(&original_fence),
            Some("wrong-speaker-rev"),
        )
        .unwrap_err()
        .code(),
        "speaker_changed"
    );

    // Retrying the exact original fenced request (even addressed to separated
    // member S2!) reports `resuming_pending`, succeeds, and returns `separated`.
    let preview = check_unconfirm_request(
        &lib,
        &mid(MA),
        sid(2),
        Some(ANA),
        Some(&original_fence),
        Some(&rev_s2),
    )
    .unwrap();
    assert!(preview.resuming_pending);
    assert_eq!(preview.speaker_id, sid(1));
    assert_eq!(preview.redirected_from, Some(sid(2)));

    let resumed = with_index(&lib, |tx, index| {
        check_unconfirm_request(
            tx.library(),
            &mid(MA),
            sid(2),
            Some(ANA),
            Some(&original_fence),
            Some(&rev_s2),
        )?;
        unconfirm_speaker(tx, index, &mid(MA), sid(2), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(resumed.speaker_id, sid(1));
    assert_eq!(resumed.redirected_from, Some(sid(2)));
    assert_eq!(resumed.separated.len(), 1);
    assert_eq!(resumed.separated[0].speaker_id, sid(2));
    assert_eq!(resumed.samples_removed, 1);
    assert!(!has_pending_unconfirms(&lib));
}

#[test]
fn unconfirm_interrupted_after_voiceprints_save_still_clears_kept_sample() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let checks = identity_checks(&lib, Some(&ana), &config).unwrap();
    let outlier = checks
        .sample_outliers
        .iter()
        .find(|s| s.source.meeting_id.as_ref() == Some(&mid(MA)))
        .expect("MA sample outlier present");
    lib.write(|tx| keep_sample_outlier(tx, &outlier.decision(), &config))
        .unwrap();
    let kept_path = lib.person_dir(&ana).join("identity-checks.json");
    assert!(kept_path.exists());

    // Fail right after saving voiceprints (so MA's embedding is already gone
    // from voiceprints.json), before `write_kept` runs.
    super::AFTER_UNCONFIRM_VOICEPRINTS_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal(
                "interrupted between voiceprints and kept".into(),
            ))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
    );
    assert!(
        kept_path.exists(),
        "kept file should still exist before retry"
    );
    assert!(has_pending_unconfirms(&lib));

    // The sample cleanup can complete while refreshing the recheck fails.
    // The original receipt must survive until both stages have succeeded.
    let job = Queue::open(lib.root())
        .unwrap()
        .job_dir(&learning::profile_job_id(&lib, MODEL))
        .join(queue::JOB_JSON);
    let saved = fs::read(&job).unwrap();
    fs::write(&job, b"{").unwrap();
    let err = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert_eq!(err.code(), "schema");
    assert!(!kept_path.exists());
    assert!(has_pending_unconfirms(&lib));
    fs::write(job, saved).unwrap();

    // Even with no remaining embeddings, retry reports the original count.
    let resumed = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(resumed.samples_removed, 1);
    assert!(
        !kept_path.exists(),
        "retry must clear persisted kept sample key"
    );
    assert!(!has_pending_unconfirms(&lib));
}

#[test]
fn corrupt_pending_unconfirm_json_does_not_block_unconfirm() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![meeting(MA, 2, vec![spk(1, Some(basis(1)))])],
    );
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
    })
    .unwrap();

    let pending_path = lib
        .root()
        .join(crate::paths::PEOPLE_DIR)
        .join(".unconfirm-pending.json");
    std::fs::write(&pending_path, "{broken json").unwrap();

    let preview = check_unconfirm_request(&lib, &mid(MA), sid(1), Some(ANA), None, None).unwrap();
    assert!(!preview.resuming_pending);
    let outcome = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(outcome.previous_person_id, ana);
    assert!(!pending_path.exists());
}

#[test]
fn corrupt_unrelated_identity_checks_json_keeps_profile_eligible_for_closer_matching_and_keep_succeeds()
 {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            // Ana's MA matches Bia (basis(1)); MB/MC/MD are Ana (basis(0)).
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
            // Bia has 2 independent recordings matching basis(1).
            meeting(ME, 6, vec![spk(1, Some(basis(1)))]),
            meeting(MF, 7, vec![spk(1, Some(basis(1)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    for id in [ME, MF] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), BIA, vec![], MODEL)
        })
        .unwrap();
    }

    // Corrupt Bia's identity-checks.json while keeping Bia's voiceprints.json valid.
    std::fs::write(
        lib.person_dir(&bia).join("identity-checks.json"),
        "{corrupt kept",
    )
    .unwrap();

    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    let work = review_work(&lib, &config).unwrap();
    let review_checks = work.identity_checks.as_ref().unwrap();
    let direct_all = identity_checks(&lib, None, &config).unwrap();
    let ana_indexed = identity_checks_for_person_indexed(&lib, &ana, &config).unwrap();

    // Library-wide scans report Bia in unreadable_profiles while still seeing
    // Bia as the closer person on Ana's alert and sample outlier with the exact
    // same revision as person-scoped scans and Keep.
    assert_eq!(review_checks.unreadable_profiles, 1);
    assert_eq!(direct_all.unreadable_profiles, 1);
    for checks in [review_checks, &direct_all, &ana_indexed] {
        assert_eq!(checks.alerts.len(), 1);
        assert_eq!(
            checks.alerts[0]
                .closer_person
                .as_ref()
                .map(|c| &c.person_id),
            Some(&bia)
        );
        assert_eq!(checks.sample_outliers.len(), 1);
        assert_eq!(
            checks.sample_outliers[0]
                .closer_person
                .as_ref()
                .map(|c| &c.person_id),
            Some(&bia)
        );
    }
    assert_eq!(
        review_checks.alerts[0].decision,
        ana_indexed.alerts[0].decision
    );
    assert_eq!(
        review_checks.sample_outliers[0].decision(),
        ana_indexed.sample_outliers[0].decision()
    );

    // Keeping Ana's alert and sample outlier from the Review row succeeds!
    lib.write(|tx| keep_identification(tx, &review_checks.alerts[0].decision, &config))
        .unwrap();
    lib.write(|tx| keep_sample_outlier(tx, &review_checks.sample_outliers[0].decision(), &config))
        .unwrap();

    // Directly targeting corrupt Bia remains strict.
    assert!(identity_checks(&lib, Some(&bia), &config).is_err());
}

#[test]
fn merge_people_drains_pending_unconfirm_so_rejected_sample_is_not_copied_to_keep() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
        ],
    );
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
    })
    .unwrap();
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MB), sid(1), BIA, vec![], MODEL)
    })
    .unwrap();

    // Unconfirm Ana on MA/S1 fails right after saving meeting.json, leaving Ana
    // holding MA's confirmed sample and a pending unconfirm marker.
    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted before profile cleanup".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(has_pending_unconfirms(&lib));

    // Preview taken BEFORE drain saw Ana's stale MA sample. Attempting to merge
    // Ana into Bia drains Ana's pending unconfirm FIRST (dropping MA's sample
    // from Ana and clearing the marker), then refuses the stale preview so Bia
    // never receives the rejected sample.
    let pair = PersonPair::new(bia.clone(), ana.clone());
    let stale_preview = preview_person_merge(&lib, &pair, MODEL).unwrap();
    let stale_req = MergePeople {
        keep: bia.clone(),
        source: ana.clone(),
        revision: stale_preview.revision,
    };
    let err = with_index(&lib, |tx, index| {
        merge_people(tx, index, &stale_req, MODEL, None)
    })
    .unwrap_err();
    assert!(
        err.to_string().contains("changed"),
        "stale preview after draining pending unconfirm must be refused: {err}"
    );
    assert!(!has_pending_unconfirms(&lib));
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .all(|e| e.source.meeting_id.as_ref() != Some(&mid(MA))),
        "Ana's rejected MA sample must already be removed by the pre-merge drain"
    );

    // Fresh preview + merge succeeds cleanly without copying MA's rejected sample to Bia.
    let fresh_preview = preview_person_merge(&lib, &pair, MODEL).unwrap();
    let fresh_req = MergePeople {
        keep: bia.clone(),
        source: ana.clone(),
        revision: fresh_preview.revision,
    };
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &fresh_req, MODEL, None)
    })
    .unwrap();
    assert!(
        lib.load_voiceprints(&bia)
            .unwrap()
            .embeddings
            .iter()
            .all(|e| e.source.meeting_id.as_ref() != Some(&mid(MA))),
        "surviving profile Bia must never inherit Ana's rejected MA sample"
    );
}

#[test]
fn strict_unconfirm_drain_rejects_a_directory_in_place_of_the_journal() {
    let (_tmp, lib) = setup(Vec::new(), Vec::new());
    let journal = pending_unconfirm_path(&lib);
    fs::create_dir_all(&journal).unwrap();
    let error = with_index(&lib, |tx, index| {
        finish_pending_unconfirms_for_people(tx, index, &[&pid(ANA)])
    })
    .unwrap_err();
    assert_eq!(error.code(), "io");
    assert!(journal.is_dir());
}

#[cfg(unix)]
#[test]
fn pending_unconfirm_io_error_preserves_journal_instead_of_erasing_it() {
    use std::os::unix::fs::PermissionsExt as _;

    struct RestorePerms(std::path::PathBuf);
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
        }
    }

    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![meeting(MA, 2, vec![spk(1, Some(basis(1)))])],
    );
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
    })
    .unwrap();

    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted after meeting save".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    let pending_path = lib
        .root()
        .join(crate::paths::PEOPLE_DIR)
        .join(".unconfirm-pending.json");
    let before_bytes = std::fs::read(&pending_path).unwrap();

    // Make the journal unreadable (permission denied -> Error::Io, NOT Error::Schema).
    let _guard = RestorePerms(pending_path.clone());
    std::fs::set_permissions(&pending_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Skip if running as root where mode 0000 is still readable.
    if std::fs::read(&pending_path).is_ok() {
        return;
    }

    // Foreground paths propagate Error::Io and leave the valid journal untouched.
    let err = check_unconfirm_request(&lib, &mid(MA), sid(1), Some(ANA), None, None).unwrap_err();
    assert_eq!(err.code(), "io", "expected I/O error, got: {err}");
    let err = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert_eq!(err.code(), "io", "expected I/O error, got: {err}");
    let err = with_index(&lib, |tx, index| {
        super::finish_pending_unconfirms_for_people(tx, index, &[&ana])
    })
    .unwrap_err();
    assert_eq!(err.code(), "io", "expected I/O error, got: {err}");

    // Best-effort global drain also preserves the journal instead of unlinking it.
    let drained = with_index(&lib, finish_pending_unconfirms).unwrap();
    assert!(drained.meetings.is_empty());
    assert!(drained.publications.is_empty());
    assert!(
        pending_path.exists(),
        "I/O read error must never unlink a valid pending unconfirm journal"
    );

    // Restore permissions: exact bytes survived and retry finishes cleanly.
    drop(_guard);
    assert_eq!(std::fs::read(&pending_path).unwrap(), before_bytes);
    let resumed = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();
    assert_eq!(resumed.samples_removed, 1);
    assert!(!pending_path.exists());
}

#[test]
fn unconfirm_auto_drain_queues_vector_refresh_for_separated_members_and_isolates_broken_markers() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let mut m_a = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    m_a.speakers[0].assignment = Assignment::Confirmed;
    m_a.speakers[0].person_id = Some(ana.clone());
    m_a.speakers[1].assignment = Assignment::Auto;
    m_a.speakers[1].person_id = Some(ana.clone());
    m_a.speaker_groups.push(SpeakerGroup {
        id: "G1".into(),
        kept: sid(1),
        members: vec![sid(2)],
        origin: GroupOrigin::User,
        at: schema::now(),
    });
    let m_b = meeting(MB, 3, vec![spk(1, Some(basis(3)))]);

    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![m_a, m_b],
    );
    let loaded_a = lib.load_meeting(&mid(MA)).unwrap();
    let vp_a_s1 = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded_a,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded_a, sid(1));
        p
    };
    let vp_a_s2_caption = Voiceprint {
        id: "vp-a-s2-captions".into(),
        model: MODEL.into(),
        dim: DIM,
        vector_b64: schema::encode_vector(&basis(2)),
        source: VoiceprintSource {
            meeting_id: Some(mid(MA)),
            sha256: loaded_a.recording.as_ref().map(|r| r.sha256.clone()),
            speaker_id: Some(sid(2)),
            speaker_namespace: loaded_a.speaker_namespace.clone(),
            ..VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Weak,
        created_at: schema::now(),
    };
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![vp_a_s1, vp_a_s2_caption]))
        .unwrap();
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MB), sid(1), CAI, vec![], MODEL)
    })
    .unwrap();

    // 1. Interrupt unconfirm on BOTH MA (grouped Ana, separating S2) and MB (Cai).
    for (m_id, person) in [(MA, ANA), (MB, CAI)] {
        super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(|| {
                Err(Error::Internal("interrupted after meeting save".into()))
            }));
        });
        let _ = with_index(&lib, |tx, index| {
            unconfirm_speaker(tx, index, &mid(m_id), sid(1), Some(person), MODEL, None)
        })
        .unwrap_err();
    }

    // 2. Corrupt Cai's voiceprints.json owner so MB/S1/Cai cannot finish right now.
    let mut bad_cai = lib.load_voiceprints(&cai).unwrap();
    bad_cai.person_id = bia.clone();
    fsutil::write_json_atomic(
        &lib.person_dir(&cai).join(crate::paths::VOICEPRINTS_JSON),
        &bad_cai,
    )
    .unwrap();

    // 3. Global drain isolates Cai's failure (keeps MB/S1/Cai marker), finishes
    // MA cleanly, and queues a local-only revision-bound refresh-vectors job for MA!
    let drained = with_index(&lib, finish_pending_unconfirms).unwrap();
    assert_eq!(drained.meetings, vec![mid(MA)]);
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .all(|e| e.source.speaker_id != Some(sid(1)))
    );
    let vector_jobs = crate::queue::Queue::open(lib.root())
        .unwrap()
        .list(crate::queue::VECTORS_KIND)
        .unwrap();
    let ma_vec_job = vector_jobs
        .iter()
        .find(|job| job.input["meeting_id"] == mid(MA).as_str())
        .expect("auto-drain of separated unconfirm must queue refresh-vectors for MA");
    assert_eq!(
        ma_vec_job.input["search_confirmation"],
        serde_json::json!(""),
        "recovered vector refresh without recorded Search approval must stay strictly local-only"
    );
    assert!(
        has_pending_unconfirms(&lib),
        "broken Cai marker must remain preserved for later recovery"
    );

    // 4. Naming MB/S1 as Bia (and even unconfirming Bia) is NOT blocked by Cai's
    // broken marker, and Bia's marker key does not overwrite Cai's marker!
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MB), sid(1), BIA, vec![], MODEL)
    })
    .unwrap();
    assert!(has_pending_unconfirms(&lib));
    with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MB), sid(1), Some(BIA), MODEL, None)
    })
    .unwrap();
    assert!(
        has_pending_unconfirms(&lib),
        "Cai's still-pending marker must survive Bia's unconfirm under distinct key"
    );
}

#[test]
fn unconfirm_preserves_ambiguous_legacy_auto_sample_when_two_tracks_share_span() {
    let ana = pid(ANA);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    m.speakers[0].track = "t0".into();
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());
    m.speakers[1].track = "t1".into();
    m.speakers[1].assignment = Assignment::Auto;
    m.speakers[1].person_id = Some(ana.clone());
    // Both tracks speak over the exact same [0.0, 4.0] span.
    m.segments = vec![
        Segment::new(1, "t0", Some(sid(1)), 0.0, 4.0, "Mic track"),
        Segment::new(2, "t1", Some(sid(2)), 0.0, 4.0, "System track"),
    ];
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let explicit_s1 = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded, sid(1));
        p
    };
    // Legacy ID-less auto sample whose deterministic ID coincides with both S1 and S2's span.
    let mut ambiguous_auto = weak_sample(&loaded, sid(2), &ana).unwrap().unwrap();
    ambiguous_auto.source.speaker_id = None;
    let ambiguous_id = ambiguous_auto.id.clone();
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![explicit_s1.clone(), ambiguous_auto]))
        .unwrap();

    with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();

    let remaining: Vec<String> = lib
        .load_voiceprints(&ana)
        .unwrap()
        .embeddings
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert!(!remaining.contains(&explicit_s1.id));
    assert!(
        remaining.contains(&ambiguous_id),
        "ambiguous legacy auto sample shared across coinciding track spans must be preserved: {remaining:?}"
    );
}

#[test]
fn remove_voice_sample_recovers_and_captures_undo_after_failure_between_writes() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![],
    );
    let mk = |id: &str, sha: &str, v: &[f32]| Voiceprint {
        id: id.into(),
        model: MODEL.into(),
        dim: v.len(),
        vector_b64: schema::encode_vector(v),
        source: VoiceprintSource {
            sha256: Some(sha.repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &ana,
            vec![
                mk("vp-out-rw", "a1", &basis(1)),
                mk("vp-ref-1", "a2", &basis(0)),
                mk("vp-ref-2", "a3", &basis(0)),
                mk("vp-ref-3", "a4", &basis(0)),
            ],
        )
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let outlier = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .sample_outliers
        .into_iter()
        .find(|s| s.sample_id == "vp-out-rw")
        .unwrap();
    lib.write(|tx| keep_sample_outlier(tx, &outlier.decision(), &config))
        .unwrap();
    let kept_path = lib.person_dir(&ana).join("identity-checks.json");
    assert!(kept_path.exists());

    // Fail between `write_kept` and `tx.save_voiceprints`.
    super::identity_checks::AFTER_REMOVE_SAMPLE_KEPT_WRITE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal(
                "simulated failure before save_voiceprints".into(),
            ))
        }));
    });
    let err = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            remove_voice_sample(tx, &ana, "vp-out-rw")
        })
    })
    .err()
    .expect("expected failure between write_kept and save_voiceprints");
    assert!(err.to_string().contains("simulated failure"));

    // Both the sample AND its kept-sample record are intact, so retry works cleanly.
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-out-rw")
    );
    assert!(kept_path.exists());

    let (outcome, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            remove_voice_sample(tx, &ana, "vp-out-rw")
        })
    })
    .unwrap();
    assert_eq!(outcome.sample_id, "vp-out-rw");
    assert!(!kept_path.exists());
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-out-rw")
    );

    // Undo restores BOTH the sample and its kept entry; Redo removes both again.
    let mut edit = edit.expect("retry captured a complete Undo receipt");
    edit.replay(&lib, false).unwrap();
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-out-rw")
    );
    assert!(kept_path.exists());
    edit.replay(&lib, true).unwrap();
    assert!(!kept_path.exists());
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-out-rw")
    );
}

#[test]
fn pending_unconfirm_cleans_orphaned_samples_when_meeting_deleted_or_reanalysed() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(2)))]),
        ],
    );
    for id in [MA, MB] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }
    for id in [MA, MB] {
        super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(|| {
                Err(Error::Internal("interrupted after meeting save".into()))
            }));
        });
        let _ = with_index(&lib, |tx, index| {
            unconfirm_speaker(tx, index, &mid(id), sid(1), Some(ANA), MODEL, None)
        })
        .unwrap_err();
    }
    assert_eq!(lib.load_voiceprints(&ana).unwrap().embeddings.len(), 2);

    // Delete MA from disk and reanalyse MB into a new speaker namespace.
    std::fs::remove_dir_all(lib.meeting_dir(&mid(MA)).unwrap()).unwrap();
    let mut mb = lib.load_meeting(&mid(MB)).unwrap();
    mb.speaker_namespace = "reanalysed-ns-2".into();
    lib.write(|tx| tx.save_meeting(&mb)).unwrap();

    // Drain cleans BOTH orphaned sample sets from Ana and clears the journal.
    with_index(&lib, finish_pending_unconfirms).unwrap();
    assert!(!has_pending_unconfirms(&lib));
    assert!(
        lib.load_voiceprints(&ana).unwrap().embeddings.is_empty(),
        "orphaned samples from deleted/reanalysed meetings must still be removed"
    );
}

#[test]
fn unconfirm_drain_withholds_retention_when_speaker_was_edited_after_interruption() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
        ],
        vec![meeting(MA, 2, vec![spk(1, Some(basis(1)))])],
    );
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
    })
    .unwrap();

    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted after meeting save".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    assert!(has_pending_unconfirms(&lib));

    // Simulate a subsequent edit confirming MA/S1 as Bia on disk before drain runs.
    let mut edited = lib.load_meeting(&mid(MA)).unwrap();
    let sp = edited.speaker_mut(sid(1)).unwrap();
    sp.assignment = Assignment::Confirmed;
    sp.person_id = Some(bia.clone());
    lib.write(|tx| tx.save_meeting(&edited)).unwrap();

    // Drain finishes Ana's profile cleanup, but MUST NOT emit a retention
    // publication authorizing deletion for the later Bia confirmation.
    let drained = with_index(&lib, finish_pending_unconfirms).unwrap();
    assert_eq!(drained.meetings, vec![mid(MA)]);
    assert!(
        drained.publications.is_empty(),
        "recovery must withhold retention once canonical speaker assignments diverged: {:?}",
        drained.publications
    );
    assert!(lib.load_voiceprints(&ana).unwrap().embeddings.is_empty());
    assert!(!has_pending_unconfirms(&lib));
}

#[test]
fn remove_voice_sample_survives_post_rename_dir_sync_failure_with_undo() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![],
    );
    let mk = |id: &str, sha: &str, v: &[f32]| Voiceprint {
        id: id.into(),
        model: MODEL.into(),
        dim: v.len(),
        vector_b64: schema::encode_vector(v),
        source: VoiceprintSource {
            sha256: Some(sha.repeat(32)),
            ..VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 4.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: schema::now(),
    };
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &ana,
            vec![
                mk("vp-sync-out", "a1", &basis(1)),
                mk("vp-sync-r1", "a2", &basis(0)),
                mk("vp-sync-r2", "a3", &basis(0)),
                mk("vp-sync-r3", "a4", &basis(0)),
            ],
        )
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let outlier = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .sample_outliers
        .into_iter()
        .find(|s| s.sample_id == "vp-sync-out")
        .unwrap();
    lib.write(|tx| keep_sample_outlier(tx, &outlier.decision(), &config))
        .unwrap();
    let kept_path = lib.person_dir(&ana).join("identity-checks.json");
    assert!(kept_path.exists());

    // Inject a post-rename directory sync error on `voiceprints.json`.
    crate::fsutil::FAIL_DIR_SYNC_FOR.set(Some(crate::paths::VOICEPRINTS_JSON));
    let (outcome, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, _| {
            remove_voice_sample(tx, &ana, "vp-sync-out")
        })
    })
    .unwrap();
    assert_eq!(outcome.sample_id, "vp-sync-out");
    assert!(
        !kept_path.exists(),
        "kept record must stay cleared once deletion is visible"
    );
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-sync-out")
    );

    // Session Undo still restores BOTH the sample and its kept entry, and Redo removes both.
    let mut edit = edit.expect("post-rename sync error must still yield a working Undo receipt");
    edit.replay(&lib, false).unwrap();
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-sync-out")
    );
    assert!(kept_path.exists());
    edit.replay(&lib, true).unwrap();
    assert!(!kept_path.exists());
    assert!(
        !lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-sync-out")
    );
}

#[test]
fn unconfirm_checked_resumes_exact_marker_selected_by_fence_and_revision_without_person() {
    let ana = pid(ANA);
    let bia = pid(BIA);
    let cai = pid(CAI);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(ana.clone(), "Ana Example"), vec![]),
            (Person::new(bia.clone(), "Bia Example"), vec![]),
            (Person::new(cai.clone(), "Cai Example"), vec![]),
        ],
        vec![meeting(MA, 2, vec![spk(1, Some(basis(1)))])],
    );
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), ANA, vec![], MODEL)
    })
    .unwrap();

    // 1. Interrupted unconfirm of Ana leaves marker MA/S1/Ana, then corrupt Ana's
    // owner so MA/S1/Ana stays preserved on disk.
    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted ana unconfirm".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();
    let mut bad_ana = lib.load_voiceprints(&ana).unwrap();
    bad_ana.person_id = cai.clone();
    fsutil::write_json_atomic(
        &lib.person_dir(&ana).join(crate::paths::VOICEPRINTS_JSON),
        &bad_ana,
    )
    .unwrap();

    // 2. Confirm MA/S1 as Bia, capture Bia's exact fence + revision, then interrupt
    // unconfirm of Bia so BOTH MA/S1/Ana (broken) and MA/S1/Bia (healthy) coexist.
    with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), BIA, vec![], MODEL)
    })
    .unwrap();
    let before_bia = lib.load_meeting(&mid(MA)).unwrap();
    let bia_fence = SpeakerFence::of(&before_bia);
    let bia_rev = speaker_revision(&before_bia, before_bia.speaker(sid(1)).unwrap());

    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted bia unconfirm".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker_checked(
            tx,
            index,
            &mid(MA),
            sid(1),
            None,
            Some(&bia_fence),
            Some(&bia_rev),
            MODEL,
            None,
        )
    })
    .unwrap_err();

    // 3. Fenced retry WITHOUT `person` MUST resume Bia's healthy marker (not Ana's
    // broken alphabetically-earlier marker!).
    let resumed = with_index(&lib, |tx, index| {
        unconfirm_speaker_checked(
            tx,
            index,
            &mid(MA),
            sid(1),
            None,
            Some(&bia_fence),
            Some(&bia_rev),
            MODEL,
            None,
        )
    })
    .unwrap();
    assert_eq!(resumed.previous_person_id, bia);
    assert_eq!(resumed.samples_removed, 1);
    assert!(lib.load_voiceprints(&bia).unwrap().embeddings.is_empty());
    assert!(
        has_pending_unconfirms(&lib),
        "Ana's unrelated broken marker must remain untouched"
    );
}

#[test]
fn orphan_cleanup_preserves_replacement_sample_and_kept_decision_in_new_namespace() {
    let ana = pid(ANA);
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![
            meeting(MA, 2, vec![spk(1, Some(basis(1)))]),
            meeting(MB, 3, vec![spk(1, Some(basis(0)))]),
            meeting(MC, 4, vec![spk(1, Some(basis(0)))]),
            meeting(MD, 5, vec![spk(1, Some(basis(0)))]),
        ],
    );
    for id in [MA, MB, MC, MD] {
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(id), sid(1), ANA, vec![], MODEL)
        })
        .unwrap();
    }

    // Interrupt unconfirm of Ana on MA (in original namespace).
    super::AFTER_UNCONFIRM_MEETING_SAVE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(|| {
            Err(Error::Internal("interrupted after meeting save".into()))
        }));
    });
    let _ = with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap_err();

    // Reanalyse MA into a new speaker namespace AND upsert a fresh confirmation
    // sample under the exact same deterministic voiceprint ID + keep it as an outlier.
    let mut ma = lib.load_meeting(&mid(MA)).unwrap();
    ma.speaker_namespace = "reanalysed-ns-2".into();
    let replacement_id = lib
        .load_voiceprints(&ana)
        .unwrap()
        .embeddings
        .iter()
        .find(|e| e.source.meeting_id.as_ref() == Some(&mid(MA)))
        .unwrap()
        .id
        .clone();
    lib.write(|tx| {
        tx.save_meeting(&ma)?;
        let mut vps = tx.library().load_voiceprints(&ana)?;
        for e in &mut vps.embeddings {
            if e.id == replacement_id {
                e.source.speaker_namespace = "reanalysed-ns-2".into();
            }
        }
        tx.save_voiceprints(&vps)
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let outlier = identity_checks(&lib, Some(&ana), &config)
        .unwrap()
        .sample_outliers
        .into_iter()
        .find(|s| s.sample_id == replacement_id)
        .expect("replacement sample still surfaces as outlier");
    lib.write(|tx| keep_sample_outlier(tx, &outlier.decision(), &config))
        .unwrap();
    let kept_path = lib.person_dir(&ana).join("identity-checks.json");
    assert!(kept_path.exists());

    // Draining the stale old-namespace marker must NOT delete the replacement
    // sample or clear its kept decision!
    with_index(&lib, finish_pending_unconfirms).unwrap();
    assert!(!has_pending_unconfirms(&lib));
    assert!(
        lib.load_voiceprints(&ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == replacement_id && e.source.speaker_namespace == "reanalysed-ns-2"),
        "orphan cleanup must preserve replacement sample in the newer namespace"
    );
    assert!(
        kept_path.exists(),
        "orphan cleanup must preserve kept-sample decision for the surviving replacement sample"
    );
}

#[test]
fn unconfirm_preserves_legacy_auto_sample_when_centroid_ranges_collide_across_distinct_spans() {
    let ana = pid(ANA);
    let mut m = meeting(MA, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    m.speakers[0].track = "t0".into();
    m.speakers[0].assignment = Assignment::Confirmed;
    m.speakers[0].person_id = Some(ana.clone());
    m.speakers[0].centroid.as_mut().unwrap().ranges = vec![[1.0, 3.0]];
    m.speakers[1].track = "t1".into();
    m.speakers[1].assignment = Assignment::Auto;
    m.speakers[1].person_id = Some(ana.clone());
    m.speakers[1].centroid.as_mut().unwrap().ranges = vec![[1.0, 3.0]];
    // Distinct transcript segment spans, yet identical centroid ranges -> same weak_sample ID!
    m.segments = vec![
        Segment::new(1, "t0", Some(sid(1)), 0.0, 4.0, "Mic span 0..4"),
        Segment::new(2, "t1", Some(sid(2)), 1.0, 5.0, "Sys span 1..5"),
    ];
    let (_tmp, lib) = setup(
        vec![(Person::new(ana.clone(), "Ana Example"), vec![])],
        vec![m],
    );
    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(
        weak_sample(&loaded, sid(1), &ana).unwrap().unwrap().id,
        weak_sample(&loaded, sid(2), &ana).unwrap().unwrap().id
    );
    let explicit_s1 = {
        let mut p = new_voiceprint(
            &ana,
            MODEL,
            &loaded,
            &basis(1),
            0.0,
            4.0,
            VoiceprintKind::Confirmation,
            Strength::Confirmed,
        );
        p.source.set_speaker(&loaded, sid(1));
        p
    };
    let mut colliding_auto = weak_sample(&loaded, sid(2), &ana).unwrap().unwrap();
    colliding_auto.source.speaker_id = None;
    let colliding_id = colliding_auto.id.clone();
    lib.write(|tx| tx.upsert_voiceprints(&ana, vec![explicit_s1.clone(), colliding_auto]))
        .unwrap();

    with_index(&lib, |tx, index| {
        unconfirm_speaker(tx, index, &mid(MA), sid(1), Some(ANA), MODEL, None)
    })
    .unwrap();

    let remaining: Vec<String> = lib
        .load_voiceprints(&ana)
        .unwrap()
        .embeddings
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert!(!remaining.contains(&explicit_s1.id));
    assert!(
        remaining.contains(&colliding_id),
        "legacy auto sample whose weak_sample ID collides via centroid ranges must be preserved: {remaining:?}"
    );
}

// ---- Saved Notes ----

fn notes_library() -> (TempDir, Library) {
    setup(Vec::new(), vec![meeting(MA, 10, vec![spk(1, None)])])
}

fn set_notes(lib: &Library, body: Option<&str>, expected: Option<&str>) -> Result<Meeting> {
    with_index(lib, |tx, index| {
        set_meeting_notes(tx, index, &mid(MA), body, expected)
    })
}

#[test]
fn saved_notes_are_normalised_fenced_and_rendered() {
    let (_tmp, lib) = notes_library();
    let before = lib.load_meeting(&mid(MA)).unwrap();
    assert!(before.notes_body.is_none());
    assert!(!md(&lib, MA).contains("## Saved notes"));
    let revision = TranscriptRevision::capture(&before).unwrap();

    let saved = set_notes(&lib, Some("  First line\r\n\tSecond\rThird \n\n"), None).unwrap();
    assert_eq!(
        saved.notes_body.as_deref(),
        Some("First line\n\tSecond\nThird")
    );
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap(), saved);
    assert!(
        md(&lib, MA).contains("## Saved notes\n\nFirst line\n\tSecond\nThird\n\n## Transcript")
    );

    // The transcript revision and every generated result's staleness ignore them.
    assert!(revision.matches(&saved).unwrap());
    assert_eq!(
        TranscriptRevision::capture(&saved).unwrap().transcript(),
        revision.transcript()
    );
    assert!(!enrichment_is_stale(&saved));

    // A stale fence is refused and changes nothing; the current one works.
    let current = notes_body_revision(&saved);
    let error = set_notes(&lib, Some("other"), Some(&notes_body_revision(&before))).unwrap_err();
    assert_eq!(error.code(), "notes_changed");
    assert_eq!(
        lib.load_meeting(&mid(MA)).unwrap().notes_body.as_deref(),
        Some("First line\n\tSecond\nThird")
    );
    set_notes(&lib, Some("other"), Some(&current)).unwrap();

    // Whitespace and `None` clear them; the field leaves the file.
    assert!(
        set_notes(&lib, Some(" \n\t "), None)
            .unwrap()
            .notes_body
            .is_none()
    );
    set_notes(&lib, Some("again"), None).unwrap();
    assert!(set_notes(&lib, None, None).unwrap().notes_body.is_none());
    let dir = lib.meeting_dir(&mid(MA)).unwrap();
    let json = fs::read_to_string(dir.join(paths::MEETING_JSON)).unwrap();
    assert!(!json.contains("notes_body"));
    assert!(!md(&lib, MA).contains("## Saved notes"));
}

#[test]
fn saved_notes_refuse_control_characters_and_oversize_text() {
    let (_tmp, lib) = notes_library();
    for bad in ["bell\u{7}", "nul\0", "esc\u{1b}[0m", "\u{85}"] {
        assert_eq!(
            set_notes(&lib, Some(bad), None).unwrap_err().code(),
            "invalid_input",
            "{bad:?}"
        );
    }
    let at_cap = "a".repeat(NOTES_BODY_MAX_BYTES);
    assert!(set_notes(&lib, Some(&at_cap), None).is_ok());
    let over = "a".repeat(NOTES_BODY_MAX_BYTES + 1);
    assert_eq!(
        set_notes(&lib, Some(&over), None).unwrap_err().code(),
        "invalid_input"
    );
    // Nothing was lost by the refusals.
    assert_eq!(
        lib.load_meeting(&mid(MA)).unwrap().notes_body.as_deref(),
        Some(at_cap.as_str())
    );
}

#[test]
fn retrying_saved_notes_repairs_interrupted_markdown_publication() {
    let (_tmp, lib) = notes_library();
    let id = mid(MA);
    for (body, old_md_contains_notes) in [(Some("A synthetic note"), false), (None, true)] {
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        assert!(set_notes(&lib, body, None).is_err());
        let canonical = lib.load_meeting(&id).unwrap();
        assert_eq!(canonical.notes_body.as_deref(), body);
        assert_eq!(
            md(&lib, MA).contains("A synthetic note"),
            old_md_contains_notes
        );

        let retried = set_notes(&lib, body, None).unwrap();
        assert_eq!(retried.updated_at, canonical.updated_at);
        assert_eq!(md(&lib, MA).contains("A synthetic note"), body.is_some());
        assert!(Index::health_for(&lib).unwrap().is_current());
    }
}

#[test]
fn transcript_undo_ignores_unrelated_damaged_merge_exclusions() {
    let m = meeting(MA, 1, vec![spk(1, None)]);
    let (_tmp, lib) = setup(Vec::new(), vec![m.clone()]);
    let edit = SegmentTextEdit {
        fingerprint: segment_fingerprint(&m.segments[0]),
        text: "Revised line".into(),
    };
    let (_, receipt) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            edit_transcript_text(tx, index, &m.id, &[edit], None, Some(MODEL))
        })
    })
    .unwrap();
    let path = person_merge::file(&lib, person_merge::SEPARATE);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"{").unwrap();
    let mut receipt = receipt.unwrap();
    receipt.replay(&lib, false).unwrap();
    assert_eq!(
        lib.load_meeting(&m.id).unwrap().segments[0].text,
        m.segments[0].text
    );
    receipt.replay(&lib, true).unwrap();
    assert_eq!(
        lib.load_meeting(&m.id).unwrap().segments[0].text,
        "Revised line"
    );
    assert_eq!(fs::read(path).unwrap(), b"{");
}

#[test]
fn saved_notes_can_be_undone_and_redone() {
    let (_tmp, lib) = notes_library();
    let ((), first) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            set_meeting_notes(tx, index, &mid(MA), Some("one"), None).map(|_| ())
        })
    })
    .unwrap();
    let ((), second) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            set_meeting_notes(tx, index, &mid(MA), Some("two"), None).map(|_| ())
        })
    })
    .unwrap();
    let (mut first, mut second) = (first.unwrap(), second.unwrap());
    let body = || lib.load_meeting(&mid(MA)).unwrap().notes_body;

    let finalized = with_index(&lib, |tx, index| {
        let mut meeting = tx.load_meeting(&mid(MA))?;
        meeting.speaker_namespace = "final-analysis".into();
        meeting.speakers[0].id = SpeakerId::new(2).unwrap();
        for segment in &mut meeting.segments {
            segment.speaker = Some(meeting.speakers[0].id);
        }
        save_and_index(tx, index, &mut meeting)?;
        Ok(meeting)
    })
    .unwrap();
    second.replay(&lib, false).unwrap();
    assert_eq!(body().as_deref(), Some("one"));
    assert!(md(&lib, MA).contains("## Saved notes\n\none\n"));
    first.replay(&lib, false).unwrap();
    assert_eq!(body(), None);
    assert!(!md(&lib, MA).contains("## Saved notes"));
    first.replay(&lib, true).unwrap();
    second.replay(&lib, true).unwrap();
    assert_eq!(body().as_deref(), Some("two"));
    let replayed = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(replayed.speaker_namespace, finalized.speaker_namespace);
    assert_eq!(replayed.speakers, finalized.speakers);
    assert_eq!(replayed.segments, finalized.segments);

    // An edit made since is never overwritten by a replay.
    set_notes(&lib, Some("typed since"), None).unwrap();
    assert_eq!(
        second.replay(&lib, false).unwrap_err().code(),
        "identity_edit_changed"
    );
    assert_eq!(body().as_deref(), Some("typed since"));

    // Clearing is undoable too.
    let ((), clear) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            set_meeting_notes(tx, index, &mid(MA), None, None).map(|_| ())
        })
    })
    .unwrap();
    assert_eq!(body(), None);
    clear.unwrap().replay(&lib, false).unwrap();
    assert_eq!(body().as_deref(), Some("typed since"));
}

// ---- Bookmarks ----

#[test]
fn bookmark_edits_leave_results_and_jobs_alone_and_their_undo_is_the_opposite() {
    let mut m = meeting(MA, 10, vec![spk(1, None)]);
    m.template_results.push(
        serde_json::from_value(serde_json::json!({
            "template_id": "synthetic",
            "template_name": "Synthetic",
            "instructions_sha256": "",
            "markdown": "Synthetic result",
            "provider": "test",
            "model": null,
            "created_at": m.started_at,
        }))
        .unwrap(),
    );
    let live = schema::Bookmark {
        at_s: 9.0,
        label: Some(format!("Live  moment {}", "x".repeat(1000))),
    };
    m.bookmarks.push(live.clone());
    let requested = TranscriptRevision::capture(&m).unwrap();
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    // A summary waits meanwhile.
    lib.write(|tx| {
        let input = serde_json::json!({ "meeting_id": MA });
        crate::queue::Queue::open(tx.root())?.enqueue(tx, crate::queue::ENRICH_KIND, MA, input)?;
        Ok(())
    })
    .unwrap();
    let edit = |mark: &schema::Bookmark, remove: bool| {
        with_index(&lib, |tx, index| {
            edit_bookmark(tx, index, &mid(MA), mark, remove, None)
                .map(|(mark, _, warnings)| (mark, warnings))
        })
    };
    let shown = || {
        let meeting = lib.load_meeting(&mid(MA)).unwrap();
        assert!(!meeting.template_results[0].stale);
        assert!(requested.matches(&meeting).unwrap());
        meeting.bookmarks
    };

    let (second, _) = edit(&bookmark(4.0, Some("  Second\n moment\u{7} ")), false).unwrap();
    assert_eq!(second.label.as_deref(), Some("Second moment"));
    // Two at the same time stay apart, and one after the last line is kept.
    let (blank, _) = edit(&bookmark(4.0, Some(" ")), false).unwrap();
    let (end, _) = edit(&bookmark(60.0, Some("End")), false).unwrap();
    let all = [second.clone(), blank.clone(), live.clone(), end.clone()];
    assert_eq!(shown(), all);
    assert!(md(&lib, MA).contains("Bookmark: Second moment"));

    // Undo gives back the words of a live bookmark as they were.
    let (removed, _) = edit(&bookmark(9.0, live.label.as_deref()), true).unwrap();
    assert_eq!(removed, live);
    assert_eq!(shown(), [second, blank, end]);
    edit(&removed, false).unwrap();
    assert_eq!(shown(), all);

    let code = |at_s, remove| {
        let refused = edit(&bookmark(at_s, None), remove).err().unwrap();
        refused.code().to_owned()
    };
    assert_eq!(code(9.0, true), "bookmark_changed");
    for at_s in [-1.0, 60.5, f64::NAN] {
        assert_eq!(code(at_s, false), "invalid_input");
    }
    assert_eq!(shown(), all);

    // The meeting is on disk when a later step fails: the edit still counts.
    crate::library::FAIL_AFTER_MEETING_JSON.set(true);
    let (added, warnings) = edit(&bookmark(5.0, None), false).unwrap();
    assert_eq!(warnings, ["meeting_save_incomplete"]);
    edit(&added, true).unwrap();
    assert_eq!(shown(), all);

    // Until the final pass, the recording journal is their only source.
    lib.write(|tx| {
        tx.update_meeting(&mid(MA), |m| {
            m.processing.status = ProcessingStatus::Provisional;
            Ok(())
        })
    })
    .unwrap();
    assert_eq!(code(4.0, true), "library_busy");
    assert_eq!(code(5.0, false), "library_busy");
    assert_eq!(shown(), all);
}

#[test]
fn the_bookmark_removed_is_the_one_meant_or_none() {
    let marks = [1.0, 1.001, 1.0012, 2.0, 7.3451234];
    let mut m = meeting(MA, 10, vec![spk(1, None)]);
    m.bookmarks = marks.into_iter().map(|at_s| bookmark(at_s, None)).collect();
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    let remove = |at_s: f64| {
        with_index(&lib, |tx, index| {
            edit_bookmark(tx, index, &mid(MA), &bookmark(at_s, None), true, None)
                .map(|(b, ..)| b.at_s)
        })
        .ok()
    };
    // Two share a millisecond: only an exact time tells them apart.
    assert_eq!(remove(1.0011), None);
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap().bookmarks.len(), 5);
    assert_eq!(remove(1.001), Some(1.001));
    assert_eq!(remove(1.001), Some(1.0012));
    assert_eq!(remove(7.345), Some(7.3451234));
    assert_eq!(remove(2.001), None);
}

/// A finished meeting with unlabelled bookmarks at these times.
fn bookmarked(times: &[f64]) -> (tempfile::TempDir, Library) {
    let mut m = meeting(MA, 10, vec![spk(1, None)]);
    m.duration_s = 2000.0;
    let mark = |&at_s: &f64| schema::Bookmark { at_s, label: None };
    m.bookmarks = times.iter().map(mark).collect();
    setup(Vec::new(), vec![m])
}

fn bookmark_times(lib: &Library) -> Vec<f64> {
    let marks = lib.load_meeting(&mid(MA)).unwrap().bookmarks;
    marks.iter().map(|mark| mark.at_s).collect()
}

fn edit_mark(
    lib: &Library,
    mark: &schema::Bookmark,
    remove: bool,
    copies: Option<usize>,
) -> std::result::Result<(schema::Bookmark, usize), String> {
    with_index(lib, |tx, index| {
        edit_bookmark(tx, index, &mid(MA), mark, remove, copies)
            .map(|(mark, copies, _)| (mark, copies))
    })
    .map_err(|e| e.code().to_owned())
}

fn edit_bookmark_at(
    lib: &Library,
    at_s: f64,
    remove: bool,
    copies: Option<usize>,
) -> std::result::Result<usize, String> {
    edit_mark(lib, &bookmark(at_s, None), remove, copies).map(|(_, copies)| copies)
}

#[test]
fn undo_of_a_bookmark_takes_that_very_one_or_none() {
    let (_tmp, lib) = bookmarked(&[1.0, 1.0012]);
    let edit = |at_s, remove, copies| edit_bookmark_at(&lib, at_s, remove, copies);
    let shown = || bookmark_times(&lib);
    let changed = Err("bookmark_changed".to_owned());

    // Added and removed elsewhere: not the one beside it.
    assert_eq!(edit(1.001, false, None), Ok(1));
    edit(1.001, true, None).unwrap();
    let before = std::fs::read(lib.meeting_dir(&mid(MA)).unwrap().join("meeting.json")).unwrap();
    assert_eq!(edit(1.001, true, Some(1)), changed);
    // Removed and restored elsewhere: not a second one.
    assert_eq!(edit(1.0, false, Some(1)), changed);
    let after = std::fs::read(lib.meeting_dir(&mid(MA)).unwrap().join("meeting.json")).unwrap();
    assert_eq!(before, after);

    // One of two alike comes back, and goes again.
    assert_eq!(edit(1.0, false, None), Ok(2));
    assert_eq!(edit(1.0, true, None), Ok(2));
    assert_eq!(edit(1.0, false, Some(2)), Ok(2));
    assert_eq!(edit(1.0, true, Some(2)), Ok(2));
    assert_eq!(shown(), [1.0, 1.0012]);

    // A nanosecond before is another bookmark, shown one second earlier.
    let near = 0.999_999_999;
    assert_eq!(edit(near, false, None), Ok(1));
    assert_eq!(edit(1.0, true, None), Ok(1));
    assert_eq!(shown(), [near, 1.0012]);
    assert_eq!(edit(1.0, false, Some(1)), Ok(1));
    assert_eq!(shown(), [near, 1.0, 1.0012]);
    assert_eq!(edit(1.0, true, Some(1)), Ok(1));
    assert_eq!(shown(), [near, 1.0012]);

    // So is the very number before.
    let near = 2.999_999_999_999_999_6;
    assert_eq!(edit(near, false, None), Ok(1));
    assert_eq!(edit(3.0, false, None), Ok(1));
    assert_eq!(edit(3.0, true, Some(1)), Ok(1));
    assert_eq!(shown()[2..], [near]);
    assert_eq!(edit(3.0, false, Some(1)), Ok(1));
    assert_eq!(shown()[2..], [near, 3.0]);
}

#[test]
fn a_bookmark_has_the_time_that_the_file_gives_back() {
    // As they are, these would move on save, some of them every time.
    let tiny = 1.667_965_492_991_966_6e-9;
    let moving = [
        1_234.567_890_123_456_7,
        tiny,
        1.000_003e-17,
        2.563_007_024_525_567_5e-18,
        1e-24,
    ];
    let (_tmp, lib) = bookmarked(&[]);
    for at_s in moving {
        let new = schema::Bookmark { at_s, label: None };
        let (added, like) = edit_mark(&lib, &new, false, None).unwrap();
        assert_eq!((bookmark_times(&lib), like), (vec![added.at_s], 1));
        assert_eq!(edit_mark(&lib, &added, true, Some(1)), Ok((added, 1)));
        assert!(bookmark_times(&lib).is_empty());
    }
    let times = (1..20_000).map(|n| f64::from(n) * 0.123_456_789_012_345_6);
    for at_s in times.chain(moving).chain([f64::MIN_POSITIVE]) {
        let saved = super::meeting_edits::stable_time(at_s);
        assert!((saved - at_s).abs() <= at_s * 1e-15, "{at_s}");
        let text = serde_json::to_string(&saved).unwrap();
        let read: f64 = serde_json::from_str(&text).unwrap();
        assert_eq!(read.to_bits(), saved.to_bits(), "{at_s}");
    }

    // Another tool wrote a zero with a sign: still the same bookmark.
    let (_tmp, lib) = bookmarked(&[-0.0]);
    let changed = Err("bookmark_changed".to_owned());
    assert_eq!(edit_bookmark_at(&lib, 0.0, false, Some(1)), changed);
    let (removed, like) = edit_mark(&lib, &bookmark(0.0, None), true, None).unwrap();
    assert_eq!((removed.at_s.to_bits(), like), (0, 1));
    let signed = schema::Bookmark {
        at_s: -0.0,
        label: None,
    };
    let (restored, like) = edit_mark(&lib, &signed, false, Some(1)).unwrap();
    assert_eq!((restored.at_s.to_bits(), like), (0, 1));
    let bits: Vec<_> = bookmark_times(&lib).into_iter().map(f64::to_bits).collect();
    assert_eq!(bits, [0]);
}

#[test]
fn a_bookmark_that_moves_on_save_is_removed_and_not_the_one_beside_it() {
    // Another tool wrote it. Undo would not find it again.
    let tiny = 1.667_965_492_991_966_6e-9;
    let beside = 1.667_965e-9;
    let (_tmp, lib) = bookmarked(&[beside, tiny]);
    let shown = bookmark(bookmark_times(&lib)[1], None);
    let (removed, like) = edit_mark(&lib, &shown, true, None).unwrap();
    assert_eq!((&removed, like), (&shown, 1));
    assert_eq!(
        edit_mark(&lib, &removed, false, Some(1)).unwrap_err(),
        "bookmark_changed"
    );
    assert_eq!(bookmark_times(&lib), [beside]);
}

/// Its hashes of queued jobs and kept checks hold times as its reader gave
/// them, one bit off at times: `float_roundtrip` would make them out of date.
#[test]
fn times_are_read_as_version_0_6_0_read_them() {
    let read: f64 = serde_json::from_str("1234.5678901234567").unwrap();
    assert_eq!(read.to_bits(), 1_234.567_890_123_457_f64.to_bits());
}

#[test]
fn a_bookmark_right_after_zero_is_not_the_one_at_zero() {
    let near = 0.000_000_5;
    let (_tmp, lib) = bookmarked(&[0.0, near]);
    assert_eq!(edit_bookmark_at(&lib, near, true, None), Ok(1));
    assert_eq!(bookmark_times(&lib), [0.0]);
    // Moved elsewhere: the one that was at zero is gone.
    lib.write(|tx| {
        tx.update_meeting(&mid(MA), |m| {
            m.bookmarks[0].at_s = near;
            Ok(())
        })
    })
    .unwrap();
    let changed = Err("bookmark_changed".to_owned());
    assert_eq!(edit_bookmark_at(&lib, 0.0, true, Some(1)), changed);
    assert_eq!(bookmark_times(&lib), [near]);
}

#[test]
fn a_bookmark_before_the_start_never_means_zero() {
    let (_tmp, lib) = bookmarked(&[0.0]);
    let edits = [false, true].map(|remove| edit_bookmark_at(&lib, -1e-7, remove, None));
    let refused = ["invalid_input", "bookmark_changed"].map(|code| Err(code.to_owned()));
    assert_eq!(edits, refused);
    assert_eq!(bookmark_times(&lib), [0.0]);
}

// ---- "N speakers to check" ----

/// Speakers that cover every placement: unnamed, suggested, confirmed,
/// dismissed, grouped, and unnamed but short.
fn review_counts_meeting(id: &str, day: u32) -> Meeting {
    let mut m = meeting(id, day, (1..=7).map(|n| spk(n, None)).collect());
    for speaker in &mut m.speakers {
        speaker.talk_s = 10.0;
    }
    m.speakers[1].assignment = Assignment::Suggested;
    m.speakers[1].suggestion = Some(schema::Suggestion {
        person_id: pid(ANA),
        score: 0.5,
    });
    m.speakers[2].assignment = Assignment::Confirmed;
    m.speakers[2].person_id = Some(pid(ANA));
    m.speakers[3].review_dismissed_at = Some(schema::now());
    m.speaker_groups
        .push(SpeakerGroup::new(sid(5), [sid(6)], GroupOrigin::User));
    m.speakers[6].talk_s = 1.0;
    m
}

fn queue_counts(lib: &Library, config: &Config) -> BTreeMap<MeetingId, usize> {
    let mut counts = BTreeMap::new();
    for entry in configured_review_queue(lib, config).unwrap().entries {
        if entry.needs_name() {
            *counts.entry(entry.item.meeting_id).or_default() += 1;
        }
    }
    counts
}

fn assert_counts_agree(lib: &Library, config: &Config, expected: &[(&str, usize)]) {
    let expected: BTreeMap<MeetingId, usize> = expected
        .iter()
        .map(|(id, count)| (mid(id), *count))
        .collect();
    assert_eq!(queue_counts(lib, config), expected);
    if Index::open_unmigrated(lib.root()).is_ok() {
        assert_eq!(review_naming_counts(lib, config).unwrap(), expected);
    }
    for id in lib.list_meeting_ids().unwrap() {
        let meeting = lib.load_meeting(&id).unwrap();
        let count = expected.get(&id).copied().unwrap_or(0);
        assert_eq!(
            meeting_voice_review(lib, config, &meeting)
                .unwrap()
                .needs_names
                .len(),
            count,
            "{id}"
        );
    }
}

#[test]
fn every_speaker_count_surface_agrees() {
    let mut quiet = review_counts_meeting(MC, 12);
    quiet.speakers.truncate(3);
    quiet.speakers[0].talk_s = 0.5;
    quiet.speaker_groups.clear();
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![
            review_counts_meeting(MA, 10),
            review_counts_meeting(MB, 11),
            quiet,
        ],
    );
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    // S1 and S2 (suggested) and the group of S5 + S6 need names; S3 is
    // named, S4 dismissed, S6 grouped, S7 short. The third meeting has only
    // a short voice, a suggestion and a named speaker.
    assert_counts_agree(&lib, &config, &[(MA, 3), (MB, 3), (MC, 1)]);

    // A higher threshold sets the unnamed single voice aside; a suggested
    // voice and the group's combined speech stay actionable.
    config.set_review_min_speech_s(15.0).unwrap();
    assert_counts_agree(&lib, &config, &[(MA, 2), (MB, 2), (MC, 1)]);
    config.set_review_min_speech_s(0.0).unwrap();
    assert_counts_agree(&lib, &config, &[(MA, 4), (MB, 4), (MC, 2)]);

    // Recurring 2s voice centroids across two meetings sum to 4s >= 3s and stay
    // promoted across indexed reads, index removal, and index rebuild.
    let recurring_a = {
        let mut m = meeting(MD, 13, vec![spk(1, Some(basis(0)))]);
        m.speakers[0].talk_s = 2.0;
        m
    };
    let recurring_b = {
        let mut m = meeting(ME, 14, vec![spk(1, Some(basis(0)))]);
        m.speakers[0].talk_s = 2.0;
        m
    };
    lib.write(|tx| {
        let index = Index::open(tx.root())?;
        let mut index = index;
        for m in [&recurring_a, &recurring_b] {
            tx.create_meeting_dir(m)?;
            tx.save_meeting(m)?;
            index.upsert_meeting(tx, m)?;
        }
        Ok(())
    })
    .unwrap();
    config.set_review_min_speech_s(3.0).unwrap();
    let expected_with_recurring = [(MA, 3), (MB, 3), (MC, 1), (MD, 1), (ME, 1)];
    assert_counts_agree(&lib, &config, &expected_with_recurring);
    let expected_review_count = review_count(&lib, &config).unwrap();
    let expected_voices_needing_names = voices_needing_names(&lib, &config).unwrap();

    // Without an index every surface falls back to the saved meetings and keeps recurring promotion.
    fs::remove_dir_all(Index::path(lib.root()).parent().unwrap()).unwrap();
    assert!(!Index::path(lib.root()).exists());
    assert_counts_agree(&lib, &config, &expected_with_recurring);
    assert_eq!(review_count(&lib, &config).unwrap(), expected_review_count);
    assert_eq!(
        voices_needing_names(&lib, &config).unwrap(),
        expected_voices_needing_names
    );

    let unreadable = lib.meeting_dir(&mid(MC)).unwrap().join(paths::MEETING_JSON);
    let original = fs::read(&unreadable).unwrap();
    fs::write(&unreadable, b"{").unwrap();
    let readable = lib.load_meeting(&mid(MD)).unwrap();
    let review = meeting_voice_review(&lib, &config, &readable).unwrap();
    assert_eq!(review.needs_names, [SpeakerId::new(1).unwrap()]);
    let reviews = meeting_voice_reviews(&lib, &config).unwrap();
    let total: usize = reviews
        .values()
        .map(|review| review.needs_names.len())
        .sum();
    assert_eq!(total, 8);
    fs::write(&unreadable, original).unwrap();

    // Any library write while the index is absent recreates an incomplete database
    // (`meta.complete = '0'`, `pending.rebuild = false`); every review surface must
    // still fall back to canonical files until a rebuild completes.
    lib.write(|_| Ok(())).unwrap();
    assert!(Index::path(lib.root()).exists());
    assert!(!Index::pending_review_state(lib.root()).unwrap().rebuild);
    assert!(matches!(
        Index::open_unmigrated(lib.root()),
        Err(Error::NotFound(_))
    ));
    assert_counts_agree(&lib, &config, &expected_with_recurring);
    assert_eq!(review_count(&lib, &config).unwrap(), expected_review_count);
    assert_eq!(
        voices_needing_names(&lib, &config).unwrap(),
        expected_voices_needing_names
    );

    // After rebuilding the index, every surface still reports the exact same counts.
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_counts_agree(&lib, &config, &expected_with_recurring);
    assert_eq!(review_count(&lib, &config).unwrap(), expected_review_count);
    assert_eq!(
        voices_needing_names(&lib, &config).unwrap(),
        expected_voices_needing_names
    );
}

#[test]
fn short_review_dismissal_succeeds_across_missing_and_incomplete_index() {
    let mut long_voice = spk(1, Some(basis(0)));
    long_voice.talk_s = 10.0;
    let mut short_voice = spk(2, Some(basis(1)));
    short_voice.talk_s = 1.0;
    let m = meeting(MA, 10, vec![long_voice, short_voice]);
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    config.set_review_min_speech_s(3.0).unwrap();

    fs::remove_dir_all(Index::path(lib.root()).parent().unwrap()).unwrap();
    assert!(!Index::path(lib.root()).exists());

    // Preview while the index is missing sees the 1 s voice.
    let preview = preview_short_reviews(&lib, &config).unwrap();
    assert_eq!(
        (preview.voices, preview.meetings, preview.targets.len()),
        (1, 1, 1)
    );
    assert_eq!(preview.targets[0].speaker_id, sid(2));

    // An unrelated write recreates an incomplete database (`meta.complete = '0'`,
    // `pending.rebuild = false`); review surfaces and confirmation keep working
    // without an intervening rebuild.
    lib.write(|_| Ok(())).unwrap();
    assert!(Index::path(lib.root()).exists());
    assert!(!Index::pending_review_state(lib.root()).unwrap().rebuild);
    assert!(matches!(
        Index::open_unmigrated(lib.root()),
        Err(Error::NotFound(_))
    ));

    let loaded = lib.load_meeting(&mid(MA)).unwrap();
    let review = meeting_voice_review(&lib, &config, &loaded).unwrap();
    assert_eq!(review.needs_names, vec![sid(1)]);
    assert_eq!(review.too_short, vec![sid(2)]);
    assert_eq!(review_count(&lib, &config).unwrap(), 1);
    assert_eq!(voices_needing_names(&lib, &config).unwrap(), 1);

    let (outcome, _undo) = lib
        .write(|tx| dismiss_short_reviews(tx, &config, &preview))
        .unwrap();
    assert_eq!(outcome.changed.len(), 1);
    assert!(outcome.skipped.is_empty());
    let after = lib.load_meeting(&mid(MA)).unwrap();
    assert!(review_dismissed(&after, sid(2)));
    assert!(!review_dismissed(&after, sid(1)));
    let review_after = meeting_voice_review(&lib, &config, &after).unwrap();
    assert_eq!(review_after.needs_names, vec![sid(1)]);
    assert!(review_after.too_short.is_empty());

    // Corrupt index files must still surface errors on every review surface.
    fs::write(Index::path(lib.root()), b"not a database").unwrap();
    assert!(meeting_voice_review(&lib, &config, &after).is_err());
    assert!(review_count(&lib, &config).is_err());
    assert!(voices_needing_names(&lib, &config).is_err());
    assert!(configured_review_queue(&lib, &config).is_err());
}

#[test]
fn unindexed_meeting_voice_review_skips_clustering_without_short_voices() {
    let m = meeting(
        "m-c01dc1",
        15,
        vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))],
    );
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    config.set_review_min_speech_s(0.0).unwrap();

    fs::remove_dir_all(Index::path(lib.root()).parent().unwrap()).unwrap();
    let loaded = lib.load_meeting(&mid("m-c01dc1")).unwrap();
    let clusters_before = CLUSTER_RUNS.get();
    let review = meeting_voice_review(&lib, &config, &loaded).unwrap();
    assert_eq!(review.needs_names, vec![sid(2), sid(1)]);
    assert!(review.too_short.is_empty());
    assert_eq!(
        CLUSTER_RUNS.get(),
        clusters_before,
        "meeting voice review without short voices should not cluster"
    );
}

#[test]
fn pending_rebuild_fallback_discovers_restored_meeting_absent_from_sqlite() {
    let m1 = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    // Equal talk_s (20.0 s) on S2 and S10 forces the speaker_id tie-breaker,
    // matching SQLite's textual `ORDER BY s.speaker_id` ("S10" before "S2").
    let s2 = spk(2, Some(basis(1)));
    let mut s10 = spk(10, Some(basis(2)));
    s10.talk_s = s2.talk_s;
    let m2 = meeting(MB, 2, vec![s2, s10]);
    let (_tmp, lib) = setup(Vec::new(), vec![m1, m2]);
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();

    // Corrupt MB's meeting.json and rebuild so SQLite omits MB while setting
    // `pending.rebuild = true`.
    let mb_json = lib.meeting_dir(&mid(MB)).unwrap().join(paths::MEETING_JSON);
    let saved_mb = fs::read(&mb_json).unwrap();
    fs::write(&mb_json, b"{").unwrap();
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert!(
        Index::pending_review_state(lib.root()).unwrap().rebuild,
        "skipped unreadable meeting must leave pending.rebuild set"
    );

    // Restore MB on disk while `pending.rebuild` remains set, and also drop a
    // stale non-canonical `2026/01/backup` copy that sorts ahead of MB's real
    // folder with an extra unnamed speaker S9 and a different title.
    fs::write(&mb_json, &saved_mb).unwrap();
    let mut backup_mb: Meeting = serde_json::from_slice(&saved_mb).unwrap();
    backup_mb.title = Some("Stale backup copy".into());
    backup_mb.speakers.push(spk(9, Some(basis(3))));
    let backup_dir = lib.root().join("2026/01/backup");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::write(
        backup_dir.join(paths::MEETING_JSON),
        serde_json::to_vec(&backup_mb).unwrap(),
    )
    .unwrap();
    assert!(lib.list_meeting_dirs().unwrap().contains(&backup_dir));
    assert!(Index::pending_review_state(lib.root()).unwrap().rebuild);

    let fallback_work = review_work(&lib, &config).unwrap();
    let fallback_keys: Vec<_> = fallback_work
        .queue
        .entries
        .iter()
        .map(|e| (e.item.meeting_id.clone(), e.item.speaker_id))
        .collect();
    let fallback_count = review_count(&lib, &config).unwrap();
    let fallback_voices = voices_needing_names(&lib, &config).unwrap();
    let pending_state = Index::pending_review_state(lib.root()).unwrap();
    let index = Index::open(lib.root()).unwrap();
    let indexed_fallback =
        indexed_meeting_voice_reviews(&lib, &index, &config, &pending_state).unwrap();
    assert!(
        indexed_fallback.contains_key(&mid(MB)),
        "indexed_meeting_voice_reviews must fall back to disk while pending.rebuild is set"
    );
    assert_eq!(
        indexed_fallback[&mid(MB)].needs_names,
        vec![sid(10), sid(2)],
        "fallback per-meeting speakers must exclude backup S9 and sort S10 before S2"
    );
    drop(index);
    assert_eq!(
        fallback_keys,
        vec![(mid(MB), sid(10)), (mid(MB), sid(2)), (mid(MA), sid(1))],
        "restored meeting must appear without backup S9 and sort S10 before S2 on tied talk_s"
    );
    assert!(
        fallback_work
            .queue
            .entries
            .iter()
            .all(|e| e.item.meeting_title.as_deref() != Some("Stale backup copy"))
    );

    // Remove the stray non-canonical backup copy before rebuilding, then verify
    // the clean rebuild yields the exact same queue membership, order (including
    // SQLite's textual tie-breaker `S10` before `S2`) and counts.
    fs::remove_dir_all(&backup_dir).unwrap();
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert!(!Index::pending_review_state(lib.root()).unwrap().rebuild);
    let rebuilt_work = review_work(&lib, &config).unwrap();
    let rebuilt_keys: Vec<_> = rebuilt_work
        .queue
        .entries
        .iter()
        .map(|e| (e.item.meeting_id.clone(), e.item.speaker_id))
        .collect();
    assert_eq!(fallback_keys, rebuilt_keys);
    assert_eq!(fallback_count, review_count(&lib, &config).unwrap());
    assert_eq!(
        fallback_voices,
        voices_needing_names(&lib, &config).unwrap()
    );
}
