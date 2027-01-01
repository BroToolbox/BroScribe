//! CLI ↔ MCP parity on a synthetic library: each MCP read tool and its CLI
//! command, given the same filters and an explicit limit, return the same
//! rows in the same order (compared by projection; each side keeps its own
//! JSON shape). Also the deliberate differences: the CLI `search` guard and
//! the default limits.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use broscribe_cli::mcp::serve_on;
use broscribe_cli::{Deps, WallClock, run_isolated, run_with_input};
use broscribe_core::config::Config;
use broscribe_core::index::Index;
use broscribe_core::schema::{
    Action, ActionStatus, Centroid, Decision, Enrichment, Meeting, Note, ProcessingStatus, Segment,
    Source, Speaker, StatusSource, TemplateResult, Track, TrackRole, enrichment_item_id,
};
use broscribe_core::{Library, MeetingId, SpeakerId};
use broscribe_platform::fakes::FakeProcessProbe;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

/// More meetings than the default limit of 20.
const MEETINGS: usize = 23;

fn deps(root: &Path, clock: WallClock) -> Deps {
    Deps {
        clock,
        process: Box::new(FakeProcessProbe::new(1)),
        ..Deps::fake(root)
    }
}

/// `count` indexed, enriched meetings a day apart: every third has the
/// topic `pricing`, every other the tag `weekly`; each has two utterances,
/// one action (open or done) and one decision.
fn seed_n(lib_dir: &Path, count: usize) -> Vec<MeetingId> {
    let lib = Library::open(lib_dir).unwrap();
    let model = Config::default().profile.speaker_embedding;
    let first = chrono::DateTime::parse_from_rfc3339("2026-09-01T10:00:00-03:00").unwrap();
    let mut ids = Vec::with_capacity(count);
    let mut meetings = Vec::with_capacity(count);
    for i in 0..count {
        let mut id = lib.new_meeting_id().unwrap();
        while ids.contains(&id) {
            id = lib.new_meeting_id().unwrap();
        }
        let started = first + chrono::Duration::days(i as i64);
        let mut m = Meeting::new(id.clone(), Source::Import, started);
        m.title = Some(if i % 3 == 0 {
            format!("Pricing review {i}")
        } else {
            format!("Team sync {i}")
        });
        m.duration_s = 20.0;
        if i % 2 == 0 {
            m.tags = vec!["weekly".into()];
        }
        m.tracks = vec![Track {
            id: "mixed".into(),
            role: TrackRole::Mixed,
        }];
        for n in 1..=2u32 {
            let mut s = Speaker::new(SpeakerId::new(n).unwrap(), "mixed");
            s.talk_s = 4.0;
            let hot: Vec<f32> = (0..16)
                .map(|k| if k == n as usize { 1.0 } else { 0.0 })
                .collect();
            s.centroid = Some(Centroid::new(model.clone(), &hot, 3));
            m.speakers.push(s);
        }
        let lines = [
            (
                1,
                0.0,
                4.0,
                format!("We should ship the pricing memo number {i}"),
            ),
            (
                2,
                5.0,
                9.0,
                format!("Agreed the roadmap looks good for item {i}"),
            ),
        ];
        for (k, (spk, start, end, text)) in lines.into_iter().enumerate() {
            m.segments.push(Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id: k as u32,
                track: "mixed".into(),
                speaker: Some(SpeakerId::new(spk).unwrap()),
                start,
                end,
                text,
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
            summary: "{{S1}} and {{S2}} met.".into(),
            instructions: None,
            template_id: None,
            template_name: None,
            topics: if i % 3 == 0 {
                vec!["pricing".into()]
            } else {
                vec!["planning".into()]
            },
            keywords: Vec::new(),
            tags: Vec::new(),
            decisions: vec![Decision {
                id: enrichment_item_id(&format!("Ship memo {i}"), 5.0),
                text: format!("{{{{S2}}}} agreed to ship memo {i}"),
                at_s: 5.0,
                by_speaker: Some(SpeakerId::new(2).unwrap()),
                by_name: None,
            }],
            actions: vec![Action {
                id: enrichment_item_id(&format!("Write memo {i}"), 0.0),
                text: format!("{{{{S1}}}} writes memo {i}"),
                owner_speaker: Some(SpeakerId::new(1).unwrap()),
                owner_name: None,
                due: None,
                at_s: 0.0,
                status: if i % 2 == 0 {
                    ActionStatus::Open
                } else {
                    ActionStatus::Done
                },
                status_source: StatusSource::Llm,
                status_updated_at: None,
                original_owner: None,
                due_user_set: false,
                stale: false,
            }],
        });
        // Model provenance: the vendor reported one (1), only a requested
        // alias is known (2), or the provider default without a report.
        let e = m.enrichment.as_mut().unwrap();
        match i {
            1 => {
                e.model = Some("fake-model-2026".into());
                e.model_reported = true;
            }
            2 => {
                e.model = Some("alias".into());
                e.requested_model = Some("alias".into());
            }
            _ => {}
        }
        // Template results: `bant` on every fourth meeting; every eighth
        // also has one of a template that no longer exists.
        let result = |template_id: &str, template_name: &str, markdown: String| TemplateResult {
            template_id: template_id.into(),
            template_name: template_name.into(),
            instructions_sha256: "0".repeat(64),
            provider: "fake".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: started,
            revision: broscribe_core::index::meeting_window_revision(&m),
            attribution_revision: String::new(),
            line_people: Default::default(),
            stale: false,
            markdown,
        };
        let mut results = Vec::new();
        if i % 4 == 0 {
            results.push(result(
                "bant",
                "Budget check",
                format!("## Budget\n\n{{{{S1}}}} holds the budget for memo {i}."),
            ));
        }
        if i % 8 == 0 {
            results.push(result(
                "retired",
                "Old recap",
                format!("## Recap\n\nBudget recap {i} by {{{{S2}}}}."),
            ));
        }
        m.template_results = results;
        m.processing.status = ProcessingStatus::Done;
        ids.push(id);
        meetings.push(m);
    }
    lib.write(|tx| {
        let mut index = Index::open(tx.root())?;
        for m in &meetings {
            tx.create_meeting_dir(m)?;
            tx.save_meeting(m)?;
            index.upsert_meeting(tx, m)?;
        }
        Ok(())
    })
    .unwrap();
    ids
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    deps: Deps,
    ids: Vec<MeetingId>,
    /// What the CLI and MCP clock reads, in Unix seconds.
    now: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_meetings(MEETINGS)
    }

    fn new_small() -> Self {
        Self::with_meetings(2)
    }

    fn with_meetings(count: usize) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let ids = seed_n(&root.join("library"), count);
        let now = Arc::new(AtomicI64::new(
            chrono::DateTime::parse_from_rfc3339("2026-11-18T12:00:00Z")
                .unwrap()
                .timestamp(),
        ));
        let reads = Arc::clone(&now);
        let clock = WallClock::custom(Arc::new(move || {
            chrono::DateTime::from_timestamp(reads.load(Ordering::SeqCst), 0).unwrap()
        }));
        Self {
            deps: deps(&root, clock),
            _tmp: tmp,
            root,
            ids,
            now,
        }
    }

    /// Sets the clock both front ends read.
    fn set_now(&self, t: chrono::DateTime<chrono::Utc>) {
        self.now.store(t.timestamp(), Ordering::SeqCst);
    }

    fn lib(&self) -> PathBuf {
        self.root.join("library")
    }

    fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    fn cli_raw(&self, args: &[&str], input: Option<&str>) -> (i32, String, Vec<u8>) {
        let mut argv: Vec<OsString> = vec![
            "broscribe".into(),
            "--json".into(),
            "--library".into(),
            self.lib().into(),
        ];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_input(
            argv,
            &self.deps,
            input.map(str::to_owned),
            &mut out,
            &mut err,
        );
        (code, String::from_utf8(out).unwrap(), err)
    }

    fn cli(&self, args: &[&str]) -> (i32, Value) {
        let (code, text, _) = self.cli_raw(args, None);
        (code, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn cli_ok(&self, args: &[&str]) -> Value {
        let (code, v) = self.cli(args);
        assert_eq!(code, 0, "{args:?}: {v}");
        v
    }

    fn cli_stdin(&self, args: &[&str], input: &str) -> (i32, Value) {
        let (code, text, _) = self.cli_raw(args, Some(input));
        (code, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn cli_stdin_ok(&self, args: &[&str], input: &str) -> Value {
        let (code, v) = self.cli_stdin(args, input);
        assert_eq!(code, 0, "{args:?}: {v}");
        v
    }

    fn cli_stdin_lines(&self, args: &[&str], input: &str) -> Vec<Value> {
        let (code, text, err) = self.cli_raw(args, Some(input));
        assert_eq!(
            code,
            0,
            "{args:?}: {text} {}",
            String::from_utf8_lossy(&err)
        );
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The error code of one stdin-fed CLI command that must fail.
    fn cli_stdin_error(&self, args: &[&str], input: &str) -> String {
        let (code, text, _) = self.cli_raw(args, Some(input));
        assert_eq!(code, 1, "{args:?}");
        let v: Value = serde_json::from_str(&text).unwrap();
        v["error"]["code"].as_str().unwrap().to_owned()
    }

    /// Human (non-JSON) stdout of a successful command.
    fn cli_text(&self, args: &[&str]) -> String {
        let mut argv: Vec<OsString> =
            vec!["broscribe".into(), "--library".into(), self.lib().into()];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_isolated(argv, &self.deps, &mut out, &mut err);
        assert_eq!(code, 0, "{args:?}: {}", String::from_utf8_lossy(&err));
        String::from_utf8(out).unwrap()
    }

    /// Runs every `(tool, arguments)` call against the in-process MCP server
    /// and returns the structured results in order.
    fn mcp(&self, calls: Vec<(&'static str, Value)>) -> Vec<Value> {
        self.mcp_results(calls)
            .into_iter()
            .map(|(failed, v)| {
                assert!(!failed, "{v}");
                v
            })
            .collect()
    }

    /// [`Self::mcp`], keeping failures: `(is_error, structured content)`.
    fn mcp_results(&self, calls: Vec<(&'static str, Value)>) -> Vec<(bool, Value)> {
        Config::update(&self.data_dir(), |config| {
            config.mcp.enabled = Some(true);
            // Tests reach every tool; the default set is Basic.
            config
                .mcp
                .tools
                .get_or_insert(broscribe_core::config::McpToolsConfig::Preset(
                    broscribe_core::config::McpToolsPreset::All,
                ));
            Ok(())
        })
        .unwrap();
        let (server_io, client_io) = tokio::io::duplex(1 << 20);
        let client = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let client = ().serve(client_io).await.unwrap();
                    let mut results = Vec::new();
                    for (tool, args) in calls {
                        let r = client
                            .call_tool(
                                CallToolRequestParams::new(tool)
                                    .with_arguments(args.as_object().cloned().unwrap()),
                            )
                            .await
                            .unwrap();
                        results.push((
                            r.is_error == Some(true),
                            r.structured_content
                                .unwrap_or_else(|| panic!("{tool}: {:?}", r.content)),
                        ));
                    }
                    client.cancel().await.unwrap();
                    results
                })
        });
        let (reader, writer) = tokio::io::split(server_io);
        serve_on(&self.deps, self.lib(), self.data_dir(), reader, writer).unwrap();
        client.join().unwrap()
    }

    /// The error code of one MCP call that must fail.
    fn mcp_error(&self, tool: &'static str, args: Value) -> String {
        let (failed, v) = self.mcp_results(vec![(tool, args)]).remove(0);
        assert!(failed, "{tool} should fail: {v}");
        v["error"]["code"].as_str().unwrap().to_owned()
    }

    /// The error code of one CLI command that must fail.
    fn cli_error(&self, args: &[&str]) -> String {
        let (code, v) = self.cli(args);
        assert_eq!(code, 1, "{args:?}: {v}");
        v["error"]["code"].as_str().unwrap().to_owned()
    }

    fn mcp_resource_text(&self, uri: &str) -> String {
        Config::update(&self.data_dir(), |config| {
            config.mcp.enabled = Some(true);
            Ok(())
        })
        .unwrap();
        let (server_io, client_io) = tokio::io::duplex(1 << 20);
        let uri = uri.to_owned();
        let client = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let client = ().serve(client_io).await.unwrap();
                    let read = client
                        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri))
                        .await
                        .unwrap();
                    let text = match &read.contents[0] {
                        rmcp::model::ResourceContents::TextResourceContents { text, .. } => {
                            text.clone()
                        }
                        other => panic!("expected text resource, got {other:?}"),
                    };
                    client.cancel().await.unwrap();
                    text
                })
        });
        let (reader, writer) = tokio::io::split(server_io);
        serve_on(&self.deps, self.lib(), self.data_dir(), reader, writer).unwrap();
        client.join().unwrap()
    }
}

/// Every row of a paged read under `key`, page by page (`read` gets the
/// previous page's cursor) until the page without `next_cursor`. Each page
/// carries the index revision it was read at, the same for all of them on
/// an unchanged library, and only the last page may be short.
fn pages(key: &str, size: usize, mut read: impl FnMut(Option<&str>) -> Value) -> Vec<Value> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    let mut revision: Option<Value> = None;
    loop {
        let page = read(cursor.as_deref());
        let got = rows(&page, key);
        assert!(page["revision"]["instance"].is_string(), "{page}");
        match &revision {
            Some(r) => assert_eq!(&page["revision"], r, "{page}"),
            None => revision = Some(page["revision"].clone()),
        }
        all.extend(got.iter().cloned());
        assert!(all.len() <= 500, "paging ends");
        match page.get("next_cursor").and_then(Value::as_str) {
            Some(next) => {
                assert_eq!(got.len(), size, "only the last page is short: {page}");
                cursor = Some(next.to_owned());
            }
            None => {
                assert!(got.len() <= size, "{page}");
                return all;
            }
        }
    }
}

fn rows<'a>(v: &'a Value, key: &str) -> &'a Vec<Value> {
    v[key]
        .as_array()
        .unwrap_or_else(|| panic!("no {key} array: {v}"))
}

fn meeting_rows(v: &Value, key: &str) -> Vec<String> {
    meeting_ids(rows(v, key))
}

fn meeting_ids(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .map(|r| r["meeting_id"].as_str().unwrap().to_owned())
        .collect()
}

fn utterance_rows(v: &Value) -> Vec<(String, String, String, String)> {
    rows(v, "results")
        .iter()
        .map(|r| {
            (
                r["meeting_id"].as_str().unwrap().to_owned(),
                r["speaker_id"].as_str().unwrap().to_owned(),
                r["start"].to_string(),
                r["snippet"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn action_rows(v: &Value) -> Vec<(String, String, String)> {
    rows(v, "actions")
        .iter()
        .map(|r| {
            (
                r["meeting_id"].as_str().unwrap().to_owned(),
                r["action_id"].as_str().unwrap().to_owned(),
                r["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn decision_rows(v: &Value) -> Vec<(String, String)> {
    rows(v, "decisions")
        .iter()
        .map(|r| {
            (
                r["meeting_id"].as_str().unwrap().to_owned(),
                r["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn speaker_naming_mcp_and_cli_share_the_same_settings() {
    let f = Fixture::new_small();
    let initial = f.cli_ok(&["settings", "speaker-naming"]);
    let replies = f.mcp(vec![
        ("get_speaker_naming", json!({})),
        (
            "set_speaker_naming",
            json!({"preset": {"kind": "custom", "name_at": 81, "suggest_at": 72}}),
        ),
        ("get_speaker_naming", json!({})),
    ]);
    assert_eq!(replies[0], initial);
    assert!(
        replies[1]["recheck"]["job_id"].is_string(),
        "{}",
        replies[1]
    );
    assert_eq!(replies[2], f.cli_ok(&["settings", "speaker-naming"]));
    assert_eq!(replies[2]["preset"], "custom");
    assert_eq!(replies[2]["name_at"], 81.0);
    assert_eq!(replies[2]["suggest_at"], 72.0);
    assert!(replies[2]["minimum_lead"].is_null());
}

#[test]
fn cli_and_mcp_read_the_same_rows() {
    let f = Fixture::new();
    let one = f.ids[3].as_str().to_owned();
    let mcp = f.mcp(vec![
        ("search_meetings", json!({ "limit": 50 })),
        ("search_meetings", json!({ "query": "pricing", "limit": 5 })),
        (
            "search_meetings",
            json!({ "tag": "weekly", "topic": "pricing", "since": "2026-09-05", "limit": 50 }),
        ),
        (
            "search_utterances",
            json!({ "query": "memo", "mode": "keyword", "limit": 7 }),
        ),
        (
            "search_utterances",
            json!({ "meeting_id": one, "limit": 50 }),
        ),
        (
            "search_utterances",
            json!({ "query": "roadmap", "mode": "keyword", "topic": "pricing", "until": "2026-09-20", "limit": 50 }),
        ),
        ("list_action_items", json!({ "status": "open", "limit": 50 })),
        (
            "list_action_items",
            json!({ "meeting_id": one, "query": "memo", "limit": 50 }),
        ),
        ("list_action_items", json!({ "since": "2026-09-10", "limit": 4 })),
        ("list_decisions", json!({ "topic": "pricing", "limit": 50 })),
        (
            "list_decisions",
            json!({ "meeting_id": one, "query": "ship", "limit": 50 }),
        ),
        ("list_decisions", json!({ "query": "agreed", "limit": 9 })),
    ]);

    let all = f.cli_ok(&["meetings", "--limit", "50"]);
    assert_eq!(
        meeting_rows(&all, "meetings"),
        meeting_rows(&mcp[0], "results")
    );
    assert_eq!(meeting_rows(&all, "meetings").len(), MEETINGS);
    let pricing = f.cli_ok(&["meetings", "pricing", "--limit", "5"]);
    assert_eq!(
        meeting_rows(&pricing, "meetings"),
        meeting_rows(&mcp[1], "results")
    );
    assert_eq!(meeting_rows(&pricing, "meetings").len(), 5);
    let filtered = f.cli_ok(&[
        "meetings",
        "--tag",
        "weekly",
        "--topic",
        "pricing",
        "--since",
        "2026-09-05",
        "--limit",
        "50",
    ]);
    assert_eq!(
        meeting_rows(&filtered, "meetings"),
        meeting_rows(&mcp[2], "results")
    );
    assert!(!meeting_rows(&filtered, "meetings").is_empty());

    let memo = f.cli_ok(&["search", "memo", "--mode", "keyword", "--limit", "7"]);
    assert_eq!(utterance_rows(&memo), utterance_rows(&mcp[3]));
    assert_eq!(utterance_rows(&memo).len(), 7);
    let in_meeting = f.cli_ok(&["search", "--meeting", &one, "--limit", "50"]);
    assert_eq!(utterance_rows(&in_meeting), utterance_rows(&mcp[4]));
    assert_eq!(utterance_rows(&in_meeting).len(), 2);
    assert!(utterance_rows(&in_meeting).iter().all(|r| r.0 == one));
    let roadmap = f.cli_ok(&[
        "search",
        "roadmap",
        "--mode",
        "keyword",
        "--topic",
        "pricing",
        "--until",
        "2026-09-20",
        "--limit",
        "50",
    ]);
    assert_eq!(utterance_rows(&roadmap), utterance_rows(&mcp[5]));
    assert!(!utterance_rows(&roadmap).is_empty());

    let open = f.cli_ok(&["actions", "--status", "open", "--limit", "50"]);
    assert_eq!(action_rows(&open), action_rows(&mcp[6]));
    assert_eq!(action_rows(&open).len(), MEETINGS.div_ceil(2));
    let in_meeting = f.cli_ok(&[
        "actions",
        "--meeting",
        &one,
        "--query",
        "memo",
        "--limit",
        "50",
    ]);
    assert_eq!(action_rows(&in_meeting), action_rows(&mcp[7]));
    assert_eq!(action_rows(&in_meeting).len(), 1);
    let recent = f.cli_ok(&["actions", "--since", "2026-09-10", "--limit", "4"]);
    assert_eq!(action_rows(&recent), action_rows(&mcp[8]));
    assert_eq!(action_rows(&recent).len(), 4);

    let topic = f.cli_ok(&["decisions", "--topic", "pricing", "--limit", "50"]);
    assert_eq!(decision_rows(&topic), decision_rows(&mcp[9]));
    assert_eq!(decision_rows(&topic).len(), MEETINGS.div_ceil(3));
    let in_meeting = f.cli_ok(&[
        "decisions",
        "--meeting",
        &one,
        "--query",
        "ship",
        "--limit",
        "50",
    ]);
    assert_eq!(decision_rows(&in_meeting), decision_rows(&mcp[10]));
    assert_eq!(decision_rows(&in_meeting).len(), 1);
    let text = f.cli_ok(&["decisions", "--query", "agreed", "--limit", "9"]);
    assert_eq!(decision_rows(&text), decision_rows(&mcp[11]));
    assert!(!decision_rows(&text).is_empty());

    // Each side keeps its own shape: the CLI has `query` and `timestamp`,
    // MCP `at` and `transcript_uri`; CLI meeting rows have no URI.
    assert_eq!(memo["query"], "memo");
    assert!(rows(&memo, "results")[0]["timestamp"].is_string());
    assert!(rows(&memo, "results")[0].get("transcript_uri").is_none());
    assert!(rows(&mcp[3], "results")[0]["at"].is_string());
    assert!(rows(&mcp[3], "results")[0]["transcript_uri"].is_string());
    assert!(rows(&all, "meetings")[0].get("transcript_uri").is_none());
    assert!(rows(&mcp[0], "results")[0]["transcript_uri"].is_string());
}

/// R13A-5: action and decision rows name an unnamed speaker `Speaker N` in
/// JSON while the index stores the app's `Voice N`; filtering by either
/// spelling finds the same rows, on CLI and MCP, without a reindex. A word
/// that only looks like a label (no number after it) is not respelled.
#[test]
fn action_and_decision_filters_match_the_speaker_names_json_returns() {
    let f = Fixture::with_meetings(4);
    let one = f.ids[3].as_str().to_owned();
    for (command, key, number) in [("actions", "actions", 1), ("decisions", "decisions", 2)] {
        let all = f.cli_ok(&[command, "--meeting", &one]);
        let text = rows(&all, key)[0]["text"].as_str().unwrap().to_owned();
        assert!(
            text.starts_with(&format!("Speaker {number} ")),
            "JSON keeps the machine label: {text}"
        );
        for spelling in [format!("Speaker {number}"), format!("Voice {number}")] {
            let hits = f.cli_ok(&[command, "--meeting", &one, "--query", &spelling]);
            assert_eq!(
                rows(&hits, key).len(),
                1,
                "{command} --query {spelling:?}: {hits}"
            );
        }
        let other = f.cli_ok(&[command, "--meeting", &one, "--query", "Speaker 7"]);
        assert!(rows(&other, key).is_empty(), "{other}");
    }
    let mcp = f.mcp(vec![
        (
            "list_action_items",
            json!({ "meeting_id": one, "query": "Speaker 1 writes", "limit": 50 }),
        ),
        (
            "list_decisions",
            json!({ "meeting_id": one, "query": "Speaker 2", "limit": 50 }),
        ),
    ]);
    assert_eq!(rows(&mcp[0], "actions").len(), 1, "{}", mcp[0]);
    assert_eq!(rows(&mcp[1], "decisions").len(), 1, "{}", mcp[1]);
}

#[test]
fn copied_generated_prose_and_numbered_microphones_filter_the_same_in_cli_and_mcp() {
    let f = Fixture::with_meetings(4);
    let library = Library::open(f.lib()).unwrap();
    let meeting_id = &f.ids[3];
    let mut meeting = library.load_meeting(meeting_id).unwrap();
    meeting.tracks.push(Track {
        id: "mic".into(),
        role: TrackRole::Mic,
    });
    meeting.speakers[1].track = "mic".into();
    let enrichment = meeting.enrichment.as_mut().unwrap();
    enrichment.actions[0].text = "Ask {{S1}}, then ship.".into();
    // The FTS row has "Unknown (mic)" and also mentions a non-microphone
    // voice. Only the exact microphone number should resolve the alias.
    enrichment.decisions[0].text = "{{S2}} agreed with {{S1}}.".into();
    library
        .write(|tx| {
            tx.save_meeting(&meeting)?;
            Index::open(tx.root())?.upsert_meeting(tx, &meeting)
        })
        .unwrap();

    let id = meeting_id.as_str();
    let actions = f.cli_ok(&["actions", "--meeting", id]);
    let copied = rows(&actions, "actions")[0]["text"].as_str().unwrap();
    assert_eq!(copied, "Ask Speaker 1, then ship.");
    let decisions = f.cli_ok(&["decisions", "--meeting", id]);
    assert_eq!(
        rows(&decisions, "decisions")[0]["text"],
        "Unknown (mic) agreed with Speaker 1."
    );
    let cases = [
        ("actions", "list_action_items", copied, 1),
        ("decisions", "list_decisions", "Voice 2 (mic)", 1),
        (
            "decisions",
            "list_decisions",
            "“Voice 2 (mic)” agreed with Speaker 1.",
            1,
        ),
        ("decisions", "list_decisions", "Voice 1 (mic)", 0),
        ("decisions", "list_decisions", "Voice 99 (mic)", 0),
    ];
    let mcp = f.mcp(
        cases
            .iter()
            .map(|(_, tool, query, _)| (*tool, json!({ "meeting_id": id, "query": query })))
            .collect(),
    );
    for ((command, _, query, count), mcp) in cases.into_iter().zip(mcp) {
        let cli = f.cli_ok(&[command, "--meeting", id, "--query", query]);
        assert_eq!(rows(&cli, command).len(), count, "{query:?}: {cli}");
        assert_eq!(rows(&mcp, command), rows(&cli, command), "{query:?}");
    }
}

#[test]
fn show_and_get_meeting_project_the_same_enrichment() {
    let f = Fixture::with_meetings(3);
    // A meeting.json written before requested/reported models existed.
    let legacy = f.ids[0].as_str().to_owned();
    let path = f.cli_ok(&["show", &legacy])["path"]
        .as_str()
        .map(|d| Path::new(d).join("meeting.json"))
        .unwrap();
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let e = file["enrichment"].as_object_mut().unwrap();
    e.remove("model_reported");
    e.remove("requested_model");
    e.insert("model".into(), "old-alias".into());
    std::fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();
    f.cli_ok(&["speakers", "name", &legacy, "S1", "Ana Example"]);

    let path = PathBuf::from(
        f.cli_ok(&["show", f.ids[1].as_str()])["path"]
            .as_str()
            .unwrap(),
    )
    .join("meeting.json");
    let mut m: Meeting = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let result = m.enrichment.as_mut().unwrap();
    let decision = result.decisions[0].id.clone();
    let action = result.actions[0].id.clone();
    result.sources.decisions.insert(
        decision.clone(),
        vec![broscribe_core::ops::segment_fingerprint(&m.segments[1])],
    );
    result.actions[0].due_user_set = true;
    std::fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();

    let ids: Vec<String> = f.ids[..3].iter().map(|id| id.as_str().to_owned()).collect();
    let mcp = f.mcp(
        ids.iter()
            .map(|id| ("get_meeting", json!({ "meeting_id": id })))
            .collect(),
    );
    let expected = [
        (json!("old-alias"), Value::Null, false),
        (json!("fake-model-2026"), Value::Null, true),
        (json!("alias"), json!("alias"), false),
    ];
    for (i, ((id, meeting), (model, requested, reported))) in
        ids.iter().zip(&mcp).zip(expected).enumerate()
    {
        let shown = f.cli_ok(&["show", id]);
        assert_eq!(shown["enrichment"], meeting["enrichment"], "{id}");
        let e = &shown["enrichment"];
        if i == 1 {
            assert_eq!(
                e["sources"]["decisions"][&decision],
                json!({"state":"current","segment_ids":[1]})
            );
            assert_eq!(
                e["sources"]["actions"][&action],
                json!({"state":"unavailable","user_edited":true})
            );
        } else {
            assert!(e.get("sources").is_none());
        }
        assert_eq!(e["provider"], "fake");
        let first = if i == 0 { "Ana Example" } else { "Speaker 1" };
        assert_eq!(e["summary"], format!("{first} and Speaker 2 met."));
        assert_eq!(
            e["topics"],
            json!([if i == 0 { "pricing" } else { "planning" }])
        );
        assert_eq!(
            (&e["model"], &e["requested_model"], &e["model_reported"]),
            (&model, &requested, &json!(reported)),
            "{id}"
        );
        assert_eq!(e["stale"], false);
        assert!(e["created_at"].is_string());
    }
}

#[test]
fn speakers_matches_and_speaker_voice_matches_agree() {
    let f = Fixture::with_meetings(3);
    let model = Config::default().profile.speaker_embedding;
    std::fs::create_dir_all(f.data_dir()).unwrap();
    std::fs::write(
        f.data_dir().join("config.toml"),
        format!("[identity.{model:?}]\nauto_name = 0.8\nsuggest = 0.5\nmargin = 0.1\n[speaker_naming_presets]\n{model:?} = \"custom\"\n"),
    )
    .unwrap();
    let first = f.ids[0].as_str().to_owned();
    let other = f.ids[1].as_str().to_owned();
    f.cli_ok(&["speakers", "name", &first, "S1", "Ana Example"]);
    f.cli_ok(&["speakers", "name", f.ids[2].as_str(), "S2", "Bia Example"]);

    let calls = [
        (&other, "S1", Some(2)),
        (&other, "S2", None),
        (&first, "S1", None),
    ];
    let mcp = f.mcp(
        calls
            .iter()
            .map(|(meeting, speaker, limit)| {
                let mut args = json!({ "meeting_id": meeting, "speaker_id": speaker });
                if let Some(n) = limit {
                    args["limit"] = json!(n);
                }
                ("speaker_voice_matches", args)
            })
            .collect(),
    );
    for ((meeting, speaker, limit), from_mcp) in calls.iter().zip(&mcp) {
        let limit = limit.map(|n: u32| n.to_string());
        let mut args = vec!["speakers", "matches", meeting.as_str(), speaker];
        if let Some(n) = &limit {
            args.extend(["--limit", n.as_str()]);
        }
        assert_eq!(&f.cli_ok(&args), from_mcp, "{args:?}");
    }

    let row = |v: &Value| {
        (
            v["name"].as_str().unwrap().to_owned(),
            v["likely"].as_bool().unwrap(),
            v["current_suggestion"].as_bool().unwrap(),
        )
    };
    let unnamed = &mcp[0];
    assert_eq!(
        (
            &unnamed["meeting_id"],
            &unnamed["speaker_id"],
            &unnamed["model"]
        ),
        (&json!(other), &json!("S1"), &json!(model))
    );
    let matches = rows(unnamed, "matches");
    assert_eq!(
        matches.iter().map(row).collect::<Vec<_>>(),
        [
            ("Ana Example".to_owned(), true, false),
            ("Bia Example".to_owned(), false, false)
        ]
    );
    assert!((matches[0]["score"].as_f64().unwrap() - 1.0).abs() < 1e-5);
    assert_eq!(rows(&mcp[1], "matches")[0]["name"], "Bia Example");
    // A confirmed speaker is compared without this meeting's samples: Ana's
    // only sample came from S1 itself, Bia's from another meeting.
    let confirmed = rows(&mcp[2], "matches");
    assert_eq!(
        confirmed.iter().map(row).collect::<Vec<_>>(),
        [("Bia Example".to_owned(), false, false)]
    );

    for bad in ["0", "11"] {
        let (code, v) = f.cli(&["speakers", "matches", &other, "S1", "--limit", bad]);
        assert_eq!(code, 1, "{v}");
        assert_eq!(v["error"]["code"], "invalid_input");
    }
    let (code, v) = f.cli(&["speakers", "matches", &other, "S9"]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("not_found")));
}

/// Adds `S3` to `meeting`: 2 s of talk, a voice `similarity` away from S1's
/// (one-hot on 1), and one line at 12 s.
fn add_split_speaker(lib_dir: &Path, meeting: &MeetingId, similarity: f32) {
    let lib = Library::open(lib_dir).unwrap();
    let model = Config::default().profile.speaker_embedding;
    let mut voice = vec![0.0f32; 16];
    voice[1] = similarity;
    voice[3] = (1.0 - similarity * similarity).sqrt();
    lib.write(|tx| {
        let mut m = tx.library().load_meeting(meeting)?;
        let mut s = Speaker::new(SpeakerId::new(3).unwrap(), "mixed");
        s.talk_s = 2.0;
        s.centroid = Some(Centroid::new(model.clone(), &voice, 3));
        m.speakers.push(s);
        m.segments.push(Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: 2,
            track: "mixed".into(),
            speaker: Some(SpeakerId::new(3).unwrap()),
            start: 12.0,
            end: 14.0,
            text: "And the memo goes out on Friday".into(),
            words: Vec::new(),
        });
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
}

/// `(segment, speaker shown, diarized speaker when different)` of the CLI
/// transcript and of MCP `get_transcript`.
fn shown_speakers(cli: &Value, mcp: &Value) -> (Vec<Value>, Vec<Value>) {
    let cli = rows(cli, "segments")
        .iter()
        .map(|s| json!([s["id"], s["speaker"], s["original_speaker"]]))
        .collect();
    let mcp = rows(mcp, "utterances")
        .iter()
        .map(|u| json!([u["segment_id"], u["speaker_id"], u["original_speaker_id"]]))
        .collect();
    (cli, mcp)
}

#[test]
fn speaker_merging_reads_the_same_on_cli_and_mcp() {
    let f = Fixture::new_small();
    let model = Config::default().profile.speaker_embedding;
    std::fs::create_dir_all(f.data_dir()).unwrap();
    std::fs::write(
        f.data_dir().join("config.toml"),
        format!("[identity.{model:?}]\nmerge = 0.5\nauto_merge = 0.95\n"),
    )
    .unwrap();
    let split = f.ids[0].as_str().to_owned();
    add_split_speaker(&f.lib(), &f.ids[0], 0.9);

    // Suggested, not merged: 0.9 is in [merge, auto_merge).
    let duplicates = f.cli_ok(&["speakers", "duplicates", &split]);
    let mcp = f.mcp(vec![(
        "speaker_duplicates",
        json!({ "meeting_id": split.as_str() }),
    )]);
    assert_eq!(duplicates, mcp[0]);
    assert_eq!(duplicates["merge"], json!(0.5));
    let pairs = rows(&duplicates, "duplicates");
    assert_eq!(pairs.len(), 1, "{duplicates}");
    assert_eq!(
        (&pairs[0]["a"], &pairs[0]["b"]),
        (&json!("S1"), &json!("S3"))
    );
    assert_eq!(pairs[0]["b_name"], "Speaker 3");
    assert!((pairs[0]["score"].as_f64().unwrap() - 0.9).abs() < 1e-4);

    // Merging into S3 keeps S1 (more talk time) and says so.
    let merged = f.cli_ok(&["speakers", "merge", &split, "S3", "S1"]);
    assert_eq!(merged["group"]["id"], "G1");
    assert_eq!(merged["group"]["kept"], "S1");
    assert_eq!(merged["group"]["members"], json!(["S3"]));
    assert_eq!(merged["group"]["origin"]["kind"], "user");
    assert_eq!(merged["requested_kept"], "S3");
    assert_eq!(merged["kept_swapped"], true);
    assert!(merged["message"].as_str().unwrap().contains("S1 is kept"));
    assert!(
        rows(&f.cli_ok(&["speakers", "duplicates", &split]), "duplicates").is_empty(),
        "merged speakers are no longer suggested"
    );

    // Transcript, meeting record: S3's line shows as S1, on both sides.
    let mcp = f.mcp(vec![
        ("get_transcript", json!({ "meeting_id": split.as_str() })),
        (
            "get_transcript",
            json!({ "meeting_id": split.as_str(), "speaker": "S3" }),
        ),
        ("get_meeting", json!({ "meeting_id": split.as_str() })),
    ]);
    let transcript = f.cli_ok(&["transcript", &split]);
    let (cli_rows, mcp_rows) = shown_speakers(&transcript, &mcp[0]);
    assert_eq!(cli_rows, mcp_rows);
    assert_eq!(
        cli_rows,
        [
            json!([0, "S1", null]),
            json!([1, "S2", null]),
            json!([2, "S1", "S3"])
        ]
    );
    assert_eq!(
        rows(&transcript, "segments")[2]["speaker_name"],
        "Speaker 1"
    );
    // A member's ID selects its own lines; the kept speaker's, the group's.
    let only_member = f.cli_ok(&["transcript", &split, "--speaker", "S3"]);
    assert_eq!(
        shown_speakers(&only_member, &mcp[1]),
        (vec![json!([2, "S1", "S3"])], vec![json!([2, "S1", "S3"])])
    );
    let group = f.cli_ok(&["transcript", &split, "--speaker", "S1"]);
    assert_eq!(rows(&group, "segments").len(), 2);
    let show = f.cli_ok(&["show", &split]);
    assert_eq!(show["speaker_groups"], mcp[2]["speaker_groups"]);
    assert_eq!(show["speakers"][2]["merged_into"], "S1");
    assert_eq!(mcp[2]["speakers"][2]["merged_into"], "S1");

    // Naming the member names its group's kept speaker.
    let named = f.cli_ok(&["speakers", "name", &split, "S3", "Ana Example"]);
    assert_eq!(named["speaker_id"], "S1");
    assert_eq!(named["redirected_from"], "S3");
    let lib = Library::open(f.lib()).unwrap();
    let m = lib.load_meeting(&f.ids[0]).unwrap();
    assert_eq!(
        m.speaker(SpeakerId::new(3).unwrap()).unwrap().person_id,
        None,
        "the member itself is untouched"
    );
    // Who said each line: the same provenance on both sides.
    let provenance = |rows: &[Value]| -> Vec<Value> {
        rows.iter()
            .map(|r| {
                json!([
                    r["person_id"],
                    r["person_name"],
                    r["attribution"],
                    r["assignment"]
                ])
            })
            .collect()
    };
    let cli_lines = f.cli_ok(&["transcript", &split]);
    let mcp_lines = f.mcp(vec![(
        "get_transcript",
        json!({ "meeting_id": split.as_str() }),
    )]);
    let cli_who = provenance(rows(&cli_lines, "segments"));
    assert_eq!(cli_who, provenance(rows(&mcp_lines[0], "utterances")));
    assert_eq!(cli_who[2][1], "Ana Example", "{cli_lines}");
    assert_eq!(cli_who[2][2], "speaker");
    assert_eq!(cli_who[2][3], "confirmed");

    // The member keeps a frozen name of its own (auto-named Bia): while it is
    // merged, Bia is not in the meeting and Ana's talk time is the group's.
    let bia =
        broscribe_core::schema::Person::new(broscribe_core::PersonId::random(), "Bia Example");
    lib.write(|tx| {
        tx.save_person(&bia)?;
        let mut index = Index::open(tx.root())?;
        index.upsert_person(tx, &bia)?;
        let mut m = tx.library().load_meeting(&f.ids[0])?;
        let s3 = m.speaker_mut(SpeakerId::new(3).unwrap()).unwrap();
        s3.assignment = broscribe_core::schema::Assignment::Auto;
        s3.person_id = Some(bia.id.clone());
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)
    })
    .unwrap();
    let ana = f.cli_ok(&["people", "show", "Ana Example"]);
    let ana_meetings = rows(&ana, "meetings");
    assert_eq!(ana_meetings.len(), 1, "{ana}");
    assert_eq!(ana_meetings[0]["speakers"], json!(["S1"]));
    assert_eq!(ana_meetings[0]["talk_s"], json!(6.0), "S1 and S3 together");
    let shown = f.cli_ok(&["people", "show", bia.id.as_str()]);
    assert!(rows(&shown, "meetings").is_empty(), "{shown}");
    // MCP `get_person` is `people show`, read only, without vectors.
    let got = f.mcp(vec![
        ("get_person", json!({ "person": "ana example" })),
        ("get_person", json!({ "person": bia.id.as_str() })),
    ]);
    assert_eq!(got[0], ana);
    assert_eq!(got[1], shown);
    assert!(
        !got[0].to_string().contains("\"vector\""),
        "counts only: {}",
        got[0]
    );
    assert!(
        rows(&got[0], "voiceprints")
            .iter()
            .all(|v| v["count"].as_u64().is_some_and(|n| n > 0))
    );
    assert_eq!(
        f.mcp_error("get_person", json!({ "person": "Nobody Synthetic" })),
        "not_found"
    );
    let listed = f.mcp(vec![("list_people", json!({}))]);
    assert_eq!(f.cli_ok(&["people"])["people"], listed[0]["people"]);
    let person = |name: &str| {
        rows(&listed[0], "people")
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("{name} not listed: {}", listed[0]))
            .clone()
    };
    let ana_row = person("Ana Example");
    assert_eq!(
        (&ana_row["meetings"], &ana_row["talk_s"]),
        (&json!(1), &ana_meetings[0]["talk_s"]),
        "people show and list_people agree"
    );
    assert_eq!(person("Bia Example")["meetings"], json!(0));

    // Unmerge remembers the pair: never merged or suggested again.
    let unmerged = f.cli_ok(&["speakers", "unmerge", &split, "g1"]);
    assert_eq!(unmerged["group"]["id"], "G1");
    assert_eq!(unmerged["not_same_added"], json!([["S1", "S3"]]));
    assert!(
        unmerged["message"]
            .as_str()
            .unwrap()
            .contains("won't be merged automatically again")
    );
    assert!(rows(&f.cli_ok(&["speakers", "duplicates", &split]), "duplicates").is_empty());
    let transcript = f.cli_ok(&["transcript", &split]);
    assert_eq!(rows(&transcript, "segments")[2]["speaker"], "S3");
    assert!(rows(&transcript, "segments")[2]["original_speaker"].is_null());
    let (code, v) = f.cli(&["speakers", "unmerge", &split, "G1"]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("not_found")));

    let not_same = f.cli_ok(&["speakers", "not-same", &split, "S2", "S1"]);
    assert_eq!(not_same["pair"], json!(["S1", "S2"]));
    assert_eq!(not_same["added"], true);
    let again = f.cli_ok(&["speakers", "not-same", &split, "S1", "S2"]);
    assert_eq!(again["added"], false);
    let (code, v) = f.cli(&["speakers", "merge", &split, "S1"]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("invalid_input")));
}

#[test]
fn automatic_merging_of_existing_meetings_is_idempotent() {
    let f = Fixture::new();
    let model = Config::default().profile.speaker_embedding;
    std::fs::create_dir_all(f.data_dir()).unwrap();
    std::fs::write(
        f.data_dir().join("config.toml"),
        format!("[identity.{model:?}]\nmerge = 0.5\nauto_merge = 0.95\n"),
    )
    .unwrap();
    add_split_speaker(&f.lib(), &f.ids[1], 0.99);
    add_split_speaker(&f.lib(), &f.ids[2], 0.9);

    let first = f.cli_ok(&["speakers", "merge", "--auto", "--all"]);
    assert_eq!(first["groups_added"], 1, "{first}");
    let meetings = rows(&first, "meetings");
    assert_eq!(meetings.len(), MEETINGS);
    let row = |id: &MeetingId| {
        meetings
            .iter()
            .find(|m| m["meeting_id"] == id.as_str())
            .unwrap()
            .clone()
    };
    let grouped = row(&f.ids[1]);
    assert_eq!(
        (
            &grouped["groups_added"],
            &grouped["speakers_before"],
            &grouped["speakers_after"]
        ),
        (&json!(1), &json!(3), &json!(2))
    );
    assert!(grouped.get("skipped").is_none());
    // Below auto_merge: only suggested.
    assert_eq!(row(&f.ids[2])["groups_added"], 0);
    let show = f.cli_ok(&["show", f.ids[1].as_str()]);
    assert_eq!(show["speaker_groups"][0]["origin"]["kind"], "auto");

    let second = f.cli_ok(&["speakers", "merge", "--auto", "--all"]);
    assert_eq!(second["groups_added"], 0, "{second}");
    let listed = f.cli_ok(&["speakers", "merge", "--auto", f.ids[1].as_str()]);
    assert_eq!(rows(&listed, "meetings").len(), 1);
    assert_eq!(listed["groups_added"], 0);

    // Unmerging an automatic group: the next automatic run leaves it apart.
    f.cli_ok(&["speakers", "unmerge", f.ids[1].as_str(), "G1"]);
    let third = f.cli_ok(&["speakers", "merge", "--auto", "--all"]);
    assert_eq!(third["groups_added"], 0, "{third}");

    for bad in [
        vec!["speakers", "merge", "--auto"],
        vec!["speakers", "merge", "--auto", "--all", f.ids[0].as_str()],
    ] {
        let (code, v) = f.cli(&bad);
        assert_eq!(
            (code, &v["error"]["code"]),
            (1, &json!("invalid_input")),
            "{bad:?}"
        );
    }
}

/// The review rows of meeting `id`: `speaker_id`s, in order.
fn review_speakers(review: &Value, id: &MeetingId) -> Vec<String> {
    rows(review, "speakers")
        .iter()
        .filter(|r| r["meeting_id"] == id.as_str())
        .map(|r| r["speaker_id"].as_str().unwrap().to_owned())
        .collect()
}

/// "Can't tell": samples, dismiss, the dismissed list, `show` and MCP
/// `get_meeting` agree, and a dismissed speaker auto-named later by
/// `identity re-resolve` stays listed as dismissed (R2.1).
#[test]
fn review_dismissal_reads_the_same_on_cli_and_mcp() {
    let f = Fixture::new();
    let model = Config::default().profile.speaker_embedding;
    let m0 = &f.ids[0];
    let id = m0.as_str().to_owned();

    let samples = f.cli_ok(&["speakers", "samples", &id, "S1"]);
    assert_eq!(samples["speaker_id"], "S1");
    let clips = rows(&samples, "samples");
    assert_eq!(clips.len(), 1);
    assert_eq!(
        (&clips[0]["start"], &clips[0]["end"]),
        (&json!(0.0), &json!(4.0))
    );
    assert_eq!(clips[0]["text"], "We should ship the pricing memo number 0");

    let review = f.cli_ok(&["speakers", "review"]);
    assert_eq!(review["dismissed"], 0);
    assert_eq!(review_speakers(&review, m0), ["S1", "S2"]);

    let out = f.cli_ok(&["speakers", "dismiss", &id, "S1"]);
    assert_eq!(
        (&out["dismissed"], &out["changed"]),
        (&json!(true), &json!(true))
    );
    let again = f.cli_ok(&["speakers", "dismiss", &id, "S1"]);
    assert_eq!(again["changed"], false);
    let review = f.cli_ok(&["speakers", "review"]);
    assert_eq!(review["dismissed"], 1);
    assert_eq!(review_speakers(&review, m0), ["S2"]);
    let listed = f.cli_ok(&["speakers", "review", "--dismissed"]);
    assert_eq!(listed["dismissed"], 1);
    assert_eq!(review_speakers(&listed, m0), ["S1"]);
    assert!(
        f.cli_text(&["speakers", "review", "--dismissed"])
            .contains("speakers restore")
    );

    let reported = |f: &Fixture| {
        let show = f.cli_ok(&["show", &id]);
        let mcp = f.mcp(vec![("get_meeting", json!({ "meeting_id": id.as_str() }))]);
        let flags = |v: &Value| -> Vec<Value> {
            rows(v, "speakers")
                .iter()
                .map(|s| s["review_dismissed"].clone())
                .collect()
        };
        assert_eq!(flags(&show), flags(&mcp[0]), "show and get_meeting agree");
        flags(&show)
    };
    assert_eq!(reported(&f), [json!(true), json!(false)]);

    // A known voice for S1's centroid, then thresholds that auto-name it.
    let lib = Library::open(f.lib()).unwrap();
    let ana =
        broscribe_core::schema::Person::new(broscribe_core::PersonId::random(), "Ana Example");
    let m = lib.load_meeting(m0).unwrap();
    let mut print = broscribe_core::ops::weak_sample(&m, SpeakerId::new(1).unwrap(), &ana.id)
        .unwrap()
        .unwrap();
    print.source.meeting_id = None;
    print.strength = broscribe_core::schema::Strength::Confirmed;
    lib.write(|tx| {
        tx.save_person(&ana)?;
        tx.upsert_voiceprints(&ana.id, vec![print])?;
        Index::open(tx.root())?.upsert_person(tx, &ana)
    })
    .unwrap();
    std::fs::create_dir_all(f.data_dir()).unwrap();
    std::fs::write(
        f.data_dir().join("config.toml"),
        format!("[identity.{model:?}]\nauto_name = 0.9\nsuggest = 0.5\nmargin = 0.1\n[speaker_naming_presets]\n{model:?} = \"custom\"\n"),
    )
    .unwrap();
    let dry = f.cli_ok(&["identity", "re-resolve", "--dry-run"]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["total"]["auto_named"], json!(MEETINGS));
    assert_eq!(lib.load_meeting(m0).unwrap(), m, "a dry run writes nothing");
    let real = f.cli_ok(&["identity", "re-resolve"]);
    assert_eq!(real["total"], dry["total"]);
    assert_eq!(real["meetings"], dry["meetings"]);
    let m = lib.load_meeting(m0).unwrap();
    let s1 = m.speaker(SpeakerId::new(1).unwrap()).unwrap();
    assert_eq!(s1.assignment, broscribe_core::schema::Assignment::Auto);

    // Auto-named, it is no longer pending, and still dismissed.
    let review = f.cli_ok(&["speakers", "review"]);
    assert_eq!(review["dismissed"], 1);
    assert_eq!(review_speakers(&review, m0), ["S2"]);
    let listed = f.cli_ok(&["speakers", "review", "--dismissed"]);
    assert_eq!(review_speakers(&listed, m0), ["S1"]);
    assert_eq!(rows(&listed, "speakers")[0]["assignment"], "auto");
    assert_eq!(reported(&f), [json!(true), json!(false)]);
    // Idempotent.
    let again = f.cli_ok(&["identity", "re-resolve"]);
    assert_eq!(again["total"]["auto_named"], 0);

    let restored = f.cli_ok(&["speakers", "restore", &id, "S1"]);
    assert_eq!(
        (&restored["dismissed"], &restored["changed"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(f.cli_ok(&["speakers", "review"])["dismissed"], 0);
    assert!(
        rows(
            &f.cli_ok(&["speakers", "review", "--dismissed"]),
            "speakers"
        )
        .is_empty()
    );
    assert_eq!(reported(&f), [json!(false), json!(false)]);
    assert!(
        f.cli_text(&["speakers", "review", "--dismissed"])
            .contains("No speakers dismissed")
    );
}

#[test]
fn search_guard_and_default_limits() {
    let f = Fixture::new();
    let one = f.ids[0].as_str().to_owned();

    // `search` still needs words or a filter; `--meeting` alone is one.
    let (code, v) = f.cli(&["search"]);
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "invalid_input");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--meeting"),
        "{v}"
    );
    let (code, v) = f.cli(&["search", "   "]);
    assert_eq!(code, 1, "blank words are no words: {v}");
    let only = f.cli_ok(&["search", "--meeting", &one]);
    assert_eq!(utterance_rows(&only).len(), 2);
    let (code, v) = f.cli(&["search", "--meeting", "not-an-id"]);
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "invalid_input");

    // Omitted limits: `meetings` and `search` give 20, `actions` and
    // `decisions` everything; the MCP tools give 20 each.
    let mcp = f.mcp(vec![
        ("search_meetings", json!({})),
        ("list_action_items", json!({})),
        ("list_decisions", json!({})),
    ]);
    assert_eq!(meeting_rows(&mcp[0], "results").len(), 20);
    assert_eq!(action_rows(&mcp[1]).len(), 20);
    assert_eq!(decision_rows(&mcp[2]).len(), 20);
    let meetings = f.cli_ok(&["meetings"]);
    assert_eq!(
        meeting_rows(&meetings, "meetings"),
        meeting_rows(&mcp[0], "results"),
        "newest first, like search_meetings"
    );
    assert_eq!(
        meeting_rows(&meetings, "meetings")[0],
        f.ids[MEETINGS - 1].as_str()
    );
    assert_eq!(action_rows(&f.cli_ok(&["actions"])).len(), MEETINGS);
    assert_eq!(decision_rows(&f.cli_ok(&["decisions"])).len(), MEETINGS);
    assert_eq!(utterance_rows(&f.cli_ok(&["search", "memo"])).len(), 20);
}

/// `base` with `--cursor <cursor>` when there is one.
fn with_cursor<'a>(base: &[&'a str], cursor: Option<&'a str>) -> Vec<&'a str> {
    let mut args = base.to_vec();
    if let Some(c) = cursor {
        args.extend(["--cursor", c]);
    }
    args
}

/// `meetings`/`search_meetings`, `search`/`search_utterances` and
/// `actions`/`list_action_items` page through the index's cursors: the pages
/// put together are the unpaged rows in the same order, on both sides, and a
/// cursor from one side continues on the other (both build the same query).
/// A cursor is refused once the index changed (`cursor_stale`) or when it
/// is not one (`invalid_cursor`); `limit` and `page_size` do not mix.
#[test]
fn cli_and_mcp_page_the_same_rows() {
    let f = Fixture::new();
    let mcp_page = |tool: &'static str, mut args: Value, cursor: Option<&str>| {
        if let Some(c) = cursor {
            args["cursor"] = c.into();
        }
        f.mcp(vec![(tool, args)]).remove(0)
    };
    let cli_page = |base: &[&str], cursor: Option<&str>| f.cli_ok(&with_cursor(base, cursor));

    // Meetings: 23 rows in pages of 5.
    let unpaged = meeting_rows(&f.cli_ok(&["meetings", "--limit", "50"]), "meetings");
    assert_eq!(unpaged.len(), MEETINGS);
    let cli = pages("meetings", 5, |c| {
        cli_page(&["meetings", "--page-size", "5"], c)
    });
    let mcp = pages("results", 5, |c| {
        mcp_page("search_meetings", json!({ "page_size": 5 }), c)
    });
    assert_eq!(meeting_ids(&cli), unpaged);
    assert_eq!(meeting_ids(&mcp), unpaged);
    assert!(mcp.iter().all(|r| r["transcript_uri"].is_string()));
    let first = mcp_page("search_meetings", json!({ "page_size": 5 }), None);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let cli_second = cli_page(&["meetings", "--page-size", "5"], Some(&cursor));
    let mcp_second = mcp_page("search_meetings", json!({ "page_size": 5 }), Some(&cursor));
    assert_eq!(
        meeting_rows(&cli_second, "meetings"),
        meeting_rows(&mcp_second, "results")
    );
    assert_eq!(cli_second["next_cursor"], mcp_second["next_cursor"]);

    // Utterances (keyword) and actions, filtered.
    let unpaged =
        utterance_rows(&f.cli_ok(&["search", "memo", "--mode", "keyword", "--limit", "100"]));
    let cli = pages("results", 4, |c| {
        cli_page(
            &["search", "memo", "--mode", "keyword", "--page-size", "4"],
            c,
        )
    });
    let mcp = pages("results", 4, |c| {
        mcp_page(
            "search_utterances",
            json!({ "query": "memo", "mode": "keyword", "page_size": 4 }),
            c,
        )
    });
    let as_rows = |rows: Vec<Value>| utterance_rows(&json!({ "results": rows }));
    assert_eq!(as_rows(cli), unpaged);
    assert_eq!(as_rows(mcp), unpaged);
    let unpaged = action_rows(&f.cli_ok(&["actions", "--status", "open"]));
    assert!(!unpaged.is_empty());
    let cli = pages("actions", 3, |c| {
        cli_page(&["actions", "--status", "open", "--page-size", "3"], c)
    });
    let mcp = pages("actions", 3, |c| {
        mcp_page(
            "list_action_items",
            json!({ "status": "open", "page_size": 3 }),
            c,
        )
    });
    let as_actions = |rows: Vec<Value>| action_rows(&json!({ "actions": rows }));
    assert_eq!(as_actions(cli), unpaged);
    assert_eq!(as_actions(mcp), unpaged);

    // Refusals, with the same codes on both sides.
    assert_eq!(
        f.mcp_error("search_meetings", json!({ "page_size": 5, "limit": 5 })),
        "invalid_input"
    );
    assert_eq!(
        f.mcp_error("search_meetings", json!({ "cursor": cursor })),
        "invalid_input",
        "a cursor continues a paged read"
    );
    for size in [0, 501] {
        assert_eq!(
            f.mcp_error("list_action_items", json!({ "page_size": size })),
            "invalid_input"
        );
        assert_eq!(
            f.mcp_error("list_decisions", json!({ "limit": size })),
            "invalid_input",
            "results are bounded"
        );
    }
    assert_eq!(
        f.mcp_error(
            "search_meetings",
            json!({ "page_size": 5, "cursor": "not-a-cursor" })
        ),
        "invalid_cursor"
    );
    assert_eq!(
        f.cli_error(&["meetings", "--page-size", "5", "--cursor", "not-a-cursor"]),
        "invalid_cursor"
    );
    f.cli_ok(&["tag", f.ids[0].as_str(), "+paged"]);
    assert_eq!(
        f.mcp_error(
            "search_meetings",
            json!({ "page_size": 5, "cursor": cursor })
        ),
        "cursor_stale"
    );
    assert_eq!(
        f.cli_error(&["meetings", "--page-size", "5", "--cursor", &cursor]),
        "cursor_stale"
    );
    // Starting again reads the changed index.
    let again = pages("results", 5, |c| {
        mcp_page("search_meetings", json!({ "page_size": 5 }), c)
    });
    assert_eq!(again.len(), MEETINGS);
}

/// Every row of one paged read whose clock moves: the first page on the
/// CLI (`cli_first`) or MCP at `start`, then each next page on the other
/// front end 2 s after the page before, with the same filters and the
/// cursor the page before returned. `cli` is the CLI command (with
/// `--page-size`) and its rows' key, `mcp` the tool, its arguments (with
/// `page_size`) and its rows' key.
fn moving_pages(
    f: &Fixture,
    start: chrono::DateTime<chrono::Utc>,
    cli_first: bool,
    cli: (&[&str], &str),
    mcp: (&'static str, &Value, &str),
) -> Vec<Value> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    let mut on_cli = cli_first;
    let mut now = start;
    loop {
        f.set_now(now);
        let (page, key) = if on_cli {
            (f.cli_ok(&with_cursor(cli.0, cursor.as_deref())), cli.1)
        } else {
            let mut args = mcp.1.clone();
            if let Some(c) = &cursor {
                args["cursor"] = c.as_str().into();
            }
            (f.mcp(vec![(mcp.0, args)]).remove(0), mcp.2)
        };
        all.extend(rows(&page, key).iter().cloned());
        assert!(all.len() <= 500, "paging ends");
        match page.get("next_cursor").and_then(Value::as_str) {
            Some(next) => cursor = Some(next.to_owned()),
            None => return all,
        }
        on_cli = !on_cli;
        now += chrono::Duration::seconds(2);
    }
}

/// Relative dates page stably (CL19): the first page fixes the instant
/// `--since 30d` resolves at and its cursor carries it, so continuations
/// asked later, on either front end, read the same date window. Pages are
/// disjoint and together exactly the rows read at the first page's
/// instant, including a meeting that a window re-resolved 2 s later leaves
/// out. A changed filter is still `cursor_mismatch` and a changed index
/// `cursor_stale`; unpaged reads (decisions too) resolve at their own time.
#[test]
fn relative_dates_page_at_the_first_pages_instant() {
    let f = Fixture::new();
    // Meeting 10 started 2026-09-11T13:00:00Z: 30 days before `t` is 1 s
    // earlier, 30 days before `t` + 2 s is 1 s later.
    let t = chrono::DateTime::parse_from_rfc3339("2026-10-11T12:59:59Z")
        .unwrap()
        .to_utc();
    let later = |s: i64| t + chrono::Duration::seconds(s);
    let window: Vec<String> = f.ids[10..]
        .iter()
        .rev()
        .map(|id| id.as_str().to_owned())
        .collect();
    assert_eq!(window.len(), 13);
    let meetings_at = |now| {
        f.set_now(now);
        meeting_rows(
            &f.cli_ok(&["meetings", "--since", "30d", "--limit", "50"]),
            "meetings",
        )
    };
    assert_eq!(meetings_at(t), window);
    assert_eq!(meetings_at(later(2)), window[..12], "the window moves");

    let meetings_cli: &[&str] = &["meetings", "--since", "30d", "--page-size", "4"];
    let meetings_mcp = json!({ "since": "30d", "page_size": 4 });
    let search_cli: &[&str] = &[
        "search",
        "memo",
        "--mode",
        "keyword",
        "--since",
        "30d",
        "--page-size",
        "4",
    ];
    let search_mcp = json!({ "query": "memo", "mode": "keyword", "since": "30d", "page_size": 4 });
    let actions_cli: &[&str] = &["actions", "--since", "30d", "--page-size", "4"];
    let actions_mcp = json!({ "since": "30d", "page_size": 4 });
    f.set_now(t);
    let utterances = utterance_rows(&f.cli_ok(&[
        "search", "memo", "--mode", "keyword", "--since", "30d", "--limit", "100",
    ]));
    let mut said_in: Vec<String> = utterances.iter().map(|u| u.0.clone()).collect();
    said_in.sort();
    let mut expected = window.clone();
    expected.sort();
    assert_eq!(said_in, expected, "one memo line per meeting in the window");
    for cli_first in [true, false] {
        let meetings = moving_pages(
            &f,
            t,
            cli_first,
            (meetings_cli, "meetings"),
            ("search_meetings", &meetings_mcp, "results"),
        );
        assert_eq!(meeting_ids(&meetings), window, "cli first: {cli_first}");
        let said = moving_pages(
            &f,
            t,
            cli_first,
            (search_cli, "results"),
            ("search_utterances", &search_mcp, "results"),
        );
        assert_eq!(
            utterance_rows(&json!({ "results": said })),
            utterances,
            "cli first: {cli_first}"
        );
        let actions = moving_pages(
            &f,
            t,
            cli_first,
            (actions_cli, "actions"),
            ("list_action_items", &actions_mcp, "actions"),
        );
        assert_eq!(meeting_ids(&actions), window, "cli first: {cli_first}");
    }

    // Decisions are not paged: each read resolves at its own time, the
    // same on both front ends.
    for (now, expected) in [(t, &window[..]), (later(2), &window[..12])] {
        f.set_now(now);
        let cli = f.cli_ok(&["decisions", "--since", "30d"]);
        let mcp = f
            .mcp(vec![(
                "list_decisions",
                json!({ "since": "30d", "limit": 50 }),
            )])
            .remove(0);
        assert_eq!(decision_rows(&cli), decision_rows(&mcp));
        let meetings: Vec<String> = decision_rows(&cli).into_iter().map(|d| d.0).collect();
        assert_eq!(meetings, expected);
    }

    // A day later the cursor still reads the first page's window.
    f.set_now(t);
    let first = f.cli_ok(meetings_cli);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    f.set_now(later(86_400));
    let second = f.mcp(vec![(
        "search_meetings",
        json!({ "since": "30d", "page_size": 4, "cursor": cursor }),
    )]);
    assert_eq!(meeting_rows(&second[0], "results"), window[4..8]);

    // Changed filters are another query, whatever the clock.
    f.set_now(later(2));
    for changed in [
        &["meetings", "--since", "31d", "--page-size", "4"][..],
        &[
            "meetings",
            "--since",
            "30d",
            "--tag",
            "weekly",
            "--page-size",
            "4",
        ],
        &["meetings", "--since", "2026-09-11", "--page-size", "4"],
        &["meetings", "--page-size", "4"],
        &["actions", "--since", "30d", "--page-size", "4"],
    ] {
        assert_eq!(
            f.cli_error(&with_cursor(changed, Some(&cursor))),
            "cursor_mismatch",
            "{changed:?}"
        );
    }
    assert_eq!(
        f.mcp_error(
            "search_meetings",
            json!({ "since": "29d", "page_size": 4, "cursor": cursor })
        ),
        "cursor_mismatch"
    );
    // A changed index is stale, not reread under the old window.
    f.cli_ok(&["tag", f.ids[12].as_str(), "+later"]);
    assert_eq!(
        f.cli_error(&with_cursor(meetings_cli, Some(&cursor))),
        "cursor_stale"
    );
    assert_eq!(
        f.mcp_error(
            "search_meetings",
            json!({ "since": "30d", "page_size": 4, "cursor": cursor })
        ),
        "cursor_stale"
    );
}

fn template_hit_rows(v: &Value) -> Vec<(String, String, String, String)> {
    rows(v, "results")
        .iter()
        .map(|r| {
            assert_eq!(r["kind"], "template", "{r}");
            (
                r["meeting_id"].as_str().unwrap().to_owned(),
                r["template_id"].as_str().unwrap().to_owned(),
                r["template_name"].as_str().unwrap().to_owned(),
                r["snippet"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn templates_search_and_export_read_the_same_on_cli_and_mcp() {
    let f = Fixture::new();
    let first = f.ids[0].as_str().to_owned();
    let plain = f.ids[1].as_str().to_owned();
    let mcp = f.mcp(vec![
        ("list_templates", json!({})),
        ("list_templates", json!({ "meeting_id": first })),
        (
            "get_template_result",
            json!({ "meeting_id": first, "template_id": "bant" }),
        ),
        (
            "get_template_result",
            json!({ "meeting_id": first, "template_id": "retired" }),
        ),
        (
            "search_templates",
            json!({ "query": "budget", "limit": 50 }),
        ),
        ("search_templates", json!({ "query": "recap", "limit": 2 })),
        ("export_meeting", json!({ "meeting_id": first })),
        (
            "export_meeting",
            json!({
                "meeting_id": first,
                "include": ["transcript", "template:bant", "template:meddic"],
                "format": "txt",
                "timestamps": false,
            }),
        ),
        (
            "export_meeting",
            json!({ "meeting_id": plain, "format": "json" }),
        ),
        (
            "search_summaries",
            json!({ "query": "voice 1 met", "limit": 50 }),
        ),
        ("search_summaries", json!({ "query": "budget" })),
        ("search_templates", json!({ "query": "budg" })),
    ]);

    // Definitions and a meeting's results, including one whose template
    // was deleted (R1.4): the same document on both sides.
    assert_eq!(f.cli_ok(&["templates", "list"]), mcp[0]);
    #[cfg(debug_assertions)]
    let hashed = broscribe_core::index::windows::window_revisions();
    assert_eq!(
        f.cli_ok(&["templates", "list", "--meeting", &first]),
        mcp[1]
    );
    #[cfg(debug_assertions)]
    assert_eq!(
        broscribe_core::index::windows::window_revisions() - hashed,
        1,
        "two results share one hash of the transcript"
    );
    assert_eq!(
        rows(&mcp[1], "results")
            .iter()
            .map(|r| (r["template_id"].clone(), r["defined"].clone()))
            .collect::<Vec<_>>(),
        [
            (json!("bant"), json!(true)),
            (json!("retired"), json!(false))
        ]
    );
    assert_eq!(f.cli_ok(&["templates", "result", &first, "bant"]), mcp[2]);
    assert_eq!(
        mcp[2]["markdown"],
        "## Budget\n\nVoice 1 holds the budget for memo 0."
    );
    assert_eq!(
        f.cli_ok(&["templates", "result", &first, "retired"]),
        mcp[3]
    );
    let (code, v) = f.cli(&["templates", "result", &plain, "bant"]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("not_found")));

    // Keyword search in template results.
    let budget = f.cli_ok(&["search", "budget", "--in", "template", "--limit", "50"]);
    assert_eq!(template_hit_rows(&budget), template_hit_rows(&mcp[4]));
    assert_eq!(template_hit_rows(&budget).len(), 6 + 3);
    assert_eq!(budget["in"], "template");
    assert_eq!(budget["mode"], "keyword");
    let recap = f.cli_ok(&[
        "search", "recap", "--in", "template", "--mode", "keyword", "--limit", "2",
    ]);
    assert_eq!(template_hit_rows(&recap), template_hit_rows(&mcp[5]));
    assert_eq!(template_hit_rows(&recap).len(), 2);
    // Summaries are their own scope, with the same rows on both sides.
    let met = f.cli_ok(&["search", "voice 1 met", "--in", "summary", "--limit", "50"]);
    assert_eq!(met["in"], "summary");
    assert_eq!(met["results"], mcp[9]["results"]);
    let hit = rows(&met, "results")
        .iter()
        .find(|r| r["meeting_id"] == first.as_str())
        .unwrap();
    assert_eq!(hit["snippet"], "**Voice 1** and Voice 2 **met**.");
    assert_eq!(
        (&hit["kind"], &hit["stale"]),
        (&json!("summary"), &json!(false))
    );
    assert!(hit.get("template_id").is_none());
    assert!(
        rows(&mcp[10], "results").is_empty(),
        "only template results say it"
    );
    // An unfinished word is for people, never for agents.
    let typed = f.cli_ok(&["search", "budg", "--in", "template", "--prefix"]);
    assert_eq!(template_hit_rows(&typed).len(), 6 + 3);
    assert!(rows(&mcp[11], "results").is_empty());
    for bad in [
        vec!["search", "budget", "--in", "template", "--mode", "semantic"],
        vec!["search", "met", "--in", "summary", "--mode", "semantic"],
        vec!["search", "met", "--in", "summary", "--person", "ana"],
        vec!["search", "budget", "--in", "template", "--mode", "hybrid"],
        vec!["search", "budget", "--in", "template", "--meeting", &first],
        vec!["search", "budget", "--in", "template", "--tag", "weekly"],
        vec!["search", "--in", "template"],
    ] {
        let (code, v) = f.cli(&bad);
        assert_eq!(
            (code, &v["error"]["code"]),
            (1, &json!("invalid_input")),
            "{bad:?}: {v}"
        );
    }

    // Export: the same text through stdout, `--json` and a 0600 file.
    let full = f.cli_ok(&["export", &first]);
    assert_eq!(full["content"], mcp[6]["content"]);
    assert_eq!(full["sections"], mcp[6]["sections"]);
    assert_eq!(full["omitted"], json!([]));
    let text = mcp[6]["content"].as_str().unwrap();
    for part in [
        "Voice 1 holds the budget for memo 0.",
        "Budget recap 0 by Voice 2.",
        "We should ship the pricing memo number 0",
        "| Status | Action | Owner | Due | At |",
    ] {
        assert!(text.contains(part), "{part:?} in {text}");
    }
    assert!(!text.contains("{{"), "{text}");
    let human = f.cli_text(&["export", &first]);
    assert_eq!(human.trim_end(), text.trim_end());

    let partial = f.cli_ok(&[
        "export",
        &first,
        "--include",
        "transcript,template:bant,template:meddic",
        "--format",
        "txt",
        "--no-timestamps",
    ]);
    assert_eq!(partial["content"], mcp[7]["content"]);
    // Sections follow the document's order, not the order asked for.
    assert_eq!(partial["sections"], json!(["template:bant", "transcript"]));
    assert_eq!(partial["omitted"], json!(["template:meddic"]));
    let partial_text = partial["content"].as_str().unwrap();
    let timed = f.cli_ok(&[
        "export",
        &first,
        "--include",
        "transcript,template:bant",
        "--format",
        "txt",
    ]);
    assert_ne!(
        timed["content"], partial["content"],
        "timestamps make a difference"
    );
    assert!(!partial_text.contains("Budget recap"), "{partial_text}");

    let json_doc = f.cli_ok(&["export", &plain, "--format", "json"]);
    assert_eq!(json_doc["content"], mcp[8]["content"]);
    let parsed: Value = serde_json::from_str(json_doc["content"].as_str().unwrap()).unwrap();
    assert!(parsed.is_object(), "{parsed}");

    let file = f.root.join("exports").join("meeting.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let written = f.cli_ok(&["export", &first, "--out", file.to_str().unwrap()]);
    assert_eq!(written["path"], file.to_str().unwrap());
    assert!(written.get("content").is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let (code, v) = f.cli(&["export", &first, "--include", "nonsense"]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("invalid_input")));

    // As text: the date, the title or that there is none, and the stale mark.
    broscribe_core::ops::with_index(&Library::open_existing(f.lib()).unwrap(), |tx, index| {
        let mut m = tx.load_meeting(&f.ids[0])?;
        m.title = Some("  ".into());
        m.enrichment.as_mut().unwrap().stale = true;
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)
    })
    .unwrap();
    let day = hit["started_at"].as_str().unwrap()[..16].replace('T', " ");
    let line = format!("{first}  {day}  (untitled)");
    let text = f.cli_text(&["search", "voice 1 met", "--in", "summary", "--limit", "50"]);
    let summary = format!("{line} (out of date): **Voice 1** and Voice 2 **met**.");
    assert!(text.lines().any(|l| l == summary), "{text}");
    let text = f.cli_text(&["search", "holds budget", "--in", "template"]);
    let template = format!(
        "{line}  Budget check (bant): **Budget** Voice 1 **holds** the **budget** for memo 0."
    );
    assert!(text.lines().any(|l| l == template), "{text}");
}

/// Recording notes and bookmarks: the same rows on both sides, with their place.
/// Saved Notes only where they are asked for by name, never in an MCP search.
#[test]
fn notes_are_found_the_same_on_cli_and_mcp() {
    let f = Fixture::new_small();
    let lib = Library::open_existing(f.lib()).unwrap();
    lib.write(|tx| {
        let mut m = tx.load_meeting(&f.ids[0])?;
        m.notes.push(Note {
            at_s: 1.5,
            text: "Zebra supplier".into(),
        });
        m.notes_body = Some("A private zebra".into());
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
    let in_notes = json!({ "query": "zebra", "in": "note" });
    let own = f.mcp(vec![
        ("search_summaries", in_notes.clone()),
        ("search_summaries", json!({ "query": "zebra" })),
        ("search_templates", json!({ "query": "zebra" })),
        (
            "search_utterances",
            json!({ "query": "zebra", "mode": "keyword" }),
        ),
        ("search_meetings", json!({ "query": "zebra" })),
    ]);
    for other in &own[1..4] {
        assert!(rows(other, "results").is_empty(), "{other}");
    }
    assert!(!json!(own).to_string().contains("private"), "{own:?}");
    let notes = ["search", "zebra", "--in", "note"];
    for (args, words, at_s) in [
        (notes, "**Zebra** supplier", json!(1.5)),
        (
            ["search", "zebra", "--in", "saved-note"],
            "A private **zebra**",
            Value::Null,
        ),
    ] {
        let found = f.cli_ok(&args);
        let hits = rows(&found, "results");
        assert_eq!(hits.len(), 1, "{found}");
        assert_eq!(
            (&hits[0]["snippet"], &hits[0]["at_s"]),
            (&json!(words), &at_s)
        );
        assert!(found.get("backfill_pending").is_none());
    }
    assert_eq!(f.cli_ok(&notes)["results"], own[0]["results"]);

    // A meeting that waits for a repair can hold more, or less.
    lib.write(|tx| tx.mark_meetings([&f.ids[0]])).unwrap();
    let reply = f.mcp(vec![("search_summaries", in_notes)]).remove(0);
    for found in [f.cli_ok(&notes), reply] {
        assert!(rows(&found, "results").is_empty(), "{found}");
        assert_eq!(found["backfill_pending"], true);
    }
}

#[test]
fn an_imported_meetings_date_changes_the_same_on_cli_and_mcp() {
    let f = Fixture::new_small();
    let (a, b) = (f.ids[0].to_string(), f.ids[1].to_string());
    let date = "2026-02-03T09:30:00-03:00";
    let mut cli = f.cli_ok(&["date", &a, date]);
    let mut mcp = f.mcp(vec![(
        "set_meeting_date",
        json!({ "meeting_id": b, "date": date }),
    )]);
    assert_eq!(cli["meeting_id"].take(), json!(a));
    assert_eq!(mcp[0]["meeting_id"].take(), json!(b));
    assert_eq!(cli, mcp[0]);
    for id in [&a, &b] {
        assert_eq!(f.cli_ok(&["show", id])["started_at"], json!(date));
    }
    let (code, v) = f.cli(&["date", &a, "yesterday"]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("invalid_input")));
}

#[test]
fn titling_reads_the_same_on_cli_and_mcp_and_only_the_cli_deletes() {
    let f = Fixture::new_small();
    let (a, b) = (f.ids[0].to_string(), f.ids[1].to_string());
    // The CLI positional title and MCP set_meeting_title give one result shape.
    let cli = f.cli_ok(&["title", &a, "Synthetic renamed one"]);
    let mcp = f.mcp(vec![(
        "set_meeting_title",
        json!({ "meeting_id": b, "title": "Synthetic renamed two" }),
    )]);
    let keys = |v: &Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(keys(&cli), keys(&mcp[0]));
    assert_eq!(cli["title"], "Synthetic renamed one");
    assert_eq!(mcp[0]["title"], "Synthetic renamed two");
    let found = f.cli_ok(&["meetings", "renamed", "--limit", "5"]);
    let mut found_ids = meeting_rows(&found, "meetings");
    found_ids.sort();
    let mut expected_ids = vec![a.clone(), b.clone()];
    expected_ids.sort();
    assert_eq!(found_ids, expected_ids, "{found}");
    let (code, v) = f.cli(&["title", &a, "  "]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("invalid_input")));
    let (code, _) = f.cli(&["title", &a]);
    assert_ne!(code, 0, "a title or --stdin is required");

    // Delete: a plan changes nothing; --yes removes the meeting; neither
    // flag is refused by the grammar; MCP offers no delete tool.
    let (code, _) = f.cli(&["delete", &a]);
    assert_ne!(code, 0);
    let plan = f.cli_ok(&["delete", &a, "--dry-run"]);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["state"], "planned");
    assert_eq!(f.cli(&["show", &a]).0, 0, "a plan deletes nothing");
    let deleted = f.cli_ok(&["delete", &a, "--yes"]);
    assert_eq!(deleted["dry_run"], false);
    assert_eq!(deleted["state"], "deleted");
    let (code, v) = f.cli(&["show", &a]);
    assert_eq!((code, &v["error"]["code"]), (1, &json!("not_found")));
    let still = f.cli_ok(&["show", &b]);
    assert_eq!(still["title"], "Synthetic renamed two");
}

#[test]
fn meeting_order_pages_agree_between_cli_and_mcp() {
    let f = Fixture::new();
    let first = f.cli_ok(&["meetings", "--order", "oldest", "--page-size", "2"]);
    assert_eq!(first["meetings"][0]["meeting_id"], f.ids[0].as_str());
    assert_eq!(first["meetings"][1]["meeting_id"], f.ids[1].as_str());
    let cursor = first["next_cursor"].as_str().unwrap();
    let mcp = f.mcp(vec![(
        "search_meetings",
        json!({
            "order": "oldest", "page_size": 2, "cursor": cursor,
        }),
    )]);
    assert_eq!(mcp[0]["results"][0]["meeting_id"], f.ids[2].as_str());
    let (_, refused) = f.cli(&[
        "meetings",
        "--order",
        "newest",
        "--page-size",
        "2",
        "--cursor",
        cursor,
    ]);
    assert_eq!(refused["error"]["code"], "cursor_mismatch");
    let ranked = f.cli_ok(&["meetings", "pricing", "--order", "newest", "--limit", "10"]);
    assert_eq!(
        ranked,
        f.cli_ok(&["meetings", "pricing", "--order", "oldest", "--limit", "10"])
    );
}

#[test]
fn review_note_revision_refuses_a_replacement_and_checks_the_shown_note() {
    use broscribe_core::schema::ReviewSource;
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = f.ids[0].as_str();
    let replace = |text: &str| {
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&f.ids[0])?;
            meeting.set_review_notes(ReviewSource::Reprocess, [text.to_owned()]);
            tx.save_meeting(&meeting)
        })
        .unwrap()
    };
    replace("Check the first synthetic note.");
    let shown = f.cli_ok(&["meeting", "review-notes", id]);
    let revision = shown["review_notes"][0]["revision"].as_str().unwrap();
    replace("Check the replacement synthetic note.");
    let (_, refusal) = f.cli(&[
        "meeting",
        "review-notes",
        id,
        "--dismiss",
        "1",
        "--expect",
        revision,
    ]);
    assert_eq!(refusal["error"]["code"], "review_note_changed");
    let shown = f.mcp(vec![("get_meeting", json!({"meeting_id": id}))]);
    assert_eq!(
        shown[0]["review_notes"][0]["text"],
        "Check the replacement synthetic note."
    );
    assert_eq!(
        f.mcp(vec![(
            "check_review_note",
            json!({
                "meeting_id": id,
                "position": 1,
                "revision": shown[0]["review_note_revisions"][0],
            })
        )])[0]["checked"],
        1
    );
    assert_eq!(
        f.cli_ok(&["meeting", "review-notes", id])["review_notes"],
        json!([])
    );
    replace("Check a later synthetic note.");
    assert_eq!(
        f.cli_ok(&["meeting", "review-notes", id, "--dismiss", "1"])["checked"],
        1
    );
}

#[test]
fn export_includes_recording_bookmarks_and_notes_in_cli_and_mcp() {
    use broscribe_core::schema::{Bookmark, Note};
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = f.ids[0].as_str();
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&f.ids[0])?;
        meeting.bookmarks.push(Bookmark {
            at_s: 4.0,
            label: Some("Synthetic bookmark".into()),
        });
        meeting.notes.push(Note {
            at_s: 8.0,
            text: "Synthetic note".into(),
        });
        tx.save_meeting(&meeting)
    })
    .unwrap();
    let cli = f.cli_ok(&["export", id, "--include", "notes"]);
    let mcp = f.mcp(vec![(
        "export_meeting",
        json!({"meeting_id": id, "include": ["notes"]}),
    )]);
    assert_eq!(cli["sections"], json!(["notes"]));
    assert_eq!(cli["content"], mcp[0]["content"]);
    let text = cli["content"].as_str().unwrap();
    assert!(
        text.contains("00:04 · Bookmark · Synthetic bookmark"),
        "{text}"
    );
    assert!(text.contains("00:08 · Note · Synthetic note"), "{text}");
    let out = f.cli_ok(&["export", id, "--include", "notes", "--format", "json"]);
    let content: Value = serde_json::from_str(out["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["bookmarks"][0]["at_s"], 4.0);
    assert_eq!(content["notes"][0]["text"], "Synthetic note");
}

#[test]
fn add_person_and_edit_actions_are_available_in_cli_and_mcp() {
    let f = Fixture::new_small();
    let added = f.cli_stdin_ok(
        &["people", "add", "--spec-stdin"],
        r#"{"name":"Carla Fiction","emails":["carla@example.test"],"notes":"Synthetic contact"}"#,
    );
    let owner = added["person"]["id"].as_str().unwrap();
    let lib = Library::open(f.lib()).unwrap();
    let owner_id = broscribe_core::PersonId::parse(owner).unwrap();
    let (person, notes) = lib.load_person_with_notes(&owner_id).unwrap();
    assert_eq!(person.emails, ["carla@example.test"]);
    assert_eq!(notes.trim(), "Synthetic contact");
    assert!(!lib.person_dir(&owner_id).join("voiceprints.json").exists());
    let other = f.mcp(vec![("add_person", json!({"name":"Dara Fiction"}))]);
    assert_eq!(other[0]["person"]["name"], "Dara Fiction");

    let id = f.ids[0].as_str();
    let meeting = lib.load_meeting(&f.ids[0]).unwrap();
    let action = meeting.enrichment.unwrap().actions[0].id.clone();
    assert_eq!(
        f.cli_error(&["actions", "set", id, &action, "--clear-meeting"]),
        "invalid_input"
    );
    let edited = f.cli_ok(&[
        "actions",
        "set",
        id,
        &action,
        "--owner",
        owner,
        "--due",
        "2027-02-03",
    ]);
    assert_eq!(edited["action"]["due"], "2027-02-03");
    let actions = f.cli_ok(&["actions", "--meeting", id, "--owner", owner]);
    assert_eq!(actions["actions"][0]["owner"], "Carla Fiction");
    assert_eq!(
        f.cli_ok(&["actions", "set-status", id, &action, "dropped"])["action"]["status"],
        "dropped"
    );
    assert_eq!(
        f.cli_ok(&["actions", "set-status", id, &action, "open"])["action"]["status"],
        "open"
    );
    let changed = f.mcp(vec![
        (
            "edit_action",
            json!({"meeting_id": id, "action_id": action, "clear_due": true, "clear_owner": true}),
        ),
        (
            "update_action_status",
            json!({"meeting_id": id, "action_id": action, "status": "done"}),
        ),
    ]);
    assert_eq!(changed[0]["action"]["due"], Value::Null);
    assert_eq!(changed[0]["action"]["owner_name"], Value::Null);
    assert_eq!(changed[1]["action"]["status"], "done");
}

/// The first page's day decides what is due today, also after midnight.
#[test]
fn a_due_filter_keeps_its_day_across_pages_on_both_front_ends() {
    let f = Fixture::with_meetings(1);
    let noon = chrono::DateTime::parse_from_rfc3339("2026-12-23T12:00:00Z")
        .unwrap()
        .to_utc();
    let day = noon.with_timezone(&chrono::Local).date_naive().to_string();
    for text in ["Book the room", "Draft the agenda"] {
        f.cli_ok(&["actions", "add", "--text", text, "--due", &day]);
    }
    f.cli_ok(&["actions", "add", "--text", "No date"]);
    f.set_now(noon);
    let first = f.cli_ok(&["actions", "--due", "today", "--page-size", "1"]);
    f.set_now(noon + chrono::Duration::days(1));
    let next = f
        .mcp(vec![(
            "list_action_items",
            json!({"due":"today", "page_size":1, "cursor":first["next_cursor"]}),
        )])
        .remove(0);
    let texts: std::collections::BTreeSet<_> = [&first, &next]
        .map(|page| page["actions"][0]["text"].as_str().unwrap())
        .into();
    assert_eq!(texts, ["Book the room", "Draft the agenda"].into());
    assert_eq!(next["next_cursor"], Value::Null);
}

/// Both lists tell the time of an action from a line, also at the very start,
/// and nothing for one without a line.
#[test]
fn an_action_from_a_transcript_line_keeps_its_place_on_both_front_ends() {
    let f = Fixture::with_meetings(1);
    let id = f.ids[0].as_str();
    let lib = Library::open_existing(f.lib()).unwrap();
    lib.write(|tx| {
        tx.update_meeting(&f.ids[0], |meeting| {
            let mut second = meeting.segments[0].clone();
            (second.id, second.start, second.end) = (9001, 5880.2, 5884.);
            meeting.segments[0].start = 0.;
            meeting.segments.push(second);
            Ok(())
        })
    })
    .unwrap();
    let add = [
        "actions",
        "add",
        "--text",
        "Send the quote",
        "--meeting",
        id,
    ];
    let spec = |at_s: f64| json!({"text":"Send the quote", "meeting_id":id, "at_s":at_s});
    let real = f.cli_ok(&[&add[..], &["--at-seconds", "5880.2"]].concat());
    let zero = f.mcp(vec![("add_action_item", spec(0.))]).remove(0);
    let none = f.cli_ok(&add);
    let args = ["actions", "--source", "manual"];
    let listed = [
        f.cli_ok(&args),
        f.mcp(vec![("list_action_items", json!({"source":"manual"}))])
            .remove(0),
    ];
    for list in &listed {
        for (added, at) in [
            (&real, json!(5880.2)),
            (&zero, json!(0.)),
            (&none, json!(null)),
        ] {
            let mut actions = rows(list, "actions").iter();
            let row = actions.find(|row| row["action_id"] == added["action"]["id"]);
            assert_eq!(row.unwrap()["at_s"], at, "{list}");
        }
    }
    assert!(f.cli_text(&args).contains("[manual]"));
    let refused = f.cli_error(&[&add[..], &["--at-seconds", "99999"]].concat());
    assert_eq!(refused, "invalid_input");
    assert_eq!(
        f.mcp_error("add_action_item", spec(99999.)),
        "invalid_input"
    );
    // Nobody here has an address, and the command says so.
    let said = f.cli_text(&["follow-up", id, "--to-participants"]);
    assert!(said.contains("No participant has an address"), "{said}");
}

#[test]
fn manual_actions_share_the_listing_and_require_a_current_deletion_preview() {
    let f = Fixture::with_meetings(3);
    // This meeting has neither a summary nor an action matching the filters.
    let lib = Library::open_existing(f.lib()).unwrap();
    broscribe_core::ops::with_index(&lib, |tx, index| {
        let mut meeting = tx.load_meeting(&f.ids[2])?;
        meeting.enrichment = None;
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let mid = f.ids[0].as_str();
    let owner = f.cli_ok(&["people", "add", "--name", "Quinn Fiction"]);
    let person = owner["person"]["id"].as_str().unwrap();
    let standalone = f.cli_stdin_ok(
        &["actions", "add", "--spec-stdin"],
        r#"{"text":"Book the room"}"#,
    );
    let id = standalone["action"]["id"].as_str().unwrap();
    let linked = f
        .mcp(vec![(
            "add_action_item",
            json!({
                "text": "Draft the agenda", "meeting_id": mid, "owner": person, "due": "2027-01-21"
            }),
        )])
        .remove(0);
    let other = linked["action"]["id"].as_str().unwrap();
    assert_eq!(
        f.mcp_error(
            "edit_action",
            json!({"meeting_id":mid, "action_id":other, "clear_owner":true})
        ),
        "invalid_input"
    );
    let all = f.cli_ok(&["actions"]);
    let summary = f.cli_ok(&["actions", "--source", "summary"]);
    let manual = f.cli_ok(&["actions", "--source", "manual"]);
    let listed = f.mcp(vec![
        ("list_action_items", json!({})),
        ("list_action_items", json!({"source":"manual"})),
        (
            "list_action_items",
            json!({"source":"manual", "owner":person, "meeting_id":mid, "query":"agenda", "page_size":1}),
        ),
    ]);
    assert_eq!(all, listed[0]);
    assert_eq!(all["meetings_without_summary"], 1);
    assert_eq!(rows(&all, "actions").len(), 4);
    assert_eq!(rows(&summary, "actions").len(), 2);
    assert_eq!(manual, listed[1]);
    assert_eq!(rows(&manual, "actions").len(), 2);
    assert_eq!(rows(&listed[2], "actions").len(), 1);
    assert_eq!(listed[2]["meetings_without_summary"], 1);
    assert_eq!(
        listed[2],
        f.cli_ok(&[
            "actions",
            "--source",
            "manual",
            "--owner",
            person,
            "--meeting",
            mid,
            "--query",
            "agenda",
            "--page-size",
            "1"
        ])
    );
    let owned = &listed[2]["actions"][0];
    assert_eq!(owned["revision"], linked["revision"]);
    assert_eq!(owned["owner"], "Quinn Fiction");
    let stored = rows(&manual, "actions")
        .iter()
        .find(|r| r["action_id"] == id)
        .unwrap();
    assert_eq!(stored["meeting_id"], Value::Null);
    assert_eq!(stored["source"], "manual");
    assert!(
        f.cli_text(&["actions", "--source", "manual"])
            .contains("[manual]")
    );

    let summary_id = summary["actions"][0]["action_id"].as_str().unwrap();
    assert_eq!(
        f.mcp_error("delete_action_item", json!({"action_id":summary_id})),
        "invalid_input"
    );
    let before = f.cli_ok(&["actions", "delete", id, "--dry-run"]);
    assert_eq!(before["preview"], true);
    assert_eq!(
        before,
        f.mcp(vec![("delete_action_item", json!({"action_id":id}))])[0]
    );
    assert_eq!(
        f.mcp_error("delete_action_item", json!({"action_id":id,"confirm":true})),
        "invalid_input"
    );
    let changed = f
        .mcp(vec![(
            "edit_action",
            json!({
                "action_id":id, "text":"Book the studio", "link_meeting_id":mid,
                "owner":person, "expected":before["revision"]
            }),
        )])
        .remove(0);
    assert_eq!(changed["meeting_id"], mid);
    let stale = before["revision"].as_str().unwrap();
    assert_eq!(
        f.cli_error(&["actions", "delete", id, "--yes", "--expected", stale]),
        "action_changed"
    );
    let done = f.cli_ok(&[
        "actions",
        "set-status",
        id,
        "done",
        "--expected",
        changed["revision"].as_str().unwrap(),
    ]);
    assert_eq!(done["action"]["status"], "done");
    assert_eq!(
        f.mcp_error(
            "update_action_status",
            json!({
                "action_id":id, "status":"open", "expected":changed["revision"]
            })
        ),
        "action_changed"
    );
    let cleared = f.cli_stdin_ok(
        &["actions", "set", other, "--spec-stdin"],
        r#"{"clear_owner":true,"clear_meeting":true,"clear_due":true}"#,
    );
    for field in ["owner_person_id", "meeting_id", "due"] {
        assert_eq!(cleared["action"][field], Value::Null);
    }
    let deleted = f.mcp(vec![(
        "delete_action_item",
        json!({
            "action_id":id, "confirm":true, "expected":done["revision"]
        }),
    )]);
    assert_eq!(deleted[0]["preview"], false);
    f.cli_ok(&[
        "actions",
        "delete",
        other,
        "--yes",
        "--expected",
        cleared["revision"].as_str().unwrap(),
    ]);
    assert_eq!(f.cli_ok(&["actions"]), summary);
}

#[test]
fn people_company_and_role_cli_and_mcp_parity() {
    let f = Fixture::new_small();
    let clara = f.cli_ok(&[
        "people",
        "add",
        "--name",
        "Clara Fiction",
        "--alias",
        "CF",
        "--email",
        "clara@example.invalid",
        "--company",
        "Northstar Labs",
        "--role",
        "Product Lead",
    ]);
    let clara_id = clara["person"]["id"].as_str().unwrap().to_owned();
    assert_eq!(clara["person"]["aliases"], json!(["CF"]));
    assert_eq!(clara["person"]["company"], "Northstar Labs");
    assert_eq!(clara["person"]["role"], "Product Lead");

    let dara = f.cli_stdin_ok(
        &["people", "add", "--spec-stdin"],
        r#"{"name":"Dara Fiction","aliases":["DF"],"company":"Solstice Co","role":"Staff Researcher","notes":"Synthetic note"}"#,
    );
    let dara_id = dara["person"]["id"].as_str().unwrap().to_owned();
    assert_eq!(dara["person"]["company"], "Solstice Co");
    assert_eq!(dara["person"]["role"], "Staff Researcher");

    let by_company = f.cli_ok(&["people", "list", "northstar"]);
    assert_eq!(rows(&by_company, "people").len(), 1);
    assert_eq!(rows(&by_company, "people")[0]["id"], clara_id);
    assert_eq!(rows(&by_company, "people")[0]["company"], "Northstar Labs");

    let by_role = f.cli_ok(&["people", "list", "researcher"]);
    assert_eq!(rows(&by_role, "people").len(), 1);
    assert_eq!(rows(&by_role, "people")[0]["id"], dara_id);

    let shown = f.cli_ok(&["people", "show", &clara_id]);
    assert_eq!(shown["company"], "Northstar Labs");
    assert_eq!(shown["role"], "Product Lead");

    let mcp_read = f.mcp(vec![
        ("list_people", json!({})),
        ("get_person", json!({"person": &clara_id})),
        ("search_people", json!({"query": "northstar"})),
    ]);
    assert_eq!(mcp_read[1], shown);
    assert_eq!(f.cli_ok(&["people"])["people"], mcp_read[0]["people"]);
    assert_eq!(rows(&mcp_read[2], "people")[0]["id"], clara_id);

    let edited = f.cli_ok(&[
        "people",
        "edit",
        &clara_id,
        "--company",
        "",
        "--role",
        "Principal Lead",
    ]);
    assert!(edited["person"].get("company").is_none());
    assert_eq!(edited["person"]["role"], "Principal Lead");
    let stale = json!({"expected": shown["revision"], "company": "Old Co"});
    assert_eq!(
        f.cli_stdin_error(
            &["people", "edit", &clara_id, "--spec-stdin"],
            &stale.to_string()
        ),
        "stale_person"
    );
    let stale_mcp =
        json!({"person_id": clara_id, "expected": shown["revision"], "role": "Old Role"});
    assert_eq!(f.mcp_error("edit_person", stale_mcp), "stale_person");

    let mcp_cycle = f.mcp(vec![(
        "add_person",
        json!({"name": "Elena Invented", "aliases": ["EI"]}),
    )]);
    let elena_id = mcp_cycle[0]["person"]["id"].as_str().unwrap().to_owned();
    let mcp_edit = f.mcp(vec![(
        "edit_person",
        json!({"person_id": &elena_id, "company": "Acme Corp", "role": "Director"}),
    )]);
    let undo_id = mcp_edit[0]["undo_id"].as_str().unwrap().to_owned();
    let after_edit = f.mcp(vec![("get_person", json!({"person": &elena_id}))]);
    assert_eq!(after_edit[0]["company"], "Acme Corp");
    assert_eq!(after_edit[0]["role"], "Director");

    f.mcp(vec![(
        "undo_person_edit",
        json!({"person": &elena_id, "undo_id": &undo_id}),
    )]);
    let after_undo = f.mcp(vec![("get_person", json!({"person": &elena_id}))]);
    assert_eq!(after_undo[0]["company"], Value::Null);
    assert_eq!(after_undo[0]["role"], Value::Null);

    // `--notes-file` parity on `people add`.
    let notes_path = f.root.join("notes.txt");
    std::fs::write(&notes_path, "Initial file notes").unwrap();
    let with_notes = f.cli_ok(&[
        "people",
        "add",
        "--name",
        "Frankie Fiction",
        "--notes-file",
        notes_path.to_str().unwrap(),
    ]);
    let frankie_id = with_notes["person"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        f.cli_ok(&["people", "show", &frankie_id])["notes"],
        "Initial file notes"
    );

    // Hand-edited control characters & blank values are sanitized/omitted in human output.
    let lib = Library::open(f.lib()).unwrap();
    let dara_pid = broscribe_core::PersonId::parse(&dara_id).unwrap();
    let dara_md = lib.person_dir(&dara_pid).join("person.md");
    let mut dara_p = lib.load_person(&dara_pid).unwrap();
    dara_p.company = Some("Solstice\x1b[31m\u{202E}Co".into());
    dara_p.role = Some("\x1b \u{202E}".into());
    let rendered = broscribe_core::render::render_person_md(&dara_p, "").unwrap();
    std::fs::write(&dara_md, rendered).unwrap();
    let loaded_dara = lib.load_person(&dara_pid).unwrap();
    assert_eq!(
        loaded_dara.company.as_deref(),
        Some("Solstice\x1b[31m\u{202E}Co")
    );
    f.cli_ok(&["index", "rebuild"]);
    let list_txt = f.cli_text(&["people", "list", "Dara"]);
    assert!(!list_txt.contains('\x1b'), "{list_txt:?}");
    assert!(!list_txt.contains('\u{202e}'), "{list_txt:?}");
    assert!(!list_txt.contains("[]"), "{list_txt:?}");
    assert!(!list_txt.contains(", ]"), "{list_txt:?}");
    assert!(list_txt.contains("[Solstice [31m Co]"), "{list_txt:?}");
    let show_txt = f.cli_text(&["people", "show", &dara_id]);
    assert!(!show_txt.contains('\x1b'), "{show_txt:?}");
    assert!(!show_txt.contains('\u{202e}'), "{show_txt:?}");
    assert!(!show_txt.contains("role:"), "{show_txt:?}");
    assert!(
        show_txt.contains("company: Solstice [31m Co"),
        "{show_txt:?}"
    );
}

#[test]
fn v13_crm_backfill_surfaces_in_doctor_and_runs_on_cli_or_mcp_read() {
    let f = Fixture::new_small();
    let added = f.cli_ok(&[
        "people",
        "add",
        "--name",
        "Grace Fiction",
        "--company",
        "Vanguard Labs",
        "--role",
        "Researcher",
    ]);
    let grace_id = added["person"]["id"].as_str().unwrap().to_owned();
    let other = f.cli_ok(&["people", "add", "--name", "Taylor Fiction"]);
    let other_id = other["person"]["id"].as_str().unwrap();

    let downgrade = |lib_dir: &Path| {
        crate::mcp::downgrade_index(
            lib_dir,
            "ALTER TABLE people DROP COLUMN company;
             ALTER TABLE people DROP COLUMN role;
             UPDATE meta SET value = '13' WHERE key = 'schema_version';",
        );
    };

    // Pending CRM backfill surfaces cleanly in `library check` and `library repair --dry-run`,
    // and the first CLI `people list` read without a daemon completes the backfill.
    downgrade(&f.lib());
    let (_code, check) = f.cli(&["library", "check"]);
    assert_eq!(check["clean"], json!(false));
    assert_eq!(check["index"]["backfill_pending"], json!(true));
    assert!(check["index"]["repair"].as_str().is_some());

    let preview = f.cli_ok(&["library", "repair", "--only", "index", "--dry-run"]);
    assert_eq!(
        preview["scopes"]["index"]["pending"]["rebuild"],
        json!(false)
    );
    assert_eq!(
        preview["scopes"]["index"]["pending"]["backfill_pending"],
        json!(true)
    );
    assert!(
        preview["scopes"]["index"]["pending"]["backfill_people"]
            .as_u64()
            .is_some_and(|n| n >= 1)
    );

    // A competing writer prevents migration. All three entry points disclose
    // incomplete results and serve the old schema without changing it.
    let guard =
        broscribe_core::lock::LibraryLock::acquire(&f.lib(), std::time::Duration::ZERO).unwrap();
    let db = Index::path(&f.lib());
    let before = std::fs::read(&db).unwrap();
    let partial = f.cli_ok(&["people", "list", "vanguard"]);
    assert_eq!(partial["backfill_pending"], true);
    assert!(rows(&partial, "people").is_empty());
    let results = f.mcp(vec![
        ("list_people", json!({})),
        ("search_people", json!({"query":"vanguard"})),
        ("get_person", json!({"person": &grace_id})),
    ]);
    assert_eq!(results[0]["backfill_pending"], true);
    assert!(
        rows(&results[0], "people")
            .iter()
            .any(|p| p["id"] == grace_id)
    );
    assert_eq!(results[1], partial);
    let detail = f.cli_ok(&["people", "show", &grace_id]);
    assert_eq!(detail["company"], "Vanguard Labs");
    assert_eq!(results[2], detail);
    f.cli_ok(&["people", "merge-preview", &grace_id, other_id]);
    assert!(std::fs::read(db).unwrap() == before);
    drop(guard);

    let cli_hit = f.cli_ok(&["people", "list", "vanguard"]);
    assert!(cli_hit.get("backfill_pending").is_none());
    assert_eq!(rows(&cli_hit, "people").len(), 1);
    assert_eq!(rows(&cli_hit, "people")[0]["id"], grace_id);
    assert_eq!(rows(&cli_hit, "people")[0]["company"], "Vanguard Labs");
    // A People read only refreshes profiles. The meetings still wait to be
    // indexed again from their files.
    let check = f.cli_ok(&["library", "check"]);
    assert_eq!(check["index"]["profile_backfill"], false);
    assert_eq!(check["index"]["meetings_backfill"], true);
    assert_eq!(check["clean"], false);
    f.cli_ok(&["library", "repair", "--only", "index", "--yes"]);
    assert_eq!(f.cli_ok(&["library", "check"])["clean"], json!(true));

    // The global marker clears even if an unreadable profile needs repair.
    // The warning survives subsequent reads until the profile is indexed.
    downgrade(&f.lib());
    let path = f.lib().join("people").join(&grace_id).join("person.md");
    let original = std::fs::read(&path).unwrap();
    std::fs::write(&path, "unreadable profile").unwrap();
    assert_eq!(f.cli_ok(&["people", "list", "vanguard"]), partial);
    std::fs::write(path, original).unwrap();
    let pending = f.mcp(vec![("search_people", json!({"query":"vanguard"}))]);
    assert_eq!(pending[0], partial);
    std::fs::write(f.lib().join(".index/pending.json"), "{broken").unwrap();
    assert_eq!(f.cli_ok(&["people", "list", "vanguard"]), partial);
    assert_eq!(
        f.mcp(vec![("search_people", json!({"query":"vanguard"}))])[0],
        partial
    );
    f.cli_ok(&["library", "repair", "--only", "index", "--yes"]);
    assert_eq!(f.cli_ok(&["people", "list", "vanguard"]), cli_hit);

    // A rebuild covers later profile writes without listing their IDs.
    // Stop after saving the file, before updating the index.
    std::fs::write(f.lib().join(".index/pending.json"), r#"{"rebuild":true}"#).unwrap();
    let lib = Library::open_existing(f.lib()).unwrap();
    let mut taylor = lib
        .load_person(&broscribe_core::PersonId::parse(other_id).unwrap())
        .unwrap();
    taylor.role = Some("Archivist".into());
    lib.write(|tx| tx.save_person(&taylor)).unwrap();
    assert_eq!(f.cli_ok(&["people", "list", "archivist"]), partial);
    f.cli_ok(&["library", "repair", "--only", "index", "--yes"]);
    let repaired = f.cli_ok(&["people", "list", "archivist"]);
    assert_eq!(repaired["people"][0]["id"], other_id);
    assert!(repaired.get("backfill_pending").is_none());

    // Also verify the first MCP `list_people` read after v13 downgrade without a daemon
    // triggers the targeted backfill and returns CRM fields.
    downgrade(&f.lib());
    let listed = f.mcp(vec![("list_people", json!({}))]);
    let grace = rows(&listed[0], "people")
        .iter()
        .find(|p| p["id"] == grace_id)
        .unwrap()
        .clone();
    assert_eq!(grace["company"], "Vanguard Labs");
    assert_eq!(grace["role"], "Researcher");
}

#[test]
fn speaker_naming_refuses_a_stale_suggestion_in_cli_and_mcp() {
    use broscribe_core::schema::{Assignment, Person, Suggestion};
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = &f.ids[0];
    let proposed = lib.new_person_id();
    let change_suggestion = |score| {
        lib.write(|tx| {
            tx.save_person(&Person::new(proposed.clone(), "Robin Synthetic"))?;
            let mut meeting = tx.load_meeting(id)?;
            meeting.speakers[0].assignment = Assignment::Suggested;
            meeting.speakers[0].suggestion = Some(Suggestion {
                person_id: proposed.clone(),
                score,
            });
            tx.save_meeting(&meeting)
        })
        .unwrap();
    };
    change_suggestion(0.7);
    let displayed = f.cli_ok(&["show", id.as_str()]);
    let revision = displayed["speakers"][0]["revision"].as_str().unwrap();
    let mcp = f.mcp(vec![("get_meeting", json!({"meeting_id": id}))]);
    assert_eq!(mcp[0]["speakers"][0]["revision"], revision);
    change_suggestion(0.85);
    let (code, refused) = f.cli(&[
        "speakers",
        "name",
        id.as_str(),
        "S1",
        proposed.as_str(),
        "--expect",
        revision,
    ]);
    assert_eq!(code, 1, "{refused}");
    assert_eq!(refused["error"]["code"], "speaker_changed");
    let name = |revision: &str| json!({"meeting_id": id, "speaker_id": "S1", "person": proposed, "revision": revision});
    assert_eq!(
        f.mcp_error("name_speaker", name(revision)),
        "speaker_changed"
    );
    let current = f.cli_ok(&["show", id.as_str()]);
    assert_eq!(current["speakers"][0]["assignment"], "suggested");
    assert_eq!(
        f.mcp(vec![(
            "name_speaker",
            name(current["speakers"][0]["revision"].as_str().unwrap())
        )])[0]["person_id"],
        proposed.as_str()
    );
    let current = f.cli_ok(&["show", id.as_str()]);
    let revision = current["speakers"][0]["revision"].as_str().unwrap();
    assert_eq!(
        f.cli_ok(&[
            "speakers",
            "name",
            id.as_str(),
            "S1",
            proposed.as_str(),
            "--expect",
            revision
        ])["person_id"],
        proposed.as_str()
    );
}

#[test]
fn cli_export_refuses_to_replace_a_file_inside_the_library() {
    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let inside = f.lib().join("synthetic.md");
    std::fs::write(&inside, "keep this").unwrap();
    let (code, value) = f.cli(&["export", id, "--out", inside.to_str().unwrap()]);
    assert_eq!(code, 1, "{value}");
    assert_eq!(value["error"]["code"], "invalid_input");
    assert_eq!(std::fs::read_to_string(&inside).unwrap(), "keep this");
    let outside = f.root.join("synthetic.md");
    f.cli_ok(&["export", id, "--out", outside.to_str().unwrap()]);
    assert!(
        std::fs::read_to_string(&outside)
            .unwrap()
            .contains("pricing memo")
    );
}

#[test]
fn people_not_same_resolves_names_aliases_and_email() {
    use broscribe_core::{ops::PersonPair, schema::Person};
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let mut robin = Person::new(lib.new_person_id(), "Robin Synthetic");
    robin.aliases.push("Robin Agenda".into());
    let mut casey = Person::new(lib.new_person_id(), "Casey Synthetic");
    casey.emails.push("casey@example.invalid".into());
    lib.write(|tx| {
        tx.save_person(&robin)?;
        tx.save_person(&casey)
    })
    .unwrap();
    let pair = PersonPair::new(robin.id, casey.id);
    for reference in ["Robin Synthetic", "Robin Agenda"] {
        let result = f.cli_ok(&["people", "not-same", reference, "CASEY@example.invalid"]);
        assert_eq!(result["separate"], json!(pair));
    }
}

fn owned_recording(payload: &[u8]) -> broscribe_core::schema::Recording {
    use broscribe_core::schema::{Handling, Recording, RecordingState, sha256_hex};
    Recording {
        state: RecordingState::Available,
        handling: Handling::Copy,
        path: "audio.wav".into(),
        original_path: None,
        sha256: sha256_hex(payload),
        source_sha256: None,
        sources: Vec::new(),
        bytes: payload.len() as u64,
        retention_override: None,
        delete_after: None,
    }
}

#[test]
fn review_passages_analyzes_audio_only_on_explicit_cli_request_and_expires_on_edit() {
    let mut f = Fixture::new_small();
    f.deps.decoder = broscribe_platform::DecoderChain::new(vec![Box::new(
        broscribe_platform::symphonia_decoder::SymphoniaDecoder,
    )]);
    let lib = Library::open(f.lib()).unwrap();
    let id = &f.ids[0];
    let mut samples = vec![0.0; 16_000 * 20];
    samples[68_000..76_000].fill(0.5);
    let audio = broscribe_pipeline::worker::wav_16k_bytes(&samples).unwrap();
    let path = lib.meeting_dir(id).unwrap().join("audio.wav");
    std::fs::write(&path, &audio).unwrap();
    lib.write(|tx| {
        let mut m = tx.load_meeting(id)?;
        m.recording = Some(owned_recording(&audio));
        m.processing.status = ProcessingStatus::Done;
        m.models.vad = Some(Config::default().profile.vad);
        m.segments[0].speech_overlap = vec![[1., 2.]];
        tx.save_meeting(&m)
    })
    .unwrap();
    let before = lib.load_meeting(id).unwrap();
    let args = ["meeting", "review-passages", id.as_str()];
    let saved = f.cli_ok(&args);
    assert_eq!(saved["speech_checked"], false);
    assert_eq!(saved["unchecked_tracks"]["mixed"], "not_requested");
    assert_eq!(saved["passages"][0]["reason"], "overlap");
    assert!(!saved.to_string().contains("pricing"));
    assert!(!saved.to_string().contains("audio.wav"));
    let revision = saved["revision"].as_str().unwrap();
    let check = [
        "meeting",
        "review-passages",
        id.as_str(),
        "--check-audio",
        "--expect",
        revision,
    ];
    let checked = f.cli_ok(&check);
    assert_eq!(checked["checked_tracks"], json!(["mixed"]));
    assert_eq!(checked["passages"][1]["reason"], "possible_omission");
    assert_eq!(checked["passages"][1]["segment_ids"], json!([]));
    // The omission has no segment to edit. It can still be heard in
    // isolation, alongside the two saved lines touching its context.
    let reread = [
        "meeting",
        "reread-passage",
        id.as_str(),
        "--track",
        "mixed",
        "--start",
        "4.25",
        "--end",
        "4.75",
        "--expect",
        revision,
        "--model",
        "whisper-large-v3-turbo",
        "--lang",
        "en",
    ];
    let comparison = f.cli_ok(&reread);
    assert_eq!(comparison["revision"], revision);
    assert_eq!(comparison["model"], "whisper-large-v3-turbo");
    assert_eq!(comparison["start"], 2.25);
    assert_eq!(comparison["end"], 6.75);
    assert_eq!(comparison["text"], "hello world");
    assert_eq!(
        comparison["original"],
        format!("{}\n{}", before.segments[0].text, before.segments[1].text)
    );
    let mut timed = f.cli_ok(&[&reread[..], &["--timing"]].concat());
    let timing = timed.as_object_mut().unwrap().remove("timing").unwrap();
    assert!(
        (timing["elapsed_s"].as_f64().unwrap() / 4.5 - timing["rtf"].as_f64().unwrap()).abs()
            < 1e-10
    );
    assert_eq!(timed, comparison);
    std::fs::write(&path, b"temporary replacement").unwrap();
    assert_eq!(f.cli(&reread).1["error"]["code"], "recording_changed");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(f.cli(&reread).1["error"]["code"], "recording_changed");
    std::fs::write(&path, &audio).unwrap();
    assert_eq!(f.cli_ok(&reread), comparison);
    assert_eq!(f.cli_ok(&args), saved);
    assert_eq!(lib.load_meeting(id).unwrap(), before);
    lib.write(|tx| {
        let mut m = tx.load_meeting(id)?;
        m.segments[0].text = "Updated".into();
        tx.save_meeting(&m)
    })
    .unwrap();
    assert_eq!(f.cli(&check).1["error"]["code"], "passage_review_changed");
    assert_eq!(f.cli(&reread).1["error"]["code"], "passage_review_changed");
    std::fs::remove_file(path).unwrap();
    let missing = f.cli_ok(&check[..4]);
    assert_eq!(missing["audio_available"], false);
    assert_eq!(missing["speech_checked"], false);
    assert_eq!(missing["unchecked_tracks"]["mixed"], "audio_unavailable");
    assert_eq!(missing["passages"], saved["passages"]);
}

#[test]
fn mcp_speaker_rejection_runs_retention_after_the_decision() {
    use broscribe_core::config::Retention;
    use broscribe_core::schema::Person;
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = &f.ids[0];
    let person = lib.new_person_id();
    let dir = lib.meeting_dir(id).unwrap();
    let audio = dir.join("audio.wav");
    std::fs::write(&audio, b"synthetic").unwrap();
    lib.write(|tx| {
        tx.save_person(&Person::new(person.clone(), "Robin Synthetic"))?;
        let mut meeting = tx.load_meeting(id)?;
        meeting.recording = Some(owned_recording(b"synthetic"));
        tx.save_meeting(&meeting)
    })
    .unwrap();
    // As the import that places it lists it.
    broscribe_core::ledger::Store::library(lib.root())
        .record(
            &broscribe_core::ledger::Owner::Meeting(id.clone()),
            &audio,
            broscribe_core::ledger::Kind::Recording,
        )
        .unwrap();
    Config::update(&f.data_dir(), |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        Ok(())
    })
    .unwrap();
    let result = f.mcp(vec![(
        "reject_speaker",
        json!({"meeting_id": id, "speaker_id":"S1", "person":person}),
    )]);
    assert_eq!(
        result[0]["retention"]["deleted"][0]["meeting_id"],
        id.as_str()
    );
    assert!(!audio.exists());
}

/// A copied profile has its own cache folder. MCP must prepare, find and
/// delete playback copies there, as the CLI does, and leave the original
/// profile's copies alone.
#[test]
fn mcp_on_a_copied_profile_uses_only_that_profiles_playback_cache() {
    use broscribe_core::config::Retention;
    use broscribe_core::ledger::{Kind, Owner, Store};
    use broscribe_core::maintenance::{ModeLease, PROFILE_MARKER, profile_storage};
    use broscribe_core::schema::Person;
    let f = Fixture::new_small();
    let original = f.root.join("original");
    drop(
        ModeLease::acquire_with_claims(
            &original,
            ModeLease::DEFAULT_WAIT,
            Some(&f.deps.paths.profile_claims()),
        )
        .unwrap(),
    );
    std::fs::create_dir_all(f.data_dir()).unwrap();
    std::fs::copy(
        original.join(PROFILE_MARKER),
        f.data_dir().join(PROFILE_MARKER),
    )
    .unwrap();
    f.cli_ok(&["meetings"]);
    let shared = f.root.join("cache");
    let own = profile_storage(&f.data_dir(), &shared);
    assert_ne!(own, shared, "the copy has its own cache folder");

    let lib = Library::open(f.lib()).unwrap();
    let person = lib.new_person_id();
    let [prepared, decided] = [&f.ids[0], &f.ids[1]];
    let copy = |cache: &Path| cache.join("playback/2026-10-05-1400-aaaaaaaa.wav");
    lib.write(|tx| tx.save_person(&Person::new(person.clone(), "Robin Synthetic")))
        .unwrap();
    for id in [prepared, decided] {
        let audio = lib.meeting_dir(id).unwrap().join("audio.wav");
        std::fs::write(&audio, id.as_str()).unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(id)?;
            meeting.recording = Some(owned_recording(id.as_str().as_bytes()));
            tx.save_meeting(&meeting)
        })
        .unwrap();
        Store::library(lib.root())
            .record(&Owner::Meeting(id.clone()), &audio, Kind::Recording)
            .unwrap();
    }
    for cache in [&own, &shared] {
        let file = copy(cache);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"synthetic").unwrap();
        Store::cache(cache, lib.root())
            .record(&Owner::Meeting(decided.clone()), &file, Kind::PlaybackCache)
            .unwrap();
    }

    let mcp = f.mcp(vec![(
        "prepare_meeting_audio",
        json!({ "meeting_id": prepared }),
    )]);
    assert_eq!(
        mcp[0],
        f.cli_ok(&["meeting", "prepare-audio", prepared.as_str()]),
        "the same folder, and one job for both"
    );

    Config::update(&f.data_dir(), |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        Ok(())
    })
    .unwrap();
    let rejected = f.mcp(vec![(
        "reject_speaker",
        json!({ "meeting_id": decided, "speaker_id": "S1", "person": person }),
    )]);
    assert_eq!(
        rejected[0]["retention"]["deleted"][0]["meeting_id"],
        decided.as_str(),
        "{rejected:?}"
    );
    assert!(!copy(&own).exists(), "this profile's copy went too");
    assert!(copy(&shared).exists(), "the original profile's copy stays");
}

#[test]
fn edit_session_naming_limits_retention_to_its_meeting() {
    use broscribe_core::config::Retention;
    use broscribe_core::schema::{Handling, Person, Recording, RecordingState};
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = &f.ids[0];
    let other = &f.ids[1];
    let person = lib.new_person_id();
    let audio = |id| lib.meeting_dir(id).unwrap().join("audio.wav");
    lib.write(|tx| {
        tx.save_person(&Person::new(person.clone(), "Robin Synthetic"))?;
        for id in [id, other] {
            let mut meeting = tx.load_meeting(id)?;
            meeting.recording = Some(Recording {
                state: RecordingState::Available,
                handling: Handling::Copy,
                path: "audio.wav".into(),
                original_path: None,
                sha256: broscribe_core::schema::sha256_hex(id.as_str().as_bytes()),
                source_sha256: None,
                sources: Vec::new(),
                bytes: 9,
                retention_override: None,
                delete_after: None,
            });
            std::fs::write(audio(id), b"synthetic").unwrap();
            tx.save_meeting(&meeting)?;
        }
        Ok(())
    })
    .unwrap();
    let enrollment = lib.person_dir(&person).join("enrollment");
    std::fs::create_dir(&enrollment).unwrap();
    let reading = enrollment.join("reading.wav");
    std::fs::write(&reading, b"synthetic reading").unwrap();
    Config::update(&f.data_dir(), |config| {
        config.retention = Retention::DeleteAfterDays { days: 0 };
        Ok(())
    })
    .unwrap();
    let response = f.cli_stdin_ok(
        &["identity", "edit-session"],
        &format!(
            "{}\n",
            json!({"action":"name","meeting":id,"speaker":"S1","person":person})
        ),
    );
    assert_eq!(
        response["result"]["person_id"],
        person.as_str(),
        "{response}"
    );
    // The confirmation job still needs the edited meeting's recording.
    // The unrelated recording is equally due and has no job holding it.
    assert!(audio(id).is_file());
    assert_eq!(std::fs::read(audio(other)).unwrap(), b"synthetic");
    assert_eq!(std::fs::read(reading).unwrap(), b"synthetic reading");
}

#[test]
fn cancel_fences_reused_jobs_and_restore_consumes_just_the_previous_result() {
    use broscribe_core::queue::{ENRICH_KIND, JobState, Queue, TEMPLATE_KIND, template_job_key};
    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = &f.ids[0];
    let queue = Queue::open(lib.root()).unwrap();
    let (_, shown, template_date) = lib
        .write(|tx| {
            let mut m = tx.load_meeting(id)?;
            let base = m.enrichment.clone().unwrap();
            let mut second = base.clone();
            second.created_at += chrono::Duration::seconds(1);
            second.summary = "Second synthetic summary.".into();
            m.publish_enrichment(second.clone());
            let mut third = second.clone();
            third.created_at += chrono::Duration::seconds(1);
            third.summary = "Third synthetic summary.".into();
            m.publish_enrichment(third.clone());
            let mut result = m.template_results[0].clone();
            let previous_id = result.template_id.clone();
            result.created_at += chrono::Duration::seconds(1);
            m.publish_template_result(result.clone());
            tx.save_meeting(&m)?;
            Ok((
                base.created_at,
                third.created_at,
                (previous_id, result.created_at),
            ))
        })
        .unwrap();
    let enqueue = || {
        lib.write(|tx| {
            queue.restart_finished(tx, ENRICH_KIND, id.as_str(), json!({ "meeting_id": id }))
        })
        .unwrap()
    };
    let job = enqueue();
    let first = queue.get(&job).unwrap().generation_run.unwrap();
    assert!(f.cli_ok(&["queue", "cancel", job.as_str(), "--run", &first])["cancelled"] == true);
    assert_eq!(enqueue(), job);
    let running = queue
        .claim(&lib, &job, &FakeProcessProbe::new(1))
        .unwrap()
        .unwrap();
    let (_, wrong) = f.cli(&["queue", "cancel", job.as_str(), "--run", &first]);
    assert_eq!(wrong["error"]["code"], "generation_changed");
    let template = lib
        .write(|tx| {
            let template = &template_date.0;
            queue.enqueue(
                tx,
                TEMPLATE_KIND,
                &template_job_key(id, template),
                json!({ "meeting_id": id, "template_id": template }),
            )
        })
        .unwrap();
    let status = || {
        f.mcp(vec![("generation_status", json!({"meeting_id": id}))])
            .remove(0)
    };
    let generation = status();
    let jobs = generation["jobs"].as_array().unwrap();
    let current = jobs
        .iter()
        .find(|row| row["job_id"] == job.as_str())
        .unwrap();
    let queued = jobs
        .iter()
        .find(|row| row["job_id"] == template.as_str())
        .unwrap();
    assert_eq!(current["state"], "running");
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["template_id"], template_date.0);
    let queue_status = f.cli_ok(&["queue", "status"]);
    for row in jobs {
        let same = queue_status["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == row["job_id"])
            .unwrap();
        for key in ["state", "run", "jobs_ahead"] {
            assert_eq!(row[key], same[key]);
        }
    }
    let (_, busy) = f.cli(&[
        "enrich",
        "restore",
        id.as_str(),
        "--expect",
        &shown.to_rfc3339(),
    ]);
    assert_eq!(busy["error"]["code"], "generation_in_progress");
    assert_eq!(
        f.mcp(vec![(
            "cancel_generation",
            json!({ "job_id": current["job_id"], "run": current["run"] })
        )])[0]["cancelled"],
        true
    );
    assert!(
        status()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["job_id"] == job.as_str() && row["state"] == "failed")
    );
    let template_run = queue
        .claim(&lib, &template, &FakeProcessProbe::new(1))
        .unwrap()
        .unwrap();
    template_run
        .commit(&lib, JobState::Done, |_, _| Ok(()))
        .unwrap();
    template_run.release(&lib).unwrap();
    assert!(
        status()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["job_id"] == template.as_str() && row["state"] == "done")
    );
    assert!(
        running
            .commit::<()>(&lib, JobState::Done, |_, _| panic!(
                "revoked worker must not publish"
            ))
            .is_err()
    );
    assert_eq!(
        lib.load_meeting(id).unwrap().enrichment.unwrap().created_at,
        shown
    );

    // A published canonical result is terminal even if its queue
    // record was left running by a write failure.
    assert_eq!(enqueue(), job);
    let published = queue.get(&job).unwrap().generation_run.unwrap();
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(id)?;
        meeting
            .published_generation_runs
            .insert(job.to_string(), published.clone());
        tx.save_meeting(&meeting)
    })
    .unwrap();
    let (_, too_late) = f.cli(&["queue", "cancel", job.as_str(), "--run", &published]);
    assert_eq!(too_late["error"]["code"], "generation_finished");
    // Requeueing fences the old worker but keeps the folder reserved while
    // it can still write. The replacement can claim after the worker exits.
    assert!(
        queue
            .claim(&lib, &job, &FakeProcessProbe::new(1))
            .unwrap()
            .is_none()
    );
    drop(running);
    let lease = queue
        .claim(&lib, &job, &FakeProcessProbe::new(2))
        .unwrap()
        .unwrap();
    lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
    lease.release(&lib).unwrap();

    let template_job = lib
        .write(|tx| {
            queue.restart_finished(
                tx,
                TEMPLATE_KIND,
                &template_job_key(id, &template_date.0),
                json!({ "meeting_id": id }),
            )
        })
        .unwrap();
    assert_eq!(
        f.cli_ok(&["queue", "cancel", template_job.as_str()])["cancelled"],
        true
    );
    let previous_date = lib
        .load_meeting(id)
        .unwrap()
        .previous_enrichment
        .unwrap()
        .created_at;
    let (_, wrong) = f.cli(&[
        "enrich",
        "restore",
        id.as_str(),
        "--expect",
        &previous_date.to_rfc3339(),
    ]);
    assert_eq!(wrong["error"]["code"], "generation_changed");
    let restored = f.cli_ok(&[
        "enrich",
        "restore",
        id.as_str(),
        "--expect",
        &shown.to_rfc3339(),
    ]);
    assert_eq!(restored["created_at"], previous_date.to_rfc3339());
    let current = lib.load_meeting(id).unwrap();
    assert_eq!(
        current.enrichment.unwrap().summary,
        "Second synthetic summary."
    );
    assert!(current.previous_enrichment.is_none());
    let (_, repeat) = f.cli(&[
        "enrich",
        "restore",
        id.as_str(),
        "--expect",
        &previous_date.to_rfc3339(),
    ]);
    assert_eq!(repeat["error"]["code"], "no_previous_result");
    let restored = f.mcp(vec![(
        "restore_generation",
        json!({
            "meeting_id": id, "template_id": template_date.0, "expected": template_date.1,
        }),
    )]);
    assert_eq!(restored[0]["restored"], true);
    let current = lib.load_meeting(id).unwrap();
    assert!(
        !current
            .previous_template_results
            .contains_key(&template_date.0)
    );
}

#[test]
fn activity_json_and_mcp_list_the_same_jobs() {
    use broscribe_core::queue::{ENRICH_KIND, Queue};

    let fixture = Fixture::new_small();
    let library = Library::open_existing(fixture.lib()).unwrap();
    let meeting = library.load_meeting(&fixture.ids[0]).unwrap();
    let queue = Queue::open(library.root()).unwrap();
    let job = library
        .write(|tx| {
            queue.enqueue(
                tx,
                ENRICH_KIND,
                meeting.id.as_str(),
                json!({"meeting_id": meeting.id}),
            )
        })
        .unwrap();
    let reply = fixture.cli_ok(&["activity"]);
    let items = reply["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{reply}");
    assert_eq!(items[0]["id"], job.as_str());
    assert_eq!(items[0]["kind"], "summary");
    assert_eq!(items[0]["state"], "queued");
    assert_eq!(items[0]["meeting"]["id"], meeting.id.as_str());
    assert_eq!(items[0]["meeting"]["title"], json!(meeting.title));
    assert_eq!(items[0]["progress"]["fraction"], Value::Null);
    let run = queue.get(&job).unwrap().generation_run.unwrap();
    assert_eq!(
        items[0]["actions"][0],
        json!({"verb": "cancel", "command": ["queue", "cancel", job.as_str(), "--run", run]})
    );
    assert_eq!(fixture.mcp(vec![("list_activity", json!({}))]), [reply]);
    let text = fixture.cli_text(&["activity"]);
    assert!(
        text.lines().map(str::trim).any(|line| {
            line.starts_with("broscribe --library ")
                && line.ends_with(&format!(" queue cancel {job} --run {run}"))
        }),
        "{text}"
    );
}

#[test]
fn queue_dismiss_and_mcp_dismiss_failed_job_durably_hide_activity_failures() {
    use broscribe_core::queue::{Queue, RECORD_PROVISIONAL_KIND};
    use broscribe_platform::fakes::FakeProcessProbe;

    let fixture = Fixture::new_small();
    let library = Library::open_existing(fixture.lib()).unwrap();
    let queue = Queue::open(library.root()).unwrap();
    let probe = FakeProcessProbe::new(1);
    let session_cli = "s-20260103-091500-aaaa";
    let session_mcp = "s-20260103-101500-bbbb";
    let (job_cli, job_mcp) = library
        .write(|tx| {
            Ok((
                queue.enqueue(
                    tx,
                    RECORD_PROVISIONAL_KIND,
                    &format!("{session_cli}@mic10.system10"),
                    json!({
                        "session_id": session_cli,
                        "journal_dir": fixture.data_dir().join("journal").join(session_cli),
                    }),
                )?,
                queue.enqueue(
                    tx,
                    RECORD_PROVISIONAL_KIND,
                    &format!("{session_mcp}@mic10.system10"),
                    json!({
                        "session_id": session_mcp,
                        "journal_dir": fixture.data_dir().join("journal").join(session_mcp),
                    }),
                )?,
            ))
        })
        .unwrap();
    for job in [&job_cli, &job_mcp] {
        let lease = queue.claim(&library, job, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&library, "worker exited without completing the job")
            .unwrap();
        lease.release(&library).unwrap();
    }

    let before = fixture.cli_ok(&["activity"]);
    assert_eq!(
        fixture.mcp(vec![("list_activity", json!({}))]),
        std::slice::from_ref(&before)
    );
    let items = before["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{before}");
    let row_cli = items
        .iter()
        .find(|item| item["id"] == job_cli.as_str())
        .unwrap();
    assert_eq!(row_cli["label"], "Draft transcript failed");
    assert_eq!(row_cli["target"], "Recording from Jan 3, 2026 at 09:15");
    assert_eq!(
        row_cli["progress"]["words"],
        "The background worker stopped unexpectedly."
    );
    let details_cli = before["details"][job_cli.as_str()].as_str().unwrap();
    assert!(details_cli.contains(job_cli.as_str()));
    assert!(details_cli.contains("Cause: The background worker stopped unexpectedly."));
    let attempt_cli = queue.get(&job_cli).unwrap().failure_attempt().unwrap();
    assert_eq!(
        row_cli["actions"][0],
        json!({
            "verb": "dismiss",
            "command": ["queue", "dismiss", job_cli.as_str(), "--attempt", attempt_cli]
        })
    );

    // Dismiss one via CLI with exact attempt, and verify idempotency and queue status.
    let cli_out = fixture.cli_ok(&[
        "queue",
        "dismiss",
        job_cli.as_str(),
        "--attempt",
        &attempt_cli,
    ]);
    assert_eq!(cli_out["dismissed"], true);
    assert_eq!(cli_out["changed"], true);
    let cli_again = fixture.cli_ok(&[
        "queue",
        "dismiss",
        job_cli.as_str(),
        "--attempt",
        &attempt_cli,
    ]);
    assert_eq!(cli_again["dismissed"], true);
    assert_eq!(cli_again["changed"], false);

    let status = fixture.cli_ok(&["queue", "status"]);
    let status_cli = status["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == job_cli.as_str())
        .unwrap();
    assert_eq!(status_cli["dismissed"], true);

    // Dismiss the second via MCP `dismiss_failed_job`.
    let attempt_mcp = queue.get(&job_mcp).unwrap().failure_attempt().unwrap();
    let mcp_out = fixture.mcp(vec![(
        "dismiss_failed_job",
        json!({"job_id": job_mcp.as_str(), "attempt": attempt_mcp}),
    )]);
    assert_eq!(mcp_out[0]["dismissed"], true);
    assert_eq!(mcp_out[0]["changed"], true);

    // Both CLI and MCP Activity are now durably empty.
    let after = fixture.cli_ok(&["activity"]);
    assert_eq!(after["items"], json!([]));
    assert_eq!(fixture.mcp(vec![("list_activity", json!({}))]), [after]);
}

fn segment_fingerprint_of(transcript: &Value, at: usize) -> Value {
    let seg = &transcript["segments"][at];
    json!({
        "track": seg["track"],
        "start": seg["start"],
        "end": seg["end"],
        "text_sha256": seg["text_sha256"],
    })
}

#[test]
fn transcript_merge_cli_mcp_and_session_parity() {
    let fixture = Fixture::with_meetings(4);
    let (id0, id1, id2, id3) = (
        fixture.ids[0].as_str(),
        fixture.ids[1].as_str(),
        fixture.ids[2].as_str(),
        fixture.ids[3].as_str(),
    );

    // CLI: the line holding segment 0 absorbs the next line's speaker. S2 stays: an
    // enrichment decision still names it.
    let merged = fixture.cli_ok(&["transcript", "merge", id0, "--segment", "0"]);
    assert_eq!(merged["speaker"], "S1");
    assert_eq!(merged["previous_speaker"], "S2");
    assert_eq!(merged["moved_segment_ids"], json!([1]));
    assert_eq!(merged["speaker_removed"], false);
    assert_eq!(merged["agent_notified"], false);
    let after = fixture.cli_ok(&["transcript", id0, "--words"]);
    assert_eq!(after["segments"].as_array().unwrap().len(), 2);
    assert_eq!(after["segments"][0]["speaker"], "S1");
    assert_eq!(after["segments"][1]["speaker"], "S1");
    // Nothing is left to merge with, and the refusal changes nothing.
    assert_eq!(
        fixture.cli_error(&["transcript", "merge", id0, "--segment", "1"]),
        "invalid_input"
    );

    // CLI --spec-stdin: fingerprints travel on stdin, `keep` chooses the later speaker.
    let t1 = fixture.cli_ok(&["transcript", id1, "--words"]);
    let t2 = fixture.cli_ok(&["transcript", id2, "--words"]);
    let spec = json!({
        "first": [segment_fingerprint_of(&t2, 0)],
        "second": [segment_fingerprint_of(&t2, 1)],
        "keep": "second",
    });
    let by_spec = fixture.cli_stdin_ok(
        &["transcript", "merge", id2, "--spec-stdin"],
        &spec.to_string(),
    );
    assert_eq!(by_spec["speaker"], "S2");
    assert_eq!(by_spec["moved_segment_ids"], json!([0]));
    // A stale hash on id1's own fingerprint is refused without changing id1.
    let mut stale = json!({
        "first": [segment_fingerprint_of(&t1, 0)],
        "second": [segment_fingerprint_of(&t1, 1)],
        "keep": "second",
    });
    stale["first"][0]["text_sha256"] = json!("00".repeat(32));
    assert_eq!(
        fixture.cli_stdin_error(
            &["transcript", "merge", id1, "--spec-stdin"],
            &stale.to_string()
        ),
        "invalid_input"
    );
    assert_eq!(fixture.cli_ok(&["transcript", id1, "--words"]), t1);

    // MCP session: merge, undo, redo; the reverse direction keeps the later speaker.
    let (fp0, fp1) = (
        segment_fingerprint_of(&t1, 0),
        segment_fingerprint_of(&t1, 1),
    );
    let replies = fixture.mcp(vec![
        (
            "edit_meeting_session",
            json!({ "edit": {
                "action": "merge_transcript_lines",
                "meeting": id1,
                "into": [fp0],
                "from": [fp1],
            } }),
        ),
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "undo" } }),
        ),
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "redo" } }),
        ),
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "undo" } }),
        ),
        (
            "edit_meeting_session",
            json!({ "edit": {
                "action": "merge_transcript_lines",
                "meeting": id1,
                "into": [fp1],
                "from": [fp0],
            } }),
        ),
    ]);
    assert_eq!(replies[0]["result"]["speaker"], "S1");
    assert_eq!(replies[0]["can_undo"], true);
    assert_eq!(replies[1]["result"], "undone");
    assert_eq!(replies[2]["result"], "redone");
    assert_eq!(replies[3]["result"], "undone");
    assert_eq!(replies[4]["result"]["speaker"], "S2");
    assert_eq!(replies[4]["result"]["moved_segment_ids"], json!([0]));
    let reversed = fixture.cli_ok(&["transcript", id1, "--words"]);
    assert_eq!(reversed["segments"][0]["speaker"], "S2");
    assert_eq!(reversed["segments"][1]["speaker"], "S2");

    // The narrow MCP tool matches the CLI, and refuses a stale line without writing.
    let t3 = fixture.cli_ok(&["transcript", id3, "--words"]);
    let (fp0, fp1) = (
        segment_fingerprint_of(&t3, 0),
        segment_fingerprint_of(&t3, 1),
    );
    let mut stale_fp = fp1.clone();
    stale_fp["text_sha256"] = json!("00".repeat(32));
    assert_eq!(
        fixture.mcp_error(
            "merge_transcript_lines",
            json!({ "meeting_id": id3, "into": [fp0], "from": [stale_fp] })
        ),
        "invalid_input"
    );
    let unchanged = fixture.cli_ok(&["transcript", id3, "--words"]);
    assert_eq!(unchanged["segments"][1]["speaker"], "S2");
    // Stale `speaker_revisions` after naming a speaker is refused in both MCP paths.
    let read_revisions = || {
        let meeting = fixture.cli_ok(&["show", id3]);
        let mut revisions = serde_json::Map::new();
        for sp in meeting["speakers"].as_array().unwrap() {
            revisions.insert(
                sp["id"].as_str().unwrap().to_owned(),
                sp["revision"].as_str().unwrap().into(),
            );
        }
        revisions
    };
    let speaker_revisions = read_revisions();
    let rename = fixture.cli_ok(&["speakers", "name", id3, "S1", "Taylor Parity"]);
    assert_eq!(rename["person_name"], "Taylor Parity");
    assert_eq!(
        fixture.mcp_error(
            "merge_transcript_lines",
            json!({
                "meeting_id": id3,
                "into": [fp0],
                "from": [fp1],
                "speaker_revisions": speaker_revisions,
            })
        ),
        "speaker_changed"
    );
    assert_eq!(
        fixture.mcp_error(
            "edit_meeting_session",
            json!({ "edit": {
                "action": "merge_transcript_lines",
                "meeting": id3,
                "into": [fp0],
                "from": [fp1],
                "speaker_revisions": speaker_revisions,
            } })
        ),
        "speaker_changed"
    );
    let current_revisions = read_revisions();
    let mcp_merge = fixture.mcp(vec![(
        "merge_transcript_lines",
        json!({
            "meeting_id": id3,
            "into": [fp0],
            "from": [fp1],
            "speaker_revisions": current_revisions,
        }),
    )]);
    assert_eq!(mcp_merge[0]["speaker"], "S1");
    assert_eq!(
        fixture.cli_ok(&["transcript", id3, "--words"])["segments"][1]["speaker"],
        "S1"
    );
}

fn meeting_with_busy_search(
    fixture: &Fixture,
) -> (Library, broscribe_core::maintenance::ModeLease) {
    use broscribe_core::ledger::{Kind, Owner, Store};
    use broscribe_core::maintenance::ModeLease;
    use broscribe_core::queue;
    use broscribe_core::schema::{Assignment, Person};

    let foreign_data = fixture.root.join("foreign-data");
    let admission = ModeLease::acquire(&foreign_data, ModeLease::DEFAULT_WAIT).unwrap();
    let lib = Library::open(fixture.lib())
        .unwrap()
        .with_cleanup_profile(&foreign_data);
    let id = &fixture.ids[0];
    let audio = lib.meeting_dir(id).unwrap().join("audio.wav");
    let person = Person::new(lib.new_person_id(), "Robin Synthetic");
    lib.write(|tx| {
        tx.save_person(&person)?;
        let mut meeting = tx.load_meeting(id)?;
        meeting.enrichment = None;
        meeting.template_results.clear();
        meeting.speakers[0].assignment = Assignment::Auto;
        meeting.speakers[0].person_id = Some(person.id.clone());
        meeting.recording = Some(owned_recording(b"synthetic"));
        std::fs::write(&audio, b"synthetic").unwrap();
        Store::library(tx.root()).record(&Owner::Meeting(id.clone()), &audio, Kind::Recording)?;
        tx.save_meeting(&meeting)?;
        queue::request_vectors(tx, id, None)?;
        Ok(())
    })
    .unwrap();
    (lib, admission)
}

#[test]
fn session_line_renewal_keeps_undo_when_search_is_busy() {
    let fixture = Fixture::new_small();
    let (lib, _admission) = meeting_with_busy_search(&fixture);
    let id = &fixture.ids[0];
    let mut before = lib.load_meeting(id).unwrap();
    let person = before.speakers[0].person_id.clone().unwrap();
    let fp = broscribe_core::ops::segment_fingerprint(&before.segments[0]);
    before.speakers[0].clean_speech = vec![[fp.start, fp.end]];
    before
        .utterance_people
        .push(broscribe_core::schema::UtterancePerson {
            track: fp.track.clone(),
            start: fp.start,
            end: fp.end,
            text_sha256: fp.text_sha256.clone(),
            person_id: person.clone(),
            at: before.started_at,
            live_decision: None,
        });
    lib.write(|tx| tx.save_meeting(&before)).unwrap();
    let replies = fixture.mcp(vec![
        (
            "edit_meeting_session",
            json!({"edit": {
                "action": "attribute_lines", "meeting": id, "fingerprints": [fp], "person": person
            }}),
        ),
        ("edit_meeting_session", json!({"edit": {"action": "undo"}})),
    ]);
    assert_eq!(
        replies[0]["result"]["followup_warnings"],
        json!(["search_refresh_failed"])
    );
    assert_eq!(replies[0]["can_undo"], true);
    assert_eq!(replies[1]["result"], "undone");
    assert_eq!(
        lib.load_meeting(id).unwrap().utterance_people,
        before.utterance_people
    );
}

#[test]
fn session_merge_keeps_undo_when_search_is_busy_and_applies_retention() {
    use broscribe_core::config::Retention;
    let fixture = Fixture::new_small();
    let (lib, _admission) = meeting_with_busy_search(&fixture);
    let id = &fixture.ids[0];
    let audio = lib.meeting_dir(id).unwrap().join("audio.wav");
    Config::update(&fixture.data_dir(), |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        Ok(())
    })
    .unwrap();

    let transcript = fixture.cli_ok(&["transcript", id.as_str(), "--words"]);
    let fp0 = segment_fingerprint_of(&transcript, 0);
    let fp1 = segment_fingerprint_of(&transcript, 1);
    assert_eq!(fixture.mcp_error("edit_meeting_session", json!({ "edit": {
        "action": "merge_transcript_lines", "meeting": id, "into": [fp0, fp0], "from": [fp1],
    }})), "invalid_input");
    let replies = fixture.mcp(vec![
        (
            "edit_meeting_session",
            json!({"edit": {
                "action": "merge_transcript_lines", "meeting": id, "into": [fp0], "from": [fp1],
            }}),
        ),
        ("edit_meeting_session", json!({"edit": {"action": "undo"}})),
    ]);
    assert_eq!(
        replies[0]["result"]["followup_warnings"],
        json!(["search_refresh_failed"])
    );
    assert_eq!(replies[0]["can_undo"], true);
    assert_eq!(replies[1]["result"], "undone");
    assert_eq!(
        replies[1]["followup_warnings"],
        json!(["search_refresh_failed"])
    );
    assert_eq!(replies[1]["can_redo"], true);
    assert_eq!(
        lib.load_meeting(id).unwrap().segments[1].speaker,
        SpeakerId::new(2).ok()
    );
    assert!(!audio.exists());
}

#[test]
fn transcript_replace_previews_checks_the_revision_and_undoes_in_the_session() {
    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let first = || f.cli_ok(&["transcript", id])["segments"][0]["text"].clone();
    let replace = ["transcript", "replace", id, "--spec-stdin"];
    let with = |flags: &[&'static str], revision: Option<&str>, find: &str, to: &str| {
        let mut args = replace.to_vec();
        args.extend(flags);
        args.extend(revision);
        f.cli_stdin(&args, &json!({ "find": find, "replace": to }).to_string())
    };

    let (code, seen) = with(&["--dry-run"], None, "PRÍCING", "planning");
    assert_eq!((code, &seen["preview"]), (0, &json!(true)));
    assert_eq!(first(), "We should ship the pricing memo number 0");
    let revision = seen["revision"].as_str().unwrap();
    let (code, saved) = with(&["--expect"], Some(revision), "pricing", "planning");
    assert_eq!((code, &saved["matches"]), (0, &seen["matches"]));
    assert_eq!(first(), "We should ship the planning memo number 0");
    // The transcript is no longer the one that was previewed.
    let (code, stale) = with(&["--expect"], Some(revision), "memo", "note");
    assert_eq!(
        (code, &stale["error"]["code"]),
        (1, &json!("preview_changed"))
    );

    let edit = |find: &str, to: &str, whole_words: bool, revision: Option<&Value>| {
        let edit = json!({
            "action": "replace_text", "meeting": id, "find": find, "replace": to,
            "whole_words": whole_words, "revision": revision, "confirm": revision.is_some(),
        });
        ("edit_meeting_session", json!({ "edit": edit }))
    };
    let call = |revision: Option<&Value>| edit("planning", "Acorn", true, revision);
    // A preview confirms the edits it counted, not other words.
    let [none, inside] = [("plann", true), ("plan", false)]
        .map(|(find, whole)| f.mcp(vec![edit(find, "Acorn", whole, None)]).remove(0));
    assert_eq!(none["result"]["matches"], 0);
    let (none, inside) = (&none["result"]["revision"], &inside["result"]["revision"]);
    for (find, to, whole_words, seen) in [
        ("ship", "Acorn", true, none),
        ("plan", "Acorn", true, inside),
        ("plan", "Maple", false, inside),
        ("memo", "Acorn", false, inside),
    ] {
        let (tool, other) = edit(find, to, whole_words, Some(seen));
        assert_eq!(f.mcp_error(tool, other), "preview_changed", "{find}");
    }
    let preview = f.mcp(vec![call(None)]).remove(0);
    assert_eq!(preview["result"]["preview"], true);
    assert_eq!(preview["can_undo"], false);
    assert_eq!(first(), "We should ship the planning memo number 0");
    let (tool, mut unseen) = call(None);
    unseen["edit"]["confirm"] = true.into();
    assert_eq!(f.mcp_error(tool, unseen), "invalid_input");
    let session = f.mcp(vec![
        call(Some(&preview["result"]["revision"])),
        ("get_transcript", json!({ "meeting_id": id })),
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "undo" } }),
        ),
    ]);
    assert_eq!(
        session[0]["result"]["matches"],
        preview["result"]["matches"]
    );
    assert_eq!(
        session[1]["utterances"][0]["text"],
        "We should ship the Acorn memo number 0"
    );
    assert_eq!(session[2]["result"], "undone");
    assert_eq!(first(), "We should ship the planning memo number 0");
}

#[test]
fn transcript_edit_restore_split_and_session_undo_parity() {
    let fixture = Fixture::new_small();
    let id = fixture.ids[0].as_str();

    // Default transcript omits words/track/text_sha256; --words / include_words includes them.
    let default_cli = fixture.cli_ok(&["transcript", id]);
    assert!(default_cli["segments"][0].get("words").is_none());
    let words_cli = fixture.cli_ok(&["transcript", id, "--words"]);
    assert!(words_cli["segments"][0].get("track").is_some());
    assert!(words_cli["segments"][0].get("text_sha256").is_some());
    assert!(words_cli["segments"][0].get("words").is_some());

    let mcp_reads = fixture.mcp(vec![
        ("get_transcript", json!({ "meeting_id": id })),
        (
            "get_transcript",
            json!({ "meeting_id": id, "include_words": true }),
        ),
    ]);
    assert!(mcp_reads[0]["utterances"][0].get("words").is_none());
    assert_eq!(
        mcp_reads[1]["utterances"][0]["track"],
        words_cli["segments"][0]["track"]
    );
    assert_eq!(
        mcp_reads[1]["utterances"][0]["text_sha256"],
        words_cli["segments"][0]["text_sha256"]
    );

    // CLI edit via --text-stdin accepts transcripts longer than the 4,000-byte instruction cap.
    let long_text = format!("{} end", "word ".repeat(900));
    assert!(long_text.len() > 4_000);
    let long_edited = fixture.cli_stdin_ok(
        &["transcript", "edit", id, "--segment", "0", "--text-stdin"],
        &long_text,
    );
    assert_eq!(long_edited["changed"], true);
    let restored_long = fixture.cli_ok(&["transcript", "edit", id, "--segment", "0", "--restore"]);
    assert_eq!(restored_long["changed"], true);

    // CLI edit via --text-stdin and restore via --restore.
    let orig_text = words_cli["segments"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let edited = fixture.cli_stdin_ok(
        &["transcript", "edit", id, "--segment", "0", "--text-stdin"],
        "We should ship the updated memo number 0",
    );
    assert_eq!(edited["changed"], true);
    assert_eq!(edited["restored"], false);
    let after_edit = fixture.cli_ok(&["transcript", id, "--words"]);
    assert_eq!(
        after_edit["segments"][0]["text"],
        "We should ship the updated memo number 0"
    );
    assert_eq!(after_edit["segments"][0]["edited"], true);
    assert_eq!(after_edit["segments"][0]["original_text"], orig_text);

    // Mixed edit + restore in a single MCP `edit_transcript_text` call succeeds atomically.
    let fp0_after = segment_fingerprint_of(&after_edit, 0);
    let fp1_orig = segment_fingerprint_of(&after_edit, 1);
    let mcp_mixed = fixture.mcp(vec![(
        "edit_transcript_text",
        json!({
            "meeting_id": id,
            "edits": [
                { "fingerprint": fp0_after },
                { "fingerprint": fp1_orig, "text": "Second line corrected together" }
            ]
        }),
    )]);
    assert_eq!(mcp_mixed[0]["changed"], true);
    assert_eq!(mcp_mixed[0]["restored"], false);
    // Restore segment 1 back so subsequent checks match original state.
    let restored = fixture.cli_ok(&["transcript", "edit", id, "--segment", "1", "--restore"]);
    assert_eq!(restored["changed"], true);
    assert_eq!(restored["restored"], true);
    let after_restore = fixture.cli_ok(&["transcript", id, "--words"]);
    assert_eq!(after_restore["segments"][0]["text"], orig_text);
    assert!(after_restore["segments"][0].get("edited").is_none());
    assert!(after_restore["segments"][0].get("original_text").is_none());

    // MCP edit_transcript_text (edit then omit text to restore).
    let fp0 = segment_fingerprint_of(&after_restore, 0);
    let mcp_edit = fixture.mcp(vec![(
        "edit_transcript_text",
        json!({
            "meeting_id": id,
            "edits": [{ "fingerprint": fp0, "text": "Corrected via MCP number 0" }]
        }),
    )]);
    assert_eq!(mcp_edit[0]["changed"], true);
    let after_mcp_edit = fixture.mcp(vec![(
        "get_transcript",
        json!({ "meeting_id": id, "include_words": true }),
    )]);
    assert_eq!(
        after_mcp_edit[0]["utterances"][0]["text"],
        "Corrected via MCP number 0"
    );
    assert_eq!(after_mcp_edit[0]["utterances"][0]["edited"], true);
    assert_eq!(
        after_mcp_edit[0]["utterances"][0]["original_text"],
        orig_text
    );

    let fp0_edited = json!({
        "track": after_mcp_edit[0]["utterances"][0]["track"],
        "start": after_mcp_edit[0]["utterances"][0]["start"],
        "end": after_mcp_edit[0]["utterances"][0]["end"],
        "text_sha256": after_mcp_edit[0]["utterances"][0]["text_sha256"],
    });
    let mcp_restore = fixture.mcp(vec![(
        "edit_transcript_text",
        json!({
            "meeting_id": id,
            "edits": [{ "fingerprint": fp0_edited }]
        }),
    )]);
    assert_eq!(mcp_restore[0]["restored"], true);

    // CLI split creates a new speaker S3 (agent_notified stays false with no running agent).
    let split = fixture.cli_ok(&[
        "transcript",
        "split",
        id,
        "--segment",
        "0",
        "--at-word",
        "3",
    ]);
    assert_eq!(split["speaker_created"], true);
    assert_eq!(split["new_speaker"], "S3");
    assert_eq!(split["agent_notified"], false);
    let after_split = fixture.cli_ok(&["transcript", id, "--words"]);
    assert_eq!(after_split["segments"].as_array().unwrap().len(), 3);
    assert_eq!(after_split["segments"][0]["text"], "We should ship");
    assert_eq!(
        after_split["segments"][1]["text"],
        "the pricing memo number 0"
    );
    assert_eq!(after_split["segments"][1]["speaker"], "S3");

    // MCP edit_meeting_session supports reversible edit_transcript_text + split_transcript_line + undo/redo,
    // and CLI `identity edit-session` accepts the documented flat top-level `split_transcript_line` shape.
    let id2 = fixture.ids[1].as_str();
    let t2 = fixture.cli_ok(&["transcript", id2, "--words"]);
    let fp2 = segment_fingerprint_of(&t2, 0);
    let session_replies = fixture.mcp(vec![
        (
            "edit_meeting_session",
            json!({
                "edit": {
                    "action": "edit_transcript_text",
                    "meeting": id2,
                    "edits": [{ "fingerprint": fp2, "text": "Session edited text number 1" }]
                }
            }),
        ),
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "undo" } }),
        ),
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "redo" } }),
        ),
    ]);
    assert_eq!(session_replies[0]["can_undo"], true);
    assert_eq!(session_replies[1]["result"], "undone");
    assert_eq!(session_replies[2]["result"], "redone");

    let t2_after = fixture.cli_ok(&["transcript", id2, "--words"]);
    let fp2_after = segment_fingerprint_of(&t2_after, 0);
    // Documented flat CLI `identity edit-session` split + undo round-trip.
    let cli_session_in = format!(
        "{}\n{}\n",
        json!({
            "action": "split_transcript_line",
            "meeting": id2,
            "fingerprints": [fp2_after],
            "word_index": 2
        }),
        json!({ "action": "undo" })
    );
    let cli_session_out = fixture.cli_stdin_lines(&["identity", "edit-session"], &cli_session_in);
    assert_eq!(cli_session_out[0]["can_undo"], true);
    assert_eq!(cli_session_out[1]["result"], "undone");

    // MCP split_transcript_line into existing speaker S2.
    let mcp_split = fixture.mcp(vec![(
        "split_transcript_line",
        json!({
            "meeting_id": id2,
            "fingerprints": [fp2_after],
            "word_index": 2,
            "speaker_id": "S2"
        }),
    )]);
    assert_eq!(mcp_split[0]["speaker_created"], false);
    assert_eq!(mcp_split[0]["new_speaker"], "S2");
}

#[test]
fn srt_export_reads_the_same_on_cli_and_mcp_and_in_files() {
    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let mcp = f.mcp(vec![
        ("export_meeting", json!({ "meeting_id": id, "format": "srt" })),
        (
            "export_meeting",
            json!({ "meeting_id": id, "format": "srt", "include": ["transcript"], "timestamps": false }),
        ),
    ]);
    assert_eq!(mcp[0]["format"], "srt");
    assert_eq!(mcp[0]["sections"], json!(["transcript"]));
    let cli = f.cli_ok(&["export", id, "--format", "srt"]);
    assert_eq!(cli["content"], mcp[0]["content"]);
    assert_eq!(cli["sections"], json!(["transcript"]));
    assert_eq!(cli["omitted"], json!([]));
    // Subtitles are always timed: `--no-timestamps` changes nothing.
    assert_eq!(
        f.cli_ok(&["export", id, "--format", "srt", "--no-timestamps"])["content"],
        cli["content"]
    );
    assert_eq!(mcp[1]["content"], cli["content"]);
    let srt = cli["content"].as_str().unwrap();
    assert!(srt.starts_with("1\n00:00:00,000 --> "), "{srt}");
    assert!(
        srt.replace('\n', " ")
            .contains("We should ship the pricing memo number 0"),
        "{srt}"
    );
    assert!(!srt.starts_with('\u{feff}') && srt.ends_with("\n\n"));
    let human = f.cli_text(&["export", id, "--format", "srt"]);
    assert_eq!(human.trim_end(), srt.trim_end());

    // Only the transcript can be subtitled.
    for include in [&["summary"][..], &["transcript", "notes"][..]] {
        let args = [
            "export",
            id,
            "--format",
            "srt",
            "--include",
            &include.join(","),
        ];
        assert_eq!(f.cli_error(&args), "invalid_input");
        assert_eq!(
            f.mcp_error(
                "export_meeting",
                json!({ "meeting_id": id, "format": "srt", "include": include })
            ),
            "invalid_input"
        );
    }

    // Files: `.srt` only for srt, byte for byte what the CLI writes.
    let dir = f.root.join("exports");
    std::fs::create_dir_all(&dir).unwrap();
    let (cli_file, mcp_file, wrong) = (
        dir.join("cli.srt"),
        dir.join("mcp.srt"),
        dir.join("mcp.txt"),
    );
    f.cli_ok(&[
        "export",
        id,
        "--format",
        "srt",
        "--out",
        cli_file.to_str().unwrap(),
    ]);
    let written = f.mcp(vec![(
        "export_meeting_file",
        json!({ "meeting_id": id, "format": "srt", "out": mcp_file }),
    )]);
    assert_eq!(written[0]["path"], mcp_file.to_str().unwrap());
    assert_eq!(
        std::fs::read(&cli_file).unwrap(),
        std::fs::read(&mcp_file).unwrap()
    );
    assert_eq!(std::fs::read_to_string(&cli_file).unwrap(), srt);
    assert_eq!(
        f.mcp_error(
            "export_meeting_file",
            json!({ "meeting_id": id, "format": "srt", "out": wrong })
        ),
        "invalid_input"
    );
    assert!(!wrong.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&mcp_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn a_saved_translation_exports_the_same_on_cli_and_mcp_or_says_what_changed() {
    use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, now, sha256_hex};

    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let save = |edit: &dyn Fn(&mut Meeting)| {
        Library::open(f.lib())
            .unwrap()
            .write(|tx| {
                let mut m = tx.load_meeting(&f.ids[0])?;
                edit(&mut m);
                tx.save_meeting(&m)?;
                Index::open(tx.root())?.upsert_meeting(tx, &m)
            })
            .unwrap();
    };
    save(&|m| {
        let segments = m.segments.iter().map(|s| TranslatedSegment {
            segment_id: s.id,
            track: s.track.clone(),
            start: s.start,
            end: s.end,
            source_text_sha256: sha256_hex(s.text.as_bytes()),
            text: format!("Linha {}", s.id),
        });
        let translation = TranscriptTranslation {
            target_lang: "pt-BR".into(),
            provider: "synthetic".into(),
            destination: None,
            model: None,
            translated_at: now(),
            source_fingerprint: broscribe_core::translation::source_fingerprint(m),
            segments: segments.collect(),
        };
        m.translations.insert("pt-BR".into(), translation);
    });
    let dir = f.root.join("exports");
    std::fs::create_dir_all(&dir).unwrap();
    let args = |format: &str| json!({ "meeting_id": id, "format": format, "include": ["transcript"], "translation": "pt-BR" });
    let cli = |format| {
        let include = ["--include", "transcript", "--translation", "pt-BR"];
        f.cli(&[&["export", id, "--format", format][..], &include].concat())
    };
    for format in ["md", "srt"] {
        let (code, v) = cli(format);
        assert_eq!(code, 0, "{v}");
        let text = v["content"].as_str().unwrap();
        assert!(
            text.contains("Linha 0") && !text.contains("pricing memo"),
            "{text}"
        );
        let file = dir.join(format!("translated.{format}"));
        let mut to_file = args(format);
        to_file["out"] = json!(file);
        let mcp = f.mcp(vec![
            ("export_meeting", args(format)),
            ("export_meeting_file", to_file),
        ]);
        assert_eq!(mcp[0]["content"], text);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }
    save(&|m| m.segments[0].text = "An edited synthetic line".into());
    let (_, v) = cli("srt");
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("1 transcript line"), "{message}");
    assert_eq!(f.mcp_error("export_meeting", args("md")), "invalid_input");
}

#[test]
fn saved_notes_are_local_parity_across_cli_and_mcp() {
    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let other = f.ids[1].as_str();

    // Absent notes leave the records exactly as before.
    let shown = f.cli_ok(&["show", id]);
    assert!(shown.get("notes_body").is_none() && shown.get("notes_revision").is_none());
    assert!(
        !f.cli_ok(&["export", id, "--format", "json"])["content"]
            .as_str()
            .unwrap()
            .contains("notes_body")
    );

    // Stdin only: the text never appears in argv; the answer never echoes it.
    let saved = f.cli_stdin_ok(
        &["meeting", "notes", id, "--stdin"],
        "Invented agenda\r\n- first point\n",
    );
    assert_eq!(saved["notes_set"], true);
    assert!(!saved.to_string().contains("agenda"));
    let shown = f.cli_ok(&["show", id]);
    assert_eq!(shown["notes_body"], "Invented agenda\n- first point");
    assert_eq!(shown["notes_revision"], saved["notes_revision"]);
    assert!(
        f.cli_text(&["show", id])
            .contains("notes:\n  Invented agenda\n  - first point\n")
    );
    let record = f.mcp(vec![("show_meeting_record", json!({ "meeting_id": id }))]);
    assert_eq!(record[0]["notes_body"], shown["notes_body"]);
    assert_eq!(record[0]["notes_revision"], shown["notes_revision"]);

    // Opted-in exports carry them in every format; the other meeting has none.
    let mcp = f.mcp(vec![
        (
            "export_meeting",
            json!({ "meeting_id": id, "include": ["notes"], "include_saved_notes": true }),
        ),
        (
            "export_meeting",
            json!({ "meeting_id": id, "include": ["notes"], "include_saved_notes": true, "format": "json" }),
        ),
        (
            "export_meeting",
            json!({ "meeting_id": other, "include": ["notes"], "include_saved_notes": true }),
        ),
    ]);
    let cli = f.cli_ok(&["export", id, "--include", "notes", "--include-saved-notes"]);
    assert_eq!(cli["content"], mcp[0]["content"]);
    assert!(
        cli["content"]
            .as_str()
            .unwrap()
            .contains("## Saved notes\n\nInvented agenda\n- first point\n")
    );
    let json: Value = serde_json::from_str(mcp[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(json["notes_body"], "Invented agenda\n- first point");
    assert_eq!(mcp[2]["omitted"], json!(["notes"]));

    // Fences, limits and refusals.
    let (code, v) = f.cli_stdin(
        &[
            "meeting",
            "notes",
            id,
            "--stdin",
            "--expect",
            &"0".repeat(64),
        ],
        "Stale revision body",
    );
    assert_eq!((code, &v["error"]["code"]), (1, &json!("notes_changed")));
    let (code, v) = f.cli_stdin(&["meeting", "notes", id, "--stdin"], "bell\u{7}");
    assert_eq!((code, &v["error"]["code"]), (1, &json!("invalid_input")));
    assert_eq!(
        f.cli_ok(&["show", id])["notes_body"],
        "Invented agenda\n- first point"
    );
    f.cli_stdin_ok(
        &[
            "meeting",
            "notes",
            id,
            "--stdin",
            "--expect",
            saved["notes_revision"].as_str().unwrap(),
        ],
        "Revised",
    );

    // MCP: set, undo, redo and clear through the one session tool.
    let revision = f.cli_ok(&["show", id])["notes_revision"].clone();
    let session = f.mcp(vec![
        (
            "edit_meeting_session",
            json!({ "edit": { "action": "set_notes", "meeting": id, "body": "Session notes", "revision": revision } }),
        ),
        ("edit_meeting_session", json!({ "edit": { "action": "undo" } })),
        ("edit_meeting_session", json!({ "edit": { "action": "redo" } })),
        ("edit_meeting_session", json!({ "edit": { "action": "set_notes", "meeting": id } })),
        ("edit_meeting_session", json!({ "edit": { "action": "undo" } })),
    ]);
    assert_eq!(session[0]["result"]["notes_set"], true);
    assert_eq!(session[0]["can_undo"], true);
    assert_eq!(session[1]["result"], "undone");
    assert_eq!(session[2]["result"], "redone");
    assert_eq!(session[3]["result"]["notes_set"], false);
    assert_eq!(session[4]["result"], "undone");
    // The session ended on the undone clear: the notes are back.
    assert_eq!(f.cli_ok(&["show", id])["notes_body"], "Session notes");
    let stale = f.mcp_results(vec![(
        "edit_meeting_session",
        json!({ "edit": { "action": "set_notes", "meeting": id, "body": "x", "revision": "0".repeat(64) } }),
    )]);
    assert!(stale[0].0);
    assert_eq!(stale[0].1["error"]["code"], "notes_changed");

    // `--clear` removes them.
    let cleared = f.cli_ok(&["meeting", "notes", id, "--clear"]);
    assert_eq!(cleared["notes_set"], false);
    assert!(f.cli_ok(&["show", id]).get("notes_body").is_none());
    for bad in [
        vec!["meeting", "notes", id],
        vec!["meeting", "notes", id, "--stdin", "--clear"],
    ] {
        assert_ne!(f.cli(&bad).0, 0, "{bad:?}");
    }
}

#[test]
fn bookmarks_of_a_saved_meeting_are_edited_alike_in_cli_and_mcp() {
    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let shown = || f.cli_ok(&["meeting", "timeline", id])["bookmarks"].clone();
    assert_eq!(shown(), json!([]));

    let added = f.cli_ok(&[
        "meeting",
        "bookmark",
        id,
        "--at",
        "00:00:01.5",
        "--label",
        "Synthetic moment",
    ]);
    let first = json!({ "at_s": 1.5, "label": "Synthetic moment" });
    assert_eq!(added["bookmark"], first);
    assert_eq!(shown(), json!([first]));

    let edit = |edit: Value| ("edit_meeting_session", json!({ "edit": edit }));
    let session = f.mcp(vec![
        edit(json!({ "action": "bookmark", "meeting": id, "at_s": 1.5 })),
        edit(json!({ "action": "bookmark", "meeting": id, "at_s": 1.5, "label": "Synthetic moment", "remove": true })),
        edit(json!({ "action": "undo" })),
    ]);
    let second = json!({ "at_s": 1.5, "label": null });
    assert_eq!(session[0]["result"]["bookmark"], second);
    assert_eq!(session[1]["result"]["removed"], true);
    assert_eq!(session[2]["result"], "undone");
    // Two at the same time have no order of their own.
    assert_eq!(shown(), json!([second, first]));

    f.cli_ok(&["meeting", "bookmark", id, "--at", "1.5", "--remove"]);
    assert_eq!(shown(), json!([first]));

    // The position `timeline` prints finds a bookmark made while recording.
    let live = broscribe_core::schema::Bookmark {
        at_s: 1.2345678,
        label: Some("Live  moment".into()),
    };
    Library::open_existing(f.lib())
        .unwrap()
        .write(|tx| {
            tx.update_meeting(&f.ids[0], |m| {
                m.bookmarks.insert(0, live);
                Ok(())
            })
        })
        .unwrap();
    let printed = f.cli_text(&["meeting", "timeline", id]);
    let row: Vec<_> = printed.lines().next().unwrap().split(" · ").collect();
    let [at, "Bookmark", label] = row[..] else {
        panic!("{printed}");
    };
    f.cli_ok(&[
        "meeting", "bookmark", id, "--at", at, "--label", label, "--remove",
    ]);
    assert_eq!(shown(), json!([first]));
    for (args, code) in [
        (&["--at", "1.5", "--remove"][..], "bookmark_changed"),
        (&["--at", "99:00:00"][..], "invalid_input"),
    ] {
        let (exit, v) = f.cli(&[&["meeting", "bookmark", id], args].concat());
        assert_eq!((exit, &v["error"]["code"]), (1, &json!(code)));
    }
}

#[test]
fn default_exports_and_transcript_resource_omit_saved_notes() {
    use broscribe_core::schema::Note;
    const PRIVATE_SAVED_NOTE_SENTINEL: &str = "PRIVATE_SAVED_NOTE_SENTINEL_DO_NOT_LEAK";

    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let with_timed = f.ids[0].clone();
    let without_timed = f.ids[1].clone();

    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&with_timed)?;
        meeting.notes.push(Note {
            at_s: 8.0,
            text: "Timed recording note".into(),
        });
        tx.save_meeting(&meeting)?;
        Index::open(tx.root())?.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    assert!(lib.load_meeting(&without_timed).unwrap().notes.is_empty());

    let export_dir = f.root.join("private_note_exports");
    std::fs::create_dir_all(&export_dir).unwrap();

    for (tag, id, has_timed) in [
        ("with_timed", &with_timed, true),
        ("without_timed", &without_timed, false),
    ] {
        let id_str = id.as_str();
        f.cli_stdin_ok(
            &["meeting", "notes", id_str, "--stdin"],
            PRIVATE_SAVED_NOTE_SENTINEL,
        );

        // Local record and meeting.md preserve Saved Notes.
        let disk_md =
            std::fs::read_to_string(lib.meeting_dir(id).unwrap().join("meeting.md")).unwrap();
        assert!(disk_md.contains(PRIVATE_SAVED_NOTE_SENTINEL), "{disk_md}");
        let record = f.mcp(vec![(
            "show_meeting_record",
            json!({ "meeting_id": id_str }),
        )]);
        assert_eq!(record[0]["notes_body"], PRIVATE_SAVED_NOTE_SENTINEL);

        // Default exports omit Saved Notes across every format on CLI and MCP.
        for fmt in ["md", "txt", "json"] {
            let cli_default = f.cli_ok(&["export", id_str, "--format", fmt]);
            let cli_text = cli_default["content"].as_str().unwrap();
            assert!(
                !cli_text.contains(PRIVATE_SAVED_NOTE_SENTINEL),
                "{tag} cli default {fmt} leaked Saved Notes: {cli_text}"
            );
            assert_eq!(
                cli_text.contains("Timed recording note"),
                has_timed,
                "{tag} cli default {fmt} timed note visibility mismatch: {cli_text}"
            );
            assert!(
                !cli_text.contains("Saved notes") && !cli_text.contains("notes_body"),
                "{tag} cli default {fmt} leaked Saved Notes heading/key: {cli_text}"
            );

            let mcp_default = f.mcp(vec![(
                "export_meeting",
                json!({ "meeting_id": id_str, "format": fmt }),
            )]);
            let mcp_text = mcp_default[0]["content"].as_str().unwrap();
            assert_eq!(mcp_text, cli_text, "{tag} {fmt}");

            let out_path = export_dir.join(format!("{tag}_default.{fmt}"));
            f.mcp(vec![(
                "export_meeting_file",
                json!({ "meeting_id": id_str, "format": fmt, "out": out_path }),
            )]);
            let file_text = std::fs::read_to_string(&out_path).unwrap();
            assert_eq!(file_text, cli_text, "{tag} file {fmt}");
        }

        // MCP transcript resource omits Saved Notes as well.
        let transcript = f.mcp_resource_text(&format!("meeting://{id_str}/transcript.md"));
        assert!(transcript.contains("We should ship the pricing memo"));
        assert!(
            !transcript.contains(PRIVATE_SAVED_NOTE_SENTINEL),
            "{tag} transcript resource leaked Saved Notes: {transcript}"
        );
        assert!(!transcript.contains("## Saved notes"), "{transcript}");

        // Existing notes selections keep their timed-only behavior.
        let cli_notes = f.cli_ok(&["export", id_str, "--include", "notes"]);
        let cli_notes_text = cli_notes["content"].as_str().unwrap();
        let mcp_notes = f.mcp(vec![(
            "export_meeting",
            json!({ "meeting_id": id_str, "include": ["notes"] }),
        )]);
        assert_eq!(cli_notes_text, mcp_notes[0]["content"].as_str().unwrap());
        assert!(!cli_notes_text.contains(PRIVATE_SAVED_NOTE_SENTINEL));
        assert_eq!(cli_notes_text.contains("Timed recording note"), has_timed);

        let notes_out = export_dir.join(format!("{tag}_notes.md"));
        f.mcp(vec![(
            "export_meeting_file",
            json!({ "meeting_id": id_str, "format": "md", "include": ["notes"], "out": notes_out }),
        )]);
        assert_eq!(std::fs::read_to_string(&notes_out).unwrap(), cli_notes_text);

        let opted_in = f.cli_ok(&[
            "export",
            id_str,
            "--include",
            "notes",
            "--include-saved-notes",
        ]);
        let opted_in = opted_in["content"].as_str().unwrap();
        assert!(opted_in.contains(PRIVATE_SAVED_NOTE_SENTINEL));
        assert_eq!(opted_in.contains("Timed recording note"), has_timed);
        let both_out = export_dir.join(format!("{tag}_both.md"));
        let mcp_both = f.mcp(vec![
            (
                "export_meeting",
                json!({
                    "meeting_id": id_str, "include": ["notes"], "include_saved_notes": true
                }),
            ),
            (
                "export_meeting_file",
                json!({
                    "meeting_id": id_str, "format": "md", "include": ["notes"],
                    "include_saved_notes": true, "out": both_out
                }),
            ),
        ]);
        assert_eq!(mcp_both[0]["content"].as_str().unwrap(), opted_in);
        assert_eq!(std::fs::read_to_string(&both_out).unwrap(), opted_in);
    }
}

#[test]
fn export_spec_stdin_isolates_timed_and_saved_notes() {
    use broscribe_core::schema::Note;
    const PRIVATE_SAVED_NOTE_SENTINEL: &str = "PRIVATE_SAVED_NOTE_STALE_FORM_SENTINEL";

    let f = Fixture::new_small();
    let lib = Library::open(f.lib()).unwrap();
    let id = f.ids[0].clone();
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&id)?;
        meeting.notes.push(Note {
            at_s: 12.0,
            text: "Timed observation".into(),
        });
        tx.save_meeting(&meeting)?;
        Index::open(tx.root())?.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    f.cli_stdin_ok(
        &["meeting", "notes", id.as_str(), "--stdin"],
        PRIVATE_SAVED_NOTE_SENTINEL,
    );

    let out_dir = f.root.join("spec_exports");
    std::fs::create_dir_all(&out_dir).unwrap();

    // A stale app form exports timed notes even if Saved Notes were added meanwhile.
    let timed_only_out = out_dir.join("timed_only.md");
    f.cli_stdin_ok(
        &[
            "export",
            id.as_str(),
            "--include",
            "notes",
            "--format",
            "md",
            "--spec-stdin",
        ],
        &json!({ "out": timed_only_out }).to_string(),
    );
    let timed_only = std::fs::read_to_string(&timed_only_out).unwrap();
    assert!(timed_only.contains("Timed observation"), "{timed_only}");
    assert!(
        !timed_only.contains(PRIVATE_SAVED_NOTE_SENTINEL) && !timed_only.contains("## Saved notes"),
        "{timed_only}"
    );

    // Explicit Saved Notes opt-in without timed notes (`include_timed_notes: false`).
    let saved_only_out = out_dir.join("saved_only.md");
    f.cli_stdin_ok(
        &[
            "export",
            id.as_str(),
            "--include",
            "notes",
            "--format",
            "md",
            "--spec-stdin",
        ],
        &json!({ "out": saved_only_out, "include_saved_notes": true, "include_timed_notes": false }).to_string(),
    );
    let saved_only = std::fs::read_to_string(&saved_only_out).unwrap();
    assert!(
        saved_only.contains(PRIVATE_SAVED_NOTE_SENTINEL),
        "{saved_only}"
    );
    assert!(!saved_only.contains("Timed observation"), "{saved_only}");
    for (name, include_saved_notes, include_timed_notes, expected) in [
        ("saved", true, false, &saved_only),
        ("timed", false, true, &timed_only),
    ] {
        let out = out_dir.join(format!("mcp_{name}.md"));
        let mut args = json!({
            "meeting_id": id, "format": "md", "include": ["notes"],
            "include_saved_notes": include_saved_notes, "include_timed_notes": include_timed_notes
        });
        let inline = f.mcp(vec![("export_meeting", args.clone())]);
        assert_eq!(inline[0]["content"].as_str().unwrap(), expected);
        args["out"] = json!(out);
        f.mcp(vec![("export_meeting_file", args)]);
        assert_eq!(&std::fs::read_to_string(&out).unwrap(), expected);
    }

    // The app sends the revision it showed. Notes replaced meanwhile are refused
    // and the destination keeps its content.
    let args = ["export", id.as_str(), "--include", "notes", "--spec-stdin"];
    let shown = f.cli_ok(&["show", id.as_str()])["notes_revision"].clone();
    let spec =
        json!({ "out": saved_only_out, "include_saved_notes": true, "saved_notes_revision": shown })
            .to_string();
    f.cli_stdin_ok(&args, &spec);
    std::fs::write(&saved_only_out, "Earlier export").unwrap();
    f.cli_stdin_ok(
        &["meeting", "notes", id.as_str(), "--stdin"],
        "Replacement private notes",
    );
    let (code, refused) = f.cli_stdin(&args, &spec);
    assert_eq!(
        (code, &refused["error"]["code"]),
        (1, &json!("notes_changed"))
    );
    assert_eq!(
        std::fs::read_to_string(&saved_only_out).unwrap(),
        "Earlier export"
    );

    // Default export (empty `include`) must still omit `notes_body` even if stdin
    // sends `include_saved_notes: true`.
    let default_out = out_dir.join("default.md");
    f.cli_stdin_ok(
        &["export", id.as_str(), "--format", "md", "--spec-stdin"],
        &json!({ "out": default_out, "include_saved_notes": true }).to_string(),
    );
    let default_md = std::fs::read_to_string(&default_out).unwrap();
    assert!(default_md.contains("Timed observation"), "{default_md}");
    for private in [PRIVATE_SAVED_NOTE_SENTINEL, "Replacement private notes"] {
        assert!(!default_md.contains(private), "{default_md}");
    }
}

#[test]
fn mixed_voice_naming_counts_agree_across_cli_mcp_and_core_fallbacks() {
    use broscribe_core::schema::{
        Assignment, Centroid, GroupOrigin, Person, Segment, Speaker, SpeakerGroup, Suggestion, now,
    };
    use broscribe_core::{PersonId, ops};

    let f = Fixture::with_meetings(3);
    let lib = Library::open(f.lib()).unwrap();
    let config = Config::default();
    let model = config.profile.speaker_embedding.clone();
    let sid = |n: u32| SpeakerId::new(n).unwrap();
    let basis =
        |k: usize| -> Vec<f32> { (0..16).map(|j| if j == k { 1.0 } else { 0.0 }).collect() };
    let make_spk = |n: u32, start: f64, talk_s: f64, k: usize| {
        let mut s = Speaker::new(sid(n), "mixed");
        s.talk_s = talk_s;
        s.clean_speech = vec![[start, start + talk_s]];
        s.centroid = Some(Centroid::new(model.clone(), &basis(k), 2));
        s
    };
    let make_seg = |id: u32, spk: u32, start: f64, talk_s: f64| Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id,
        track: "mixed".into(),
        speaker: Some(sid(spk)),
        start,
        end: start + talk_s,
        text: format!("Line {id}"),
        words: Vec::new(),
    };

    let ana = Person::new(PersonId::random(), "Ana Example");
    let (m0_id, m1_id, m2_id) = (f.ids[0].clone(), f.ids[1].clone(), f.ids[2].clone());

    lib.write(|tx| {
        tx.save_person(&ana)?;
        let mut index = Index::open(tx.root())?;
        index.upsert_person(tx, &ana)?;

        // Meeting 0: unnamed + grouped (S1 absorbs S5 -> 1), suggested (S2 -> 1),
        // confirmed (S3 -> 0), dismissed (S4 -> 0), short unique (S6 -> 0). Total = 2.
        let mut m0 = tx.load_meeting(&m0_id)?;
        m0.models.speaker_embedding = Some(model.clone());
        m0.enrichment = None;
        m0.template_results.clear();
        let mut s2 = make_spk(2, 12.0, 8.0, 4);
        s2.assignment = Assignment::Suggested;
        s2.suggestion = Some(Suggestion {
            person_id: ana.id.clone(),
            score: 0.72,
        });
        let mut s3 = make_spk(3, 22.0, 12.0, 5);
        s3.assignment = Assignment::Confirmed;
        s3.person_id = Some(ana.id.clone());
        let mut s4 = make_spk(4, 36.0, 9.0, 6);
        s4.review_dismissed_at = Some(now());
        m0.speakers = vec![
            make_spk(1, 0.0, 10.0, 3),
            s2,
            s3,
            s4,
            make_spk(5, 47.0, 7.0, 7),
            make_spk(6, 56.0, 1.0, 8),
        ];
        m0.speaker_groups = vec![SpeakerGroup::new(sid(1), [sid(5)], GroupOrigin::User)];
        m0.segments = vec![
            make_seg(0, 1, 0.0, 10.0),
            make_seg(1, 2, 12.0, 8.0),
            make_seg(2, 3, 22.0, 12.0),
            make_seg(3, 4, 36.0, 9.0),
            make_seg(4, 5, 47.0, 7.0),
            make_seg(5, 6, 56.0, 1.0),
        ];
        tx.save_meeting(&m0)?;
        index.upsert_meeting(tx, &m0)?;

        // Meeting 1: recurring 2s voice (S1, basis 9 -> promoted -> 1), short unique (S2 -> 0). Total = 1.
        let mut m1 = tx.load_meeting(&m1_id)?;
        m1.models.speaker_embedding = Some(model.clone());
        m1.enrichment = None;
        m1.template_results.clear();
        m1.speakers = vec![make_spk(1, 0.0, 2.0, 9), make_spk(2, 5.0, 1.5, 10)];
        m1.speaker_groups.clear();
        m1.segments = vec![make_seg(0, 1, 0.0, 2.0), make_seg(1, 2, 5.0, 1.5)];
        tx.save_meeting(&m1)?;
        index.upsert_meeting(tx, &m1)?;

        // Meeting 2: matching recurring 2s voice (S1, basis 9 -> promoted -> 1), confirmed (S2 -> 0). Total = 1.
        let mut m2 = tx.load_meeting(&m2_id)?;
        m2.models.speaker_embedding = Some(model.clone());
        m2.enrichment = None;
        m2.template_results.clear();
        let mut m2_s2 = make_spk(2, 5.0, 6.0, 11);
        m2_s2.assignment = Assignment::Confirmed;
        m2_s2.person_id = Some(ana.id.clone());
        m2.speakers = vec![make_spk(1, 0.0, 2.0, 9), m2_s2];
        m2.speaker_groups.clear();
        m2.segments = vec![make_seg(0, 1, 0.0, 2.0), make_seg(1, 2, 5.0, 6.0)];
        tx.save_meeting(&m2)?;
        index.upsert_meeting(tx, &m2)?;
        Ok(())
    })
    .unwrap();

    let expected = [(&m0_id, 2usize), (&m1_id, 1usize), (&m2_id, 1usize)];
    let check_surfaces = |label: &str| {
        for (id, want) in expected {
            let meeting = lib.load_meeting(id).unwrap();
            assert_eq!(
                ops::meeting_voice_review(&lib, &config, &meeting)
                    .unwrap()
                    .needs_names
                    .len(),
                want,
                "{label} meeting_voice_review for {id}"
            );
        }

        let cli = f.cli_ok(&["meetings"]);
        let mcp = f.mcp(vec![
            ("list_library_meetings", json!({})),
            ("search_meetings", json!({})),
        ]);
        for (id, want) in expected {
            let cli_row = rows(&cli, "meetings")
                .iter()
                .find(|r| r["meeting_id"] == id.as_str())
                .unwrap();
            assert_eq!(cli_row["speakers_need_name"], want, "{label} cli {id}");
            assert_eq!(cli_row["unnamed_voice_count"], want, "{label} cli {id}");

            let mcp_list_row = rows(&mcp[0], "meetings")
                .iter()
                .find(|r| r["meeting_id"] == id.as_str())
                .unwrap();
            assert_eq!(
                mcp_list_row["speakers_need_name"], want,
                "{label} mcp list {id}"
            );
            assert_eq!(
                mcp_list_row["unnamed_voice_count"], want,
                "{label} mcp list {id}"
            );

            let mcp_search_row = rows(&mcp[1], "results")
                .iter()
                .find(|r| r["meeting_id"] == id.as_str())
                .unwrap();
            assert_eq!(
                mcp_search_row["unnamed_voice_count"], want,
                "{label} mcp search {id}"
            );
        }
    };

    check_surfaces("indexed");

    // Without .index/, core fallback helpers must keep agreeing (including recurring 2s promotion).
    std::fs::remove_dir_all(Index::path(lib.root()).parent().unwrap()).unwrap();
    assert!(!Index::path(lib.root()).exists());
    for (id, want) in expected {
        let meeting = lib.load_meeting(id).unwrap();
        assert_eq!(
            ops::meeting_voice_review(&lib, &config, &meeting)
                .unwrap()
                .needs_names
                .len(),
            want
        );
    }

    // After rebuilding the index, every surface still agrees.
    ops::with_index(&lib, |tx, _| Index::rebuild(tx).map(|_| ())).unwrap();
    check_surfaces("rebuilt");
}

/// F06: an agent reading a long meeting asks for pages and for compact text.
/// Both front ends cut the same segments, after the filters, and print the
/// same lines.
#[test]
fn transcript_pages_and_compact_text_match_between_cli_and_mcp() {
    use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, sha256_hex};
    let f = Fixture::new_small();
    let id = f.ids[0].as_str();
    let lib = Library::open(f.lib()).unwrap();
    lib.write(|tx| {
        let mut m = tx.load_meeting(&f.ids[0])?;
        // S2 speaks on: segments 1 to 3 are one shown line.
        for n in 2..4u32 {
            let mut next = m.segments[1].clone();
            next.id = n;
            next.start = f64::from(n) * 5.0;
            next.end = next.start + 4.0;
            next.text = format!("Synthetic point {n}");
            m.segments.push(next);
        }
        let mut segments: Vec<TranslatedSegment> = m
            .segments
            .iter()
            .map(|s| TranslatedSegment {
                segment_id: s.id,
                track: s.track.clone(),
                start: s.start,
                end: s.end,
                source_text_sha256: sha256_hex(s.text.as_bytes()),
                text: format!("es:{}", s.text),
            })
            .collect();
        segments[3].source_text_sha256 = sha256_hex(b"before an edit");
        let translation = TranscriptTranslation {
            target_lang: "es".into(),
            provider: "synthetic".into(),
            destination: None,
            model: None,
            translated_at: broscribe_core::schema::now(),
            source_fingerprint: broscribe_core::translation::source_fingerprint(&m),
            segments,
        };
        m.translations.insert("es".into(), translation);
        tx.save_meeting(&m)
    })
    .unwrap();

    // (CLI flags, MCP arguments, segments, next offset, text)
    let cases = [
        (
            vec!["--limit", "2"],
            json!({ "limit": 2 }),
            json!([0, 1]),
            json!(2),
            "[00:00:00] Voice 1: We should ship the pricing memo number 0\n\
             [00:00:05] Voice 2: Agreed the roadmap looks good for item 0",
        ),
        (
            vec!["--offset", "2", "--limit", "2", "--translation", "es"],
            json!({ "offset": 2, "limit": 2, "translation": "es" }),
            json!([2, 3]),
            Value::Null,
            "[00:00:10] Voice 2: es:Synthetic point 2 Synthetic point 3",
        ),
        (
            vec!["--speaker", "S2", "--offset", "1", "--limit", "1"],
            json!({ "speaker": "S2", "offset": 1, "limit": 1 }),
            json!([2]),
            json!(2),
            "[00:00:10] Voice 2: Synthetic point 2",
        ),
        (
            vec!["--offset", "9"],
            json!({ "offset": 9 }),
            json!([]),
            Value::Null,
            "",
        ),
    ];
    for (flags, mut args, ids, next, text) in cases {
        let flags = [vec!["transcript", id], flags].concat();
        args["meeting_id"] = json!(id);
        let mut as_text = args.clone();
        as_text["format"] = json!("text");
        let mcp = f.mcp(vec![("get_transcript", args), ("get_transcript", as_text)]);
        let cli = f.cli_ok(&flags);
        let column = |rows: &[Value], key: &str| -> Value {
            rows.iter().map(|row| row[key].clone()).collect()
        };
        assert_eq!(column(rows(&cli, "segments"), "id"), ids, "{flags:?}");
        assert_eq!(column(rows(&mcp[0], "utterances"), "segment_id"), ids);
        for reply in [&cli, &mcp[0], &mcp[1]] {
            assert_eq!(reply["total"], cli["total"], "{reply}");
            assert_eq!(reply["next_offset"], next, "{reply}");
            assert_eq!(reply["translation"], cli["translation"], "{reply}");
        }
        assert!(mcp[1].get("utterances").is_none());
        assert_eq!(mcp[1]["text"], text);
        let mut printed = String::new();
        if !text.is_empty() {
            printed = format!("{text}\n");
        }
        if let Some(next) = next.as_u64() {
            printed += &format!("More: run again with --offset {next}\n");
        }
        assert_eq!(f.cli_text(&flags), printed);
    }

    // A whole read keeps its shape; its text joins the merged lines.
    let whole = f
        .mcp(vec![(
            "get_transcript",
            json!({ "meeting_id": id, "format": "text" }),
        )])
        .remove(0);
    assert!(whole.get("total").is_none());
    assert!(f.cli_ok(&["transcript", id]).get("total").is_none());
    let text = whole["text"].as_str().unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert_eq!(f.cli_text(&["transcript", id]), format!("{text}\n"));
    assert_eq!(
        f.mcp_error(
            "get_transcript",
            json!({ "meeting_id": id, "format": "text", "include_words": true }),
        ),
        "invalid_input"
    );
}
