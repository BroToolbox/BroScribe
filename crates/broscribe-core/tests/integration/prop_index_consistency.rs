//! Property-based state-machine tests for search index consistency (design §7.1).
//!
//! Invariant: after any sequence of creating, editing, renaming, tagging,
//! speaker-naming, line-attributing, grouping, deleting meetings, editing people,
//! simulating crashes between file writes and index updates, and repairing or
//! rebuilding the index, every observable index query equals what a fresh
//! `Index::rebuild` from the library files on disk produces.

use std::collections::BTreeMap;

use broscribe_core::{
    Library, MeetingId, PersonId, SpeakerId,
    index::{
        ActionItem, ActionQuery, DecisionItem, DecisionQuery, Index, MeetingHit,
        PersonMeetingCandidate, PersonSummary, ReviewItem, SearchHit, SearchQuery,
    },
    ops::{self, NewPersonSpec, PersonEditSpec, SpeakerFence},
    schema::{
        Action, ActionStatus, Assignment, Decision, Enrichment, GroupOrigin, Meeting,
        ProcessingStatus, Segment, Source, Speaker, StatusSource,
    },
};
use chrono::{DateTime, FixedOffset, TimeDelta};
use proptest::prelude::*;

const TEST_MODEL: &str = "nemo-titanet-large";

const TITLES: &[&str] = &[
    "Quarterly Planning",
    "Architecture Review",
    "Release Readiness",
    "Design Critique",
    "Sprint Retro",
    "Incident Postmortem",
];

const TAG_POOL: &[&str] = &["roadmap", "release", "design", "urgent", "weekly", "ops"];

const PERSON_NAMES: &[&str] = &[
    "Alex Example",
    "Blair Example",
    "Casey Example",
    "Devon Example",
    "Ellis Example",
    "Finley Example",
];

const ALIAS_POOL: &[&str] = &["A. Ex", "B. Ex", "C. Ex", "D. Ex"];

const WORDS: &[&str] = &[
    "aurora", "beacon", "cobalt", "delta", "ember", "fjord", "granite", "harbor",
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

#[derive(Clone, Debug)]
enum IndexAction {
    CreateMeeting {
        title_idx: Option<usize>,
        tags: Vec<usize>,
        word_a: usize,
        word_b: usize,
        with_enrichment: bool,
        speaker_count: u8,
    },
    RenameMeeting {
        meeting_idx: usize,
        title_idx: usize,
    },
    TagMeeting {
        meeting_idx: usize,
        add: Vec<usize>,
        remove: Vec<usize>,
    },
    CreatePerson {
        name_idx: usize,
        alias_idx: Option<usize>,
        with_email: bool,
    },
    RenamePerson {
        person_idx: usize,
        name_idx: usize,
    },
    NameSpeaker {
        meeting_idx: usize,
        speaker_slot: u8,
        person_idx: usize,
    },
    AttributeLine {
        meeting_idx: usize,
        seg_slot: u8,
        person_idx: Option<usize>,
    },
    GroupSpeakers {
        meeting_idx: usize,
    },
    UngroupSpeakers {
        meeting_idx: usize,
    },
    ToggleActionStatus {
        meeting_idx: usize,
        done: bool,
    },
    DeleteMeeting {
        meeting_idx: usize,
        skip_index_update: bool,
    },
    CrashBetweenFileAndIndex {
        meeting_idx: usize,
        title_idx: usize,
        tag_idx: usize,
    },
    RepairPending,
    RebuildIndex,
}

fn action_strategy() -> impl Strategy<Value = IndexAction> {
    prop_oneof![
        4 => (
            proptest::option::of(0..TITLES.len()),
            prop::collection::vec(0..TAG_POOL.len(), 0..3),
            0..WORDS.len(),
            0..WORDS.len(),
            any::<bool>(),
            1u8..=3,
        )
            .prop_map(|(title_idx, tags, word_a, word_b, with_enrichment, speaker_count)| {
                IndexAction::CreateMeeting {
                    title_idx,
                    tags,
                    word_a,
                    word_b,
                    with_enrichment,
                    speaker_count,
                }
            }),
        3 => (0..8usize, 0..TITLES.len()).prop_map(|(meeting_idx, title_idx)| {
            IndexAction::RenameMeeting {
                meeting_idx,
                title_idx,
            }
        }),
        3 => (
            0..8usize,
            prop::collection::vec(0..TAG_POOL.len(), 0..2),
            prop::collection::vec(0..TAG_POOL.len(), 0..2),
        )
            .prop_map(|(meeting_idx, add, remove)| IndexAction::TagMeeting {
                meeting_idx,
                add,
                remove,
            }),
        3 => (
            0..PERSON_NAMES.len(),
            proptest::option::of(0..ALIAS_POOL.len()),
            any::<bool>(),
        )
            .prop_map(|(name_idx, alias_idx, with_email)| IndexAction::CreatePerson {
                name_idx,
                alias_idx,
                with_email,
            }),
        2 => (0..6usize, 0..PERSON_NAMES.len()).prop_map(|(person_idx, name_idx)| {
            IndexAction::RenamePerson {
                person_idx,
                name_idx,
            }
        }),
        3 => (0..8usize, 0..3u8, 0..6usize).prop_map(|(meeting_idx, speaker_slot, person_idx)| {
            IndexAction::NameSpeaker {
                meeting_idx,
                speaker_slot,
                person_idx,
            }
        }),
        2 => (0..8usize, 0..3u8, proptest::option::of(0..6usize)).prop_map(
            |(meeting_idx, seg_slot, person_idx)| IndexAction::AttributeLine {
                meeting_idx,
                seg_slot,
                person_idx,
            }
        ),
        2 => (0..8usize).prop_map(|meeting_idx| IndexAction::GroupSpeakers { meeting_idx }),
        1 => (0..8usize).prop_map(|meeting_idx| IndexAction::UngroupSpeakers { meeting_idx }),
        2 => (0..8usize, any::<bool>()).prop_map(|(meeting_idx, done)| {
            IndexAction::ToggleActionStatus { meeting_idx, done }
        }),
        2 => (0..8usize, any::<bool>()).prop_map(|(meeting_idx, skip_index_update)| {
            IndexAction::DeleteMeeting {
                meeting_idx,
                skip_index_update,
            }
        }),
        2 => (0..8usize, 0..TITLES.len(), 0..TAG_POOL.len()).prop_map(
            |(meeting_idx, title_idx, tag_idx)| IndexAction::CrashBetweenFileAndIndex {
                meeting_idx,
                title_idx,
                tag_idx,
            }
        ),
        2 => Just(IndexAction::RepairPending),
        1 => Just(IndexAction::RebuildIndex),
    ]
}

fn base_time() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-11-10T09:00:00+00:00").unwrap()
}

fn make_speaker(num: u32, talk_s: f64) -> Speaker {
    Speaker {
        id: SpeakerId::new(num).unwrap(),
        track: "system".into(),
        talk_s,
        clean_speech: Vec::new(),
        centroid: None,
        person_id: None,
        assignment: Assignment::None,
        auto_source: None,
        score: None,
        suggestion: None,
        live_suggestion_lines: None,
        live_promotion: None,
        live_speaker_override: false,
        identity_conflict: None,
        rejected_person_ids: Vec::new(),
        review_dismissed_at: None,
    }
}

fn build_meeting(
    id: MeetingId,
    seq: i64,
    title: Option<String>,
    tags: Vec<String>,
    words: (&str, &str),
    with_enrichment: bool,
    speaker_count: u8,
) -> Meeting {
    let (word_a, word_b) = words;
    let started_at = base_time() + TimeDelta::minutes(seq * 15);
    let mut meeting = Meeting::new(id, Source::Import, started_at);
    meeting.title = title;
    meeting.duration_s = 60.0;
    meeting.processing.status = ProcessingStatus::Done;
    for t in tags {
        meeting.add_tag(&t);
    }
    let count = u32::from(speaker_count.clamp(1, 3));
    for i in 1..=count {
        meeting.speakers.push(make_speaker(i, 12.0));
        let start = f64::from((i - 1) * 15);
        let end = start + 12.0;
        let text = if i % 2 == 1 {
            format!("Discussing {word_a} milestones and {word_b} timeline.")
        } else {
            format!("Confirmed {word_b} ownership with {word_a} followups.")
        };
        meeting.segments.push(Segment {
            original_text: None,
            id: i,
            track: "system".into(),
            speaker: Some(SpeakerId::new(i).unwrap()),
            start,
            end,
            text,
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });
    }
    if with_enrichment {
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
            summary: format!("Summary covering {word_a} and {word_b}."),
            topics: vec![word_a.to_owned()],
            keywords: vec![word_b.to_owned()],
            tags: vec!["auto-summary".into()],
            decisions: vec![Decision {
                id: "dec-1".into(),
                text: format!("Adopt {word_a} plan"),
                at_s: 5.0,
                by_speaker: Some(SpeakerId::new(1).unwrap()),
                by_name: None,
            }],
            actions: vec![Action {
                id: "act-1".into(),
                text: format!("Deliver {word_b} checklist"),
                owner_speaker: Some(SpeakerId::new(1).unwrap()),
                owner_name: None,
                original_owner: None,
                due_user_set: false,
                due: None,
                at_s: 8.0,
                status: ActionStatus::Open,
                status_source: StatusSource::default(),
                status_updated_at: None,
                stale: false,
            }],
            instructions: None,
            template_id: None,
            template_name: None,
        });
    }
    meeting
}

#[derive(Debug, PartialEq)]
struct IndexProjection {
    meeting_ids: Vec<MeetingId>,
    meetings: Vec<MeetingHit>,
    tags: Vec<(String, u32)>,
    people: Vec<PersonSummary>,
    person_meetings: BTreeMap<PersonId, Vec<PersonMeetingCandidate>>,
    review: Vec<ReviewItem>,
    actions: Vec<ActionItem>,
    decisions: Vec<DecisionItem>,
    word_searches: BTreeMap<&'static str, Vec<SearchHit>>,
}

fn snapshot_index(lib: &Library) -> IndexProjection {
    let index = Index::open_readonly(lib.root()).expect("index readable");
    let meeting_ids = index.meeting_ids().expect("meeting_ids");
    let meetings = index
        .search_meetings(&SearchQuery::default())
        .expect("search_meetings");
    let tags = index.meeting_tags().expect("meeting_tags");
    let people = index.list_people().expect("list_people");
    let mut person_meetings = BTreeMap::new();
    for p in &people {
        person_meetings.insert(
            p.id.clone(),
            index
                .person_meeting_candidates(&p.id)
                .expect("person_meeting_candidates"),
        );
    }
    let review = index.review_queue(None).expect("review_queue");
    let actions = index
        .list_actions(&ActionQuery::default())
        .expect("list_actions");
    let decisions = index
        .list_decisions(&DecisionQuery::default())
        .expect("list_decisions");
    let mut word_searches = BTreeMap::new();
    for &word in WORDS {
        let mut hits = index
            .search(&SearchQuery {
                text: Some(word.to_owned()),
                ..SearchQuery::default()
            })
            .expect("search");
        // Strip bm25 score variance if any; compare deterministic fields.
        for hit in &mut hits {
            hit.score = None;
        }
        hits.sort_by(|a, b| {
            a.meeting_id
                .cmp(&b.meeting_id)
                .then_with(|| a.segment_id.cmp(&b.segment_id))
        });
        word_searches.insert(word, hits);
    }
    IndexProjection {
        meeting_ids,
        meetings,
        tags,
        people,
        person_meetings,
        review,
        actions,
        decisions,
        word_searches,
    }
}

fn run_index_sequence(actions: &[IndexAction]) -> std::result::Result<(), TestCaseError> {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut meetings: Vec<MeetingId> = Vec::new();
    let mut people: Vec<PersonId> = Vec::new();
    let mut seq: i64 = 0;
    let mut email_seq: usize = 0;
    let mut dirty_out_of_band = false;

    let mut pending_batch: Vec<&IndexAction> = Vec::new();
    let flush_batch = |batch: &mut Vec<&IndexAction>,
                       meetings: &mut Vec<MeetingId>,
                       people: &mut Vec<PersonId>,
                       seq: &mut i64,
                       email_seq: &mut usize| {
        if batch.is_empty() {
            return;
        }
        ops::with_index(&lib, |tx, index| {
            for action in batch.drain(..) {
                match action {
                    IndexAction::CreateMeeting {
                        title_idx,
                        tags,
                        word_a,
                        word_b,
                        with_enrichment,
                        speaker_count,
                    } => {
                        *seq += 1;
                        let id = lib.new_meeting_id()?;
                        let title = title_idx.map(|i| format!("{} #{}", TITLES[i], *seq));
                        let tag_list = tags.iter().map(|&i| TAG_POOL[i].to_owned()).collect();
                        let meeting = build_meeting(
                            id.clone(),
                            *seq,
                            title,
                            tag_list,
                            (WORDS[*word_a], WORDS[*word_b]),
                            *with_enrichment,
                            *speaker_count,
                        );
                        tx.create_meeting_dir(&meeting)?;
                        tx.save_meeting(&meeting)?;
                        index.upsert_meeting(tx, &meeting)?;
                        meetings.push(id);
                    }
                    IndexAction::RenameMeeting {
                        meeting_idx,
                        title_idx,
                    } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let id = &meetings[*meeting_idx % meetings.len()];
                        *seq += 1;
                        let new_title = format!("{} Renamed {}", TITLES[*title_idx], *seq);
                        ops::set_title(tx, index, id, &new_title)?;
                    }
                    IndexAction::TagMeeting {
                        meeting_idx,
                        add,
                        remove,
                    } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let id = &meetings[*meeting_idx % meetings.len()];
                        let add_tags: Vec<String> =
                            add.iter().map(|&i| TAG_POOL[i].to_owned()).collect();
                        let rem_tags: Vec<String> =
                            remove.iter().map(|&i| TAG_POOL[i].to_owned()).collect();
                        ops::tag(tx, index, id, &add_tags, &rem_tags)?;
                    }
                    IndexAction::CreatePerson {
                        name_idx,
                        alias_idx,
                        with_email,
                    } => {
                        if people.len() >= 6 {
                            continue;
                        }
                        *email_seq += 1;
                        let spec = NewPersonSpec {
                            name: format!("{} {}", PERSON_NAMES[*name_idx], *email_seq),
                            emails: if *with_email {
                                vec![format!("person{}@example.invalid", *email_seq)]
                            } else {
                                Vec::new()
                            },
                            notes: String::new(),
                            ..NewPersonSpec::default()
                        };
                        let person = ops::add_person(tx, index, &spec)?;
                        if let Some(a_idx) = alias_idx {
                            let alias = format!("{} {}", ALIAS_POOL[*a_idx], *email_seq);
                            let edit = PersonEditSpec {
                                add_aliases: vec![alias],
                                ..PersonEditSpec::default()
                            };
                            ops::edit_person(tx, index, &person.id, &edit)?;
                        }
                        people.push(person.id);
                    }
                    IndexAction::RenamePerson {
                        person_idx,
                        name_idx,
                    } => {
                        if people.is_empty() {
                            continue;
                        }
                        let pid = &people[*person_idx % people.len()];
                        *seq += 1;
                        let edit = PersonEditSpec {
                            name: Some(format!("{} v{}", PERSON_NAMES[*name_idx], *seq)),
                            ..PersonEditSpec::default()
                        };
                        ops::edit_person(tx, index, pid, &edit)?;
                    }
                    IndexAction::NameSpeaker {
                        meeting_idx,
                        speaker_slot,
                        person_idx,
                    } => {
                        if meetings.is_empty() || people.is_empty() {
                            continue;
                        }
                        let mid = &meetings[*meeting_idx % meetings.len()];
                        let pid = &people[*person_idx % people.len()];
                        let m = lib.load_meeting(mid)?;
                        if m.speakers.is_empty() {
                            continue;
                        }
                        let sid = m.speakers[usize::from(*speaker_slot) % m.speakers.len()].id;
                        let _ = ops::name_speaker(
                            tx,
                            index,
                            mid,
                            sid,
                            pid.as_str(),
                            Vec::new(),
                            TEST_MODEL,
                        );
                    }
                    IndexAction::AttributeLine {
                        meeting_idx,
                        seg_slot,
                        person_idx,
                    } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let mid = &meetings[*meeting_idx % meetings.len()];
                        let m = lib.load_meeting(mid)?;
                        if m.segments.is_empty() {
                            continue;
                        }
                        let seg = &m.segments[usize::from(*seg_slot) % m.segments.len()];
                        let fp = ops::segment_fingerprint(seg);
                        let pref = person_idx
                            .filter(|_| !people.is_empty())
                            .map(|idx| people[idx % people.len()].as_str());
                        let _ = ops::set_utterance_people(tx, index, mid, &[fp], pref, TEST_MODEL);
                    }
                    IndexAction::GroupSpeakers { meeting_idx } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let mid = &meetings[*meeting_idx % meetings.len()];
                        let m = lib.load_meeting(mid)?;
                        if m.speakers.len() < 2 {
                            continue;
                        }
                        let fence = SpeakerFence::of(&m);
                        let kept = m.speakers[0].id;
                        let member = m.speakers[1].id;
                        let _ = ops::group_speakers(
                            tx,
                            index,
                            mid,
                            kept,
                            &[member],
                            GroupOrigin::User,
                            &fence,
                            TEST_MODEL,
                            None,
                        );
                    }
                    IndexAction::UngroupSpeakers { meeting_idx } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let mid = &meetings[*meeting_idx % meetings.len()];
                        let m = lib.load_meeting(mid)?;
                        let Some(group) = m.speaker_groups.first() else {
                            continue;
                        };
                        let fence = SpeakerFence::of(&m);
                        let gid = group.id.clone();
                        let _ = ops::ungroup_speakers(tx, index, mid, &gid, &fence);
                    }
                    IndexAction::ToggleActionStatus { meeting_idx, done } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let mid = &meetings[*meeting_idx % meetings.len()];
                        let m = lib.load_meeting(mid)?;
                        if m.enrichment.is_none() {
                            continue;
                        }
                        let status = if *done {
                            ActionStatus::Done
                        } else {
                            ActionStatus::Open
                        };
                        let _ = ops::set_action_status(tx, index, mid, "act-1", status);
                    }
                    IndexAction::DeleteMeeting {
                        meeting_idx,
                        skip_index_update: false,
                    } => {
                        if meetings.is_empty() {
                            continue;
                        }
                        let idx = *meeting_idx % meetings.len();
                        let id = meetings.remove(idx);
                        let dir = lib.meeting_dir(&id)?;
                        std::fs::remove_dir_all(&dir).unwrap();
                        index.remove_meeting(tx, &id)?;
                    }
                    _ => unreachable!("barrier action flushed before execution"),
                }
            }
            Ok(())
        })
        .unwrap();
    };

    for action in actions {
        match action {
            IndexAction::DeleteMeeting {
                meeting_idx,
                skip_index_update: true,
            } => {
                flush_batch(
                    &mut pending_batch,
                    &mut meetings,
                    &mut people,
                    &mut seq,
                    &mut email_seq,
                );
                if meetings.is_empty() {
                    continue;
                }
                let idx = *meeting_idx % meetings.len();
                let id = meetings.remove(idx);
                let dir = lib.meeting_dir(&id).unwrap();
                std::fs::remove_dir_all(&dir).unwrap();
                dirty_out_of_band = true;
            }
            IndexAction::CrashBetweenFileAndIndex {
                meeting_idx,
                title_idx,
                tag_idx,
            } => {
                flush_batch(
                    &mut pending_batch,
                    &mut meetings,
                    &mut people,
                    &mut seq,
                    &mut email_seq,
                );
                if meetings.is_empty() {
                    continue;
                }
                let id = &meetings[*meeting_idx % meetings.len()];
                seq += 1;
                lib.write(|tx| {
                    let mut m = tx.load_meeting(id)?;
                    m.set_user_title(Some(format!("{} CrashEdit {seq}", TITLES[*title_idx])));
                    m.add_tag(TAG_POOL[*tag_idx]);
                    tx.save_meeting(&m)
                })
                .unwrap();
                let health = Index::health_for(&lib).unwrap();
                prop_assert!(
                    !health.is_current(),
                    "index must report pending repair after file write without index update"
                );
            }
            IndexAction::RepairPending => {
                flush_batch(
                    &mut pending_batch,
                    &mut meetings,
                    &mut people,
                    &mut seq,
                    &mut email_seq,
                );
                lib.write(|tx| Index::repair_pending(tx).map(|_| ()))
                    .unwrap();
            }
            IndexAction::RebuildIndex => {
                flush_batch(
                    &mut pending_batch,
                    &mut meetings,
                    &mut people,
                    &mut seq,
                    &mut email_seq,
                );
                lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
                dirty_out_of_band = false;
            }
            other => pending_batch.push(other),
        }
    }
    flush_batch(
        &mut pending_batch,
        &mut meetings,
        &mut people,
        &mut seq,
        &mut email_seq,
    );

    // The indexed overview holds the voices and conflicts of the detailed
    // queue, also while a file is newer than its rows.
    if !dirty_out_of_band {
        let config = broscribe_core::config::Config::default();
        let overview = ops::review_overview(&lib, &config).unwrap();
        let detailed = ops::review_work(&lib, &config).unwrap();
        prop_assert_eq!(overview.decision_count(), detailed.decision_count());
        let waiting = |work: ops::ReviewWork| -> Vec<_> {
            let entries = work.queue.entries.into_iter();
            entries
                .filter(|entry| entry.is_actionable())
                .map(|entry| (entry.item, entry.identity_conflict))
                .collect()
        };
        prop_assert_eq!(waiting(overview), waiting(detailed));
    }

    // Bring index up to date via repair_pending (or full rebuild if an out-of-band delete
    // removed a folder without touching pending.json).
    if dirty_out_of_band {
        lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
    } else if !Index::health_for(&lib).unwrap().is_current() {
        lib.write(|tx| Index::repair_pending(tx).map(|_| ()))
            .unwrap();
    }

    let health = Index::health_for(&lib).unwrap();
    prop_assert!(
        health.is_current(),
        "index must be current after repair/rebuild, got: {health:?}"
    );

    if meetings.is_empty() && people.is_empty() {
        // An empty library may legitimately have NotNeeded (no DB) or Ready (empty DB).
        if Index::path(lib.root()).is_file() {
            let live = snapshot_index(&lib);
            std::fs::remove_dir_all(lib.root().join(broscribe_core::paths::INDEX_DIR)).unwrap();
            lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
            let rebuilt = snapshot_index(&lib);
            prop_assert_eq!(live, rebuilt);
        }
        return Ok(());
    }

    // Snapshot every observable index query, then wipe `.index/` completely and
    // rebuild from files on disk: both snapshots must match identically.
    let live = snapshot_index(&lib);
    let index_dir = lib.root().join(broscribe_core::paths::INDEX_DIR);
    if index_dir.exists() {
        std::fs::remove_dir_all(&index_dir).unwrap();
    }
    lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
    let rebuilt_health = Index::health_for(&lib).unwrap();
    prop_assert!(rebuilt_health.is_current());
    let rebuilt = snapshot_index(&lib);

    prop_assert_eq!(
        live.meeting_ids,
        rebuilt.meeting_ids,
        "meeting_ids mismatch"
    );
    prop_assert_eq!(live.meetings, rebuilt.meetings, "search_meetings mismatch");
    prop_assert_eq!(live.tags, rebuilt.tags, "meeting_tags mismatch");
    prop_assert_eq!(live.people, rebuilt.people, "list_people mismatch");
    prop_assert_eq!(
        live.person_meetings,
        rebuilt.person_meetings,
        "person_meeting_candidates mismatch"
    );
    prop_assert_eq!(live.review, rebuilt.review, "review_queue mismatch");
    prop_assert_eq!(live.actions, rebuilt.actions, "list_actions mismatch");
    prop_assert_eq!(live.decisions, rebuilt.decisions, "list_decisions mismatch");
    prop_assert_eq!(
        live.word_searches,
        rebuilt.word_searches,
        "keyword search mismatch"
    );
    Ok(())
}

proptest! {
    #![proptest_config(prop_config(192))]

    #[test]
    fn prop_search_index_matches_fresh_rebuild(
        actions in prop::collection::vec(action_strategy(), 1..=6)
    ) {
        run_index_sequence(&actions)?;
    }
}
