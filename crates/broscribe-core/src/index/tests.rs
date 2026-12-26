use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset};
use rusqlite::Connection;
use tempfile::TempDir;

use super::*;
use crate::render::speaker_label;
use crate::schema::{
    Assignment, LanguageSpan, Meeting, Participant, Person, Segment, Source, Speaker, Suggestion,
};
use crate::{Library, MeetingId, PersonId, SpeakerId};

mod meeting_rows;

const ANA: &str = "p-a1a1a1";
const BRUNO: &str = "p-b2b2b2";
const CAIO: &str = "p-c3c3c3";
const M1: &str = "m-000001";
const M2: &str = "m-000002";

fn ts(s: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(s).unwrap()
}

fn pid(s: &str) -> PersonId {
    PersonId::parse(s).unwrap()
}

fn mid(s: &str) -> MeetingId {
    MeetingId::parse(s).unwrap()
}

fn people() -> Vec<Person> {
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.emails.push("Ana@Example.com".into());
    ana.aliases.push("Aninha".into());
    let mut bruno = Person::new(pid(BRUNO), "Bruno Sample");
    bruno.is_self = true;
    bruno.emails.push("bruno@example.org".into());
    let caio = Person::new(pid(CAIO), "Caio Demo");
    vec![ana, bruno, caio]
}

fn speaker(
    n: u32,
    person: Option<&str>,
    assignment: Assignment,
    talk_s: f64,
    suggestion: Option<(&str, f32)>,
) -> Speaker {
    let mut s = Speaker::new(SpeakerId::new(n).unwrap(), "t0");
    s.person_id = person.map(pid);
    s.assignment = assignment;
    s.talk_s = talk_s;
    s.score = person.map(|_| 0.8);
    s.suggestion = suggestion.map(|(p, score)| Suggestion {
        person_id: pid(p),
        score,
    });
    s
}

fn seg(id: u32, speaker: Option<u32>, start: f64, text: &str) -> Segment {
    Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id,
        track: "t0".into(),
        speaker: speaker.map(|n| SpeakerId::new(n).unwrap()),
        start,
        end: start + 2.0,
        text: text.into(),
        words: Vec::new(),
    }
}

fn meetings() -> Vec<Meeting> {
    let mut m1 = Meeting::new(mid(M1), Source::Import, ts("2026-11-10T10:00:00-03:00"));
    m1.title = Some("Roadmap review".into());
    m1.duration_s = 600.0;
    m1.languages.push(LanguageSpan {
        lang: "pt".into(),
        from_s: 0.0,
        to_s: 600.0,
    });
    m1.tags.push("planning".into());
    m1.participants = vec![
        Participant {
            name: Some("Ana Example".into()),
            email: Some("ana@example.com".into()),
            person_id: Some(pid(ANA)),
            ..Default::default()
        },
        Participant {
            name: Some("Dora Guest".into()),
            email: Some("dora@example.net".into()),
            ..Default::default()
        },
    ];
    m1.speakers = vec![
        speaker(1, Some(ANA), Assignment::Confirmed, 120.0, None),
        speaker(2, None, Assignment::None, 90.0, Some((CAIO, 0.6))),
        speaker(3, Some(BRUNO), Assignment::Auto, 60.0, None),
    ];
    m1.segments = vec![
        seg(
            0,
            Some(1),
            1.0,
            "We should ship the café feature this week.",
        ),
        seg(1, Some(2), 4.0, "What about the budget?"),
        seg(2, Some(3), 7.0, "The budget is approved."),
        seg(3, None, 10.0, "Reunião começa agora."),
    ];

    let mut m2 = Meeting::new(mid(M2), Source::Recording, ts("2026-11-12T09:00:00Z"));
    m2.title = Some("Weekly sync".into());
    m2.duration_s = 300.0;
    m2.tags = vec!["Sync".into(), "decision".into()];
    m2.speakers = vec![
        speaker(1, Some(BRUNO), Assignment::Confirmed, 200.0, None),
        speaker(2, None, Assignment::Suggested, 30.0, Some((ANA, 0.55))),
    ];
    m2.segments = vec![
        seg(0, Some(1), 0.5, "The budget review is next week."),
        seg(1, Some(2), 3.0, r#"Ship it -- "now"* please."#),
    ];
    vec![m1, m2]
}

/// A library with an initially empty index, then unindexed people and meetings.
fn setup() -> (TempDir, Library) {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    lib.write(|tx| {
        for p in people() {
            tx.save_person(&p)?;
        }
        for m in meetings() {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
        }
        Ok(())
    })
    .unwrap();
    (tmp, lib)
}

/// Indexes meetings before people, so names arrive after the meetings.
fn index_incrementally(lib: &Library) -> Index {
    let mut idx = Index::open(lib.root()).unwrap();
    lib.write(|tx| {
        for m in meetings() {
            idx.upsert_meeting(tx, &m)?;
        }
        for p in people() {
            idx.upsert_person(tx, &p)?;
        }
        Ok(())
    })
    .unwrap();
    idx
}

fn rebuild(lib: &Library) -> RebuildReport {
    lib.write(|tx| Index::rebuild(tx)).unwrap()
}

fn reader(lib: &Library) -> Index {
    Index::open_readonly(lib.root()).unwrap()
}

#[test]
fn a_removed_meeting_leaves_its_place_among_the_largest_to_the_next() {
    let tmp = TempDir::new().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut folders = Vec::new();
    crate::ops::with_index(&lib, |tx, index| {
        for n in 0..12_u32 {
            let started = ts(&format!("2026-11-{:02}T10:00:00Z", n + 1));
            let meeting = Meeting::new(mid(&format!("m-0000{n:02}")), Source::Recording, started);
            let dir = tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)?;
            let dir = dir.strip_prefix(lib.root()).unwrap().to_owned();
            // A copy of the folder has the ID, but it is nobody's home.
            folders.push((dir.with_extension("copy"), 5000));
            folders.push((dir, u64::from(n)));
        }
        index.remove_meeting(tx, &mid("m-000011"))
    })
    .unwrap();
    let largest = reader(&lib).largest_meetings(&folders).unwrap();
    let largest: Vec<_> = largest
        .iter()
        .map(|meeting| (meeting.id.as_str().to_owned(), meeting.audio_bytes))
        .collect();
    let expected = (1..=10_u64).rev().map(|n| (format!("m-0000{n:02}"), n));
    assert!(largest.iter().cloned().eq(expected), "{largest:?}");
}

#[test]
fn catalog_pages_match_whole_folded_words_and_keep_stable_order() {
    let tmp = TempDir::new().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut first = Person::new(pid(ANA), "Míra Vale");
    first.aliases.push("São".into());
    first.emails.push("mira@example.test".into());
    let mut second = first.clone();
    second.id = pid(BRUNO);
    let mut partial = first.clone();
    partial.id = pid(CAIO);
    partial.aliases = vec!["Saola".into()];
    let [mut a, mut b]: [Meeting; 2] = meetings().try_into().unwrap();
    a.tags = vec![
        "Orbit Café".into(),
        "Orbit-Café follow-up".into(),
        "Orbital Cafe".into(),
    ];
    b.tags = vec!["orbit café".into()];
    crate::ops::with_index(&lib, |tx, index| {
        for person in [&second, &partial, &first] {
            tx.save_person(person)?;
            index.upsert_person(tx, person)?;
        }
        for meeting in [&a, &b] {
            tx.create_meeting_dir(meeting)?;
            tx.save_meeting(meeting)?;
            index.upsert_meeting(tx, meeting)?;
        }
        Ok(())
    })
    .unwrap();
    let index = reader(&lib);
    let people = index
        .search_people_page("SAO example míra", 1, None)
        .unwrap();
    assert_eq!(people.items[0].id, first.id);
    let after = people.next_cursor.as_ref();
    assert!(after.is_some());
    let next = index
        .search_people_page("example, sao mira", 1, after)
        .unwrap();
    assert_eq!(next.items[0].id, second.id);
    assert!(next.next_cursor.is_none());
    assert!(
        matches!(index.search_people_page("garden", 1, after), Err(error) if error.code() == CURSOR_MISMATCH)
    );
    assert!(
        index
            .search_people_page("mir example", 1, None)
            .unwrap()
            .items
            .is_empty()
    );
    // The last word can still be being typed; an earlier one stays whole.
    let typed = index.search_people_page("mira exam", 1, None).unwrap();
    assert_eq!(typed.items[0].id, first.id);
    let tags = |words| index.search_tags_page(words, 9, None).unwrap().items.len();
    assert_eq!((tags("orbi"), tags("cafe\u{301} orbit")), (3, 3));
    assert_eq!(tags(r#""orbit" orbit"#), 2);

    let tags = index.search_tags_page("ORBIT cafe", 1, None).unwrap();
    assert_eq!(tags.items, [("Orbit Café".into(), 2)]);
    let after_tag = tags.next_cursor.as_ref();
    assert!(after_tag.is_some());
    let next = index.search_tags_page("orbit cafe", 1, after_tag).unwrap();
    assert_eq!(next.items, [("Orbit-Café follow-up".into(), 1)]);
    assert!(next.next_cursor.is_none());
    assert!(
        index
            .search_tags_page("!", 1, None)
            .unwrap()
            .items
            .is_empty()
    );
    assert!(index.search_tags_page("orbit", 0, None).is_err());

    rebuild(&lib);
    assert!(matches!(
        index.search_people_page("SAO example míra", 1, after),
        Err(error) if error.code() == CURSOR_STALE
    ));
    assert!(matches!(
        index.search_tags_page("ORBIT cafe", 1, after_tag),
        Err(error) if error.code() == CURSOR_STALE
    ));
}

fn text(t: &str) -> SearchQuery {
    SearchQuery {
        text: Some(t.into()),
        ..Default::default()
    }
}

fn person(p: &str) -> SearchQuery {
    SearchQuery {
        person: Some(p.into()),
        ..Default::default()
    }
}

/// `(meeting, segment)` of each hit.
fn keys(hits: &[SearchHit]) -> Vec<(String, u32)> {
    hits.iter()
        .map(|h| (h.meeting_id.to_string(), h.segment_id))
        .collect()
}

fn meeting_keys(hits: &[MeetingHit]) -> Vec<String> {
    hits.iter().map(|h| h.meeting_id.to_string()).collect()
}

fn fts_integrity(idx: &Index) {
    idx.conn
        .execute(
            "INSERT INTO utterances_fts(utterances_fts) VALUES ('integrity-check')",
            [],
        )
        .unwrap();
}

#[derive(Debug, PartialEq)]
struct Snapshot {
    hits: Vec<Vec<SearchHit>>,
    meetings: Vec<Vec<MeetingHit>>,
    review: Vec<ReviewItem>,
    people: Vec<PersonSummary>,
    ids: Vec<MeetingId>,
}

fn snapshot(idx: &Index) -> Snapshot {
    let queries = [
        text("budget"),
        text("ship"),
        person("ana example"),
        person("aninha"),
        SearchQuery {
            tag: Some("planning".into()),
            ..Default::default()
        },
        SearchQuery::default(),
        SearchQuery {
            text: Some("budget".into()),
            limit: Some(1),
            ..Default::default()
        },
    ];
    let meeting_queries = [
        text("ana"),
        text("sync"),
        person("bruno sample"),
        SearchQuery::default(),
    ];
    Snapshot {
        hits: queries.iter().map(|q| idx.search(q).unwrap()).collect(),
        meetings: meeting_queries
            .iter()
            .map(|q| idx.search_meetings(q).unwrap())
            .collect(),
        review: idx.review_queue(None).unwrap(),
        people: idx.list_people().unwrap(),
        ids: idx.meeting_ids().unwrap(),
    }
}

#[test]
fn rebuild_from_files_equals_incremental_state() {
    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    fts_integrity(&idx);
    let incremental = snapshot(&idx);
    assert_eq!(incremental.hits[0].len(), 3);
    assert_eq!(incremental.ids, vec![mid(M2), mid(M1)]);
    drop(idx);

    // Over the existing database (rows cleared in place).
    let report = rebuild(&lib);
    assert_eq!(
        (report.meetings, report.people, report.utterances),
        (2, 3, 6)
    );
    assert!(report.skipped.is_empty());
    assert_eq!(snapshot(&reader(&lib)), incremental);

    // Search displays the same names as meeting.md.
    let lookup = lib.people_lookup().unwrap();
    let all = reader(&lib).search(&SearchQuery::default()).unwrap();
    assert_eq!(all.len(), 6);
    for hit in &all {
        let m = lib.load_meeting(&hit.meeting_id).unwrap();
        assert_eq!(
            hit.display_speaker_name(),
            speaker_label(&m, hit.speaker_id, &lookup)
        );
    }
    let names: Vec<_> = all.iter().map(|h| h.speaker_name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Bruno Sample",
            "Speaker 2",
            "Ana Example",
            "Speaker 2",
            "Bruno Sample",
            "Unknown"
        ]
    );

    // From scratch, after `.index/` was deleted.
    fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
    assert_eq!(
        Index::open_readonly(lib.root()).err().map(|e| e.code()),
        Some("not_found")
    );
    rebuild(&lib);
    // FTS5 runs `integrity-check` as an INSERT, which a `query_only`
    // reader refuses, so check through a writable connection.
    fts_integrity(&Index::open(lib.root()).unwrap());
    assert_eq!(snapshot(&reader(&lib)), incremental);
}

#[test]
fn person_changes_and_removals_stay_consistent_with_rebuild() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    let mut ana = people().remove(0);
    ana.name = "Ana Renamed".into();
    lib.write(|tx| {
        tx.save_person(&ana)?;
        idx.upsert_person(tx, &ana)
    })
    .unwrap();
    let hits = idx.search(&person("ana renamed")).unwrap();
    assert_eq!(keys(&hits), [(M1.to_owned(), 0)]);
    assert_eq!(hits[0].speaker_name, "Ana Renamed");
    assert_eq!(
        meeting_keys(&idx.search_meetings(&text("renamed")).unwrap()),
        [M1]
    );

    // Removing a meeting and indexing it again keeps the FTS consistent.
    lib.write(|tx| {
        assert!(idx.remove_meeting(tx, &mid(M1))?);
        assert!(!idx.remove_meeting(tx, &mid(M1))?);
        Ok(())
    })
    .unwrap();
    fts_integrity(&idx);
    assert!(idx.search(&text("café")).unwrap().is_empty());
    assert_eq!(idx.meeting_ids().unwrap(), vec![mid(M2)]);
    let m1 = lib.load_meeting(&mid(M1)).unwrap();
    lib.write(|tx| idx.upsert_meeting(tx, &m1)).unwrap();
    fts_integrity(&idx);
    assert_eq!(idx.search(&text("café")).unwrap().len(), 1);

    let incremental = snapshot(&idx);
    rebuild(&lib);
    assert_eq!(snapshot(&reader(&lib)), incremental);

    // A removed person's speakers fall back to "Voice N".
    lib.write(|tx| {
        tx.delete_person_dir_listed(&pid(CAIO), &[])?;
        assert!(idx.remove_person(tx, &pid(CAIO))?);
        tx.delete_person_dir_listed(&pid(BRUNO), &[])?;
        assert!(idx.remove_person(tx, &pid(BRUNO))?);
        Ok(())
    })
    .unwrap();
    let hits = idx
        .search(&SearchQuery {
            meeting: Some(mid(M2)),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits[0].speaker_name, "Speaker 1");
    assert_eq!(hits[0].display_speaker_name(), "Voice 1");
    assert!(idx.search_meetings(&text("bruno")).unwrap().is_empty());
    let incremental = snapshot(&idx);
    rebuild(&lib);
    assert_eq!(snapshot(&reader(&lib)), incremental);
}

#[test]
fn person_filter_by_id_name_alias_and_email() {
    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    for who in ["ANA EXAMPLE", " ana@example.COM ", "aninha", ANA] {
        assert_eq!(
            keys(&idx.search(&person(who)).unwrap()),
            [(M1.to_owned(), 0)],
            "{who}"
        );
    }
    assert!(idx.search(&person("nobody")).unwrap().is_empty());

    // Confirmed and auto speakers count; a suggestion does not.
    let bruno = idx.search(&person("Bruno Sample")).unwrap();
    assert_eq!(keys(&bruno), [(M2.to_owned(), 0), (M1.to_owned(), 2)]);
    let q = SearchQuery {
        text: Some("budget".into()),
        person: Some("bruno@example.org".into()),
        ..Default::default()
    };
    assert_eq!(idx.search(&q).unwrap().len(), 2);

    assert_eq!(
        meeting_keys(&idx.search_meetings(&person("Ana Example")).unwrap()),
        [M1]
    );
    assert_eq!(
        meeting_keys(&idx.search_meetings(&person("dora@example.net")).unwrap()),
        [M1]
    );
    assert_eq!(
        meeting_keys(&idx.search_meetings(&person(BRUNO)).unwrap()),
        [M2, M1]
    );
}

#[test]
fn fractional_search_dates_use_instants_for_bounds_order_and_cursors() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut idx = Index::open(lib.root()).unwrap();
    let mut fixture = meetings();
    fixture[0].started_at = ts("1970-01-01T01:01:40.100000001+01:00");
    fixture[1].started_at = ts("1969-12-31T23:01:40.100000002-01:00");
    lib.write(|tx| {
        for meeting in &fixture {
            tx.create_meeting_dir(meeting)?;
            tx.save_meeting(meeting)?;
            idx.upsert_meeting(tx, meeting)?;
        }
        Ok(())
    })
    .unwrap();

    check_fractional_search_dates(&idx);
    drop(idx);
    downgrade_to_v11(&lib);
    let legacy = Index::open_unmigrated(lib.root()).unwrap();
    assert_eq!(legacy.version, 11);
    check_fractional_search_dates(&legacy);
    drop(legacy);
    let upgraded = Index::open_readonly(lib.root()).unwrap();
    assert_eq!(upgraded.version, INDEX_SCHEMA_VERSION);
    check_fractional_search_dates(&upgraded);
}

fn check_fractional_search_dates(idx: &Index) {
    let cut = ts("1970-01-01T00:01:40.100000002Z");
    let since = SearchQuery {
        since: Some(cut),
        ..Default::default()
    };
    let until = SearchQuery {
        until: Some(cut),
        ..Default::default()
    };
    assert_eq!(meeting_keys(&idx.search_meetings(&since).unwrap()), [M2]);
    assert_eq!(meeting_keys(&idx.search_meetings(&until).unwrap()), [M1]);
    assert_eq!(idx.search(&since).unwrap().len(), 2);
    assert_eq!(idx.search(&until).unwrap().len(), 4);

    let q = SearchQuery {
        since: Some(ts("1970-01-01T00:01:40.100000001Z")),
        ..Default::default()
    };
    let first = idx
        .search_meetings_page(&q, &CursorRequest::first(1))
        .unwrap();
    assert_eq!(meeting_keys(&first.items), [M2]);
    let next = CursorRequest::after(first.next_cursor.unwrap(), 1);
    let second = idx.search_meetings_page(&q, &next).unwrap();
    assert_eq!(meeting_keys(&second.items), [M1]);
    assert_eq!(
        idx.search_meetings_page(&since, &next).unwrap_err().code(),
        CURSOR_MISMATCH
    );
}

#[test]
fn tag_and_date_filters() {
    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    let tag = |t: &str| SearchQuery {
        tag: Some(t.into()),
        ..Default::default()
    };
    let hits = idx.search(&tag("SYNC")).unwrap();
    assert_eq!(keys(&hits), [(M2.to_owned(), 0), (M2.to_owned(), 1)]);
    let meetings = idx.search_meetings(&tag("planning")).unwrap();
    assert_eq!(meeting_keys(&meetings), [M1]);
    assert_eq!(meetings[0].tags, ["planning"]);
    assert_eq!(
        idx.search_meetings(&tag("decision")).unwrap()[0].tags,
        ["decision", "Sync"]
    );
    assert!(idx.search(&tag("missing")).unwrap().is_empty());

    let cut = ts("2026-11-11T00:00:00Z");
    let since = SearchQuery {
        since: Some(cut),
        ..Default::default()
    };
    let until = SearchQuery {
        until: Some(cut),
        ..Default::default()
    };
    assert!(
        idx.search(&since)
            .unwrap()
            .iter()
            .all(|h| h.meeting_id == mid(M2))
    );
    assert_eq!(idx.search(&until).unwrap().len(), 4);
    assert_eq!(meeting_keys(&idx.search_meetings(&since).unwrap()), [M2]);
    assert_eq!(meeting_keys(&idx.search_meetings(&until).unwrap()), [M1]);
    // `since` is inclusive, `until` exclusive.
    let exact = SearchQuery {
        since: Some(ts("2026-11-12T09:00:00Z")),
        until: Some(ts("2026-11-12T09:00:01Z")),
        ..Default::default()
    };
    assert_eq!(meeting_keys(&idx.search_meetings(&exact).unwrap()), [M2]);

    let one = SearchQuery {
        meeting: Some(mid(M1)),
        limit: Some(2),
        ..Default::default()
    };
    assert_eq!(
        keys(&idx.search(&one).unwrap()),
        [(M1.to_owned(), 0), (M1.to_owned(), 1)]
    );
}

#[test]
fn search_ignores_diacritics_and_case() {
    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    let hits = idx.search(&text("CAFE")).unwrap();
    assert_eq!(keys(&hits), [(M1.to_owned(), 0)]);
    assert!(hits[0].snippet.contains("**café**"), "{}", hits[0].snippet);
    assert_eq!(hits[0].speaker_name, "Ana Example");
    assert_eq!(hits[0].meeting_title.as_deref(), Some("Roadmap review"));
    assert_eq!(hits[0].started_at, ts("2026-11-10T10:00:00-03:00"));

    let hits = idx.search(&text("reuniao COMECA")).unwrap();
    assert_eq!(keys(&hits), [(M1.to_owned(), 3)]);
    assert_eq!(hits[0].speaker_id, None);
    assert_eq!(hits[0].speaker_name, "Unknown");
    assert_eq!(idx.search(&text("café")).unwrap().len(), 1);
    assert_eq!(
        meeting_keys(&idx.search_meetings(&text("roadmap")).unwrap()),
        [M1]
    );
}

#[test]
fn fts_syntax_in_user_text_is_quoted() {
    assert_eq!(fts_query("budget"), Some(r#""budget""#.into()));
    assert_eq!(fts_query(r#"say "hi"#), Some(r#""say" AND """hi""#.into()));
    assert_eq!(fts_query("foo*"), Some(r#""foo*""#.into()));
    assert_eq!(fts_query("-ship"), Some(r#""-ship""#.into()));
    assert_eq!(
        fts_query("NOT OR AND"),
        Some(r#""NOT" AND "OR" AND "AND""#.into())
    );
    assert_eq!(fts_query(r#" - * " ( ) "#), None);

    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    assert_eq!(
        keys(&idx.search(&text(r#"ship -- "now"*"#)).unwrap()),
        [(M2.to_owned(), 1)]
    );
    assert_eq!(idx.search(&text(r#""now"#)).unwrap().len(), 1);
    // `-` is not negation, `OR`/`NOT` are terms, `*` is not a prefix.
    assert_eq!(idx.search(&text("-budget")).unwrap().len(), 3);
    assert!(idx.search(&text("budget OR approved")).unwrap().is_empty());
    assert!(idx.search(&text("NOT budget")).unwrap().is_empty());
    assert!(idx.search(&text("bud*")).unwrap().is_empty());
    for raw in [
        "*",
        "-",
        "\"",
        "title:budget",
        "(budget",
        "budget)",
        "^budget",
        "NEAR(a b)",
    ] {
        idx.search(&text(raw)).unwrap();
        idx.search_meetings(&text(raw)).unwrap();
    }
    assert!(idx.search(&text("*")).unwrap().is_empty());
    assert!(idx.search(&text("   ")).unwrap().is_empty());
}

#[test]
fn a_word_being_typed_also_matches_the_words_it_starts() {
    let tmp = TempDir::new().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut meeting = meetings().remove(0);
    meeting.segments = vec![
        seg(0, Some(1), 1.0, "The next budget opened last week."),
        seg(1, Some(1), 4.0, "The first cafés bud opened last week."),
    ];
    for id in 2..12 {
        let line = seg(id, Some(1), f64::from(id) * 4.0, "Nothing else to add.");
        meeting.segments.push(line);
    }
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        Index::rebuild(tx)
    })
    .unwrap();
    let idx = reader(&lib);
    let typed = |words: &str| SearchQuery {
        prefix: true,
        ..text(words)
    };
    let found = |query: &SearchQuery| -> Vec<u32> {
        let hits = idx.search(query).unwrap();
        hits.iter().map(|hit| hit.segment_id).collect()
    };
    // The word itself ranks before the longer words it starts.
    assert_eq!(found(&typed("bud")), [1, 0]);
    assert_eq!(found(&typed("opened budge ")), [0]);
    // An accent counts the same written as one character or as two.
    assert_eq!(found(&typed("caf\u{e9}")), [1]);
    assert_eq!(found(&typed("cafe\u{301}")), [1]);
    assert_eq!(found(&typed("ca\u{301}")), [] as [u32; 0]);
    // Nor do the marks that are letters of their own to Unicode.
    assert!(!search::open_word("\u{915}\u{93f}\u{924}"));
    assert!(search::open_word("\u{915}\u{93f}\u{924}\u{93e}\u{92c}"));
    // Too short, finished, quoted, or not the last word: the whole word only.
    for whole in [
        "bu",
        r#""budge""#,
        r#""the first caf"#,
        "budge*",
        "budge week",
        "budge budge",
    ] {
        assert_eq!(found(&typed(whole)), [] as [u32; 0], "{whole}");
    }
    // Nobody is typing: whole words, as always.
    assert_eq!(found(&text("bud")), [1]);
    assert_eq!(idx.search_meetings(&typed("roadm")).unwrap().len(), 1);
    assert!(idx.search_meetings(&text("roadm")).unwrap().is_empty());

    // A page's cursor belongs to the words it was read with.
    let first = idx
        .search_page(&typed("bud"), &CursorRequest::first(1))
        .unwrap();
    let after = CursorRequest::after(first.next_cursor.unwrap(), 1);
    let next = idx.search_page(&typed("bud"), &after).unwrap();
    assert_eq!(next.items[0].segment_id, 0);
    for other in [typed("budg"), text("bud")] {
        let error = idx.search_page(&other, &after).unwrap_err();
        assert_eq!(error.code(), CURSOR_MISMATCH);
    }
}

#[test]
fn the_matched_person_holds_the_whole_word_before_a_longer_one() {
    let tmp = TempDir::new().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut meeting = meetings().remove(0);
    meeting.participants = ["Tomas Silva", "Tom Reed"]
        .map(|name| Participant {
            name: Some(name.into()),
            ..Default::default()
        })
        .into();
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        Index::rebuild(tx)
    })
    .unwrap();
    let idx = reader(&lib);
    for (words, person) in [("tom", "Tom Reed"), ("toma", "Tomas Silva")] {
        let query = SearchQuery {
            prefix: true,
            ..text(words)
        };
        let page = idx.search_meetings_page(&query, &CursorRequest::first(5));
        for hits in [idx.search_meetings(&query).unwrap(), page.unwrap().items] {
            assert_eq!(hits[0].matched_person.as_deref(), Some(person), "{words}");
        }
    }
}

#[test]
fn reader_keeps_its_snapshot_across_rebuild() {
    let (_tmp, lib) = setup();
    drop(index_incrementally(&lib));
    let title = |idx: &Index| {
        idx.search_meetings(&SearchQuery {
            meeting: Some(mid(M1)),
            ..Default::default()
        })
        .unwrap()[0]
            .title
            .clone()
            .unwrap()
    };

    let old = reader(&lib);
    old.conn.execute_batch("BEGIN").unwrap();
    assert_eq!(title(&old), "Roadmap review");

    lib.write(|tx| {
        tx.update_meeting(&mid(M1), |m| {
            m.title = Some("Roadmap retro".into());
            Ok(())
        })?;
        Index::rebuild(tx)
    })
    .unwrap();

    // The open read transaction still sees the database before the rebuild.
    assert_eq!(title(&old), "Roadmap review");
    assert!(old.search_meetings(&text("retro")).unwrap().is_empty());
    // A fresh read sees the rebuilt data.
    let fresh = reader(&lib);
    assert_eq!(title(&fresh), "Roadmap retro");
    assert_eq!(fresh.search_meetings(&text("retro")).unwrap().len(), 1);
    old.conn.execute_batch("COMMIT").unwrap();
    assert_eq!(title(&old), "Roadmap retro");

    // Readers cannot write.
    let mut ro = reader(&lib);
    let err = lib
        .write(|tx| ro.upsert_person(tx, &people()[0]))
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Destructive corrupt-index retirement must refuse while any reader holds
    // the shared access lock, leaving files untouched, then succeed once closed.
    drop((old, fresh));
    let db_path = Index::path(lib.root());
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    let err = lib.write(|tx| Index::rebuild(tx)).unwrap_err();
    assert_eq!(err.code(), "library_busy");
    assert_eq!(
        fs::read(&db_path).unwrap(),
        vec![0u8; 4096],
        "corrupt DB must not be unlinked while a reader is open"
    );
    drop(ro);
    let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!((report.meetings, report.people), (2, 3));
    assert_eq!(title(&reader(&lib)), "Roadmap retro");
}

#[test]
fn review_queue_and_people() {
    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    let review = idx.review_queue(None).unwrap();
    let order: Vec<(String, String)> = review
        .iter()
        .map(|r| (r.meeting_id.to_string(), r.speaker_id.to_string()))
        .collect();
    assert_eq!(
        order,
        [
            (M1.to_owned(), "S2".to_owned()),
            (M2.to_owned(), "S2".to_owned()),
        ]
    );
    assert_eq!(review[0].assignment, Assignment::None);
    assert_eq!(review[0].suggested_person_id, Some(pid(CAIO)));
    assert_eq!(review[0].suggested_name.as_deref(), Some("Caio Demo"));
    assert_eq!(review[0].suggested_score, Some(0.6));
    assert_eq!(review[1].assignment, Assignment::Suggested);
    assert!(review.iter().all(|r| r.assignment != Assignment::Auto));
    assert_eq!(idx.review_queue(Some(1)).unwrap().len(), 1);

    let people = idx.list_people().unwrap();
    let summary: Vec<(&str, u32, f64)> = people
        .iter()
        .map(|p| (p.name.as_str(), p.meetings, p.talk_s))
        .collect();
    assert_eq!(
        summary,
        [
            ("Ana Example", 1, 120.0),
            ("Bruno Sample", 2, 260.0),
            ("Caio Demo", 0, 0.0)
        ]
    );
    assert_eq!(people[0].emails, ["Ana@Example.com"]);
    assert_eq!(people[0].aliases, ["Aninha"]);
    assert!(people[1].is_self);
}

#[test]
fn person_profiles_match_summaries_without_reading_speakers() {
    let (_tmp, lib) = setup();
    let idx = index_incrementally(&lib);
    let summaries = idx.list_people().unwrap();
    // Shadow speakers on this connection so an accidental aggregate fails.
    idx.conn
        .execute_batch("CREATE TEMP VIEW speakers AS SELECT 1")
        .unwrap();
    let profiles = idx.list_person_profiles().unwrap();
    assert_eq!(profiles.len(), summaries.len());
    for (profile, summary) in profiles.iter().zip(summaries) {
        assert_eq!(profile.id, summary.id);
        assert_eq!(profile.name, summary.name);
        assert_eq!(profile.is_self, summary.is_self);
        assert_eq!(profile.hue, summary.hue);
        assert_eq!(profile.aliases, summary.aliases);
        assert_eq!(profile.emails, summary.emails);
        assert_eq!(profile.company, summary.company);
        assert_eq!(profile.role, summary.role);
    }
}

#[test]
fn review_keeps_unresolved_identities_but_not_trusted_automatic_names() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    let mut person = lib.load_person(&pid(CAIO)).unwrap();
    person.needs_review = true;
    let mut meeting = lib.load_meeting(&mid(M1)).unwrap();
    meeting.speakers = vec![
        speaker(1, Some(ANA), Assignment::Confirmed, 90.0, None),
        speaker(2, Some(BRUNO), Assignment::Auto, 80.0, None),
        speaker(3, Some(CAIO), Assignment::Auto, 70.0, None),
        speaker(4, Some(CAIO), Assignment::Confirmed, 60.0, None),
        speaker(5, None, Assignment::Suggested, 50.0, Some((ANA, 0.999))),
        speaker(6, Some("p-d4d4d4"), Assignment::Auto, 40.0, None),
        speaker(7, None, Assignment::Auto, 30.0, None),
        speaker(8, Some("p-d4d4d4"), Assignment::Confirmed, 20.0, None),
        speaker(9, None, Assignment::None, 10.0, None),
    ];
    // Caption/roster naming can be automatic without a voice score.
    meeting.speakers[1].score = None;
    lib.write(|tx| {
        tx.save_person(&person)?;
        tx.save_meeting(&meeting)?;
        idx.upsert_person(tx, &person)?;
        idx.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let pending = |index: &Index| {
        let mut ids: Vec<_> = index
            .review_queue(None)
            .unwrap()
            .into_iter()
            .filter(|row| row.meeting_id == mid(M1))
            .map(|row| row.speaker_id.to_string())
            .collect();
        ids.sort();
        ids
    };
    let expected = ["S3", "S4", "S5", "S6", "S7", "S9"];
    assert_eq!(pending(&idx), expected);
    drop(idx);
    rebuild(&lib);
    let rebuilt = Index::open_readonly(lib.root()).unwrap();
    assert_eq!(pending(&rebuilt), expected);
}

#[test]
fn schema_version_mismatch_requires_rebuild() {
    let (_tmp, lib) = setup();
    drop(index_incrementally(&lib));
    {
        let conn = Connection::open(Index::path(lib.root())).unwrap();
        conn.execute(
            "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        conn.execute_batch("CREATE TABLE legacy(x)").unwrap();
    }
    assert_eq!(
        Index::open(lib.root()).err().map(|e| e.code()),
        Some("schema")
    );
    assert_eq!(
        Index::open_readonly(lib.root()).err().map(|e| e.code()),
        Some("schema")
    );

    let report = rebuild(&lib);
    assert_eq!(report.meetings, 2);
    let idx = reader(&lib);
    let legacy: i64 = idx
        .conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(legacy, 0);
    assert_eq!(idx.search(&text("budget")).unwrap().len(), 3);
    Index::open(lib.root()).unwrap();
}

fn downgrade_to_v9(lib: &Library) {
    downgrade_to_v11(lib);
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    conn.execute_batch(
        "DROP INDEX IF EXISTS speakers_dismissed;
         ALTER TABLE speakers DROP COLUMN review_evidence;
         ALTER TABLE speakers DROP COLUMN check_evidence;
         ALTER TABLE meetings DROP COLUMN has_live_review;
         ALTER TABLE meetings DROP COLUMN has_live_naming;
         ALTER TABLE meetings DROP COLUMN review_audio;
         ALTER TABLE meetings DROP COLUMN provisional_session_id;
         UPDATE meta SET value = '9' WHERE key = 'schema_version';",
    )
    .unwrap();
}

fn downgrade_to_v11(lib: &Library) {
    downgrade_to_v13(lib);
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    conn.execute_batch(
        "DROP INDEX meetings_started;
         DROP INDEX IF EXISTS meetings_status_started;
         ALTER TABLE meetings DROP COLUMN started_unix;
         ALTER TABLE meetings ADD COLUMN started_unix INTEGER NOT NULL DEFAULT 0;
         UPDATE meetings SET started_unix = unixepoch(substr(started_at, 1, 19) || substr(started_at, -6));
         CREATE INDEX meetings_started ON meetings(started_unix);
         UPDATE meta SET value = '11' WHERE key = 'schema_version';",
    )
    .unwrap();
}

/// A person's hue lives in their file: a rebuild and an incremental
/// update index the same one, whatever hue the caller's struct holds.
#[test]
fn hues_come_from_the_files_and_survive_a_rebuild() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    let stored: BTreeMap<PersonId, u8> = lib
        .list_people()
        .unwrap()
        .into_iter()
        .map(|p| (p.id.clone(), p.hue.expect("saved people store a hue")))
        .collect();
    let hues = |idx: &Index| -> BTreeMap<PersonId, u8> {
        idx.list_people()
            .unwrap()
            .into_iter()
            .map(|p| (p.id, p.hue))
            .collect()
    };
    assert_eq!(hues(&idx), stored);
    rebuild(&lib);
    assert_eq!(hues(&reader(&lib)), stored);
    // A caller passing a different hue changes neither the file nor the index.
    let mut ana = people().remove(0);
    ana.hue = Some(stored[&ana.id] % crate::schema::PERSON_HUES + 1);
    lib.write(|tx| {
        tx.save_person(&ana)?;
        idx.upsert_person(tx, &ana)
    })
    .unwrap();
    assert_eq!(hues(&idx), stored);
}

fn meta_value(lib: &Library, key: &str) -> String {
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .unwrap()
}

fn with_enrichment(
    mut m: Meeting,
    provider: &str,
    requested: Option<&str>,
    model: Option<&str>,
    reported: bool,
    at: &str,
) -> Meeting {
    m.enrichment = Some(
        serde_json::from_value(serde_json::json!({
            "provider": provider,
            "model": model,
            "requested_model": requested,
            "model_reported": reported,
            "created_at": at,
            "summary": "Synthetic summary.",
        }))
        .unwrap(),
    );
    m
}

#[test]
fn writer_upgrades_version_9_keeping_the_completeness_mark() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v9(&lib);
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute("UPDATE meta SET value = '0' WHERE key = 'complete'", [])
        .unwrap();
    Index::open(lib.root()).unwrap();
    assert_eq!(
        meta_value(&lib, "schema_version"),
        INDEX_SCHEMA_VERSION.to_string()
    );
    assert_eq!(meta_value(&lib, "complete"), "0");
    assert_eq!(
        Index::open_readonly(lib.root()).err().map(|e| e.code()),
        Some("not_found"),
        "still incomplete"
    );

    // Older versions still need a rebuild.
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute(
            "UPDATE meta SET value = '8' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    for err in [
        Index::open(lib.root()).err(),
        Index::open_readonly(lib.root()).err(),
    ] {
        assert_eq!(err.map(|e| e.code()), Some("schema"));
    }
}

#[test]
fn read_only_version_9_and_12_indexes_are_read_as_they_are() {
    for (version, downgrade) in [(9, downgrade_to_v9 as fn(&Library)), (12, downgrade_to_v12)] {
        let (_tmp, lib) = setup();
        rebuild(&lib);
        downgrade(&lib);
        let db = Index::path(lib.root());
        let set_ro = |path: &Path, ro: bool| {
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_readonly(ro);
            fs::set_permissions(path, perms).unwrap();
        };
        set_ro(&db, true);
        if fs::OpenOptions::new().write(true).open(&db).is_ok() {
            // Running as root: file modes do not stop writes.
            set_ro(&db, false);
            return;
        }
        let idx = reader(&lib);
        assert_eq!(idx.version, version);
        // Read as it is, and reported as needing a rebuild.
        let health = Index::health(lib.root()).unwrap();
        assert!(health.rebuild);
        assert_eq!(health.database, IndexDatabase::Outdated);
        assert_eq!(idx.search(&text("budget")).unwrap().len(), 3);
        assert_eq!(idx.search_meetings(&text("roadmap")).unwrap().len(), 1);
        assert_eq!(idx.pending_windows("none", None).unwrap().len(), 6);
        assert!(idx.generated_incomplete().unwrap());
        drop(idx);
        // SQLite gives the `-wal`/`-shm` files it created the database's mode.
        set_ro(&db, false);
        for suffix in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{suffix}", db.display()));
            if side.exists() {
                set_ro(&side, false);
            }
        }
        assert_eq!(meta_value(&lib, "schema_version"), version.to_string());
    }
}

#[test]
fn resolved_models_newest_reported_per_request() {
    let (_tmp, lib) = setup();
    let mut ms = meetings();
    let at = |n: u32| ts(&format!("2026-11-0{n}T10:00:00-03:00"));
    let extra = [
        Meeting::new(mid("m-000003"), Source::Import, at(3)),
        Meeting::new(mid("m-000004"), Source::Import, at(4)),
        Meeting::new(mid("m-000005"), Source::Import, at(5)),
    ];
    let [m3, m4, m5] = extra;
    let enriched = vec![
        // Newest default resolution: 12:00Z (its text sorts first).
        with_enrichment(
            ms.remove(0),
            "claude-cli",
            None,
            Some("q-default-1"),
            true,
            "2026-11-15T09:00:00-03:00",
        ),
        // Older (11:30Z) despite the later-looking local time.
        with_enrichment(
            ms.remove(0),
            "claude-cli",
            None,
            Some("q-default-2"),
            true,
            "2026-11-15T13:30:00+02:00",
        ),
        // Newest, but only requested: ignored.
        with_enrichment(
            m3,
            "claude-cli",
            None,
            Some("alias-only"),
            false,
            "2026-11-16T10:00:00-03:00",
        ),
        with_enrichment(
            m4,
            "claude-cli",
            Some("opus"),
            Some("opus-q-5"),
            true,
            "2026-11-14T10:00:00-03:00",
        ),
        // Another provider.
        with_enrichment(
            m5,
            "other-cli",
            None,
            Some("other-1"),
            true,
            "2026-11-17T10:00:00-03:00",
        ),
    ];
    lib.write(|tx| {
        for m in &enriched {
            if ![M1, M2].contains(&m.id.as_str()) {
                tx.create_meeting_dir(m)?;
            }
            tx.save_meeting(m)?;
        }
        Ok(())
    })
    .unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    assert_eq!(
        idx.resolved_models("claude-cli").unwrap(),
        BTreeMap::from([
            (None, "q-default-1".to_owned()),
            (Some("opus".to_owned()), "opus-q-5".to_owned()),
        ])
    );
    assert_eq!(
        idx.resolved_models("other-cli").unwrap(),
        BTreeMap::from([(None, "other-1".to_owned())])
    );
    assert!(idx.resolved_models("absent-cli").unwrap().is_empty());
}

#[test]
fn rebuild_skips_unreadable_files() {
    let (_tmp, lib) = setup();
    let dir = lib.meeting_dir(&mid(M2)).unwrap();
    fs::write(dir.join(paths::MEETING_JSON), "{ not json").unwrap();
    let report = rebuild(&lib);
    assert_eq!(report.meetings, 1);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].path, dir.join(paths::MEETING_JSON));
    assert_eq!(reader(&lib).meeting_ids().unwrap(), vec![mid(M1)]);
}

#[test]
fn windows_are_indexed_and_pending_until_cached() {
    let (_tmp, lib) = setup();
    let report = rebuild(&lib);
    // M1: four speaker turns (1, 2, 3, unknown); M2: two.
    assert_eq!(report.windows, 6);
    assert_eq!(report.vectors_pruned, 0);
    let idx = reader(&lib);
    assert!(!idx.vectors_attached());
    assert!(!idx.has_vectors("m").unwrap());
    let pending = idx.pending_windows("m", None).unwrap();
    assert_eq!(pending.len(), 6);
    let m1 = lib.load_meeting(&mid(M1)).unwrap();
    let expected = meeting_windows(&m1);
    assert_eq!(
        idx.window_revision(&mid(M1)).unwrap(),
        Some(window_revision(&expected))
    );
    for w in &expected {
        assert!(pending.iter().any(|p| p.meeting_id == mid(M1)
            && p.text_sha256 == w.text_sha256
            && p.text == w.text));
    }
    assert_eq!(idx.pending_windows("m", Some(&mid(M2))).unwrap().len(), 2);
    drop(idx);

    // Cached texts are no longer pending for that model only.
    let mut cache = VectorCache::open(lib.root()).unwrap();
    lib.write(|tx| {
        cache.insert(
            tx,
            "m",
            &[
                (expected[0].text_sha256.clone(), vec![1.0, 0.0]),
                (expected[1].text_sha256.clone(), vec![0.0, 1.0]),
            ],
        )
    })
    .unwrap();
    let idx = reader(&lib);
    assert!(idx.vectors_attached());
    assert!(idx.has_vectors("m").unwrap());
    assert!(!idx.has_vectors("other").unwrap());
    assert_eq!(idx.pending_windows("m", None).unwrap().len(), 4);
    assert_eq!(idx.pending_windows("other", None).unwrap().len(), 6);

    // Semantic search: closest window first, scored by cosine; filters apply.
    let semantic = |v: Vec<f32>| SearchQuery {
        text: Some("anything".into()),
        mode: SearchMode::Semantic,
        query_vector: Some(QueryVector {
            model: "m".into(),
            vector: v,
        }),
        ..SearchQuery::default()
    };
    let hits = idx.search(&semantic(vec![0.1, 1.0])).unwrap();
    assert_eq!(keys(&hits), [(M1.to_owned(), 1), (M1.to_owned(), 0)]);
    assert!(hits[0].score.unwrap() > hits[1].score.unwrap());
    assert_eq!(hits[0].snippet, "What about the budget?");
    let other_meeting = SearchQuery {
        meeting: Some(mid(M2)),
        ..semantic(vec![0.1, 1.0])
    };
    assert!(idx.search(&other_meeting).unwrap().is_empty());
    let by_person = SearchQuery {
        person: Some(ANA.into()),
        ..semantic(vec![0.1, 1.0])
    };
    assert_eq!(keys(&idx.search(&by_person).unwrap()), [(M1.to_owned(), 0)]);
    // Another dimension matches nothing; no query vector is refused.
    assert!(
        idx.search(&semantic(vec![1.0, 0.0, 0.0]))
            .unwrap()
            .is_empty()
    );
    let err = idx
        .search(&SearchQuery {
            query_vector: None,
            ..semantic(Vec::new())
        })
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    drop(idx);

    // A rebuild keeps referenced vectors and prunes the others.
    lib.write(|tx| {
        let mut m = tx.library().load_meeting(&mid(M1))?;
        m.segments[0].text = "Different words now.".into();
        tx.save_meeting(&m)
    })
    .unwrap();
    assert_eq!(rebuild(&lib).vectors_pruned, 1);
    assert_eq!(
        VectorCache::open(lib.root()).unwrap().count(None).unwrap(),
        1
    );
}

#[test]
fn keyword_search_works_without_or_with_a_broken_vector_cache() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let expected = reader(&lib).search(&text("budget")).unwrap();
    assert_eq!(expected.len(), 3);

    fs::write(VectorCache::path(lib.root()), "not a database at all").unwrap();
    let idx = reader(&lib);
    assert!(!idx.vectors_attached());
    assert_eq!(idx.search(&text("budget")).unwrap(), expected);
    // Hybrid without vectors: the keyword ranking, one hit per window.
    let hybrid = idx
        .search(&SearchQuery {
            mode: SearchMode::Hybrid,
            ..text("budget")
        })
        .unwrap();
    assert_eq!(keys(&hybrid), keys(&expected));
    assert!(hybrid.iter().all(|h| h.score.is_some()));
    drop(idx);

    // A rebuild skips unreadable vector caches so the first embedding batch
    // selects the right page size; opening the cache directly replaces it.
    rebuild(&lib);
    assert_eq!(
        VectorCache::open(lib.root()).unwrap().count(None).unwrap(),
        0
    );
    assert!(reader(&lib).vectors_attached());
}

#[test]
fn app_and_source_filters() {
    let (_tmp, lib) = setup();
    lib.write(|tx| {
        for (id, app) in [(M1, "Zoom"), (M2, "Teams")] {
            let mut m = tx.library().load_meeting(&mid(id))?;
            m.app = Some(app.into());
            tx.save_meeting(&m)?;
        }
        Ok(())
    })
    .unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    assert_eq!(idx.meeting_apps().unwrap(), ["Teams", "Zoom"]);

    let all = idx.search_meetings(&SearchQuery::default()).unwrap();
    assert_eq!(meeting_keys(&all), [M2, M1]);
    assert_eq!(all[0].source, Source::Recording);
    assert_eq!(all[0].app.as_deref(), Some("Teams"));
    assert_eq!(all[1].source, Source::Import);

    let zoom = SearchQuery {
        app: Some(" zoom ".into()),
        ..SearchQuery::default()
    };
    assert_eq!(meeting_keys(&idx.search_meetings(&zoom).unwrap()), [M1]);
    let hits = idx.search(&zoom).unwrap();
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|h| h.meeting_id == mid(M1)));

    let recorded = SearchQuery {
        source: Some(Source::Recording),
        ..text("budget")
    };
    assert_eq!(keys(&idx.search(&recorded).unwrap()), [(M2.to_owned(), 0)]);
    let imported = SearchQuery {
        source: Some(Source::Import),
        ..SearchQuery::default()
    };
    assert_eq!(meeting_keys(&idx.search_meetings(&imported).unwrap()), [M1]);
}

#[test]
fn recreated_index_stays_incomplete_until_rebuild() {
    let (_tmp, lib) = setup();
    let index_dir = lib.root().join(paths::INDEX_DIR);
    fs::remove_dir_all(index_dir).unwrap();
    let mut index = Index::open(lib.root()).unwrap();
    let err = Index::open_readonly(lib.root()).err().unwrap();
    assert!(err.to_string().contains("run `broscribe index rebuild`"));
    lib.write(|tx| index.upsert_meeting(tx, &meetings()[0]))
        .unwrap();
    assert!(
        Index::open_readonly(lib.root()).is_err(),
        "partial writes must not clear incompleteness"
    );
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!(
        Index::open_readonly(lib.root())
            .unwrap()
            .meeting_ids()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn recreated_index_with_only_people_stays_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    lib.write(|tx| {
        for p in people() {
            tx.save_person(&p)?;
        }
        Ok(())
    })
    .unwrap();
    fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
    Index::open(lib.root()).unwrap();
    assert!(Index::open_readonly(lib.root()).is_err());
    // Without audio there is no name to look up, so disk use still answers.
    let largest = Index::largest_meetings_at(lib.root(), &[], &|_| false);
    assert_eq!(largest.unwrap(), []);
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert!(Index::open_readonly(lib.root()).is_ok());
}

#[test]
fn fresh_empty_library_index_is_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    Index::open(lib.root()).unwrap();
    assert!(
        Index::open_readonly(lib.root())
            .unwrap()
            .meeting_ids()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn first_library_write_initializes_index_before_meeting_is_saved() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let meeting = meetings().remove(0);
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        Index::open(tx.root())?.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    assert_eq!(
        Index::open_readonly(lib.root())
            .unwrap()
            .meeting_ids()
            .unwrap(),
        vec![meeting.id],
    );
}

#[test]
fn first_write_after_index_deletion_still_requires_rebuild() {
    let (_tmp, lib) = setup();
    fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
    lib.write(|tx| Index::open(tx.root())?.upsert_meeting(tx, &meetings()[0]))
        .unwrap();
    assert!(Index::open_readonly(lib.root()).is_err());
    rebuild(&lib);
    assert_eq!(reader(&lib).meeting_ids().unwrap().len(), 2);
}

#[test]
fn line_corrections_drive_keyword_semantic_and_hybrid_person_filters() {
    let (_tmp, lib) = setup();
    // M1 segment 2 ("The budget is approved.", S3 auto-named Bruno) was Caio.
    lib.write(|tx| {
        let mut m = tx.library().load_meeting(&mid(M1))?;
        let f = crate::ops::segment_fingerprint(&m.segments[2]);
        m.utterance_people.push(crate::schema::UtterancePerson {
            track: f.track,
            start: f.start,
            end: f.end,
            text_sha256: f.text_sha256,
            person_id: pid(CAIO),
            at: ts("2026-11-15T10:00:00Z"),
            live_decision: None,
        });
        tx.save_meeting(&m)
    })
    .unwrap();
    rebuild(&lib);
    let m1 = lib.load_meeting(&mid(M1)).unwrap();
    let windows = meeting_windows(&m1);
    let mut cache = VectorCache::open(lib.root()).unwrap();
    let vectors: Vec<(String, Vec<f32>)> = windows
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let mut v = vec![0.0; windows.len()];
            v[i] = 1.0;
            (w.text_sha256.clone(), v)
        })
        .collect();
    lib.write(|tx| cache.insert(tx, "m", &vectors)).unwrap();
    let corrected = windows.iter().position(|w| w.segment_ids == [2]).unwrap();
    assert_eq!(windows[corrected].person_id, Some(pid(CAIO)));

    let query = |person: &str, mode: SearchMode| {
        let mut v = vec![0.0; windows.len()];
        v[corrected] = 1.0;
        SearchQuery {
            text: Some("budget".into()),
            person: Some(person.into()),
            mode,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: v,
            }),
            ..SearchQuery::default()
        }
    };
    let check = |idx: &Index| {
        for mode in [
            SearchMode::Keyword,
            SearchMode::Semantic,
            SearchMode::Hybrid,
        ] {
            let hits = idx.search(&query("caio demo", mode)).unwrap();
            assert_eq!(keys(&hits), [(M1.to_owned(), 2)], "{mode:?}");
            assert_eq!(hits[0].speaker_name, "Caio Demo");
            let bruno: Vec<_> = keys(&idx.search(&query("bruno sample", mode)).unwrap());
            assert!(!bruno.contains(&(M1.to_owned(), 2)), "{mode:?}: {bruno:?}");
        }
        let meetings = idx.search_meetings(&person("caio demo")).unwrap();
        assert_eq!(meeting_keys(&meetings), [M1]);
    };
    check(&reader(&lib));
    let before = snapshot(&reader(&lib));

    // Incremental writes and a rebuild agree.
    let mut idx = Index::open(lib.root()).unwrap();
    lib.write(|tx| idx.upsert_meeting(tx, &m1)).unwrap();
    drop(idx);
    check(&reader(&lib));
    assert_eq!(snapshot(&reader(&lib)), before);
    rebuild(&lib);
    check(&reader(&lib));
    assert_eq!(snapshot(&reader(&lib)), before);
}

fn pending(lib: &Library) -> IndexHealth {
    Index::health(lib.root()).unwrap()
}

#[test]
fn confirmed_index_repair_allows_completed_work_and_refuses_new_revisions() {
    let (_tmp, lib) = setup();
    let approved = lib.admit(|| Index::repair_scope(&lib)).unwrap();
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    crate::ops::with_index(&lib, |tx, index| {
        tx.save_meeting(&m1)?;
        index.upsert_meeting(tx, &m1)
    })
    .unwrap();
    assert!(approved.check(&Index::repair_scope(&lib).unwrap()).unwrap());

    m1.title = Some("Synthetic title after admission".into());
    lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    let error = approved
        .check(&Index::repair_scope(&lib).unwrap())
        .unwrap_err();
    assert_eq!(error.code(), crate::confirmation::CHANGED_CODE);
    assert_eq!(
        error.to_string(),
        "Meeting files changed since the preview."
    );
}

#[test]
fn canonical_saves_stay_pending_until_their_index_update() {
    let (_tmp, lib) = setup();
    // `setup` saved people and meetings without indexing them.
    let listed = pending(&lib);
    assert_eq!(listed.meetings, BTreeSet::from([mid(M1), mid(M2)]));
    assert_eq!(listed.people.len(), 3);
    assert!(!listed.rebuild);

    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!((report.meetings, report.people, report.removed), (2, 3, 0));
    assert!(report.skipped.is_empty() && report.rebuilt.is_none());
    assert!(pending(&lib).is_current());
    assert!(
        !lib.root()
            .join(paths::INDEX_DIR)
            .join(PENDING_REPAIR)
            .exists()
    );
    let repaired = snapshot(&reader(&lib));
    rebuild(&lib);
    assert_eq!(snapshot(&reader(&lib)), repaired);

    // A write whose index update never ran (it failed, or the process died
    // after the save) leaves the meeting listed; the stale row is detectable.
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    m1.title = Some("Quarterly forecast".into());
    let err = lib
        .write(|tx| -> Result<()> {
            tx.save_meeting(&m1)?;
            Err(Error::Internal("index update failed".into()))
        })
        .unwrap_err();
    assert_eq!(err.code(), "internal");
    assert_eq!(pending(&lib).meetings, BTreeSet::from([mid(M1)]));
    assert!(
        reader(&lib)
            .search_meetings(&text("forecast"))
            .unwrap()
            .is_empty()
    );
    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!(report.meetings, 1);
    assert!(pending(&lib).is_current());
    assert_eq!(
        meeting_keys(&reader(&lib).search_meetings(&text("forecast")).unwrap()),
        [M1]
    );

    // Saved and indexed in one write: nothing stays listed.
    m1.title = Some("Quarterly plan".into());
    let mut ana = people().remove(0);
    ana.name = "Ana Planner".into();
    lib.write(|tx| {
        tx.save_meeting(&m1)?;
        tx.save_person(&ana)?;
        let mut idx = Index::open(tx.root())?;
        idx.upsert_meeting(tx, &m1)?;
        idx.upsert_person(tx, &ana)
    })
    .unwrap();
    assert!(pending(&lib).is_current());

    // A save after a rebuild in the same write is listed again.
    lib.write(|tx| {
        Index::rebuild(tx)?;
        tx.save_meeting(&m1)
    })
    .unwrap();
    assert_eq!(pending(&lib).meetings, BTreeSet::from([mid(M1)]));
    lib.write(Index::repair_pending).unwrap();

    // A listed meeting whose folder is gone loses its rows.
    let m2 = lib.load_meeting(&mid(M2)).unwrap();
    let dir2 = lib.meeting_dir(&mid(M2)).unwrap();
    lib.write(|tx| tx.save_meeting(&m2)).unwrap();
    fs::remove_dir_all(&dir2).unwrap();
    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!(report.removed, 1);
    assert_eq!(reader(&lib).meeting_ids().unwrap(), vec![mid(M1)]);

    // An unreadable list asks for, and gets, a full rebuild.
    fs::write(lib.root().join(paths::INDEX_DIR).join(PENDING_REPAIR), b"{").unwrap();
    assert!(pending(&lib).rebuild);
    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!(report.rebuilt.map(|r| r.meetings), Some(1));
    assert!(pending(&lib).is_current());
}

/// A rebuild that cannot read a meeting or a person keeps them pending:
/// the person by its ID, the meeting folder as a full rebuild (nothing read
/// proves which meeting it holds). What it read answers searches, the index
/// is not current, and repairs while the files stay unreadable keep it so.
/// Once the files read again (restored as they were, with no write listing
/// them anew) the repair indexes them and the index is current.
#[test]
fn a_rebuild_keeps_what_it_could_not_read_pending_until_indexed() {
    let (_tmp, lib) = setup();
    let meeting_json = lib.meeting_dir(&mid(M2)).unwrap();
    let meeting_json = meeting_json.join(paths::MEETING_JSON);
    let person_md = lib.person_dir(&pid(CAIO)).join(paths::PERSON_MD);
    let saved_meeting = fs::read(&meeting_json).unwrap();
    let saved_person = fs::read(&person_md).unwrap();
    fs::write(&meeting_json, "{ not json").unwrap();
    fs::write(&person_md, "not a person").unwrap();
    // A deleted index (its list with it): only a rebuild repairs it.
    fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
    assert!(pending(&lib).rebuild);

    let mut expected = vec![meeting_json.clone(), person_md.clone()];
    expected.sort();
    for _ in 0..3 {
        let report = lib.write(Index::repair_pending).unwrap();
        let rebuilt = report.rebuilt.expect("a rebuild");
        assert_eq!((rebuilt.meetings, rebuilt.people), (1, 2));
        let mut skipped: Vec<PathBuf> = rebuilt.skipped.into_iter().map(|s| s.path).collect();
        skipped.sort();
        assert_eq!(skipped, expected);
        let health = pending(&lib);
        assert_eq!(health.database, IndexDatabase::Ready);
        assert!(health.rebuild && !health.is_current(), "{health:?}");
        assert!(health.meetings.is_empty());
        assert_eq!(health.people, BTreeSet::from([pid(CAIO)]));
        let idx = reader(&lib);
        assert_eq!(idx.meeting_ids().unwrap(), vec![mid(M1)]);
        assert_eq!(
            meeting_keys(&idx.search_meetings(&text("roadmap")).unwrap()),
            [M1]
        );
    }

    fs::write(&meeting_json, &saved_meeting).unwrap();
    fs::write(&person_md, &saved_person).unwrap();
    let report = lib.write(Index::repair_pending).unwrap();
    let rebuilt = report.rebuilt.unwrap();
    assert_eq!((rebuilt.meetings, rebuilt.people), (2, 3));
    assert!(rebuilt.skipped.is_empty());
    assert!(pending(&lib).is_current());
    let idx = reader(&lib);
    assert_eq!(idx.meeting_ids().unwrap(), vec![mid(M2), mid(M1)]);
    assert_eq!(
        meeting_keys(&idx.search_meetings(&text("weekly")).unwrap()),
        [M2]
    );
}

/// What a meeting folder holds decides, not its name: an unreadable
/// `meeting.json` that reads again holding another meeting ID than the one
/// its folder name ends with is indexed under the ID it holds, and only
/// then is the index current. A `person.md` holding another person than its
/// folder's is never indexed: it stays pending, not current, until fixed.
#[test]
fn a_skipped_file_is_indexed_by_the_identity_it_holds() {
    let (_tmp, lib) = setup();
    let meeting_json = lib.meeting_dir(&mid(M2)).unwrap();
    let meeting_json = meeting_json.join(paths::MEETING_JSON);
    let person_md = lib.person_dir(&pid(CAIO)).join(paths::PERSON_MD);
    let saved_person = fs::read(&person_md).unwrap();
    fs::write(&meeting_json, "{ not json").unwrap();
    fs::write(&person_md, "not a person").unwrap();
    fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();
    lib.write(Index::repair_pending).unwrap();
    assert!(pending(&lib).rebuild);

    // Readable again, with no write listing them: the meeting under an ID
    // its folder name does not end with, the person file holding Ana.
    const MOVED: &str = "m-0000b0";
    let mut moved = meetings().remove(1);
    moved.id = mid(MOVED);
    moved.title = Some("Relocated okapi sync".into());
    fs::write(&meeting_json, serde_json::to_vec(&moved).unwrap()).unwrap();
    let ana_md = fs::read(lib.person_dir(&pid(ANA)).join(paths::PERSON_MD)).unwrap();
    fs::write(&person_md, ana_md).unwrap();
    for _ in 0..2 {
        let report = lib.write(Index::repair_pending).unwrap();
        let skipped = match report.rebuilt {
            Some(rebuilt) => rebuilt.skipped,
            None => report.skipped,
        };
        assert_eq!(skipped.len(), 1);
        let health = pending(&lib);
        assert!(!health.rebuild && !health.is_current(), "{health:?}");
        assert!(health.meetings.is_empty());
        assert_eq!(health.people, BTreeSet::from([pid(CAIO)]));
        let idx = reader(&lib);
        assert_eq!(idx.meeting_ids().unwrap(), vec![mid(MOVED), mid(M1)]);
        assert_eq!(
            meeting_keys(&idx.search_meetings(&text("okapi")).unwrap()),
            [MOVED]
        );
    }

    fs::write(&person_md, &saved_person).unwrap();
    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!(report.people, 1);
    assert!(pending(&lib).is_current());
    assert_eq!(
        reader(&lib).meeting_ids().unwrap(),
        vec![mid(MOVED), mid(M1)]
    );
}

/// A rebuild interrupted after reading the files and before its commit
/// (a failing statement here; a crash rolls back the same way) has already
/// listed what it could not read: the previous rows keep answering and
/// nothing reads as current, though the database it rolled back to is
/// ready and the list was empty.
#[test]
fn a_rebuild_interrupted_before_its_commit_keeps_what_it_skipped_listed() {
    let (_tmp, lib) = setup();
    lib.write(Index::repair_pending).unwrap();
    assert!(pending(&lib).is_current());
    let meeting_json = lib.meeting_dir(&mid(M2)).unwrap();
    let meeting_json = meeting_json.join(paths::MEETING_JSON);
    let person_md = lib.person_dir(&pid(CAIO)).join(paths::PERSON_MD);
    let saved_meeting = fs::read(&meeting_json).unwrap();
    let saved_person = fs::read(&person_md).unwrap();
    fs::write(&meeting_json, "{ not json").unwrap();
    fs::write(&person_md, "not a person").unwrap();
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER interrupt BEFORE INSERT ON meta WHEN NEW.key = 'complete'
         BEGIN SELECT RAISE(ABORT, 'interrupted'); END",
    )
    .unwrap();

    // `broscribe index rebuild`.
    let err = lib.write(|tx| Index::rebuild(tx)).unwrap_err();
    assert_eq!(err.code(), "internal");
    let broken = |lib: &Library| {
        let health = pending(lib);
        assert_eq!(health.database, IndexDatabase::Ready);
        assert!(health.rebuild && !health.is_current(), "{health:?}");
        assert_eq!(health.people, BTreeSet::from([pid(CAIO)]));
    };
    broken(&lib);
    assert_eq!(reader(&lib).meeting_ids().unwrap(), vec![mid(M2), mid(M1)]);

    conn.execute_batch("DROP TRIGGER interrupt").unwrap();
    drop(conn);
    let report = lib.write(Index::repair_pending).unwrap();
    let rebuilt = report.rebuilt.unwrap();
    assert_eq!((rebuilt.meetings, rebuilt.skipped.len()), (1, 2));
    broken(&lib);
    assert_eq!(reader(&lib).meeting_ids().unwrap(), vec![mid(M1)]);

    fs::write(&meeting_json, &saved_meeting).unwrap();
    fs::write(&person_md, &saved_person).unwrap();
    let report = lib.write(Index::repair_pending).unwrap();
    assert!(report.rebuilt.is_some_and(|r| r.skipped.is_empty()));
    assert!(pending(&lib).is_current());
    assert_eq!(reader(&lib).meeting_ids().unwrap(), vec![mid(M2), mid(M1)]);
}

/// A repair by ID cannot reach a duplicate of another meeting's ID, nor an
/// unreadable folder (here one whose name ends with no ID): the rebuild
/// that skipped it keeps asking for a rebuild (each repair rebuilds and
/// skips it again) while what it read answers searches, until it is gone.
#[test]
fn a_rebuild_keeps_asking_for_itself_while_it_skips_a_meeting_folder() {
    let (_tmp, lib) = setup();
    lib.write(Index::repair_pending).unwrap();
    let dir1 = lib.meeting_dir(&mid(M1)).unwrap();
    let name = dir1.file_name().unwrap().to_str().unwrap().to_owned();
    let duplicate = fs::read(dir1.join(paths::MEETING_JSON)).unwrap();
    for (extra, json) in [
        (dir1.with_file_name(format!("{name} copy")), duplicate),
        (dir1.with_file_name("notes"), b"{ not json".to_vec()),
    ] {
        fs::create_dir(&extra).unwrap();
        fs::write(extra.join(paths::MEETING_JSON), json).unwrap();
        let check = |rebuilt: RebuildReport| {
            assert_eq!(rebuilt.meetings, 2);
            assert_eq!(rebuilt.skipped.len(), 1);
            assert_eq!(rebuilt.skipped[0].path, extra.join(paths::MEETING_JSON));
            let health = pending(&lib);
            assert_eq!(health.database, IndexDatabase::Ready);
            assert!(health.rebuild && !health.is_current(), "{health:?}");
            assert!(health.meetings.is_empty() && health.people.is_empty());
            assert_eq!(reader(&lib).meeting_ids().unwrap(), vec![mid(M2), mid(M1)]);
        };
        // `broscribe index rebuild`, then the repairs that follow.
        check(rebuild(&lib));
        for _ in 0..2 {
            let report = lib.write(Index::repair_pending).unwrap();
            check(report.rebuilt.expect("only a rebuild reads the folder"));
        }

        fs::remove_dir_all(&extra).unwrap();
        let report = lib.write(Index::repair_pending).unwrap();
        assert!(report.rebuilt.is_some_and(|r| r.skipped.is_empty()));
        assert!(pending(&lib).is_current());
    }
}

/// Every file and folder under `root`, sorted: what a read must leave as
/// it found it.
fn tree(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path.clone());
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

/// A library with nothing to index needs no database; once it holds
/// meetings or people, a deleted, recreated-incomplete or foreign-layout
/// database is never current, even with nothing listed as pending, and the
/// repair rebuilds it so search finds the meetings again. Reading the
/// verdict without a database creates nothing.
#[test]
fn health_needs_a_database_that_answers_searches() {
    let tmp = tempfile::tempdir().unwrap();
    let index_dir = tmp.path().join(paths::INDEX_DIR);
    // Creates the library's folders (`.index/` among them), no database.
    let lib = Library::open(tmp.path()).unwrap();
    let before = tree(tmp.path());
    let empty = pending(&lib);
    assert_eq!(empty.database, IndexDatabase::NotNeeded);
    assert!(empty.is_current(), "{empty:?}");
    assert_eq!(tree(tmp.path()), before, "the verdict creates nothing");
    assert!(!Index::path(tmp.path()).exists());
    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!(report, RepairReport::default());
    assert_eq!(pending(&lib).database, IndexDatabase::Ready);

    // People alone need an index too.
    fs::remove_dir_all(&index_dir).unwrap();
    lib.write(|tx| tx.save_person(&people()[0])).unwrap();
    fs::remove_dir_all(&index_dir).unwrap();
    assert_eq!(pending(&lib).database, IndexDatabase::Missing);
    assert!(!index_dir.exists());

    let (_tmp, lib) = setup();
    lib.write(Index::repair_pending).unwrap();
    let healthy = pending(&lib);
    assert_eq!(healthy.database, IndexDatabase::Ready);
    assert!(healthy.is_current(), "{healthy:?}");
    let index_dir = lib.root().join(paths::INDEX_DIR);
    let budget = |lib: &Library| reader(lib).search(&text("budget")).unwrap().len();
    assert_eq!(budget(&lib), 3);

    type Break = fn(&Library);
    let breaks: [(IndexDatabase, Break); 4] = [
        // Deleted: nothing lists the meetings any more.
        (IndexDatabase::Missing, |_| {}),
        // Recreated by any later write, before a rebuild.
        (IndexDatabase::Incomplete, |lib| {
            lib.write(|_| Ok(())).unwrap();
        }),
        // Recreated without a schema.
        (IndexDatabase::Incomplete, |lib| {
            Connection::open(Index::path(lib.root()))
                .unwrap()
                .execute_batch("PRAGMA user_version = 1")
                .unwrap();
        }),
        // Another version's layout.
        (IndexDatabase::Incompatible, |lib| {
            lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
            Connection::open(Index::path(lib.root()))
                .unwrap()
                .execute(
                    "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                    [],
                )
                .unwrap();
        }),
    ];
    for (state, make) in breaks {
        fs::remove_dir_all(&index_dir).unwrap();
        fs::create_dir(&index_dir).unwrap();
        make(&lib);
        let before = tree(lib.root());
        let broken = pending(&lib);
        assert_eq!(broken.database, state);
        assert!(broken.rebuild && !broken.is_current(), "{broken:?}");
        assert!(broken.meetings.is_empty() && broken.people.is_empty());
        if state == IndexDatabase::Missing {
            assert_eq!(tree(lib.root()), before, "the verdict creates nothing");
            assert!(!Index::path(lib.root()).exists());
        }
        assert!(Index::open_readonly(lib.root()).is_err());

        let report = lib.write(Index::repair_pending).unwrap();
        assert_eq!(report.rebuilt.map(|r| (r.meetings, r.people)), Some((2, 3)));
        let repaired = pending(&lib);
        assert_eq!(repaired.database, IndexDatabase::Ready);
        assert!(repaired.is_current(), "{repaired:?}");
        assert_eq!(budget(&lib), 3);
    }
}

#[test]
fn multi_statement_reads_see_one_snapshot_while_a_writer_commits() {
    let (_tmp, lib) = setup();
    let mut writer = index_incrementally(&lib);
    let r = reader(&lib);
    let mut renamed = people().remove(0);
    renamed.name = "Ana Snapshot".into();
    let (before, during) = r
        .read_snapshot(|| {
            let before = r.list_people()?;
            lib.write(|tx| {
                tx.save_person(&renamed)?;
                writer.upsert_person(tx, &renamed)
            })?;
            Ok((before, r.list_people()?))
        })
        .unwrap();
    assert_eq!(before, during);
    assert!(
        r.list_people()
            .unwrap()
            .iter()
            .any(|p| p.name == "Ana Snapshot")
    );
}

/// The library watcher reports `broscribe.sqlite` and its `-wal` file as
/// index changes. A reader that checkpointed and deleted the WAL when it
/// closed would report a change of its own after every read.
#[test]
fn closing_a_reader_neither_checkpoints_nor_removes_the_wal() {
    let (_tmp, lib) = setup();
    // The writer closes last: it checkpoints and removes its WAL.
    drop(index_incrementally(&lib));
    let db_path = Index::path(lib.root());
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    let files = || {
        let mut v: Vec<(String, u64)> = fs::read_dir(lib.root().join(paths::INDEX_DIR))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    e.metadata().unwrap().len(),
                )
            })
            .collect();
        v.sort();
        (v, fs::read(&db_path).unwrap())
    };
    let read = || assert_eq!(reader(&lib).meeting_ids().unwrap().len(), 2);
    read();
    assert!(wal.exists(), "a closing reader must leave the WAL in place");
    let after_first = files();
    read();
    read();
    assert_eq!(files(), after_first);
}

#[test]
fn metadata_only_upserts_keep_the_transcript_rows() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    // Counts the utterance and window rows this connection writes.
    idx.conn
        .execute_batch(
            "CREATE TEMP TABLE transcript_writes(n INTEGER);
             CREATE TEMP TRIGGER utterance_writes AFTER INSERT ON main.utterances
             BEGIN INSERT INTO transcript_writes VALUES (1); END;
             CREATE TEMP TRIGGER window_writes AFTER INSERT ON main.windows
             BEGIN INSERT INTO transcript_writes VALUES (1); END;",
        )
        .unwrap();
    let writes = |idx: &Index| -> i64 {
        idx.conn
            .query_row("SELECT count(*) FROM temp.transcript_writes", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    let write = |idx: &mut Index, m: &Meeting| {
        lib.write(|tx| {
            tx.save_meeting(m)?;
            idx.upsert_meeting(tx, m)
        })
        .unwrap();
    };
    write(&mut idx, &m1);
    let before = writes(&idx);

    m1.title = Some("Roadmap retro".into());
    m1.tags.push("retro".into());
    write(&mut idx, &m1);
    assert_eq!(
        writes(&idx),
        before,
        "a title and tag change rewrites no transcript row"
    );
    assert_eq!(
        meeting_keys(&idx.search_meetings(&text("retro")).unwrap()),
        [M1]
    );
    assert_eq!(idx.search(&text("café")).unwrap().len(), 1);
    fts_integrity(&idx);

    m1.segments[0].text = "We should ship the tea feature this week.".into();
    write(&mut idx, &m1);
    assert!(
        writes(&idx) >= before + 4,
        "a text change rewrites the meeting's utterances"
    );
    assert!(idx.search(&text("café")).unwrap().is_empty());
    assert_eq!(idx.search(&text("tea")).unwrap().len(), 1);
    fts_integrity(&idx);

    let incremental = snapshot(&idx);
    drop(idx);
    rebuild(&lib);
    assert_eq!(snapshot(&reader(&lib)), incremental);
}

#[test]
fn search_formats_legacy_numbered_labels_without_renaming_people() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    let mut person = people().remove(0);
    person.name = "Speaker 2".into();
    lib.write(|tx| {
        tx.save_person(&person)?;
        idx.upsert_person(tx, &person)
    })
    .unwrap();
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute(
            "UPDATE speakers SET label = 'Speaker 2' WHERE meeting_id = ?1 AND speaker_id = 'S2'",
            [M1],
        )
        .unwrap();

    let unnamed = idx.search(&text("what about the budget")).unwrap();
    assert_eq!(unnamed[0].speaker_name, "Speaker 2");
    assert_eq!(unnamed[0].display_speaker_name(), "Voice 2");
    let named = idx.search(&text("café")).unwrap();
    assert_eq!(named[0].speaker_name, "Speaker 2");
    assert_eq!(named[0].display_speaker_name(), "Speaker 2");
}

#[test]
fn unnamed_mic_speakers_show_their_label_in_search_and_actions() {
    let (_tmp, lib) = setup();
    let mut m2 = meetings().remove(1);
    let mut mic = speaker(4, None, Assignment::None, 20.0, None);
    mic.track = "mic".into();
    m2.speakers.push(mic);
    m2.segments
        .push(seg(2, Some(4), 6.0, "Microphone check from the room."));
    let mut m2 = with_enrichment(m2, "claude-cli", None, None, false, "2026-11-15T10:00:00Z");
    m2.enrichment.as_mut().unwrap().actions = vec![
        serde_json::from_value(serde_json::json!({
            "id": "a1",
            "text": "Send the slides",
            "owner_speaker": SpeakerId::new(4).unwrap(),
        }))
        .unwrap(),
    ];
    let mut idx = Index::open(lib.root()).unwrap();
    let lookup = lib.people_lookup().unwrap();
    for (setup, label, machine, display) in [
        (None, "Unknown (mic)", "Unknown (mic)", "Voice 4 (mic)"),
        (Some("in_person"), "Voice 4", "Speaker 4", "Voice 4"),
    ] {
        m2.setup = setup.map(str::to_owned);
        lib.write(|tx| {
            tx.save_meeting(&m2)?;
            idx.upsert_meeting(tx, &m2)
        })
        .unwrap();
        assert_eq!(
            speaker_label(&m2, Some(SpeakerId::new(4).unwrap()), &lookup),
            label
        );
        for index in [&idx, &reader(&lib)] {
            let hits = index.search(&text("microphone")).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].speaker_name, machine);
            assert_eq!(hits[0].display_speaker_name(), display);
            let actions = index.list_actions(&ActionQuery::default()).unwrap();
            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0].owner.as_deref(), Some(label));
        }
    }
}

/// As 0.4.0 wrote it: the rows of 13, before its Review evidence.
fn downgrade_to_v12(lib: &Library) {
    downgrade_to_v13(lib);
    set_version(lib, 12);
}

fn set_version(lib: &Library, version: u32) {
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [version.to_string()],
        )
        .unwrap();
}

/// As 0.5.0 to 0.6.0 wrote it: no notes, and unnamed voices in English.
fn downgrade_to_v13(lib: &Library) {
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    conn.execute_batch(
        "ALTER TABLE people DROP COLUMN company;
         ALTER TABLE people DROP COLUMN role;
         CREATE INDEX IF NOT EXISTS utterances_window ON utterances(window_id);
         CREATE INDEX IF NOT EXISTS topics_topic ON topics(topic_fold);
         CREATE TABLE IF NOT EXISTS keywords(
             meeting_id TEXT NOT NULL, keyword TEXT NOT NULL, keyword_fold TEXT NOT NULL,
             UNIQUE(meeting_id, keyword_fold));
         CREATE INDEX IF NOT EXISTS keywords_keyword ON keywords(keyword_fold);
         DELETE FROM enrichment_fts WHERE kind IN ('note', 'bookmark', 'saved_note');
         DELETE FROM meeting_fts_rowids WHERE kind = 'note';
         UPDATE enrichment_fts SET text = replace(text, char(57344) || '2' || char(57344), 'Voice 2');
         UPDATE meta SET value = '13' WHERE key = 'schema_version';",
    )
    .unwrap();
}

#[test]
fn version_13_index_upgrades_to_14_and_backfills_without_full_rebuild_even_after_rollback() {
    let (_tmp, lib) = setup();
    lib.write(|tx| {
        let mut ana = tx.library().load_person(&pid(ANA))?;
        ana.company = Some("Éclair Systems".into());
        ana.role = Some("Ingénieur".into());
        tx.save_person(&ana)?;
        let mut caio = tx.library().load_person(&pid(CAIO))?;
        caio.company = Some("Beacon Works".into());
        tx.save_person(&caio)
    })
    .unwrap();
    rebuild(&lib);

    // Downgrade to v13: `database_state` stays Ready and `is_current()` stays true
    // so Today/Search never show a spurious repair banner, while `needs_maintenance()`
    // schedules the targeted backfill.
    downgrade_to_v13(&lib);
    let pre_open = pending(&lib);
    assert_eq!(pre_open.database, IndexDatabase::Ready);
    assert!(pre_open.is_current());
    assert!(pre_open.backfill_pending());
    assert!(pre_open.needs_maintenance());

    // First open upgrades 13 -> 14 atomically in SQLite with `people_crm_backfill = '1'`.
    let idx = reader(&lib);
    assert_eq!(idx.version, INDEX_SCHEMA_VERSION);
    drop(idx);
    assert_eq!(meta_value(&lib, schema::PEOPLE_CRM_BACKFILL), "1");
    assert!(!Index::review_upgrade_pending(lib.root()).unwrap());

    // Simulate one unreadable person.md during backfill: SQLite clears `people_crm_backfill`
    // only after `mark_pending` records CAIO durably so no skipped person is ever lost.
    let caio_md = lib.person_dir(&pid(CAIO)).join("person.md");
    let caio_bytes = std::fs::read(&caio_md).unwrap();
    std::fs::write(&caio_md, b"{ broken").unwrap();
    let admitted = Index::repair_scope(&lib).unwrap();
    let partial = lib.write(Index::repair_pending).unwrap();
    assert!(partial.rebuilt.is_none());
    assert_eq!(partial.skipped.len(), 1);
    assert_eq!(pending(&lib).people, BTreeSet::from([pid(CAIO)]));
    // The remaining profile was already covered by the admitted backfill.
    assert!(admitted.check(&Index::repair_scope(&lib).unwrap()).unwrap());

    std::fs::write(&caio_md, caio_bytes).unwrap();
    assert_eq!(
        admitted
            .check(&Index::repair_scope(&lib).unwrap())
            .unwrap_err()
            .code(),
        crate::confirmation::CHANGED_CODE
    );
    let second = lib.write(Index::repair_pending).unwrap();
    assert!(second.rebuilt.is_none());
    assert!(second.skipped.is_empty());
    assert!(!pending(&lib).needs_maintenance());

    let listed = reader(&lib).list_people().unwrap();
    let ana_row = listed.iter().find(|p| p.id == pid(ANA)).unwrap();
    let caio_row = listed.iter().find(|p| p.id == pid(CAIO)).unwrap();
    assert_eq!(ana_row.company.as_deref(), Some("Éclair Systems"));
    assert_eq!(ana_row.role.as_deref(), Some("Ingénieur"));
    assert_eq!(caio_row.company.as_deref(), Some("Beacon Works"));

    // Re-simulate a v13 layout (as rebuilt by a pre-14 build on an older client) and
    // re-upgrade via `Index::open`: backfill runs cleanly without a full rebuild.
    downgrade_to_v13(&lib);
    let idx = reader(&lib);
    assert_eq!(idx.version, INDEX_SCHEMA_VERSION);
    drop(idx);
    assert!(pending(&lib).is_current());
    assert!(pending(&lib).needs_maintenance());
    let after_reupgrade = lib.write(Index::repair_pending).unwrap();
    assert!(after_reupgrade.rebuilt.is_none());
    assert!(!pending(&lib).needs_maintenance());
    let ana_row = reader(&lib)
        .list_people()
        .unwrap()
        .into_iter()
        .find(|p| p.id == pid(ANA))
        .unwrap();
    assert_eq!(ana_row.company.as_deref(), Some("Éclair Systems"));
    assert_eq!(ana_row.role.as_deref(), Some("Ingénieur"));

    // Calling `Index::repair_pending` directly on an unmigrated v13 DB upgrades and backfills
    // in one pass before any reader opens it.
    downgrade_to_v13(&lib);
    let direct = lib.write(Index::repair_pending).unwrap();
    assert!(direct.rebuilt.is_none());
    assert!(!pending(&lib).needs_maintenance());

    // Setting `schema_version = '13'` while CRM columns already exist (idempotent guard)
    // still upgrades cleanly without duplicate-column errors.
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute(
            "UPDATE meta SET value = '13' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    assert_eq!(reader(&lib).version, INDEX_SCHEMA_VERSION);
    lib.write(Index::repair_pending).unwrap();
    assert!(!pending(&lib).needs_maintenance());
}

#[test]
fn reading_people_leaves_an_interrupted_rename_to_the_repair() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v13(&lib);
    let mut bruno = lib.load_person(&pid(BRUNO)).unwrap();
    bruno.name = "Zeferino Vale".into();
    lib.write(|tx| tx.save_person(&bruno)).unwrap();

    let (_, incomplete) = Index::read_people(&lib, || Ok(())).unwrap();
    assert!(incomplete);
    lib.write(Index::repair_pending).unwrap();
    let found = |name: &str| {
        let hits = reader(&lib).search_meetings(&text(name)).unwrap();
        meeting_keys(&hits).len()
    };
    let repaired = (found("Bruno"), found("Zeferino"));
    assert!(repaired.1 > 0);
    rebuild(&lib);
    assert_eq!(repaired, (found("Bruno"), found("Zeferino")));
}

#[test]
fn future_schema_version_ignores_review_upgrade_marker() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute_batch(
            "UPDATE meta SET value = '99' WHERE key = 'schema_version';
             INSERT OR REPLACE INTO meta(key, value) VALUES ('review_rebuild_required', '1');",
        )
        .unwrap();
    assert!(!Index::review_upgrade_pending(lib.root()).unwrap());
    Index::try_upgrade_review_evidence(&lib, || Ok(())).unwrap();
    assert_eq!(meta_value(&lib, "schema_version"), "99");
    assert_eq!(meta_value(&lib, "review_rebuild_required"), "1");
}

#[test]
fn repair_scope_handles_crm_backfill_narrowing_and_drift() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v9(&lib);
    let rebuild_scope = Index::repair_scope(&lib).unwrap();
    assert!(rebuild_scope.health.rebuild);

    // Narrowing from a full rebuild preview to CRM-backfill-only must be accepted.
    rebuild(&lib);
    downgrade_to_v13(&lib);
    let backfill_scope = Index::repair_scope(&lib).unwrap();
    assert!(backfill_scope.health.backfill_pending());
    assert_eq!(backfill_scope.backfill_people(), 3);
    assert!(rebuild_scope.check(&backfill_scope).unwrap());

    // Narrowing to clean succeeds; previewing clean before a new pending item catches new backfill.
    let (_tmp2, clean_lib) = setup();
    rebuild(&clean_lib);
    let mut ana = clean_lib.load_person(&pid(ANA)).unwrap();
    ana.name = "Ana Changed".into();
    clean_lib.write(|tx| tx.save_person(&ana)).unwrap();
    let meeting_only = Index::repair_scope(&clean_lib).unwrap();
    assert!(!meeting_only.health.backfill_pending());
    downgrade_to_v13(&clean_lib);
    let now_backfill = Index::repair_scope(&clean_lib).unwrap();
    assert!(matches!(
        meeting_only.check(&now_backfill),
        Err(Error::RepairPreviewChanged(
            crate::confirmation::RepairPreviewReason::UpgradeBackfillNeeded
        ))
    ));

    // Editing a person.md between backfill preview and confirmation fails closed.
    let mut edited = lib.load_person(&pid(ANA)).unwrap();
    edited.company = Some("Changed Mid-Preview".into());
    std::fs::write(
        lib.person_dir(&edited.id).join(paths::PERSON_MD),
        crate::render::render_person_md(&edited, "").unwrap(),
    )
    .unwrap();
    let after_edit = Index::repair_scope(&lib).unwrap();
    assert_eq!(backfill_scope.health.people, after_edit.health.people);
    assert!(matches!(
        backfill_scope.check(&after_edit),
        Err(Error::RepairPreviewChanged(
            crate::confirmation::RepairPreviewReason::PeopleChanged
        ))
    ));

    // Narrowing backfill -> clean succeeds once repair finishes.
    lib.write(Index::repair_pending).unwrap();
    let clean_after = Index::repair_scope(&lib).unwrap();
    assert!(backfill_scope.check(&clean_after).unwrap());
}

#[test]
fn people_read_leaves_interrupted_merge_for_a_real_writer() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v13(&lib);
    let receipt = lib.root().join(".pending-line-merge.json");
    let pending = br#"{"meeting":"m-abc123","original":"synthetic","writes":[]}"#;
    std::fs::write(&receipt, pending).unwrap();
    let (people, deferred) = Index::read_people(&lib, || Ok(())).unwrap();
    assert!(deferred);
    assert!(!people.is_empty());
    assert_eq!(std::fs::read(receipt).unwrap(), pending);
}

#[test]
fn read_only_version_13_index_reads_and_searches_people_without_crm() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    downgrade_to_v13(&lib);
    let mut conn =
        Connection::open_with_flags(Index::path(lib.root()), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    schema::register_has_text(&conn).unwrap();
    let version = migrate_if_writable(&mut conn, 13).unwrap();
    assert_eq!(version, 13);
    let has_text_val = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(has_text_val("SELECT has_text(NULL)"), 0);
    assert_eq!(
        conn.query_row("SELECT has_text(?1)", ["\u{00A0}\u{2003}\t \n"], |row| row
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
    assert_eq!(has_text_val("SELECT has_text('  hello  ')"), 1);
    let index = Index {
        conn,
        lib_root: lib.root().to_owned(),
        review_config: crate::config::Config::default(),
        voice_words: Some(VoiceWords::default()),
        read_only: true,
        vectors: Cell::new(Some(false)),
        missed: Cell::new(false),
        version,
        _access_lock: None,
    };
    let people = index.list_people().unwrap();
    assert!(!people.is_empty());
    assert!(
        people
            .iter()
            .all(|p| p.company.is_none() && p.role.is_none())
    );
    let hits = index.search_people_page("Ana", 10, None).unwrap();
    assert_eq!(hits.items.len(), 1);
    assert_eq!(hits.items[0].id, pid(ANA));
}

#[test]
fn search_people_page_matches_company_and_role_folded() {
    let (_tmp, lib) = setup();
    lib.write(|tx| {
        let mut ana = tx.library().load_person(&pid(ANA))?;
        ana.company = Some("Éclair Systems".into());
        ana.role = Some("Ingénieur".into());
        tx.save_person(&ana)
    })
    .unwrap();
    rebuild(&lib);

    let idx = reader(&lib);
    let by_company = idx.search_people_page("eclair", 10, None).unwrap();
    assert_eq!(by_company.items.len(), 1);
    assert_eq!(by_company.items[0].id, pid(ANA));

    let by_role = idx.search_people_page("ingenieur", 10, None).unwrap();
    assert_eq!(by_role.items.len(), 1);
    assert_eq!(by_role.items[0].id, pid(ANA));

    let cross_field = idx.search_people_page("ana eclair", 10, None).unwrap();
    assert_eq!(cross_field.items.len(), 1);
    assert_eq!(cross_field.items[0].id, pid(ANA));
}

mod layout_20;
mod paging;
mod relations;
mod templates;

#[test]
fn missing_summary_count_uses_meetings_date_boundaries_and_excludes_other_audio() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let first = ts("2026-11-10T13:00:00Z");
    let second = ts("2026-11-12T09:00:00Z");
    let index = reader(&lib);
    assert_eq!(index.count_meetings_without_summary().unwrap(), 2);
    assert_eq!(
        index
            .count_meetings_without_summary_between(first, second)
            .unwrap(),
        1
    );
    drop(index);

    downgrade_to_v11(&lib);
    let legacy = Index::open_unmigrated(lib.root()).unwrap();
    assert_eq!(
        legacy
            .count_meetings_without_summary_between(first, second)
            .unwrap(),
        1
    );
    drop(legacy);

    let mut import = lib.load_meeting(&mid(M1)).unwrap();
    import.import_kind = crate::schema::ImportKind::OtherAudio;
    lib.write(|tx| tx.save_meeting(&import)).unwrap();
    rebuild(&lib);
    let index = reader(&lib);
    assert_eq!(
        index
            .count_meetings_without_summary_between(first, second)
            .unwrap(),
        0
    );
    assert_eq!(index.count_meetings_without_summary().unwrap(), 1);
}

#[test]
fn whitespace_only_summaries_do_not_count_as_summaries() {
    let (_tmp, lib) = setup();
    let set_summary = |id: &MeetingId, summary: &str, stale: bool| {
        let mut m = lib.load_meeting(id).unwrap();
        m.enrichment = Some(crate::schema::Enrichment {
            provider: "ollama".into(),
            model: Some("test-model".into()),
            requested_model: None,
            model_reported: true,
            created_at: ts("2026-11-11T10:00:00Z"),
            revision: "rev-1".into(),
            attribution_revision: String::new(),
            instructions: None,
            template_id: None,
            template_name: None,
            line_people: BTreeMap::new(),
            stale,
            summary: summary.into(),
            topics: Vec::new(),
            keywords: Vec::new(),
            tags: Vec::new(),
            decisions: Vec::new(),
            actions: Vec::new(),
        });
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
    };
    // M1 has ASCII tab+newline; M2 has Unicode non-breaking space; neither has a summary.
    set_summary(&mid(M1), "\t\n ", false);
    set_summary(&mid(M2), "\u{00a0}\u{3000}", false);
    rebuild(&lib);

    let check = |index: &Index| {
        assert_eq!(index.count_meetings_without_summary().unwrap(), 2);
        let with = index
            .search_meetings(&SearchQuery {
                has_summary: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(
            with.is_empty(),
            "whitespace-only summaries must not match has_summary=true"
        );
        let without = index
            .search_meetings(&SearchQuery {
                has_summary: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(without.len(), 2);
        assert!(without.iter().all(|hit| !hit.row.has_summary));
    };
    check(&reader(&lib));

    // Legacy / unmigrated layout must agree too.
    downgrade_to_v11(&lib);
    let legacy = Index::open_unmigrated(lib.root()).unwrap();
    check(&legacy);
    drop(legacy);

    // Stale non-empty summary still counts as having a summary.
    set_summary(&mid(M1), "  Real summary text  ", true);
    rebuild(&lib);
    let index = reader(&lib);
    assert_eq!(index.count_meetings_without_summary().unwrap(), 1);
    let with = index
        .search_meetings(&SearchQuery {
            has_summary: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(with.len(), 1);
    assert_eq!(with[0].meeting_id, mid(M1));
    assert!(with[0].row.has_summary);
    let without = index
        .search_meetings(&SearchQuery {
            has_summary: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(without.len(), 1);
    assert_eq!(without[0].meeting_id, mid(M2));
    assert!(!without[0].row.has_summary);
}

#[test]
fn import_kind_backfills_legacy_rows_from_files_and_fences_drift() {
    use crate::schema::ImportKind;
    let (_tmp, lib) = setup();
    let mut m = lib.load_meeting(&mid(M1)).unwrap();
    m.import_kind = ImportKind::OtherAudio;
    m.enrichment = None;
    m.segments[0].words = vec![crate::schema::Word {
        text: "synthetic".into(),
        start: 1.0,
        end: 2.0,
    }];
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let at = Index::path(lib.root());
    let index = Index::open_unmigrated(lib.root()).unwrap();
    let expected = index.count_meetings_without_summary().unwrap();
    drop(index);
    Connection::open(&at)
        .unwrap()
        .execute_batch(
            "ALTER TABLE meetings DROP COLUMN import_kind;
         UPDATE meta SET value='15' WHERE key='schema_version';",
        )
        .unwrap();
    crate::library::reset_read_counters();
    let preview = Index::repair_scope(&lib).unwrap();
    assert!(preview.health.needs_meeting_backfill());
    assert!(preview.health.meetings.contains(&m.id));
    {
        let legacy = Index::open_unmigrated(lib.root()).unwrap();
        assert_eq!(legacy.count_meetings_without_summary().unwrap(), expected);
        let rows = legacy
            .search_meetings(&SearchQuery {
                meeting: Some(m.id.clone()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows[0].row.import_kind, ImportKind::OtherAudio);
        assert_eq!(
            crate::library::transcript_reads(),
            (0, 0),
            "the import kind needs no transcript"
        );
        let hits = legacy.search(&text("começa")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].display_speaker_name(), "");
    }
    let path = lib.meeting_dir(&m.id).unwrap().join(paths::MEETING_JSON);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"broken").unwrap();
    // A damaged import must not take down the Actions list on an old
    // index. Its kind falls back to the same default as the migration.
    assert_eq!(
        Index::open_unmigrated(lib.root())
            .unwrap()
            .count_meetings_without_summary()
            .unwrap(),
        expected + 1
    );
    let current = Index::repair_scope(&lib).unwrap();
    assert_eq!(
        preview.check(&current).unwrap_err().code(),
        crate::confirmation::CHANGED_CODE
    );
    let report = lib.write(Index::repair_pending).unwrap();
    assert!(report.rebuilt.is_none());
    assert!(!report.skipped.is_empty());
    assert!(pending(&lib).meetings.contains(&m.id));
    std::fs::write(&path, bytes).unwrap();
    lib.write(Index::repair_pending).unwrap();
    assert!(!pending(&lib).needs_maintenance());
    assert_eq!(
        Index::open_unmigrated(lib.root())
            .unwrap()
            .count_meetings_without_summary()
            .unwrap(),
        expected
    );
    Connection::open(&at)
        .unwrap()
        .execute_batch(
            "UPDATE meetings SET import_kind='meeting';
         UPDATE meta SET value='15' WHERE key='schema_version';",
        )
        .unwrap();
    crate::library::reset_read_counters();
    let report = lib.write(Index::repair_pending).unwrap();
    assert!(report.meetings > 0 && report.rebuilt.is_none());
    assert_eq!(crate::library::transcript_reads().1, 0);
    assert_eq!(
        Index::open_unmigrated(lib.root())
            .unwrap()
            .count_meetings_without_summary()
            .unwrap(),
        expected
    );
}

#[test]
fn v16_migration_creates_secondary_indexes_and_snapshot_attaches_vectors() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut m1 = Meeting::new(mid("m-000017"), Source::Import, ts("2026-06-01T10:00:00Z"));
    m1.segments
        .push(seg(1, Some(1), 0.0, "quarterly roadmap review"));
    m1.tags = vec!["roadmap".into()];
    let mut m2 = Meeting::new(mid("m-000018"), Source::Import, ts("2026-06-02T10:00:00Z"));
    m2.segments
        .push(seg(1, Some(1), 0.0, "design system tokens"));
    m2.tags = vec!["design".into()];
    lib.write(|tx| {
        tx.create_meeting_dir(&m1)?;
        tx.save_meeting(&m1)?;
        tx.create_meeting_dir(&m2)?;
        tx.save_meeting(&m2)
    })
    .unwrap();
    rebuild(&lib);

    // Simulate a pre-v17 database missing the new secondary indexes.
    let at = Index::path(lib.root());
    Connection::open(&at)
        .unwrap()
        .execute_batch(
            "DROP INDEX IF EXISTS meetings_source;
             DROP INDEX IF EXISTS meetings_status_started;
             DROP INDEX IF EXISTS speakers_assignment_talk;
             DROP INDEX IF EXISTS speakers_dismissed;
             DROP INDEX IF EXISTS enrichments_provider_model;
             DROP INDEX IF EXISTS manual_actions_status_created;
             DROP INDEX IF EXISTS manual_actions_owner;
             DROP INDEX IF EXISTS manual_actions_meeting;
             UPDATE meta SET value = '16' WHERE key = 'schema_version';",
        )
        .unwrap();

    let upgraded = Index::open(lib.root()).unwrap();
    assert_eq!(upgraded.version, INDEX_SCHEMA_VERSION);
    let idx_count: i64 = Connection::open(&at)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name IN (
                'meetings_source', 'meetings_status_started', 'speakers_assignment_talk',
                'speakers_dismissed', 'enrichments_provider_model',
                'manual_actions_status_created', 'manual_actions_owner', 'manual_actions_meeting'
             )",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 8);

    // Populate vectors and verify public `read_snapshot` attaches them before
    // opening the transaction, and that join-free vs filtered semantic search agree.
    let windows = reader(&lib).pending_windows("test-model", None).unwrap();
    assert_eq!(windows.len(), 2);
    let mut cache = VectorCache::open(lib.root()).unwrap();
    let entries: Vec<(String, Vec<f32>)> = windows
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let v = if i == 0 {
                vec![1.0, 0.0]
            } else {
                vec![0.0, 1.0]
            };
            (w.text_sha256.clone(), v)
        })
        .collect();
    lib.write(|tx| cache.insert(tx, "test-model", &entries))
        .unwrap();
    drop(cache);

    // Fresh read-only index calling `read_snapshot` directly must see vectors.
    let fresh = Index::open_readonly(lib.root()).unwrap();
    let pending_inside = fresh
        .read_snapshot(|| fresh.pending_windows("test-model", None))
        .unwrap();
    assert!(pending_inside.is_empty());

    let query_vec = QueryVector {
        model: "test-model".into(),
        vector: vec![1.0, 0.0],
    };
    let unfiltered = fresh
        .search(&SearchQuery {
            mode: SearchMode::Semantic,
            text: Some("roadmap".into()),
            query_vector: Some(query_vec.clone()),
            ..Default::default()
        })
        .unwrap();
    let filtered = fresh
        .search(&SearchQuery {
            mode: SearchMode::Semantic,
            text: Some("roadmap".into()),
            query_vector: Some(query_vec),
            since: Some(ts("2020-01-01T00:00:00Z")),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(unfiltered.len(), 2);
    assert_eq!(
        unfiltered
            .iter()
            .map(|h| (&h.meeting_id, h.segment_id))
            .collect::<Vec<_>>(),
        filtered
            .iter()
            .map(|h| (&h.meeting_id, h.segment_id))
            .collect::<Vec<_>>()
    );
}

#[test]
fn meeting_voices_cache_invalidates_on_revision_and_config_change() {
    use crate::config::Config;

    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let mut m = Meeting::new(mid("m-000019"), Source::Import, ts("2026-06-03T10:00:00Z"));
    m.processing.status = crate::schema::ProcessingStatus::Done;
    m.segments
        .push(seg(1, Some(1), 0.0, "speaker naming review test"));
    m.speakers
        .push(speaker(1, None, Assignment::None, 12.0, None));
    lib.write(|tx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)
    })
    .unwrap();
    rebuild(&lib);

    // 1. Default config (min_speech_s = 3.0) counts the 12 s speaker as unnamed.
    let q = SearchQuery {
        meeting: Some(m.id.clone()),
        ..Default::default()
    };
    let rows_default = reader(&lib).search_meetings(&q).unwrap();
    assert_eq!(rows_default[0].row.unnamed_voice_count, Some(1));

    // 2. Raising review min_speech_s above 12 s must invalidate the cache.
    let mut high_min = Config::default();
    high_min.set_review_min_speech_s(30.0).unwrap();
    let rows_high = reader(&lib)
        .with_review_config(&high_min)
        .search_meetings(&q)
        .unwrap();
    assert_eq!(rows_high[0].row.unnamed_voice_count, Some(0));

    // 3. Updating the meeting & index revision must invalidate the default-config cache.
    let p = Person::new(lib.new_person_id(), "Casey");
    m.speakers[0].person_id = Some(p.id.clone());
    m.speakers[0].assignment = Assignment::Confirmed;
    lib.write(|tx| {
        tx.save_person(&p)?;
        tx.save_meeting(&m)?;
        let mut idx = Index::open(tx.root())?;
        idx.upsert_person(tx, &p)?;
        idx.upsert_meeting(tx, &m)
    })
    .unwrap();
    let rows_after = reader(&lib).search_meetings(&q).unwrap();
    assert_eq!(rows_after[0].row.unnamed_voice_count, Some(0));
}

#[test]
fn bulk_rebuild_preserves_every_schema_index_and_matches_incremental_meetings_fts() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path()).unwrap();
    let p1 = Person::new(pid("p-000001"), "Zoe Example");
    let p2 = Person::new(pid("p-000002"), "Alex Example");
    let mut m = Meeting::new(mid("m-000020"), Source::Import, ts("2026-06-04T10:00:00Z"));
    m.title = Some("Architecture Sync".into());
    m.tags = vec!["Alpha".into(), "alpha".into(), "Beta".into()];
    m.participants.push(Participant {
        name: Some("Guest One".into()),
        email: Some("guest@example.com".into()),
        person_id: Some(p1.id.clone()),
        is_self: false,
        ..Participant::default()
    });
    m.speakers.push(speaker(
        1,
        Some(p2.id.as_str()),
        Assignment::Confirmed,
        20.0,
        None,
    ));
    m.segments
        .push(seg(1, Some(1), 0.0, "bulk rebuild parity check"));
    lib.write(|tx| {
        tx.save_person(&p1)?;
        tx.save_person(&p2)?;
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)
    })
    .unwrap();

    // Capture fresh schema index definitions from an empty Index::open.
    let fresh_tmp = tempfile::tempdir().unwrap();
    let fresh_lib = Library::open(fresh_tmp.path()).unwrap();
    let _fresh = Index::open(fresh_lib.root()).unwrap();
    let index_names = |path: &std::path::Path| -> Vec<(String, String)> {
        let conn = Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'index' AND sql IS NOT NULL
                 ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let expected_indexes = index_names(&Index::path(fresh_lib.root()));

    // Rebuild and verify every index matches fresh schema::create identically.
    rebuild(&lib);
    assert_eq!(index_names(&Index::path(lib.root())), expected_indexes);

    let read_fts = || -> (String, String, String) {
        let conn = Connection::open(Index::path(lib.root())).unwrap();
        conn.query_row(
            "SELECT title, tags, participants FROM meetings_fts WHERE meeting_id = ?1",
            [m.id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    let bulk_fts = read_fts();

    // Incremental upsert must produce the exact same meetings_fts row.
    lib.write(|tx| Index::open(tx.root())?.upsert_meeting(tx, &m))
        .unwrap();
    let incremental_fts = read_fts();
    assert_eq!(bulk_fts, incremental_fts);
}

#[test]
fn attribution_only_upsert_updates_in_place_without_rewriting_utterance_rowids() {
    let (_tmp, lib) = setup();
    rebuild(&lib);

    let read_rowids = || -> Vec<(i64, Option<String>)> {
        let conn = Connection::open(Index::path(lib.root())).unwrap();
        let mut stmt = conn
            .prepare("SELECT id, person_id FROM utterances WHERE meeting_id = ?1 ORDER BY id")
            .unwrap();
        stmt.query_map([M1], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let before = read_rowids();
    assert!(!before.is_empty());

    // Reassign speaker S1 to BRUNO without changing text or segment boundaries.
    let s1 = SpeakerId::new(1).unwrap();
    let mut m = lib.load_meeting(&mid(M1)).unwrap();
    let sp = m.speakers.iter_mut().find(|s| s.id == s1).unwrap();
    sp.person_id = Some(pid(BRUNO));
    sp.assignment = Assignment::Confirmed;
    lib.write(|tx| {
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();

    let after = read_rowids();
    assert_eq!(
        before.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        after.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        "attribution-only upsert must update rows in place and keep utterance rowids"
    );
    assert!(
        after.iter().any(|(_, p)| p.as_deref() == Some(BRUNO)),
        "utterances.person_id should reflect the reassigned speaker"
    );

    // Both person-filtered search and FTS text search stay consistent.
    let idx = reader(&lib);
    let hits = idx
        .search(&SearchQuery {
            person: Some(BRUNO.to_owned()),
            meeting: Some(mid(M1)),
            ..Default::default()
        })
        .unwrap();
    assert!(!hits.is_empty());
    assert!(!idx.search(&text("começa")).unwrap().is_empty());

    // A structural text change still rewrites utterances_fts.
    m.segments[0].text = "unique_structural_token_xyz".into();
    lib.write(|tx| {
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
    let idx = reader(&lib);
    assert_eq!(
        idx.search(&text("unique_structural_token_xyz"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn upsert_people_skips_fts_on_metadata_edit_and_refreshes_name_and_self_changes() {
    let (_tmp, lib) = setup();
    rebuild(&lib);

    let fts_rowid = || -> i64 {
        let conn = Connection::open(Index::path(lib.root())).unwrap();
        conn.query_row(
            "SELECT rowid FROM meetings_fts WHERE meeting_id = ?1",
            [M1],
            |r| r.get(0),
        )
        .unwrap()
    };

    // Editing non-display fields (company/role) must skip rewriting meetings_fts.
    let rowid_before = fts_rowid();
    let mut ana = lib.load_person(&pid(ANA)).unwrap();
    ana.company = Some("Updated Corp".into());
    lib.write(|tx| {
        tx.save_person(&ana)?;
        Index::open(tx.root())?.upsert_person(tx, &ana)
    })
    .unwrap();
    assert_eq!(fts_rowid(), rowid_before);

    // Renaming refreshes both meetings_fts and enrichment_fts.
    ana.name = "Anastasia Renamed".into();
    lib.write(|tx| {
        tx.save_person(&ana)?;
        Index::open(tx.root())?.upsert_person(tx, &ana)
    })
    .unwrap();
    let idx = reader(&lib);
    assert!(
        idx.search_meetings(&text("Anastasia"))
            .unwrap()
            .iter()
            .any(|m| m.meeting_id == mid(M1))
    );

    // Toggling `is_self` on a blank-named profile changes rendered enrichment
    // text ("Me" vs "Voice 1"), so `upsert_person` must refresh `enrichment_fts`.
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    m1.enrichment = Some(crate::schema::Enrichment {
        provider: "fake".into(),
        model: Some("fake".into()),
        requested_model: None,
        model_reported: true,
        created_at: ts("2026-11-10T12:00:00Z"),
        stale: false,
        revision: "rev-self".into(),
        attribution_revision: String::new(),
        line_people: Default::default(),
        summary: "{{S1}} led the review".into(),
        topics: Vec::new(),
        keywords: Vec::new(),
        tags: Vec::new(),
        decisions: vec![crate::schema::Decision {
            id: "d-self".into(),
            text: "{{S1}} approved".into(),
            at_s: 1.0,
            by_speaker: Some(SpeakerId::new(1).unwrap()),
            by_name: None,
        }],
        actions: Vec::new(),
        instructions: None,
        template_id: None,
        template_name: None,
    });
    ana.name.clear();
    ana.is_self = false;
    lib.write(|tx| {
        tx.save_person(&ana)?;
        tx.save_meeting(&m1)?;
        let mut idx = Index::open(tx.root())?;
        idx.upsert_person(tx, &ana)?;
        idx.upsert_meeting(tx, &m1)
    })
    .unwrap();
    let idx = reader(&lib);
    assert!(
        idx.list_decisions(&DecisionQuery {
            text: Some("Me approved".into()),
            ..Default::default()
        })
        .unwrap()
        .is_empty()
    );
    drop(idx);

    ana.is_self = true;
    lib.write(|tx| {
        tx.save_person(&ana)?;
        Index::open(tx.root())?.upsert_person(tx, &ana)
    })
    .unwrap();
    let idx = reader(&lib);
    assert_eq!(
        idx.list_decisions(&DecisionQuery {
            text: Some("Me approved".into()),
            ..Default::default()
        })
        .unwrap()
        .len(),
        1
    );
}

#[test]
fn numbered_mic_labels_find_their_voice_and_no_other() {
    let (_tmp, lib) = setup();
    let mut m_unnamed = lib.load_meeting(&mid(M1)).unwrap();
    // Leave S1 unnamed on mic so enrichment renders `Voice 1 (mic)`.
    let s1_id = SpeakerId::new(1).unwrap();
    let s1 = m_unnamed
        .speakers
        .iter_mut()
        .find(|s| s.id == s1_id)
        .unwrap();
    s1.track = "mic".into();
    s1.person_id = None;
    s1.assignment = Assignment::None;
    m_unnamed.enrichment = Some(crate::schema::Enrichment {
        provider: "fake".into(),
        model: Some("fake".into()),
        requested_model: None,
        model_reported: true,
        created_at: ts("2026-11-10T12:00:00Z"),
        stale: false,
        revision: "rev-1".into(),
        attribution_revision: String::new(),
        line_people: Default::default(),
        summary: "{{S1}} summarized".into(),
        topics: vec!["mic".into()],
        keywords: Vec::new(),
        tags: Vec::new(),
        decisions: vec![crate::schema::Decision {
            id: "d-mic".into(),
            text: "{{S1}} approved rollout".into(),
            at_s: 1.0,
            by_speaker: Some(s1_id),
            by_name: None,
        }],
        actions: vec![crate::schema::Action {
            id: "a-mic".into(),
            text: "{{S1}} ship patch".into(),
            owner_speaker: Some(s1_id),
            owner_name: None,
            original_owner: None,
            due_user_set: false,
            due: None,
            at_s: 2.0,
            status: crate::schema::ActionStatus::Open,
            status_source: Default::default(),
            status_updated_at: None,
            stale: false,
        }],
        instructions: None,
        template_id: None,
        template_name: None,
    });
    lib.write(|tx| tx.save_meeting(&m_unnamed)).unwrap();
    rebuild(&lib);

    let idx = reader(&lib);
    let decs = idx
        .list_decisions(&DecisionQuery {
            text: Some("Voice 1 (mic) rollout".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(decs.len(), 1);
    assert_eq!(decs[0].decision_id, "d-mic");

    let acts = idx
        .list_actions(&ActionQuery {
            text: Some("Voice 1 (mic) patch".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].action_id, "a-mic");

    // The last word can be being typed; one before a label is whole.
    for (words, prefix, found) in [
        ("Voice 1 (mic) rollo", true, 1),
        ("Voice 1 (mic) rollo", false, 0),
        ("rollo Voice 1 (mic)", true, 0),
    ] {
        let query = DecisionQuery {
            text: Some(words.into()),
            prefix,
            ..Default::default()
        };
        assert_eq!(idx.list_decisions(&query).unwrap().len(), found, "{words}");
    }
    for (prefix, found) in [(true, 1), (false, 0)] {
        let query = ActionQuery {
            text: Some("pat".into()),
            prefix,
            ..Default::default()
        };
        assert_eq!(idx.list_actions(&query).unwrap().len(), found);
    }

    // Different speaker number must not match S1.
    assert!(
        idx.list_decisions(&DecisionQuery {
            text: Some("Voice 2 (mic) rollout".into()),
            ..Default::default()
        })
        .unwrap()
        .is_empty()
    );
}

#[test]
fn v18_to_v19_migration_backfills_fts_rowids_and_due_indexes() {
    let (_tmp, lib) = setup();
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    m1.enrichment = Some(crate::schema::Enrichment {
        provider: "fake".into(),
        model: Some("fake".into()),
        requested_model: None,
        model_reported: true,
        created_at: ts("2026-11-10T12:00:00Z"),
        stale: false,
        revision: "rev-v18".into(),
        attribution_revision: String::new(),
        line_people: Default::default(),
        summary: "v18 migration summary".into(),
        topics: Vec::new(),
        keywords: Vec::new(),
        tags: Vec::new(),
        decisions: Vec::new(),
        actions: vec![crate::schema::Action {
            id: "a-v18".into(),
            text: "v18 action".into(),
            owner_speaker: Some(SpeakerId::new(1).unwrap()),
            owner_name: None,
            original_owner: None,
            due_user_set: true,
            due: Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 15).unwrap()),
            at_s: 1.0,
            status: crate::schema::ActionStatus::Open,
            status_source: Default::default(),
            status_updated_at: None,
            stale: false,
        }],
        instructions: None,
        template_id: None,
        template_name: None,
    });
    lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    rebuild(&lib);

    // Simulate a v18 database before upgrade.
    let conn = rusqlite::Connection::open(Index::path(lib.root())).unwrap();
    conn.execute_batch(
        "DROP TABLE meeting_fts_rowids;
         DROP INDEX actions_status_due;
         DROP INDEX manual_actions_status_due;
         CREATE INDEX actions_status ON actions(status);
         UPDATE meta SET value = '18' WHERE key = 'schema_version';",
    )
    .unwrap();
    drop(conn);

    // Opening for write upgrades to v19 in place.
    let mut idx = Index::open(lib.root()).unwrap();
    assert_eq!(idx.version, INDEX_SCHEMA_VERSION);
    let conn = rusqlite::Connection::open(Index::path(lib.root())).unwrap();
    let idx_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'index' AND name IN ('actions_status_due', 'manual_actions_status_due')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx_count, 2);
    let map_count: i64 = conn
        .query_row("SELECT count(*) FROM meeting_fts_rowids", [], |r| r.get(0))
        .unwrap();
    assert!(map_count >= 2, "expected backfilled FTS rowid rows");
    drop(conn);

    // Incremental update must delete old FTS entries via `meeting_fts_rowids`.
    m1.enrichment.as_mut().unwrap().summary = "v19 updated summary".into();
    lib.write(|tx| {
        tx.save_meeting(&m1)?;
        idx.upsert_meeting(tx, &m1)
    })
    .unwrap();
    let ro = reader(&lib);
    assert!(
        ro.search_meetings(&SearchQuery {
            text: Some("v18 migration".into()),
            ..Default::default()
        })
        .unwrap()
        .is_empty()
    );
    let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 15).unwrap();
    let due = ro.open_actions_due_between(day, day).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].action_id, "a-v18");
}

#[test]
fn pending_windows_and_prune_vectors_ordered_diff_preserve_duplicates_and_models() {
    let (_tmp, lib) = setup();
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    let mut m2 = lib.load_meeting(&mid(M2)).unwrap();
    // Share identical text across two windows to verify duplicate-hash handling.
    m1.segments[0].text = "shared window phrase".into();
    m2.segments[0].text = "shared window phrase".into();
    lib.write(|tx| {
        tx.save_meeting(&m1)?;
        tx.save_meeting(&m2)
    })
    .unwrap();
    rebuild(&lib);

    let ro = reader(&lib);
    let all = ro.pending_windows("m-a", None).unwrap();
    assert!(all.len() >= 2);
    let mut vc = VectorCache::open(lib.root()).unwrap();
    let entries: Vec<(String, Vec<f32>)> = all
        .iter()
        .map(|w| (w.text_sha256.clone(), vec![1.0, 0.0, 0.0, 0.0]))
        .collect();
    lib.write(|tx| vc.insert_owned(tx, "m-a", entries.clone()))
        .unwrap();
    // Reopen reader so `vectors.sqlite` is attached.
    let ro = reader(&lib);
    assert!(ro.pending_windows("m-a", None).unwrap().is_empty());
    // Different model still sees all windows pending.
    assert_eq!(ro.pending_windows("m-b", None).unwrap().len(), all.len());

    // Insert stale entry and verify covering-index EXCEPT prune removes only stale.
    let stale_hash = crate::schema::sha256_hex(b"no-such-window");
    lib.write(|tx| {
        vc.insert(tx, "m-a", &[(stale_hash.clone(), vec![0.0, 1.0, 0.0, 0.0])])?;
        let mut idx = Index::open(tx.root())?;
        assert_eq!(idx.prune_vectors(tx)?, 1);
        assert_eq!(idx.prune_vectors(tx)?, 0);
        Ok(())
    })
    .unwrap();
    assert_eq!(vc.count(Some("m-a")).unwrap(), all.len());
}

#[test]
fn frequent_and_rare_person_listings_and_best_meeting_hits_match_paged_search() {
    let (_tmp, lib) = setup();
    let ana = pid(ANA);
    let bruno = pid(BRUNO);
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    let s1 = SpeakerId::new(1).unwrap();
    let s3 = SpeakerId::new(3).unwrap();
    // Give `ana` >= 260 utterances (crosses the 257 adaptive threshold) and
    // give `bruno` only 2 utterances in M1 (plus 1 in M2 = 3 total, sparse).
    m1.segments.clear();
    for i in 0..270u32 {
        m1.segments.push(crate::schema::Segment {
            id: i + 1,
            start: f64::from(i) * 2.0,
            end: f64::from(i) * 2.0 + 1.5,
            track: "mic".into(),
            speaker: Some(if i < 2 { s3 } else { s1 }),
            text: format!("quarterly budget review segment {i}"),
            words: Vec::new(),
            original_text: None,
            speech_overlap: Vec::new(),
        });
    }
    lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    rebuild(&lib);

    let ro = reader(&lib);
    let p1 = ro
        .search_page(
            &SearchQuery {
                person: Some(ana.to_string()),
                ..Default::default()
            },
            &CursorRequest {
                page_size: 20,
                after: None,
                anchor: None,
            },
        )
        .unwrap();
    assert_eq!(p1.items.len(), 20);
    assert!(p1.next_cursor.is_some());
    let p2 = ro
        .search_page(
            &SearchQuery {
                person: Some(ana.to_string()),
                ..Default::default()
            },
            &CursorRequest {
                page_size: 20,
                after: p1.next_cursor.clone(),
                anchor: None,
            },
        )
        .unwrap();
    assert_eq!(p2.items.len(), 20);
    assert_ne!(p1.items.last().unwrap().segment_id, p2.items[0].segment_id);

    let rare = ro
        .search_page(
            &SearchQuery {
                person: Some(bruno.to_string()),
                ..Default::default()
            },
            &CursorRequest {
                page_size: 20,
                after: None,
                anchor: None,
            },
        )
        .unwrap();
    assert_eq!(rare.items.len(), 3);
    assert_eq!(rare.items[0].meeting_id, mid(M2));
    assert_eq!(rare.items[1].meeting_id, mid(M1));
    assert_eq!(rare.items[2].meeting_id, mid(M1));

    // `search_best_meeting_hits` returns at most one top hit per distinct
    // meeting and respects `exclude`.
    let q = SearchQuery {
        text: Some("quarterly budget".into()),
        ..Default::default()
    };
    let all_best = ro
        .search_best_meeting_hits(&q, &std::collections::HashSet::new(), 10)
        .unwrap();
    assert_eq!(all_best.len(), 1);
    assert_eq!(all_best[0].0.meeting_id, mid(M1));

    let excluded = std::collections::HashSet::from([mid(M1)]);
    assert!(
        ro.search_best_meeting_hits(&q, &excluded, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_written_owner_two_people_share_is_on_neither_profile() {
    let (_tmp, lib) = setup();
    let action = |id: &str, owner: &str| -> crate::schema::Action {
        serde_json::from_value(serde_json::json!({
            "id": id, "text": "Send the plan", "owner_name": owner, "at_s": 1.0,
        }))
        .unwrap()
    };
    let mut meeting = lib.load_meeting(&mid(M1)).unwrap();
    meeting.enrichment = Some(
        serde_json::from_value(serde_json::json!({
            "provider": "fake", "created_at": "2026-11-10T12:00:00Z",
            "line_people": {"P1": ANA},
            "actions": [action("a-written", "Alex Sample"), action("a-chosen", "P1")],
        }))
        .unwrap(),
    );
    let mut ana = lib.load_person(&pid(ANA)).unwrap();
    ana.name = "Alex Sample".into();
    // A repeated name on one profile is still one person.
    ana.aliases = vec!["alex sample".into()];
    let mut caio = lib.load_person(&pid(CAIO)).unwrap();
    caio.aliases = vec!["Alex Sample".into()];
    lib.write(|tx| {
        tx.save_meeting(&meeting)?;
        tx.save_person(&ana)?;
        tx.save_person(&caio)
    })
    .unwrap();
    rebuild(&lib);
    let owned = |owner: Option<&str>| -> Vec<String> {
        reader(&lib)
            .list_actions(&ActionQuery {
                owner: owner.map(pid),
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .map(|item| item.action_id)
            .collect()
    };
    assert_eq!(owned(Some(ANA)), ["a-chosen"]);
    assert!(owned(Some(CAIO)).is_empty());
    assert_eq!(owned(None), ["a-written", "a-chosen"]);

    caio.aliases.clear();
    lib.write(|tx| tx.save_person(&caio)).unwrap();
    rebuild(&lib);
    assert_eq!(owned(Some(ANA)), ["a-written", "a-chosen"]);
}

#[test]
fn open_rw_sets_wal_journal_size_limit() {
    let (_tmp, lib) = setup();
    let idx = Index::open(lib.root()).unwrap();
    let limit: i64 = idx
        .conn
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(limit, 16 * 1024 * 1024);
}

#[test]
fn open_readonly_migration_sets_wal_journal_size_limit() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute(
            "UPDATE meta SET value = '19' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let idx = Index::open_readonly(lib.root()).unwrap();
    let limit: i64 = idx
        .conn
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(limit, 16 * 1024 * 1024);
}

#[test]
fn pending_window_refs_and_load_window_text_preserve_order_and_duplicate_fallback() {
    let (_tmp, lib) = setup();
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    let mut m2 = lib.load_meeting(&mid(M2)).unwrap();
    m1.segments[0].text = "shared fallback phrase".into();
    m2.segments[0].text = "shared fallback phrase".into();
    lib.write(|tx| {
        tx.save_meeting(&m1)?;
        tx.save_meeting(&m2)
    })
    .unwrap();
    rebuild(&lib);

    let ro = reader(&lib);
    let refs = ro.pending_window_refs("m-a", None).unwrap();
    let shared_hash = crate::schema::sha256_hex(b"shared fallback phrase");
    let shared_refs: Vec<_> = refs
        .iter()
        .filter(|r| r.text_sha256 == shared_hash)
        .collect();
    assert_eq!(shared_refs.len(), 2);
    assert!(shared_refs[0].meeting_id < shared_refs[1].meeting_id);

    // Corrupt only the first shared window's utterance text in SQLite so its
    // reconstructed hash mismatches: load_window_text rejects it while the
    // second window with the same hash still reconstructs and validates.
    let first_win = shared_refs[0].window_id.clone();
    let second_win = shared_refs[1].window_id.clone();
    drop(ro);
    let rw = Index::open(lib.root()).unwrap();
    rw.conn
        .execute(
            "UPDATE utterances SET text = 'corrupted text' WHERE window_id = ?1",
            [&first_win],
        )
        .unwrap();
    drop(rw);

    let ro = reader(&lib);
    assert_eq!(ro.load_window_text(&first_win, &shared_hash).unwrap(), None);
    assert_eq!(
        ro.load_window_text(&second_win, &shared_hash).unwrap(),
        Some("shared fallback phrase".into())
    );
    // Whitespace-only utterances normalize to empty text and must return None
    // even when expected_sha256 is the empty-string hash.
    drop(ro);
    let rw = Index::open(lib.root()).unwrap();
    rw.conn
        .execute(
            "UPDATE utterances SET text = '   \t\n  ' WHERE window_id = ?1",
            [&first_win],
        )
        .unwrap();
    drop(rw);
    let ro = reader(&lib);
    let empty_hash = crate::schema::sha256_hex(b"");
    assert_eq!(ro.load_window_text(&first_win, &empty_hash).unwrap(), None);

    // Single-meeting refs only return that meeting's windows.
    let m2_refs = ro.pending_window_refs("m-a", Some(&mid(M2))).unwrap();
    assert!(!m2_refs.is_empty());
    assert!(m2_refs.iter().all(|r| r.meeting_id == mid(M2)));
}

#[test]
fn corrupt_index_zeroed_header_truncated_and_middle_pages_rebuild_and_repair() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let db_path = Index::path(lib.root());
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    let budget = |lib: &Library| reader(lib).search(&text("budget")).unwrap().len();
    let integrity_ok = |path: &Path| {
        let conn = Connection::open(path).unwrap();
        let status: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "ok");
    };
    assert_eq!(budget(&lib), 3);

    // 1. Zeroed header + stale WAL/SHM sidecars -> health reports Corrupt,
    //    review_upgrade_pending and repair_scope succeed, repair_pending rebuilds.
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    fs::write(&wal_path, b"stale corrupt wal").unwrap();
    fs::write(&shm_path, b"stale corrupt shm").unwrap();
    let health = Index::health(lib.root()).unwrap();
    assert_eq!(health.database, IndexDatabase::Corrupt);
    assert!(health.rebuild && health.database.needs_rebuild());
    assert!(!Index::review_upgrade_pending(lib.root()).unwrap());
    assert!(Index::repair_scope(&lib).unwrap().health.rebuild);
    assert!(Index::open(lib.root()).is_err());
    assert!(Index::open_readonly(lib.root()).is_err());
    let report = lib.write(Index::repair_pending).unwrap();
    assert_eq!(report.rebuilt.map(|r| (r.meetings, r.people)), Some((2, 3)));
    assert_eq!(
        Index::health(lib.root()).unwrap().database,
        IndexDatabase::Ready
    );
    assert_eq!(budget(&lib), 3);
    integrity_ok(&db_path);

    // 2. Truncated file (partial first page & mid-file truncation).
    let valid_bytes = fs::read(&db_path).unwrap();
    assert!(valid_bytes.len() > 8192, "expected multi-page index");
    for truncated_len in [512usize, 6000usize] {
        fs::write(&db_path, &valid_bytes[..truncated_len]).unwrap();
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);
        if truncated_len == 512 {
            assert_eq!(
                Index::health(lib.root()).unwrap().database,
                IndexDatabase::Corrupt
            );
        }
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        assert_eq!(
            Index::health(lib.root()).unwrap().database,
            IndexDatabase::Ready
        );
        assert_eq!(budget(&lib), 3);
        integrity_ok(&db_path);
    }

    // 3. Corrupt middle pages (page 1 header/sqlite_master intact; middle
    //    pages overwritten with 0xFF so clear/rebuild hits SQLITE_CORRUPT).
    let valid_bytes = fs::read(&db_path).unwrap();
    let page_size = u16::from_be_bytes([valid_bytes[16], valid_bytes[17]]) as usize;
    let page_size = if page_size == 1 { 65536 } else { page_size };
    assert!(valid_bytes.len() >= page_size * 4);
    for corrupt_range in [
        page_size..page_size * 3,
        (valid_bytes.len() - page_size * 2)..(valid_bytes.len() - page_size),
    ] {
        let mut middle_corrupt = valid_bytes.clone();
        for byte in &mut middle_corrupt[corrupt_range] {
            *byte = 0xFF;
        }
        fs::write(&db_path, &middle_corrupt).unwrap();
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        assert_eq!(
            Index::health(lib.root()).unwrap().database,
            IndexDatabase::Ready
        );
        assert_eq!(budget(&lib), 3);
        integrity_ok(&db_path);
    }

    // 4. Non-corruption error (unreadable DB or unreadable WAL sidecar) must
    //    NEVER delete the DB, its sidecars, or clear pending repair marks.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
        m1.title = Some("Pending edit".into());
        lib.write(|tx| tx.save_meeting(&m1)).unwrap();
        let before_pending = read_pending(lib.root()).unwrap();
        assert!(before_pending.meetings.contains(&mid(M1)));

        fs::write(&wal_path, b"keep-wal-sidecar").unwrap();
        fs::write(&shm_path, b"keep-shm-sidecar").unwrap();

        let orig_mode = fs::metadata(&db_path).unwrap().permissions().mode();
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o000)).unwrap();
        let can_still_read = fs::File::open(&db_path).is_ok();
        if !can_still_read {
            assert!(Index::health(lib.root()).is_err());
            assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
            assert!(
                crate::cleanup::present(&db_path).unwrap(),
                "permission error must never delete broscribe.sqlite"
            );
            assert_eq!(fs::read(&wal_path).unwrap(), b"keep-wal-sidecar");
            assert_eq!(fs::read(&shm_path).unwrap(), b"keep-shm-sidecar");
            assert_eq!(read_pending(lib.root()).unwrap(), before_pending);
        }
        fs::set_permissions(&db_path, fs::Permissions::from_mode(orig_mode)).unwrap();

        // Unreadable -wal sidecar (WAL read failure) also preserves DB, sidecars, and pending.
        let wal_mode = fs::metadata(&wal_path).unwrap().permissions().mode();
        fs::set_permissions(&wal_path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&wal_path).is_err() {
            assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
            assert!(crate::cleanup::present(&db_path).unwrap());
            assert!(crate::cleanup::present(&wal_path).unwrap());
            assert_eq!(fs::read(&shm_path).unwrap(), b"keep-shm-sidecar");
            assert_eq!(read_pending(lib.root()).unwrap(), before_pending);
        }
        fs::set_permissions(&wal_path, fs::Permissions::from_mode(wal_mode)).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn corrupt_index_recovery_refuses_symlinks_and_non_regular_files() {
    use std::os::unix::fs::symlink;

    let (_tmp, lib) = setup();
    rebuild(&lib);
    let foreign_dir = tempfile::tempdir().unwrap();
    let foreign_db = foreign_dir.path().join("foreign.sqlite");
    fs::write(&foreign_db, b"not a sqlite database - foreign file").unwrap();

    // Mark a pending repair entry to verify failure never clears pending state.
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    m1.title = Some("Keep pending".into());
    lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    let pending_before = read_pending(lib.root()).unwrap();

    // 1. Symlinked broscribe.sqlite pointing to corrupt foreign file.
    let db_path = Index::path(lib.root());
    fs::remove_file(&db_path).unwrap();
    symlink(&foreign_db, &db_path).unwrap();
    assert!(Index::health(lib.root()).is_err());
    assert!(Index::review_upgrade_pending(lib.root()).is_err());
    assert!(Index::open(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(lib.write(Index::repair_pending).is_err());
    assert!(fs::symlink_metadata(&db_path).unwrap().is_symlink());
    assert_eq!(
        fs::read(&foreign_db).unwrap(),
        b"not a sqlite database - foreign file",
        "foreign symlink target must never be unlinked or overwritten"
    );
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);

    // 2. Corrupt regular broscribe.sqlite alongside a symlinked -wal sidecar.
    fs::remove_file(&db_path).unwrap();
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    let foreign_wal = foreign_dir.path().join("foreign.wal");
    fs::write(&foreign_wal, b"foreign wal").unwrap();
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    symlink(&foreign_wal, &wal_path).unwrap();
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(
        db_path.is_file(),
        "db must not be unlinked when -wal is symlink"
    );
    assert!(fs::symlink_metadata(&wal_path).unwrap().is_symlink());
    assert_eq!(fs::read(&foreign_wal).unwrap(), b"foreign wal");
    fs::remove_file(&wal_path).unwrap();

    // 3. Directory at broscribe.sqlite path.
    fs::remove_file(&db_path).unwrap();
    fs::create_dir(&db_path).unwrap();
    assert!(Index::health(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(db_path.is_dir());
    fs::remove_dir(&db_path).unwrap();

    // 4. Symlinked .index directory pointing outside the library.
    let index_dir = lib.root().join(paths::INDEX_DIR);
    fs::remove_dir_all(&index_dir).unwrap();
    symlink(foreign_dir.path(), &index_dir).unwrap();
    assert!(Index::health(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(fs::symlink_metadata(&index_dir).unwrap().is_symlink());
    assert_eq!(
        fs::read(&foreign_db).unwrap(),
        b"not a sqlite database - foreign file"
    );
}

#[test]
fn corrupt_index_orphaned_sidecars_ioerr_and_windows_sharing_mapping() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let db_path = Index::path(lib.root());
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));

    // 1. Late sidecar unlink failure recovery: main DB gone, stale sidecars left.
    fs::remove_file(&db_path).unwrap();
    fs::write(&wal_path, b"orphaned wal bytes").unwrap();
    fs::write(&shm_path, b"orphaned shm bytes").unwrap();
    let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!((report.meetings, report.people), (2, 3));
    let conn = Connection::open(&db_path).unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");

    // 2. Non-corrupt SQLite page-read I/O error stays on non-destructive path,
    //    whereas genuine SQLITE_CORRUPT / SQLITE_NOTADB authorize retirement.
    let io_err = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: ErrorCode::SystemIoFailure,
            extended_code: rusqlite::ffi::SQLITE_IOERR_READ,
        },
        Some("disk I/O error".into()),
    );
    assert!(matches!(
        map_rebuild_sqlite(io_err),
        RebuildAttemptError::Other(_)
    ));
    for code in [ErrorCode::DatabaseCorrupt, ErrorCode::NotADatabase] {
        let err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code,
                extended_code: code as i32,
            },
            None,
        );
        assert!(matches!(
            map_rebuild_sqlite(err),
            RebuildAttemptError::Corrupt(_)
        ));
    }

    // 3. Windows sharing-violation mapping: ONLY raw code 32 maps to LibraryBusy;
    //    permanent ACL PermissionDenied (or code 5) and unrelated I/O errors stay Io.
    let sharing = Error::io_at(
        &db_path,
        std::io::Error::from_raw_os_error(WINDOWS_SHARING_VIOLATION),
    );
    assert_eq!(
        map_retire_error(sharing, is_windows_sharing_violation_code).code(),
        "library_busy"
    );
    let acl_denied = Error::io_at(
        &db_path,
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied"),
    );
    assert_eq!(
        map_retire_error(acl_denied, is_windows_sharing_violation_code).code(),
        "io"
    );
    let win_access_denied = Error::io_at(&db_path, std::io::Error::from_raw_os_error(5));
    assert_eq!(
        map_retire_error(win_access_denied, is_windows_sharing_violation_code).code(),
        "io"
    );
    let unrelated = Error::io_at(
        &db_path,
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe"),
    );
    assert_eq!(
        map_retire_error(unrelated, is_windows_sharing_violation_code).code(),
        "io"
    );
    #[cfg(not(windows))]
    assert!(
        !is_windows_sharing_violation(&std::io::Error::from_raw_os_error(
            WINDOWS_SHARING_VIOLATION
        )),
        "non-Windows errno 32 (EPIPE) must never be treated as Windows sharing violation"
    );
}

#[test]
fn corrupt_index_refuses_foreign_db_hard_link_swap_and_migratable_symlink() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let db_path = Index::path(lib.root());
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));

    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    m1.title = Some("Preserve pending".into());
    lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    let pending_before = read_pending(lib.root()).unwrap();
    assert!(pending_before.meetings.contains(&mid(M1)));

    // 1. Foreign populated SQLite DB with sentinel table (no BroScribe tables)
    //    must be refused byte-for-byte untouched by health, open, reader,
    //    rebuild, and repair (never converted to WAL mode).
    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(&wal_path);
    let _ = fs::remove_file(&shm_path);
    {
        let foreign = Connection::open(&db_path).unwrap();
        foreign
            .execute_batch(
                "CREATE TABLE foreign_sentinel(v TEXT);
                 INSERT INTO foreign_sentinel VALUES ('keep-me');",
            )
            .unwrap();
    }
    let foreign_bytes = fs::read(&db_path).unwrap();
    assert!(Index::health(lib.root()).is_err());
    assert!(Index::open(lib.root()).is_err());
    assert!(Index::open_readonly(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(lib.write(Index::repair_pending).is_err());
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);
    assert_eq!(
        fs::read(&db_path).unwrap(),
        foreign_bytes,
        "foreign rollback-journal DB must stay byte-for-byte untouched"
    );
    assert!(!wal_path.exists() && !shm_path.exists());

    // Foreign DB sharing the three generic table names (`meta` with
    // `schema_version = '1'`, `meetings`, `people`) plus a sentinel table but
    // lacking BroScribe's distinctive columns is ALSO refused byte-for-byte.
    {
        let foreign = Connection::open(&db_path).unwrap();
        foreign
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta VALUES ('schema_version', '1');
                 CREATE TABLE meetings(k INTEGER PRIMARY KEY, label TEXT);
                 CREATE TABLE people(k INTEGER PRIMARY KEY, label TEXT);",
            )
            .unwrap();
    }
    let collision_bytes = fs::read(&db_path).unwrap();
    assert!(Index::health(lib.root()).is_err());
    assert!(Index::open(lib.root()).is_err());
    assert!(Index::open_readonly(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(lib.write(Index::repair_pending).is_err());
    assert_eq!(
        fs::read(&db_path).unwrap(),
        collision_bytes,
        "three-table-name foreign collision DB must stay byte-for-byte untouched"
    );
    assert!(!wal_path.exists() && !shm_path.exists());

    // Foreign DB whose sole table is `sqliteData` (underscore in `LIKE 'sqlite_%'`
    // would have misread it as empty!) is also refused byte-for-byte untouched.
    let _ = fs::remove_file(&db_path);
    {
        let foreign = Connection::open(&db_path).unwrap();
        foreign
            .execute_batch(
                "CREATE TABLE sqliteData(v TEXT);
                 INSERT INTO sqliteData VALUES ('keep-sqlitedata');",
            )
            .unwrap();
    }
    let sqlitedata_bytes = fs::read(&db_path).unwrap();
    assert!(Index::health(lib.root()).is_err());
    assert!(Index::open_readonly(lib.root()).is_err());
    assert!(Index::open(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(lib.write(Index::repair_pending).is_err());
    assert_eq!(
        fs::read(&db_path).unwrap(),
        sqlitedata_bytes,
        "foreign DB with sole sqliteData table must stay byte-for-byte untouched"
    );
    assert!(!wal_path.exists() && !shm_path.exists());
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);

    // Foreign WAL DB with committed uncheckpointed frames and no live owner
    // must NOT be checkpointed or lose its WAL/SHM sidecars when refused.
    let _ = fs::remove_file(&db_path);
    {
        let foreign = Connection::open(&db_path).unwrap();
        foreign
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        foreign
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE foreign_wal_sentinel(v TEXT);
                 INSERT INTO foreign_wal_sentinel VALUES ('uncheckpointed-frame');",
            )
            .unwrap();
    }
    assert!(
        wal_path.is_file() && fs::metadata(&wal_path).unwrap().len() > 0,
        "fixture must have non-empty uncheckpointed WAL"
    );
    let foreign_wal_main = fs::read(&db_path).unwrap();
    let foreign_wal_bytes = fs::read(&wal_path).unwrap();
    let foreign_shm_present = shm_path.exists();
    assert!(Index::health(lib.root()).is_err());
    assert!(Index::open_readonly(lib.root()).is_err());
    assert!(Index::open(lib.root()).is_err());
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert!(lib.write(Index::repair_pending).is_err());
    assert_eq!(
        fs::read(&db_path).unwrap(),
        foreign_wal_main,
        "foreign WAL DB main file must not be checkpointed on refusal"
    );
    assert_eq!(
        fs::read(&wal_path).unwrap(),
        foreign_wal_bytes,
        "foreign WAL bytes must stay untouched on refusal"
    );
    assert_eq!(shm_path.exists(), foreign_shm_present);
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);
    let _ = fs::remove_file(&wal_path);
    let _ = fs::remove_file(&shm_path);

    // 2. Swapped main DB, newly appeared sidecar (both immediately after probe
    //    AND right before retirement), or replaced sidecar are ALL refused
    //    BEFORE unlinking ANY file.
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    let early_wal = wal_path.clone();
    AFTER_CORRUPT_PROBE.set(Some(Box::new(move || {
        fs::write(&early_wal, b"early-unexpected-wal").unwrap();
    })));
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert_eq!(
        fs::read(&db_path).unwrap(),
        vec![0u8; 4096],
        "main DB must not be unlinked when a sidecar appeared right after probe"
    );
    assert_eq!(fs::read(&wal_path).unwrap(), b"early-unexpected-wal");
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);
    let _ = fs::remove_file(&wal_path);

    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    let early_shm = shm_path.clone();
    AFTER_CORRUPT_PROBE.set(Some(Box::new(move || {
        fs::write(&early_shm, b"early-unexpected-shm").unwrap();
    })));
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert_eq!(fs::read(&db_path).unwrap(), vec![0u8; 4096]);
    assert_eq!(fs::read(&shm_path).unwrap(), b"early-unexpected-shm");
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);
    let _ = fs::remove_file(&shm_path);
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    let swap_path = db_path.clone();
    BEFORE_RETIRE_CORRUPT.set(Some(Box::new(move || {
        let replacement = swap_path.with_extension("replacement");
        fs::write(&replacement, b"replacement-foreign-bytes").unwrap();
        fs::rename(&replacement, &swap_path).unwrap();
    })));
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert_eq!(fs::read(&db_path).unwrap(), b"replacement-foreign-bytes");
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);

    // 2b. Previously absent `-wal` appearing before retirement is refused
    //     BEFORE unlinking `broscribe.sqlite`.
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    let _ = fs::remove_file(&wal_path);
    let _ = fs::remove_file(&shm_path);
    let appear_wal = wal_path.clone();
    BEFORE_RETIRE_CORRUPT.set(Some(Box::new(move || {
        fs::write(&appear_wal, b"unexpected-new-wal").unwrap();
    })));
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert_eq!(
        fs::read(&db_path).unwrap(),
        vec![0u8; 4096],
        "main DB must not be unlinked when an unexpected sidecar appeared"
    );
    assert_eq!(fs::read(&wal_path).unwrap(), b"unexpected-new-wal");
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);

    // 2c. Pre-existing `-wal` replaced before retirement is refused BEFORE
    //     unlinking `broscribe.sqlite`.
    fs::write(&db_path, vec![0u8; 4096]).unwrap();
    fs::write(&wal_path, b"original-stale-wal").unwrap();
    let replace_wal = wal_path.clone();
    BEFORE_RETIRE_CORRUPT.set(Some(Box::new(move || {
        let repl = replace_wal.with_extension("wal-repl");
        fs::write(&repl, b"replaced-foreign-wal").unwrap();
        fs::rename(&repl, &replace_wal).unwrap();
    })));
    assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
    assert_eq!(
        fs::read(&db_path).unwrap(),
        vec![0u8; 4096],
        "main DB must not be unlinked when a pre-existing sidecar changed"
    );
    assert_eq!(fs::read(&wal_path).unwrap(), b"replaced-foreign-wal");
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);
    let _ = fs::remove_file(&wal_path);

    // 3. Hard-linked DB target (cross-platform: Unix AND Windows): both a
    //    corrupt hard link and a valid migratable v19 hard link from another
    //    library are refused byte-for-byte untouched.
    {
        let external = tempfile::tempdir().unwrap();
        let sibling = external.path().join("linked.sqlite");
        fs::write(&sibling, vec![0u8; 4096]).unwrap();
        fs::remove_file(&db_path).unwrap();
        fs::hard_link(&sibling, &db_path).unwrap();
        assert!(Index::health(lib.root()).is_err());
        assert!(Index::open(lib.root()).is_err());
        assert!(Index::open_readonly(lib.root()).is_err());
        assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
        assert_eq!(fs::read(&sibling).unwrap(), vec![0u8; 4096]);
        fs::remove_file(&db_path).unwrap();

        let (_other_tmp, other_lib) = setup();
        rebuild(&other_lib);
        let other_db = Index::path(other_lib.root());
        {
            let conn = Connection::open(&other_db).unwrap();
            conn.execute_batch(
                "UPDATE meta SET value = '19' WHERE key = 'schema_version';
                 PRAGMA wal_checkpoint(TRUNCATE);
                 PRAGMA journal_mode = DELETE;",
            )
            .unwrap();
        }
        let other_bytes = fs::read(&other_db).unwrap();
        fs::hard_link(&other_db, &db_path).unwrap();
        assert!(Index::health(lib.root()).is_err());
        assert!(Index::open(lib.root()).is_err());
        assert!(Index::open_readonly(lib.root()).is_err());
        assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
        assert_eq!(
            fs::read(&other_db).unwrap(),
            other_bytes,
            "valid hard-linked migratable DB must stay byte-for-byte untouched"
        );
        fs::remove_file(&db_path).unwrap();
    }

    // 4. Missing main DB + orphaned WAL sentinel under held shared access lock:
    //    bootstrap (`library.rs` -> `Index::open`) must refuse with `library_busy`
    //    before opening SQLite or deleting `-wal`, then succeed once released.
    {
        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(&shm_path);
        fs::write(&wal_path, b"orphaned-wal-sentinel").unwrap();
        let shared =
            crate::lock::IndexAccessLock::acquire_shared(lib.root(), Duration::ZERO).unwrap();
        let err = lib.write(|tx| Index::rebuild(tx)).unwrap_err();
        assert_eq!(err.code(), "library_busy");
        assert!(
            !db_path.exists(),
            "bootstrap must not create broscribe.sqlite while shared lock is held"
        );
        assert_eq!(
            fs::read(&wal_path).unwrap(),
            b"orphaned-wal-sentinel",
            "orphaned WAL must stay untouched while shared lock is held"
        );
        drop(shared);
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        let check: String = Connection::open(&db_path)
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");

        // 4b. Zero-byte regular main DB alongside non-empty WAL sentinel:
        //     health reports Corrupt without deleting the WAL, open/rebuild
        //     return library_busy while shared lock is held, and recovery
        //     succeeds once released.
        let _ = fs::remove_file(&shm_path);
        fs::write(&db_path, []).unwrap();
        fs::write(&wal_path, b"zero-main-wal-sentinel").unwrap();
        assert_eq!(
            Index::health(lib.root()).unwrap().database,
            IndexDatabase::Corrupt
        );
        assert_eq!(
            fs::read(&wal_path).unwrap(),
            b"zero-main-wal-sentinel",
            "health must never let SQLite delete WAL beside a zero-byte main DB"
        );
        assert!(Index::open_readonly(lib.root()).is_err());
        assert_eq!(fs::read(&wal_path).unwrap(), b"zero-main-wal-sentinel");
        let shared =
            crate::lock::IndexAccessLock::acquire_shared(lib.root(), Duration::ZERO).unwrap();
        assert_eq!(
            Index::open(lib.root()).err().unwrap().code(),
            "library_busy"
        );
        assert_eq!(
            lib.write(|tx| Index::rebuild(tx)).unwrap_err().code(),
            "library_busy"
        );
        assert_eq!(fs::metadata(&db_path).unwrap().len(), 0);
        assert_eq!(fs::read(&wal_path).unwrap(), b"zero-main-wal-sentinel");
        drop(shared);
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        let check: String = Connection::open(&db_path)
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");

        // 4c. Positive case: corrupt middle pages with real pre-existing
        //     legitimate SQLite `-wal`/`-shm` sidecars genuinely trigger the
        //     corrupt-retirement path (verified portably via retirement hook +
        //     fresh DB without `wal_probe`, avoiding inode-reuse flakes) and
        //     rebuild cleanly.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .unwrap();
            conn.execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 INSERT OR REPLACE INTO meta(key, value) VALUES ('wal_probe', '1');",
            )
            .unwrap();
        }
        assert!(wal_path.is_file() && fs::metadata(&wal_path).unwrap().len() > 0);
        let mut valid_bytes = fs::read(&db_path).unwrap();
        let page_size = u16::from_be_bytes([valid_bytes[16], valid_bytes[17]]) as usize;
        let page_size = if page_size == 1 { 65536 } else { page_size };
        // Corrupt late pages (not overwritten by the WAL frame on `meta`) so
        // `clear_raw` genuinely hits `SQLITE_CORRUPT` instead of reading WAL.
        let total_len = valid_bytes.len();
        let total_pages = total_len / page_size;
        assert!(total_pages >= 5);
        for byte in &mut valid_bytes[(page_size * 3)..(total_len - page_size)] {
            *byte = 0xFF;
        }
        fs::write(&db_path, &valid_bytes).unwrap();
        let retired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let retired_hook = std::sync::Arc::clone(&retired);
        BEFORE_RETIRE_CORRUPT.set(Some(Box::new(move || {
            retired_hook.store(true, std::sync::atomic::Ordering::Release);
        })));
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        assert!(
            retired.load(std::sync::atomic::Ordering::Acquire),
            "corrupt middle-page DB with real WAL/SHM must execute corrupt retirement (not be served from WAL)"
        );
        let reopened = Connection::open(&db_path).unwrap();
        let check: String = reopened
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        let stale_wal_probe: rusqlite::Result<String> =
            reopened.query_row("SELECT value FROM meta WHERE key = 'wal_probe'", [], |r| {
                r.get(0)
            });
        assert!(
            matches!(stale_wal_probe, Err(rusqlite::Error::QueryReturnedNoRows)),
            "rebuilt database must be freshly recreated without stale WAL-only rows"
        );
    }

    // 5. Absent `.access.lock` with creation denied refuses reader/health
    //    explicitly instead of opening unprotected (Unix).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let index_dir = lib.root().join(paths::INDEX_DIR);
        let lock_file = index_dir.join(crate::lock::IndexAccessLock::FILE);
        let _ = fs::remove_file(&lock_file);
        let orig_mode = fs::metadata(&index_dir).unwrap().permissions().mode();
        fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let can_create = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_file)
            .is_ok();
        if !can_create {
            assert!(
                Index::open_readonly(lib.root()).is_err(),
                "reader must refuse when shared access lock cannot be created"
            );
            assert!(
                Index::health(lib.root()).is_err(),
                "health probe must refuse when shared access lock cannot be created"
            );
        }
        fs::set_permissions(&index_dir, fs::Permissions::from_mode(orig_mode)).unwrap();
        // Once writable, reader acquires `.access.lock` and blocks corrupt retirement.
        let ro = Index::open_readonly(lib.root()).unwrap();
        fs::write(&db_path, vec![0u8; 4096]).unwrap();
        assert_eq!(
            lib.write(|tx| Index::rebuild(tx)).unwrap_err().code(),
            "library_busy"
        );
        drop(ro);
        assert_eq!(lib.write(|tx| Index::rebuild(tx)).unwrap().meetings, 2);
    }

    // 6. Symlinked `.index/pending.json` and Unix FIFO at `.index/pending.json`
    //    are refused immediately without blocking.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let pend_path = pending_path(lib.root());
        let external = tempfile::tempdir().unwrap();
        let foreign_pending = external.path().join("foreign-pending.json");
        fs::write(&foreign_pending, b"{}").unwrap();
        let _ = fs::remove_file(&pend_path);
        symlink(&foreign_pending, &pend_path).unwrap();
        assert!(Index::health(lib.root()).is_err());
        assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
        let m1_loaded = lib.load_meeting(&mid(M1)).unwrap();
        let m1_dir = lib.meeting_dir(&mid(M1)).unwrap();
        assert!(
            lib.write(|tx| Index::repair_meeting(tx, &m1_loaded, &m1_dir))
                .is_err()
        );
        fs::remove_file(&pend_path).unwrap();

        let status = std::process::Command::new("mkfifo")
            .arg(&pend_path)
            .status()
            .expect("mkfifo should run on unix");
        assert!(status.success());
        assert!(Index::health(lib.root()).is_err());
        assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
        assert!(
            lib.write(|tx| Index::repair_meeting(tx, &m1_loaded, &m1_dir))
                .is_err()
        );
        fs::remove_file(&pend_path).unwrap();
    }

    // 7. Symlinked migratable v19 DB target is refused by open_readonly without
    //    following or migrating the target.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let (_other_tmp, other_lib) = setup();
        rebuild(&other_lib);
        let other_db = Index::path(other_lib.root());
        {
            let conn = Connection::open(&other_db).unwrap();
            conn.execute(
                "UPDATE meta SET value = '19' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        }
        let _ = fs::remove_file(&db_path);
        symlink(&other_db, &db_path).unwrap();
        assert!(Index::open_readonly(lib.root()).is_err());
        let target_ver: String = Connection::open(&other_db)
            .unwrap()
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            target_ver, "19",
            "symlinked migratable target must never be migrated by open_readonly"
        );
    }
}

#[test]
fn rollback_journal_admission_hot_refusal_and_orphan_recovery() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (_tmp, lib) = setup();
    rebuild(&lib);
    let db_path = Index::path(lib.root());
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    let journal_path = PathBuf::from(format!("{}-journal", db_path.display()));

    // 1. Journal probe MUST wait for shared admission under `IndexAccessLock`
    //    and never open SQLite while an exclusive recovery lock is held.
    fs::write(&journal_path, []).unwrap();
    for check_reader in [false, true] {
        let released = Arc::new(AtomicBool::new(false));
        let probe_ran = Arc::new(AtomicBool::new(false));
        let exclusive = crate::lock::IndexAccessLock::try_exclusive(lib.root()).unwrap();
        let released_bg = Arc::clone(&released);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            released_bg.store(true, Ordering::Release);
            drop(exclusive);
        });
        let released_hook = Arc::clone(&released);
        let probe_ran_hook = Arc::clone(&probe_ran);
        BEFORE_JOURNAL_PROBE.set(Some(Box::new(move || {
            assert!(
                released_hook.load(Ordering::Acquire),
                "rollback-journal probe must not open SQLite while exclusive IndexAccessLock is held"
            );
            probe_ran_hook.store(true, Ordering::Release);
        })));
        if check_reader {
            let _ro = Index::open_readonly(lib.root()).unwrap();
        } else {
            assert_eq!(
                Index::health(lib.root()).unwrap().database,
                IndexDatabase::Ready
            );
        }
        holder.join().unwrap();
        assert!(
            probe_ran.load(Ordering::Acquire),
            "BEFORE_JOURNAL_PROBE hook should have run after exclusive release"
        );
    }
    let _ = fs::remove_file(&journal_path);

    // 2. Genuine foreign SQLite DB with a real HOT rollback `-journal`:
    //    all openers refuse while leaving both main DB and `-journal` byte-for-byte intact.
    let mut m1 = lib.load_meeting(&mid(M1)).unwrap();
    m1.title = Some("Keep pending for journal".into());
    lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    let pending_before = read_pending(lib.root()).unwrap();

    let src_dir = tempfile::tempdir().unwrap();
    let src_db = src_dir.path().join("foreign-hot.sqlite");
    let src_journal = PathBuf::from(format!("{}-journal", src_db.display()));
    {
        let conn = Connection::open(&src_db).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = DELETE;
             PRAGMA cache_size = 1;
             CREATE TABLE foreign_hot(id INTEGER PRIMARY KEY, v TEXT);",
        )
        .unwrap();
        let payload = "a".repeat(3000);
        for i in 0..40 {
            conn.execute(
                "INSERT INTO foreign_hot(id, v) VALUES (?1, ?2)",
                params![i, payload],
            )
            .unwrap();
        }
        // With `cache_size = 1`, updating 40 multi-page rows forces a pager
        // cache spill so SQLite syncs the rollback journal (writing its real
        // non-zero hot-journal magic header) and flushes dirty pages while the
        // transaction stays uncommitted.
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             UPDATE foreign_hot SET v = replace(v, 'a', 'b');",
        )
        .unwrap();
        assert!(
            src_journal.is_file() && fs::metadata(&src_journal).unwrap().len() > 0,
            "SQLite must have written a non-empty hot rollback journal"
        );
        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);
        fs::copy(&src_db, &db_path).unwrap();
        fs::copy(&src_journal, &journal_path).unwrap();
        let _ = conn.execute_batch("ROLLBACK");
    }
    let hot_main_before = fs::read(&db_path).unwrap();
    let hot_journal_before = fs::read(&journal_path).unwrap();
    assert_eq!(
        &hot_journal_before[..8],
        &[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7],
        "copied rollback journal must carry SQLite's non-zero hot-journal magic"
    );
    // Independently prove SQLite itself treats the copied fixture as a live
    // hot rollback journal (SQLITE_READONLY_ROLLBACK = 776), not a cold file.
    {
        let ro = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let err = schema::stored_version_raw(&ro).unwrap_err();
        let se = err
            .sqlite_error()
            .expect("direct read-only probe must return a SQLite error");
        assert_eq!(se.code, rusqlite::ErrorCode::ReadOnly);
        assert_eq!(
            se.extended_code,
            rusqlite::ffi::SQLITE_READONLY_ROLLBACK,
            "fixture must trigger genuine SQLITE_READONLY_ROLLBACK before BroScribe checks"
        );
    }
    for err in [
        Index::health(lib.root()).unwrap_err(),
        Index::open_readonly(lib.root()).err().unwrap(),
        Index::open(lib.root()).err().unwrap(),
        lib.write(|tx| Index::rebuild(tx)).unwrap_err(),
        lib.write(Index::repair_pending).unwrap_err(),
    ] {
        assert!(
            err.to_string().contains("active rollback journal"),
            "expected hot-journal refusal, got: {err}"
        );
    }
    assert_eq!(
        fs::read(&db_path).unwrap(),
        hot_main_before,
        "foreign DB with hot rollback journal must stay byte-for-byte untouched"
    );
    assert_eq!(
        fs::read(&journal_path).unwrap(),
        hot_journal_before,
        "foreign hot rollback journal must stay byte-for-byte untouched"
    );
    assert_eq!(read_pending(lib.root()).unwrap(), pending_before);

    // 3. Missing and zero-byte main DB with empty `-journal` (with and without `-wal`),
    //    plus refusal-intact when `-journal` is non-empty.
    for (zero_main, with_wal) in [(false, false), (false, true), (true, false), (true, true)] {
        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);
        let _ = fs::remove_file(&journal_path);
        if zero_main {
            fs::write(&db_path, []).unwrap();
        }
        if with_wal {
            fs::write(&wal_path, b"stale-wal-with-journal").unwrap();
        }

        // 3a. Non-empty `-journal` with missing/zero main: refused intact everywhere.
        fs::write(&journal_path, b"nonempty-ambiguous-journal").unwrap();
        assert!(Index::health(lib.root()).is_err());
        assert!(Index::open_readonly(lib.root()).is_err());
        assert!(Index::open(lib.root()).is_err());
        assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
        assert_eq!(
            fs::read(&journal_path).unwrap(),
            b"nonempty-ambiguous-journal"
        );
        if with_wal {
            assert_eq!(fs::read(&wal_path).unwrap(), b"stale-wal-with-journal");
        }
        assert_eq!(db_path.exists(), zero_main);
        assert_eq!(read_pending(lib.root()).unwrap(), pending_before);

        // 3b. Cold 0-byte `-journal`: health reports Corrupt, held shared lock
        //     blocks with library_busy, and release recovers cleanly (including
        //     bootstrap on missing main!) with `-journal` removed.
        fs::write(&journal_path, []).unwrap();
        assert_eq!(
            Index::health(lib.root()).unwrap().database,
            IndexDatabase::Corrupt,
            "zero_main={zero_main} with_wal={with_wal}"
        );
        let shared =
            crate::lock::IndexAccessLock::acquire_shared(lib.root(), Duration::ZERO).unwrap();
        assert_eq!(
            Index::open(lib.root()).err().unwrap().code(),
            "library_busy"
        );
        assert_eq!(
            lib.write(|tx| Index::rebuild(tx)).unwrap_err().code(),
            "library_busy"
        );
        assert!(journal_path.is_file());
        if with_wal {
            assert_eq!(fs::read(&wal_path).unwrap(), b"stale-wal-with-journal");
        }
        drop(shared);

        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        assert!(!journal_path.exists(), "cold empty journal must be cleared");
        assert_eq!(
            Index::health(lib.root()).unwrap().database,
            IndexDatabase::Ready
        );
        // Re-mark pending for the next iteration.
        lib.write(|tx| tx.save_meeting(&m1)).unwrap();
    }

    // 3c. Missing main + cold 0-byte `-journal` also recovers via library
    //     bootstrap (`Library::write` calling `Index::open` when main is absent).
    {
        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);
        fs::write(&journal_path, []).unwrap();
        lib.write(|tx| tx.save_meeting(&m1)).unwrap();
        assert!(db_path.is_file(), "bootstrap must recreate missing main DB");
        assert!(
            !journal_path.exists(),
            "bootstrap must clear cold empty journal"
        );
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
    }

    // 3d. Corrupt 4 KiB main + nonempty `-journal` refuses intact without
    //     deleting `-journal`, whereas corrupt 4 KiB main + cold 0-byte
    //     `-journal` recovers cleanly.
    {
        let _ = fs::remove_file(&wal_path);
        let _ = fs::remove_file(&shm_path);
        let zero_4k = vec![0u8; 4096];
        fs::write(&db_path, &zero_4k).unwrap();
        fs::write(&journal_path, b"nonempty-journal-beside-corrupt-main").unwrap();
        assert!(Index::health(lib.root()).is_err());
        assert!(lib.write(|tx| Index::rebuild(tx)).is_err());
        assert_eq!(fs::read(&db_path).unwrap(), zero_4k);
        assert_eq!(
            fs::read(&journal_path).unwrap(),
            b"nonempty-journal-beside-corrupt-main"
        );

        fs::write(&journal_path, []).unwrap();
        assert_eq!(
            Index::health(lib.root()).unwrap().database,
            IndexDatabase::Corrupt
        );
        let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        assert!(!journal_path.exists());
    }

    // 4. Direct first-attempt rebuild (NO preceding `health` call!) on 4 KiB
    //    zeroed main + nonempty truncated WAL + absent SHM recovers cleanly.
    let (_tmp_direct, lib_direct) = setup();
    rebuild(&lib_direct);
    let direct_db = Index::path(lib_direct.root());
    let direct_wal = PathBuf::from(format!("{}-wal", direct_db.display()));
    let direct_shm = PathBuf::from(format!("{}-shm", direct_db.display()));
    let truncated_real_wal = {
        let conn = Connection::open(&direct_db).unwrap();
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .unwrap();
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             INSERT OR REPLACE INTO meta(key, value) VALUES ('wal_trunc', '1');",
        )
        .unwrap();
        let bytes = fs::read(&direct_wal).unwrap();
        bytes[..bytes.len().min(64)].to_vec()
    };
    for wal_seed in [
        b"truncated-wal-header".as_slice(),
        truncated_real_wal.as_slice(),
    ] {
        fs::write(&direct_db, vec![0u8; 4096]).unwrap();
        fs::write(&direct_wal, wal_seed).unwrap();
        let _ = fs::remove_file(&direct_shm);
        // Direct rebuild with NO prior `Index::health` call!
        let report = lib_direct.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!((report.meetings, report.people), (2, 3));
        let check: String = Connection::open(&direct_db)
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
    }

    // 5. A 32-byte real 4096-byte-page WAL appearing AFTER `pre_probe` (so
    //    visible in `open_rw_raw`'s pre-SQLite snapshot) beside a zeroed 4 KiB
    //    main must NOT be mistaken for a probe-created WAL: rebuild must refuse
    //    with main, incoming WAL, and pending evidence all intact.
    {
        let mut m1_direct = lib_direct.load_meeting(&mid(M1)).unwrap();
        m1_direct.title = Some("Keep pending for pre-open WAL".into());
        lib_direct.write(|tx| tx.save_meeting(&m1_direct)).unwrap();
        let pending_direct = read_pending(lib_direct.root()).unwrap();

        let wal_header_32 = truncated_real_wal[..32].to_vec();
        assert_eq!(wal_header_32.len(), 32);
        assert_eq!(
            u32::from_be_bytes(wal_header_32[8..12].try_into().unwrap()),
            4096
        );
        let zero_4k = vec![0u8; 4096];
        fs::write(&direct_db, &zero_4k).unwrap();
        let _ = fs::remove_file(&direct_wal);
        let _ = fs::remove_file(&direct_shm);

        let wal_dest = direct_wal.clone();
        let wal_bytes = wal_header_32.clone();
        AFTER_PRE_PROBE.set(Some(Box::new(move || {
            fs::write(&wal_dest, &wal_bytes).unwrap();
        })));

        assert!(
            lib_direct.write(|tx| Index::rebuild(tx)).is_err(),
            "rebuild must refuse when a 32-byte WAL appears between pre_probe and SQLite open"
        );
        assert_eq!(
            fs::read(&direct_db).unwrap(),
            zero_4k,
            "zeroed main DB must remain intact on pre-open WAL refusal"
        );
        assert_eq!(
            fs::read(&direct_wal).unwrap(),
            wal_header_32,
            "incoming pre-open WAL must remain intact on refusal"
        );
        assert_eq!(
            read_pending(lib_direct.root()).unwrap(),
            pending_direct,
            "pending evidence must remain intact on pre-open WAL refusal"
        );
    }
}

#[cfg(unix)]
#[test]
fn corrupt_probe_preserves_same_process_reader_posix_locks() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let (_tmp, lib) = setup();
    rebuild(&lib);
    let db_path = Index::path(lib.root());
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));

    // Corrupt late pages (after `meetings`) and remove `-wal`/`-shm` so
    // `rebuild_from_files` captures `pre_probe` with `-shm` absent, then a
    // concurrent same-process reader opens `meetings` (mapping `-shm` and
    // taking POSIX `fcntl` WAL_READ_LOCK on bytes 120..128) right before
    // `rebuild_db_once` hits `SQLITE_CORRUPT` and enters
    // `corrupt_with_probe_sidecars`. Opening and closing a separate FD on
    // `main` or `-shm` inside `corrupt_with_probe_sidecars` would drop the
    // live reader's POSIX record locks on Unix.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let mut bytes = fs::read(&db_path).unwrap();
    let page_size = u16::from_be_bytes([bytes[16], bytes[17]]) as usize;
    let page_size = if page_size == 1 { 65536 } else { page_size };
    let total_len = bytes.len();
    assert!(total_len >= page_size * 5);
    for b in &mut bytes[(total_len - page_size * 2)..(total_len - page_size)] {
        *b = 0xFF;
    }
    fs::write(&db_path, &bytes).unwrap();
    let _ = fs::remove_file(&wal_path);
    let _ = fs::remove_file(&shm_path);

    let check_lock_from_child = |expect_locked: bool| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "index::tests::check_posix_lock_held_child_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("BS_LOCK_CHECK_SHM", &shm_path)
            .env("BS_LOCK_CHECK_PID", std::process::id().to_string())
            .env(
                "BS_LOCK_CHECK_EXPECT",
                if expect_locked { "1" } else { "0" },
            )
            .output()
            .expect("spawn child lock verifier");
        assert!(
            output.status.success(),
            "child POSIX lock check failed (expect_locked={expect_locked}):\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    };

    let live_reader: Arc<Mutex<Option<Index>>> = Arc::new(Mutex::new(None));
    let reader_slot = Arc::clone(&live_reader);
    let lib_root = lib.root().to_path_buf();
    let shm_for_hook = shm_path.clone();
    AFTER_PRE_PROBE.set(Some(Box::new(move || {
        // `pre_probe` saw `-shm` absent; now open a live same-process reader
        // so `-shm` exists and holds POSIX F_RDLCK when `corrupt_with_probe_sidecars` runs.
        let ro = Index::open_readonly(&lib_root).unwrap();
        ro.conn.execute_batch("BEGIN").unwrap();
        let count: i64 = ro
            .conn
            .query_row("SELECT count(*) FROM meetings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
        assert!(shm_for_hook.is_file(), "active WAL reader must map -shm");
        *reader_slot.lock().unwrap() = Some(ro);
    })));
    let corrupt_probe_ran = Arc::new(AtomicBool::new(false));
    let corrupt_probe_flag = Arc::clone(&corrupt_probe_ran);
    AFTER_CORRUPT_PROBE.set(Some(Box::new(move || {
        corrupt_probe_flag.store(true, Ordering::Release);
    })));

    // Rebuild opens a second connection while `live_reader` is active, hits
    // SQLITE_CORRUPT, runs `corrupt_with_probe_sidecars` with `pre_probe`
    // having `-shm` absent, drops `conn` + `shared`, and returns `library_busy`.
    let err = lib.write(|tx| Index::rebuild(tx)).unwrap_err();
    assert_eq!(err.code(), "library_busy");
    assert!(
        corrupt_probe_ran.load(Ordering::Acquire),
        "rebuild must have executed corrupt_with_probe_sidecars before library_busy"
    );

    // Child MUST STILL see our PID holding POSIX F_RDLCK on `-shm` after the
    // failing corrupt probe AND after a same-process health check.
    check_lock_from_child(true);
    let _ = Index::health(lib.root());
    check_lock_from_child(true);

    // Reader finishes cleanly, lock releases, and rebuild now succeeds.
    {
        let ro = live_reader.lock().unwrap().take().unwrap();
        ro.conn.execute_batch("COMMIT").unwrap();
    }
    check_lock_from_child(false);
    let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!((report.meetings, report.people), (2, 3));
}

#[cfg(unix)]
#[test]
#[ignore = "child helper invoked by corrupt_probe_preserves_same_process_reader_posix_locks"]
fn check_posix_lock_held_child_helper() {
    use std::os::fd::AsRawFd as _;

    let shm_path = PathBuf::from(std::env::var_os("BS_LOCK_CHECK_SHM").unwrap());
    let expected_pid: libc::pid_t = std::env::var("BS_LOCK_CHECK_PID").unwrap().parse().unwrap();
    let expect_locked = std::env::var("BS_LOCK_CHECK_EXPECT").unwrap() == "1";

    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&shm_path)
        .unwrap();
    // SQLite WAL_READ_LOCK(0..4) occupies bytes 123..128 in -shm (`WALINDEX_LOCK_OFFSET = 120`,
    // total 8 lock bytes at 120..128).
    let mut found_pid = None;
    for offset in 120i64..128i64 {
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as _;
        fl.l_whence = libc::SEEK_SET as _;
        fl.l_start = offset as _;
        fl.l_len = 1;
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut fl) };
        assert_eq!(rc, 0, "fcntl(F_GETLK) failed");
        if fl.l_type != libc::F_UNLCK as libc::c_short && fl.l_pid == expected_pid {
            found_pid = Some((offset, fl.l_type, fl.l_pid));
            break;
        }
    }
    if expect_locked {
        assert!(
            found_pid.is_some(),
            "expected parent pid {expected_pid} to still hold a POSIX lock on {} bytes 120..128",
            shm_path.display()
        );
    } else {
        assert!(
            found_pid.is_none(),
            "expected parent pid {expected_pid} to have released POSIX locks, found {found_pid:?}"
        );
    }
}

#[test]
fn writer_durability_uses_wal_synchronous_full_in_production() {
    let tmp = tempfile::tempdir().unwrap();
    let prod_db = tmp.path().join("prod.sqlite");
    let conn = Connection::open(&prod_db).unwrap();
    configure_writer_durability(&conn, true).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    let sync: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert!(mode.eq_ignore_ascii_case("wal"), "mode={mode}");
    assert_eq!(sync, 2, "production WAL writer must use synchronous = FULL");

    // Test / test-no-fsync configuration stays OFF for fast test runs.
    let test_db = tmp.path().join("test.sqlite");
    let test_conn = Connection::open(&test_db).unwrap();
    configure_writer_durability(&test_conn, false).unwrap();
    let test_sync: i64 = test_conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!(test_sync, 0);

    let (_lib_tmp, lib) = setup();
    let opened = open_rw(lib.root()).unwrap();
    let opened_sync: i64 = opened
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!(opened_sync, 0, "test builds keep synchronous = OFF");
}

#[test]
fn refresh_people_meetings_batch_matches_single_person_across_all_branches() {
    let (_tmp, lib) = setup();
    rebuild(&lib);

    let mut idx = Index::open(lib.root()).unwrap();
    // Seed synthetic meetings covering every branch + malformed/negative prose.
    let conn = &idx.conn;
    for mid in [
        "m-b10001", "m-b10002", "m-b10003", "m-b10004", "m-b10005", "m-b10006", "m-b10007",
        "m-b10008", "m-b10009", "m-b10010", "m-b10011", "m-b10012",
    ] {
        conn.execute(
            "INSERT INTO meetings(id, dir, title, started_at, started_unix, duration_s, source, processing_status, window_revision)
             VALUES (?1, ?1, 'T', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00.000000000Z', 10.0, 'import', 'done', 'r1')",
            [mid],
        )
        .unwrap();
    }
    // 1. person_meetings line relation
    conn.execute(
        "INSERT INTO person_meetings(person_id, meeting_id, relation) VALUES ('p-100001', 'm-b10001', 'line')",
        [],
    )
    .unwrap();
    // 2. speakers
    conn.execute(
        "INSERT INTO speakers(meeting_id, speaker_id, person_id, assignment, talk_s) VALUES ('m-b10002', 'S0', 'p-100002', 'confirmed', 5.0)",
        [],
    )
    .unwrap();
    // 3. participants
    conn.execute(
        "INSERT INTO participants(meeting_id, person_id, is_self) VALUES ('m-b10003', 'p-100003', 0)",
        [],
    )
    .unwrap();
    // 4. enrichments.summary (standard token + triple-brace token + long malformed opener run)
    let malformed_hit = format!("{}{{{{p-100004}}}}", "{{{{".repeat(20_000));
    conn.execute(
        "INSERT INTO enrichments(meeting_id, provider, created_at, stale, revision, summary)
         VALUES ('m-b10004', 'local', '2026-01-01T00:00:00Z', 0, 'r1', ?1)",
        [&malformed_hit],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO enrichments(meeting_id, provider, created_at, stale, revision, summary)
         VALUES ('m-b10005', 'local', '2026-01-01T00:00:00Z', 0, 'r1', 'Nested {{{p-100005}}} brace')",
        [],
    )
    .unwrap();
    // 5. decisions.text and decisions.by_name (exact whole-field match)
    conn.execute(
        "INSERT INTO decisions(meeting_id, decision_id, ord, text, at_s, by_name)
         VALUES ('m-b10006', 'd1', 0, 'Ask {{p-100006}} next week', 1.0, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO decisions(meeting_id, decision_id, ord, text, at_s, by_name)
         VALUES ('m-b10007', 'd1', 0, 'Plain decision text', 1.0, '{{p-100007}}')",
        [],
    )
    .unwrap();
    // 6. actions.text and actions.owner_name (exact whole-field match)
    conn.execute(
        "INSERT INTO actions(meeting_id, action_id, ord, text, at_s, owner_name, status, status_source, stale)
         VALUES ('m-b10008', 'a1', 0, 'Ping {{p-100008}} soon', 1.0, NULL, 'open', 'llm', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO actions(meeting_id, action_id, ord, text, at_s, owner_name, status, status_source, stale)
         VALUES ('m-b10009', 'a1', 0, 'Plain action text', 1.0, '{{p-100009}}', 'open', 'llm', 0)",
        [],
    )
    .unwrap();
    // 7. template_results.markdown
    conn.execute(
        "INSERT INTO template_results(meeting_id, template_id, template_name, stale, revision, markdown)
         VALUES ('m-b10010', 't1', 'Notes', 0, 'r1', 'Summary for {{p-10000a}}.')",
        [],
    )
    .unwrap();
    // Negative cases in m-b10011: prefix-extended token and non-whole-field by_name/owner_name
    conn.execute(
        "INSERT INTO enrichments(meeting_id, provider, created_at, stale, revision, summary)
         VALUES ('m-b10011', 'local', '2026-01-01T00:00:00Z', 0, 'r1', 'Only {{p-10000499}} here')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO decisions(meeting_id, decision_id, ord, text, at_s, by_name)
         VALUES ('m-b10011', 'd1', 0, 'No token', 1.0, 'prefix {{p-100007}}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO actions(meeting_id, action_id, ord, text, at_s, owner_name, status, status_source, stale)
         VALUES ('m-b10011', 'a1', 0, 'No token', 1.0, '{{p-100009}} suffix', 'open', 'llm', 0)",
        [],
    )
    .unwrap();
    // Malformed unclosed braces in m-b10012 (must scan linearly with no match).
    let unclosed_braces = format!("{}{{{{p-100004", "{{{{".repeat(20_000));
    conn.execute(
        "INSERT INTO enrichments(meeting_id, provider, created_at, stale, revision, summary)
         VALUES ('m-b10012', 'local', '2026-01-01T00:00:00Z', 0, 'r1', ?1)",
        [&unclosed_braces],
    )
    .unwrap();

    let batch = [
        "p-100001", "p-100002", "p-100003", "p-100004", "p-100005", "p-100006", "p-100007",
        "p-100008", "p-100009", "p-10000a", "p-10000b", "p-10000c",
    ];
    let mut expected = BTreeSet::new();
    for &p in &batch {
        expected.extend(affected_meetings_for_people(conn, &[p]).unwrap());
    }
    let actual = affected_meetings_for_people(conn, &batch).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 10);
    assert!(!actual.contains("m-b10011"));
    assert!(!actual.contains("m-b10012"));

    // Duplicate single person takes the single-person path cleanly.
    assert_eq!(
        affected_meetings_for_people(conn, &["p-100004", "p-100004"]).unwrap(),
        BTreeSet::from(["m-b10004".to_owned()])
    );

    // End-to-end upsert_saved_people with a batch of renamed + brand-new contacts.
    let mut existing_people = people();
    existing_people[0].name = "Ana BatchRenamed".into();
    existing_people[1].name = "Bruno BatchRenamed".into();
    for i in 0..20usize {
        let pid = PersonId::parse(&format!("p-{:06x}", 0xab0000 + i)).unwrap();
        let mut extra = Person::new(pid, format!("New Contact {i}"));
        extra.hue = Some((i % 12) as u8);
        existing_people.push(extra);
    }
    lib.write(|tx| {
        for p in &existing_people {
            tx.save_person(p)?;
        }
        idx.upsert_saved_people(tx, &existing_people)
    })
    .unwrap();
    let ro = reader(&lib);
    assert!(
        ro.search_meetings(&text("BatchRenamed"))
            .unwrap()
            .iter()
            .any(|m| m.meeting_id == mid(M1))
    );
}
