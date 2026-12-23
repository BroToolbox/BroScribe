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
fn version_4_and_5_indexes_migrate_to_current_in_place() {
    for downgrade in [downgrade_to_v4 as fn(&Library), downgrade_to_v5] {
        let (_tmp, lib) = setup();
        rebuild(&lib);
        downgrade(&lib);
        // A reader upgrades it; the other rows stay.
        let idx = reader(&lib);
        assert_eq!(idx.version, INDEX_SCHEMA_VERSION);
        assert_eq!(idx.search(&text("budget")).unwrap().len(), 3);
        assert!(
            idx.search_generated(TEMPLATES, "cafe", false, None)
                .unwrap()
                .is_empty()
        );
        drop(idx);
        assert_eq!(
            meta_value(&lib, "schema_version"),
            INDEX_SCHEMA_VERSION.to_string()
        );
        // A writer then stores template results.
        let m = with_template(&lib);
        let mut writer = Index::open(lib.root()).unwrap();
        lib.write(|tx| writer.upsert_meeting(tx, &m)).unwrap();
        assert_eq!(
            reader(&lib)
                .search_generated(TEMPLATES, "cafe", false, None)
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn read_only_version_5_index_answers_template_search_with_nothing() {
    let (_tmp, lib) = setup();
    with_template(&lib);
    rebuild(&lib);
    downgrade_to_v5(&lib);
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
    assert_eq!(idx.version, 5);
    assert!(
        idx.search_generated(TEMPLATES, "cafe", false, None)
            .unwrap()
            .is_empty()
    );
    // Existing reads still work.
    assert_eq!(idx.search(&text("budget")).unwrap().len(), 3);
    assert!(idx.resolved_models("fake").unwrap().is_empty());
    assert_eq!(idx.search_meetings(&text("roadmap")).unwrap().len(), 1);
    drop(idx);
    set_ro(&db, false);
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{suffix}", db.display()));
        if side.exists() {
            set_ro(&side, false);
        }
    }
    assert_eq!(meta_value(&lib, "schema_version"), "5");
}

#[test]
fn a_summary_is_found_by_its_own_words_with_current_names_and_its_stale_mark() {
    let (_tmp, lib) = setup();
    let mut m = with_template(&lib);
    // Three words nobody said; the notes are private.
    m.notes_body = Some("A zebra in the private notes".into());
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
    for words in ["zebra", "private notes"] {
        assert!(
            idx.search_generated_page(words, 9, None)
                .unwrap()
                .items
                .is_empty()
        );
    }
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
