//! Live-preview records under the public identity writes: explicit line
//! edits settle every supporting decision, forgetting regenerates the
//! derived notes, user names are validated and unusable evidence is
//! reported and repaired explicitly.

use super::*;
use crate::config::LiveConfig;
use crate::live_identity::{
    LiveAction, LiveAttribution, LiveOutcome, LiveRange, live_review_items, live_reviews,
    refresh_review_notes,
};
use crate::schema::ReviewSource;

const BIA_NAME: &str = "Bia Example";
const ANA_NAME: &str = "Ana Example";

fn live_range(from_s: f64, to_s: f64) -> LiveRange {
    LiveRange {
        track: "system".into(),
        from_sample: (from_s * 16_000.0) as u64,
        to_sample: (to_s * 16_000.0) as u64,
        from: None,
        to: None,
    }
}

fn record(
    decision: u64,
    person: &str,
    span: (f64, f64),
    outcome: LiveOutcome,
    supported: Vec<[f64; 2]>,
) -> LiveAttribution {
    LiveAttribution {
        turn_id: format!("system-{decision}"),
        decision,
        action: LiveAction::Name,
        person_id: Some(pid(person)),
        range: live_range(span.0, span.1),
        from_s: Some(span.0),
        to_s: Some(span.1),
        supported,
        outcome,
        at: schema::now(),
        user_override: false,
        forget_fence: None,
    }
}

#[test]
fn review_badge_replaces_pending_live_decisions_in_both_directions() {
    let a = meeting(MA, 10, Vec::new());
    let mut b = meeting(MB, 11, Vec::new());
    let unresolved = record(1, ANA, (1.0, 2.0), LiveOutcome::Unmapped, Vec::new());
    b.live_attributions.push(unresolved.clone());
    let (_tmp, lib) = setup(Vec::new(), vec![a.clone(), b.clone()]);
    let config = Config::default();
    let assert_badge_and_detail = |expected: &[&str]| {
        let work = review_work(&lib, &config).unwrap();
        assert_eq!(
            work.live
                .iter()
                .map(|row| row.meeting_id.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(work.decision_count(), expected.len());
        assert_eq!(review_count(&lib, &config).unwrap(), expected.len());
    };
    assert_badge_and_detail(&[MB]);

    let mut cleared = b;
    cleared.live_attributions[0].user_override = true;
    lib.write(|tx| tx.save_meeting(&cleared)).unwrap();
    assert_eq!(
        Index::pending_review_meetings(lib.root()).unwrap(),
        BTreeSet::from([mid(MB)])
    );
    assert_badge_and_detail(&[]);

    let mut added = a;
    added.live_attributions.push(unresolved.clone());
    lib.write(|tx| tx.save_meeting(&added)).unwrap();
    assert_badge_and_detail(&[MA]);

    let mut new = meeting(MC, 12, Vec::new());
    new.live_attributions.push(unresolved);
    lib.write(|tx| {
        tx.create_meeting_dir(&new)?;
        tx.save_meeting(&new)
    })
    .unwrap();
    let index = Index::open_unmigrated(lib.root()).unwrap();
    assert_eq!(index.live_review_or_naming_ids().unwrap(), vec![mid(MB)]);
    assert_badge_and_detail(&[MC, MA]);
}

/// One final line (system track, 1–3 s) Ana's two adjacent live turns
/// jointly support (1–2 s and 2–3 s join over it); the first decision
/// created the line. Bia's third turn covers only part of it and asks for
/// review, with its derived note.
fn jointly_supported() -> (TempDir, Library, SegmentFingerprint) {
    let mut m = meeting(MA, 10, Vec::new());
    m.segments = vec![Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id: 0,
        track: "system".into(),
        speaker: None,
        start: 1.0,
        end: 3.0,
        text: "synthetic joint line".into(),
        words: Vec::new(),
    }];
    let fp = segment_fingerprint(&m.segments[0]);
    m.utterance_people.push(schema::UtterancePerson {
        track: fp.track.clone(),
        start: fp.start,
        end: fp.end,
        text_sha256: fp.text_sha256.clone(),
        person_id: pid(ANA),
        at: schema::now(),
        live_decision: Some(1),
    });
    m.live_attributions = vec![
        record(1, ANA, (1.0, 2.0), LiveOutcome::Applied, vec![[1.0, 3.0]]),
        record(2, ANA, (2.0, 3.0), LiveOutcome::Applied, vec![[1.0, 3.0]]),
        record(3, BIA, (2.5, 4.0), LiveOutcome::Partial, vec![[2.5, 3.0]]),
    ];
    let names = BTreeMap::from([
        (pid(ANA), ANA_NAME.to_owned()),
        (pid(BIA), BIA_NAME.to_owned()),
    ]);
    refresh_review_notes(&mut m, &names);
    let (tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), ANA_NAME), Vec::new()),
            (Person::new(pid(BIA), BIA_NAME), Vec::new()),
        ],
        vec![m],
    );
    (tmp, lib, fp)
}

fn live_notes(m: &Meeting) -> Vec<&str> {
    m.review_notes
        .iter()
        .filter(|n| n.source == ReviewSource::LivePreview)
        .map(|n| n.text.as_str())
        .collect()
}

fn speaker_lines(people: &[&str]) -> Meeting {
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0)))]);
    m.source = Source::Recording;
    m.speakers[0].track = "system".into();
    m.segments.clear();
    for (i, person) in people.iter().enumerate() {
        let a = 1.0 + 3.0 * i as f64;
        let mut segment = seg(i as u32, 1, a, "Synthetic final line");
        segment.track = "system".into();
        let fp = segment_fingerprint(&segment);
        let decision = i as u64 + 1;
        m.live_attributions.push(record(
            decision,
            person,
            (fp.start, fp.end),
            LiveOutcome::Applied,
            vec![[fp.start, fp.end]],
        ));
        m.utterance_people.push(schema::UtterancePerson {
            track: fp.track,
            start: fp.start,
            end: fp.end,
            text_sha256: fp.text_sha256,
            person_id: pid(person),
            at: schema::now(),
            live_decision: Some(decision),
        });
        m.segments.push(segment);
    }
    m
}

fn live_people() -> Vec<(Person, Vec<Vec<f32>>)> {
    vec![
        (Person::new(pid(ANA), ANA_NAME), vec![basis(0)]),
        (Person::new(pid(BIA), BIA_NAME), vec![]),
    ]
}

#[test]
fn profile_merge_preserves_current_live_evidence_and_keeps_stale_evidence_fenced() {
    use crate::live_identity::{
        NEVER_FORGOTTEN, NewDecision, forget_fence, read_sidecar, record_decision,
    };

    let mut keep = Person::new(pid(ANA), ANA_NAME);
    keep.is_self = true;
    let mut source = Person::new(pid(BIA), " ");
    source.aliases = vec!["  ".into(), "B. Example".into()];
    let mut m = speaker_lines(&[BIA, BIA]);
    m.participants.push(Participant {
        person_id: Some(source.id.clone()),
        ..Default::default()
    });
    m.live_attributions
        .push(record(3, BIA, (10.0, 11.0), LiveOutcome::Partial, vec![]));
    let (_tmp, lib) = setup(
        vec![(keep, vec![basis(0)]), (source, vec![basis(0)])],
        vec![m.clone()],
    );
    let decide = |tx: &WriteTx<'_>, turn: &str| {
        record_decision(
            tx,
            "s1",
            NewDecision {
                turn_id: turn.into(),
                epoch: 1,
                turn_revision: 1,
                action: LiveAction::Name,
                person_id: Some(pid(BIA)),
                range: live_range(1.0, 3.0),
            },
        )
    };
    lib.write(|tx| {
        assert_eq!(decide(tx, "stale")?.forget_fence, None);
        prepare_tombstone(tx.root(), &HintKeys::new(&pid(BIA), None))?;
        let current = decide(tx, "current")?.forget_fence;
        assert!(current.is_some());
        for record in &mut m.live_attributions[..2] {
            record.forget_fence.clone_from(&current);
        }
        tx.save_meeting(&m)
    })
    .unwrap();
    let row = person_duplicates(&lib, MODEL, None).unwrap().remove(0);
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: row.revision,
    };
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    assert_eq!(
        lib.load_person(&request.keep).unwrap().aliases,
        ["B. Example"]
    );
    let expected_fence = forget_fence(&lib, ANA).unwrap();
    assert_eq!(expected_fence, NEVER_FORGOTTEN);
    let sidecar = read_sidecar(lib.root(), "s1").unwrap().unwrap();
    let current = sidecar.current("current").unwrap();
    assert_eq!(current.person(), Some(&request.keep));
    assert_eq!(current.forget_fence, None);
    let stale = sidecar.current("stale").unwrap();
    assert_eq!(stale.person(), Some(&request.keep));
    assert_ne!(
        stale.forget_fence.as_deref().unwrap_or(NEVER_FORGOTTEN),
        expected_fence
    );
    let mut m = lib.load_meeting(&m.id).unwrap();
    assert_eq!(m.participants[0].person_id.as_ref(), Some(&request.keep));
    assert!(m.participants[0].is_self);
    assert_ne!(
        m.live_attributions[2]
            .forget_fence
            .as_deref()
            .unwrap_or(NEVER_FORGOTTEN),
        expected_fence
    );
    reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
    assert_eq!(
        m.speakers[0].live_promotion.as_ref().unwrap().person_id,
        request.keep
    );
}

#[test]
fn two_lines_confirm_once_and_one_line_stays_a_suggestion_even_with_a_voice_match() {
    let (_tmp, lib) = setup(live_people(), vec![]);
    let people = load_person_samples(&lib, MODEL).unwrap();
    let mut one = speaker_lines(&[ANA]);
    let mut voice_only = one.clone();
    voice_only.utterance_people.clear();
    resolve_meeting(&mut voice_only, MODEL, &people, Some(&thresholds()), None).unwrap();
    assert_eq!(voice_only.speakers[0].assignment, Assignment::Auto);
    resolve_meeting(&mut one, MODEL, &people, Some(&thresholds()), None).unwrap();
    reconcile_live_speakers(&lib, &mut one, &LiveConfig::default()).unwrap();
    assert_eq!(one.speakers[0].assignment, Assignment::Suggested);
    assert_eq!(one.speakers[0].live_suggestion_lines, Some(1));
    assert_eq!(
        one.speakers[0].suggestion.as_ref().unwrap().person_id,
        pid(ANA)
    );
    let mut one_without_match = speaker_lines(&[BIA]);
    resolve_meeting(
        &mut one_without_match,
        MODEL,
        &people,
        Some(&thresholds()),
        None,
    )
    .unwrap();
    reconcile_live_speakers(&lib, &mut one_without_match, &LiveConfig::default()).unwrap();
    assert_eq!(
        one_without_match.speakers[0].assignment,
        Assignment::Suggested
    );
    assert_eq!(
        one_without_match.speakers[0]
            .suggestion
            .as_ref()
            .unwrap()
            .person_id,
        pid(BIA)
    );

    let mut two = speaker_lines(&[ANA, ANA]);
    let higher = LiveConfig {
        promotion_min_lines: std::num::NonZeroUsize::new(3),
        ..Default::default()
    };
    reconcile_live_speakers(&lib, &mut two, &higher).unwrap();
    assert_eq!(two.speakers[0].assignment, Assignment::Suggested);
    reconcile_live_speakers(&lib, &mut two, &LiveConfig::default()).unwrap();
    assert_eq!(two.speakers[0].assignment, Assignment::Confirmed);
    assert_eq!(
        two.speakers[0]
            .live_promotion
            .as_ref()
            .unwrap()
            .decision_ids,
        [1, 2]
    );
    let mut shared = two.clone();
    let mut secondary = shared.live_attributions[0].clone();
    secondary.decision = 3;
    shared.live_attributions[0].user_override = true;
    shared.live_attributions.push(secondary);
    reconcile_live_speakers(&lib, &mut shared, &LiveConfig::default()).unwrap();
    assert_eq!(
        shared.speakers[0]
            .live_promotion
            .as_ref()
            .unwrap()
            .decision_ids,
        [2, 3]
    );

    let first = two.clone();
    reconcile_live_speakers(&lib, &mut two, &LiveConfig::default()).unwrap();
    assert_eq!(two, first);
    lib.write(|tx| {
        sync_live_promotions(tx, None, &two, MODEL)?;
        sync_live_promotions(tx, Some(&first), &two, MODEL)
    })
    .unwrap();
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    assert_eq!(queue.list(crate::queue::CONFIRM_KIND).unwrap().len(), 1);
}

/// What the recheck after a naming does to a meeting (`reresolve::plan_meeting`
/// in the pipeline), without captions.
fn recheck(lib: &Library) -> Meeting {
    with_index(lib, |tx, index| {
        let people = load_person_samples(lib, MODEL)?;
        let mut m = tx.load_meeting(&mid(MA))?;
        crate::live_identity::recheck_meeting(lib, &mut m)?;
        resolve_meeting(&mut m, MODEL, &people, None, None)?;
        let proven = caption_proven(lib, &m)?;
        reconcile_auto_groups(&mut m, &proven);
        guard_automatic_names(&mut m);
        reconcile_live_speakers(lib, &mut m, &LiveConfig::default())?;
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)?;
        Ok(m)
    })
    .unwrap()
}

/// The recheck that a naming starts derives names and lines from what was named
/// while recording. That is no decision made since, so Undo at once still
/// works, gives the sample back and leaves what the recheck derived.
#[test]
fn undo_returns_a_sample_after_the_recheck_updates_live_names() {
    let (blair, dana) = (ANA, BIA);
    for case in [
        "a live line of the speaker loses its support",
        "another voice gets its live name back",
        "another voice gets its first live name",
    ] {
        for rename in [true, false] {
            let case_name = format!("{case}, rename: {rename}");
            let mut m = speaker_lines(&[]);
            let mut other = Speaker::new(sid(2), "system");
            other.talk_s = 6.0;
            m.speakers.push(other);
            for (id, speaker, start) in [
                (0, 1, 1.0),
                (1, 1, 4.0),
                (2, 2, 11.0),
                (3, 2, 14.0),
                (4, 2, 17.0),
            ] {
                let mut line = seg(id, speaker, start, "Synthetic final line");
                line.track = "system".into();
                m.segments.push(line);
            }
            // Turns named while recording: who, and the lines they became.
            let named: &[(&str, &[usize])] = match case {
                "a live line of the speaker loses its support" => &[(blair, &[0, 1])],
                "another voice gets its live name back" => &[(dana, &[2]), (dana, &[3])],
                _ => &[(dana, &[2]), (dana, &[3]), (blair, &[4])],
            };
            for (i, (person, lines)) in named.iter().enumerate() {
                let decision = i as u64 + 1;
                let lines: Vec<_> = lines.iter().map(|&l| m.segments[l].clone()).collect();
                let span = (lines[0].start, lines[lines.len() - 1].end);
                let supported = lines.iter().map(|l| [l.start, l.end]).collect();
                let applied = LiveOutcome::Applied;
                m.live_attributions
                    .push(record(decision, person, span, applied, supported));
                for line in &lines {
                    let fp = segment_fingerprint(line);
                    m.utterance_people.push(schema::UtterancePerson {
                        track: fp.track,
                        start: fp.start,
                        end: fp.end,
                        text_sha256: fp.text_sha256,
                        person_id: pid(person),
                        at: schema::now(),
                        live_decision: Some(decision),
                    });
                }
            }
            let people = [(blair, "Blair Example"), (dana, "Dana Example")]
                .map(|(id, name)| (Person::new(pid(id), name), Vec::new()));
            let (_tmp, lib) = setup(people.into(), vec![m]);
            let load = || lib.load_meeting(&mid(MA)).unwrap();
            match case {
                "another voice gets its live name back" => {
                    assert!(recheck(&lib).speakers[1].live_promotion.is_some());
                    attribute(&lib, &[4], Some("Alex Example")).unwrap();
                    attribute(&lib, &[4], None).unwrap();
                }
                "another voice gets its first live name" => {
                    assert!(recheck(&lib).speakers[1].live_promotion.is_none());
                    attribute(&lib, &[4], None).unwrap();
                }
                _ => {}
            }
            assert!(load().speakers[1].live_promotion.is_none(), "{case_name}");
            let name = |person: &str| {
                with_index(&lib, |tx, index| {
                    record_review_edit(tx, index, MODEL, |tx, index| {
                        name_speaker(tx, index, &mid(MA), sid(1), person, Vec::new(), MODEL)
                    })
                })
                .unwrap()
                .1
                .unwrap()
            };
            let prints = || lib.load_voiceprints(&pid(blair)).unwrap().embeddings;
            name(blair);
            attribute(&lib, &[0], Some("Alex Example")).unwrap();
            let sample = prints();
            assert_eq!(sample.len(), 1, "{case_name}");
            let before = load();
            let mut edit = if rename {
                name("Casey Example")
            } else {
                recorded_removal(&lib, &pid(blair), &sample[0].id)
            };
            assert!(prints().is_empty(), "{case_name}");
            let after = recheck(&lib);
            if case == "a live line of the speaker loses its support" {
                let count = before.utterance_people.len();
                assert_eq!(after.utterance_people.len(), count - 1, "{case_name}");
            } else {
                assert!(after.speakers[1].live_promotion.is_some(), "{case_name}");
            }
            let undone = edit.replay(&lib, false).map_err(|e| e.code());
            assert_eq!(undone, Ok(()), "{case_name}");
            assert_eq!(prints(), sample, "{case_name}");
            assert_eq!(load().speakers[1], after.speakers[1], "{case_name}");
            assert_eq!(
                load().utterance_people,
                after.utterance_people,
                "{case_name}"
            );
        }
    }
}

/// Clearing one line settles the whole decision made while recording. Undo
/// still notices when another of its lines is cleared later.
#[test]
fn undo_refuses_a_sample_after_a_line_named_while_recording_is_cleared() {
    let blair = pid(ANA);
    for (earlier, later) in [(&[1][..], &[2][..]), (&[], &[1, 2])] {
        let case = format!("cleared before: {earlier:?}, after: {later:?}");
        let mut m = speaker_lines(&[ANA, ANA, ANA]);
        // One decision over lines 1 and 2, none over line 0.
        let (start, end) = (m.segments[1].start, m.segments[2].end);
        let supported = [1, 2].map(|i| [m.segments[i].start, m.segments[i].end]);
        let applied = LiveOutcome::Applied;
        m.live_attributions = vec![record(1, ANA, (start, end), applied, supported.into())];
        m.utterance_people.remove(0);
        for line in &mut m.utterance_people {
            line.live_decision = Some(1);
        }
        let people = vec![(Person::new(blair.clone(), "Blair Example"), Vec::new())];
        let (_tmp, lib) = setup(people, vec![m]);
        with_index(&lib, |tx, index| {
            name_speaker(tx, index, &mid(MA), sid(1), ANA, Vec::new(), MODEL)
        })
        .unwrap();
        attribute(&lib, &[0], Some("Alex Example")).unwrap();
        if !earlier.is_empty() {
            attribute(&lib, earlier, None).unwrap();
        }
        let sample = lib.load_voiceprints(&blair).unwrap().embeddings;
        assert_eq!(sample.len(), 1, "{case}");
        let edit = recorded_removal(&lib, &blair, &sample[0].id);
        let left = recheck(&lib).utterance_people.len();
        assert_eq!(left, 1 + later.len(), "{case}");
        attribute(&lib, later, None).unwrap();
        check_sample_undo(&lib, &blair, edit, None, &case);
    }
}

#[test]
fn conflicting_live_or_saved_line_names_block_automatic_voice_naming() {
    let (_tmp, lib) = setup(live_people(), vec![]);
    let people = load_person_samples(&lib, MODEL).unwrap();
    let mut mixed = speaker_lines(&[ANA, ANA, BIA]);
    resolve_meeting(&mut mixed, MODEL, &people, Some(&thresholds()), None).unwrap();
    reconcile_live_speakers(&lib, &mut mixed, &LiveConfig::default()).unwrap();
    assert_eq!(mixed.speakers[0].assignment, Assignment::None);
    assert!(
        mixed
            .review_notes
            .iter()
            .all(|note| note.source != ReviewSource::SpeakerIdentity)
    );
    let people_lookup = crate::render::PeopleLookup::new(lib.list_people().unwrap());
    let (_, note) = visible_review_notes(&mixed, &people_lookup)
        .find(|(_, note)| note.source == ReviewSource::SpeakerIdentity)
        .unwrap();
    for word in [ANA_NAME, BIA_NAME, "00:00:01", "00:00:07"] {
        assert!(note.text.contains(word), "{}", note.text);
    }
    assert_eq!(mixed.utterance_people.len(), 3);

    let mut saved = speaker_lines(&[BIA]);
    saved.live_attributions.clear();
    saved.utterance_people[0].live_decision = None;
    resolve_meeting(&mut saved, MODEL, &people, Some(&thresholds()), None).unwrap();
    assert_eq!(saved.speakers[0].assignment, Assignment::None);
    assert_eq!(
        saved.speakers[0]
            .identity_conflict
            .as_ref()
            .unwrap()
            .candidate,
        Some(pid(ANA))
    );
    let names = UserSpeakerEvidence::of(&saved);
    assert!(!names.allows_sample(sid(1), &pid(ANA), 0.5, 1.5));
    assert!(names.allows_sample(sid(1), &pid(ANA), 4.0, 6.0));

    let auto = &mut saved.speakers[0];
    auto.assignment = Assignment::Auto;
    auto.person_id = Some(pid(BIA));
    resolve_meeting(&mut saved, MODEL, &people, Some(&thresholds()), None).unwrap();
    assert_eq!(saved.speakers[0].assignment, Assignment::None);
    assert_eq!(
        saved.speakers[0]
            .identity_conflict
            .as_ref()
            .unwrap()
            .candidate,
        Some(pid(ANA))
    );
}

#[test]
fn identity_conflict_messages_distinguish_people_with_the_same_name() {
    let mut a = Person::new(pid(ANA), "Rina Example");
    a.emails = vec!["shared@example.test".into(), "rina@example.test".into()];
    let mut b = Person::new(pid(BIA), "Rina Example");
    b.emails = vec!["SHARED@example.test".into()];
    let (_tmp, lib) = setup(vec![(a, vec![]), (b, vec![])], vec![]);
    let mut m = speaker_lines(&[BIA, BIA]);
    m.speakers[0].identity_conflict =
        UserSpeakerEvidence::of(&m).conflict(&m, sid(1), Some(&pid(ANA)));
    let people_lookup = crate::render::PeopleLookup::new(lib.list_people().unwrap());
    let notes: Vec<_> = visible_review_notes(&m, &people_lookup).collect();
    assert_eq!(notes.len(), 1);
    let note = notes[0].1.text.clone();
    assert!(note.contains("Rina Example (rina@example.test)"), "{note}");
    assert!(note.contains("Rina Example (profile b2b2b2)"), "{note}");
    with_index(&lib, |tx, index| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)
    })
    .unwrap();
    assert_eq!(
        review_queue(&lib, None).unwrap()[0]
            .identity_conflict
            .as_deref(),
        Some(note.as_str()),
    );
}

#[test]
fn undo_fence_follows_live_lines_through_a_speaker_split() {
    let mut old = speaker_lines(&[ANA, ANA, ANA, ANA]);
    old.speakers[0].live_speaker_override = true;
    let (_tmp, lib) = setup(live_people(), vec![]);
    let mut split = old.clone();
    split.speakers = vec![
        Speaker::new(sid(3), "system"),
        Speaker::new(sid(4), "system"),
    ];
    for (i, segment) in split.segments.iter_mut().enumerate() {
        segment.speaker = Some(if i < 2 { sid(3) } else { sid(4) });
    }
    carry_live_speaker_overrides(&old, &mut split);
    reconcile_live_speakers(&lib, &mut split, &LiveConfig::default()).unwrap();
    assert!(
        split
            .speakers
            .iter()
            .all(|speaker| speaker.live_speaker_override && speaker.live_promotion.is_none())
    );
}

#[test]
fn live_naming_respects_rejections_explicit_names_and_the_paired_microphone() {
    let (_tmp, lib) = setup(live_people(), vec![]);
    let mut named = speaker_lines(&[ANA, ANA]);
    named.speakers[0].rejected_person_ids = vec![pid(ANA)];
    reconcile_live_speakers(&lib, &mut named, &LiveConfig::default()).unwrap();
    assert!(named.speakers[0].live_promotion.is_none());
    assert!(
        named.speakers[0]
            .identity_conflict
            .as_ref()
            .unwrap()
            .rejected
    );

    named.speakers[0].person_id = Some(pid(BIA));
    named.speakers[0].assignment = Assignment::Confirmed;
    reconcile_live_speakers(&lib, &mut named, &LiveConfig::default()).unwrap();
    assert_eq!(named.speakers[0].named_person(), Some(&pid(BIA)));
    assert!(named.speakers[0].live_promotion.is_none());

    let mut mic = speaker_lines(&[ANA, ANA]);
    mic.tracks = vec![
        schema::Track {
            id: "system".into(),
            role: schema::TrackRole::System,
        },
        schema::Track {
            id: "mic".into(),
            role: schema::TrackRole::Mic,
        },
    ];
    mic.speakers[0].track = "mic".into();
    for line in &mut mic.segments {
        line.track = "mic".into();
    }
    for line in &mut mic.utterance_people {
        line.track = "mic".into();
    }
    for r in &mut mic.live_attributions {
        r.range.track = "mic".into();
    }
    reconcile_live_speakers(&lib, &mut mic, &LiveConfig::default()).unwrap();
    assert!(mic.speakers[0].live_promotion.is_none());
    lib.write(|tx| {
        let mut person = lib.load_person(&pid(ANA))?;
        person.is_self = true;
        tx.save_person(&person)
    })
    .unwrap();
    reconcile_live_speakers(&lib, &mut mic, &LiveConfig::default()).unwrap();
    assert_eq!(mic.speakers[0].named_person(), Some(&pid(ANA)));
}

#[test]
fn clear_forget_and_undo_remove_only_the_samples_the_live_name_taught() {
    for action in ["clear", "forget", "undo"] {
        let mut m = speaker_lines(&[ANA, ANA]);
        let (_tmp, lib) = setup(live_people(), vec![m.clone()]);
        reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
        let mut print = new_voiceprint(
            &pid(ANA),
            MODEL,
            &m,
            &basis(0),
            1.0,
            3.0,
            VoiceprintKind::LiveConfirmation,
            Strength::Confirmed,
        );
        print.source.set_speaker(&m, sid(1));
        with_index(&lib, |tx, index| {
            tx.upsert_voiceprints(&pid(ANA), vec![print])?;
            save_and_index(tx, index, &mut m)
        })
        .unwrap();
        if action == "undo" {
            seed_search_approval(&lib, &m.id, crate::queue::JobState::Failed);
        }
        with_index(&lib, |tx, index| {
            match action {
                "clear" => {
                    let mut cleared = m.clone();
                    cleared.live_attributions[1].action = LiveAction::Clear;
                    cleared.live_attributions[1].outcome = LiveOutcome::Cleared;
                    cleared.utterance_people.pop();
                    reconcile_live_speakers(&lib, &mut cleared, &LiveConfig::default())?;
                    sync_live_promotions(tx, Some(&m), &cleared, MODEL)?;
                    save_and_index(tx, index, &mut cleared)?;
                }
                "forget" => {
                    assert_eq!(forget_voice(tx, index, ANA)?.speakers_changed, 1);
                }
                "undo" => {
                    undo_live_promotion(
                        tx,
                        index,
                        &m.id,
                        &crate::live_identity::speaker_namings(&m)[0],
                    )?;
                }
                _ => unreachable!(),
            }
            Ok(())
        })
        .unwrap();
        if action == "undo" {
            assert_search_refresh_preserved(&lib, &m.id);
        }
        let mut saved = lib.load_meeting(&m.id).unwrap();
        assert!(saved.speakers[0].named_person().is_none(), "{action}");
        assert!(
            lib.load_voiceprints(&pid(ANA))
                .unwrap()
                .embeddings
                .iter()
                .all(|print| print.source.kind != VoiceprintKind::LiveConfirmation)
        );
        reconcile_live_speakers(&lib, &mut saved, &LiveConfig::default()).unwrap();
        assert!(saved.speakers[0].live_promotion.is_none(), "{action}");
        if action == "undo" {
            assert!(saved.speakers[0].live_speaker_override);
            assert_eq!(saved.utterance_people.len(), 2);
            assert_eq!(lib.load_voiceprints(&pid(ANA)).unwrap().embeddings.len(), 1);
            let people = load_person_samples(&lib, MODEL).unwrap();
            resolve_meeting(&mut saved, MODEL, &people, Some(&thresholds()), None).unwrap();
            reconcile_live_speakers(&lib, &mut saved, &LiveConfig::default()).unwrap();
            assert!(saved.speakers[0].named_person().is_none());
        }
    }
}

#[test]
fn grouping_and_ungrouping_preserve_a_members_live_promotion_and_voiceprint() {
    let mut m = speaker_lines(&[ANA, ANA]);
    let mut confirmed = spk(2, Some(basis(0)));
    confirmed.track = "system".into();
    m.speakers[0].id = sid(2);
    for segment in &mut m.segments {
        segment.speaker = Some(sid(2));
    }
    confirmed.id = sid(1);
    confirmed.assignment = Assignment::Confirmed;
    confirmed.person_id = Some(pid(ANA));
    m.speakers.insert(0, confirmed);

    let (_tmp, lib) = setup(live_people(), vec![m.clone()]);
    reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
    let before = m.speaker(sid(2)).unwrap().clone();
    assert!(before.live_promotion.is_some());
    let mut print = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m,
        &basis(0),
        1.0,
        3.0,
        VoiceprintKind::LiveConfirmation,
        Strength::Confirmed,
    );
    print.source.set_speaker(&m, sid(2));
    with_index(&lib, |tx, index| {
        tx.upsert_voiceprints(&pid(ANA), vec![print.clone()])?;
        save_and_index(tx, index, &mut m)
    })
    .unwrap();
    let group = with_index(&lib, |tx, index| {
        group_speakers(
            tx,
            index,
            &m.id,
            sid(1),
            &[sid(2)],
            schema::GroupOrigin::User,
            &SpeakerFence::of(&m),
            MODEL,
            None,
        )
    })
    .unwrap()
    .group;
    assert_eq!(group.kept, sid(1));
    let grouped = lib.load_meeting(&m.id).unwrap();
    assert_eq!(grouped.speaker(sid(2)), Some(&before));
    with_index(&lib, |tx, index| {
        ungroup_speakers(tx, index, &m.id, &group.id, &SpeakerFence::of(&grouped))
    })
    .unwrap();
    let ungrouped = lib.load_meeting(&m.id).unwrap();
    assert_eq!(ungrouped.speaker(sid(2)), Some(&before));
    assert!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .contains(&print)
    );
}

#[test]
fn undo_manual_name_restores_the_live_suggestion_after_rechecking() {
    let mut m = speaker_lines(&[ANA]);
    let (_tmp, lib) = setup(live_people(), vec![m.clone()]);
    reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
    let mut edit = with_index(&lib, |tx, index| {
        save_and_index(tx, index, &mut m)?;
        record_review_edit(tx, index, MODEL, |tx, index| {
            name_speaker(tx, index, &m.id, sid(1), BIA, Vec::new(), MODEL)
        })
    })
    .unwrap()
    .1
    .unwrap();
    edit.replay(&lib, false).unwrap();
    let mut restored = lib.load_meeting(&m.id).unwrap();
    reconcile_live_speakers(&lib, &mut restored, &LiveConfig::default()).unwrap();
    assert_eq!(restored.speakers[0], m.speakers[0]);
    lib.write(|tx| tx.save_meeting(&restored)).unwrap();
    edit.replay(&lib, true).unwrap();
}

#[test]
fn merging_away_the_only_live_suggestion_is_reversible_after_reevaluation() {
    let mut m = speaker_lines(&[ANA]);
    let mut other = spk(2, None);
    other.track = "system".into();
    m.speakers.push(other);
    let mut second = seg(1, 2, 4.0, "Other voice");
    second.track = "system".into();
    m.segments.push(second);
    let (_tmp, lib) = setup(live_people(), vec![m.clone()]);
    reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
    assert_eq!(m.speakers[0].live_suggestion_lines, Some(1));
    let mut edit = with_index(&lib, |tx, index| {
        save_and_index(tx, index, &mut m)?;
        let spec = plan_line_merge(&m, &[0], MergeKeep::Second)?;
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_transcript_lines(tx, index, &m.id, &spec, MODEL, &Default::default())
        })
    })
    .unwrap()
    .1
    .unwrap();
    let mut merged = lib.load_meeting(&m.id).unwrap();
    reconcile_live_speakers(&lib, &mut merged, &LiveConfig::default()).unwrap();
    lib.write(|tx| tx.save_meeting(&merged)).unwrap();
    edit.replay(&lib, false).unwrap();
    assert_eq!(
        lib.load_meeting(&m.id).unwrap().speakers[0].live_suggestion_lines,
        Some(1)
    );
    edit.replay(&lib, true).unwrap();
    assert!(
        lib.load_meeting(&m.id).unwrap().speakers[0]
            .suggestion
            .is_none()
    );
    let mut name = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            name_speaker(tx, index, &m.id, sid(1), BIA, Vec::new(), MODEL)
        })
    })
    .unwrap()
    .1
    .unwrap();
    name.replay(&lib, false).unwrap();
    let unnamed = lib.load_meeting(&m.id).unwrap();
    assert!(unnamed.speakers[0].live_speaker_override);
    assert_eq!(
        edit.replay(&lib, false).unwrap_err().code(),
        "identity_edit_changed"
    );
    assert_eq!(lib.load_meeting(&m.id).unwrap(), unnamed);
}

#[test]
fn grouped_promotion_still_requires_enough_lines_on_one_raw_speaker() {
    let mut m = speaker_lines(&[ANA, ANA, ANA]);
    let mut member = spk(2, None);
    member.track = "system".into();
    m.speakers[0].talk_s = 30.0;
    m.speakers.push(member);
    m.segments[2].speaker = Some(sid(2));
    let (_tmp, lib) = setup(live_people(), vec![m.clone()]);
    reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
    assert!(m.speakers[0].live_promotion.is_some());
    with_index(&lib, |tx, index| save_and_index(tx, index, &mut m)).unwrap();
    let out = with_index(&lib, |tx, index| {
        group_speakers(
            tx,
            index,
            &m.id,
            sid(1),
            &[sid(2)],
            schema::GroupOrigin::User,
            &SpeakerFence::of(&m),
            MODEL,
            None,
        )
    })
    .unwrap();
    assert_eq!(out.group.kept, sid(1));
    let before = lib.load_meeting(&m.id).unwrap();
    assert!(before.speakers[0].live_promotion.is_some());
    let line = segment_fingerprint(&before.segments[1]);
    with_index(&lib, |tx, index| {
        set_utterance_people(tx, index, &m.id, &[line], None, MODEL)
    })
    .unwrap();
    let after = lib.load_meeting(&m.id).unwrap();
    assert_eq!(
        effective_attribution(&after)
            .iter()
            .filter(|line| line.live_decision.is_some())
            .count(),
        2
    );
    assert!(after.speakers[0].live_promotion.is_none());
}

#[test]
fn the_library_review_list_is_every_meetings_open_live_decisions() {
    let (_tmp, lib, fp) = jointly_supported();
    let quiet = meeting(MB, 11, vec![spk(1, None)]);
    lib.write(|tx| {
        tx.create_meeting_dir(&quiet)?;
        tx.save_meeting(&quiet)
    })
    .unwrap();
    let before = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(effective_attribution(&before)[0].live_decision, Some(1));

    let reviews = live_reviews(&lib).unwrap();
    assert_eq!(
        reviews.len(),
        1,
        "a meeting without open decisions is not listed"
    );
    assert_eq!(reviews[0].meeting_id, mid(MA));
    assert_eq!(reviews[0].recording_sha256, None, "no audio to play");
    assert_eq!(reviews[0].items, live_review_items(&before));
    assert_eq!(reviews[0].items[0].lines, vec![fp.clone()]);

    with_index(&lib, |tx, idx| {
        set_utterance_people(tx, idx, &mid(MA), std::slice::from_ref(&fp), None, MODEL)
    })
    .unwrap();
    assert!(
        live_reviews(&lib).unwrap().is_empty(),
        "settled by the line edit"
    );
}

/// An unmapped decision (its audio was cut: no final line to correct) next
/// to a line the user corrected on the meeting.
fn unmapped() -> (TempDir, Library) {
    let mut m = meeting(MA, 10, Vec::new());
    m.segments = vec![Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id: 0,
        track: "system".into(),
        speaker: None,
        start: 1.0,
        end: 3.0,
        text: "synthetic user line".into(),
        words: Vec::new(),
    }];
    let fp = segment_fingerprint(&m.segments[0]);
    m.utterance_people.push(schema::UtterancePerson {
        track: fp.track,
        start: fp.start,
        end: fp.end,
        text_sha256: fp.text_sha256,
        person_id: pid(ANA),
        at: schema::now(),
        live_decision: None,
    });
    let mut cut = record(4, BIA, (40.0, 42.0), LiveOutcome::Unmapped, Vec::new());
    cut.from_s = None;
    cut.to_s = None;
    m.live_attributions = vec![cut];
    let names = BTreeMap::from([(pid(BIA), BIA_NAME.to_owned())]);
    refresh_review_notes(&mut m, &names);
    setup(
        vec![
            (Person::new(pid(ANA), ANA_NAME), Vec::new()),
            (Person::new(pid(BIA), BIA_NAME), vec![basis(1)]),
        ],
        vec![m],
    )
}

fn dismiss(lib: &Library, decision: u64, key: &str) -> Result<LiveDismissOutcome> {
    with_index(lib, |tx, idx| {
        dismiss_live_review(tx, idx, &mid(MA), decision, key)
    })
}

#[test]
fn an_unmapped_decision_is_left_as_transcribed_and_stays_settled() {
    let (_tmp, lib) = unmapped();
    let before = lib.load_meeting(&mid(MA)).unwrap();
    let prints = lib.load_voiceprints(&pid(BIA)).unwrap();
    let items = live_review_items(&before);
    assert_eq!(items.len(), 1);
    assert!(
        !items[0].mapped && items[0].lines.is_empty(),
        "nothing to correct"
    );
    assert_eq!(live_notes(&before).len(), 1);

    assert_eq!(
        dismiss(&lib, 99, &items[0].review_key).unwrap_err().code(),
        "not_found"
    );
    let done = dismiss(&lib, 4, &items[0].review_key).unwrap();
    assert!(done.changed);
    assert_eq!(done.remaining, 0);

    let after = lib.load_meeting(&mid(MA)).unwrap();
    assert!(live_review_items(&after).is_empty());
    assert!(live_notes(&after).is_empty());
    assert_eq!(
        after.utterance_people, before.utterance_people,
        "lines untouched"
    );
    assert_eq!(after.speakers, before.speakers);
    assert_eq!(after.live_attributions[0].outcome, LiveOutcome::Unmapped);
    assert_eq!(
        lib.load_voiceprints(&pid(BIA)).unwrap(),
        prints,
        "nothing learned"
    );
    assert!(live_reviews(&lib).unwrap().is_empty());

    // Durable and idempotent: a rebuild brings nothing back, a repeat
    // changes nothing.
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    let again = dismiss(&lib, 4, &items[0].review_key).unwrap();
    assert!(!again.changed);
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap(), after);
}

#[test]
fn a_changed_item_or_a_reused_number_is_refused_as_stale() {
    let (_tmp, lib, _fp) = jointly_supported();
    let shown = live_review_items(&lib.load_meeting(&mid(MA)).unwrap());
    let key = shown[0].review_key.clone();
    assert_eq!(
        dismiss(&lib, 3, "not-the-key").unwrap_err().code(),
        STALE_REVIEW
    );

    // A reprocess rewrote the line the decision overlaps.
    lib.write(|tx| {
        tx.update_meeting(&mid(MA), |m| {
            m.segments[0].text = "synthetic rewritten line".into();
            Ok(())
        })
        .map(|_| ())
    })
    .unwrap();
    assert_eq!(dismiss(&lib, 3, &key).unwrap_err().code(), STALE_REVIEW);
    let fresh = live_review_items(&lib.load_meeting(&mid(MA)).unwrap());
    assert_eq!(fresh.len(), 1, "still awaiting review");

    // The same decision number now stands for another turn and range.
    let fresh_key = fresh[0].review_key.clone();
    lib.write(|tx| {
        tx.update_meeting(&mid(MA), |m| {
            let r = m
                .live_attributions
                .iter_mut()
                .find(|a| a.decision == 3)
                .unwrap();
            r.turn_id = "system-reused".into();
            r.range = live_range(2.6, 4.0);
            Ok(())
        })
        .map(|_| ())
    })
    .unwrap();
    assert_eq!(
        dismiss(&lib, 3, &fresh_key).unwrap_err().code(),
        STALE_REVIEW
    );
    let current = live_review_items(&lib.load_meeting(&mid(MA)).unwrap());
    assert!(dismiss(&lib, 3, &current[0].review_key).unwrap().changed);
}

#[test]
fn a_forgotten_decision_is_not_settled_and_nobody_comes_back() {
    let (_tmp, lib, _fp) = jointly_supported();
    let key = live_review_items(&lib.load_meeting(&mid(MA)).unwrap())[0]
        .review_key
        .clone();
    with_index(&lib, |tx, idx| forget_person(tx, idx, BIA)).unwrap();
    let forgotten = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(dismiss(&lib, 3, &key).unwrap_err().code(), STALE_REVIEW);
    assert_eq!(
        lib.load_meeting(&mid(MA)).unwrap(),
        forgotten,
        "nothing written"
    );
    assert!(!lib.person_dir(&pid(BIA)).exists());
    let r = forgotten
        .live_attributions
        .iter()
        .find(|a| a.decision == 3)
        .unwrap();
    assert_eq!(
        (r.outcome, r.person_id.as_ref()),
        (LiveOutcome::Forgotten, None)
    );
}

#[test]
fn a_person_with_only_an_open_live_decision_shows_it_until_settled() {
    let (_tmp, lib, _fp) = jointly_supported();
    let view = |lib: &Library| {
        let index = Index::open_readonly(lib.root()).unwrap();
        person_view(lib, &index, &pid(BIA)).unwrap()
    };
    let shown = view(&lib);
    assert_eq!(
        shown.meetings.len(),
        1,
        "no speaker, no line: the decision only"
    );
    let m = &shown.meetings[0];
    assert_eq!(m.meeting_id, mid(MA));
    assert!(m.speakers.is_empty() && m.lines == 0);
    assert_eq!(m.live_review.len(), 1);
    assert_eq!(m.live_review[0].decision, 3);
    // No speaker: no talk time, serialized as 0.0, never -0.0.
    assert!(m.talk_s == 0.0 && m.talk_s.is_sign_positive());
    let json = serde_json::to_string(&shown).unwrap();
    assert!(json.contains(r#""talk_s":0.0"#), "{json}");

    dismiss(&lib, 3, &m.live_review[0].review_key).unwrap();
    assert!(view(&lib).meetings.is_empty());
}

fn rename_bia(lib: &Library) -> crate::ops::PersonEditOutcome {
    let spec = PersonEditSpec {
        name: Some("Bia Silva".into()),
        ..PersonEditSpec::default()
    };
    with_index(lib, |tx, index| edit_person(tx, index, &pid(BIA), &spec)).unwrap()
}

#[test]
fn a_rename_and_its_undo_reach_the_notes_about_recording_time_names() {
    let (_tmp, lib, _fp) = jointly_supported();
    // Two more notes, the first dismissed, with one from another source last.
    let mut m = lib.load_meeting(&mid(MA)).unwrap();
    for (decision, person) in [(4, BIA), (5, ANA)] {
        let span = (decision as f64 * 10.0, decision as f64 * 10.0 + 1.0);
        let turn = record(decision, person, span, LiveOutcome::Unmapped, vec![]);
        m.live_attributions.push(turn);
    }
    let names = [(ANA, ANA_NAME), (BIA, BIA_NAME)].map(|(id, name)| (pid(id), name.to_owned()));
    refresh_review_notes(&mut m, &BTreeMap::from(names));
    m.review_notes.remove(1);
    m.add_review_notes(ReviewSource::Enrichment, ["Check the date.".to_owned()]);
    m.segments[0].words = vec![schema::Word {
        text: "synthetic".into(),
        start: 1.0,
        end: 1.5,
    }];
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let notes = || {
        let saved = lib.load_meeting(&mid(MA)).unwrap();
        assert_eq!(saved.segments, m.segments, "with the word timings");
        saved.review_notes
    };
    let before = notes();
    assert!(before[0].text.contains(BIA_NAME) && before[1].text.contains(ANA_NAME));
    let mut renamed = before.clone();
    renamed[0].text = renamed[0].text.replace(BIA_NAME, "Bia Silva");

    // Bia is named only by the open decisions.
    let saved = rename_bia(&lib);
    assert_eq!(saved.meetings_rerendered, 1);
    assert_eq!(notes(), renamed);
    let undo_id = saved.undo_id.unwrap();
    with_index(&lib, |tx, index| {
        undo_person_edit(tx, index, &pid(BIA), &undo_id)
    })
    .unwrap();
    assert_eq!(notes(), before);
}

#[test]
fn a_note_about_the_same_lines_never_takes_another_persons_name() {
    let mut m = meeting(MA, 10, Vec::new());
    m.live_attributions = [(1, ANA), (2, BIA)]
        .map(|(n, id)| record(n, id, (1.0, 2.0), LiveOutcome::Conflicting, vec![]))
        .into();
    let names = [(ANA, ANA_NAME), (BIA, BIA_NAME)].map(|(id, name)| (pid(id), name.to_owned()));
    refresh_review_notes(&mut m, &BTreeMap::from(names));
    m.review_notes.remove(0);
    let bias_note = m.review_notes.clone();
    // Bia was renamed, or that profile cannot be read.
    let ana = Person::new(pid(ANA), ANA_NAME);
    let renamed = Person::new(pid(BIA), "Bia Silva");
    for people in [vec![ana.clone(), renamed], vec![ana]] {
        let people = crate::render::PeopleLookup::new(people);
        crate::live_identity::rename_in_review_notes(&mut m, &people);
        assert_eq!(m.review_notes, bias_note);
    }

    // The old name that stays there goes when Bia is forgotten.
    let (_tmp, lib) = setup(live_people(), vec![m]);
    rename_bia(&lib);
    let record = lib.meeting_dir(&mid(MA)).unwrap().join(paths::MEETING_JSON);
    assert!(fs::read_to_string(&record).unwrap().contains(BIA_NAME));
    with_index(&lib, |tx, index| forget_person(tx, index, BIA)).unwrap();
    let left = fs::read_to_string(record).unwrap();
    assert!(!left.contains(BIA_NAME) && !left.contains("Bia Silva"));
}

#[test]
fn clearing_a_jointly_supported_line_overrides_every_supporting_decision() {
    let (_tmp, lib, fp) = jointly_supported();
    let before = lib.load_meeting(&mid(MA)).unwrap();
    assert_eq!(live_notes(&before).len(), 1);
    assert!(live_notes(&before)[0].contains(BIA_NAME));
    let items = live_review_items(&before);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].decision, 3);
    assert_eq!(items[0].lines, vec![fp.clone()]);

    let cleared = with_index(&lib, |tx, idx| {
        set_utterance_people(tx, idx, &mid(MA), std::slice::from_ref(&fp), None, MODEL)
    })
    .unwrap();
    assert!(cleared.utterance_people.is_empty());
    // Not only the decision the line recorded: every one claiming it.
    assert!(cleared.live_attributions.iter().all(|a| a.user_override));
    // The partial decision the user settled leaves review and its note.
    assert!(live_review_items(&cleared).is_empty());
    assert!(live_notes(&cleared).is_empty());

    // Durable: reloading and rebuilding the index bring nothing back.
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    let after = lib.load_meeting(&mid(MA)).unwrap();
    assert!(after.utterance_people.is_empty());
    assert!(after.live_attributions.iter().all(|a| a.user_override));
    assert!(effective_attribution(&after)[0].person_id.is_none());
    // A repeated clear changes nothing.
    let again = with_index(&lib, |tx, idx| {
        set_utterance_people(tx, idx, &mid(MA), std::slice::from_ref(&fp), None, MODEL)
    })
    .unwrap();
    assert_eq!(again, after);
}

#[test]
fn forgetting_a_person_regenerates_live_notes_without_their_name() {
    let mut m = meeting(MA, 10, Vec::new());
    m.segments = vec![Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id: 0,
        track: "system".into(),
        speaker: None,
        start: 1.0,
        end: 3.0,
        text: "synthetic disputed line".into(),
        words: Vec::new(),
    }];
    m.live_attributions = vec![
        record(
            1,
            ANA,
            (1.0, 3.0),
            LiveOutcome::Conflicting,
            vec![[1.0, 3.0]],
        ),
        record(
            2,
            BIA,
            (1.0, 3.0),
            LiveOutcome::Conflicting,
            vec![[1.0, 3.0]],
        ),
    ];
    let names = BTreeMap::from([
        (pid(ANA), ANA_NAME.to_owned()),
        (pid(BIA), BIA_NAME.to_owned()),
    ]);
    refresh_review_notes(&mut m, &names);
    assert_eq!(live_notes(&m).len(), 2);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), ANA_NAME), Vec::new()),
            (Person::new(pid(BIA), BIA_NAME), Vec::new()),
        ],
        vec![m],
    );

    with_index(&lib, |tx, idx| forget_person(tx, idx, ANA)).unwrap();
    let after = lib.load_meeting(&mid(MA)).unwrap();
    let notes = live_notes(&after);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(BIA_NAME));
    assert!(
        after
            .review_notes
            .iter()
            .all(|n| !n.text.contains(ANA_NAME))
    );
    let ana = &after.live_attributions[0];
    assert_eq!(ana.outcome, LiveOutcome::Forgotten);
    assert!(ana.person_id.is_none());
    let items = live_review_items(&after);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].person_id, Some(pid(BIA)));
    // Nothing on disk names the forgotten person.
    assert!(!md(&lib, MA).contains(ANA_NAME));
}

#[test]
fn user_name_writes_refuse_control_characters() {
    let m = meeting(MA, 10, vec![spk(1, None)]);
    let (_tmp, lib) = setup(Vec::new(), vec![m]);
    for bad in ["Ana\u{202E}xample", "Ana\nExample", "Ana\u{0007}"] {
        let err = with_index(&lib, |tx, idx| {
            name_speaker(tx, idx, &mid(MA), sid(1), bad, Vec::new(), MODEL)
        })
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input", "{bad:?}");
        let fp = segment_fingerprint(&lib.load_meeting(&mid(MA)).unwrap().segments[0]);
        let err = with_index(&lib, |tx, idx| {
            set_utterance_people(tx, idx, &mid(MA), &[fp], Some(bad), MODEL)
        })
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input", "{bad:?}");
    }
    // Nothing was created and no reevaluation was requested.
    assert!(lib.list_people().unwrap().is_empty());
    assert!(crate::learning::status(&lib, MODEL).unwrap().is_none());
    // A plain name still creates the person.
    let out = with_index(&lib, |tx, idx| {
        name_speaker(
            tx,
            idx,
            &mid(MA),
            sid(1),
            "  Ana Example ",
            Vec::new(),
            MODEL,
        )
    })
    .unwrap();
    assert!(out.created);
    assert_eq!(out.person_name, ANA_NAME);
    assert!(
        serde_json::to_value(&out)
            .unwrap()
            .get("person_name")
            .is_none()
    );
    assert_eq!(lib.load_person(&out.person_id).unwrap().name, ANA_NAME);
}

/// A stored vector of `dim` raw values (bypassing normalisation).
fn raw_print(person: &str, values: &[f32], start: f64) -> Voiceprint {
    let mut vp = confirmed_print(&pid(person), &basis(0), start);
    vp.dim = values.len();
    vp.vector_b64 = schema::encode_vector(values);
    vp
}

#[test]
fn non_finite_samples_never_rank_and_are_repaired_explicitly() {
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), ANA_NAME), vec![basis(1)]),
            (Person::new(pid(BIA), BIA_NAME), Vec::new()),
        ],
        Vec::new(),
    );
    let mut nan = vec![0.0; DIM];
    nan[0] = f32::NAN;
    lib.write(|tx| {
        tx.upsert_voiceprints(&pid(ANA), vec![raw_print(ANA, &nan, 6.0)])?;
        tx.upsert_voiceprints(&pid(BIA), vec![raw_print(BIA, &[f32::INFINITY; DIM], 3.0)])
    })
    .unwrap();
    // Read: the NaN and infinite samples are skipped; Bia has none left.
    let tracked = load_person_samples_tracked(&lib, MODEL).unwrap();
    assert!(tracked.degraded && !tracked.cacheable);
    assert!(load_person_samples_strict(&lib, MODEL).is_err());
    let people = tracked.samples;
    assert_eq!(people.all().len(), 1);
    assert_eq!(people.all()[0].person_id, pid(ANA));
    assert_eq!(people.all()[0].confirmed.len(), 1);
    let mut matched = meeting(MA, 10, vec![spk(1, Some(basis(1)))]);
    resolve_meeting(&mut matched, MODEL, &people, Some(&thresholds()), None).unwrap();
    assert_eq!(matched.speakers[0].assignment, Assignment::Suggested);
    let ranked = identity::rank(&basis(0), people.all(), &[], None, None);
    assert!(ranked.iter().all(|r| r.score.is_finite()));
    assert_eq!(ranked.len(), 1);

    // A non-finite centroid neither ranks nor names nor teaches.
    let mut s = spk(1, None);
    s.centroid = Some(Centroid::new(MODEL, &nan, 3));
    let mut m = meeting(MA, 10, vec![s]);
    let changes = resolve_meeting(&mut m, MODEL, &people, Some(&thresholds()), None).unwrap();
    assert!(changes.is_empty());
    assert_eq!(m.speakers[0].assignment, Assignment::None);
    assert_eq!(weak_sample(&m, sid(1), &pid(ANA)).unwrap(), None);
    assert!(
        voice_matches(&people, &m, sid(1), None, None, MODEL, 3)
            .unwrap()
            .is_empty()
    );

    // The check reports counts and IDs only; the repair is explicit.
    let check = identity_check(&lib).unwrap();
    assert!(!check.is_clean());
    assert_eq!(
        check.unusable,
        vec![
            UnusableSamples {
                person_id: pid(ANA),
                undecodable: 0,
                non_finite: 1,
            },
            UnusableSamples {
                person_id: pid(BIA),
                undecodable: 0,
                non_finite: 1,
            },
        ]
    );
    let json = serde_json::to_string(&check).unwrap();
    assert!(!json.contains(ANA_NAME) && !json.contains(BIA_NAME));
    let before = fs::read(lib.person_dir(&pid(ANA)).join(paths::VOICEPRINTS_JSON)).unwrap();
    let repaired = lib
        .write(|tx| repair_identity_with_search(tx, None, None))
        .unwrap();
    assert_eq!(repaired.samples_removed, 2);
    assert_eq!(repaired.people, vec![pid(ANA), pid(BIA)]);
    assert!(!repaired.learning.is_empty());
    assert_ne!(
        fs::read(lib.person_dir(&pid(ANA)).join(paths::VOICEPRINTS_JSON)).unwrap(),
        before
    );
    assert!(identity_check(&lib).unwrap().is_clean());
    assert_eq!(lib.load_voiceprints(&pid(ANA)).unwrap().embeddings.len(), 1);
    let again = lib
        .write(|tx| repair_identity_with_search(tx, None, None))
        .unwrap();
    assert_eq!(again.samples_removed, 0);
}

#[test]
fn confirmed_identity_repair_preserves_newly_affected_profiles_and_changed_samples() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let put = |person: &str, values: &[f32]| {
        lib.write(|tx| tx.upsert_voiceprints(&pid(person), vec![raw_print(person, values, 6.0)]))
            .unwrap();
    };
    lib.write(|tx| {
        tx.save_person(&Person::new(pid(ANA), ANA_NAME))?;
        tx.save_person(&Person::new(pid(BIA), BIA_NAME))
    })
    .unwrap();
    put(ANA, &[f32::NAN; DIM]);
    let approved = lib
        .admit(|| Ok(identity_check(&lib)?.repair_targets))
        .unwrap();
    assert_eq!(approved.len(), 1);

    // Another profile becomes affected between the admission and repair locks.
    put(BIA, &[f32::NAN; DIM]);
    let repaired = lib
        .write(|tx| repair_identity_with_search(tx, Some("approved-search"), Some(&approved)))
        .unwrap();
    assert_eq!(repaired.samples_removed, 1);
    assert_eq!(repaired.people, vec![pid(ANA)]);
    assert!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    assert_eq!(lib.load_voiceprints(&pid(BIA)).unwrap().embeddings.len(), 1);

    // The visible count and person are unchanged, but their sample is replaced.
    let approved = lib
        .admit(|| Ok(identity_check(&lib)?.repair_targets))
        .unwrap();
    put(BIA, &[f32::INFINITY; DIM]);
    let before = lib.load_voiceprints(&pid(BIA)).unwrap();
    let error = lib
        .write(|tx| repair_identity_with_search(tx, Some("approved-search"), Some(&approved)))
        .unwrap_err();
    assert_eq!(error.code(), crate::confirmation::CHANGED_CODE);
    assert_eq!(lib.load_voiceprints(&pid(BIA)).unwrap(), before);
}

/// The voiceprints file in `holder`'s folder as a bad restore leaves it: it
/// names Bia, whose own samples a save would replace.
fn misplace_prints(lib: &Library, holder: &str, print: Voiceprint) {
    let mut prints = Voiceprints::empty(pid(BIA));
    prints.embeddings.push(print);
    let path = lib.person_dir(&pid(holder)).join(paths::VOICEPRINTS_JSON);
    crate::fsutil::write_json_atomic(&path, &prints).unwrap();
}

#[test]
fn withdrawals_never_write_a_misplaced_voiceprints_file_over_its_owner() {
    for action in ["line", "live", "group", "migrate", "delete"] {
        let mut m = match action {
            "live" => speaker_lines(&[CAI, CAI]),
            _ => meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]),
        };
        let people = [(ANA, ANA_NAME), (BIA, BIA_NAME), (CAI, "Cai Example")]
            .map(|(id, name)| (Person::new(pid(id), name), vec![basis(3)]));
        let (_tmp, lib) = setup(people.into(), vec![m.clone()]);
        let sample = |m: &Meeting, person: &str, speaker: u32, kind| {
            let mut print = new_voiceprint(
                &pid(person),
                MODEL,
                m,
                &basis(0),
                1.0,
                3.0,
                kind,
                Strength::Confirmed,
            );
            print.source.set_speaker(m, sid(speaker));
            print
        };
        match action {
            "line" => {
                for (i, person) in [ANA, CAI].into_iter().enumerate() {
                    m.utterance_people.push(entry(&m.segments[i], person));
                    let mut print = sample(&m, person, 1, VoiceprintKind::Confirmation);
                    print.source.line = Some(segment_fingerprint(&m.segments[i]));
                    if person == CAI {
                        misplace_prints(&lib, CAI, print);
                    } else {
                        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![print]))
                            .unwrap();
                    }
                }
            }
            "live" => {
                reconcile_live_speakers(&lib, &mut m, &LiveConfig::default()).unwrap();
                assert!(m.speakers[0].live_promotion.is_some());
                misplace_prints(
                    &lib,
                    CAI,
                    sample(&m, CAI, 1, VoiceprintKind::LiveConfirmation),
                );
            }
            "group" => {
                for (i, person) in [ANA, CAI].into_iter().enumerate() {
                    m.speakers[i].assignment = Assignment::Auto;
                    m.speakers[i].person_id = Some(pid(person));
                }
                let auto = |n, person| weak_sample(&m, sid(n), &pid(person)).unwrap().unwrap();
                lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![auto(1, ANA)]))
                    .unwrap();
                misplace_prints(&lib, CAI, auto(2, CAI));
            }
            _ => misplace_prints(&lib, CAI, sample(&m, CAI, 1, VoiceprintKind::Confirmation)),
        }
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        let files = || {
            [ANA, BIA, CAI].map(|person| {
                fs::read(lib.person_dir(&pid(person)).join(paths::VOICEPRINTS_JSON)).unwrap()
            })
        };
        let before = files();

        let result = with_index(&lib, |tx, index| match action {
            "line" => {
                let lines: Vec<_> = m.segments.iter().map(segment_fingerprint).collect();
                set_utterance_people(tx, index, &m.id, &lines, None, MODEL).map(drop)
            }
            "live" => {
                let naming = &crate::live_identity::speaker_namings(&m)[0];
                undo_live_promotion(tx, index, &m.id, naming).map(drop)
            }
            "group" => drop_member_auto_samples(tx, &m, &[sid(1), sid(2)]),
            "migrate" => {
                let mut next = m.clone();
                migrate_sample_speakers(tx, &mut next, &[sid(1)], |_| Some(sid(2))).map(drop)
            }
            _ => crate::lifecycle::record_meeting_gone(tx, index, &m.id),
        });
        match action {
            // A sweep of every profile goes on without the misplaced file.
            "migrate" => result.unwrap(),
            _ => assert_eq!(result.unwrap_err().code(), "invalid_input", "{action}"),
        }
        assert!(files() == before, "{action} changed a voiceprints file");
    }
}

#[test]
fn a_misplaced_voiceprints_file_suggests_no_duplicate() {
    let people = [(ANA, ANA_NAME), (BIA, BIA_NAME), (CAI, "Cai Example")]
        .into_iter()
        .zip([basis(0), basis(1), basis(2)])
        .map(|((id, name), voice)| (Person::new(pid(id), name), vec![voice]));
    let (_tmp, lib) = setup(people.collect(), vec![]);
    misplace_prints(&lib, CAI, confirmed_print(&pid(BIA), &basis(0), 0.0));

    assert!(person_duplicates(&lib, MODEL, None).unwrap().is_empty());
    let pair = PersonPair::new(pid(ANA), pid(CAI));
    let refused = preview_person_merge(&lib, &pair, MODEL).unwrap_err();
    assert_eq!(refused.code(), "invalid_input");
}

#[test]
fn an_edit_checks_automatic_speakers_before_its_first_write() {
    for action in ["reject", "line", "target"] {
        let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
        for (speaker, person) in m.speakers.iter_mut().zip([ANA, CAI]) {
            speaker.assignment = Assignment::Auto;
            speaker.person_id = Some(pid(person));
        }
        let auto = |m: &Meeting, n, person| weak_sample(m, sid(n), &pid(person)).unwrap().unwrap();
        let (ana, cai) = (auto(&m, 1, ANA), auto(&m, 2, CAI));
        if action == "target" {
            // Only the line's new name brings the misplaced file into the edit.
            m.speakers[1].assignment = Assignment::None;
            m.speakers[1].person_id = None;
        }
        let people = [(ANA, ANA_NAME), (BIA, BIA_NAME), (CAI, "Cai Example")]
            .map(|(id, name)| (Person::new(pid(id), name), vec![basis(3)]));
        let (_tmp, lib) = setup(people.into(), vec![m.clone()]);
        lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![ana]))
            .unwrap();
        misplace_prints(&lib, CAI, cai);
        let files = || {
            let voice = |id| lib.person_dir(&pid(id)).join(paths::VOICEPRINTS_JSON);
            let record = lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_JSON);
            [voice(ANA), voice(BIA), voice(CAI), record].map(|file| fs::read(file).unwrap())
        };
        let before = files();
        let refused = with_index(&lib, |tx, index| match action {
            "reject" => reject_suggestion(tx, index, &m.id, sid(1), None, MODEL, None).map(drop),
            "target" => record_review_edit(tx, index, MODEL, |tx, index| {
                let line = segment_fingerprint(&m.segments[0]);
                set_utterance_people(tx, index, &m.id, &[line], Some(CAI), MODEL)
            })
            .map(drop),
            _ => {
                let line = segment_fingerprint(&m.segments[1]);
                set_utterance_people(tx, index, &m.id, &[line], Some("Dan Example"), MODEL)
                    .map(drop)
            }
        })
        .unwrap_err();
        assert_eq!(refused.code(), "invalid_input", "{action}");
        assert!(files() == before, "{action} changed a file");
        assert_eq!(lib.list_people().unwrap().len(), 3, "{action}");
        assert!(
            crate::learning::status(&lib, MODEL).unwrap().is_none(),
            "{action} requested a recheck"
        );
    }
}

#[test]
fn only_a_replay_that_can_withdraw_samples_opens_voice_files() {
    let mut m = meeting(MA, 10, vec![spk(1, Some(basis(0))), spk(2, Some(basis(1)))]);
    m.speakers[0].assignment = Assignment::Auto;
    m.speakers[0].person_id = Some(pid(CAI));
    let people = [(ANA, ANA_NAME), (BIA, BIA_NAME), (CAI, "Cai Example")]
        .map(|(id, name)| (Person::new(pid(id), name), vec![basis(3)]));
    let (_tmp, lib) = setup(people.into(), vec![m.clone()]);
    let line = segment_fingerprint(&m.segments[0]);
    let mut named = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            set_utterance_people(tx, index, &m.id, &[line], Some(ANA), MODEL)
        })
    })
    .unwrap()
    .1
    .unwrap();
    let mut tagged = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            tag(tx, index, &m.id, &["plan".into()], &[])
        })
    })
    .unwrap()
    .1
    .unwrap();
    // "Can't tell" and "Different speakers" change speakers, but no sample.
    let fence = SpeakerFence::of(&lib.load_meeting(&m.id).unwrap());
    let mut dismissed = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            dismiss_review(tx, index, &m.id, sid(2), &fence)
        })
    })
    .unwrap()
    .1
    .unwrap();
    let mut separated = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            mark_not_same(tx, index, &m.id, sid(1), sid(2), &fence)
        })
    })
    .unwrap()
    .1
    .unwrap();
    misplace_prints(&lib, ANA, confirmed_print(&pid(BIA), &basis(0), 0.0));
    for redo in [false, true] {
        dismissed.replay(&lib, redo).unwrap();
        separated.replay(&lib, redo).unwrap();
    }

    let tags = || lib.load_meeting(&m.id).unwrap().effective_tags();
    tagged.replay(&lib, false).unwrap();
    assert!(tags().is_empty());
    tagged.replay(&lib, true).unwrap();
    assert_eq!(tags(), ["plan"]);
    assert_eq!(
        named.replay(&lib, false).unwrap_err().code(),
        "invalid_input"
    );
    assert_eq!(lib.load_meeting(&m.id).unwrap().utterance_people.len(), 1);
}

#[test]
fn emptied_sentence_is_not_reattributed_by_recheck_and_restores_live_promotion() {
    for shared_decision in [false, true] {
        let mut s1 = spk(1, Some(basis(0)));
        s1.track = "system".into();
        let mut m = meeting(MA, 10, vec![s1]);
        m.segments = vec![
            Segment {
                id: 0,
                track: "system".into(),
                speaker: Some(sid(1)),
                start: 1.0,
                end: 3.0,
                text: "First sentence.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
            Segment {
                id: 1,
                track: "system".into(),
                speaker: Some(sid(1)),
                start: 3.0,
                end: 5.0,
                text: "Second sentence.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
        ];
        let records = if shared_decision {
            vec![record(
                1,
                ANA,
                (1.0, 5.0),
                LiveOutcome::Unmapped,
                Vec::new(),
            )]
        } else {
            vec![
                record(1, ANA, (1.0, 3.0), LiveOutcome::Unmapped, Vec::new()),
                record(2, ANA, (3.0, 5.0), LiveOutcome::Unmapped, Vec::new()),
            ]
        };
        let (_tmp, lib) = setup(
            vec![(Person::new(pid(ANA), ANA_NAME), Vec::new())],
            vec![m.clone()],
        );
        crate::live_identity::apply_records(&lib, &mut m, records).unwrap();
        let live_cfg = LiveConfig {
            promotion_min_lines: std::num::NonZeroUsize::new(2),
            ..LiveConfig::default()
        };
        reconcile_live_speakers(&lib, &mut m, &live_cfg).unwrap();
        assert_eq!(m.utterance_people.len(), 2, "shared={shared_decision}");
        assert!(
            m.speaker(sid(1)).unwrap().live_promotion.is_some(),
            "two lines promote S1 (shared={shared_decision})"
        );
        with_index(&lib, |tx, idx| save_and_index(tx, idx, &mut m)).unwrap();

        // Empty the first sentence while retaining the second.
        let fp0 = segment_fingerprint(&m.segments[0]);
        with_index(&lib, |tx, idx| {
            edit_transcript_text(
                tx,
                idx,
                &m.id,
                &[SegmentTextEdit {
                    fingerprint: fp0,
                    text: String::new(),
                }],
                None,
                Some(MODEL),
            )
        })
        .unwrap();
        let mut after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(after.utterance_people.len(), 1, "shared={shared_decision}");
        assert!(
            after.speaker(sid(1)).unwrap().live_promotion.is_none(),
            "emptying first sentence retracts 2-line promotion (shared={shared_decision})"
        );

        // Two successive rechecks must not recreate the deleted sentence's
        // attribution, emit a false Unmapped review note, or re-promote S1
        // from a single visible line.
        for pass in 1..=2 {
            crate::live_identity::recheck_meeting(&lib, &mut after).unwrap();
            reconcile_live_speakers(&lib, &mut after, &live_cfg).unwrap();
            assert_eq!(
                after.utterance_people.len(),
                1,
                "recheck #{pass} must not reattribute emptied segment (shared={shared_decision})"
            );
            assert!(
                after.speaker(sid(1)).unwrap().live_promotion.is_none(),
                "recheck #{pass} must not confirm S1 from one visible line (shared={shared_decision})"
            );
            assert_eq!(
                after.speaker(sid(1)).unwrap().live_suggestion_lines,
                Some(1),
                "recheck #{pass} keeps 1-line suggestion (shared={shared_decision})"
            );
            assert!(
                after
                    .live_attributions
                    .iter()
                    .all(|r| r.outcome == LiveOutcome::Applied),
                "deleted-sentence decision must stay Applied, not Unmapped (pass={pass}, shared={shared_decision})"
            );
            if !shared_decision {
                assert!(
                    after.live_attributions[0].supported.is_empty(),
                    "deleted-sentence decision has empty supported spans (pass={pass})"
                );
            }
            assert!(
                after
                    .review_notes
                    .iter()
                    .all(|n| n.source != ReviewSource::LivePreview),
                "no false LivePreview review note on deleted sentence (pass={pass}, shared={shared_decision})"
            );
            assert!(
                live_review_items(&after).is_empty(),
                "no false live review item on deleted sentence (pass={pass}, shared={shared_decision})"
            );
        }

        // Counter-check: a decision overlapping zero segments on the track
        // still becomes Unmapped and emits a LivePreview review note.
        let mut with_unmapped = after.clone();
        with_unmapped.live_attributions.push(record(
            99,
            ANA,
            (50.0, 52.0),
            LiveOutcome::Unmapped,
            Vec::new(),
        ));
        crate::live_identity::recheck_meeting(&lib, &mut with_unmapped).unwrap();
        assert_eq!(
            with_unmapped.live_attributions.last().unwrap().outcome,
            LiveOutcome::Unmapped
        );
        assert!(
            with_unmapped
                .review_notes
                .iter()
                .any(|n| n.source == ReviewSource::LivePreview)
        );

        // Even an older meeting that still carries an existing textless
        // UtterancePerson entry awaiting reconciliation must not count it.
        let empty_fp = segment_fingerprint(&after.segments[0]);
        let mut legacy = after.clone();
        legacy.utterance_people.push(schema::UtterancePerson {
            track: empty_fp.track.clone(),
            start: empty_fp.start,
            end: empty_fp.end,
            text_sha256: empty_fp.text_sha256.clone(),
            person_id: pid(ANA),
            at: schema::now(),
            live_decision: Some(1),
        });
        assert_eq!(
            UserSpeakerEvidence::of(&legacy).raw_lines(sid(1)).len(),
            1,
            "UserSpeakerEvidence must ignore textless segments (shared={shared_decision})"
        );
        reconcile_live_speakers(&lib, &mut legacy, &live_cfg).unwrap();
        assert!(
            legacy.speaker(sid(1)).unwrap().live_promotion.is_none(),
            "lingering textless UtterancePerson must not confirm S1 (shared={shared_decision})"
        );

        // Save rechecked meeting and Restore the emptied sentence: both the
        // attribution and the 2-line live promotion return cleanly.
        with_index(&lib, |tx, idx| save_and_index(tx, idx, &mut after)).unwrap();
        with_index(&lib, |tx, idx| {
            restore_transcript_text(tx, idx, &m.id, &[empty_fp], None, Some(MODEL))
        })
        .unwrap();
        let mut restored = lib.load_meeting(&m.id).unwrap();
        assert_eq!(restored.segments[0].text, "First sentence.");
        crate::live_identity::recheck_meeting(&lib, &mut restored).unwrap();
        reconcile_live_speakers(&lib, &mut restored, &live_cfg).unwrap();
        assert_eq!(
            restored.utterance_people.len(),
            2,
            "Restore + recheck restores live attribution (shared={shared_decision})"
        );
        assert!(
            restored.speaker(sid(1)).unwrap().live_promotion.is_some(),
            "Restore + recheck restores 2-line live promotion (shared={shared_decision})"
        );
    }
}
