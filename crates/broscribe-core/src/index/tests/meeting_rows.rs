use super::*;
use crate::config::Config;
use crate::ops;
use crate::schema::{
    ProcessingStatus, Strength, Voiceprint, VoiceprintKind, VoiceprintSource, Voiceprints,
    encode_vector,
};
use chrono::{Duration, Utc};
use serde_json::json;
use std::time::Instant;

/// A 500-meeting, 60-person library. Speech lengths approximate the shape of
/// a large Review inbox using entirely synthetic meetings and participants.
fn scale_library() -> (TempDir, Library) {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let start = ts("2026-09-01T09:00:00Z");
    let model = Config::default().profile.speaker_embedding;
    lib.write(|tx| {
        let people: Vec<_> = (0..60)
            .map(|n| {
                let mut person = Person::new(
                    pid(&format!("p-{n:06x}")),
                    format!("Fictional participant {n:02}"),
                );
                person.is_self = n == 0;
                person
            })
            .collect();
        for (n, person) in people.iter().enumerate() {
            tx.save_person_with_notes(person, &"Synthetic profile note.\n".repeat(24))?;
            if n >= 45 {
                continue;
            }
            let mut prints = Voiceprints::empty(person.id.clone());
            for capture in 0..(4 + n % 7) {
                let mut voice = vec![0.0; 192];
                // Two profiles share the strong direction. Independent
                // recordings vary slightly within each profile.
                voice[if n == 2 { 1 } else { n }] = 1.0;
                voice[100 + capture] = 0.05;
                prints.embeddings.push(Voiceprint {
                    id: format!("synthetic-{n:02}-{capture:02}"),
                    model: model.clone(),
                    dim: voice.len(),
                    vector_b64: encode_vector(&voice),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Confirmation,
                        meeting_id: Some(mid(&format!("m-{:06x}", n + 1 + capture * 45))),
                        sha256: None,
                        start: 1.0,
                        end: 5.0,
                        ranges: Vec::new(),
                        speaker_id: Some(SpeakerId::new(1).unwrap()),
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: start,
                });
            }
            tx.save_voiceprints(&prints)?;
        }
        let mut voice = 0;
        for n in 0..500 {
            let started = start + Duration::hours(n as i64);
            let source = if n % 2 == 0 {
                Source::Import
            } else {
                Source::Recording
            };
            let mut m = Meeting::new(mid(&format!("m-{:06x}", n + 1)), source, started);
            m.title = Some(format!("Synthetic session {n:03}"));
            m.duration_s = 60.0;
            m.processing.status = match n {
                498 => ProcessingStatus::Failed,
                499 => ProcessingStatus::Queued,
                _ => ProcessingStatus::Done,
            };
            m.tags
                .push(if n % 4 < 2 { "Planning" } else { "Recap" }.into());
            m.participants = (0..6)
                .map(|i| Participant {
                    person_id: Some(people[(n + i) % people.len()].id.clone()),
                    ..Participant::default()
                })
                .collect();
            if n % 3 == 0 {
                m = with_enrichment(m, "fixture", None, None, false, &started.to_rfc3339());
                m.enrichment.as_mut().unwrap().stale = n % 2 == 0;
            }
            let speakers = match n {
                0..250 => 3,
                250..480 => 2,
                _ => 0,
            };
            for id in 1..=speakers {
                // Distribute durations through the library rather than giving
                // each date range the same kind of meeting.
                let seconds = match (voice * 13) % 1210 {
                    0..462 => 0.5,
                    462..882 => 2.0,
                    882..1014 => 4.0,
                    _ => 7.0,
                };
                let mut speaker = speaker(id, None, Assignment::None, seconds, None);
                if matches!(voice, 0 | 70) {
                    speaker.centroid = Some(crate::schema::Centroid::new(&model, &[0.6, 0.8], 1));
                }
                voice += 1;
                m.speakers.push(speaker);
                let start = f64::from(id) * 12.0;
                let mut line = seg(id, Some(id), start, "Synthetic planning discussion.");
                line.end = start + seconds;
                m.segments.push(line);
            }
            if n == 479 {
                // Two live decisions are one Review card for this meeting.
                for decision in [1, 2] {
                    m.live_attributions.push(
                        serde_json::from_value(json!({
                            "turn_id": format!("synthetic-{decision}"),
                            "decision": decision,
                            "action": "name",
                            "range": {"track": "mic", "from_sample": 0, "to_sample": 16_000},
                            "outcome": "unmapped",
                            "at": started,
                        }))
                        .unwrap(),
                    );
                }
            }
            // Write the canonical fixture directly. No Markdown or durable
            // pending journal is needed to test rebuilding the index.
            let dir = lib.root().join(crate::paths::meeting_rel_dir(
                &m.started_at,
                m.title.as_deref(),
                &m.id,
            ));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(crate::paths::MEETING_JSON),
                serde_json::to_vec(&m).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(voice, 1210);
        Ok(())
    })
    .unwrap();
    let report = rebuild(&lib);
    assert_eq!((report.meetings, report.people), (500, 60));
    (tmp, lib)
}

#[test]
fn scale_rows_and_review_count_use_no_meeting_json_and_survive_rebuild() {
    // Other tests can evict this test's partition from the process-wide cache.
    const ISOLATED: &str = "BROSCRIBE_TEST_REVIEW_CACHE_ISOLATED";
    if std::env::var_os(ISOLATED).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "index::tests::meeting_rows::scale_rows_and_review_count_use_no_meeting_json_and_survive_rebuild",
            ])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (_tmp, lib) = scale_library();
    let index = reader(&lib);
    let rows = index.review_queue(None).unwrap();
    assert_eq!(rows.len(), 1210);
    for (seconds, expected) in [(1.0, 462), (3.0, 882), (5.0, 1014)] {
        assert_eq!(
            rows.iter().filter(|item| item.talk_s < seconds).count(),
            expected
        );
    }
    let config = Config::default();
    let population: Vec<_> = (0..60)
        .map(|n| {
            lib.load_voiceprints(&pid(&format!("p-{n:06x}")))
                .unwrap()
                .embeddings
                .len()
        })
        .collect();
    assert_eq!(population.iter().filter(|&&n| n > 0).count(), 45);
    assert_eq!(population.iter().sum::<usize>(), 309);
    let expected = 1210 - 882 + 1 + 1;
    let query = SearchQuery {
        needs_names: Some(true),
        has_summary: Some(true),
        tag: Some("planning".into()),
        person: Some("p-000000".into()),
        source: Some(Source::Import),
        since: Some(ts("2026-09-01T09:00:00Z")),
        until: Some(ts("2026-09-18T09:00:00Z")),
        ..SearchQuery::default()
    };
    let reads_before = crate::library::meeting_reads();
    let clusters_before = ops::CLUSTER_RUNS.get();
    let start = Instant::now();
    let filtered = index.search_meetings(&query).unwrap();
    let elapsed_list = start.elapsed();
    let profiles_before = crate::library::person_reads();
    let start = Instant::now();
    assert_eq!(ops::review_count(&lib, &config).unwrap(), expected);
    assert_eq!(
        crate::library::person_reads() - profiles_before,
        2,
        "only the matching pair needs profile files"
    );
    let elapsed_review = start.elapsed();
    let all = index.search_meetings(&SearchQuery::default()).unwrap();
    assert_eq!(all.len(), 500);
    assert_eq!(
        all.iter()
            .map(|hit| hit.row.unnamed_voice_count.unwrap())
            .sum::<u32>(),
        329,
        "the recurring short voice is promoted"
    );
    assert_eq!(
        all.iter()
            .map(|hit| hit.row.short_voice_count.unwrap())
            .sum::<u32>(),
        881,
    );
    assert_eq!(ops::review_count(&lib, &config).unwrap(), expected);
    assert_eq!(
        crate::library::person_reads() - profiles_before,
        4,
        "a refresh still only reads the matching pair"
    );
    assert_eq!(
        ops::CLUSTER_RUNS.get(),
        clusters_before + 1,
        "unchanged evidence clusters once"
    );
    assert_eq!(
        crate::library::meeting_reads(),
        reads_before,
        "zero meeting JSON reads at scale"
    );
    eprintln!("500 meetings: filtered listing {elapsed_list:?}; Review count {elapsed_review:?}");

    let detailed_before = crate::library::meeting_reads();
    let mut files = ops::ReviewFiles::new(&lib);
    let work = ops::review_work_using(&lib, &config, &mut files).unwrap();
    assert_eq!(work.decision_count(), expected);
    let duplicates = work.duplicates.as_ref().unwrap();
    assert_eq!(duplicates.len(), 1);
    assert_eq!(
        duplicates[0].pair,
        ops::PersonPair::new(pid("p-000001"), pid("p-000002"))
    );
    assert!(duplicates[0].samples.iter().all(Option::is_some));
    ops::ShortReviewPreview::read_using(&config, &work.queue, &mut files).unwrap();
    assert!(
        ops::dismissed_speakers_using(&lib, &mut files)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        crate::library::meeting_reads() - detailed_before,
        480,
        "detail reads each relevant meeting once and skips the 20 unaffected meetings"
    );
    assert_eq!(
        ops::CLUSTER_RUNS.get(),
        clusters_before + 1,
        "detail reuses the partition"
    );

    let mut placements = BTreeMap::<_, (u32, u32)>::new();
    for entry in &work.queue.entries {
        let counts = placements.entry(entry.item.meeting_id.clone()).or_default();
        counts.0 += u32::from(entry.needs_name());
        counts.1 += u32::from(entry.too_short);
    }
    for hit in &all {
        let (actionable, short) = placements.get(&hit.meeting_id).copied().unwrap_or_default();
        assert_eq!(hit.row.unnamed_voice_count, Some(actionable));
        assert_eq!(hit.row.short_voice_count, Some(short));
    }
    let naming_filter = SearchQuery {
        needs_names: Some(true),
        ..SearchQuery::default()
    };
    let expected_list: Vec<_> = all
        .iter()
        .filter(|hit| hit.row.unnamed_voice_count.unwrap() > 0)
        .cloned()
        .collect();
    assert_eq!(
        index.search_meetings(&naming_filter).unwrap(),
        expected_list
    );
    assert_eq!(
        index
            .search_meetings_page(&naming_filter, &CursorRequest::first(20))
            .unwrap()
            .items,
        expected_list[..20],
    );
    let utterances = index
        .search_page(&naming_filter, &CursorRequest::first(20))
        .unwrap();
    for hit in utterances.items {
        let (actionable, short) = placements[&hit.meeting_id];
        assert!(actionable > 0);
        assert_eq!(hit.meeting_details.unnamed_voice_count, Some(actionable));
        assert_eq!(hit.meeting_details.short_voice_count, Some(short));
    }
    assert!(filtered.iter().all(|hit| {
        hit.row.has_summary
            && hit.row.unnamed_voice_count.is_some_and(|count| count > 0)
            && hit.row.people_count == 6
            && hit.row.participants.len() == 4
            && hit.row.participants[0].is_self
            && hit.source == Source::Import
    }));
    assert_eq!(all[0].processing_status, ProcessingStatus::Queued);
    assert_eq!(all[1].processing_status, ProcessingStatus::Failed);
    let no_names = index
        .search_meetings(&SearchQuery {
            needs_names: Some(false),
            ..SearchQuery::default()
        })
        .unwrap();
    assert_eq!(expected_list.len() + no_names.len(), all.len());
    assert!(
        no_names
            .iter()
            .any(|hit| hit.row.short_voice_count.unwrap() > 0)
    );
    for hit in [
        expected_list.first().unwrap(),
        no_names
            .iter()
            .find(|hit| hit.row.short_voice_count.unwrap() > 0)
            .unwrap(),
    ] {
        let meeting = lib.load_meeting(&hit.meeting_id).unwrap();
        let review = ops::meeting_voice_review(&lib, &config, &meeting).unwrap();
        assert_eq!(
            review.needs_names.len(),
            hit.row.unnamed_voice_count.unwrap() as usize
        );
        assert_eq!(
            review.too_short.len(),
            hit.row.short_voice_count.unwrap() as usize
        );
    }
    let mut raised = config.clone();
    raised.set_review_min_speech_s(8.0).unwrap();
    let raised_index = reader(&lib).with_review_config(&raised);
    assert!(
        raised_index
            .search_meetings(&naming_filter)
            .unwrap()
            .is_empty()
    );
    let cursor = index
        .search_meetings_page(&naming_filter, &CursorRequest::first(1))
        .unwrap()
        .next_cursor
        .unwrap();
    assert_eq!(
        raised_index
            .search_meetings_page(&naming_filter, &CursorRequest::after(cursor, 1))
            .unwrap_err()
            .code(),
        CURSOR_MISMATCH,
    );
    drop(raised_index);
    drop(index);
    fs::remove_dir_all(Index::path(lib.root()).parent().unwrap()).unwrap();
    rebuild(&lib);
    let index = reader(&lib);
    assert_eq!(index.search_meetings(&SearchQuery::default()).unwrap(), all);
    assert_eq!(index.search_meetings(&query).unwrap(), filtered);
    assert_eq!(ops::review_count(&lib, &config).unwrap(), expected);
}

#[test]
fn layout_10_reuses_review_evidence_and_discards_the_old_tally() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let q = SearchQuery::default();
    let expected = reader(&lib).search_meetings(&q).unwrap();
    let old = Connection::open(Index::path(lib.root())).unwrap();
    old.execute_batch(
        "ALTER TABLE meetings ADD COLUMN unnamed_voice_count INTEGER DEFAULT 99;
         UPDATE meta SET value = '10' WHERE key = 'schema_version';",
    )
    .unwrap();
    drop(old);

    let reads = crate::library::meeting_reads();
    assert!(Index::review_upgrade_pending(lib.root()).unwrap());
    assert_eq!(
        Index::open_unmigrated(lib.root())
            .unwrap()
            .search_meetings(&q)
            .unwrap(),
        expected
    );
    Index::try_upgrade_review_evidence(&lib, || Ok(())).unwrap();
    assert_eq!(reader(&lib).version, INDEX_SCHEMA_VERSION);
    assert!(Index::health(lib.root()).unwrap().is_current());
    assert_eq!(reader(&lib).search_meetings(&q).unwrap(), expected);
    assert_eq!(crate::library::meeting_reads(), reads);
}

#[test]
fn layout_9_meeting_rows_are_backfilled_without_disabling_person_relations() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let q = SearchQuery {
        needs_names: Some(true),
        ..SearchQuery::default()
    };
    let expected = reader(&lib).search_meetings(&q).unwrap();
    downgrade_to_v9(&lib);
    let index = reader(&lib);
    assert_eq!(index.version, INDEX_SCHEMA_VERSION);
    assert!(pending(&lib).rebuild);
    assert!(
        !index
            .person_meeting_candidates(&pid(ANA))
            .unwrap()
            .is_empty()
    );
    assert_eq!(index.search_meetings(&q).unwrap_err().code(), "schema");
    assert_eq!(
        index.search_meetings(&SearchQuery::default()).unwrap()[0]
            .row
            .unnamed_voice_count,
        None
    );
    drop(index);
    lib.write(Index::repair_pending).unwrap();
    assert!(pending(&lib).is_current());
    assert_eq!(reader(&lib).search_meetings(&q).unwrap(), expected);
}

#[test]
fn first_open_backfills_layout_9_review_counts_without_changing_library_files() {
    let (_tmp, lib) = setup();
    let mut config = Config::default();
    config.set_review_min_speech_s(0.0).unwrap();
    rebuild(&lib);
    let expected = ops::review_count(&lib, &config).unwrap();
    assert!(expected > 0);
    let files: Vec<_> = lib
        .list_meeting_dirs()
        .unwrap()
        .into_iter()
        .map(|dir| dir.join(crate::paths::MEETING_JSON))
        .chain(
            people()
                .iter()
                .map(|p| lib.person_dir(&p.id).join(crate::paths::PERSON_MD)),
        )
        .map(|path| (fs::read(&path).unwrap(), path))
        .collect();

    downgrade_to_v9(&lib);
    assert!(Index::review_upgrade_pending(lib.root()).unwrap());
    assert_eq!(
        schema::stored_version(&open_reader(&Index::path(lib.root())).unwrap()).unwrap(),
        Some(9)
    );
    lib.write(|tx| Index::upgrade_review_evidence(tx)).unwrap();
    assert!(!Index::review_upgrade_pending(lib.root()).unwrap());
    assert!(pending(&lib).is_current());
    assert_eq!(ops::review_count(&lib, &config).unwrap(), expected);
    let revision = reader(&lib).read_revision().unwrap();
    lib.write(|tx| Index::upgrade_review_evidence(tx)).unwrap();
    assert_eq!(
        reader(&lib).read_revision().unwrap(),
        revision,
        "a second client must not rebuild again"
    );
    for (bytes, path) in files {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn interrupted_layout_9_backfill_can_retry_after_an_unreadable_meeting_is_restored() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v9(&lib);
    let path = lib.list_meeting_dirs().unwrap()[0].join(crate::paths::MEETING_JSON);
    let contents = fs::read(&path).unwrap();
    fs::write(&path, b"{").unwrap();

    assert_eq!(
        lib.write(|tx| Index::upgrade_review_evidence(tx))
            .unwrap_err()
            .code(),
        "index_upgrade_incomplete"
    );
    assert!(Index::review_upgrade_pending(lib.root()).unwrap());
    assert!(pending(&lib).rebuild);
    assert_eq!(
        lib.write(Index::repair_pending).unwrap_err().code(),
        "index_upgrade_incomplete"
    );
    assert_eq!(Index::open_unmigrated(lib.root()).unwrap().version, 9);
    assert_eq!(fs::read(&path).unwrap(), b"{");

    fs::write(path, contents).unwrap();
    lib.write(|tx| Index::upgrade_review_evidence(tx)).unwrap();
    assert!(!Index::review_upgrade_pending(lib.root()).unwrap());
    assert!(pending(&lib).is_current());
}

#[cfg(unix)]
#[test]
fn layout_9_backfill_rolls_back_when_meeting_or_person_traversal_is_denied() {
    use std::os::unix::fs::PermissionsExt;

    let (_tmp, lib) = setup();
    let expected = rebuild(&lib);
    let meeting = lib.list_meeting_dirs().unwrap().remove(0);
    let person = lib.person_dir(&people()[0].id);
    for (dir, name) in [(meeting, paths::MEETING_JSON), (person, paths::PERSON_MD)] {
        downgrade_to_v9(&lib);
        let file = dir.join(name);
        let original = fs::metadata(&dir).unwrap().permissions();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o600)).unwrap();
        // The parent can enumerate this directory. Only resolving its child fails.
        assert!(
            fs::read_dir(dir.parent().unwrap())
                .unwrap()
                .any(|entry| entry.unwrap().path() == dir)
        );
        let denied =
            fs::metadata(&file).is_err_and(|error| error.kind() == ErrorKind::PermissionDenied);
        let attempted = denied.then(|| lib.write(|tx| Index::upgrade_review_evidence(tx)));
        fs::set_permissions(&dir, original).unwrap();
        let Some(result) = attempted else {
            // A privileged test runner can traverse despite the mode bits.
            lib.write(|tx| Index::upgrade_review_evidence(tx)).unwrap();
            continue;
        };
        let error = result.unwrap_err();
        assert!(
            matches!(&error, Error::Io { context, source }
            if context == &file.display().to_string() && source.kind() == ErrorKind::PermissionDenied),
            "{error}"
        );
        assert!(Index::review_upgrade_pending(lib.root()).unwrap());
        assert_eq!(Index::open_unmigrated(lib.root()).unwrap().version, 9);

        lib.write(|tx| Index::upgrade_review_evidence(tx)).unwrap();
        assert!(pending(&lib).is_current());
        assert_eq!(reader(&lib).meeting_ids().unwrap().len(), expected.meetings);
        assert_eq!(reader(&lib).list_people().unwrap().len(), expected.people);
    }
}

#[test]
fn optional_backfill_preserves_legacy_search_while_the_library_lock_is_held() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let expected = reader(&lib).search(&text("budget")).unwrap().len();
    assert!(expected > 0);
    downgrade_to_v9(&lib);

    lib.write(|_| {
        Index::try_upgrade_review_evidence(&lib, || Ok(()))?;
        let index = Index::open_unmigrated(lib.root())?;
        assert_eq!(index.version, 9);
        let hits = index.search(&text("budget"))?;
        assert_eq!(hits.len(), expected);
        assert!(
            hits.iter()
                .all(|hit| hit.meeting_details.unnamed_voice_count.is_none())
        );
        Ok(())
    })
    .unwrap();

    Index::try_upgrade_review_evidence(&lib, || Ok(())).unwrap();
    assert!(!Index::review_upgrade_pending(lib.root()).unwrap());
}

#[test]
fn new_filters_bind_transcript_and_meeting_cursors() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let index = reader(&lib);
    let q = SearchQuery {
        needs_names: Some(true),
        has_summary: Some(false),
        ..text("budget")
    };
    let page = CursorRequest {
        page_size: 1,
        after: None,
        anchor: Some(Utc::now()),
    };
    let hits = index.search_page(&q, &page).unwrap();
    let listing = SearchQuery {
        text: None,
        ..q.clone()
    };
    let meetings = index.search_meetings_page(&listing, &page).unwrap();
    assert!(hits.next_cursor.is_some());
    assert!(meetings.next_cursor.is_some());
    assert_eq!(hits.items[0].meeting_details.unnamed_voice_count, Some(1));
    assert_eq!(meetings.items[0].row.unnamed_voice_count, Some(1));
    let changed = SearchQuery {
        has_summary: Some(true),
        ..q.clone()
    };
    assert_eq!(
        index
            .search_page(
                &changed,
                &CursorRequest {
                    after: hits.next_cursor,
                    ..page.clone()
                }
            )
            .unwrap_err()
            .code(),
        CURSOR_MISMATCH
    );
    let changed = SearchQuery {
        needs_names: Some(false),
        ..listing
    };
    assert_eq!(
        index
            .search_meetings_page(
                &changed,
                &CursorRequest {
                    after: meetings.next_cursor,
                    ..page
                }
            )
            .unwrap_err()
            .code(),
        CURSOR_MISMATCH
    );
}
