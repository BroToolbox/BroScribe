//! Template results in the index (design §7.1, layout 6).

use std::collections::BTreeMap;

use super::*;
use crate::schema::TemplateResult;

fn result(id: &str, name: &str, markdown: &str, line_people: &[(&str, &str)]) -> TemplateResult {
    TemplateResult {
        template_id: id.into(),
        template_name: name.into(),
        instructions_sha256: "0".repeat(64),
        provider: "fake".into(),
        model: None,
        requested_model: None,
        model_reported: false,
        created_at: ts("2026-11-15T10:00:00-03:00"),
        revision: String::new(),
        attribution_revision: String::new(),
        line_people: line_people
            .iter()
            .map(|(l, p)| ((*l).to_owned(), pid(p)))
            .collect::<BTreeMap<_, _>>(),
        stale: false,
        markdown: markdown.into(),
    }
}

const TEMPLATES: &[GeneratedKind] = &[GeneratedKind::Template];

/// Meeting 1 with one template result naming speaker 1 and, through its own
/// line label, Caio (whom the meeting names nowhere else).
fn with_template(lib: &Library) -> Meeting {
    let mut m = meetings().remove(0);
    m.set_template_result(result(
        "bant",
        "BANT insights",
        "## Need\n{{S1}} needs the café launch soon; {{P1}} holds the purse strings.",
        &[("P1", CAIO)],
    ));
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    m
}

fn template_ids(hits: &[GeneratedHit]) -> Vec<(String, String)> {
    hits.iter()
        .map(|h| (h.meeting_id.to_string(), h.template_id.clone().unwrap()))
        .collect()
}

#[test]
fn template_results_are_searchable_with_current_names() {
    let (_tmp, lib) = setup();
    with_template(&lib);
    rebuild(&lib);
    let idx = reader(&lib);
    let hits = idx
        .search_generated(TEMPLATES, "cafe", false, None)
        .unwrap();
    assert_eq!(template_ids(&hits), [(M1.to_owned(), "bant".to_owned())]);
    let hit = &hits[0];
    assert_eq!(
        (hit.kind, hit.template_name.as_deref()),
        (GeneratedKind::Template, Some("BANT insights"))
    );
    assert!(hit.snippet.contains("**café**"), "{}", hit.snippet);
    assert!(hit.snippet.contains("Ana Example"), "{}", hit.snippet);
    // The line label resolves through the result's own map.
    assert_eq!(
        template_ids(
            &idx.search_generated(TEMPLATES, "Caio purse", false, None)
                .unwrap()
        )
        .len(),
        1
    );
    // Utterance search is unchanged; nothing to find for blank text.
    assert!(
        idx.search_generated(TEMPLATES, "  ", false, None)
            .unwrap()
            .is_empty()
    );
    assert!(
        idx.search_generated(TEMPLATES, "budget", false, None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(idx.search(&text("budget")).unwrap().len(), 3);
}

#[test]
fn renaming_a_person_named_only_by_a_template_result_refreshes_it() {
    let (_tmp, lib) = setup();
    rebuild(&lib);
    let m = with_template(&lib);
    let mut idx = Index::open(lib.root()).unwrap();
    lib.write(|tx| idx.upsert_meeting(tx, &m)).unwrap();
    assert!(
        reader(&lib)
            .search_generated(TEMPLATES, "Renamed", false, None)
            .unwrap()
            .is_empty()
    );
    let mut caio = people().remove(2);
    caio.name = "Caio Renamed".into();
    lib.write(|tx| {
        tx.save_person(&caio)?;
        idx.upsert_person(tx, &caio)
    })
    .unwrap();
    let hits = reader(&lib)
        .search_generated(TEMPLATES, "Renamed", false, None)
        .unwrap();
    assert_eq!(template_ids(&hits), [(M1.to_owned(), "bant".to_owned())]);
    // A rebuild from the files gives the same rows.
    rebuild(&lib);
    assert_eq!(
        template_ids(
            &reader(&lib)
                .search_generated(TEMPLATES, "Renamed", false, None)
                .unwrap()
        ),
        template_ids(&hits)
    );

    // Results the meeting no longer has leave the index with it.
    let mut m = lib.load_meeting(&mid(M1)).unwrap();
    m.template_results.clear();
    lib.write(|tx| {
        tx.save_meeting(&m)?;
        idx.upsert_meeting(tx, &m)
    })
    .unwrap();
    assert!(
        reader(&lib)
            .search_generated(TEMPLATES, "Renamed", false, None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_summary_is_found_by_its_own_words_with_current_names_and_its_stale_mark() {
    let (_tmp, lib) = setup();
    let mut m = with_template(&lib);
    m = with_enrichment(m, "fake", None, None, false, "2026-11-10T12:00:00Z");
    let enrichment = m.enrichment.as_mut().unwrap();
    enrichment.summary = "## Risks\n**Renewal** risk: {{S1}} agreed to delay the launch".into();
    enrichment.stale = true;
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);

    let idx = reader(&lib);
    let find = |kind, words, prefix| idx.search_generated(&[kind], words, prefix, None).unwrap();
    let hits = find(GeneratedKind::Summary, "renewal ana", false);
    assert_eq!(hits.len(), 1);
    // The summary's own marks are not taken for the words found.
    assert_eq!(
        hits[0].snippet,
        "Risks **Renewal** risk: **Ana** Example agreed to delay the launch"
    );
    assert!(hits[0].stale);
    assert_eq!(hits[0].meeting_title.as_deref(), Some("Roadmap review"));
    assert_eq!(
        (&hits[0].template_id, &hits[0].template_name),
        (&None, &None)
    );
    assert!(find(GeneratedKind::Template, "renewal", false).is_empty());
    assert!(find(GeneratedKind::Summary, "purse", false).is_empty());
    // Only a person who is typing finds an unfinished word.
    assert!(find(GeneratedKind::Summary, "renew", false).is_empty());
    assert_eq!(find(GeneratedKind::Summary, "renew", true).len(), 1);
    // Both speak of the launch; the page holds one of each kind.
    let page = idx.search_generated_page("laun", 9, None).unwrap();
    let templates = page
        .items
        .iter()
        .filter(|hit| hit.kind == GeneratedKind::Template);
    assert_eq!((page.items.len(), templates.count()), (2, 1));
    drop(idx);

    let mut ana = people().remove(0);
    ana.name = "Ana Renamed".into();
    let mut writer = Index::open(lib.root()).unwrap();
    lib.write(|tx| {
        tx.save_person(&ana)?;
        writer.upsert_person(tx, &ana)
    })
    .unwrap();
    let hits = writer.search_generated(&[GeneratedKind::Summary], "renamed", false, None);
    assert_eq!(hits.unwrap().len(), 1);
}

#[test]
fn a_snippet_is_plain_text_with_only_the_words_found_marked() {
    let (_tmp, lib) = setup();
    let mut m = with_template(&lib);
    m.template_results.clear();
    for (id, markdown) in [
        ("bold-italic", "They flagged ***renewal*** as urgent"),
        ("italic", "* They flagged *renewal risk* for Q4"),
        (
            "table",
            "|Item|Owner|\n|:---|---:|\n| --- | --- |\n|Renewal|Ana - ops|",
        ),
    ] {
        m.set_template_result(result(id, "Recap", markdown, &[]));
    }
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let hits = reader(&lib)
        .search_generated(TEMPLATES, "renewal", false, None)
        .unwrap();
    let mut found: Vec<_> = hits.iter().map(|hit| hit.snippet.as_str()).collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            "Item Owner **Renewal** Ana - ops",
            "They flagged **renewal** as urgent",
            "They flagged **renewal** risk for Q4",
        ]
    );
}

#[test]
fn generated_pages_hold_every_match_once_when_ranks_tie() {
    let (_tmp, lib) = setup();
    let mut m = with_template(&lib);
    m.template_results.clear();
    for n in 0..5 {
        m.set_template_result(result(&format!("t{n}"), "Recap", "Orbit budget", &[]));
    }
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    rebuild(&lib);
    let idx = reader(&lib);
    // Same folded words, but FTS ranks a phrase and two AND terms differently.
    let first = idx.search_generated_page("orbit-budget", 2, None).unwrap();
    let cursor = first.next_cursor.as_ref().unwrap();
    assert!(matches!(
        idx.search_generated_page("orbit budget", 2, Some(cursor)),
        Err(error) if error.code() == CURSOR_MISMATCH
    ));
    let mut found = Vec::new();
    let mut after = None;
    loop {
        let page = idx
            .search_generated_page("orbit", 2, after.as_ref())
            .unwrap();
        found.extend(template_ids(&page.items).into_iter().map(|(_, id)| id));
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(found, ["t0", "t1", "t2", "t3", "t4"]);
}

#[test]
fn generated_rows_deferred_join_matches_eager_order_ties_orphans_pending_and_paging() {
    use rusqlite::{params_from_iter, types::Value};

    let (_tmp, lib) = setup();
    let mut m1 = with_enrichment(
        with_template(&lib),
        "fake",
        None,
        None,
        false,
        "2026-11-10T12:00:00Z",
    );
    m1.template_results.clear();
    m1.enrichment.as_mut().unwrap().summary = "Orbit launch summary".into();
    m1.enrichment.as_mut().unwrap().stale = false;
    m1.set_template_result(result("t-a", "Alpha", "Orbit budget tie", &[]));
    let mut stale_tpl = result("t-b", "Beta", "Orbit budget tie", &[]);
    stale_tpl.stale = true;
    m1.set_template_result(stale_tpl);
    m1.set_template_result(result("t-c", "Gamma", "Orbit orbit orbit dense", &[]));
    m1.notes = vec![crate::schema::Note {
        at_s: 10.0,
        text: "Orbit note at ten".into(),
    }];
    m1.notes_body = Some("Orbit saved note".into());
    m1.bookmarks = vec![crate::schema::Bookmark {
        at_s: 20.0,
        label: Some("Orbit bookmark".into()),
    }];

    let mut m2 = with_enrichment(
        lib.load_meeting(&mid(M2)).unwrap(),
        "fake",
        None,
        None,
        false,
        "2026-11-11T12:00:00Z",
    );
    m2.enrichment.as_mut().unwrap().summary = "Orbit launch summary".into();
    m2.enrichment.as_mut().unwrap().stale = true;
    m2.set_template_result(result("t-a", "Alpha Two", "Orbit budget tie", &[]));
    m2.notes_body = Some("Orbit second meeting saved note".into());
    lib.write(|tx| {
        tx.save_meeting(&m1)?;
        tx.save_meeting(&m2)
    })
    .unwrap();
    rebuild(&lib);

    // Inject orphan FTS rows that rank ahead of real rows (high term count)
    // across template, summary, note, and bookmark kinds (including rows whose
    // meeting_id has no row in `meetings`) to verify all orphans are excluded
    // BEFORE counting LIMIT.
    {
        let rw = Index::open(lib.root()).unwrap();
        rw.conn
            .execute(
                "INSERT INTO enrichment_fts(meeting_id, kind, item_id, text)
                 VALUES (?1, 'template', 'orphan-tpl', 'orbit orbit orbit orbit orbit orbit')",
                [m1.id.as_str()],
            )
            .unwrap();
        rw.conn
            .execute(
                "INSERT INTO enrichment_fts(meeting_id, kind, item_id, text)
                 VALUES ('m-999999', 'summary', '', 'orbit orbit orbit orbit orbit')",
                [],
            )
            .unwrap();
        rw.conn
            .execute(
                "INSERT INTO enrichment_fts(meeting_id, kind, item_id, text)
                 VALUES ('m-999998', 'note', 'n-orphan 5', 'orbit orbit orbit orbit orbit orbit')",
                [],
            )
            .unwrap();
        rw.conn
            .execute(
                "INSERT INTO enrichment_fts(meeting_id, kind, item_id, text)
                 VALUES ('m-999998', 'bookmark', 'b-orphan 7', 'orbit orbit orbit orbit orbit')",
                [],
            )
            .unwrap();
    }

    let idx = reader(&lib);
    let all_kinds = [
        GeneratedKind::Summary,
        GeneratedKind::Template,
        GeneratedKind::Note,
        GeneratedKind::Bookmark,
        GeneratedKind::SavedNote,
    ];

    // Check candidate SQL & EXPLAIN QUERY PLAN: ranking must stay narrow and
    // never touch prose/metadata tables (`template_results`, `enrichments`,
    // `meetings`).
    let q = crate::index::enrichment::label_fts_query("orbi", true).unwrap();
    let plan_sql =
        Index::generated_candidates_sql(&all_kinds, q.clone(), None, &PendingRepair::default())
            .unwrap();
    for forbidden in ["template_results", "enrichments", "meetings"] {
        assert!(
            !plan_sql.text.contains(forbidden),
            "candidate SQL must defer {forbidden}: {}",
            plan_sql.text
        );
    }
    let plan_rows: Vec<String> = {
        let mut stmt = idx
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", plan_sql.text))
            .unwrap();
        stmt.query_map(params_from_iter(plan_sql.params.iter()), |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert!(
        !plan_rows.iter().any(|d| {
            d.contains("template_results") || d.contains("enrichments") || d.contains("meetings")
        }),
        "candidate query plan must not eagerly join prose/meeting tables: {plan_rows:#?}"
    );

    // Check snippet SQL EXPLAIN QUERY PLAN: unary `+f.rowid IN (...)` must keep
    // ONE bounded FTS5 range scan (`BETWEEN`) with a `LIST SUBQUERY` filter
    // instead of driving per-rowid `MATCH` lookups from `json_each`.
    let snippet_sql = Index::generated_snippets_sql();
    assert!(
        snippet_sql.contains("+f.rowid IN (SELECT value FROM json_each(?4))"),
        "snippet SQL must suppress FTS5 rowid-equality IN rewrite: {snippet_sql}"
    );
    let snippet_plan: Vec<String> = {
        let mut stmt = idx
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {snippet_sql}"))
            .unwrap();
        stmt.query_map(params![q, 1i64, 100i64, "[1,2,3]"], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let fts_desc = snippet_plan
        .first()
        .and_then(|d| d.split_once("SCAN f VIRTUAL TABLE INDEX "))
        .map(|(_, idx)| idx)
        .unwrap_or_else(|| {
            panic!("snippet query must drive from ONE bounded FTS5 scan: {snippet_plan:#?}")
        });
    assert!(
        fts_desc.contains('<') && fts_desc.contains('>'),
        "snippet FTS5 scan must keep both BETWEEN range bounds ('<' and '>'): {snippet_plan:#?}"
    );
    assert!(
        !fts_desc.contains('='),
        "snippet FTS5 scan must not rewrite +f.rowid IN (...) to rowid equality ('='): {snippet_plan:#?}"
    );
    assert!(
        snippet_plan.iter().any(|d| d.contains("LIST SUBQUERY")),
        "json_each rowid list must be evaluated as a filter LIST SUBQUERY: {snippet_plan:#?}"
    );

    // Reference eager-join query representing exact ordering & orphan semantics.
    let eager_expected = |conn: &Connection,
                          pending: &PendingRepair|
     -> Vec<(String, String, Option<String>, bool)> {
        let kinds_json = serde_json::to_string(&all_kinds).unwrap();
        let pending_json = serde_json::to_string(
            &pending
                .meetings
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let mut stmt = conn
            .prepare(
                "WITH hits AS MATERIALIZED (
                   SELECT f.rowid AS fts_row, bm25(enrichment_fts) AS score,
                          f.meeting_id AS mid, f.kind || ':' || f.item_id AS item,
                          t.template_name AS name,
                          CASE WHEN f.kind IN ('summary', 'template')
                            THEN coalesce(t.stale, e.stale) ELSE 0 END AS stale
                   FROM enrichment_fts f
                   JOIN meetings m ON m.id = f.meeting_id
                   LEFT JOIN template_results t ON f.kind = 'template'
                     AND t.meeting_id = f.meeting_id AND t.template_id = f.item_id
                   LEFT JOIN enrichments e ON f.kind = 'summary' AND e.meeting_id = f.meeting_id
                   WHERE enrichment_fts MATCH ?1
                     AND f.kind IN (SELECT value FROM json_each(?2))
                     AND (f.kind IN ('summary', 'template')
                       OR (NOT ?4 AND f.meeting_id NOT IN (SELECT value FROM json_each(?3))))
                 )
                 SELECT mid, item, name, stale FROM hits
                 WHERE stale IS NOT NULL
                 ORDER BY score, mid, item",
            )
            .unwrap();
        stmt.query_map(
            params_from_iter([
                Value::Text(q.clone()),
                Value::Text(kinds_json),
                Value::Text(pending_json),
                Value::Integer(pending.rebuild.into()),
            ]),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, bool>(3)?)),
        )
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };

    let summarize = |hits: &[GeneratedHit]| -> Vec<(String, String, Option<String>, bool)> {
        hits.iter()
            .map(|h| {
                (
                    h.meeting_id.as_str().to_owned(),
                    h.key.clone(),
                    h.template_name.clone(),
                    h.stale,
                )
            })
            .collect()
    };

    let expected_all = eager_expected(&idx.conn, &PendingRepair::default());
    assert_eq!(
        expected_all.len(),
        10,
        "10 valid hits across m1+m2 (4 orphans excluded)"
    );

    // Prove identical ordering and pagination under BOTH default scans and
    // `PRAGMA reverse_unordered_selects = ON`.
    for reverse in [false, true] {
        idx.conn
            .execute_batch(if reverse {
                "PRAGMA reverse_unordered_selects = ON"
            } else {
                "PRAGMA reverse_unordered_selects = OFF"
            })
            .unwrap();

        let direct = idx
            .search_generated(&all_kinds, "orbi", true, None)
            .unwrap();
        assert_eq!(
            summarize(&direct),
            expected_all,
            "reverse_unordered_selects={reverse} direct search diverged"
        );
        assert!(direct.iter().all(|h| !h.snippet.is_empty()));

        for page_size in [1usize, 2, 3, 5, 20] {
            let mut collected = Vec::new();
            let mut after = None;
            loop {
                let page = idx
                    .search_generated_page("orbi", page_size, after.as_ref())
                    .unwrap();
                if page.next_cursor.is_some() {
                    assert_eq!(
                        page.items.len(),
                        page_size,
                        "reverse={reverse} page_size={page_size} must stay full despite leading orphans"
                    );
                }
                collected.extend(page.items);
                after = page.next_cursor;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(
                summarize(&collected),
                expected_all,
                "reverse={reverse} page_size={page_size} diverged from eager reference ordering"
            );
        }
    }

    // Empty result and orphan-only result must handle empty winners cleanly.
    assert!(
        idx.search_generated_page("zzzznonexistent", 5, None)
            .unwrap()
            .items
            .is_empty()
    );
    {
        let rw = Index::open(lib.root()).unwrap();
        rw.conn
            .execute(
                "INSERT INTO enrichment_fts(meeting_id, kind, item_id, text)
                 VALUES (?1, 'template', 'orphan-only', 'quasarunique')",
                [m1.id.as_str()],
            )
            .unwrap();
    }
    assert!(
        idx.search_generated_page("quasarunique", 5, None)
            .unwrap()
            .items
            .is_empty()
    );

    // Pending meeting exclusion preserves summaries/templates while hiding notes/bookmarks,
    // even with `PRAGMA reverse_unordered_selects = ON`.
    drop(idx);
    mark_pending_batch(lib.root(), &[IndexItem::Meeting(mid(M1))]).unwrap();
    let idx_pending = reader(&lib);
    idx_pending
        .conn
        .execute_batch("PRAGMA reverse_unordered_selects = ON")
        .unwrap();
    let pending_state = PendingRepair {
        meetings: BTreeSet::from([mid(M1)]),
        ..PendingRepair::default()
    };
    let expected_pending = eager_expected(&idx_pending.conn, &pending_state);
    assert_eq!(expected_pending.len(), 7, "m1's 3 notes/bookmarks excluded");
    let mut paged_pending = Vec::new();
    let mut after = None;
    loop {
        let page = idx_pending
            .search_generated_page("orbi", 2, after.as_ref())
            .unwrap();
        paged_pending.extend(page.items);
        after = page.next_cursor;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(summarize(&paged_pending), expected_pending);
}
