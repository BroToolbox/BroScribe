//! Layout 20: the user's notes and bookmarks, voices without a name in any
//! language, overlapping speech, windows without their own index, and the
//! upgrade that indexes every meeting again in small steps.

use super::*;
use crate::render::VoiceWords;
use crate::schema::{Bookmark, Note};
use GeneratedKind::{Bookmark as Mark, Note as Timed, SavedNote, Summary};

const ALL: &[GeneratedKind] = &[Summary, GeneratedKind::Template, Timed, Mark, SavedNote];

fn found(idx: &Index, words: &str) -> Vec<(GeneratedKind, Option<f64>)> {
    let hits = idx.search_generated(ALL, words, false, None).unwrap();
    hits.iter().map(|hit| (hit.kind, hit.at_s)).collect()
}

/// Meeting 1 without a summary: two notes and two bookmarks at one time.
fn with_notes() -> Meeting {
    let mut m = meetings().remove(0);
    let note = |at_s, text: &str| Note {
        at_s,
        text: text.into(),
    };
    m.notes = vec![
        note(3.5, "Call the zebra supplier"),
        note(3.5, "Zebra again"),
    ];
    let mark = |at_s, label: Option<&str>| Bookmark {
        at_s,
        label: label.map(Into::into),
    };
    m.bookmarks = vec![mark(3.5, Some("Zebra price")), mark(5.0, None)];
    m.notes_body = Some("# Private\nThe zebra *budget* is a secret".into());
    m
}

fn save(lib: &Library, m: &Meeting) {
    let mut idx = Index::open(lib.root()).unwrap();
    lib.write(|tx| {
        tx.save_meeting(m)?;
        idx.upsert_meeting(tx, m)
    })
    .unwrap();
}

#[test]
fn the_users_own_words_are_found_where_they_are_and_follow_every_edit() {
    let (_tmp, lib) = setup();
    let mut m = with_notes();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    let mut zebras = found(&idx, "zebra");
    zebras.sort_by_key(|(kind, _)| *kind as u8);
    let at = Some(3.5);
    assert_eq!(
        zebras,
        [(Timed, at), (Timed, at), (Mark, at), (SavedNote, None)]
    );
    // The line said there: 1 starts at 4.0, 0 at 1.0.
    let hits = idx.search_generated(&[Mark], "zebra", false, None).unwrap();
    assert_eq!(hits[0].segment_id, Some(0));
    // Pages of one hold each of them once.
    let (mut pages, mut after) = (0, None);
    loop {
        let page = idx
            .search_generated_page("zebr", 1, after.as_ref())
            .unwrap();
        pages += page.items.len();
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(pages, 4);
    // Saved Notes only where they are asked for by name, and in no text that
    // an embedding provider can get.
    let shared = [Summary, GeneratedKind::Template, Timed, Mark];
    assert!(
        idx.search_generated(&shared, "secret", false, None)
            .unwrap()
            .is_empty()
    );
    let saved = idx
        .search_generated(&[SavedNote], "secret", false, None)
        .unwrap();
    assert_eq!(saved[0].snippet, "Private The zebra budget is a **secret**");
    assert!(
        idx.pending_windows("none", None)
            .unwrap()
            .iter()
            .all(|w| !w.text.contains("ebra"))
    );
    assert!(idx.search_meetings(&text("zebra")).unwrap().is_empty());
    drop(idx);

    // A new name writes the generated prose again and leaves these rows.
    let mut writer = Index::open(lib.root()).unwrap();
    let mut ana = people().remove(0);
    ana.name = "Ana Renamed".into();
    lib.write(|tx| {
        tx.save_person(&ana)?;
        writer.upsert_person(tx, &ana)
    })
    .unwrap();
    assert_eq!(found(&writer, "zebra").len(), 4);

    // An edited bookmark, a cleared note and removed Saved Notes.
    m.bookmarks[0].label = Some("Giraffe price".into());
    m.notes.remove(0);
    m.notes_body = None;
    save(&lib, &m);
    assert_eq!(found(&writer, "giraffe"), [(Mark, at)]);
    assert_eq!(found(&writer, "zebra"), [(Timed, at)]);
    lib.write(|tx| writer.remove_meeting(tx, &m.id)).unwrap();
    assert!(found(&writer, "zebra").is_empty() && found(&writer, "giraffe").is_empty());
}

/// Only the files were saved: the old words are gone from every search until
/// the index follows, and the same edit again makes it follow without the agent.
#[test]
fn notes_cleared_by_an_interrupted_save_are_not_found_and_a_retry_finishes_it() {
    let (_tmp, lib) = setup();
    let mut m = with_notes();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    assert_eq!(found(&idx, "zebra").len(), 4);
    assert!(!idx.generated_incomplete().unwrap());

    m.notes_body = None;
    m.notes.clear();
    m.bookmarks.clear();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    assert!(found(&idx, "zebra").is_empty());
    assert!(idx.generated_incomplete().unwrap());

    crate::ops::with_index(&lib, |tx, index| {
        crate::ops::set_meeting_notes(tx, index, &m.id, None, None)
    })
    .unwrap();
    assert!(pending(&lib).is_current());
    let idx = reader(&lib);
    assert!(found(&idx, "zebra").is_empty());
    assert!(!idx.generated_incomplete().unwrap());
    let left: i64 = idx
        .conn
        .query_row("SELECT count(*) FROM enrichment_fts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

/// The search has its snapshot when the repair ends: the old rows are still in
/// it, and the list no longer names the meeting.
#[test]
fn a_repair_during_a_search_brings_no_cleared_note_back() {
    let (_tmp, lib) = setup();
    let mut m = with_notes();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    m.notes_body = None;
    m.notes.clear();
    m.bookmarks.clear();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();

    let idx = reader(&lib);
    let repairs = lib.clone();
    MEANWHILE.set(Some(Box::new(move || {
        repairs.write(Index::repair_pending).unwrap();
    })));
    let page = idx.search_generated_page("zebra", 9, None).unwrap();
    assert!(pending(&lib).is_current(), "it ended during the search");
    assert!(page.items.is_empty(), "{:?}", page.items);
}

/// A write that begins and ends around the query leaves no trace to ask for.
#[test]
fn a_note_left_out_during_a_write_is_reported_after_it() {
    let (_tmp, lib) = setup();
    let m = with_notes();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    assert!(!idx.generated_incomplete().unwrap());
    let (writer, id) = (lib.clone(), m.id.clone());
    MEANWHILE.set(Some(Box::new(move || {
        writer.write(|tx| tx.mark_meetings([&id])).unwrap();
    })));
    assert!(found(&idx, "zebra").is_empty());
    lib.write(Index::repair_pending).unwrap();
    assert!(pending(&lib).is_current());
    assert!(idx.generated_incomplete().unwrap());

    let idx = reader(&lib);
    assert_eq!(found(&idx, "zebra").len(), 4);
    assert!(!idx.generated_incomplete().unwrap());
    // A person who waits can have a new name in a summary.
    lib.write(|tx| tx.save_person(&people()[0])).unwrap();
    assert!(idx.generated_incomplete().unwrap());
}

/// The damaged list names only the folders that are left.
#[test]
fn a_damaged_repair_list_brings_no_deleted_note_back() {
    let (_tmp, lib) = setup();
    let m = with_notes();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    assert_eq!(found(&reader(&lib), "zebra").len(), 4);
    fs::remove_dir_all(lib.meeting_dir(&m.id).unwrap()).unwrap();
    fs::write(pending_path(lib.root()), b"{").unwrap();
    assert!(found(&reader(&lib), "zebra").is_empty());
}

#[test]
fn a_bookmark_points_at_a_line_the_transcript_shows() {
    let (_tmp, lib) = setup();
    let mut m = meetings().remove(0);
    m.segments = vec![
        seg(0, Some(1), 1.0, "  "),
        seg(1, Some(1), 4.0, "Shown"),
        // Emptied by an edit; the space does not count as text.
        seg(2, Some(1), 7.0, "\u{a0}"),
        seg(3, Some(2), 10.0, "Last"),
    ];
    let mark = |at_s| Bookmark {
        at_s,
        label: Some("Zebra \u{E000}2\u{E000}".into()),
    };
    m.bookmarks = [0.5, 4.0, 8.0, 99.0].map(mark).into();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let hits = reader(&lib)
        .search_generated(&[Mark], "zebra", false, None)
        .unwrap();
    let lines: Vec<_> = hits.iter().map(|hit| (hit.at_s, hit.segment_id)).collect();
    let expected = [(0.5, 1), (4.0, 1), (8.0, 1), (99.0, 3)];
    assert_eq!(lines, expected.map(|(at_s, id)| (Some(at_s), Some(id))));
    // What the user pasted is no voice.
    assert_eq!(hits[0].snippet, "**Zebra** \u{E000}2\u{E000}");
}

/// An edit that waits during a step goes before the next one.
#[test]
fn an_upgrade_lets_a_waiting_writer_in_between_its_steps() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v13(&lib);
    let (sent, turn) = std::sync::mpsc::channel();
    let writer = lib.clone();
    MEANWHILE.set(Some(Box::new(move || {
        let gate = writer.root().join(".lock-waiters");
        let turn = std::thread::spawn(move || {
            writer.write(|_| Ok(meta_value(&writer, schema::MEETINGS_BACKFILL)))
        });
        // The writer holds this lock while it waits for the library's.
        let gate = fs::File::open(gate).unwrap();
        while gate.try_lock().is_ok() {
            gate.unlock().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        // After this it looks for the library only every 50 ms.
        std::thread::sleep(Duration::from_millis(100));
        sent.send(turn).unwrap();
    })));
    Index::backfill_in_turns(&lib, 1).unwrap();
    let after = turn.recv().unwrap().join().unwrap().unwrap();
    assert_eq!(after, M1, "one of the two meetings was done");
    assert!(!pending(&lib).needs_meeting_backfill());
}

#[test]
fn a_voice_without_a_name_is_found_and_written_in_the_readers_language() {
    let (_tmp, lib) = setup();
    let mut m = with_enrichment(
        meetings().remove(0),
        "fake",
        None,
        None,
        false,
        "2026-11-10T12:00:00Z",
    );
    let mut mic = speaker(4, None, Assignment::None, 20.0, None);
    mic.track = "mic".into();
    m.speakers.push(mic);
    m.enrichment.as_mut().unwrap().summary = "{{S2}} asked {{S4}} and {{S1}} \u{E000}".into();
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let portuguese = VoiceWords {
        voice: "Voz {number}".into(),
        microphone: "Desconhecido (microfone)".into(),
    };
    let idx = reader(&lib).with_voice_words(portuguese);
    for words in [
        "Voz 2",
        "voix 2",
        "Voice 2",
        "Speaker 2",
        "Voz 4 (microfone)",
        "Voice 4 (mic)",
        "Voix 4 (micro)",
        "Desconhecido (microfone)",
        "Unknown (mic)",
        "asked Voz 2",
    ] {
        assert_eq!(found(&idx, words), [(Summary, None)], "{words}");
    }
    for words in [
        "Voz 1",
        "Voz 3",
        "Voz 4",
        "Voz 2 (microfone)",
        "voz",
        "Desconhecido",
    ] {
        assert!(found(&idx, words).is_empty(), "{words}");
    }
    let snippet = |idx: &Index| {
        let hits = idx
            .search_generated(&[Summary], "Voz 2", false, None)
            .unwrap();
        hits[0].snippet.clone()
    };
    assert_eq!(
        snippet(&idx),
        "**Voz 2** asked Desconhecido (microfone) and Ana Example \u{E000}"
    );
    assert_eq!(
        snippet(&reader(&lib)),
        "**Voice 2** asked Unknown (mic) and Ana Example \u{E000}"
    );
    // Forgotten, Ana is a voice without a name again.
    let mut writer = Index::open(lib.root()).unwrap();
    lib.write(|tx| writer.remove_person(tx, &pid(ANA))).unwrap();
    assert_eq!(found(&idx, "Voz 1"), [(Summary, None)]);
    assert!(found(&idx, "Ana").is_empty());
}

#[test]
fn uncorrected_overlapping_speech_is_no_persons_line() {
    let (_tmp, lib) = setup();
    let mut m = meetings().remove(0);
    // One run of Ana's: overlapping speech first, the longest line.
    m.segments[1].speaker = m.segments[0].speaker;
    m.segments[0].end = 4.0;
    let before = window_revision(&meeting_windows(&m));
    m.segments[0].speech_overlap = vec![[1.0, 4.0]];
    assert_eq!(
        window_revision(&meeting_windows(&m)),
        before,
        "summaries stay current"
    );
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    assert_eq!(
        keys(&idx.search(&person("ana example")).unwrap()),
        [(M1.to_owned(), 1)]
    );
    let hit = idx.search(&text("café")).unwrap().remove(0);
    assert_eq!(hit.speaker_name, crate::transcript::OVERLAP_LABEL);
    // The window is still hers, shown by a line that is.
    let window: String = idx
        .conn
        .query_row("SELECT id FROM windows WHERE person_id = ?1", [ANA], |r| {
            r.get(0)
        })
        .unwrap();
    let shown = idx.longest_segment(&window).unwrap().unwrap();
    assert_eq!(
        (shown.segment_id, shown.speaker_name.as_str()),
        (1, "Ana Example")
    );

    // Corrected, it is that person's.
    let line = crate::ops::segment_fingerprint(&m.segments[0]);
    m.utterance_people.push(crate::schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(CAIO),
        at: m.started_at,
        live_decision: None,
    });
    save(&lib, &m);
    assert_eq!(
        keys(&idx.search(&person(CAIO)).unwrap()),
        [(M1.to_owned(), 0)]
    );
}

/// Windows of two tracks that overlap in time, one with inverted times and
/// one whose stored end an older layout wrote before its start.
#[test]
fn windows_find_their_own_lines_without_an_index_on_them() {
    let (_tmp, lib) = setup();
    let mut m = meetings().remove(0);
    m.segments = (0..8)
        .map(|i| seg(i, Some(1 + i % 2), f64::from(i / 2), &format!("line {i}")))
        .collect();
    m.segments[7].end = 1.0;
    m.segments.push(seg(8, Some(3), 90.0, "inverted alone"));
    m.segments[8].end = 5.0;
    // The second line of one window starts after every end in it.
    m.segments.push(seg(9, Some(4), 100.0, "first of two"));
    m.segments.push(seg(10, Some(4), 110.0, "inverted second"));
    m.segments[10].end = 104.0;
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let check = || {
        let idx = reader(&lib);
        let mut expected: Vec<_> = meeting_windows(&m).into_iter().map(|w| w.text).collect();
        let pending = idx.pending_windows("none", Some(&m.id)).unwrap();
        let mut texts: Vec<_> = pending.into_iter().map(|w| w.text).collect();
        expected.sort();
        texts.sort();
        assert_eq!(texts, expected);
        for window in meeting_windows(&m) {
            let hit = idx.longest_segment(&window.id).unwrap().unwrap();
            assert!(window.segment_ids.contains(&hit.segment_id));
        }
    };
    check();
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    conn.execute("UPDATE windows SET end_s = 5.0 WHERE start_s = 90.0", [])
        .unwrap();
    check();
    let mut plan = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN SELECT u.text FROM windows w CROSS JOIN utterances u ON {}",
            super::super::search::WINDOW_LINES
        ))
        .unwrap();
    let plan: Vec<String> = plan
        .query_map([], |r| r.get(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        plan.iter().any(|step| step.contains("utterances_meeting")),
        "{plan:?}"
    );
    let used: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE name IN ('utterances_window', 'topics_topic', 'keywords', 'keywords_keyword')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(used, 0);
}

/// 0.6.0 to this layout: everything answers at once, and the meetings are
/// indexed again in steps that let the library go in between.
#[test]
fn layout_13_answers_while_its_meetings_are_indexed_in_steps() {
    let (_tmp, lib) = setup();
    let first = with_enrichment(
        with_notes(),
        "fake",
        None,
        None,
        false,
        "2026-11-10T12:00:00Z",
    );
    let mut second = meetings().remove(1);
    second.bookmarks = vec![Bookmark {
        at_s: 1.0,
        label: Some("Zebra date".into()),
    }];
    let mut m = first.clone();
    m.enrichment.as_mut().unwrap().summary = "{{S2}} spoke".into();
    lib.write(|tx| {
        tx.save_meeting(&m)?;
        tx.save_meeting(&second)
    })
    .unwrap();
    rebuild(&lib);
    let expected = snapshot(&reader(&lib));
    downgrade_to_v13(&lib);

    // Held by another writer: the old rows answer, nothing is refused.
    lib.write(|_| {
        assert!(
            !Index::review_upgrade_pending(lib.root())?,
            "Review stays open"
        );
        let idx = reader(&lib);
        assert_eq!(idx.version, INDEX_SCHEMA_VERSION);
        assert_eq!(snapshot(&idx), expected);
        assert_eq!(found(&idx, "Voice 2"), [(Summary, None)]);
        assert!(found(&idx, "zebra").is_empty());
        assert!(idx.generated_incomplete()?);
        Ok(())
    })
    .unwrap();
    let nothing = lib.write(|tx| Index::backfill_meetings(tx, 0)).unwrap();
    assert_eq!(nothing, 0);
    Index::backfill_in_turns(&lib, 0).unwrap();
    let health = pending(&lib);
    assert!(health.is_current() && health.needs_meeting_backfill());
    assert_eq!(Index::repair_scope(&lib).unwrap().health.meetings.len(), 2);

    // The first meeting cannot be read; the step after it goes on.
    let path = lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_JSON);
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, b"{").unwrap();
    let step = || lib.write(|tx| Index::backfill_meetings(tx, 1)).unwrap();
    assert_eq!(step(), 0);
    assert_eq!(pending(&lib).meetings, BTreeSet::from([m.id.clone()]));
    assert_eq!(
        found(&reader(&lib), "Voice 2").len(),
        1,
        "it keeps its rows"
    );
    assert_eq!(Index::repair_scope(&lib).unwrap().health.meetings.len(), 2);
    // Interrupted here, another process starts after the first.
    assert_eq!(step(), 1);
    assert_eq!(found(&reader(&lib), "zebra"), [(Mark, Some(1.0))]);
    assert!(pending(&lib).needs_meeting_backfill());
    assert_eq!(step(), 0);
    assert!(!pending(&lib).needs_meeting_backfill());
    // The one that could not be read is still missing.
    assert!(reader(&lib).generated_incomplete().unwrap());

    fs::write(&path, bytes).unwrap();
    lib.write(Index::repair_pending).unwrap();
    assert!(!pending(&lib).needs_maintenance());
    assert_eq!(found(&reader(&lib), "zebra").len(), 5);
    assert_eq!(snapshot(&reader(&lib)), expected);

    assert!(!reader(&lib).generated_incomplete().unwrap());

    // The command line does it in one go, and a listed meeting only once.
    downgrade_to_v13(&lib);
    lib.write(|tx| tx.mark_meetings([&m.id])).unwrap();
    assert_eq!(lib.write(Index::repair_pending).unwrap().meetings, 2);
    assert!(!pending(&lib).needs_maintenance());
    assert_eq!(found(&reader(&lib), "zebra").len(), 5);
}
