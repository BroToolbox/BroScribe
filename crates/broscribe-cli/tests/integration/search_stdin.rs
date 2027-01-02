//! `--query-stdin` for `search`, `meetings`, `actions` and `decisions`: the
//! query text and names arrive on stdin (the app's and the agent skill's
//! path, so they never appear in argv).

use std::path::Path;

use broscribe_core::index::Index;
use broscribe_core::schema::{
    Action, ActionStatus, Decision, Enrichment, Meeting, ProcessingStatus, Segment, Source,
    Speaker, StatusSource, Track, TrackRole, enrichment_item_id,
};
use broscribe_core::{Library, SpeakerId};
use serde_json::Value;

pub(super) fn memo_decision() -> Decision {
    Decision {
        id: enrichment_item_id("Ship the memo", 5.0),
        text: "{{S2}} agreed to ship the memo".into(),
        at_s: 5.0,
        by_speaker: Some(SpeakerId::new(2).unwrap()),
        by_name: None,
    }
}

pub(super) fn memo_action() -> Action {
    Action {
        id: enrichment_item_id("Write the memo", 0.0),
        text: "{{S1}} writes the memo".into(),
        owner_speaker: Some(SpeakerId::new(1).unwrap()),
        owner_name: None,
        due: None,
        at_s: 0.0,
        status: ActionStatus::Open,
        status_source: StatusSource::Llm,
        status_updated_at: None,
        original_owner: None,
        due_user_set: false,
        stale: false,
    }
}

/// One `done`, indexed, enriched meeting with two synthetic lines, one
/// action item and one decision.
fn seed(lib_dir: &Path) {
    let lib = Library::open(lib_dir).unwrap();
    let id = lib.new_meeting_id().unwrap();
    let started = chrono::DateTime::parse_from_rfc3339("2026-10-05T14:00:00-03:00").unwrap();
    let mut m = Meeting::new(id, Source::Import, started);
    m.title = Some("Pricing sync".into());
    m.duration_s = 10.0;
    m.tracks = vec![Track {
        id: "mixed".into(),
        role: TrackRole::Mixed,
    }];
    for n in 1..=2 {
        let mut speaker = Speaker::new(SpeakerId::new(n).unwrap(), "mixed");
        speaker.talk_s = 4.0;
        m.speakers.push(speaker);
    }
    for (i, (spk, start, text)) in [
        (1, 0.0, "We should ship the pricing memo"),
        (2, 5.0, "Agreed the roadmap looks good"),
    ]
    .into_iter()
    .enumerate()
    {
        m.segments.push(Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: i as u32,
            track: "mixed".into(),
            speaker: Some(SpeakerId::new(spk).unwrap()),
            start,
            end: start + 4.0,
            text: text.into(),
            words: Vec::new(),
        });
    }
    m.enrichment = Some(Enrichment {
        sources: Default::default(),
        provider: "fake".into(),
        model: None,
        requested_model: None,
        model_reported: false,
        created_at: started,
        stale: false,
        revision: broscribe_core::index::meeting_window_revision(&m),
        attribution_revision: String::new(),
        line_people: Default::default(),
        summary: "{{S1}} met {{S2}}.".into(),
        instructions: None,
        template_id: None,
        template_name: None,
        topics: vec!["pricing".into()],
        keywords: Vec::new(),
        tags: Vec::new(),
        decisions: vec![memo_decision()],
        actions: vec![memo_action()],
    });
    m.processing.status = ProcessingStatus::Done;
    lib.write(|tx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
}

fn search(tmp: &Path, args: &[&str], stdin: &str) -> (bool, Value) {
    command(tmp, "search", args, stdin)
}

fn command(tmp: &Path, name: &str, args: &[&str], stdin: &str) -> (bool, Value) {
    let mut command = vec![name];
    command.extend_from_slice(args);
    super::templates_stdin::run(tmp, &command, stdin)
}

#[test]
fn search_reads_query_and_person_from_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    let (ok, v) = search(
        tmp.path(),
        &["--query-stdin", "--mode", "keyword"],
        r#"{"query": "pricing memo"}"#,
    );
    assert!(ok, "{v}");
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{v}");
    assert_eq!(results[0]["segment_id"], 0, "{v}");
    assert_eq!(v["query"], "pricing memo", "{v}");

    // Unknown keys are refused.
    let (ok, v) = search(
        tmp.path(),
        &["--query-stdin"],
        r#"{"query": "pricing", "extra": 1}"#,
    );
    assert!(!ok);
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");

    // Neither the positional query nor --person may be combined with it.
    let (ok, _) = search(tmp.path(), &["--query-stdin", "pricing"], "{}");
    assert!(!ok);
    let (ok, _) = search(tmp.path(), &["--query-stdin", "--person", "x"], "{}");
    assert!(!ok);
}

#[test]
fn query_filters_can_come_from_either_source_once() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    for name in ["search", "meetings"] {
        for (flag, stdin) in [
            ("--tag", r#"{"tag":"other"}"#),
            ("--topic", r#"{"topic":"other"}"#),
        ] {
            let (ok, v) = command(tmp.path(), name, &["--query-stdin", flag, "pricing"], stdin);
            assert!(!ok, "{name} {flag}");
            assert_eq!(v["error"]["code"], "invalid_input", "{v}");
        }
        let (ok, v) = command(
            tmp.path(),
            name,
            &["--query-stdin", "--tag", "test"],
            r#"{"topic":"pricing"}"#,
        );
        assert!(ok, "{v}");
    }
}

#[test]
fn an_unfinished_last_word_matches_only_with_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    for (name, key, input) in [
        ("search", "results", r#"{"query": "ship the pric"}"#),
        ("meetings", "meetings", r#"{"query": "pric"}"#),
        ("actions", "actions", r#"{"query": "the mem"}"#),
        ("decisions", "decisions", r#"{"query": "the mem"}"#),
    ] {
        for (args, found) in [
            (&["--query-stdin"][..], 0),
            (&["--query-stdin", "--prefix"], 1),
        ] {
            let (ok, v) = command(tmp.path(), name, args, input);
            assert!(ok, "{v}");
            assert_eq!(v[key].as_array().unwrap().len(), found, "{name} {args:?}");
        }
    }
}

#[test]
fn meetings_actions_and_decisions_read_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    let tmp = tmp.path();
    let count = |v: &Value, key: &str| v[key].as_array().unwrap_or_else(|| panic!("{v}")).len();

    let (ok, v) = command(
        tmp,
        "meetings",
        &["--query-stdin"],
        r#"{"query": "pricing"}"#,
    );
    assert!(ok, "{v}");
    assert_eq!(count(&v, "meetings"), 1);
    assert_eq!(v["meetings"][0]["title"], "Pricing sync");
    let (ok, v) = command(
        tmp,
        "meetings",
        &["--query-stdin"],
        r#"{"query": "picnic"}"#,
    );
    assert!(ok, "{v}");
    assert_eq!(count(&v, "meetings"), 0);
    let (ok, v) = command(tmp, "meetings", &["--query-stdin"], "{}");
    assert!(ok, "{v}");
    assert_eq!(count(&v, "meetings"), 1, "no filters: the recent meetings");

    let (ok, v) = command(tmp, "actions", &["--query-stdin"], r#"{"query": "memo"}"#);
    assert!(ok, "{v}");
    assert_eq!(count(&v, "actions"), 1);
    let (ok, v) = command(tmp, "actions", &["--query-stdin"], r#"{"query": "picnic"}"#);
    assert!(ok, "{v}");
    assert_eq!(count(&v, "actions"), 0);
    // The owner comes from stdin too, and is resolved like --owner.
    let (ok, v) = command(
        tmp,
        "actions",
        &["--query-stdin"],
        r#"{"owner": "Nobody Invented"}"#,
    );
    assert!(!ok);
    assert_eq!(v["error"]["code"], "not_found", "{v}");

    let (ok, v) = command(tmp, "decisions", &["--query-stdin"], r#"{"query": "ship"}"#);
    assert!(ok, "{v}");
    assert_eq!(count(&v, "decisions"), 1);
    let (ok, v) = command(
        tmp,
        "decisions",
        &["--query-stdin"],
        r#"{"query": "picnic"}"#,
    );
    assert!(ok, "{v}");
    assert_eq!(count(&v, "decisions"), 0);

    // Unknown fields are refused: `person` is not a decisions field, `owner`
    // not a meetings field.
    for (name, input) in [
        ("meetings", r#"{"owner": "x"}"#),
        ("actions", r#"{"person": "x"}"#),
        ("decisions", r#"{"owner": "x"}"#),
    ] {
        let (ok, v) = command(tmp, name, &["--query-stdin"], input);
        assert!(!ok, "{name}");
        assert_eq!(v["error"]["code"], "invalid_input", "{name}: {v}");
    }
    // The argv forms conflict with --query-stdin.
    for (name, args) in [
        ("meetings", &["--query-stdin", "pricing"][..]),
        ("meetings", &["--query-stdin", "--person", "x"][..]),
        ("actions", &["--query-stdin", "--query", "x"][..]),
        ("actions", &["--query-stdin", "--owner", "me"][..]),
        ("decisions", &["--query-stdin", "--query", "x"][..]),
    ] {
        let (ok, _) = command(tmp, name, args, "{}");
        assert!(!ok, "{name} {args:?}");
    }
}

#[test]
fn transcript_find_reads_literal_text_from_stdin() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("lib");
    seed(&root);
    let lib = Library::open_existing(&root).unwrap();
    let mut meeting = lib
        .load_meeting_at(&lib.list_meeting_dirs().unwrap()[0])
        .unwrap();
    meeting.segments[1].text = "Draft the café notes.".into();
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let args = [meeting.id.as_str(), "--find-stdin"];
    let (ok, report) = command(temp.path(), "transcript", &args, "CAFE");
    assert!(ok, "{report}");
    assert_eq!(report["matches"][0]["segment_ids"], serde_json::json!([1]));
    assert_eq!(report["matches"][0]["start"], 5.0);
    assert_eq!(report["matches"][0]["text"], "Draft the café notes.");
    let (ok, report) = command(temp.path(), "transcript", &args, "MISSING");
    assert!(ok);
    assert_eq!(report["matches"], serde_json::json!([]));
}

/// `transcript attribute --fingerprints-stdin`: the app's view of the lines
/// and the person arrive on stdin (no name in argv); a fingerprint the
/// transcript no longer has is refused with nothing written.
#[test]
fn transcript_attribute_reads_fingerprints_from_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    let tmp = tmp.path();
    let lib = Library::open_existing(tmp.join("lib")).unwrap();
    let load = || {
        lib.load_meeting_at(&lib.list_meeting_dirs().unwrap()[0])
            .unwrap()
    };
    let m = load();
    let id = m.id.as_str().to_owned();
    let fingerprint =
        serde_json::to_value(broscribe_core::ops::segment_fingerprint(&m.segments[1])).unwrap();
    let args = ["attribute", id.as_str(), "--fingerprints-stdin"];
    let input = |fp: &Value, person: Option<&str>| {
        let mut v = serde_json::json!({ "fingerprints": [fp] });
        if let Some(p) = person {
            v["person"] = Value::from(p);
        }
        v.to_string()
    };

    // Stale: the text changed since the caller read it.
    let mut stale = fingerprint.clone();
    stale["text_sha256"] = Value::from("0".repeat(64));
    let (ok, v) = command(
        tmp,
        "transcript",
        &args,
        &input(&stale, Some("Ivo Invented")),
    );
    assert!(!ok);
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("reload"),
        "{v}"
    );
    assert!(load().utterance_people.is_empty(), "nothing written");

    // Unknown fields are refused; exactly one of stdin `person` or --clear.
    let with_clear = ["attribute", id.as_str(), "--fingerprints-stdin", "--clear"];
    for (argv, stdin) in [
        (
            &args[..],
            format!(r#"{{"fingerprints":[{fingerprint}],"person":"Ivo Invented","extra":1}}"#),
        ),
        (
            &args[..],
            r#"{"fingerprints":[{"track":"mixed","start":5.0,"end":9.0,"text_sha256":"x","id":1}],"person":"Ivo Invented"}"#
                .to_owned(),
        ),
        (&args[..], input(&fingerprint, None)),
        (&with_clear[..], input(&fingerprint, Some("Ivo Invented"))),
    ] {
        let (ok, v) = command(tmp, "transcript", argv, &stdin);
        assert!(!ok, "{argv:?} {stdin}");
        assert_eq!(v["error"]["code"], "invalid_input", "{stdin}: {v}");
    }
    // --segment and --person conflict with stdin (usage errors).
    for argv in [
        &[
            "attribute",
            id.as_str(),
            "--fingerprints-stdin",
            "--segment",
            "1",
            "--clear",
        ][..],
        &[
            "attribute",
            id.as_str(),
            "--fingerprints-stdin",
            "--person",
            "Ivo Invented",
        ][..],
    ] {
        let (ok, _) = command(
            tmp,
            "transcript",
            argv,
            &input(&fingerprint, Some("Ivo Invented")),
        );
        assert!(!ok, "{argv:?}");
    }
    assert!(load().utterance_people.is_empty());

    let (ok, v) = command(
        tmp,
        "transcript",
        &args,
        &input(&fingerprint, Some("Ivo Invented")),
    );
    assert!(ok, "{v}");
    assert_eq!(v["meeting_id"], id.as_str());
    assert_eq!(v["segments"], serde_json::json!([1]));
    let person_id = v["person_id"].as_str().unwrap().to_owned();
    let (ok, t) = command(tmp, "transcript", &[id.as_str()], "");
    assert!(ok, "{t}");
    assert_eq!(t["segments"][1]["attribution"], "line");
    assert_eq!(t["segments"][1]["person_id"], person_id.as_str());
    assert_eq!(t["segments"][1]["person_name"], "Ivo Invented");
    assert_eq!(t["segments"][0]["attribution"], "speaker");

    // --clear with only fingerprints on stdin removes the correction.
    let (ok, v) = command(tmp, "transcript", &with_clear, &input(&fingerprint, None));
    assert!(ok, "{v}");
    assert_eq!(v["person_id"], Value::Null);
    assert!(load().utterance_people.is_empty());
}

/// `"fence"` on stdin: a line named from a view taken before the speakers
/// were regrouped is refused (`speakers_regrouped`) with nothing written.
#[test]
fn transcript_attribute_refuses_a_regrouped_view() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    let tmp = tmp.path();
    let lib = Library::open_existing(tmp.join("lib")).unwrap();
    let dir = lib.list_meeting_dirs().unwrap()[0].clone();
    let seen = lib.load_meeting_at(&dir).unwrap();
    let id = seen.id.as_str().to_owned();
    let input = serde_json::json!({
        "fingerprints": [broscribe_core::ops::segment_fingerprint(&seen.segments[1])],
        "person": "Ivo Invented",
        "fence": broscribe_core::ops::SpeakerFence::of(&seen),
    })
    .to_string();
    // Merged elsewhere after the view was read.
    lib.write(|tx| {
        let mut m = tx.library().load_meeting(&seen.id)?;
        m.speaker_groups
            .push(broscribe_core::schema::SpeakerGroup::new(
                SpeakerId::new(1).unwrap(),
                [SpeakerId::new(2).unwrap()],
                broscribe_core::schema::GroupOrigin::User,
            ));
        tx.save_meeting(&m)
    })
    .unwrap();
    let args = ["attribute", id.as_str(), "--fingerprints-stdin"];
    let (ok, v) = command(tmp, "transcript", &args, &input);
    assert!(!ok);
    assert_eq!(v["error"]["code"], "speakers_regrouped", "{v}");
    let after = lib.load_meeting_at(&dir).unwrap();
    assert!(after.utterance_people.is_empty(), "nothing written");
    assert!(lib.list_people().unwrap().is_empty(), "no person created");

    // The current view goes through.
    let mut input: Value = serde_json::from_str(&input).unwrap();
    input["fence"] = serde_json::to_value(broscribe_core::ops::SpeakerFence::of(&after)).unwrap();
    let (ok, v) = command(tmp, "transcript", &args, &input.to_string());
    assert!(ok, "{v}");
    assert_eq!(v["segments"], serde_json::json!([1]));
}

#[test]
fn meetings_and_search_expose_summary_and_naming_filters() {
    let tmp = tempfile::tempdir().unwrap();
    seed(&tmp.path().join("lib"));
    let lib = Library::open_existing(tmp.path().join("lib")).unwrap();
    let meeting = lib.list_meeting_ids().unwrap().remove(0);
    broscribe_core::ops::with_index(&lib, |tx, index| {
        let meeting = tx.update_meeting(&meeting, |meeting| {
            meeting.speakers[1].talk_s = 1.0;
            meeting.segments[1].end = meeting.segments[1].start + 1.0;
            Ok(())
        })?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let (ok, rows) = command(
        tmp.path(),
        "meetings",
        &["--needs-names", "--has-summary"],
        "",
    );
    assert!(ok, "{rows}");
    let row = &rows["meetings"][0];
    assert_eq!(row["unnamed_voice_count"], 1);
    assert_eq!(row["short_voice_count"], 1);
    assert_eq!(row["has_summary"], true);
    assert_eq!(row["participants"], serde_json::json!([]));
    assert_eq!(row["speakers_need_name"], 1);
    let (ok, hits) = search(
        tmp.path(),
        &["--needs-names", "--has-summary", "--page-size", "1"],
        "",
    );
    assert!(ok, "{hits}");
    assert_eq!(
        hits["results"][0]["meeting_details"]["unnamed_voice_count"],
        1
    );
    assert_eq!(
        hits["results"][0]["meeting_details"]["short_voice_count"],
        1
    );
    assert_eq!(hits["results"][0]["meeting_details"]["has_summary"], true);
    assert_eq!(hits["results"][0]["meeting_processing_status"], "done");
    let (ok, hits) = search(tmp.path(), &["--has-summary=false"], "");
    assert!(ok, "{hits}");
    assert_eq!(hits["results"], serde_json::json!([]));
}

fn screen_recording(tmp: &Path) -> (Library, broscribe_core::MeetingId) {
    let data = tmp.join("data");
    let lease =
        broscribe_core::maintenance::ModeLease::acquire(&data, std::time::Duration::ZERO).unwrap();
    let lib = Library::open(tmp.join("lib"))
        .unwrap()
        .with_cleanup_profile(&data);
    let id = broscribe_core::test_support::saved_screen_text(&lib);
    drop(lease);
    (lib, id)
}

#[test]
fn saved_screen_search_is_explicit_local_and_separate_from_speech() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, id) = screen_recording(tmp.path());
    let run = |args: &[&str], phrase: &str| command(tmp.path(), "visual", args, phrase);
    let (ok, v) = run(&["search", "--query-stdin", "--limit", "1"], "bug-42\n");
    assert!(ok, "{v}");
    assert_eq!(v["has_more"], true);
    assert_eq!(v["results"].as_array().unwrap().len(), 1);
    let hit = &v["results"][0];
    assert_eq!(hit["meeting_id"], id.as_str());
    assert_eq!(hit["origin"], "screen");
    assert_eq!(hit["first_ms"], 3200);
    assert_eq!(hit["app"], "example.slides");
    assert_eq!(hit["text"], "Status BUG-42");
    assert!(hit.get("speaker").is_none() && v.get("query").is_none());
    assert!(!run(&["search"], "BUG-42").0);
    assert!(!run(&["search", "--query-stdin"], &"x".repeat(4097)).0);
    let (ok, v) = search(
        tmp.path(),
        &["--query-stdin", "--mode", "keyword"],
        r#"{"query":"BUG"}"#,
    );
    assert!(ok && v["results"] == serde_json::json!([]), "{v}");
}

#[test]
fn screen_drafts_recheck_the_selected_source_even_after_editing() {
    use serde_json::json;
    let tmp = tempfile::tempdir().unwrap();
    let (lib, id) = screen_recording(tmp.path());
    let (ok, hits) = command(tmp.path(), "visual", &["search", "--query-stdin"], "BUG-42");
    assert!(ok, "{hits}");
    let source = &hits["results"][1]["source"];
    assert!(!source.to_string().contains("BUG-42"));
    let draft = |spec: &Value| {
        command(
            tmp.path(),
            "visual",
            &["draft", "--spec-stdin"],
            &spec.to_string(),
        )
    };
    let (ok, preview) = draft(&json!({"source": source, "destination": "note"}));
    assert!(ok, "{preview}");
    assert_eq!(preview["meeting_id"], id.as_str());
    assert_eq!(preview["origin"], "screen");
    assert_eq!(preview["app"], "example.editor");
    assert_eq!(preview["first_ms"], 12000);
    assert_eq!(preview["saved"], false);
    assert_eq!(
        preview["draft"],
        json!({"source": source, "destination": "note", "text": "Fix BUG-42"})
    );
    assert!(preview.get("speaker").is_none() && preview.get("at_s").is_none());

    let mut edit = preview["draft"].clone();
    edit["text"] = "Follow up locally".into();
    edit["destination"] = "task".into();
    let (ok, reviewed) = draft(&edit);
    assert!(ok, "{reviewed}");
    assert_eq!(reviewed["draft"], edit);
    assert!(!reviewed.to_string().contains("BUG-42"));
    for text in [
        Value::Null,
        json!("   "),
        json!("bad\u{202e}"),
        json!("é".repeat(2049)),
    ] {
        let mut bad = edit.clone();
        bad["text"] = text;
        assert!(!draft(&bad).0);
    }
    let mut switched = edit.clone();
    switched["source"]["excerpt_id"] = 1.into();
    assert!(!draft(&switched).0);
    let mut extra = edit.clone();
    extra["speaker"] = "S1".into();
    assert!(!draft(&extra).0);

    std::fs::remove_file(
        lib.meeting_dir(&id)
            .unwrap()
            .join(broscribe_core::cleanup::VISUAL_CONTEXT),
    )
    .unwrap();
    let (ok, denied) = draft(&edit);
    assert!(!ok && denied["error"]["code"] == "not_found", "{denied}");
    assert!(!denied.to_string().contains("Follow up locally"));
}

#[test]
fn screen_copies_require_reviewed_text_and_stay_out_of_regular_meeting_output() {
    use serde_json::json;
    let tmp = tempfile::tempdir().unwrap();
    let (lib, id) = screen_recording(tmp.path());
    let dir = lib.meeting_dir(&id).unwrap();
    let visual = |args: &[&str], input: &str| command(tmp.path(), "visual", args, input);
    let list = || {
        let (ok, saved) = visual(&["copies", id.as_str()], "");
        assert!(ok, "{saved}");
        saved
    };
    let confirm = |spec: &Value| visual(&["draft", "--spec-stdin", "--confirm"], &spec.to_string());
    let (ok, hits) = visual(&["search", "--query-stdin"], "BUG-42");
    assert!(ok, "{hits}");
    let source = &hits["results"][0]["source"];
    let mut draft = json!({"source": source, "destination": "note"});
    assert!(!confirm(&draft).0);
    draft["text"] = "   ".into();
    assert!(!confirm(&draft).0);
    draft["text"] = "Private estimate".into();
    assert!(visual(&["draft", "--spec-stdin"], &draft.to_string()).0);
    assert_eq!(list()["copies"], json!([]));
    let (ok, receipt) = confirm(&draft);
    assert!(ok && receipt["saved"] == true, "{receipt}");
    assert!(!receipt.to_string().contains("Private estimate"));
    assert!(confirm(&draft).0);
    let task = json!({"source": source, "destination": "task", "text": "Verify estimate"});
    assert!(confirm(&task).0);
    std::fs::remove_file(dir.join(broscribe_core::cleanup::VISUAL_CONTEXT)).unwrap();
    let (ok, error) = confirm(&task);
    assert!(!ok && error["error"]["code"] == "not_found", "{error}");
    let saved = list();
    assert_eq!(saved["copies"], json!([draft, task]));
    assert_eq!(saved["unavailable"], 0);
    assert!(!saved.to_string().contains("BUG-42"));
    for (name, args) in [
        ("show", vec![id.as_str()]),
        ("export", vec![id.as_str(), "--format", "json"]),
        ("actions", vec![]),
    ] {
        let (ok, value) = command(tmp.path(), name, &args, "");
        assert!(ok && !value.is_null(), "{name}: {value}");
        assert!(!value.to_string().contains("estimate"), "{name}");
    }

    // One damaged file cannot expose its replacement or hide the other copy.
    let path = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .find(|f| f.file_name().to_string_lossy().starts_with("screen-copy-"))
        .unwrap()
        .path();
    let content = std::fs::read_to_string(&path)
        .unwrap()
        .replace("estimate", "tampered");
    std::fs::write(path, content).unwrap();
    let saved = list();
    assert_eq!(saved["unavailable"], 1);
    assert_eq!(saved["copies"].as_array().unwrap().len(), 1);
    assert!(!saved.to_string().contains("tampered"));
}

#[test]
fn screen_copies_and_excerpts_need_ownership_for_offline_library_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let (lib, id) = screen_recording(tmp.path());
    let dir = lib.meeting_dir(&id).unwrap();
    let (ok, hits) = command(tmp.path(), "visual", &["search", "--query-stdin"], "BUG-42");
    assert!(ok, "{hits}");
    for destination in ["note", "task"] {
        let draft = serde_json::json!({
            "source": hits["results"][0]["source"], "destination": destination, "text": "Check ticket"
        });
        let (ok, receipt) = command(
            tmp.path(),
            "visual",
            &["draft", "--spec-stdin", "--confirm"],
            &draft.to_string(),
        );
        assert!(ok, "{receipt}");
    }
    let [kept, owned]: [std::path::PathBuf; 2] = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().starts_with("screen-copy-"))
        .map(|f| f.path())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    std::fs::write(&kept, "unrelated").unwrap();
    let original = dir.join(broscribe_core::cleanup::VISUAL_CONTEXT);
    for apply in [false, true] {
        let result =
            broscribe_platform::profile_cleanup::clean(lib.root(), "library", apply, &[], false)
                .unwrap();
        assert_eq!(result.kept, std::slice::from_ref(&kept));
        assert_eq!(original.exists(), !apply);
        assert_eq!(owned.exists(), !apply);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "unrelated");
    }
}
