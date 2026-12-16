//! Property-based tests for undo/redo and review history (design §4, §6.4, §7.1).
//!
//! Covers:
//! - In-memory `ReviewEdit` undo/redo across speaker naming, rejection,
//!   grouping/ungrouping, not-same separation, line attribution, review
//!   dismissal/restoration, duplicate-person dismissal, title/tag/action edits.
//!   (Per docs/design.md §4, `ReviewEdit` identity history lives in memory and
//!   does not survive app restarts.)
//! - Independent-edit preservation and conflict refusal (`identity_edit_changed`).
//! - Persistent person-edit Undo (`people/<id>/.edit-undo.json`), which DOES
//!   survive restarting/reopening the library from disk.
//! - Bulk short-voice dismissal (`BulkDismiss::replay`) undo/redo round-trip.

use std::collections::{BTreeMap, BTreeSet};

use broscribe_core::{
    Library, MeetingId, PersonId, SpeakerId,
    config::Config,
    ops::{
        self, NewPersonSpec, PersonEditSpec, PersonPair, ReviewEdit, SpeakerFence,
        dismiss_person_duplicate, dismiss_review, dismiss_short_reviews, group_speakers,
        mark_not_same, preview_short_reviews, record_review_edit, restore_review,
        segment_fingerprint, set_utterance_people, undo_person_edit, ungroup_speakers,
    },
    schema::{
        Action, ActionStatus, Assignment, Centroid, Decision, Enrichment, GroupOrigin, Meeting,
        Person, ProcessingStatus, Segment, Source, Speaker, StatusSource, Suggestion,
    },
};
use chrono::{DateTime, FixedOffset, TimeDelta};
use proptest::prelude::*;

const TEST_MODEL: &str = "nemo-titanet-large";

const TITLES: &[&str] = &[
    "Design Sync",
    "Weekly Standup",
    "Architecture Deep Dive",
    "Release Triage",
];

const TAGS: &[&str] = &["alpha", "beta", "gamma", "delta"];

const NAMES: &[&str] = &[
    "Alex Example",
    "Blair Example",
    "Casey Example",
    "Devon Example",
    "Ellis Example",
];

fn prop_config(long_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                .ok()
                .is_some_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { 32 }
        });
    ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    }
}

fn base_time() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-11-12T10:00:00+00:00").unwrap()
}

fn unit_vec(dim: usize, axis: usize) -> Vec<f32> {
    let mut v = vec![0.0_f32; dim];
    v[axis % dim] = 1.0;
    v
}

fn make_speaker(num: u32, talk_s: f64, axis: usize, suggestion: Option<PersonId>) -> Speaker {
    Speaker {
        id: SpeakerId::new(num).unwrap(),
        track: "system".into(),
        talk_s,
        clean_speech: vec![[
            f64::from((num - 1) * 15),
            f64::from((num - 1) * 15) + talk_s,
        ]],
        centroid: Some(Centroid::new(TEST_MODEL, &unit_vec(8, axis), 2)),
        person_id: None,
        assignment: Assignment::None,
        auto_source: None,
        score: None,
        suggestion: suggestion.map(|person_id| Suggestion {
            person_id,
            score: 0.74,
        }),
        live_suggestion_lines: None,
        live_promotion: None,
        live_speaker_override: false,
        identity_conflict: None,
        rejected_person_ids: Vec::new(),
        review_dismissed_at: None,
    }
}

fn seed_meeting(id: MeetingId, people: &[PersonId], speaker_talk_s: f64) -> Meeting {
    let started_at = base_time();
    let mut meeting = Meeting::new(id, Source::Import, started_at);
    meeting.title = Some("Initial Review Meeting".into());
    meeting.duration_s = 60.0;
    meeting.processing.status = ProcessingStatus::Done;
    meeting.add_tag("seed");
    for i in 1..=3u32 {
        let suggestion = (i == 1 && !people.is_empty()).then(|| people[0].clone());
        meeting
            .speakers
            .push(make_speaker(i, speaker_talk_s, i as usize, suggestion));
        let start = f64::from((i - 1) * 15);
        meeting.segments.push(Segment {
            original_text: None,
            id: i,
            track: "system".into(),
            speaker: Some(SpeakerId::new(i).unwrap()),
            start,
            end: start + speaker_talk_s,
            text: format!("Synthetic transcript line {i} for review testing."),
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });
    }
    let rev = broscribe_core::index::meeting_window_revision(&meeting);
    meeting.enrichment = Some(Enrichment {
        provider: "synthetic-local".into(),
        model: Some("synthetic-v1".into()),
        requested_model: Some("synthetic-v1".into()),
        model_reported: true,
        created_at: started_at + TimeDelta::minutes(1),
        stale: false,
        revision: rev,
        attribution_revision: String::new(),
        line_people: BTreeMap::new(),
        summary: "Synthetic summary.".into(),
        topics: vec!["review".into()],
        keywords: vec!["history".into()],
        tags: Vec::new(),
        decisions: vec![Decision {
            id: "dec-1".into(),
            text: "Keep undo deterministic".into(),
            at_s: 2.0,
            by_speaker: Some(SpeakerId::new(1).unwrap()),
            by_name: None,
        }],
        actions: vec![Action {
            id: "act-1".into(),
            text: "Verify undo stack".into(),
            owner_speaker: Some(SpeakerId::new(1).unwrap()),
            owner_name: None,
            original_owner: None,
            due_user_set: false,
            due: None,
            at_s: 4.0,
            status: ActionStatus::Open,
            status_source: StatusSource::default(),
            status_updated_at: None,
            stale: false,
        }],
        instructions: None,
        template_id: None,
        template_name: None,
    });
    meeting
}

/// Canonical slice of state tracked by `ReviewEdit`.
#[derive(Clone, Debug, PartialEq)]
struct TrackedState {
    title: Option<String>,
    tags: Vec<String>,
    tags_removed: Vec<String>,
    actions: Option<Vec<Action>>,
    speakers: Vec<Speaker>,
    groups: Vec<broscribe_core::schema::SpeakerGroup>,
    not_same: Vec<[SpeakerId; 2]>,
    participants: Vec<broscribe_core::schema::Participant>,
    utterance_people: Vec<broscribe_core::schema::UtterancePerson>,
    people_voiceprints: BTreeMap<PersonId, serde_json::Value>,
    people_details: BTreeMap<PersonId, (Person, String)>,
    exclusions: BTreeSet<PersonPair>,
}

fn speaker_without_sticky_override(mut speaker: Speaker) -> Speaker {
    // `ReviewEdit::apply` intentionally preserves `live_speaker_override = true`
    // (one-way latch so recording-time live promotions never reappear after an
    // explicit edit or undo; see `ops/review_history.rs` & `ops/tests/live.rs`).
    speaker.live_speaker_override = false;
    speaker
}

fn capture_tracked(lib: &Library, meeting_id: &MeetingId, people: &[PersonId]) -> TrackedState {
    let m = lib.load_meeting(meeting_id).unwrap();
    let mut people_voiceprints = BTreeMap::new();
    let mut people_details = BTreeMap::new();
    for pid in people {
        let mut prints = serde_json::to_value(lib.load_voiceprints(pid).unwrap()).unwrap();
        // Replay gives each removal a fresh stamp to invalidate older queued jobs.
        // Keep the decision, speech scope and embeddings in the comparison.
        if let Some(removals) = prints.get_mut("removed_confirmations") {
            for removal in removals.as_object_mut().unwrap().values_mut() {
                removal.as_object_mut().unwrap().remove("stamp");
            }
        }
        people_voiceprints.insert(pid.clone(), prints);
        if let Ok((mut p, notes)) = lib.load_person_with_notes(pid) {
            p.hue = Some(p.hue());
            people_details.insert(pid.clone(), (p, notes));
        }
    }
    let excl_path = lib
        .root()
        .join(broscribe_core::paths::PEOPLE_DIR)
        .join(".merge-exclusions.json");
    let exclusions: BTreeSet<PersonPair> = std::fs::read(&excl_path)
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("valid merge exclusions json"))
        .unwrap_or_default();
    TrackedState {
        title: m.title,
        tags: m.tags,
        tags_removed: m.tags_removed,
        actions: m.enrichment.map(|e| e.actions),
        speakers: m
            .speakers
            .into_iter()
            .map(speaker_without_sticky_override)
            .collect(),
        groups: m.speaker_groups,
        not_same: m.not_same,
        participants: m.participants,
        utterance_people: m.utterance_people,
        people_voiceprints,
        people_details,
        exclusions,
    }
}

#[derive(Clone, Debug)]
enum ReviewAction {
    NameSpeaker {
        speaker_slot: usize,
        person_idx: usize,
    },
    NameSpeakerNewPerson {
        speaker_slot: usize,
    },
    RejectSuggestion {
        speaker_slot: usize,
        person_idx: usize,
    },
    GroupSpeakers {
        kept_slot: usize,
        member_slot: usize,
    },
    UngroupFirst,
    MarkNotSame {
        a_slot: usize,
        b_slot: usize,
    },
    AttributeLine {
        seg_slot: usize,
        person_idx: Option<usize>,
    },
    DismissReview {
        speaker_slot: usize,
    },
    RestoreReview {
        speaker_slot: usize,
    },
    EditTitle {
        title_idx: usize,
    },
    EditTags {
        add_idx: usize,
        remove_idx: usize,
    },
    ToggleAction {
        done: bool,
    },
    DismissDuplicate {
        a_idx: usize,
        b_idx: usize,
    },
    Undo,
    Redo,
}

fn review_action_strategy() -> impl Strategy<Value = ReviewAction> {
    prop_oneof![
        4 => (0..3usize, 0..3usize).prop_map(|(speaker_slot, person_idx)| {
            ReviewAction::NameSpeaker { speaker_slot, person_idx }
        }),
        1 => (0..3usize).prop_map(|speaker_slot| ReviewAction::NameSpeakerNewPerson { speaker_slot }),
        2 => (0..3usize, 0..3usize).prop_map(|(speaker_slot, person_idx)| {
            ReviewAction::RejectSuggestion { speaker_slot, person_idx }
        }),
        3 => (0..3usize, 0..3usize).prop_map(|(kept_slot, member_slot)| {
            ReviewAction::GroupSpeakers { kept_slot, member_slot }
        }),
        2 => Just(ReviewAction::UngroupFirst),
        2 => (0..3usize, 0..3usize).prop_map(|(a_slot, b_slot)| {
            ReviewAction::MarkNotSame { a_slot, b_slot }
        }),
        3 => (0..3usize, proptest::option::of(0..3usize)).prop_map(|(seg_slot, person_idx)| {
            ReviewAction::AttributeLine { seg_slot, person_idx }
        }),
        2 => (0..3usize).prop_map(|speaker_slot| ReviewAction::DismissReview { speaker_slot }),
        2 => (0..3usize).prop_map(|speaker_slot| ReviewAction::RestoreReview { speaker_slot }),
        2 => (0..TITLES.len()).prop_map(|title_idx| ReviewAction::EditTitle { title_idx }),
        2 => (0..TAGS.len(), 0..TAGS.len()).prop_map(|(add_idx, remove_idx)| {
            ReviewAction::EditTags { add_idx, remove_idx }
        }),
        2 => any::<bool>().prop_map(|done| ReviewAction::ToggleAction { done }),
        1 => (0..3usize, 0..3usize).prop_map(|(a_idx, b_idx)| {
            ReviewAction::DismissDuplicate { a_idx, b_idx }
        }),
        3 => Just(ReviewAction::Undo),
        2 => Just(ReviewAction::Redo),
    ]
}

fn run_review_history_sequence(actions: &[ReviewAction]) -> std::result::Result<(), TestCaseError> {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut people = Vec::new();
    let meeting_id = ops::with_index(&lib, |tx, index| {
        for (i, name) in NAMES[..3].iter().enumerate() {
            let p = ops::add_person(
                tx,
                index,
                &NewPersonSpec {
                    name: (*name).to_owned(),
                    emails: vec![format!("user{i}@example.invalid")],
                    notes: String::new(),
                    ..NewPersonSpec::default()
                },
            )?;
            people.push(p.id);
        }
        let id = lib.new_meeting_id()?;
        let meeting = seed_meeting(id.clone(), &people, 12.0);
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)?;
        Ok(id)
    })
    .unwrap();

    struct HistoryEntry {
        edit: ReviewEdit,
        before: TrackedState,
        after: TrackedState,
    }

    let mut undo_stack: Vec<HistoryEntry> = Vec::new();
    let mut redo_stack: Vec<HistoryEntry> = Vec::new();
    let mut seq = 0usize;

    for action in actions {
        match action {
            ReviewAction::Undo => {
                if let Some(mut entry) = undo_stack.pop() {
                    entry.edit.replay(&lib, false).unwrap();
                    let now_state = capture_tracked(&lib, &meeting_id, &people);
                    prop_assert_eq!(
                        &now_state,
                        &entry.before,
                        "Undo must restore exact previous state"
                    );
                    redo_stack.push(entry);
                }
            }
            ReviewAction::Redo => {
                if let Some(mut entry) = redo_stack.pop() {
                    entry.edit.replay(&lib, true).unwrap();
                    let now_state = capture_tracked(&lib, &meeting_id, &people);
                    prop_assert_eq!(
                        &now_state,
                        &entry.after,
                        "Redo after Undo must be exact identity"
                    );
                    undo_stack.push(entry);
                }
            }
            other => {
                let before = capture_tracked(&lib, &meeting_id, &people);
                let result = ops::with_index(&lib, |tx, index| {
                    record_review_edit(tx, index, TEST_MODEL, |tx, index| {
                        let m = lib.load_meeting(&meeting_id)?;
                        match other {
                            ReviewAction::NameSpeaker {
                                speaker_slot,
                                person_idx,
                            } => {
                                let sid = m.speakers[*speaker_slot % m.speakers.len()].id;
                                let pid = &people[*person_idx % people.len()];
                                ops::name_speaker(
                                    tx,
                                    index,
                                    &meeting_id,
                                    sid,
                                    pid.as_str(),
                                    Vec::new(),
                                    TEST_MODEL,
                                )?;
                            }
                            ReviewAction::NameSpeakerNewPerson { speaker_slot } => {
                                seq += 1;
                                let sid = m.speakers[*speaker_slot % m.speakers.len()].id;
                                let fresh_name = format!("Guest Example {seq}");
                                ops::name_speaker(
                                    tx,
                                    index,
                                    &meeting_id,
                                    sid,
                                    &fresh_name,
                                    Vec::new(),
                                    TEST_MODEL,
                                )?;
                            }
                            ReviewAction::RejectSuggestion {
                                speaker_slot,
                                person_idx,
                            } => {
                                let sid = m.speakers[*speaker_slot % m.speakers.len()].id;
                                let pid = &people[*person_idx % people.len()];
                                ops::reject_suggestion(
                                    tx,
                                    index,
                                    &meeting_id,
                                    sid,
                                    Some(pid.as_str()),
                                    TEST_MODEL,
                                    None,
                                )?;
                            }
                            ReviewAction::GroupSpeakers {
                                kept_slot,
                                member_slot,
                            } => {
                                let kept = m.speakers[*kept_slot % m.speakers.len()].id;
                                let member = m.speakers[*member_slot % m.speakers.len()].id;
                                if kept != member {
                                    let fence = SpeakerFence::of(&m);
                                    group_speakers(
                                        tx,
                                        index,
                                        &meeting_id,
                                        kept,
                                        &[member],
                                        GroupOrigin::User,
                                        &fence,
                                        TEST_MODEL,
                                        None,
                                    )?;
                                }
                            }
                            ReviewAction::UngroupFirst => {
                                if let Some(group) = m.speaker_groups.first() {
                                    let fence = SpeakerFence::of(&m);
                                    let gid = group.id.clone();
                                    ungroup_speakers(tx, index, &meeting_id, &gid, &fence)?;
                                }
                            }
                            ReviewAction::MarkNotSame { a_slot, b_slot } => {
                                let a = m.speakers[*a_slot % m.speakers.len()].id;
                                let b = m.speakers[*b_slot % m.speakers.len()].id;
                                if a != b {
                                    let fence = SpeakerFence::of(&m);
                                    mark_not_same(tx, index, &meeting_id, a, b, &fence)?;
                                }
                            }
                            ReviewAction::AttributeLine {
                                seg_slot,
                                person_idx,
                            } => {
                                let seg = &m.segments[*seg_slot % m.segments.len()];
                                let fp = segment_fingerprint(seg);
                                let pref = person_idx.map(|i| people[i % people.len()].as_str());
                                set_utterance_people(
                                    tx,
                                    index,
                                    &meeting_id,
                                    &[fp],
                                    pref,
                                    TEST_MODEL,
                                )?;
                            }
                            ReviewAction::DismissReview { speaker_slot } => {
                                let sid = m.speakers[*speaker_slot % m.speakers.len()].id;
                                let fence = SpeakerFence::of(&m);
                                dismiss_review(tx, index, &meeting_id, sid, &fence)?;
                            }
                            ReviewAction::RestoreReview { speaker_slot } => {
                                let sid = m.speakers[*speaker_slot % m.speakers.len()].id;
                                let fence = SpeakerFence::of(&m);
                                restore_review(tx, index, &meeting_id, sid, &fence)?;
                            }
                            ReviewAction::EditTitle { title_idx } => {
                                seq += 1;
                                let title = format!("{} #{seq}", TITLES[*title_idx]);
                                ops::set_title(tx, index, &meeting_id, &title)?;
                            }
                            ReviewAction::EditTags {
                                add_idx,
                                remove_idx,
                            } => {
                                ops::tag(
                                    tx,
                                    index,
                                    &meeting_id,
                                    &[TAGS[*add_idx].to_owned()],
                                    &[TAGS[*remove_idx].to_owned()],
                                )?;
                            }
                            ReviewAction::ToggleAction { done } => {
                                let status = if *done {
                                    ActionStatus::Done
                                } else {
                                    ActionStatus::Open
                                };
                                ops::set_action_status(tx, index, &meeting_id, "act-1", status)?;
                            }
                            ReviewAction::DismissDuplicate { a_idx, b_idx } => {
                                let a = people[*a_idx % people.len()].clone();
                                let b = people[*b_idx % people.len()].clone();
                                if a != b {
                                    dismiss_person_duplicate(tx, &PersonPair::new(a, b))?;
                                }
                            }
                            ReviewAction::Undo | ReviewAction::Redo => unreachable!(),
                        }
                        Ok(())
                    })
                });
                if let Ok(((), Some(edit))) = result {
                    let after = capture_tracked(&lib, &meeting_id, &people);
                    undo_stack.push(HistoryEntry {
                        edit,
                        before,
                        after,
                    });
                    redo_stack.clear();
                }
            }
        }
    }

    // Full unwind + full replay: Undo all remaining edits to verify exact restoration,
    // then Redo all of them to verify Undo + Redo is exact identity.
    let final_state = capture_tracked(&lib, &meeting_id, &people);
    let mut unwound = Vec::new();
    while let Some(mut entry) = undo_stack.pop() {
        entry.edit.replay(&lib, false).unwrap();
        let current = capture_tracked(&lib, &meeting_id, &people);
        prop_assert_eq!(
            &current,
            &entry.before,
            "full unwind Undo must match pre-action snapshot"
        );
        unwound.push(entry);
    }
    while let Some(mut entry) = unwound.pop() {
        entry.edit.replay(&lib, true).unwrap();
        let current = capture_tracked(&lib, &meeting_id, &people);
        prop_assert_eq!(
            &current,
            &entry.after,
            "full replay Redo must match post-action snapshot"
        );
    }
    let replayed_final = capture_tracked(&lib, &meeting_id, &people);
    prop_assert_eq!(
        replayed_final,
        final_state,
        "full undo+redo must be identity"
    );
    Ok(())
}

#[derive(Clone, Debug)]
enum PersonFieldEdit {
    Name(usize),
    Aliases(Vec<usize>),
    Emails(Vec<usize>),
    Notes(usize),
}

fn person_field_edit_strategy() -> impl Strategy<Value = PersonFieldEdit> {
    prop_oneof![
        (0..NAMES.len()).prop_map(PersonFieldEdit::Name),
        prop::collection::vec(0..4usize, 0..3).prop_map(PersonFieldEdit::Aliases),
        prop::collection::vec(0..4usize, 0..3).prop_map(PersonFieldEdit::Emails),
        (0..4usize).prop_map(PersonFieldEdit::Notes),
    ]
}

fn apply_person_field_edit(spec: &mut PersonEditSpec, edit: &PersonFieldEdit, step: usize) {
    let aliases_pool = ["A. Ex", "B. Ex", "C. Ex", "D. Ex"];
    let notes_pool = [
        "",
        "First synthetic note.",
        "Updated note line.",
        "Brief note.",
    ];
    match edit {
        PersonFieldEdit::Name(i) => {
            spec.name = Some(format!("{} {step}", NAMES[*i]));
        }
        PersonFieldEdit::Aliases(idxs) => {
            spec.aliases = Some(idxs.iter().map(|&i| aliases_pool[i].to_owned()).collect());
        }
        PersonFieldEdit::Emails(idxs) => {
            let mut emails = Vec::new();
            for &i in idxs {
                emails.push(format!("p{i}_{step}@example.invalid"));
            }
            spec.emails = Some(emails);
        }
        PersonFieldEdit::Notes(i) => {
            spec.notes = Some(notes_pool[*i].to_owned());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(proptest::test_runner::FileFailurePersistence::Direct(
            concat!(env!("CARGO_MANIFEST_DIR"), "/proptest-regressions/prop_undo_history.txt"),
        ))),
        ..prop_config(192)
    })]

    #[test]
    fn prop_review_edit_undo_redo_state_machine(
        actions in prop::collection::vec(review_action_strategy(), 1..=4)
    ) {
        run_review_history_sequence(&actions)?;
    }
}

proptest! {
    #![proptest_config(prop_config(192))]

    #[test]
    fn prop_person_edit_undo_survives_restart(
        edits in prop::collection::vec(person_field_edit_strategy(), 1..=3)
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let person_id = {
            let lib = Library::open(tmp.path()).unwrap();
            ops::with_index(&lib, |tx, index| {
                ops::add_person(
                    tx,
                    index,
                    &NewPersonSpec {
                        name: "Seed Example".into(),
                        emails: vec!["seed@example.invalid".into()],
                        notes: "Seed notes".into(),
                        ..NewPersonSpec::default()
                    },
                )
            })
            .unwrap()
            .id
        };

        let mut history = Vec::new();
        for (step, field_edit) in edits.iter().enumerate() {
            // Simulate restart before each edit by reopening Library from disk.
            let lib = Library::open_existing(tmp.path()).unwrap();
            let before = ops::person_state(&lib, &person_id).unwrap();
            let mut spec = PersonEditSpec {
                expected: Some(before.revision.clone()),
                ..PersonEditSpec::default()
            };
            apply_person_field_edit(&mut spec, field_edit, step + 1);
            let outcome = ops::with_index(&lib, |tx, index| {
                ops::edit_person(tx, index, &person_id, &spec)
            })
            .unwrap();
            if outcome.changed {
                let undo_id = outcome.undo_id.expect("changed person edit must emit undo_id");
                history.push((undo_id, before));
            }
        }

        // Unwind every edit across fresh Library reopens (simulating restarts).
        for (undo_id, expected_before) in history.into_iter().rev() {
            let lib = Library::open_existing(tmp.path()).unwrap();
            ops::with_index(&lib, |tx, index| {
                undo_person_edit(tx, index, &person_id, &undo_id)
            })
            .unwrap();
            let restored = ops::person_state(&lib, &person_id).unwrap();
            prop_assert_eq!(&restored.person.name, &expected_before.person.name);
            prop_assert_eq!(&restored.person.aliases, &expected_before.person.aliases);
            prop_assert_eq!(&restored.person.emails, &expected_before.person.emails);
            prop_assert_eq!(&restored.notes, &expected_before.notes);

            // Reusing a consumed undo_id must fail cleanly without changing person.md.
            let err = ops::with_index(&lib, |tx, index| {
                undo_person_edit(tx, index, &person_id, &undo_id)
            })
            .unwrap_err();
            prop_assert_eq!(err.code(), "undo_unavailable");
            prop_assert_eq!(ops::person_state(&lib, &person_id).unwrap(), restored);
        }
    }
}

#[test]
fn prop_review_edit_preserves_independent_edits_and_refuses_conflicts() {
    for first_person in 0..3 {
        for conflict_person in 0..3 {
            for other_title in TITLES {
                let tmp = tempfile::tempdir().unwrap();
                let lib = Library::open(tmp.path()).unwrap();
                let mut people = Vec::new();
                let meeting_id = ops::with_index(&lib, |tx, index| {
                    for (i, name) in NAMES[..3].iter().enumerate() {
                        let p = ops::add_person(
                            tx,
                            index,
                            &NewPersonSpec {
                                name: (*name).to_owned(),
                                emails: vec![format!("ind{i}@example.invalid")],
                                notes: String::new(),
                                ..NewPersonSpec::default()
                            },
                        )?;
                        people.push(p.id);
                    }
                    let id = lib.new_meeting_id()?;
                    let meeting = seed_meeting(id.clone(), &people, 12.0);
                    tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)?;
                    index.upsert_meeting(tx, &meeting)?;
                    Ok(id)
                })
                .unwrap();

                let s1 = SpeakerId::new(1).unwrap();
                let before_s1 = lib
                    .load_meeting(&meeting_id)
                    .unwrap()
                    .speaker(s1)
                    .unwrap()
                    .clone();
                let ((), edit) = ops::with_index(&lib, |tx, index| {
                    record_review_edit(tx, index, TEST_MODEL, |tx, index| {
                        ops::name_speaker(
                            tx,
                            index,
                            &meeting_id,
                            s1,
                            people[first_person].as_str(),
                            Vec::new(),
                            TEST_MODEL,
                        )
                        .map(|_| ())
                    })
                })
                .unwrap();
                let mut edit = edit.expect("naming speaker produces ReviewEdit");

                // Independent edit: rename meeting title.
                let expected_title = format!("{other_title} Independent");
                ops::with_index(&lib, |tx, index| {
                    ops::set_title(tx, index, &meeting_id, &expected_title).map(|_| ())
                })
                .unwrap();

                // Undo speaker 1 naming: must succeed AND keep the independent title edit.
                edit.replay(&lib, false).unwrap();
                let after_undo = lib.load_meeting(&meeting_id).unwrap();
                assert_eq!(after_undo.title.as_deref(), Some(expected_title.as_str()));
                assert_eq!(
                    speaker_without_sticky_override(after_undo.speaker(s1).unwrap().clone()),
                    speaker_without_sticky_override(before_s1)
                );
                assert!(after_undo.speaker(s1).unwrap().live_speaker_override);

                // Redo speaker 1 naming, then apply a conflicting edit on speaker 1.
                edit.replay(&lib, true).unwrap();
                if conflict_person != first_person {
                    ops::with_index(&lib, |tx, index| {
                        ops::name_speaker(
                            tx,
                            index,
                            &meeting_id,
                            s1,
                            people[conflict_person].as_str(),
                            Vec::new(),
                            TEST_MODEL,
                        )
                        .map(|_| ())
                    })
                    .unwrap();
                    let before_conflict_undo = lib.load_meeting(&meeting_id).unwrap();
                    let err = edit.replay(&lib, false).unwrap_err();
                    assert_eq!(err.code(), "identity_edit_changed");
                    let after_conflict_undo = lib.load_meeting(&meeting_id).unwrap();
                    assert_eq!(
                        after_conflict_undo.speaker(s1),
                        before_conflict_undo.speaker(s1)
                    );
                }
            }
        }
    }
}

#[test]
fn prop_short_review_bulk_dismiss_undo_and_redo_are_exact() {
    for (meeting_count, min_speech_s) in [(1usize, 4.0f64), (2, 4.0), (1, 8.0), (2, 8.0)] {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut config = Config::default();
        config.set_review_min_speech_s(min_speech_s).unwrap();

        let mut meeting_ids = Vec::new();
        ops::with_index(&lib, |tx, index| {
            for idx in 0..meeting_count {
                let id = lib.new_meeting_id()?;
                // Short talk time (1.5s < min_speech_s) so every speaker is a short voice.
                let mut m = seed_meeting(id.clone(), &[], 1.5);
                m.started_at = base_time() + TimeDelta::minutes((idx as i64) * 30);
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                index.upsert_meeting(tx, &m)?;
                meeting_ids.push(id);
            }
            Ok(())
        })
        .unwrap();

        let before: Vec<Meeting> = meeting_ids
            .iter()
            .map(|id| lib.load_meeting(id).unwrap())
            .collect();
        let preview = preview_short_reviews(&lib, &config).unwrap();
        assert!(!preview.targets.is_empty());

        let (outcome, mut undo) = lib
            .write(|tx| dismiss_short_reviews(tx, &config, &preview))
            .unwrap();
        assert_eq!(outcome.changed.len(), preview.targets.len());
        let after_dismiss: Vec<Meeting> = meeting_ids
            .iter()
            .map(|id| lib.load_meeting(id).unwrap())
            .collect();

        // Undo restores exact dismissed state (all None).
        let (undo_out, mut redo) = undo.replay(&lib, &config, false).unwrap();
        assert_eq!(undo_out.changed.len(), preview.targets.len());
        for (id, orig) in meeting_ids.iter().zip(&before) {
            let cur = lib.load_meeting(id).unwrap();
            assert_eq!(&cur.speakers, &orig.speakers);
        }

        // Redo re-dismisses every speaker again.
        let (redo_out, _undo2) = redo.replay(&lib, &config, true).unwrap();
        assert_eq!(redo_out.changed.len(), preview.targets.len());
        for (id, dismissed_m) in meeting_ids.iter().zip(&after_dismiss) {
            let cur = lib.load_meeting(id).unwrap();
            for (s_cur, s_dis) in cur.speakers.iter().zip(&dismissed_m.speakers) {
                assert_eq!(
                    s_cur.review_dismissed_at.is_some(),
                    s_dis.review_dismissed_at.is_some()
                );
            }
        }
    }
}
