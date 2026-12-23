//! Layout 20: overlapping speech, and windows without their own index.

use super::*;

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
    let mut writer = Index::open(lib.root()).unwrap();
    lib.write(|tx| {
        tx.save_meeting(&m)?;
        writer.upsert_meeting(tx, &m)
    })
    .unwrap();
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
