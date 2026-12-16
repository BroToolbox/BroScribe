//! Property-based state-machine tests for People and Voices (design §7.1).
//!
//! Invariants:
//! - Sequences of rename / add-enrollment / merge / undo-merge / redo-merge
//!   never lose or duplicate standalone enrollment samples (both in
//!   `voiceprints.json` and on disk in `people/<id>/enrollment/<sha256>.wav`).
//! - Merge followed by Undo restores both people (profiles, voiceprints,
//!   enrollment WAVs, and removal of the merge redirect).
//! - Unlisted files in `source/enrollment/` are left in place on merge and
//!   reported in `outcome.left_in_place`.
//! - A `is_self` profile can never be merged away as `source`.
//! - A person's avatar hue (1..=7) never changes across renames or merges.
//! - `resolve_merged_person` follows multi-hop merge redirect chains to the
//!   live surviving person.

use std::collections::{BTreeMap, BTreeSet};

use broscribe_core::{
    Library, PersonId, SpeakerId,
    ops::{
        self, MergePeople, NewPersonSpec, PersonEditSpec, PersonPair, ReviewEdit, merge_people,
        preview_person_merge, record_review_edit, resolve_merged_person,
    },
    schema::{
        Assignment, Meeting, Person, ProcessingStatus, Segment, Source, Speaker, Strength,
        Voiceprint, VoiceprintKind, VoiceprintOrigin, VoiceprintSource, Voiceprints, encode_vector,
        now, sha256_hex,
    },
};
use chrono::DateTime;
use proptest::prelude::*;

const TEST_MODEL: &str = "nemo-titanet-large";

const NAMES: &[&str] = &[
    "Alex Example",
    "Blair Example",
    "Casey Example",
    "Devon Example",
    "Ellis Example",
    "Finley Example",
];

fn prop_config(default_cases: u32, long_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                .ok()
                .is_some_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { default_cases }
        });
    ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    }
}

fn synthetic_wav_bytes(tag: &str) -> Vec<u8> {
    // Small valid-looking synthetic payload; verified_enrollment_files hashes full bytes.
    format!("RIFF-SYNTHETIC-ENROLLMENT-{tag}").into_bytes()
}

fn add_enrollment_sample(
    lib: &Library,
    person_id: &PersonId,
    tag: &str,
    axis: usize,
) -> (String, Vec<u8>) {
    let bytes = synthetic_wav_bytes(tag);
    let digest = sha256_hex(&bytes);
    let enroll_dir = lib.person_dir(person_id).join("enrollment");
    std::fs::create_dir_all(&enroll_dir).unwrap();
    std::fs::write(enroll_dir.join(format!("{digest}.wav")), &bytes).unwrap();

    let mut vec = vec![0.0_f32; 8];
    vec[axis % 8] = 1.0;
    let source = VoiceprintSource {
        kind: VoiceprintKind::Enrollment,
        meeting_id: None,
        sha256: Some(digest.clone()),
        start: 0.0,
        end: 10.0,
        ranges: vec![[0.0, 10.0]],
        speaker_id: None,
        speaker_track: None,
        speaker_namespace: String::new(),
        line: None,
    };
    let origin = VoiceprintOrigin::of_source(&source).unwrap();
    let vp = Voiceprint {
        id: source.id_for(person_id, TEST_MODEL, origin),
        model: TEST_MODEL.to_owned(),
        dim: 8,
        vector_b64: encode_vector(&vec),
        source,
        device: None,
        strength: Strength::Confirmed,
        created_at: now(),
    };
    lib.write(|tx| {
        let mut prints = lib.load_voiceprints(person_id)?;
        prints.embeddings.push(vp);
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    (digest, bytes)
}

#[derive(Clone, Debug, PartialEq)]
struct PersonSnapshot {
    person: Person,
    notes: String,
    prints: Voiceprints,
    enrollment_files: BTreeMap<String, Vec<u8>>,
}

fn snapshot_person(lib: &Library, id: &PersonId) -> PersonSnapshot {
    let (mut person, notes) = lib.load_person_with_notes(id).unwrap();
    person.hue = Some(person.hue());
    let mut prints = lib.load_voiceprints(id).unwrap();
    // `Voiceprints::embeddings` is a set keyed by `id`; Undo restores entries
    // in `BTreeMap` ID order, so canonicalize by `id` when comparing snapshots.
    prints.embeddings.sort_by(|a, b| a.id.cmp(&b.id));
    let mut enrollment_files = BTreeMap::new();
    let dir = lib.person_dir(id).join("enrollment");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                enrollment_files.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    PersonSnapshot {
        person,
        notes,
        prints,
        enrollment_files,
    }
}

#[derive(Clone, Debug)]
enum PeopleAction {
    Rename {
        slot: usize,
        name_idx: usize,
    },
    AddSample {
        slot: usize,
    },
    Merge {
        keep_slot: usize,
        source_slot: usize,
    },
    UndoMerge,
    RedoMerge,
}

fn people_action_strategy() -> impl Strategy<Value = PeopleAction> {
    prop_oneof![
        3 => (0..4usize, 0..NAMES.len()).prop_map(|(slot, name_idx)| {
            PeopleAction::Rename { slot, name_idx }
        }),
        2 => (0..4usize).prop_map(|slot| PeopleAction::AddSample { slot }),
        4 => (0..4usize, 0..4usize).prop_map(|(keep_slot, source_slot)| {
            PeopleAction::Merge { keep_slot, source_slot }
        }),
        3 => Just(PeopleAction::UndoMerge),
        2 => Just(PeopleAction::RedoMerge),
    ]
}

fn assert_sample_conservation(
    lib: &Library,
    live_people: &[PersonId],
    expected_samples: &BTreeMap<String, Vec<u8>>,
    original_hues: &BTreeMap<PersonId, u8>,
) -> std::result::Result<(), TestCaseError> {
    let mut seen_hashes_in_prints: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_hashes_on_disk: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for pid in live_people {
        let person = lib.load_person(pid).unwrap();
        prop_assert_eq!(
            person.hue(),
            original_hues[pid],
            "person {} hue must never change",
            pid
        );
        let prints = lib.load_voiceprints(pid).unwrap();
        // No duplicate voiceprint IDs within a person.
        let mut vp_ids = BTreeSet::new();
        for vp in &prints.embeddings {
            prop_assert!(
                vp_ids.insert(vp.id.clone()),
                "duplicate voiceprint ID {} on {pid}",
                vp.id
            );
            if vp.source.kind == VoiceprintKind::Enrollment && vp.source.meeting_id.is_none() {
                let sha = vp.source.sha256.as_ref().expect("enrollment sha256");
                *seen_hashes_in_prints.entry(sha.clone()).or_default() += 1;
            }
        }
        let dir = lib.person_dir(pid).join("enrollment");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let sha = name.strip_suffix(".wav").unwrap_or(&name).to_owned();
                    let bytes = std::fs::read(&path).unwrap();
                    prop_assert!(
                        seen_hashes_on_disk.insert(sha.clone(), bytes).is_none(),
                        "enrollment WAV {sha} duplicated across live people"
                    );
                }
            }
        }
    }

    // Every expected enrollment sample exists exactly once in voiceprints and on disk with identical bytes.
    prop_assert_eq!(
        seen_hashes_in_prints.len(),
        expected_samples.len(),
        "enrollment voiceprints lost or duplicated"
    );
    for (sha, count) in &seen_hashes_in_prints {
        prop_assert_eq!(*count, 1, "enrollment voiceprint {} duplicated", sha);
        prop_assert!(expected_samples.contains_key(sha));
    }
    prop_assert_eq!(
        &seen_hashes_on_disk,
        expected_samples,
        "enrollment WAV files on disk diverged from expected sample set"
    );
    Ok(())
}

proptest! {
    #![proptest_config(prop_config(32, 192))]

    #[test]
    fn prop_people_merge_unmerge_rename_preserves_enrollment_samples(
        first_is_self in any::<bool>(),
        actions in prop::collection::vec(people_action_strategy(), 1..=5),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut all_people: Vec<PersonId> = Vec::new();
        let mut live_people: Vec<PersonId> = Vec::new();
        let mut original_hues: BTreeMap<PersonId, u8> = BTreeMap::new();
        let mut expected_samples: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut sample_seq = 0usize;

        ops::with_index(&lib, |tx, index| {
            for (i, name) in NAMES[..4].iter().enumerate() {
                let mut person = ops::add_person(
                    tx,
                    index,
                    &NewPersonSpec {
                        name: (*name).to_owned(),
                        emails: vec![format!("pv{i}@example.invalid")],
                        notes: format!("Notes for person {i}"),
                        ..NewPersonSpec::default()
                    },
                )?;
                if i == 0 && first_is_self {
                    person.is_self = true;
                    tx.save_person(&person)?;
                    index.upsert_person(tx, &person)?;
                }
                original_hues.insert(person.id.clone(), person.hue());
                all_people.push(person.id.clone());
                live_people.push(person.id);
            }
            // Add one meeting referencing people[0] and people[1] so merges remap meeting refs too.
            let started = DateTime::parse_from_rfc3339("2026-11-14T11:00:00+00:00").unwrap();
            let mid = lib.new_meeting_id()?;
            let mut m = Meeting::new(mid, Source::Import, started);
            m.title = Some("People Merge Fixture".into());
            m.processing.status = ProcessingStatus::Done;
            for (idx, pid) in live_people.iter().take(2).enumerate() {
                let sid = SpeakerId::new((idx + 1) as u32).unwrap();
                m.speakers.push(Speaker {
                    id: sid,
                    track: "system".into(),
                    talk_s: 10.0,
                    clean_speech: Vec::new(),
                    centroid: None,
                    person_id: Some(pid.clone()),
                    assignment: Assignment::Confirmed,
                    auto_source: None,
                    score: None,
                    suggestion: None,
                    live_suggestion_lines: None,
                    live_promotion: None,
                    live_speaker_override: false,
                    identity_conflict: None,
                    rejected_person_ids: Vec::new(),
                    review_dismissed_at: None,
                });
                m.segments.push(Segment {
                    original_text: None,
                    id: (idx + 1) as u32,
                    track: "system".into(),
                    speaker: Some(sid),
                    start: (idx * 10) as f64,
                    end: ((idx + 1) * 10) as f64,
                    text: format!("Synthetic speech by speaker {}.", idx + 1),
                    words: Vec::new(),
                    speech_overlap: Vec::new(),
                });
            }
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            index.upsert_meeting(tx, &m)?;
            Ok(())
        })
        .unwrap();

        // Give each initial person one unique standalone enrollment sample.
        for (i, pid) in live_people.iter().enumerate() {
            sample_seq += 1;
            let (sha, bytes) = add_enrollment_sample(&lib, pid, &format!("init-{sample_seq}"), i);
            expected_samples.insert(sha, bytes);
        }

        struct MergeUndoRecord {
            edit: ReviewEdit,
            keep: PersonId,
            source: PersonId,
            keep_before: PersonSnapshot,
            source_before: PersonSnapshot,
        }

        let mut undo_stack: Vec<MergeUndoRecord> = Vec::new();
        let mut redo_stack: Vec<MergeUndoRecord> = Vec::new();
        let mut rename_seq = 0usize;

        for action in &actions {
            match action {
                PeopleAction::Rename { slot, name_idx } => {
                    let pid = live_people[*slot % live_people.len()].clone();
                    rename_seq += 1;
                    let spec = PersonEditSpec {
                        name: Some(format!("{} R{rename_seq}", NAMES[*name_idx])),
                        ..PersonEditSpec::default()
                    };
                    ops::with_index(&lib, |tx, index| {
                        ops::edit_person(tx, index, &pid, &spec).map(|_| ())
                    })
                    .unwrap();
                    // Renaming invalidates prior merge undo receipts touching that person's details,
                    // so clear stacks after an independent rename on a tracked profile.
                    undo_stack.clear();
                    redo_stack.clear();
                }
                PeopleAction::AddSample { slot } => {
                    if expected_samples.len() >= 12 {
                        continue;
                    }
                    let pid = live_people[*slot % live_people.len()].clone();
                    sample_seq += 1;
                    let (sha, bytes) =
                        add_enrollment_sample(&lib, &pid, &format!("extra-{sample_seq}"), sample_seq);
                    expected_samples.insert(sha, bytes);
                    undo_stack.clear();
                    redo_stack.clear();
                }
                PeopleAction::Merge {
                    keep_slot,
                    source_slot,
                } => {
                    if live_people.len() < 2 {
                        continue;
                    }
                    let keep = live_people[*keep_slot % live_people.len()].clone();
                    let source = live_people[*source_slot % live_people.len()].clone();
                    if keep == source {
                        continue;
                    }
                    let keep_before = snapshot_person(&lib, &keep);
                    let source_before = snapshot_person(&lib, &source);
                    let pair = PersonPair::new(keep.clone(), source.clone());
                    let preview = preview_person_merge(&lib, &pair, TEST_MODEL).unwrap();
                    let request = MergePeople {
                        keep: keep.clone(),
                        source: source.clone(),
                        revision: preview.revision,
                    };
                    let res = ops::with_index(&lib, |tx, index| {
                        record_review_edit(tx, index, TEST_MODEL, |tx, index| {
                            merge_people(tx, index, &request, TEST_MODEL, None)
                        })
                    });
                    if source_before.person.is_self {
                        prop_assert!(
                            res.is_err(),
                            "merging away is_self profile {source} must be refused"
                        );
                        prop_assert_eq!(snapshot_person(&lib, &source), source_before);
                        prop_assert_eq!(snapshot_person(&lib, &keep), keep_before);
                    } else {
                        let (outcome, edit) = res.unwrap();
                        prop_assert!(outcome.left_in_place.is_empty());
                        live_people.retain(|id| id != &source);
                        // Redirect must resolve source to keep.
                        let resolved = resolve_merged_person(&lib, &source).unwrap();
                        prop_assert_eq!(resolved.map(|p| p.id), Some(keep.clone()));
                        if let Some(edit) = edit {
                            undo_stack.push(MergeUndoRecord {
                                edit,
                                keep,
                                source,
                                keep_before,
                                source_before,
                            });
                            redo_stack.clear();
                        }
                    }
                }
                PeopleAction::UndoMerge => {
                    if let Some(mut rec) = undo_stack.pop() {
                        rec.edit.replay(&lib, false).unwrap();
                        live_people.push(rec.source.clone());
                        // Both keep and source must be restored identically!
                        prop_assert_eq!(
                            &snapshot_person(&lib, &rec.keep),
                            &rec.keep_before,
                            "Undo merge must restore kept person exactly"
                        );
                        prop_assert_eq!(
                            &snapshot_person(&lib, &rec.source),
                            &rec.source_before,
                            "Undo merge must restore source person exactly"
                        );
                        // Redirect must be removed (resolve_merged_person returns source itself).
                        let redirect_path = lib
                            .root()
                            .join(broscribe_core::paths::PEOPLE_DIR)
                            .join(".merge-redirects")
                            .join(format!("{}.json", rec.source));
                        prop_assert!(
                            !redirect_path.exists(),
                            "Undo merge must remove merge redirect"
                        );
                        redo_stack.push(rec);
                    }
                }
                PeopleAction::RedoMerge => {
                    if let Some(mut rec) = redo_stack.pop() {
                        rec.edit.replay(&lib, true).unwrap();
                        live_people.retain(|id| id != &rec.source);
                        let resolved = resolve_merged_person(&lib, &rec.source).unwrap();
                        prop_assert_eq!(resolved.map(|p| p.id), Some(rec.keep.clone()));
                        undo_stack.push(rec);
                    }
                }
            }

            assert_sample_conservation(&lib, &live_people, &expected_samples, &original_hues)?;
            // Every original person ID (live or merged) must resolve to a live person via redirects.
            for pid in &all_people {
                let target = resolve_merged_person(&lib, pid).unwrap();
                let target_id = target.map(|p| p.id);
                prop_assert!(
                    target_id.as_ref().is_some_and(|id| live_people.contains(id)),
                    "person {pid} failed to resolve to a live profile, got {target_id:?}"
                );
            }
        }
    }
}

proptest! {
    #![proptest_config(prop_config(16, 192))]

    #[test]
    fn prop_merge_leaves_unlisted_enrollment_files_in_place(
        stray_name in "[a-z][a-z0-9_-]{1,12}\\.wav",
        stray_body in prop::collection::vec(any::<u8>(), 1..64),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let (keep, source) = ops::with_index(&lib, |tx, index| {
            let a = ops::add_person(
                tx,
                index,
                &NewPersonSpec {
                    name: "Keep Example".into(),
                    emails: Vec::new(),
                    notes: String::new(),
                    ..NewPersonSpec::default()
                },
            )?;
            let b = ops::add_person(
                tx,
                index,
                &NewPersonSpec {
                    name: "Source Example".into(),
                    emails: Vec::new(),
                    notes: String::new(),
                    ..NewPersonSpec::default()
                },
            )?;
            Ok((a.id, b.id))
        })
        .unwrap();

        let (sha, verified_bytes) = add_enrollment_sample(&lib, &source, "verified-one", 0);
        let stray_path = lib.person_dir(&source).join("enrollment").join(&stray_name);
        std::fs::write(&stray_path, &stray_body).unwrap();

        let pair = PersonPair::new(keep.clone(), source.clone());
        let preview = preview_person_merge(&lib, &pair, TEST_MODEL).unwrap();
        let req = MergePeople {
            keep: keep.clone(),
            source: source.clone(),
            revision: preview.revision,
        };
        let outcome = ops::with_index(&lib, |tx, index| {
            merge_people(tx, index, &req, TEST_MODEL, None)
        })
        .unwrap();

        // Verified enrollment WAV moved to keep.
        let moved = lib
            .person_dir(&keep)
            .join("enrollment")
            .join(format!("{sha}.wav"));
        prop_assert_eq!(std::fs::read(&moved).unwrap(), verified_bytes);

        // Unlisted stray file remained untouched in source and was reported in left_in_place.
        prop_assert_eq!(std::fs::read(&stray_path).unwrap(), stray_body);
        prop_assert!(
            outcome
                .left_in_place
                .iter()
                .any(|p| p.file_name() == stray_path.file_name()),
            "stray file must be reported in left_in_place: {:?}",
            outcome.left_in_place
        );
    }
}
