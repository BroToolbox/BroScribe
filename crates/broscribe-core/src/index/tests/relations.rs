//! Person relations (layout 8): the meetings a person is related to, as
//! candidates for reading their files.

use super::*;
use crate::live_identity::{LiveAction, LiveAttribution, LiveOutcome, LiveRange};
use crate::schema::UtterancePerson;

fn live(decision: u64, person: &str, outcome: LiveOutcome, user_override: bool) -> LiveAttribution {
    LiveAttribution {
        turn_id: format!("t{decision}"),
        decision,
        action: LiveAction::Name,
        person_id: Some(pid(person)),
        range: LiveRange {
            track: "t0".into(),
            from_sample: 0,
            to_sample: 16_000,
            from: None,
            to: None,
        },
        from_s: None,
        to_s: None,
        supported: Vec::new(),
        outcome,
        at: ts("2026-11-15T10:00:00Z"),
        user_override,
        forget_fence: None,
    }
}

/// [`setup`]'s meetings plus: M1 segment 2 attributed to Caio by a line
/// correction; M2 with a live decision for Ana awaiting review, one for
/// Ana already applied and one for Caio the user settled.
fn related_meetings() -> Vec<Meeting> {
    let mut ms = meetings();
    let f = crate::ops::segment_fingerprint(&ms[0].segments[2]);
    ms[0].utterance_people.push(UtterancePerson {
        track: f.track,
        start: f.start,
        end: f.end,
        text_sha256: f.text_sha256,
        person_id: pid(CAIO),
        at: ts("2026-11-15T10:00:00Z"),
        live_decision: None,
    });
    ms[1].live_attributions = vec![
        live(1, ANA, LiveOutcome::Unmapped, false),
        live(2, ANA, LiveOutcome::Applied, false),
        live(3, CAIO, LiveOutcome::Conflicting, true),
    ];
    ms
}

fn save(lib: &Library, ms: &[Meeting]) {
    lib.write(|tx| {
        for m in ms {
            tx.save_meeting(m)?;
        }
        Ok(())
    })
    .unwrap();
}

fn relations(idx: &Index, person: &str) -> Vec<(String, Vec<PersonRelation>)> {
    idx.person_meeting_candidates(&pid(person))
        .unwrap()
        .into_iter()
        .map(|c| (c.meeting_id.to_string(), c.relations))
        .collect()
}

#[test]
fn person_relations_name_every_related_meeting_newest_first() {
    use PersonRelation::{Line, LiveReview, Participant, Speaker};
    let (_tmp, lib) = setup();
    save(&lib, &related_meetings());
    rebuild(&lib);
    let check = |idx: &Index| {
        // Ana: a confirmed speaker and a linked participant of M1, and an
        // open live decision in M2 (the applied one and M2's suggestion
        // name nobody).
        assert_eq!(
            relations(idx, ANA),
            [
                (M2.to_owned(), vec![LiveReview]),
                (M1.to_owned(), vec![Speaker, Participant]),
            ]
        );
        assert_eq!(
            relations(idx, BRUNO),
            [
                (M2.to_owned(), vec![Speaker]),
                (M1.to_owned(), vec![Speaker])
            ]
        );
        // Caio: the corrected line; his settled live decision and M1's
        // suggestion are not relations.
        assert_eq!(relations(idx, CAIO), [(M1.to_owned(), vec![Line])]);
        assert!(relations(idx, "p-dddddd").is_empty());
        let c = &idx.person_meeting_candidates(&pid(ANA)).unwrap()[0];
        assert_eq!(c.started_at, ts("2026-11-12T09:00:00Z"));
    };
    check(&reader(&lib));

    // Incremental writes give the same rows as the rebuild.
    let mut idx = Index::open(lib.root()).unwrap();
    lib.write(|tx| {
        for m in related_meetings() {
            idx.upsert_meeting(tx, &m)?;
        }
        Ok(())
    })
    .unwrap();
    check(&idx);
    check(&reader(&lib));

    // Settling Ana's open decision takes the relation away; removing the
    // meeting's rows takes all of them.
    let mut m2 = related_meetings().remove(1);
    m2.live_attributions[0].user_override = true;
    lib.write(|tx| {
        tx.save_meeting(&m2)?;
        idx.upsert_meeting(tx, &m2)
    })
    .unwrap();
    assert_eq!(
        relations(&reader(&lib), ANA),
        [(M1.to_owned(), vec![Speaker, Participant])]
    );
    lib.write(|tx| idx.remove_meeting(tx, &mid(M1))).unwrap();
    assert!(relations(&reader(&lib), ANA).is_empty());
    assert!(relations(&reader(&lib), CAIO).is_empty());
}

#[test]
fn upgraded_indexes_refuse_person_relations_until_rebuilt() {
    let (_tmp, lib) = setup();
    save(&lib, &related_meetings());
    rebuild(&lib);
    let before = reader(&lib).read_revision().unwrap();
    downgrade_to_v7(&lib);
    assert!(pending(&lib).rebuild, "an older layout needs a rebuild");

    // A reader upgrades it in place: the new table is empty, and saying so
    // would pass missing relations off as none.
    let idx = reader(&lib);
    assert_eq!(idx.version, INDEX_SCHEMA_VERSION);
    assert_ne!(idx.read_revision().unwrap().instance, before.instance);
    let err = idx.person_meeting_candidates(&pid(ANA)).unwrap_err();
    assert_eq!(err.code(), "schema");
    assert!(err.to_string().contains("broscribe index rebuild"));
    drop(idx);
    assert!(pending(&lib).rebuild);

    // Indexing one meeting does not backfill the others.
    let mut idx = Index::open(lib.root()).unwrap();
    lib.write(|tx| idx.upsert_meeting(tx, &related_meetings()[0]))
        .unwrap();
    assert_eq!(
        reader(&lib)
            .person_meeting_candidates(&pid(ANA))
            .unwrap_err()
            .code(),
        "schema"
    );
    assert!(pending(&lib).rebuild);

    // The repair rebuilds and every relation is back.
    let report = lib.write(Index::repair_pending).unwrap();
    assert!(report.rebuilt.is_some());
    assert!(pending(&lib).is_current());
    assert_eq!(relations(&reader(&lib), ANA).len(), 2);
    assert_eq!(relations(&reader(&lib), CAIO).len(), 1);
}

/// Person reads use the relations, never the transcript's rows, and an
/// index that still waits for its rebuild answers the same without them.
#[test]
fn person_queries_answer_alike_from_relations_and_source_rows() {
    let (_tmp, lib) = setup();
    save(&lib, &related_meetings());
    rebuild(&lib);
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    let rename = |name: &str| {
        let mut caio = people().remove(2);
        caio.name = name.into();
        let mut idx = Index::open(lib.root()).unwrap();
        lib.write(|tx| idx.upsert_person(tx, &caio)).unwrap();
        let hits = idx.search_meetings(&text(name)).unwrap();
        assert_eq!(meeting_keys(&hits), [M1], "{name}");
        assert_eq!(hits[0].matched_person.as_deref(), Some(name));
    };
    let check = || {
        let idx = reader(&lib);
        for (who, expected) in [
            // M2 only holds a live decision about Ana to review.
            (ANA, vec![M1]),
            ("aninha", vec![M1]),
            ("ana@example.com", vec![M1]),
            (BRUNO, vec![M2, M1]),
            // One corrected line; a participant without a profile.
            (CAIO, vec![M1]),
            ("dora guest", vec![M1]),
            ("dora@example.net", vec![M1]),
            ("nobody", vec![]),
        ] {
            let q = person(who);
            assert_eq!(meeting_keys(&idx.search_meetings(&q).unwrap()), expected);
            let page = idx.search_meetings_page(&q, &CursorRequest::first(9));
            assert_eq!(meeting_keys(&page.unwrap().items), expected, "{who}");
        }
    };
    conn.execute("INSERT INTO meta VALUES ('rebuild_required', 'test')", [])
        .unwrap();
    check();
    rename("Unrelated");
    conn.execute("DELETE FROM meta WHERE key = 'rebuild_required'", [])
        .unwrap();
    conn.execute("UPDATE utterances SET person_id = NULL", [])
        .unwrap();
    check();
    rename("Related");
}

fn guest(name: &str, email: Option<&str>) -> Participant {
    Participant {
        name: Some(name.into()),
        email: email.map(Into::into),
        ..Default::default()
    }
}

/// The person matching both words is named, not one whose address repeats a
/// word, nor one matching a single word because the other person's words are
/// split between their roster entry and their profile.
#[test]
fn a_full_name_outweighs_a_repeated_first_name() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    let mut green = people().remove(2);
    green.name = "A. Green".into();
    lib.write(|tx| idx.upsert_person(tx, &green)).unwrap();
    let linked = Participant {
        person_id: Some(green.id),
        ..guest("Ann", Some("ann@example.net"))
    };
    let repeated = |email| vec![guest("Ann Brown", Some(email)), guest("Ann Green", None)];
    let mut m = meetings().remove(0);
    let q = text("ann green");
    for (guests, expected) in [
        (repeated("ann.brown@example.net"), "Ann Green"),
        (repeated("ann@ann.example"), "Ann Green"),
        (vec![guest("Beth Green", None), linked], "A. Green"),
    ] {
        m.participants = guests;
        for _ in 0..2 {
            lib.write(|tx| idx.upsert_meeting(tx, &m)).unwrap();
            let page = idx.search_meetings_page(&q, &CursorRequest::first(9));
            for hits in [idx.search_meetings(&q).unwrap(), page.unwrap().items] {
                let named = hits[0].matched_person.as_deref();
                assert_eq!(named, Some(expected), "{:?}", m.participants);
            }
            m.participants.reverse();
        }
    }
}

/// A people match names the person whose text matched, never someone whose
/// name only contains the words.
#[test]
fn a_people_match_names_the_person_it_highlights() {
    let (_tmp, lib) = setup();
    let mut idx = index_incrementally(&lib);
    let mut m = meetings().remove(0);
    m.participants = vec![
        guest("Joanne Red", None),
        guest("Ann Green", Some("green@example.net")),
        guest("Zélia Blue", None),
        Participant {
            email: Some("ana@example.com".into()),
            person_id: Some(pid(ANA)),
            ..Default::default()
        },
    ];
    for _ in 0..2 {
        lib.write(|tx| idx.upsert_meeting(tx, &m)).unwrap();
        for (words, expected) in [
            ("ann", Some("Ann Green")),
            ("joanne", Some("Joanne Red")),
            ("ann green", Some("Ann Green")),
            ("green@example.net", Some("Ann Green")),
            ("zelia", Some("Zélia Blue")),
            ("ana@example.com", Some("Ana Example")),
            // Named as a speaker only.
            ("bruno", Some("Bruno Sample")),
            // One match across two people is neither's.
            ("red-ann", None),
            ("example-bruno", None),
        ] {
            let hits = idx.search_meetings(&text(words)).unwrap();
            let named = hits.first().and_then(|h| h.matched_person.as_deref());
            assert_eq!(named, expected, "{words}");
        }
        m.participants.reverse();
    }
}

/// One meeting's actions leave out a manual one without a meeting and one
/// whose meeting is not indexed.
#[test]
fn one_meetings_actions_are_only_its_own() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let conn = Connection::open(Index::path(lib.root())).unwrap();
    for (id, meeting) in [("a1", Some(M1)), ("a2", None), ("a3", Some("m-00dead"))] {
        conn.execute(
            "INSERT INTO manual_actions(action_id, text, meeting_id, status, created_at,
                                        created_key, revision)
             VALUES (?1, 'Send notes', ?2, 'open', '2026-11-10T10:00:00Z', '', 'r')",
            params![id, meeting],
        )
        .unwrap();
    }
    let ids = |meeting: Option<&str>| -> Vec<String> {
        let q = ActionQuery {
            meeting: meeting.map(mid),
            ..Default::default()
        };
        let items = reader(&lib).list_actions(&q).unwrap();
        items.into_iter().map(|a| a.action_id).collect()
    };
    assert_eq!(ids(None).len(), 3);
    assert_eq!(ids(Some(M1)), ["a1"]);
    assert!(ids(Some("m-00dead")).is_empty());
}

#[test]
fn last_shared_meeting_fits_both_the_event_and_the_meeting() {
    use crate::schema::{ActionStatus, ImportKind, ProcessingStatus};
    let (_tmp, lib) = setup();
    let mut ms = related_meetings();
    let action = |id: &str, status: ActionStatus| serde_json::json!({"id": id, "text": format!("Synthetic {id}"), "status": status});
    ms[0].enrichment = Some(
        serde_json::from_value(serde_json::json!({
            "provider": "synthetic", "created_at": "2026-11-10T14:00:00Z",
            "actions": [
                action("a1", ActionStatus::Done),
                action("a2", ActionStatus::Open),
                action("a3", ActionStatus::Open),
                action("a4", ActionStatus::Open),
                action("a5", ActionStatus::Open),
            ],
        }))
        .unwrap(),
    );
    // Written after Caio's line was corrected.
    let revision = crate::ops::attribution_revision(&ms[0]);
    ms[0].enrichment.as_mut().unwrap().attribution_revision = revision;
    for m in &mut ms {
        m.processing.status = ProcessingStatus::Done;
    }
    // Bruno is the user, who counts nowhere.
    ms[1].speakers[1] = speaker(2, Some(CAIO), Assignment::Confirmed, 30.0, None);
    let index = |ms: &[Meeting]| {
        save(&lib, ms);
        rebuild(&lib);
    };
    index(&ms);
    let last = |known: &[&str], guests| {
        let known = known.iter().map(|person| pid(person)).collect();
        let now = ts("2026-11-20T09:00:00Z");
        let idx = reader(&lib);
        idx.last_shared_meeting(&known, guests, &now).unwrap()
    };
    let id = |known: &[&str], guests| last(known, guests).map(|last| last.meeting_id);
    // M2 was a one-to-one with Caio.
    assert_eq!(id(&[CAIO], 1), Some(mid(M2)));
    assert_eq!(id(&[CAIO], 2), None, "one known guest and a stranger");
    // M1 identifies Ana and Caio. In the newer M2, Ana is only a live name waiting for
    // review.
    let shared = last(&[ANA, CAIO], 2).unwrap();
    assert_eq!(shared.meeting_id, mid(M1));
    assert_eq!(shared.title.as_deref(), Some("Roadmap review"));
    let open: Vec<_> = shared.open_actions.iter().map(|a| &*a.action_id).collect();
    assert_eq!(open, ["a2", "a3", "a4"]);
    assert_eq!(id(&[ANA, CAIO], 4), None, "as many strangers");
    assert_eq!(id(&[ANA], 1), None, "one of the two in M1");
    assert_eq!(id(&[], 0), None);

    // A newer summary no longer has this action.
    ms[0].enrichment.as_mut().unwrap().actions[1].stale = true;
    index(&ms);
    let open = last(&[ANA, CAIO], 2).unwrap().open_actions;
    let open: Vec<_> = open.iter().map(|a| &*a.action_id).collect();
    assert_eq!(open, ["a3", "a4", "a5"]);
    ms[0].enrichment.as_mut().unwrap().stale = true;
    index(&ms);
    assert_eq!(last(&[ANA, CAIO], 2).unwrap().open_actions, []);

    let m2 = ms[1].clone();
    let user = || speaker(1, Some(BRUNO), Assignment::Confirmed, 200.0, None);
    let caio = || speaker(2, Some(CAIO), Assignment::Confirmed, 30.0, None);
    let ana = || speaker(3, Some(ANA), Assignment::Confirmed, 30.0, None);
    let unnamed = || speaker(3, None, Assignment::None, 20.0, None);
    let guest = Participant {
        name: Some("Caio Demo".into()),
        ..Default::default()
    };
    for (what, speakers, participants, fits) in [
        (
            "an extra voice without a name",
            vec![user(), caio(), unnamed()],
            vec![],
            true,
        ),
        (
            "an import without the user's voice",
            vec![caio()],
            vec![],
            true,
        ),
        (
            "a guest who was named later",
            vec![caio()],
            vec![guest],
            true,
        ),
        (
            "two others, one of them invited now",
            vec![caio(), ana()],
            vec![],
            false,
        ),
        ("nobody identified", vec![unnamed()], vec![], false),
    ] {
        (ms[1].speakers, ms[1].participants) = (speakers, participants);
        ms[1].source = match what.contains("import") {
            true => Source::Import,
            false => Source::Recording,
        };
        ms[1].live_attributions.clear();
        index(&ms);
        assert_eq!(id(&[CAIO], 1), fits.then(|| mid(M2)), "{what}");
    }
    ms[1] = m2.clone();
    for status in [
        ProcessingStatus::Queued,
        ProcessingStatus::Analyzed,
        ProcessingStatus::Provisional,
        ProcessingStatus::Failed,
    ] {
        ms[1].processing.status = status;
        index(&ms);
        assert_eq!(id(&[CAIO], 1), None, "{status:?}");
    }
    ms[1] = m2.clone();
    ms[1].import_kind = ImportKind::OtherAudio;
    index(&ms);
    assert_eq!(id(&[CAIO], 1), None, "other audio");
    ms[1] = m2;
    ms[1].started_at = ts("2026-11-21T09:00:00Z");
    index(&ms);
    assert_eq!(id(&[CAIO], 1), None, "a date still to come");
}
