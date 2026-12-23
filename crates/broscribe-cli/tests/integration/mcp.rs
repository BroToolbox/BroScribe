//! The MCP server in process: a client and the server over an in-memory
//! duplex, on a temporary library holding one synthetic meeting.

use std::path::Path;

use broscribe_cli::Deps;
use broscribe_cli::mcp::serve_on;
use broscribe_core::config::Config;
use broscribe_core::index::Index;
use broscribe_core::schema::{
    Action, ActionStatus, Centroid, Decision, Enrichment, Meeting, ProcessingStatus, ReviewNote,
    ReviewSource, Segment, Source, Speaker, StatusSource, TemplateResult, Track, TrackRole,
    enrichment_item_id,
};
use broscribe_core::{Library, MeetingId, SpeakerId};
use broscribe_models::fakes::FakeModelProvider;
use broscribe_platform::DecoderChain;
use broscribe_platform::fakes::{
    FakeMicCapture, FakePaths, FakeProcessProbe, FakeProcessTreeControl, FakeTrustStore,
};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ReadResourceRequestParams, ResourceContents,
};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};

type Client = RunningService<RoleClient, ()>;

fn deps(data_dir: &Path) -> Deps {
    Deps {
        paths: Box::new(FakePaths::new(data_dir)),
        updates: broscribe_cli::UpdateDeps::with_transport(
            std::sync::Arc::new(broscribe_platform::update::FakeUpdatePlatform::new(
                std::path::Path::new(&data_dir).join("install"),
                "synthetic-test-target",
            )),
            std::sync::Arc::new(broscribe_updates::FakeTransport::default()),
        ),
        models: Box::new(FakeModelProvider::default()),
        decoder: DecoderChain::new(vec![Box::new(
            broscribe_platform::symphonia_decoder::SymphoniaDecoder::new(),
        )]),
        process: Box::new(FakeProcessProbe::new(1)),
        // Two seconds of sound: `setup mic-test` waits for all it asked for.
        mic: Box::new(FakeMicCapture {
            chunks: 20,
            ..FakeMicCapture::new(16_000)
        }),
        secrets: std::sync::Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
        browser: std::sync::Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        agent_instance: Box::new(broscribe_platform::fakes::FakeAgentInstanceProbe::default()),
        autostart: Box::new(broscribe_platform::fakes::FakeAutostart::default()),
        agents: broscribe_cli::AgentEnv::isolated(data_dir),
        // Synthetic containment; no roots, so only loopback HTTP works.
        execution: broscribe_models::ExecutionContext::new(
            std::sync::Arc::new(FakeProcessTreeControl::default()),
            std::sync::Arc::new(FakeTrustStore::default()),
        ),
        clock: broscribe_cli::system_clock(),
        daemon_stop_wait: None,
    }
}

fn opt_in(data: &Path) {
    Config::update(data, |config| {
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
}

fn unit_vector(dim: usize, hot: usize) -> Vec<f32> {
    (0..dim).map(|i| if i == hot { 1.0 } else { 0.0 }).collect()
}

/// One `done` meeting with two speakers (centroids of the default embedding
/// model, no recording), written through core and indexed.
fn seed(lib_dir: &Path) -> MeetingId {
    let lib = Library::open(lib_dir).unwrap();
    let id = lib.new_meeting_id().unwrap();
    let started = chrono::DateTime::parse_from_rfc3339("2026-10-05T14:00:00-03:00").unwrap();
    let mut m = Meeting::new(id.clone(), Source::Import, started);
    m.title = Some("Pricing sync".into());
    m.duration_s = 20.0;
    m.tracks = vec![Track {
        id: "mixed".into(),
        role: TrackRole::Mixed,
    }];
    let model = Config::default().profile.speaker_embedding;
    for n in 1..=2 {
        let mut s = Speaker::new(SpeakerId::new(n).unwrap(), "mixed");
        s.talk_s = 4.0;
        s.centroid = Some(Centroid::new(
            model.clone(),
            &unit_vector(16, n as usize),
            3,
        ));
        m.speakers.push(s);
    }
    let lines = [
        (1, 0.0, 4.0, "We should ship the pricing memo"),
        (2, 5.0, 9.0, "Agreed the roadmap looks good"),
    ];
    for (i, (spk, start, end, text)) in lines.into_iter().enumerate() {
        m.segments.push(Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: i as u32,
            track: "mixed".into(),
            speaker: Some(SpeakerId::new(spk).unwrap()),
            start,
            end,
            text: text.into(),
            words: Vec::new(),
        });
    }
    m.enrichment = Some(Enrichment {
        provider: "fake".into(),
        model: None,
        requested_model: None,
        model_reported: false,
        created_at: started,
        stale: false,
        revision: broscribe_core::index::meeting_window_revision(&m),
        attribution_revision: String::new(),
        line_people: Default::default(),
        summary: "{{S1}} discussed pricing with {{S2}}.".into(),
        instructions: None,
        template_id: None,
        template_name: None,
        topics: vec!["pricing".into()],
        keywords: vec!["memo".into()],
        tags: vec!["decision".into()],
        decisions: vec![Decision {
            id: enrichment_item_id("Ship the memo", 5.0),
            text: "{{S2}} agreed to ship the memo".into(),
            at_s: 5.0,
            by_speaker: Some(SpeakerId::new(2).unwrap()),
            by_name: None,
        }],
        actions: vec![Action {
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
        }],
    });
    m.template_results = vec![TemplateResult {
        template_id: "bant".into(),
        template_name: "Budget check".into(),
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
        markdown: "## Budget\n\n{{S1}} owns the memo budget.".into(),
    }];
    m.review_notes = vec![ReviewNote {
        source: ReviewSource::Reprocess,
        text: "old S9: confirmed but matches no single new speaker".into(),
    }];
    m.processing.status = ProcessingStatus::Done;
    lib.write(|tx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
    id
}

async fn call(client: &Client, tool: &str, args: Value) -> CallToolResult {
    let args = args.as_object().cloned().unwrap_or_default();
    client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
        .await
        .unwrap()
}

/// The structured content of a successful call.
async fn ok(client: &Client, tool: &str, args: Value) -> Value {
    let r = call(client, tool, args).await;
    assert_ne!(r.is_error, Some(true), "{tool} failed: {:?}", r.content);
    r.structured_content.expect("structured content")
}

async fn script(client: Client, id: MeetingId, data_dir: std::path::PathBuf) {
    let id = id.as_str();
    let initial = ok(&client, "get_meeting", json!({ "meeting_id": id })).await;
    assert_eq!(initial["tags"], json!(["decision"]));
    assert_eq!(
        initial["review_notes"],
        json!([{
            "source": "reprocess",
            "text": "old S9: confirmed but matches no single new speaker",
        }])
    );
    assert_eq!(
        initial["enrichment"],
        json!({
            "summary": "Speaker 1 discussed pricing with Speaker 2.",
            "provider": "fake",
            "instructions": null,
            "tags": ["decision"],
            "topics": ["pricing"],
            "template_id": null,
            "template_name": null,
            "model": null,
            "requested_model": null,
            "model_reported": false,
            "created_at": "2026-10-05T14:00:00-03:00",
            "can_restore": false,
            "stale": false,
        })
    );

    let mut tools: Vec<String> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    tools.sort();
    for previous_tool in [
        "add_person",
        "cancel_generation",
        "check_review_note",
        "dismiss_speaker_review",
        "edit_action",
        "edit_person",
        "export_meeting",
        "forget_person",
        "forget_voice",
        "generation_status",
        "get_diagnostics",
        "get_live_preview",
        "get_meeting",
        "get_person",
        "get_template_result",
        "get_transcript",
        "keep_identification",
        "list_action_items",
        "list_decisions",
        "list_people",
        "list_speaker_reviews",
        "list_templates",
        "name_speaker",
        "people_review",
        "preview_short_speaker_reviews",
        "recheck_identifications",
        "reject_speaker",
        "remove_voice_sample",
        "reopen_identification",
        "restore_generation",
        "restore_speaker_review",
        "search_meetings",
        "search_templates",
        "search_utterances",
        "set_meeting_title",
        "speaker_duplicates",
        "speaker_voice_matches",
        "tag_meeting",
        "unconfirm_speaker",
        "undo_live_speaker_name",
        "update_action_status",
    ] {
        assert!(
            tools.iter().any(|name| name == previous_tool),
            "{previous_tool}"
        );
    }
    let review = ok(&client, "people_review", json!({})).await;
    let groups = review["identification"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|group| {
        group["meeting_count"] == 1 && group["occurrences"][0]["meeting_id"] == id
    }));
    assert_eq!(review["duplicates"], json!([]));
    assert!(review["pending_merge"].is_null());

    let checks = ok(&client, "recheck_identifications", json!({})).await;
    assert_eq!(
        checks,
        json!({
            "alerts": [], "groups": [], "compared": 0, "unreadable_meetings": 0,
            "saved_voices": {"samples": [], "checked": 0, "unreadable_profiles": 0}
        })
    );

    // Templates: definitions, this meeting's result, keyword search, export.
    let listed = ok(&client, "list_templates", json!({ "meeting_id": id })).await;
    let defined: Vec<&str> = listed["templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    for builtin in [
        "meeting-notes",
        "meeting-outline",
        "follow-up-email",
        "bant",
        "meddic",
    ] {
        assert!(defined.contains(&builtin), "{builtin} in {defined:?}");
    }
    assert!(
        listed["templates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["builtin"] == true && t["auto"] == false && t["body"].is_string())
    );
    assert_eq!(
        listed["results"],
        json!([{
            "template_id": "bant",
            "template_name": "Budget check",
            "created_at": "2026-10-05T14:00:00-03:00",
            "stale": false,
            "defined": true,
        }])
    );
    let result = ok(
        &client,
        "get_template_result",
        json!({ "meeting_id": id, "template_id": "bant" }),
    )
    .await;
    assert_eq!(
        result["markdown"],
        "## Budget\n\nVoice 1 owns the memo budget."
    );
    assert_eq!(result["provider"], "fake");
    assert_eq!(result["stale"], false);
    let missing = call(
        &client,
        "get_template_result",
        json!({ "meeting_id": id, "template_id": "meddic" }),
    )
    .await;
    assert_eq!(missing.is_error, Some(true));
    assert_eq!(
        missing.structured_content.unwrap()["error"]["code"],
        "not_found"
    );
    let found = ok(&client, "search_templates", json!({ "query": "budget" })).await;
    let hits = found["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{found}");
    assert_eq!(hits[0]["meeting_id"], id);
    assert_eq!(hits[0]["kind"], "template");
    assert_eq!(hits[0]["template_id"], "bant");
    assert_eq!(hits[0]["template_name"], "Budget check");
    let none = ok(&client, "search_templates", json!({ "query": "picnic" })).await;
    assert!(none["results"].as_array().unwrap().is_empty());
    let draft = ok(&client, "preview_follow_up", json!({"meeting_id":id})).await;
    assert_eq!(draft["mail"]["to"], json!([]));
    assert_eq!(draft["invite"]["attendees"], json!([]));
    assert!(draft.get("notes_body").is_none());
    assert!(!draft.to_string().contains("Private agenda marker"));
    let exported = ok(&client, "export_meeting", json!({ "meeting_id": id })).await;
    let text = exported["content"].as_str().unwrap();
    assert!(text.contains("Voice 1 owns the memo budget."), "{text}");
    assert!(
        text.contains("| Status | Action | Owner | Due | At |"),
        "{text}"
    );
    assert!(text.contains("We should ship the pricing memo"), "{text}");
    assert!(!text.contains("{{"), "{text}");
    assert_eq!(exported["format"], "md");
    assert!(
        exported["sections"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "template:bant"),
        "{exported}"
    );
    let partial = ok(
        &client,
        "export_meeting",
        json!({ "meeting_id": id, "include": ["summary", "template:meddic"], "format": "txt" }),
    )
    .await;
    assert_eq!(partial["sections"], json!(["summary"]));
    assert_eq!(partial["omitted"], json!(["template:meddic"]));
    assert!(
        !partial["content"]
            .as_str()
            .unwrap()
            .contains("pricing memo\n"),
        "no transcript when not asked for"
    );

    let found = ok(&client, "search_utterances", json!({ "query": "pricing" })).await;
    let hits = found["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["meeting_id"], id);
    assert_eq!(hits[0]["speaker_id"], "S1");
    assert_eq!(found["mode"], "keyword");
    assert!(
        found["note"].is_string(),
        "unavailable vectors are explained"
    );
    let keyword = ok(
        &client,
        "search_utterances",
        json!({ "query": "pricing", "mode": "keyword", "topic": "pricing" }),
    )
    .await;
    assert_eq!(keyword["mode"], "keyword");
    assert!(keyword["note"].is_null());
    assert_eq!(keyword["results"].as_array().unwrap().len(), 1);
    let empty = ok(
        &client,
        "search_utterances",
        json!({ "query": "  \t ", "topic": "pricing" }),
    )
    .await;
    assert_eq!(empty["results"].as_array().unwrap().len(), 2);
    assert_eq!(empty["mode"], "keyword");
    assert!(empty["note"].is_null());
    let unrelated = ok(
        &client,
        "search_utterances",
        json!({ "query": "pricing", "mode": "keyword", "topic": "picnic" }),
    )
    .await;
    assert!(unrelated["results"].as_array().unwrap().is_empty());
    let unrelated = ok(&client, "search_meetings", json!({ "topic": "picnic" })).await;
    assert!(unrelated["results"].as_array().unwrap().is_empty());
    let semantic = call(
        &client,
        "search_utterances",
        json!({ "query": "pricing", "mode": "semantic" }),
    )
    .await;
    assert_eq!(
        semantic.is_error,
        Some(true),
        "no installed embedding model"
    );
    let hybrid = call(
        &client,
        "search_utterances",
        json!({ "query": "pricing", "mode": "hybrid" }),
    )
    .await;
    assert_eq!(hybrid.is_error, Some(true));
    assert_eq!(hits[0]["speaker_name"], "Speaker 1");
    assert_eq!(hits[0]["speaker_display_name"], "Voice 1");
    assert_eq!(hits[0]["at"], "00:00:00");
    assert!(hits[0]["started_at"].is_string());
    assert!(hits[0]["snippet"].as_str().unwrap().contains("**pricing**"));

    let t = ok(&client, "get_transcript", json!({ "meeting_id": id })).await;
    let lines = t["utterances"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["speaker"], "Speaker 1");
    assert_eq!(lines[1]["speaker_id"], "S2");
    assert_eq!(lines[1]["at"], "00:00:05");
    assert_eq!(lines[1]["meeting_id"], id);
    for line in lines {
        assert_eq!(line["person_id"], Value::Null, "{line}");
        assert_eq!(line["person_name"], Value::Null, "{line}");
        assert_eq!(line["attribution"], "speaker", "{line}");
    }
    let only_s2 = ok(
        &client,
        "get_transcript",
        json!({ "meeting_id": id, "speaker": "Speaker 2" }),
    )
    .await;
    assert_eq!(only_s2["utterances"].as_array().unwrap().len(), 1);

    let templates = client.list_resource_templates(None).await.unwrap();
    assert_eq!(
        templates.resource_templates[0].uri_template,
        "meeting://{id}/transcript.md"
    );
    let uri = format!("meeting://{id}/transcript.md");
    let md = resource_text(&client, &uri).await;
    assert!(md.contains("## Transcript"), "{md}");
    assert!(
        md.contains("Voice 1: We should ship the pricing memo"),
        "{md}"
    );

    let named = ok(
        &client,
        "name_speaker",
        json!({ "meeting_id": id, "speaker_id": "S1", "person": "Ana Example" }),
    )
    .await;
    assert_eq!(named["meeting_id"], id);
    assert_eq!(named["speaker_id"], "S1");
    assert_eq!(named["person_name"], "Ana Example");
    assert_eq!(named["created"], true);
    assert_eq!(named["voiceprint_added"], true);
    // Saved now; the recheck of other speakers is queued (no agent in
    // tests), never computed or applied by the tool.
    assert_eq!(named["learning"]["source_meeting"], id);
    assert!(named["learning"]["job_id"].is_string(), "{named}");
    assert_eq!(named["agent_notified"], false);
    assert!(named.get("retro_candidates").is_none(), "{named}");

    let t = ok(&client, "get_transcript", json!({ "meeting_id": id })).await;
    assert_eq!(t["utterances"][0]["speaker"], "Ana Example");
    assert_eq!(t["utterances"][0]["person_name"], "Ana Example");
    assert!(t["utterances"][0]["person_id"].is_string());
    assert_eq!(t["utterances"][0]["attribution"], "speaker");
    let found = ok(
        &client,
        "search_utterances",
        json!({ "query": "pricing", "person": "Ana Example" }),
    )
    .await;
    assert_eq!(found["results"][0]["speaker_name"], "Ana Example");
    assert!(
        resource_text(&client, &uri)
            .await
            .contains("Ana Example: We should ship")
    );
    let people = ok(&client, "list_people", json!({})).await;
    assert_eq!(named["retention"]["checked"], 1);
    // Every person carries their stored hue, as the CLI shows it.
    for person in people["people"].as_array().unwrap() {
        assert!(
            (1..=7).contains(&person["hue"].as_u64().unwrap()),
            "{person}"
        );
    }
    let actions = ok(
        &client,
        "list_action_items",
        json!({ "owner": "Ana Example", "status": "open", "meeting_id": id }),
    )
    .await;
    assert_eq!(actions["actions"].as_array().unwrap().len(), 1);
    let action = &actions["actions"][0];
    assert_eq!(action["owner"], "Ana Example");
    assert_eq!(action["text"], "Ana Example writes the memo");
    let action_id = action["action_id"].as_str().unwrap();
    let updated = ok(
        &client,
        "update_action_status",
        json!({ "meeting_id": id, "action_id": action_id, "status": "done" }),
    )
    .await;
    assert_eq!(updated["action"]["status"], "done");
    assert_eq!(updated["action"]["status_source"], "user");
    assert!(updated["action"]["status_updated_at"].is_string());
    let open = ok(&client, "list_action_items", json!({ "status": "open" })).await;
    assert!(open["actions"].as_array().unwrap().is_empty());
    let done = ok(
        &client,
        "list_action_items",
        json!({ "query": "Ana", "status": "done" }),
    )
    .await;
    assert_eq!(done["actions"].as_array().unwrap().len(), 1);
    let decisions = ok(
        &client,
        "list_decisions",
        json!({ "topic": "pricing", "meeting_id": id, "since": "2026-10-01" }),
    )
    .await;
    assert_eq!(decisions["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(decisions["decisions"][0]["by"], "Speaker 2");
    let unrelated = ok(&client, "list_decisions", json!({ "topic": "picnic" })).await;
    assert!(unrelated["decisions"].as_array().unwrap().is_empty());
    assert_eq!(people["people"][0]["name"], "Ana Example");

    let tagged = ok(
        &client,
        "tag_meeting",
        json!({ "meeting_id": id, "add": ["decision"] }),
    )
    .await;
    assert_eq!(tagged["tags"], json!(["decision"]));
    let meetings = ok(&client, "search_meetings", json!({ "tag": "decision" })).await;
    assert_eq!(meetings["results"][0]["meeting_id"], id);
    let meeting = ok(&client, "get_meeting", json!({ "meeting_id": id })).await;
    // Renaming: the user's title, findable by search; an empty title is refused.
    let renamed = ok(
        &client,
        "set_meeting_title",
        json!({ "meeting_id": id, "title": "  Synthetic renamed sync " }),
    )
    .await;
    assert_eq!(renamed["meeting_id"], id);
    assert_eq!(renamed["title"], "Synthetic renamed sync");
    assert!(renamed["session_id"].is_null());
    let found = ok(&client, "search_meetings", json!({ "query": "renamed" })).await;
    assert_eq!(found["results"][0]["meeting_id"], id);
    let empty = call(
        &client,
        "set_meeting_title",
        json!({ "meeting_id": id, "title": "  " }),
    )
    .await;
    assert_eq!(empty.is_error, Some(true));
    // The live preview comes from the recording agent only.
    let live = call(&client, "get_live_preview", json!({})).await;
    assert_eq!(live.is_error, Some(true));
    let text = &live.content[0].as_text().unwrap().text;
    assert!(text.starts_with("daemon_unavailable:"), "{text}");
    assert_eq!(meeting["speakers"][0]["name"], "Ana Example");
    assert_eq!(meeting["speakers"][0]["assignment"], "confirmed");
    let person_id = people["people"][0]["id"].as_str().unwrap();
    let photo = broscribe_integrations::account_dir(
        &data_dir,
        broscribe_integrations::IntegrationId::Google,
    )
    .join("photos")
    .join(format!("{person_id}.img"));
    std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
    std::fs::write(&photo, b"synthetic-photo").unwrap();
    let forgotten = ok(
        &client,
        "forget_person",
        json!({ "person": "Ana Example", "confirm": true }),
    )
    .await;
    assert!(forgotten["person_id"].is_string());
    assert_eq!(
        forgotten["photos"],
        json!({ "status": "complete" }),
        "{forgotten}"
    );
    assert!(forgotten.get("photos_error").is_none(), "{forgotten}");
    let remaining = ok(&client, "list_people", json!({})).await;
    assert!(remaining["people"].as_array().unwrap().is_empty());
    assert!(!photo.exists());

    let missing = call(&client, "get_meeting", json!({ "meeting_id": "m-000000" })).await;
    assert_eq!(missing.is_error, Some(true));
    let text = &missing.content[0].as_text().unwrap().text;
    assert!(text.starts_with("not_found:"), "{text}");
    assert_eq!(
        missing.structured_content.unwrap()["error"]["code"],
        "not_found"
    );

    client.cancel().await.unwrap();
}

async fn resource_text(client: &Client, uri: &str) -> String {
    let read = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await
        .unwrap();
    match &read.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => text.clone(),
        other => panic!("expected text, got {other:?}"),
    }
}

#[test]
fn tools_and_resource_over_duplex() {
    let tmp = tempfile::tempdir().unwrap();
    let lib_dir = tmp.path().join("library");
    let data_dir = tmp.path().join("data");
    let id = seed(&lib_dir);

    Library::open_existing(&lib_dir)
        .unwrap()
        .write(|tx| {
            tx.update_meeting(&id, |meeting| {
                meeting.notes_body = Some("Private agenda marker".into());
                Ok(())
            })
        })
        .unwrap();
    let (code, draft) = cli(&deps(&data_dir), &lib_dir, &["follow-up", id.as_str()]);
    assert!(!draft.to_string().contains("Private agenda marker"));
    assert_eq!(code, 0, "{draft}");
    assert_eq!(draft["mail"]["subject"], "Pricing sync");
    assert_eq!(draft["invite"]["duration_minutes"], 30);
    assert_eq!(draft["mail"]["to"], json!([]));
    opt_in(&data_dir);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client_data_dir = data_dir.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                script(client, id, client_data_dir).await;
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(&deps(&data_dir), lib_dir, data_dir.clone(), reader, writer).unwrap();
    client.join().unwrap();
}

#[test]
fn maintenance_mcp_retains_admission_and_rejects_migrating_reads_without_bootstrap() {
    use broscribe_core::maintenance::{Mode, ModeChange};
    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("library");
    let data = tmp.path().join("data");
    let id = seed(&library);
    std::fs::remove_dir_all(library.join(".index")).unwrap();
    let change = ModeChange::acquire(&data).unwrap();
    change.set(Mode::Maintenance).unwrap();
    drop(change);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client_data = data.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                assert!(
                    ModeChange::acquire(&client_data).is_err(),
                    "idle MCP must exclude offline changes"
                );
                assert_eq!(
                    ok(&client, "get_meeting", json!({"meeting_id":id})).await["title"],
                    "Pricing sync"
                );
                let transcript = ok(&client, "get_transcript", json!({"meeting_id":id})).await;
                assert_eq!(
                    transcript["utterances"][0]["text"],
                    "We should ship the pricing memo"
                );
                assert_eq!(
                    ok(
                        &client,
                        "get_template_result",
                        json!({"meeting_id":id,"template_id":"bant"})
                    )
                    .await["template_name"],
                    "Budget check"
                );
                assert!(ok(&client, "list_templates", json!({})).await["templates"].is_array());
                assert!(
                    ok(&client, "export_meeting", json!({"meeting_id":id})).await["content"]
                        .as_str()
                        .unwrap()
                        .contains("pricing memo")
                );
                for (tool, arguments) in [
                    ("search_meetings", json!({})),
                    (
                        "search_utterances",
                        json!({"query":"pricing","mode":"keyword"}),
                    ),
                    ("list_people", json!({})),
                    ("get_person", json!({"person":"synthetic"})),
                    ("speaker_duplicates", json!({"meeting_id":id})),
                    ("list_action_items", json!({})),
                    ("add_action_item", json!({"text":"Book the room"})),
                    ("delete_action_item", json!({"action_id":"ma-0123456789ab"})),
                    ("list_decisions", json!({})),
                    ("search_templates", json!({"query":"budget"})),
                    ("get_live_preview", json!({})),
                    ("enroll_voice", json!({"microphone":true})),
                    ("enroll_voice", json!({"microphone":"not a boolean"})),
                    ("add_words", json!({"words":["multiple\nlines"]})),
                    (
                        "replace_words",
                        json!({"baseline":[],"words":[],"confirm":true}),
                    ),
                    ("preview_import", json!({})),
                    ("forget_person", json!({"person":"synthetic"})),
                    ("forget_voice", json!({"person":"synthetic"})),
                    ("reject_speaker", json!({"meeting_id":id,"speaker_id":"S1"})),
                    (
                        "name_speaker",
                        json!({"meeting_id":id,"speaker_id":"S1","person":"synthetic"}),
                    ),
                    (
                        "set_meeting_title",
                        json!({"meeting_id":id,"title":"changed"}),
                    ),
                    (
                        "update_action_status",
                        json!({"meeting_id":id,"action_id":"synthetic","status":"done"}),
                    ),
                    (
                        "speaker_voice_matches",
                        json!({"meeting_id":id,"speaker_id":"S1"}),
                    ),
                    ("get_diagnostics", json!({})),
                    ("tag_meeting", json!({"meeting_id":id,"add":["changed"]})),
                ] {
                    let result = call(&client, tool, arguments).await;
                    assert_eq!(result.is_error, Some(true), "{tool}");
                    assert_eq!(
                        result.structured_content.unwrap()["error"]["code"],
                        "maintenance",
                        "{tool}"
                    );
                }
                let text = resource_text(&client, &format!("meeting://{id}/transcript.md")).await;
                assert!(text.contains("pricing memo"));
                client.cancel().await.unwrap();
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    opt_in(&data);
    serve_on(&deps(&data), library.clone(), data.clone(), reader, writer).unwrap();
    client.join().unwrap();
    assert!(!library.join(".index").exists());
    assert!(!data.join("models").exists());
    ModeChange::acquire(&data)
        .unwrap()
        .set(Mode::Normal)
        .unwrap();
}

/// `broscribe --json --library <lib> <args…>` in process.
fn cli(deps: &Deps, lib: &Path, args: &[&str]) -> (i32, Value) {
    cli_on(deps, Some(lib), args)
}

fn cli_on(deps: &Deps, lib: Option<&Path>, args: &[&str]) -> (i32, Value) {
    let mut argv: Vec<std::ffi::OsString> = vec!["broscribe".into(), "--json".into()];
    if let Some(lib) = lib {
        argv.push("--library".into());
        argv.push(lib.into());
    }
    argv.extend(args.iter().map(std::ffi::OsString::from));
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = broscribe_cli::run_isolated(argv, deps, &mut out, &mut err);
    (code, serde_json::from_slice(&out).unwrap_or(Value::Null))
}

/// A line corrected with `transcript attribute` shows its person in the CLI
/// transcript (JSON and text), MCP `get_transcript` and the
/// `meeting://…/transcript.md` resource; clearing it restores the speaker.
#[test]
fn corrected_line_reaches_cli_mcp_and_resource() {
    let tmp = tempfile::tempdir().unwrap();
    let lib_dir = tmp.path().join("library");
    let data_dir = tmp.path().join("data");
    let id = seed(&lib_dir);
    let deps = deps(&data_dir);

    let (code, v) = cli(
        &deps,
        &lib_dir,
        &[
            "transcript",
            "attribute",
            id.as_str(),
            "--segment",
            "1",
            "--person",
            "Bea Example",
        ],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["meeting_id"], id.as_str());
    assert_eq!(v["segments"], json!([1]));
    let person_id = v["person_id"].as_str().unwrap().to_owned();

    let (code, t) = cli(&deps, &lib_dir, &["transcript", id.as_str()]);
    assert_eq!(code, 0, "{t}");
    let segs = t["segments"].as_array().unwrap();
    assert_eq!(segs[0]["attribution"], "speaker");
    assert_eq!(segs[0]["person_id"], Value::Null);
    assert_eq!(segs[1]["attribution"], "line");
    assert_eq!(segs[1]["person_id"], person_id.as_str());
    assert_eq!(segs[1]["person_name"], "Bea Example");
    assert_eq!(segs[1]["speaker"], "S2", "the speaker is unchanged");
    assert_eq!(segs[1]["speaker_name"], "Speaker 2");
    let (code, only) = cli(
        &deps,
        &lib_dir,
        &["transcript", id.as_str(), "--speaker", "Bea Example"],
    );
    assert_eq!(code, 0, "{only}");
    assert_eq!(only["segments"].as_array().unwrap().len(), 1);
    let mut argv: Vec<std::ffi::OsString> = vec!["broscribe".into(), "--library".into()];
    argv.push(lib_dir.clone().into());
    argv.extend(["transcript".into(), id.as_str().into()]);
    let mut out = Vec::new();
    assert_eq!(
        broscribe_cli::run_isolated(argv, &deps, &mut out, &mut Vec::new()),
        0
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("] Bea Example: Agreed the roadmap"), "{text}");
    assert!(text.contains("] Voice 1: We should ship"), "{text}");

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let mcp_id = id.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                let id = mcp_id.as_str();
                let t = ok(&client, "get_transcript", json!({ "meeting_id": id })).await;
                let lines = t["utterances"].as_array().unwrap();
                assert_eq!(lines[0]["attribution"], "speaker");
                assert_eq!(lines[1]["attribution"], "line");
                assert_eq!(lines[1]["person_id"], person_id.as_str());
                assert_eq!(lines[1]["person_name"], "Bea Example");
                assert_eq!(lines[1]["speaker_id"], "S2");
                let only = ok(
                    &client,
                    "get_transcript",
                    json!({ "meeting_id": id, "speaker": "bea example" }),
                )
                .await;
                assert_eq!(only["utterances"].as_array().unwrap().len(), 1);
                let by_id = ok(
                    &client,
                    "get_transcript",
                    json!({ "meeting_id": id, "speaker": "S2" }),
                )
                .await;
                assert_eq!(by_id["utterances"].as_array().unwrap().len(), 1);
                let md = resource_text(&client, &format!("meeting://{id}/transcript.md")).await;
                assert!(md.contains("Bea Example: Agreed the roadmap"), "{md}");
                client.cancel().await.unwrap();
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    opt_in(&data_dir);
    serve_on(&deps, lib_dir.clone(), data_dir.clone(), reader, writer).unwrap();
    client.join().unwrap();

    let (code, v) = cli(
        &deps,
        &lib_dir,
        &[
            "transcript",
            "attribute",
            id.as_str(),
            "--segment",
            "1",
            "--clear",
        ],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["person_id"], Value::Null);
    let (_, t) = cli(&deps, &lib_dir, &["transcript", id.as_str()]);
    assert_eq!(t["segments"][1]["attribution"], "speaker");
    assert_eq!(t["segments"][1]["person_name"], Value::Null);
}

/// Renaming a person who appears in a meeting only through a line
/// correction re-renders that meeting's `meeting.md`.
#[test]
fn renaming_an_overlay_only_person_rerenders_meeting_md() {
    let tmp = tempfile::tempdir().unwrap();
    let lib_dir = tmp.path().join("library");
    let id = seed(&lib_dir);
    let deps = deps(&tmp.path().join("data"));
    let attribute = [
        "transcript",
        "attribute",
        id.as_str(),
        "--segment",
        "1",
        "--person",
        "Pia Invented",
    ];
    let (code, v) = cli(&deps, &lib_dir, &attribute);
    assert_eq!(code, 0, "{v}");
    let lib = Library::open_existing(&lib_dir).unwrap();
    let md_path = lib.list_meeting_dirs().unwrap()[0].join(broscribe_core::paths::MEETING_MD);
    let md = std::fs::read_to_string(&md_path).unwrap();
    assert!(md.contains("Pia Invented: Agreed the roadmap"), "{md}");

    let (code, v) = cli(
        &deps,
        &lib_dir,
        &["people", "edit", "Pia Invented", "--name", "Pia Renamed"],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["meetings_rerendered"], 1, "{v}");
    let md = std::fs::read_to_string(&md_path).unwrap();
    assert!(md.contains("Pia Renamed: Agreed the roadmap"), "{md}");
    assert!(!md.contains("Pia Invented"), "{md}");
}

/// A loopback `/v1/embeddings` server answering every request with one
/// small vector per input; returns its base URL and the texts it embedded.
fn embedding_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    embedding_server_gated(None)
}

/// Holds the first embedding request: `arrived` is signalled when it came
/// in, and it is answered once `release` is.
pub(super) struct Gate {
    pub(super) arrived: std::sync::mpsc::Sender<()>,
    pub(super) release: std::sync::mpsc::Receiver<()>,
}

/// [`embedding_server`], its first request held by `gate`.
pub(super) fn embedding_server_gated(
    mut gate: Option<Gate>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = texts.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            let inputs: Vec<String> = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_str().unwrap().to_owned())
                .collect();
            let data: Vec<Value> = (0..inputs.len())
                .map(|i| json!({ "index": i, "embedding": [1.0, 0.5, i as f64 + 1.0] }))
                .collect();
            log.lock().unwrap().extend(inputs);
            if let Some(gate) = gate.take() {
                let _ = gate.arrived.send(());
                let _ = gate.release.recv();
            }
            let reply = json!({ "data": data }).to_string();
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            );
        }
    });
    (base, texts)
}

/// The seeded meeting's two lines as one window (one speaker, no correction).
const MERGED: &str = "We should ship the pricing memo Agreed the roadmap looks good";

/// Semantic search through the loopback embedding server at `base`, with
/// the provider enabled and consented (synthetic settings).
pub(super) fn use_embedding_server(data: &Path, base: String) {
    Config::update(data, |config| {
        config.profile.text_embedding = "openai-embeddings".into();
        config.providers.insert(
            "openai-embeddings".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("fake-embed".into()),
                base_url: Some(base),
            },
        );
        Ok(())
    })
    .unwrap();
}

fn supersede_transcript_during_retention_search(
    root: &Path,
    id: &MeetingId,
) -> (std::path::PathBuf, std::thread::JoinHandle<()>) {
    use broscribe_core::config::Retention;
    use broscribe_core::schema::{Handling, Person, Recording, RecordingState};

    let lib = Library::open_existing(root.join("library")).unwrap();
    let audio = lib.meeting_dir(id).unwrap().join("audio.wav");
    std::fs::write(&audio, b"synthetic").unwrap();
    lib.write(|tx| {
        tx.save_person(&Person::new(lib.new_person_id(), "Pia Invented"))?;
        let mut meeting = tx.load_meeting(id)?;
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: "audio.wav".into(),
            original_path: None,
            sha256: "ab".repeat(32),
            source_sha256: None,
            sources: Vec::new(),
            bytes: 9,
            retention_override: None,
            delete_after: None,
        });
        tx.save_meeting(&meeting)
    })
    .unwrap();
    let data = root.join("data");
    Config::update(&data, |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        Ok(())
    })
    .unwrap();
    let (arrived_tx, arrived) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let (base, _) = embedding_server_gated(Some(Gate {
        arrived: arrived_tx,
        release: release_rx,
    }));
    use_embedding_server(&data, base);
    let id = id.clone();
    let edit = std::thread::spawn(move || {
        arrived
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the committed edit's Search follow-up reached the text model");
        broscribe_core::ops::with_index(&lib, |tx, index| {
            let mut meeting = tx.load_meeting(&id)?;
            meeting.segments[0].text = "A later synthetic transcript.".into();
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        release.send(()).unwrap();
    });
    (audio, edit)
}

#[test]
fn cli_speaker_grouping_retention_skips_a_transcript_changed_during_search() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("library");
    let id = seed(&lib);
    let (audio, edit) = supersede_transcript_during_retention_search(tmp.path(), &id);
    let (code, value) = cli(
        &deps(tmp.path()),
        &lib,
        &["speakers", "merge", id.as_str(), "S1", "S2"],
    );
    edit.join().unwrap();
    assert_eq!(code, 0, "{value}");
    assert_eq!(value["changed"], true, "{value}");
    assert!(
        audio.exists(),
        "grouping deleted audio for a newer transcript"
    );
}

#[test]
fn mcp_speaker_rejection_retention_skips_a_transcript_changed_during_search() {
    with_parity_client(|client, root, id| async move {
        let (audio, edit) = supersede_transcript_during_retention_search(&root, &id);
        let value = ok(
            &client,
            "reject_speaker",
            json!({"meeting_id": id, "speaker_id": "S1", "person": "Pia Invented"}),
        )
        .await;
        edit.join().unwrap();
        assert!(
            audio.exists(),
            "rejection deleted audio for a newer transcript"
        );
        assert_eq!(value["retention"]["deleted"], json!([]), "{value}");
    });
}

/// The seeded meeting with both lines said by S1, semantic search through
/// the fake embedding server, and line 1 corrected to "Pia Invented" (which
/// splits the window). Returns the CLI deps, the data folder, the meeting
/// and the server's log.
fn split_window_library(
    tmp: &Path,
) -> (
    Deps,
    std::path::PathBuf,
    MeetingId,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let lib_dir = tmp.join("library");
    let id = seed(&lib_dir);
    let lib = Library::open_existing(&lib_dir).unwrap();
    let mut m = lib.load_meeting(&id).unwrap();
    m.segments[1].speaker = Some(SpeakerId::new(1).unwrap());
    lib.write(|tx| {
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
    let (base, log) = embedding_server();
    let deps = deps(tmp);
    let data = tmp.join("data");
    use_embedding_server(&data, base);
    let (code, v) = cli(
        &deps,
        &lib_dir,
        &[
            "transcript",
            "attribute",
            id.as_str(),
            "--segment",
            "1",
            "--person",
            "Pia Invented",
        ],
    );
    assert_eq!(code, 0, "{v}");
    let embedded = log.lock().unwrap().clone();
    assert!(
        embedded
            .iter()
            .any(|t| t == "Agreed the roadmap looks good"),
        "the split windows were embedded: {embedded:?}"
    );
    assert!(!embedded.iter().any(|t| t == MERGED), "{embedded:?}");
    (deps, data, id, log)
}

/// Pending windows of `id` under the configured embedder's key, which names
/// its server origin (vectors from another server never mix).
fn pending(lib_dir: &Path, data: &Path, id: &MeetingId) -> usize {
    let config = Config::load(data).unwrap();
    let base = config.providers["openai-embeddings"]
        .base_url
        .clone()
        .unwrap();
    let key = format!(
        "openai-embeddings:fake-embed@{}",
        broscribe_models::llm::http::normalized_origin(&base).unwrap()
    );
    Index::open_readonly(lib_dir)
        .unwrap()
        .pending_windows(&key, Some(id))
        .unwrap()
        .len()
}

/// Forgetting a person removes their line corrections, which merges the
/// windows they split; the CLI embeds the merged window right away.
#[test]
fn cli_forget_embeds_windows_it_merges() {
    let tmp = tempfile::tempdir().unwrap();
    let (deps, data, id, log) = split_window_library(tmp.path());
    let lib_dir = tmp.path().join("library");
    let (code, v) = cli(
        &deps,
        &lib_dir,
        &["people", "forget", "Pia Invented", "--yes"],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["meetings_changed"], json!([id.as_str()]), "{v}");
    assert!(log.lock().unwrap().iter().any(|t| t == MERGED));
    assert_eq!(pending(&lib_dir, &data, &id), 0);
    let (code, found) = cli(
        &deps,
        &lib_dir,
        &[
            "search",
            "roadmap",
            "--mode",
            "semantic",
            "--meeting",
            id.as_str(),
        ],
    );
    assert_eq!(code, 0, "{found}");
    assert_eq!(found["mode"], "semantic", "{found}");
    assert!(!found["results"].as_array().unwrap().is_empty(), "{found}");
}

/// The same through MCP `forget_person`.
#[test]
fn mcp_forget_embeds_windows_it_merges() {
    let tmp = tempfile::tempdir().unwrap();
    let (deps, data, id, log) = split_window_library(tmp.path());
    let lib_dir = tmp.path().join("library");
    opt_in(&data);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                let v = ok(
                    &client,
                    "forget_person",
                    json!({ "person": "Pia Invented", "confirm": true }),
                )
                .await;
                client.cancel().await.unwrap();
                v
            })
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(&deps, lib_dir.clone(), data.clone(), reader, writer).unwrap();
    let v = client.join().unwrap();
    assert!(v.get("vectors_error").is_none(), "{v}");
    assert_eq!(v["meetings_changed"], json!([id.as_str()]), "{v}");
    assert!(log.lock().unwrap().iter().any(|t| t == MERGED));
    assert_eq!(pending(&lib_dir, &data, &id), 0);
}

fn assert_disabled(r: &CallToolResult) {
    assert_eq!(r.is_error, Some(true));
    let text = &r.content[0].as_text().unwrap().text;
    assert!(text.starts_with("mcp_disabled:"), "{text}");
    assert_eq!(
        r.structured_content.as_ref().unwrap()["error"]["code"],
        "mcp_disabled"
    );
}

#[test]
fn disabling_mcp_stops_a_running_server() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let lib_dir = root.join("library");
    // `FakePaths::new(root)` keeps settings in `root/data`.
    let data_dir = root.join("data");
    let (code, state) = cli(&deps(&root), &lib_dir, &["mcp", "status"]);
    assert_eq!(code, 0);
    assert_eq!(state["enabled"], false);
    let id = seed(&lib_dir);

    opt_in(&data_dir);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client_root = root.clone();
    let client_lib = lib_dir.clone();
    let client = std::thread::spawn(move || {
        let deps = deps(&client_root);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                let meeting = json!({ "meeting_id": id.as_str() });
                let uri = format!("meeting://{}/transcript.md", id.as_str());
                ok(&client, "get_meeting", meeting.clone()).await;

                let (code, off) = cli(&deps, &client_lib, &["mcp", "disable"]);
                assert_eq!(code, 0, "{off}");
                assert_eq!(off["enabled"], false);
                assert_eq!(off["agents"], json!([]));
                assert!(chrono::DateTime::parse_from_rfc3339(off["at"].as_str().unwrap()).is_ok());
                assert_disabled(&call(&client, "get_meeting", meeting.clone()).await);
                for (tool, input) in [
                    ("enroll_voice", json!({"microphone":true})),
                    ("enroll_voice", json!({"microphone":"not a boolean"})),
                    ("add_words", json!({"words":["multiple\nlines"]})),
                    ("preview_import", json!({})),
                ] {
                    assert_disabled(&call(&client, tool, input).await);
                }
                assert_disabled(
                    &call(&client, "search_utterances", json!({ "query": "pricing" })).await,
                );
                assert_disabled(&call(&client, "list_people", json!({})).await);
                assert_disabled(
                    &call(
                        &client,
                        "speaker_voice_matches",
                        json!({ "meeting_id": id.as_str(), "speaker_id": "S1" }),
                    )
                    .await,
                );
                assert_disabled(
                    &call(
                        &client,
                        "speaker_duplicates",
                        json!({ "meeting_id": id.as_str() }),
                    )
                    .await,
                );
                assert_disabled(&call(&client, "list_templates", json!({})).await);
                assert_disabled(
                    &call(&client, "search_templates", json!({ "query": "memo" })).await,
                );
                assert_disabled(
                    &call(
                        &client,
                        "get_template_result",
                        json!({ "meeting_id": id.as_str(), "template_id": "bant" }),
                    )
                    .await,
                );
                assert_disabled(&call(&client, "export_meeting", meeting.clone()).await);
                assert_disabled(
                    &call(
                        &client,
                        "tag_meeting",
                        json!({ "meeting_id": id.as_str(), "add": ["x"] }),
                    )
                    .await,
                );
                let refused = client
                    .read_resource(ReadResourceRequestParams::new(uri.clone()))
                    .await
                    .unwrap_err();
                assert!(
                    format!("{refused:?}").contains("mcp_disabled"),
                    "{refused:?}"
                );
                let (_, status) = cli(&deps, &client_lib, &["mcp", "status"]);
                assert_eq!(status["enabled"], false);

                let (code, on) = cli(&deps, &client_lib, &["mcp", "enable"]);
                assert_eq!(code, 0, "{on}");
                assert_eq!(on["enabled"], true);
                let back = ok(&client, "get_meeting", meeting).await;
                assert_eq!(
                    back["tags"],
                    json!(["decision"]),
                    "the refused tag was not applied"
                );
                assert!(resource_text(&client, &uri).await.contains("## Transcript"));
                client.cancel().await.unwrap();
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    let server_deps = deps(&root);
    serve_on(
        &server_deps,
        lib_dir.clone(),
        data_dir.clone(),
        reader,
        writer,
    )
    .unwrap();
    client.join().unwrap();

    // Disabled: refused at startup, before the library is opened.
    let (code, _) = cli(&server_deps, &lib_dir, &["mcp", "disable"]);
    assert_eq!(code, 0);
    let (server_io, _client_io) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(server_io);
    let refused = serve_on(
        &server_deps,
        root.join("no-library"),
        data_dir,
        reader,
        writer,
    )
    .unwrap_err();
    assert_eq!(refused.code(), "mcp_disabled");
    let (code, v) = cli(&server_deps, &lib_dir, &["mcp"]);
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "mcp_disabled");
}

/// A client speaking raw JSON-RPC (newline-delimited) to the server, so a
/// test controls request IDs, progress tokens and cancellations exactly.
struct RawClient {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    /// Every message the server sent, in order.
    seen: Vec<Value>,
}

impl RawClient {
    async fn connect(io: tokio::io::DuplexStream) -> Self {
        use tokio::io::AsyncBufReadExt;
        let (reader, writer) = tokio::io::split(io);
        let mut client = Self {
            writer,
            lines: tokio::io::BufReader::new(reader).lines(),
            seen: Vec::new(),
        };
        client
            .send(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "synthetic-client", "version": "0.0.0" },
                },
            }))
            .await;
        assert!(client.answer(0).await.get("result").is_some());
        client
            .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        client
    }

    async fn send(&mut self, message: Value) {
        use tokio::io::AsyncWriteExt;
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    /// `tools/call` with request `id`, asking for progress under `token`.
    async fn call(&mut self, id: i64, tool: &str, arguments: Value, token: Option<&str>) {
        let mut params = json!({ "name": tool, "arguments": arguments });
        if let Some(token) = token {
            params["_meta"] = json!({ "progressToken": token });
        }
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params }))
            .await;
    }

    async fn cancel(&mut self, id: i64) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "synthetic cancellation" },
        }))
        .await;
    }

    /// Reads messages until the answer to request `id`.
    async fn answer(&mut self, id: i64) -> Value {
        self.until(|m| m["id"] == id && m.get("method").is_none())
            .await
    }

    /// Reads messages until one `wanted` accepts, and returns it.
    async fn until(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let line =
                tokio::time::timeout(std::time::Duration::from_secs(30), self.lines.next_line())
                    .await
                    .expect("the server answers in time")
                    .unwrap()
                    .expect("the server is still connected");
            let message: Value = serde_json::from_str(&line).unwrap();
            self.seen.push(message.clone());
            if wanted(&message) {
                return message;
            }
        }
    }

    /// `(progress, message)` of every progress notification for `token`.
    fn progress(&self, token: &str) -> Vec<(f64, String)> {
        self.seen
            .iter()
            .filter(|m| m["method"] == "notifications/progress")
            .filter(|m| m["params"]["progressToken"] == token)
            .map(|m| {
                assert_eq!(m["params"]["total"], json!(2.0), "{m}");
                (
                    m["params"]["progress"].as_f64().unwrap(),
                    m["params"]["message"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }
}

/// The structured result of a successful `tools/call` answer.
fn structured(answer: &Value) -> &Value {
    assert_ne!(answer["result"]["isError"], json!(true), "{answer}");
    &answer["result"]["structuredContent"]
}

/// A semantic search waiting on its text model (a held loopback embedding
/// request) neither delays later requests nor answers after the client
/// cancelled it: the keyword search after it is answered at once with its
/// own progress phases, the cancelled request stops at its first phase and
/// is never answered (not even once its embedding finishes), and neither a
/// later request on this connection nor another client's is affected by the
/// cancellation (or by a stale one for a request already answered).
#[test]
fn progress_and_cancellation_follow_each_request() {
    let tmp = tempfile::tempdir().unwrap();
    let lib_dir = tmp.path().join("library");
    let data_dir = tmp.path().join("data");
    let id = seed(&lib_dir);
    let (arrived_tx, arrived) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let (base, embedded) = embedding_server_gated(Some(Gate {
        arrived: arrived_tx,
        release: release_rx,
    }));
    use_embedding_server(&data_dir, base);

    // A second client on the same library, started once the first one has
    // cancelled its request.
    let (go, go_rx) = std::sync::mpsc::channel::<()>();
    let (other_io, other_client_io) = tokio::io::duplex(64 * 1024);
    let other_id = id.clone();
    let other = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(other_client_io).await.unwrap();
                go_rx
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .expect("the first client cancelled its request");
                let t = ok(
                    &client,
                    "get_transcript",
                    json!({ "meeting_id": other_id.as_str() }),
                )
                .await;
                client.cancel().await.unwrap();
                t
            })
    });
    let other_lib = lib_dir.clone();
    opt_in(&data_dir);
    let other_data = data_dir.clone();
    let other_server = std::thread::spawn(move || {
        let (reader, writer) = tokio::io::split(other_io);
        serve_on(
            &deps(&other_data),
            other_lib,
            other_data.clone(),
            reader,
            writer,
        )
    });

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let meeting = id.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let mut c = RawClient::connect(client_io).await;
                let meeting = json!({ "meeting_id": meeting.as_str() });
                c.call(
                    1,
                    "search_utterances",
                    json!({ "query": "roadmap", "mode": "semantic" }),
                    Some("slow"),
                )
                .await;
                arrived
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("the semantic search reached the text model");

                // Not queued behind the held search.
                c.call(
                    2,
                    "search_utterances",
                    json!({ "query": "pricing", "mode": "keyword" }),
                    Some("fast"),
                )
                .await;
                let fast = c.answer(2).await;
                assert_eq!(structured(&fast)["mode"], "keyword");
                assert_eq!(structured(&fast)["results"].as_array().unwrap().len(), 1);
                assert_eq!(
                    c.progress("fast"),
                    [
                        (0.0, "preparing the query".to_owned()),
                        (1.0, "reading the index".to_owned()),
                    ]
                );

                c.cancel(1).await;
                c.call(3, "get_meeting", meeting.clone(), None).await;
                assert_eq!(
                    structured(&c.answer(3).await)["meeting_id"],
                    meeting["meeting_id"]
                );
                go.send(()).unwrap();
                // A stale cancellation of an answered request changes nothing.
                c.cancel(2).await;
                c.call(4, "get_transcript", meeting.clone(), Some("after"))
                    .await;
                let lines = c.answer(4).await;
                assert_eq!(
                    structured(&lines)["utterances"].as_array().unwrap().len(),
                    2
                );

                // The held embedding finishes; the cancelled search stays
                // unanswered and never reads the index.
                release.send(()).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                c.call(5, "list_people", json!({}), None).await;
                c.answer(5).await;
                assert!(
                    !c.seen
                        .iter()
                        .any(|m| m["id"] == 1 && m.get("method").is_none()),
                    "a cancelled request is never answered: {:?}",
                    c.seen
                );
                assert_eq!(
                    c.progress("slow"),
                    [(0.0, "preparing the query".to_owned())]
                );
                assert!(
                    c.progress("after").is_empty(),
                    "get_transcript has no phases"
                );
            })
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(&deps(&data_dir), lib_dir, data_dir.clone(), reader, writer).unwrap();
    client.join().unwrap();

    let other = other.join().unwrap();
    assert_eq!(other["utterances"].as_array().unwrap().len(), 2);
    other_server.join().unwrap().unwrap();
    assert_eq!(
        *embedded.lock().unwrap(),
        ["roadmap"],
        "only the cancelled search embedded its query"
    );
}

/// `search_utterances` arguments for one page of `roadmap`.
fn roadmap_page(mode: Option<&str>, cursor: Option<&str>) -> Value {
    let mut args = json!({ "query": "roadmap", "page_size": 1 });
    if let Some(mode) = mode {
        args["mode"] = mode.into();
    }
    if let Some(cursor) = cursor {
        args["cursor"] = cursor.into();
    }
    args
}

/// A continued semantic or hybrid page keeps the mode its cursor was issued
/// for: naming that mode, or none, continues with the kept query vector
/// (the query is not embedded again); naming the other mode is
/// `cursor_mismatch`, never a page silently ranked in the cursor's mode.
#[test]
fn continued_search_pages_keep_their_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let lib_dir = tmp.path().join("library");
    let data_dir = tmp.path().join("data");
    seed(&lib_dir);
    let (base, embedded) = embedding_server();
    use_embedding_server(&data_dir, base);
    let deps = deps(tmp.path());
    let (code, rebuilt) = cli(&deps, &lib_dir, &["index", "rebuild"]);
    assert_eq!(code, 0, "{rebuilt}");
    assert!(rebuilt["vectors_error"].is_null(), "{rebuilt}");

    opt_in(&data_dir);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                for (mode, other) in [("semantic", "hybrid"), ("hybrid", "semantic")] {
                    let first =
                        ok(&client, "search_utterances", roadmap_page(Some(mode), None)).await;
                    assert_eq!(first["mode"], mode, "{first}");
                    assert_eq!(first["results"].as_array().unwrap().len(), 1, "{first}");
                    let cursor = first["next_cursor"]
                        .as_str()
                        .expect("two windows: a next page")
                        .to_owned();

                    let refused = call(
                        &client,
                        "search_utterances",
                        roadmap_page(Some(other), Some(&cursor)),
                    )
                    .await;
                    assert_eq!(refused.is_error, Some(true), "{mode} → {other}");
                    assert_eq!(
                        refused.structured_content.unwrap()["error"]["code"],
                        "cursor_mismatch",
                        "{mode} → {other}"
                    );

                    let same = ok(
                        &client,
                        "search_utterances",
                        roadmap_page(Some(mode), Some(&cursor)),
                    )
                    .await;
                    let omitted = ok(
                        &client,
                        "search_utterances",
                        roadmap_page(None, Some(&cursor)),
                    )
                    .await;
                    assert_eq!(same["mode"], mode, "{same}");
                    assert_eq!(omitted["mode"], mode, "{omitted}");
                    assert_eq!(same["results"], omitted["results"]);
                    assert_eq!(same["results"].as_array().unwrap().len(), 1, "{same}");
                    assert_ne!(same["results"], first["results"]);
                }
                client.cancel().await.unwrap();
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(&deps, lib_dir, data_dir, reader, writer).unwrap();
    client.join().unwrap();
    assert_eq!(
        embedded
            .lock()
            .unwrap()
            .iter()
            .filter(|t| *t == "roadmap")
            .count(),
        2,
        "each first page embedded the query once; its continuations reused that vector"
    );
}

/// A cancellation after the write committed stops nothing that follows it:
/// the forget's search-vector follow-up (which starts only after the
/// commit) is held at the embedding server while the client cancels and a
/// later request proves the cancellation was handled; once released, the
/// window the forget merged is still embedded and the person stays
/// forgotten.
#[test]
fn a_write_cancelled_after_its_commit_still_runs_its_follow_ups() {
    let tmp = tempfile::tempdir().unwrap();
    let (deps, data, id, _) = split_window_library(tmp.path());
    let lib_dir = tmp.path().join("library");
    let (arrived_tx, arrived) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let (base, embedded) = embedding_server_gated(Some(Gate {
        arrived: arrived_tx,
        release: release_rx,
    }));
    use_embedding_server(&data, base);
    assert_ne!(pending(&lib_dir, &data, &id), 0);

    opt_in(&data);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let meeting = id.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let mut c = RawClient::connect(client_io).await;
                c.call(
                    1,
                    "forget_person",
                    json!({ "person": "Pia Invented", "confirm": true }),
                    None,
                )
                .await;
                arrived
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .expect("the committed forget's follow-up reached the text model");
                c.cancel(1).await;
                c.call(
                    2,
                    "get_meeting",
                    json!({ "meeting_id": meeting.as_str() }),
                    None,
                )
                .await;
                structured(&c.answer(2).await);
                release.send(()).unwrap();
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(&deps, lib_dir.clone(), data.clone(), reader, writer).unwrap();
    client.join().unwrap();

    assert!(embedded.lock().unwrap().iter().any(|t| t == MERGED));
    assert_eq!(pending(&lib_dir, &data, &id), 0);
    let (code, person) = cli(&deps, &lib_dir, &["people", "show", "Pia Invented"]);
    assert_ne!(code, 0, "{person}");
    assert_eq!(person["error"]["code"], "not_found", "{person}");
}

/// Undoing a name given while recording updates Search and applies
/// retention, like `speakers undo-live-name`, and takes IDs as the CLI does.
#[test]
fn mcp_undo_live_name_refreshes_search_and_applies_retention() {
    use broscribe_core::config::Retention;
    use broscribe_core::live_identity::LivePromotion;
    use broscribe_core::schema::{Assignment, Handling, Person, Recording, RecordingState};
    let tmp = tempfile::tempdir().unwrap();
    let lib_dir = tmp.path().join("library");
    let data = tmp.path().join("data");
    let id = seed(&lib_dir);
    let lib = Library::open_existing(&lib_dir).unwrap();
    let audio = lib.meeting_dir(&id).unwrap().join("audio.wav");
    std::fs::write(&audio, b"synthetic").unwrap();
    broscribe_core::ledger::Store::library(lib.root())
        .record(
            &broscribe_core::ledger::Owner::Meeting(id.clone()),
            &audio,
            broscribe_core::ledger::Kind::Recording,
        )
        .unwrap();
    let person = Person::new(lib.new_person_id(), "Pia Invented");
    broscribe_core::ops::with_index(&lib, |tx, index| {
        tx.save_person(&person)?;
        let mut meeting = tx.load_meeting(&id)?;
        let speaker = &mut meeting.speakers[0];
        speaker.assignment = Assignment::Confirmed;
        speaker.person_id = Some(person.id.clone());
        speaker.live_promotion = Some(LivePromotion {
            person_id: person.id.clone(),
            decision_ids: vec![1, 2],
            line_count: 2,
            required_lines: 2,
            at: broscribe_core::schema::now(),
        });
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: "audio.wav".into(),
            original_path: None,
            sha256: broscribe_core::schema::sha256_hex(b"synthetic"),
            source_sha256: None,
            sources: Vec::new(),
            bytes: 9,
            retention_override: None,
            delete_after: None,
        });
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let (base, _) = embedding_server();
    use_embedding_server(&data, base);
    Config::update(&data, |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        Ok(())
    })
    .unwrap();
    assert_ne!(pending(&lib_dir, &data, &id), 0);

    opt_in(&data);
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let meeting = id.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                let undone = ok(
                    &client,
                    "undo_live_speaker_name",
                    json!({ "meeting_id": format!(" {meeting} "), "speaker_id": "s1" }),
                )
                .await;
                client.cancel().await.unwrap();
                undone
            })
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(
        &deps(tmp.path()),
        lib_dir.clone(),
        data.clone(),
        reader,
        writer,
    )
    .unwrap();
    let undone = client.join().unwrap();

    assert_eq!(undone["speaker_id"], "S1", "{undone}");
    assert_eq!(
        undone["retention"]["deleted"][0]["meeting_id"],
        id.as_str(),
        "{undone}"
    );
    assert!(!audio.exists());
    assert_eq!(pending(&lib_dir, &data, &id), 0, "{undone}");
}

fn with_parity_client<F, Fut>(test: F)
where
    F: FnOnce(Client, std::path::PathBuf, MeetingId) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    with_parity_deps(deps, test);
}

fn with_parity_deps<F, Fut>(deps: fn(&Path) -> Deps, test: F)
where
    F: FnOnce(Client, std::path::PathBuf, MeetingId) -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let data = root.join("data");
    let library = root.join("library");
    let id = seed(&library);
    opt_in(&data);

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let client_root = root.clone();
    let client = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let client = ().serve(client_io).await.unwrap();
                test(client, client_root, id).await;
            });
    });
    let (reader, writer) = tokio::io::split(server_io);
    serve_on(&deps(&root), library, data, reader, writer).unwrap();
    client.join().unwrap();
}

/// Naming reads no recording: the queue's voice job checks the file, and
/// fails when it was replaced.
#[test]
fn mcp_naming_leaves_the_recording_to_the_queue() {
    use broscribe_core::schema::{Handling, Recording, RecordingState};
    with_parity_client(|client, root, id| async move {
        let audio = root.join("Private client call.wav");
        std::fs::write(&audio, b"another recording").unwrap();
        let lib = Library::open(root.join("library")).unwrap();
        lib.write(|tx| {
            tx.update_meeting(&id, |meeting| {
                meeting.recording = Some(Recording {
                    state: RecordingState::Available,
                    handling: Handling::Reference,
                    path: audio,
                    original_path: None,
                    sha256: "ab".repeat(32),
                    source_sha256: None,
                    sources: Vec::new(),
                    bytes: 0,
                    retention_override: None,
                    delete_after: None,
                });
                Ok(())
            })
        })
        .unwrap();
        let speaker = json!({"meeting_id": id, "speaker_id": "S1", "person": "Ana Example"});
        let named = ok(&client, "name_speaker", speaker).await;
        assert_eq!(named["person_name"], "Ana Example");
        assert_eq!(named["samples_pending"], true, "{named}");
        assert!(named["confirm_job_id"].is_string(), "{named}");
        assert!(!named.to_string().contains("Private client"), "{named}");
        client.cancel().await.unwrap();
    });
}

/// A running desktop app of the data folder `data` that answers every request.
fn running_app(data: &Path) -> Box<dyn broscribe_platform::HandoffListener> {
    use broscribe_platform::shell::{HandoffRequest, handoff_channel, next_handoff_blocking};
    let (send, mut requests) = handoff_channel();
    let listener = broscribe_platform_native::NativePlatform::instance_channel(data)
        .listen(send)
        .unwrap();
    std::thread::spawn(move || {
        while let Some(handoff) = next_handoff_blocking(&mut requests) {
            let reply = match handoff.request {
                HandoffRequest::NotificationStatus => "not_determined",
                HandoffRequest::AccessibilityStatus => "denied",
                _ => "done",
            };
            handoff.reply(reply);
        }
    });
    listener
}

async fn same_cli(
    client: &Client,
    root: &Path,
    tool: &str,
    input: Value,
    command: &[&str],
) -> Value {
    same_cli_on(client, &deps(root), tool, input, command).await
}

async fn same_cli_on(
    client: &Client,
    deps: &Deps,
    tool: &str,
    input: Value,
    command: &[&str],
) -> Value {
    let expected = cli_on(deps, None, command).1;
    assert!(!expected.is_null(), "{command:?}");
    let reply = call(client, tool, input).await;
    let answer = reply
        .structured_content
        .unwrap_or_else(|| panic!("{tool}: {:?}", reply.content));
    assert_eq!(
        reply.is_error == Some(true),
        expected.get("error").is_some(),
        "{tool}: {answer}"
    );
    assert_eq!(answer, expected, "{tool} / {command:?}");
    answer
}

fn permission_commands() -> [(&'static str, Value, &'static [&'static str], Value); 2] {
    [
        (
            "get_app_permissions",
            json!({}),
            &["app", "permissions"],
            json!({"notifications":"not_determined","accessibility":"denied"}),
        ),
        (
            "request_app_permission",
            json!({"permission":"accessibility"}),
            &["app", "permissions", "--request", "accessibility"],
            json!({"requested":"accessibility"}),
        ),
    ]
}

#[test]
fn mcp_permission_commands_give_the_running_apps_answers_like_the_cli() {
    with_parity_client(|client, root, _| async move {
        let _app = running_app(&root.join("data"));
        for (tool, input, command, wanted) in permission_commands() {
            let answer = same_cli(&client, &root, tool, input, command).await;
            assert_eq!(answer, wanted, "{tool}");
        }
        client.cancel().await.unwrap();
    });
}

/// Nothing claims that a permission was read or requested.
#[test]
fn mcp_permission_commands_fail_like_the_cli_when_no_app_is_running() {
    fn impatient(root: &Path) -> Deps {
        let mut deps = deps(root);
        deps.agents.handoff_timeout = std::time::Duration::from_secs(1);
        deps
    }
    with_parity_deps(impatient, |client, root, _| async move {
        for (tool, input, command, _) in permission_commands() {
            let answer = same_cli_on(&client, &impatient(&root), tool, input, command).await;
            assert_eq!(answer["error"]["code"], "io", "{tool}: {answer}");
        }
        client.cancel().await.unwrap();
    });
}

/// One second of sound for the two asked: the check ends at its deadline and
/// reports what it heard.
#[test]
fn mcp_microphone_check_reports_too_little_sound_like_the_cli() {
    fn short(root: &Path) -> Deps {
        let mut deps = deps(root);
        deps.mic = Box::new(FakeMicCapture::new(16_000));
        deps
    }
    with_parity_deps(short, |client, root, _| async move {
        // Side by side: each waits four seconds.
        let cli = std::thread::spawn(move || cli_on(&short(&root), None, &["setup", "mic-test"]));
        let answer = ok(&client, "check_microphone", json!({})).await;
        assert_eq!(answer["status"], "good_level", "{answer}");
        assert_eq!(cli.join().unwrap(), (0, answer));
        client.cancel().await.unwrap();
    });
}

#[test]
fn dictation_status_requires_opt_in_and_reports_an_unavailable_daemon() {
    use broscribe_core::config::{McpToolsConfig, McpToolsPreset};

    with_parity_client(|client, root, _| async move {
        let name = "get_dictation_status";
        let select = |tools| {
            Config::update(&root.join("data"), |config| {
                config.mcp.tools = Some(tools);
                Ok(())
            })
            .unwrap();
        };
        let tools = client.list_all_tools().await.unwrap();
        let dictation_tools: Vec<_> = tools
            .iter()
            .filter(|t| t.name.contains("dictat"))
            .map(|t| t.name.as_ref())
            .collect();
        assert_eq!(dictation_tools, vec![name]);
        let hints = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap()
            .annotations
            .as_ref()
            .unwrap();
        assert_eq!(hints.read_only_hint, Some(true));
        assert_eq!(hints.destructive_hint, Some(false));
        assert_eq!(hints.idempotent_hint, Some(true));
        assert_eq!(hints.open_world_hint, Some(false));

        select(McpToolsConfig::Preset(McpToolsPreset::Basic));
        let basic = client.list_all_tools().await.unwrap();
        assert_eq!(basic.len(), 12);
        assert!(!basic.iter().any(|t| t.name == name));
        let refused = client
            .call_tool(CallToolRequestParams::new(name))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("tool_not_enabled"),
            "{refused}"
        );

        select(McpToolsConfig::List(vec![name.into()]));
        let error = same_cli(&client, &root, name, json!({}), &["dictate", "status"]).await;
        assert_eq!(error["error"]["code"], "daemon_unavailable");
    });
}

#[test]
fn read_preset_returns_only_live_dictation_metadata() {
    use broscribe_core::config::{McpToolsConfig, McpToolsPreset};
    use broscribe_ipc::{Call, Request, Response};
    use broscribe_platform_native::ipc::Listener;

    with_parity_client(|client, root, _| async move {
        let data = root.join("data");
        Config::update(&data, |config| {
            config.mcp.tools = Some(McpToolsConfig::Preset(McpToolsPreset::Read));
            config.dictation.toggle_enabled = false;
            config.dictation.keep_audio =
                broscribe_core::dictation_config::DictationAudioRetention::Days3;
            config.dictation.ai_prompt = Some("private prompt".into());
            Ok(())
        })
        .unwrap();
        let name = "get_dictation_status";
        assert!(
            client
                .list_all_tools()
                .await
                .unwrap()
                .iter()
                .any(|t| t.name == name)
        );
        let store = broscribe_core::dictation::DictationStore::new(&data);
        let now = broscribe_core::schema::now();
        store
            .append(
                broscribe_core::dictation::DictationEntry {
                    schema_version: broscribe_core::dictation::DictationEntry::SCHEMA_VERSION,
                    id: broscribe_core::dictation::DictationId::generate(),
                    created_at: now,
                    target_app: Some("Private Mail".into()),
                    text: "private dictated text".into(),
                    original_text: Some("private original text".into()),
                    source_language: Some("pt-BR".into()),
                    target_language: Some("en".into()),
                    ai_rewritten: false,
                    audio_file: None,
                    audio_expires_at: None,
                    outcome: broscribe_core::dictation::DictationDeliveryRecord::Pasted,
                },
                Some(b"private wav bytes"),
                now,
            )
            .unwrap();

        let mut listener = Listener::bind(&data).unwrap();
        let metrics =
            json!({"started": 7, "completed": 5, "cancelled": 1, "failed": 0, "preempted": 0});
        let daemon = async {
            for turn in 0..3 {
                let connection = listener.accept().await.unwrap();
                let (mut read, mut write) = connection.into_split();
                let request = Request::parse(&read.read_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.call, Call::DictationStatus);
                let outcome = if turn < 2 {
                    Ok(json!({
                        "state": "recording", "worker": "ready", "metrics": metrics,
                        "dictation_id": "d-0123456789abcdef", "last_issue": "private diagnostic",
                        "text": "private transcript", "audio": "private audio",
                    }))
                } else {
                    Err(broscribe_ipc::IpcError::new(
                        "dictation_busy",
                        "private daemon error detail",
                    ))
                };
                write
                    .write_line(
                        Response {
                            id: request.id,
                            outcome,
                        }
                        .to_line()
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
        };
        let (valid_result, corrupt_result, error_result) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let client_calls = async {
                    let valid = call(&client, name, json!({})).await;
                    std::fs::write(
                        data.join("dictation/recents.json"),
                        br#"[{"text":"private corrupt history"}]"#,
                    )
                    .unwrap();
                    let corrupt = call(&client, name, json!({})).await;
                    let error = call(&client, name, json!({})).await;
                    (valid, corrupt, error)
                };
                tokio::join!(daemon, client_calls).1
            })
            .await
            .unwrap();
        assert_ne!(valid_result.is_error, Some(true));
        assert!(
            !serde_json::to_string(&valid_result)
                .unwrap()
                .contains("private")
        );
        assert_eq!(
            valid_result.structured_content.unwrap(),
            json!({
                "state": "recording", "worker": "ready", "metrics": metrics,
                "shortcuts": {"hold_enabled": true, "toggle_enabled": false, "ai_enabled": false},
                "recents_count": 1,
            })
        );
        assert_ne!(corrupt_result.is_error, Some(true));
        assert!(
            !serde_json::to_string(&corrupt_result)
                .unwrap()
                .contains("private")
        );
        assert_eq!(
            corrupt_result.structured_content.unwrap()["recents_count"],
            Value::Null
        );
        assert_eq!(error_result.is_error, Some(true));
        assert!(
            !serde_json::to_string(&error_result)
                .unwrap()
                .contains("private")
        );
        assert_eq!(
            error_result.structured_content.unwrap()["error"]["code"],
            "dictation_busy"
        );
    });
}

#[test]
fn mcp_command_reads_use_cli_rows_and_error_codes() {
    with_parity_client(|client, root, id| async move {
        let id = id.as_str();
        let me = json!({"meeting_id":id});
        let person = json!({"person":"Nobody Invented"});
        let empty = || json!({});
        let cases: &[(&str, Value, &[&str])] = &[
            (
                "preview_identity_reresolution",
                empty(),
                &["identity", "re-resolve", "--dry-run"],
            ),
            ("get_recording_status", empty(), &["record", "status"]),
            ("get_daemon_status", empty(), &["daemon", "status"]),
            ("list_recording_prompts", empty(), &["record", "prompts"]),
            ("get_queue_status", empty(), &["queue", "status"]),
            ("get_identity_status", empty(), &["identity", "status"]),
            (
                "list_live_speaker_reviews",
                me.clone(),
                &["speakers", "live-review", "--meeting", id],
            ),
            (
                "get_speaker_samples",
                json!({"meeting_id":id,"speaker_id":"S1"}),
                &["speakers", "samples", id, "S1"],
            ),
            (
                "list_person_samples",
                person,
                &["people", "samples", "Nobody Invented"],
            ),
            ("get_library_filters", empty(), &["library", "filters"]),
            ("check_library", empty(), &["library", "check"]),
            (
                "get_meeting_timeline",
                me.clone(),
                &["meeting", "timeline", id],
            ),
            (
                "list_meeting_review_notes",
                me.clone(),
                &["meeting", "review-notes", id],
            ),
            ("show_meeting_record", me, &["show", id]),
            ("get_about", empty(), &["app", "about"]),
            ("get_version", empty(), &["version"]),
            (
                "get_maintenance_status",
                empty(),
                &["maintenance", "status"],
            ),
            ("get_detection_status", empty(), &["detect", "status"]),
            (
                "list_upcoming_calendar_events",
                json!({"limit": 2}),
                &["calendar", "upcoming", "--limit", "2"],
            ),
            ("list_audio_devices", empty(), &["audio", "devices"]),
            ("get_microphone_pin", empty(), &["audio", "pin-status"]),
            (
                "get_audio_check_status",
                empty(),
                &["audio", "check-status"],
            ),
            ("list_models", empty(), &["models", "list"]),
            ("check_models", empty(), &["models", "doctor"]),
            (
                "get_voice_enrollment_status",
                empty(),
                &["setup", "voice-status"],
            ),
            ("get_setup_status", empty(), &["setup", "--non-interactive"]),
            (
                "get_voice_passage",
                json!({"language":"en"}),
                &["setup", "voice", "--show-passage", "--lang", "en"],
            ),
            ("list_providers", empty(), &["providers", "list"]),
            (
                "list_provider_models",
                json!({"id":"synthetic-missing"}),
                &["providers", "models", "synthetic-missing"],
            ),
            (
                "get_summary_instructions",
                empty(),
                &["enrich", "instructions", "show"],
            ),
            (
                "get_template_definition",
                json!({"template_id":"bant"}),
                &["templates", "show", "bant"],
            ),
            (
                "get_calendar_status",
                json!({"integration":"google"}),
                &["integrations", "status", "google"],
            ),
            (
                "list_calendar_accounts",
                json!({"integration":"microsoft-graph"}),
                &["integrations", "accounts", "microsoft-graph"],
            ),
            (
                "list_calendars",
                json!({"integration":"microsoft-graph"}),
                &["integrations", "calendars", "microsoft-graph"],
            ),
            (
                "get_calendar_login_attempt",
                json!({"integration":"google","attempt":"synthetic"}),
                &[
                    "integrations",
                    "login-attempt",
                    "google",
                    "--attempt",
                    "synthetic",
                ],
            ),
            (
                "search_directory",
                json!({"query":"Nobody Invented"}),
                &["people", "lookup", "Nobody Invented"],
            ),
            ("get_agent_tools_status", empty(), &["agents", "status"]),
            ("get_mcp_status", empty(), &["mcp", "status"]),
            (
                "get_app_setting",
                json!({"setting":"live_identity"}),
                &["app", "live-identity", "status"],
            ),
            ("get_text_size", empty(), &["settings", "text-size"]),
            ("get_app_language", empty(), &["settings", "app-language"]),
            ("get_theme", empty(), &["settings", "theme"]),
            (
                "get_speaker_grouping",
                empty(),
                &["settings", "speaker-grouping"],
            ),
            (
                "get_default_language",
                empty(),
                &["settings", "default-language"],
            ),
            (
                "get_preferred_languages",
                empty(),
                &["settings", "preferred-languages"],
            ),
            ("get_word_list", empty(), &["settings", "word-list"]),
            ("get_window_settings", empty(), &["settings", "window"]),
            (
                "get_import_handling",
                empty(),
                &["settings", "import-handling"],
            ),
            (
                "get_consent_reminder",
                empty(),
                &["settings", "consent-reminder"],
            ),
            (
                "get_automatic_summaries",
                empty(),
                &["settings", "automatic-summaries"],
            ),
            (
                "get_notification_settings",
                empty(),
                &["settings", "notifications"],
            ),
            ("get_calendar_settings", empty(), &["settings", "calendar"]),
            (
                "search_people",
                json!({"query":"Nobody Invented"}),
                &["people", "list", "Nobody Invented"],
            ),
            (
                "list_library_meetings",
                json!({"query":"roadmap","include_transcripts":true}),
                &["meetings", "roadmap", "--include-transcripts"],
            ),
            ("poll_daemon_events", empty(), &["daemon", "watch"]),
        ];
        for (tool, input, command) in cases {
            same_cli(&client, &root, tool, input.clone(), command).await;
        }

        let missing = root.join("missing.wav");
        same_cli(
            &client,
            &root,
            "preview_import",
            json!({"path":missing}),
            &["import", "--dry-run", missing.to_str().unwrap()],
        )
        .await;
        same_cli(
            &client,
            &root,
            "preview_index_repair",
            empty(),
            &["library", "repair", "--only", "index", "--dry-run"],
        )
        .await;
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_commands_keep_session_write_boundaries() {
    with_parity_client(|client, root, id| async move {
        let id = id.as_str();
        let session = || json!({"session_id":"s-synthetic"});
        for (tool, input, command) in [
            ("start_recording", json!({}), vec!["record", "start"]),
            (
                "pause_recording",
                session(),
                vec!["record", "pause", "--session", "s-synthetic"],
            ),
            (
                "resume_recording",
                session(),
                vec!["record", "resume", "--session", "s-synthetic"],
            ),
            (
                "stop_recording",
                session(),
                vec!["record", "stop", "--session", "s-synthetic"],
            ),
            (
                "process_recording_now",
                session(),
                vec!["record", "process-now", "--session", "s-synthetic"],
            ),
            (
                "bookmark_recording",
                session(),
                vec!["record", "bookmark", "--session", "s-synthetic"],
            ),
            (
                "note_recording",
                json!({"session_id":"s-synthetic","text":"synthetic"}),
                vec!["record", "note", "--session", "s-synthetic", "synthetic"],
            ),
            (
                "tag_recording",
                json!({"session_id":"s-synthetic","changes":["+tag"]}),
                vec!["record", "tag", "--session", "s-synthetic", "+tag"],
            ),
            (
                "set_recording_language",
                json!({"session_id":"s-synthetic","language":"en"}),
                vec!["record", "lang", "--session", "s-synthetic", "en"],
            ),
            (
                "set_recording_title",
                json!({"session_id":"s-synthetic","title":"Synthetic"}),
                vec!["record", "title", "--session", "s-synthetic", "Synthetic"],
            ),
            (
                "set_recording_participant",
                json!({"session_id":"s-synthetic","action":"confirm","person":"Synthetic Name"}),
                vec![
                    "record",
                    "participant",
                    "confirm",
                    "Synthetic Name",
                    "--session",
                    "s-synthetic",
                ],
            ),
            (
                "set_recording_auto_stop",
                json!({"session_id":"s-synthetic","enabled":true}),
                vec!["record", "auto-stop", "--session", "s-synthetic", "--on"],
            ),
            (
                "retry_recording",
                session(),
                vec!["record", "retry", "--session", "s-synthetic"],
            ),
            (
                "answer_recording_prompt",
                json!({"prompt_id":"synthetic","action":"ignore"}),
                vec!["record", "answer", "synthetic", "ignore"],
            ),
            (
                "attribute_live_turn",
                json!({"session_id":"s-synthetic","turn_id":"mic-0","revision":1,"epoch":0,"evidence":"ev-synthetic","clear":true}),
                vec![
                    "record",
                    "live-attribute",
                    "--session",
                    "s-synthetic",
                    "--turn",
                    "mic-0",
                    "--revision",
                    "1",
                    "--epoch",
                    "0",
                    "--evidence",
                    "ev-synthetic",
                    "--clear",
                ],
            ),
            ("show_app", json!({}), vec!["app", "show"]),
            (
                "answer_agent_notice",
                json!({"notice_id":"synthetic","action":"dismiss"}),
                vec!["daemon", "notice", "synthetic", "dismiss"],
            ),
            (
                "dismiss_live_speaker_review",
                json!({"meeting_id":id,"decision":1,"review_key":"synthetic"}),
                vec![
                    "speakers",
                    "live-dismiss",
                    id,
                    "--decision",
                    "1",
                    "--review-key",
                    "synthetic",
                ],
            ),
        ] {
            same_cli(&client, &root, tool, input, &command).await;
        }

        let changed = ok(
            &client,
            "edit_meeting_session",
            json!({"edit":{"action":"rename","meeting":id,"title":"Updated title"}}),
        )
        .await;
        assert_eq!(changed["can_undo"], true);
        assert_eq!(
            cli(&deps(&root), &root.join("library"), &["show", id]).1["title"],
            "Updated title"
        );
        let undone = ok(
            &client,
            "edit_meeting_session",
            json!({"edit":{"action":"undo"}}),
        )
        .await;
        assert_eq!(
            undone,
            json!({"can_undo":false,"can_redo":true,"result":"undone"})
        );
        assert_eq!(
            cli(&deps(&root), &root.join("library"), &["show", id]).1["title"],
            "Pricing sync"
        );
        client.cancel().await.unwrap();
    });
}

#[test]
fn r27_mcp_forget_reports_pending_when_queued_hints_cannot_be_scrubbed() {
    with_parity_client(|client, root, _| async move {
        let person = ok(&client, "add_person", json!({"name":"Pia Invented"})).await;
        let id = person["person"]["id"].as_str().unwrap();
        let hints = root.join("library/.queue/j-00000000000000aa/hints.json");
        std::fs::create_dir_all(hints.parent().unwrap()).unwrap();
        std::fs::write(&hints, "{ torn").unwrap();
        for tool in ["forget_voice", "forget_person"] {
            let result = ok(&client, tool, json!({"person":id,"confirm":true})).await;
            assert_eq!(result["state"], "pending", "{result}");
            assert_eq!(result["person_deleted"], false);
        }
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_forget_previews_match_cli_and_leave_the_profile_and_reading() {
    with_parity_client(|client, root, _| async move {
        let person = ok(&client, "add_person", json!({"name":"Pia Invented"})).await;
        let id = person["person"]["id"].as_str().unwrap();
        let library = Library::open_existing(root.join("library")).unwrap();
        let reading = library
            .person_dir(&broscribe_core::PersonId::parse(id).unwrap())
            .join("enrollment")
            .join(format!("{}.wav", "a".repeat(64)));
        std::fs::create_dir_all(reading.parent().unwrap()).unwrap();
        std::fs::write(&reading, b"synthetic").unwrap();

        for (tool, name, args) in [
            ("forget_person", "forget", json!({"person":id})),
            (
                "forget_voice",
                "forget-voice",
                json!({"person":id,"confirm":false}),
            ),
        ] {
            let value = same_cli(
                &client,
                &root,
                tool,
                args,
                &["people", name, id, "--dry-run"],
            )
            .await;
            assert_eq!(value["dry_run"], true);
            assert_eq!(value["plan"]["kept_readings"], 1);
            assert!(reading.is_file());
            assert_eq!(
                ok(&client, "get_person", json!({"person":id})).await["id"],
                id
            );
        }
        ok(&client, "forget_voice", json!({"person":id,"confirm":true})).await;
        assert!(!reading.exists());
        assert!(
            ok(&client, "get_person", json!({"person":id}))
                .await
                .is_object()
        );
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_writes_share_cli_validation_and_persist_expected_changes() {
    with_parity_client(|client, root, id| async move {
        let id = id.as_str();
        let library = root.join("library");
        let data = root.join("data");
        let empty = || json!({});
        assert_eq!(
            cli(&deps(&root), &library, &["app", "live-identity", "off"]).0,
            0
        );
        for (tool, args, command) in [
            (
                "set_text_size",
                json!({"size":"larger"}),
                vec!["settings", "text-size", "larger"],
            ),
            (
                "set_app_language",
                json!({"language":"pt-BR"}),
                vec!["settings", "app-language", "pt-BR"],
            ),
            (
                "set_theme",
                json!({"theme":"dark"}),
                vec!["settings", "theme", "dark"],
            ),
            (
                "set_default_language",
                json!({"language":"pt-BR"}),
                vec!["settings", "default-language", "pt-BR"],
            ),
            (
                "set_preferred_languages",
                json!({"languages":["pt-br","en"]}),
                vec!["settings", "preferred-languages", "pt-br", "en"],
            ),
            (
                "set_speaker_grouping",
                json!({"preset":{"kind":"conservative"}}),
                vec!["settings", "speaker-grouping", "conservative"],
            ),
            (
                "set_import_handling",
                json!({"handling":"reference"}),
                vec!["settings", "import-handling", "reference"],
            ),
            (
                "enable_consent_reminder",
                empty(),
                vec!["settings", "consent-reminder", "on"],
            ),
            (
                "set_automatic_summaries",
                json!({"enabled":false}),
                vec!["settings", "automatic-summaries", "off"],
            ),
            (
                "set_automatic_summaries",
                json!({"recorded":false}),
                vec!["settings", "automatic-summaries", "--recorded", "off"],
            ),
            (
                "set_notification_settings",
                json!({"calendar_lead_minutes":5,"sound":false}),
                vec![
                    "settings",
                    "notifications",
                    "set",
                    "--calendar-lead-minutes",
                    "5",
                    "--sound",
                    "false",
                ],
            ),
            (
                "set_calendar_invitee_suggestions",
                json!({"enabled":false}),
                vec![
                    "settings",
                    "calendar",
                    "set",
                    "--use-invitees-for-suggestions",
                    "false",
                ],
            ),
            (
                "set_app_setting",
                json!({"setting":"live_identity","enabled":false}),
                vec!["app", "live-identity", "off"],
            ),
            (
                "set_microphone_pin",
                json!({"clear":true}),
                vec!["audio", "pin", "--clear"],
            ),
            (
                "complete_setup_step",
                json!({"step":"meeting_apps"}),
                vec!["setup", "meeting-apps"],
            ),
            (
                "set_setup_deferred",
                json!({"enabled":true}),
                vec!["setup", "defer"],
            ),
            (
                "clear_summary_instructions",
                empty(),
                vec!["enrich", "instructions", "clear"],
            ),
            (
                "set_default_summary_template",
                json!({"template":null}),
                vec!["enrich", "template", "clear"],
            ),
            (
                "pull_model",
                json!({"id":"missing-synthetic-model"}),
                vec!["models", "pull", "missing-synthetic-model"],
            ),
            (
                "use_model",
                json!({"role":"asr","id":"missing-synthetic-model"}),
                vec!["models", "use", "asr", "missing-synthetic-model"],
            ),
            (
                "configure_model_profile",
                json!({"profile":"missing-synthetic-profile"}),
                vec![
                    "setup",
                    "--non-interactive",
                    "--profile",
                    "missing-synthetic-profile",
                ],
            ),
            (
                "configure_provider",
                json!({"id":"openai-http","base_url":"http://localhost:11434/v1","model":"fake"}),
                vec![
                    "providers",
                    "configure",
                    "openai-http",
                    "--base-url",
                    "http://localhost:11434/v1",
                    "--model",
                    "fake",
                ],
            ),
            (
                "set_provider_model",
                json!({"id":"claude-cli","model":"sonnet"}),
                vec!["providers", "set-model", "claude-cli", "--model", "sonnet"],
            ),
            (
                "set_provider_model",
                json!({"id":"claude-cli","model":null}),
                vec!["providers", "set-model", "claude-cli", "--default"],
            ),
            (
                "disable_provider",
                json!({"id":"openai-http"}),
                vec!["providers", "disable", "openai-http"],
            ),
            (
                "prefer_provider",
                json!({"id":"openai-http"}),
                vec!["providers", "prefer", "openai-http"],
            ),
            (
                "test_provider",
                json!({"id":"openai-http"}),
                vec!["providers", "test", "openai-http"],
            ),
            (
                "cache_person_photo",
                json!({"person":"Nobody Invented"}),
                vec!["people", "photo", "Nobody Invented"],
            ),
            (
                "connect_system_calendar",
                empty(),
                vec!["integrations", "login", "system-calendar"],
            ),
            (
                "select_system_calendars",
                json!({"calendar_ids":["synthetic"]}),
                vec![
                    "integrations",
                    "setup",
                    "system-calendar",
                    "--calendar-id",
                    "synthetic",
                ],
            ),
            (
                "sync_calendar_account",
                json!({"account":"not-an-id"}),
                vec![
                    "integrations",
                    "sync-account",
                    "microsoft-graph",
                    "--account",
                    "not-an-id",
                ],
            ),
            (
                "cancel_calendar_login",
                json!({"integration":"google","attempt":"synthetic"}),
                vec![
                    "integrations",
                    "cancel-login",
                    "google",
                    "--attempt",
                    "synthetic",
                ],
            ),
            ("start_daemon", empty(), vec!["daemon", "start"]),
            ("install_daemon", empty(), vec!["daemon", "install"]),
            ("stop_daemon", empty(), vec!["daemon", "stop"]),
            (
                "setup_recording_access",
                empty(),
                vec!["setup", "recording-access"],
            ),
            (
                "check_recording_file",
                json!({"meeting_id":id}),
                vec!["meeting", "check-recording", id],
            ),
            (
                "prepare_meeting_audio",
                json!({"meeting_id":id}),
                vec!["meeting", "prepare-audio", id],
            ),
        ] {
            same_cli(&client, &root, tool, args, &command).await;
        }

        let instructions = "Use the synthetic agenda.";
        ok(
            &client,
            "set_summary_instructions",
            json!({"instructions":instructions}),
        )
        .await;
        let saved = same_cli(
            &client,
            &root,
            "get_summary_instructions",
            empty(),
            &["enrich", "instructions", "show"],
        )
        .await;
        assert!(saved.to_string().contains(instructions));

        ok(
            &client,
            "set_default_summary_template",
            json!({"template":"meeting-notes"}),
        )
        .await;
        let saved = same_cli(
            &client,
            &root,
            "get_summary_instructions",
            empty(),
            &["enrich", "instructions", "show"],
        )
        .await;
        assert!(
            saved
                .to_string()
                .contains("\"default_template\":\"meeting-notes\"")
        );
        // Omitting the required `template` field is refused rather than silently clearing.
        let omitted = client
            .call_tool(
                CallToolRequestParams::new("set_default_summary_template")
                    .with_arguments(serde_json::Map::new()),
            )
            .await;
        assert!(
            omitted.is_err() || matches!(omitted, Ok(ref r) if r.is_error == Some(true)),
            "{omitted:?}"
        );
        let kept = ok(&client, "get_summary_instructions", empty()).await;
        assert_eq!(kept["default_template"], "meeting-notes");
        // Sending every recording starts with a person, who is told where.
        let on = call(
            &client,
            "set_automatic_summaries",
            json!({"recorded": true}),
        )
        .await;
        assert_eq!(on.is_error, Some(true));
        let error = &on.structured_content.unwrap()["error"];
        assert_eq!(error["code"], "unsupported");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("Settings > Summaries and AI")
        );
        let state = ok(&client, "get_automatic_summaries", empty()).await;
        assert_eq!(state["recorded_meetings"], false);
        // Empty string and unknown template ID fail cleanly with matching codes.
        for (bad, expected_code) in [("", "invalid_input"), ("nonexistent", "not_found")] {
            let reply = call(
                &client,
                "set_default_summary_template",
                json!({"template": bad}),
            )
            .await;
            assert_eq!(reply.is_error, Some(true), "{bad}");
            assert_eq!(
                reply.structured_content.unwrap()["error"]["code"],
                expected_code,
                "{bad}"
            );
        }
        // Explicit `null` clears back to the standard summary and matches the CLI.
        ok(
            &client,
            "set_default_summary_template",
            json!({"template": Value::Null}),
        )
        .await;
        let cleared = same_cli(
            &client,
            &root,
            "get_summary_instructions",
            empty(),
            &["enrich", "instructions", "show"],
        )
        .await;
        assert_eq!(cleared["default_template"], Value::Null);

        ok(&client, "create_template", json!({"template_id":"synthetic","name":"Synthetic review","body":"Summarise the synthetic agenda."})).await;
        let original = same_cli(
            &client,
            &root,
            "get_template_definition",
            json!({"template_id":"synthetic"}),
            &["templates", "show", "synthetic"],
        )
        .await;
        ok(
            &client,
            "edit_template",
            json!({"template_id":"synthetic","name":"Updated synthetic review"}),
        )
        .await;
        let template = same_cli(
            &client,
            &root,
            "get_template_definition",
            json!({"template_id":"synthetic"}),
            &["templates", "show", "synthetic"],
        )
        .await;
        assert_ne!(original, template);
        same_cli(
            &client,
            &root,
            "set_template_automatic",
            json!({"template_id":"synthetic","enabled":true}),
            &["templates", "auto", "add", "synthetic"],
        )
        .await;

        let person = ok(&client, "add_person", json!({"name":"Pia Invented"})).await;
        let pid = person["person"]["id"].as_str().unwrap();
        let edit = ok(
            &client,
            "edit_person",
            json!({"person_id":pid,"add_aliases":["Synthetic Alias"],"notes":"Example notes."}),
        )
        .await;
        let undo_id = edit["undo_id"].as_str().unwrap();
        let page = same_cli(
            &client,
            &root,
            "get_person",
            json!({"person":pid}),
            &["people", "show", pid],
        )
        .await;
        assert_eq!(page["aliases"], json!(["Synthetic Alias"]));
        ok(
            &client,
            "undo_person_edit",
            json!({"person":pid,"undo_id":undo_id}),
        )
        .await;
        let page = same_cli(
            &client,
            &root,
            "get_person",
            json!({"person":pid}),
            &["people", "show", pid],
        )
        .await;
        assert_eq!(page["notes"], "");

        let out = root.join("synthetic-export.json");
        let cli_out = root.join("cli-synthetic-export.json");
        let args = json!({"meeting_id":id,"out":out,"format":"json"});
        let exported = ok(&client, "export_meeting_file", args.clone()).await;
        assert_eq!(exported["path"], out.to_str().unwrap());
        assert_eq!(
            cli(
                &deps(&root),
                &library,
                &[
                    "export",
                    id,
                    "--format",
                    "json",
                    "--out",
                    cli_out.to_str().unwrap()
                ]
            )
            .0,
            0
        );
        assert_eq!(
            std::fs::read(&out).unwrap(),
            std::fs::read(cli_out).unwrap()
        );
        assert_eq!(
            call(&client, "export_meeting_file", args).await.is_error,
            Some(true)
        );

        Config::update(&data, |config| {
            config.mcp.enabled = Some(false);
            Ok(())
        })
        .unwrap();
        let blocked = call(&client, "set_default_language", json!({"language":"en"})).await;
        assert_eq!(
            blocked.structured_content.unwrap()["error"]["code"],
            "mcp_disabled"
        );
        assert_eq!(
            Config::load(&data).unwrap().default_language.as_deref(),
            Some("pt-BR")
        );
        client.cancel().await.unwrap();
    });
}

fn cli_with_input(root: &Path, command: &[&str], input: &str) -> Value {
    let mut argv: Vec<std::ffi::OsString> = vec![
        "broscribe".into(),
        "--library".into(),
        root.join("library").into_os_string(),
        "--json".into(),
    ];
    argv.extend(command.iter().map(std::ffi::OsString::from));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    broscribe_cli::run_with_input(
        argv,
        &deps(root),
        Some(input.to_owned()),
        &mut out,
        &mut err,
    );
    serde_json::from_slice(&out).unwrap_or_else(|e| panic!("{command:?}: {e}"))
}

#[test]
fn mcp_file_and_setup_commands_use_cli_inputs_and_replies() {
    with_parity_client(|client, root, meeting| async move {
        let id = meeting.as_str();
        let library = root.join("library");
        let missing = root.join("missing.wav");
        let missing_path = missing.to_str().unwrap();
        let output = root.join("clip.wav");
        let output_path = output.to_str().unwrap();
        let empty = || json!({});
        let invalid_name = "Bad\nName";
        for (tool, args, command) in [
            ("get_setup_diagnostics", empty(), vec!["doctor"]),
            (
                "dump_reader_structure",
                json!({"app":"dev.broscribe.synthetic.absent"}),
                vec!["readers", "dump", "--app", "dev.broscribe.synthetic.absent"],
            ),
            (
                "queue_reprocess_meeting",
                json!({"meeting_id":"invalid"}),
                vec!["reprocess", "invalid", "--queue"],
            ),
            (
                "import_recording",
                json!({"path":missing}),
                vec!["import", missing_path],
            ),
            (
                "repair_library_index",
                empty(),
                vec!["library", "repair", "--only", "index", "--yes"],
            ),
            (
                "export_meeting_clip",
                json!({"meeting_id":id,"from":"0","to":"1","out":output}),
                vec![
                    "meeting",
                    "clip",
                    id,
                    "--from",
                    "0",
                    "--to",
                    "1",
                    "--out",
                    output_path,
                ],
            ),
            (
                "export_person_clip",
                json!({"person":"Nobody Invented","sample_id":"synthetic","out":output}),
                vec![
                    "people",
                    "clip",
                    "Nobody Invented",
                    "synthetic",
                    "--out",
                    output_path,
                ],
            ),
            (
                "set_self_person",
                json!({"name":invalid_name}),
                vec!["setup", "--non-interactive", "--name", invalid_name],
            ),
            ("check_microphone", empty(), vec!["setup", "mic-test"]),
            (
                "configure_google_calendar",
                json!({"client_id":""}),
                vec!["integrations", "setup", "google", "--client-id", ""],
            ),
            (
                "select_calendars",
                json!({"integration":"microsoft-graph","generation":1,"selection_generation":1,"targets":[]}),
                vec![
                    "integrations",
                    "select-calendars",
                    "microsoft-graph",
                    "--generation",
                    "1",
                    "--selection-generation",
                    "1",
                    "--spec-stdin",
                ],
            ),
            (
                "remove_selected_calendar",
                json!({"account":"not-an-id","generation":1,"selection_generation":1,"target":{"kind":"own","calendar_id":"synthetic"}}),
                vec![
                    "integrations",
                    "remove-calendar",
                    "microsoft-graph",
                    "--account",
                    "not-an-id",
                    "--generation",
                    "1",
                    "--selection-generation",
                    "1",
                    "--spec-stdin",
                ],
            ),
            (
                "sync_calendars",
                json!({"integration":"system-calendar"}),
                vec!["integrations", "sync", "system-calendar"],
            ),
            (
                "apply_directory_email",
                json!({"person":"Nobody Invented","email":"invented@example.invalid","account_generation":"invalid"}),
                vec![
                    "people",
                    "edit",
                    "Nobody Invented",
                    "--email",
                    "invented@example.invalid",
                    "--expect-generation",
                    "invalid",
                ],
            ),
        ] {
            same_cli(&client, &root, tool, args, &command).await;
        }

        for (tool, command) in [
            ("get_library_disk_usage", vec!["library", "disk-usage"]),
            ("get_setup_model_check", vec!["setup", "model-check"]),
        ] {
            let mut answer = ok(&client, tool, empty()).await;
            let mut expected = cli(&deps(&root), &library, &command).1;
            // Free space moves while the test runs.
            for volatile in ["free_bytes", "library_free_bytes", "models_free_bytes"] {
                answer.as_object_mut().unwrap().remove(volatile);
                expected.as_object_mut().unwrap().remove(volatile);
            }
            assert_eq!(answer, expected, "{tool}");
        }

        // Stdin-backed inputs are handled by the MCP request and never read
        // from the JSON-RPC transport.
        let found = ok(
            &client,
            "find_transcript",
            json!({"meeting_id":id,"query":"roadmap"}),
        )
        .await;
        assert_eq!(
            found,
            cli_with_input(&root, &["transcript", id, "--find-stdin"], "roadmap")
        );
        let m = Library::open_existing(&library)
            .unwrap()
            .load_meeting(&meeting)
            .unwrap();
        let fingerprint = broscribe_core::ops::segment_fingerprint(&m.segments[1]);
        let named = ok(
            &client,
            "attribute_transcript_lines",
            json!({"meeting_id":id,"fingerprints":[fingerprint],"person":"Pia Invented"}),
        )
        .await;
        assert!(named.is_object());
        let cleared = ok(
            &client,
            "attribute_transcript_lines",
            json!({"meeting_id":id,"fingerprints":[fingerprint],"clear":true}),
        )
        .await;
        assert!(cleared.is_object());
        assert_eq!(
            cli_with_input(
                &root,
                &[
                    "transcript",
                    "attribute",
                    id,
                    "--fingerprints-stdin",
                    "--clear"
                ],
                &json!({"fingerprints":[fingerprint]}).to_string()
            )["meeting_id"],
            cleared["meeting_id"]
        );

        let audio_error = call(
            &client,
            "run_audio_check",
            json!({"echo_handling":"full_aec","save":false}),
        )
        .await;
        assert_eq!(
            audio_error.structured_content.unwrap()["error"]["code"],
            cli(
                &deps(&root),
                &library,
                &["audio-check", "--echo-handling", "full_aec"]
            )
            .1["error"]["code"]
        );
        let plan = ok(
            &client,
            "enroll_voice",
            json!({"meeting_id":id,"speaker_id":"S1"}),
        )
        .await;
        assert_eq!(plan["confirmed"], false);
        assert_eq!(plan["plan"]["source"]["kind"], "meeting");
        // A meeting has no reading to keep and no setup session to check.
        for only_reading in [json!({"session_id":"s-old"}), json!({"keep_reading":true})] {
            for confirm in [false, true] {
                let mut args = json!({"meeting_id":id,"speaker_id":"S1","confirm":confirm});
                args.as_object_mut()
                    .unwrap()
                    .extend(only_reading.as_object().unwrap().clone());
                let refused = call(&client, "enroll_voice", args).await;
                assert_eq!(
                    refused.structured_content.unwrap()["error"]["code"],
                    "invalid_input",
                    "{only_reading} {confirm}"
                );
            }
        }

        let switched = root.join("next-library");
        Library::open(&switched).unwrap();
        Config::update(&root.join("data"), |config| {
            config.library = Some(switched);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            ok(&client, "get_library_folder", empty()).await["library_folder"],
            library.canonicalize().unwrap().to_str().unwrap()
        );
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_word_list_replacement_requires_confirmation_and_a_current_baseline() {
    with_parity_client(|client, _, _| async move {
        let empty = json!([]);
        let initial = json!(["Acorn release"]);
        ok(&client, "add_words", json!({"words": initial})).await;
        let listed = ok(&client, "get_word_list", json!({})).await;
        assert_eq!(listed["words"], initial);
        for args in [
            json!({"baseline":initial,"words":empty}),
            json!({"baseline":initial,"words":[],"confirm":true,"path":"words.txt"}),
            json!({"baseline":initial,"words":["x".repeat(257)],"confirm":true}),
            json!({"baseline":initial,"words":["two\nlines"],"confirm":true}),
        ] {
            let refused = call(&client, "replace_words", args).await;
            assert_eq!(refused.is_error, Some(true));
        }
        assert_eq!(ok(&client, "get_word_list", json!({})).await, listed);

        let stale = call(
            &client,
            "replace_words",
            json!({"baseline":empty,"words":empty,"confirm":true}),
        )
        .await;
        assert_eq!(stale.is_error, Some(true));
        assert_eq!(
            stale.structured_content.unwrap()["error"]["code"],
            "word_list_changed"
        );
        let next = json!(["Sabiá release"]);
        assert_eq!(
            ok(
                &client,
                "replace_words",
                json!({"baseline":initial,"words":next,"confirm":true}),
            )
            .await,
            json!({"words":next,"changed":true})
        );
        assert_eq!(ok(&client, "get_word_list", json!({})).await["words"], next);
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_uses_bounded_inline_contact_words_and_manifest_inputs() {
    with_parity_client(|client, root, _| async move {
        let source = root.join("inputs");
        std::fs::create_dir(&source).unwrap();
        let text_file = source.join("synthetic-private-filename.txt");
        let content = "Synthetic words and contacts withheld";
        std::fs::write(&text_file, content).unwrap();
        let recording = source.join("synthetic.wav");
        std::fs::write(&recording, []).unwrap();

        for (tool, args) in [
            ("add_words", json!({"path":text_file})),
            ("import_contacts", json!({"path":text_file})),
            ("enroll_voice", json!({"path":text_file,"confirm":true})),
            ("try_setup_transcription", json!({"path":text_file})),
            (
                "try_setup_transcription",
                json!({"asr_only":true,"model_example":false}),
            ),
            (
                "try_setup_transcription",
                json!({"asr_only":true,"model_example":true,"session_id":"s1"}),
            ),
            ("preview_import", json!({"manifest":text_file})),
            ("import_recording", json!({"manifest":text_file})),
            ("import_recording", json!({"path":text_file})),
            ("add_words", json!({"words":vec!["hint"; 1001]})),
            ("add_words", json!({"words":["x".repeat(257)]})),
            ("add_words", json!({"words":["two\nlines"]})),
            (
                "import_contacts",
                json!({"contacts":vec![json!({"name":"Example"}); 1001]}),
            ),
            (
                "import_contacts",
                json!({"contacts":[{"name":"x".repeat(257)}]}),
            ),
            (
                "import_contacts",
                json!({"contacts":[{"name":"Example","emails":vec!["a@example.invalid"; 17]}]}),
            ),
            (
                "import_contacts",
                json!({"contacts":[{"name":"Unsaved Example"},{"name":"Bad\nName"}]}),
            ),
        ] {
            let result = call(&client, tool, args).await;
            assert_eq!(result.is_error, Some(true), "{tool}: {result:?}");
            assert!(
                !format!("{result:?}").contains(content),
                "{tool}: {result:?}"
            );
        }
        assert_eq!(
            ok(&client, "get_word_list", json!({})).await["words"],
            json!([])
        );
        assert_eq!(
            ok(&client, "list_people", json!({})).await["people"],
            json!([])
        );

        let words = ok(
            &client,
            "add_words",
            json!({"words":["Acorn release","  acorn release  ","# heading"]}),
        )
        .await;
        assert_eq!(words["words_added"], 1);
        assert_eq!(
            ok(&client, "get_word_list", json!({})).await["words"],
            json!(["Acorn release"])
        );
        let refused = call(&client, "remove_word", json!({"word":"Acorn release"})).await;
        assert_eq!(refused.is_error, Some(true));
        assert_eq!(
            ok(&client, "get_word_list", json!({})).await["words"],
            json!(["Acorn release"])
        );
        let removed = ok(
            &client,
            "remove_word",
            json!({"word":"Acorn release","confirm":true}),
        )
        .await;
        assert_eq!(removed["removed"], true);
        assert_eq!(
            ok(&client, "get_word_list", json!({})).await["words"],
            json!([])
        );
        let people = ok(
            &client,
            "import_contacts",
            json!({"contacts":[{"name":"Robin Example","emails":["robin@example.invalid"]}]}),
        )
        .await;
        assert_eq!(
            people["people"],
            json!({"contacts":1,"created":1,"updated":0})
        );

        let preview = ok(&client, "preview_import", json!({"path":source})).await;
        assert_eq!(preview["recordings"], json!([recording]));
        assert_eq!(preview["skipped_count"], 1);
        assert!(preview.get("skipped").is_none());
        assert!(!preview.to_string().contains("synthetic-private-filename"));

        let manifest = json!({
            "format":"broscribe-import-manifest","version":1,
            "meetings":[{"audio_path":recording},{"audio_path":text_file}],
        });
        let preview = ok(&client, "preview_import", json!({"manifest":manifest})).await;
        assert_eq!(preview["kind"], "manifest");
        assert_eq!(preview["recordings"], json!([recording]));
        assert_eq!(preview["skipped_count"], 1);
        assert!(!preview.to_string().contains("synthetic-private-filename"));
        assert_eq!(std::fs::read_to_string(text_file).unwrap(), content);
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_cannot_select_an_unverified_model_through_a_profile_or_live_companion() {
    with_parity_client(|client, root, _| async move {
        let data = root.join("data");
        let registry = data.join(broscribe_models::registry::USER_REGISTRY_FILE);
        let before = Config::load(&data).unwrap().profile;

        let block = |id: &str, roles: &str| {
            format!(
                r#"
[[model]]
id = "{id}"
roles = [{roles}]
runtime = "onnx"
license = "Synthetic unverified licence"
license_verified = false
"#
            )
        };
        std::fs::write(
            &registry,
            block("whisper-large-v3-turbo", r#""asr", "live""#),
        )
        .unwrap();
        let pull = call(
            &client,
            "pull_model",
            json!({"id":"whisper-large-v3-turbo","allow_unverified_license":true}),
        )
        .await;
        assert_eq!(pull.is_error, Some(true), "{pull:?}");
        let profile = call(
            &client,
            "configure_model_profile",
            json!({"profile":"multilingual"}),
        )
        .await;
        assert_eq!(profile.is_error, Some(true), "{profile:?}");
        assert!(
            profile.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("not verified"),
            "{profile:?}"
        );

        std::fs::write(&registry, block("parakeet-tdt-0.6b-v3", r#""asr", "live""#)).unwrap();
        let use_model = call(
            &client,
            "use_model",
            json!({"role":"asr","id":"whisper-large-v3-turbo"}),
        )
        .await;
        assert_eq!(use_model.is_error, Some(true), "{use_model:?}");
        assert!(
            use_model.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("not verified"),
            "{use_model:?}"
        );
        assert_eq!(Config::load(&data).unwrap().profile, before);
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_preview_and_import_agree_on_other_audio_and_refuse_conflicts() {
    with_parity_client(|client, root, _| async move {
        let (base, embedded) = embedding_server();
        let data = root.join("data");
        use_embedding_server(&data, base);
        let source = root.join("other.wav");
        std::fs::write(&source, super::cli::conversation_wav_bytes()).unwrap();
        let manifest = json!({
            "format":"broscribe-import-manifest","version":1,"meetings":[{"audio_path":source}],
        });
        for tool in ["preview_import", "import_recording"] {
            for input in [
                json!({"manifest":manifest,"kind":"other_audio"}),
                json!({"manifest":manifest,"diarize":false}),
                json!({"path":source,"kind":"other_audio","diarize":true}),
                json!({"path":source,"kind":"other_audio","participants":["Synthetic Guest"]}),
                json!({"path":source,"kind":"meeting","diarize":false}),
                json!({"path":source,"transcribe_only":true}),
            ] {
                let result = call(&client, tool, input).await;
                assert_eq!(result.is_error, Some(true), "{tool}: {result:?}");
            }
        }
        let preview = ok(
            &client,
            "preview_import",
            json!({"path":source,"diarize":false}),
        )
        .await;
        assert_eq!(preview["kind"], "file");
        assert_eq!(preview["import_kind"], "other_audio");
        assert_eq!(preview["diarize"], false);
        assert!(embedded.lock().unwrap().is_empty());
        let result = ok(
            &client,
            "import_recording",
            json!({"path":source,"kind":"other_audio"}),
        )
        .await;
        assert_eq!(result["import_kind"], preview["import_kind"]);
        assert_eq!(result["already_exists"], false);
        assert_eq!(result["speakers"], 0);
        assert!(result["segments"].as_u64().unwrap() > 0);
        let id = MeetingId::parse(result["meeting_id"].as_str().unwrap()).unwrap();
        assert!(!embedded.lock().unwrap().is_empty());
        assert_eq!(pending(&root.join("library"), &data, &id), 0);
        let meeting = ok(
            &client,
            "get_meeting",
            json!({"meeting_id": result["meeting_id"]}),
        )
        .await;
        assert_eq!(meeting["import_kind"], "other_audio");
        assert!(meeting["models"]["speaker_embedding"].is_null());
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_refuses_confirmed_and_default_move_imports() {
    use broscribe_core::schema::Handling;
    with_parity_client(|client, root, _| async move {
        let data = root.join("data");
        let path = root.join("synthetic.wav");
        std::fs::write(&path, b"synthetic fixture").unwrap();
        for (tool, args) in [
            ("set_import_handling", json!({"handling":"move"})),
            ("import_recording", json!({"path":path,"handling":"move"})),
            ("preview_import", json!({"path":path,"handling":"move"})),
        ] {
            let result = call(&client, tool, args).await;
            assert_eq!(result.is_error, Some(true), "{tool}: {result:?}");
            let text = &result.content[0].as_text().unwrap().text;
            assert!(
                text.contains("copy") && text.contains("reference"),
                "{text}"
            );
        }
        Config::update(&data, |config| {
            config.import_handling = Handling::Move;
            Ok(())
        })
        .unwrap();
        let manifest = json!({
            "format":"broscribe-import-manifest","version":1,
            "meetings":[{"audio_path":path}],
        });
        for (tool, args) in [
            ("import_recording", json!({"path":path})),
            ("import_recording", json!({"manifest":manifest})),
            ("preview_import", json!({"path":path})),
        ] {
            let blocked = call(&client, tool, args).await;
            assert_eq!(blocked.is_error, Some(true), "{blocked:?}");
            assert!(
                blocked.content[0]
                    .as_text()
                    .unwrap()
                    .text
                    .contains("Copy or Reference")
            );
        }
        for handling in ["copy", "reference"] {
            let value = ok(
                &client,
                "preview_import",
                json!({"path":path,"handling":handling}),
            )
            .await;
            assert_eq!(value["count"], 1);
        }
        assert_eq!(std::fs::read(path).unwrap(), b"synthetic fixture");
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_exports_refuse_hidden_mismatched_and_internal_destinations() {
    with_parity_client(|client, root, id| async move {
        let data = root.join("data");
        let library = root.join("library");
        let blocked = vec![
            root.join(".bashrc"),
            root.join(".visible-extension.md"),
            root.join("wrong.txt"),
            library.join("internal.md"),
            data.join("internal.md"),
        ];
        #[cfg(unix)]
        let blocked = {
            let mut blocked = blocked;
            let alias = root.join("data-alias");
            std::os::unix::fs::symlink(&data, &alias).unwrap();
            blocked.push(alias.join("internal.md"));
            blocked
        };
        for out in blocked {
            let result = call(
                &client,
                "export_meeting_file",
                json!({"meeting_id":id,"format":"md","out":out}),
            )
            .await;
            assert_eq!(
                result.structured_content.unwrap()["error"]["code"],
                "invalid_input",
                "{out:?}"
            );
            assert!(!out.exists(), "{out:?}");
        }
        let stdout = call(
            &client,
            "export_meeting_file",
            json!({"meeting_id":id,"format":"md","out":"-"}),
        )
        .await;
        assert_eq!(
            stdout.structured_content.unwrap()["error"]["code"],
            "invalid_input"
        );
        for out in [
            root.join(".clip.wav"),
            root.join("clip.txt"),
            data.join("clip.wav"),
            library.join("clip.wav"),
        ] {
            let result = call(
                &client,
                "export_meeting_clip",
                json!({"meeting_id":id,"from":"0","to":"1","out":out}),
            )
            .await;
            assert_eq!(
                result.structured_content.unwrap()["error"]["code"],
                "invalid_input",
                "{out:?}"
            );
            assert!(!out.exists(), "{out:?}");
        }
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_meeting_edit_history_keeps_more_than_the_cli_limit() {
    with_parity_client(|client, _, id| async move {
        for index in 0..21 {
            ok(
                &client,
                "edit_meeting_session",
                json!({"edit":{
                    "action":"rename","meeting":id,"title":format!("Synthetic edit {index}"),
                }}),
            )
            .await;
        }
        for index in 0..21 {
            let outcome = ok(
                &client,
                "edit_meeting_session",
                json!({"edit":{"action":"undo"}}),
            )
            .await;
            assert_eq!(outcome["can_undo"], index < 20, "{index}: {outcome}");
        }
        assert_eq!(
            ok(&client, "get_meeting", json!({"meeting_id":id})).await["title"],
            "Pricing sync"
        );
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_agent_commands_and_events_refuse_a_different_library() {
    use broscribe_ipc::{Call, PROTOCOL_VERSION, Request, Response};
    use broscribe_platform_native::ipc::Listener;
    use std::time::Duration;

    with_parity_client(|client, root, _| async move {
        let other = root.join("different-library");
        Library::open(&other).unwrap();
        let data = root.join("data");
        Config::update(&data, |config| {
            config.library = Some(other.clone());
            Ok(())
        })
        .unwrap();
        let mut listener = Listener::bind(&data).unwrap();
        let active = json!({"session_id":"s-synthetic"});
        let refused = [
            ("get_live_preview", active.clone()),
            ("poll_daemon_events", json!({})),
            ("get_recording_status", json!({})),
            ("list_recording_prompts", json!({})),
            ("start_recording", json!({})),
            ("pause_recording", active.clone()),
            ("resume_recording", active.clone()),
            ("stop_recording", active.clone()),
            ("process_recording_now", active.clone()),
            ("bookmark_recording", active.clone()),
            (
                "note_recording",
                json!({"session_id":"s-synthetic","text":"Example"}),
            ),
            (
                "set_recording_language",
                json!({"session_id":"s-synthetic","language":"en"}),
            ),
            ("tag_recording", active.clone()),
            (
                "set_recording_participant",
                json!({"session_id":"s-synthetic","action":"confirm","person":"Example"}),
            ),
            (
                "set_recording_title",
                json!({"session_id":"s-synthetic","title":"Example"}),
            ),
            (
                "set_recording_auto_stop",
                json!({"session_id":"s-synthetic","enabled":true}),
            ),
            ("retry_recording", active.clone()),
            (
                "answer_recording_prompt",
                json!({"prompt_id":"example","action":"record"}),
            ),
            (
                "attribute_live_turn",
                json!({"session_id":"s-synthetic","turn_id":"turn","revision":1,"epoch":1,"evidence":"evidence","clear":true}),
            ),
            (
                "answer_agent_notice",
                json!({"notice_id":"example","action":"record"}),
            ),
        ];
        let refused_count = refused.len();
        let server = tokio::spawn(async move {
            let state = |library: &Path| {
                json!({
                    "pid":123,"version":"synthetic","protocol":PROTOCOL_VERSION,
                    "library":library,"recording":null,"jobs":{"running":null,"waiting":0,"deferred":0},
                    "preview":{"state":"off"},
                })
            };
            for _ in 0..refused_count {
                let connection = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let (mut read, mut write) = connection.into_split();
                let request = Request::parse(&read.read_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.call, Call::Status);
                write
                    .write_line(
                        Response {
                            id: request.id,
                            outcome: Ok(state(&other)),
                        }
                        .to_line()
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                assert!(
                    read.read_line().await.unwrap().is_none(),
                    "foreign agent received a follow-up"
                );
            }
            let connection = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let (mut read, mut write) = connection.into_split();
            let request = Request::parse(&read.read_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request.call, Call::Status);
            let same = data.parent().unwrap().join("library");
            write
                .write_line(
                    Response {
                        id: request.id,
                        outcome: Ok(state(&same)),
                    }
                    .to_line()
                    .unwrap(),
                )
                .await
                .unwrap();
            let request = Request::parse(
                &read
                    .read_line()
                    .await
                    .unwrap()
                    .expect("record.start on verified connection"),
            )
            .unwrap();
            assert!(matches!(request.call, Call::RecordStart(_)));
            write
                .write_line(
                    Response {
                        id: request.id,
                        outcome: Ok(json!({"started":true})),
                    }
                    .to_line()
                    .unwrap(),
                )
                .await
                .unwrap();
        });
        for (tool, input) in refused {
            let result = call(&client, tool, input).await;
            assert_eq!(result.is_error, Some(true), "{tool}");
            assert_eq!(
                result.structured_content.unwrap()["error"]["code"],
                "library_changed",
                "{tool}"
            );
            assert!(
                result.content[0]
                    .as_text()
                    .unwrap()
                    .text
                    .contains("Reconnect")
            );
        }
        assert_eq!(
            ok(&client, "start_recording", json!({})).await["started"],
            true
        );
        server.await.unwrap();
        client.cancel().await.unwrap();
    });
}

/// An assistant reads the calendar with the calendar tools only: the title a
/// recording took from it is in none of the three answers with the state.
#[test]
fn mcp_leaves_a_recordings_calendar_title_to_the_calendar_tools() {
    use broscribe_ipc::{Call, Event, PROTOCOL_VERSION, Request, Response};
    use broscribe_platform_native::ipc::Listener;

    with_parity_client(|client, root, _| async move {
        let mut listener = Listener::bind(&root.join("data")).unwrap();
        let recording = json!({
            "session_id":"s-synthetic","status":"recording","started_at":"2026-11-14T10:00:00Z",
            "elapsed_s":1.0,"health":{"tracks":[]},
            "title":"Synthetic window","calendar_title":"Synthetic sync",
        });
        let state = json!({
            "pid":123,"version":"synthetic","protocol":PROTOCOL_VERSION,
            "library":root.join("library"),"recording":recording,
            "jobs":{"running":null,"waiting":0,"deferred":0},"preview":{"state":"off"},
        });
        let server = tokio::spawn(async move {
            loop {
                let (mut read, mut write) = listener.accept().await.unwrap().into_split();
                let (state, recording) = (state.clone(), recording.clone());
                tokio::spawn(async move {
                    while let Ok(Some(line)) = read.read_line().await {
                        let request = Request::parse(&line).unwrap();
                        let mut lines = vec![];
                        let result = match request.call {
                            Call::Ping => json!({
                                "pid":123,"version":"synthetic","protocol":PROTOCOL_VERSION,
                                "build":null,"mode":"normal","readiness":"normal_operational",
                            }),
                            Call::Status => state.clone(),
                            Call::RecordStatus => json!({"recording":recording}),
                            Call::Watch => {
                                let state = serde_json::from_value(state.clone()).unwrap();
                                lines.push(Event::State(Box::new(state)).to_line().unwrap());
                                json!({"subscribed":true})
                            }
                            call => panic!("unexpected {call:?}"),
                        };
                        lines.insert(0, Response::ok(request.id, result).to_line().unwrap());
                        for line in lines {
                            write.write_line(line).await.unwrap();
                        }
                    }
                });
            }
        });
        for (tool, input, at) in [
            ("get_recording_status", json!({}), "/recording"),
            ("get_daemon_status", json!({}), "/state/recording"),
            (
                "poll_daemon_events",
                json!({"limit":1}),
                "/events/0/recording",
            ),
        ] {
            let answer = ok(&client, tool, input).await;
            let recording = answer.pointer(at).unwrap();
            assert_eq!(recording["title"], "Synthetic window", "{tool}");
            assert_eq!(recording.get("calendar_title"), None, "{tool}");
        }
        server.abort();
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_meeting_and_transcript_search_filters_share_indexed_row_details() {
    with_parity_client(|client, root, id| async move {
        let lib = Library::open_existing(root.join("library")).unwrap();
        broscribe_core::ops::with_index(&lib, |tx, index| {
            let meeting = tx.update_meeting(&id, |meeting| {
                meeting.speakers[1].talk_s = 1.0;
                meeting.segments[1].end = meeting.segments[1].start + 1.0;
                Ok(())
            })?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let filters = json!({"needs_names": true, "has_summary": true});
        let listing = same_cli(
            &client,
            &root,
            "list_library_meetings",
            filters.clone(),
            &["meetings", "--needs-names", "--has-summary"],
        )
        .await;
        let row = &listing["meetings"][0];
        assert_eq!(row["meeting_id"], id.as_str());
        assert_eq!(row["unnamed_voice_count"], 1);
        assert_eq!(row["short_voice_count"], 1);
        assert_eq!(row["speakers_need_name"], 1);
        assert_eq!(row["has_summary"], true);
        let reply = call(&client, "search_meetings", filters.clone()).await;
        let meetings = reply.structured_content.unwrap();
        assert_eq!(
            meetings["results"][0]["unnamed_voice_count"], 1,
            "{meetings}"
        );
        assert_eq!(meetings["results"][0]["has_summary"], true);
        assert_eq!(meetings["results"][0]["short_voice_count"], 1);
        let reply = call(&client, "search_utterances", filters).await;
        let hits = reply.structured_content.unwrap();
        assert_eq!(
            hits["results"][0]["meeting_details"]["unnamed_voice_count"], 1,
            "{hits}"
        );
        assert_eq!(hits["results"][0]["meeting_details"]["has_summary"], true);
        assert_eq!(
            hits["results"][0]["meeting_details"]["short_voice_count"],
            1
        );
        let reply = call(&client, "search_utterances", json!({"has_summary": false})).await;
        let empty = reply.structured_content.unwrap();
        assert_eq!(empty["results"], json!([]), "{empty}");

        let data = root.join("data");
        let mut config = Config::load(&data).unwrap();
        config.set_review_min_speech_s(5.0).unwrap();
        config.save(&data).unwrap();
        let listing = same_cli(
            &client,
            &root,
            "list_library_meetings",
            json!({"needs_names": false}),
            &["meetings", "--needs-names=false"],
        )
        .await;
        assert_eq!(listing["meetings"][0]["unnamed_voice_count"], 0);
        assert_eq!(listing["meetings"][0]["short_voice_count"], 2);
        let empty = ok(&client, "search_meetings", json!({"needs_names": true})).await;
        assert_eq!(empty["results"], json!([]));
        let empty = ok(&client, "search_utterances", json!({"needs_names": true})).await;
        assert_eq!(empty["results"], json!([]));
    });
}

/// Edits the library's search index as an older version left it.
pub(crate) fn downgrade_index(library: &Path, sql: &str) {
    let db = rusqlite::Connection::open(Index::path(library)).unwrap();
    db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    db.execute_batch(sql).unwrap();
}

/// Turns the synthetic library's index into a genuine layout-9 database.
fn make_legacy_review_index(library: &Path) {
    downgrade_index(
        library,
        "DROP INDEX IF EXISTS speakers_dismissed;
         ALTER TABLE speakers DROP COLUMN review_evidence;
         ALTER TABLE speakers DROP COLUMN check_evidence;
         ALTER TABLE meetings DROP COLUMN has_live_review;
         ALTER TABLE meetings DROP COLUMN has_live_naming;
         ALTER TABLE meetings DROP COLUMN review_audio;
         ALTER TABLE meetings DROP COLUMN provisional_session_id;
         UPDATE meta SET value = '9' WHERE key = 'schema_version';",
    );
    assert!(Index::review_upgrade_pending(library).unwrap());
}

#[cfg(unix)]
#[test]
fn read_only_layout_9_supports_cli_and_mcp_search_and_review() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    with_parity_client(|client, root, id| async move {
        let library = root.join("library");
        make_legacy_review_index(&library);
        let db = Index::path(&library);
        let lock_file = library.join(broscribe_core::paths::LOCK_FILE);
        let lock = broscribe_core::lock::LibraryLock::acquire(&library, std::time::Duration::ZERO)
            .unwrap();
        let original_db = fs::read(&db).unwrap();
        fs::set_permissions(&db, Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&lock_file, Permissions::from_mode(0o444)).unwrap();

        let deps = deps(&root);
        let (code, found) = cli(&deps, &library, &["search", "pricing", "--mode", "keyword"]);
        assert_eq!(code, 0, "{found}");
        assert_eq!(found["results"][0]["meeting_id"], id.as_str());
        assert!(found["results"][0]["meeting_details"]["unnamed_voice_count"].is_null());
        let found = ok(
            &client,
            "search_utterances",
            json!({"query": "pricing", "mode": "keyword"}),
        )
        .await;
        assert_eq!(found["results"][0]["meeting_id"], id.as_str());
        assert!(found["results"][0]["meeting_details"]["unnamed_voice_count"].is_null());

        let (code, found) = cli(&deps, &library, &["meetings", "pricing"]);
        assert_eq!(code, 0, "{found}");
        assert_eq!(found["meetings"][0]["meeting_id"], id.as_str());
        assert!(found["meetings"][0]["speakers_need_name"].is_null());
        let found = ok(&client, "search_meetings", json!({"query": "pricing"})).await;
        assert_eq!(found["results"][0]["meeting_id"], id.as_str());
        assert!(found["results"][0]["unnamed_voice_count"].is_null());

        let (code, error) = cli(
            &deps,
            &library,
            &["search", "pricing", "--mode", "keyword", "--needs-names"],
        );
        assert_eq!(code, 1, "{error}");
        assert_eq!(error["error"]["code"], "schema");
        let reply = call(
            &client,
            "search_utterances",
            json!({"query": "pricing", "mode": "keyword", "needs_names": true}),
        )
        .await;
        assert_eq!(reply.is_error, Some(true));
        assert_eq!(reply.structured_content.unwrap()["error"]["code"], "schema");

        let reviews = same_cli(
            &client,
            &root,
            "list_speaker_reviews",
            json!({}),
            &["speakers", "review"],
        )
        .await;
        assert_eq!(reviews["speakers"].as_array().unwrap().len(), 2);
        let people = same_cli(
            &client,
            &root,
            "people_review",
            json!({}),
            &["people", "review"],
        )
        .await;
        assert_eq!(people["identification"].as_array().unwrap().len(), 2);
        assert_eq!(fs::read(&db).unwrap(), original_db);
        assert!(Index::review_upgrade_pending(&library).unwrap());
        fs::set_permissions(&db, Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&lock_file, Permissions::from_mode(0o600)).unwrap();
        drop(lock);
    });
}

#[test]
fn incomplete_writable_backfill_preserves_cli_and_mcp_keyword_hits() {
    with_parity_client(|client, root, id| async move {
        let library = root.join("library");
        let lib = Library::open_existing(&library).unwrap();
        make_legacy_review_index(&library);
        let path = lib.list_meeting_dirs().unwrap()[0].join(broscribe_core::paths::MEETING_JSON);
        let canonical = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{").unwrap();

        let revision = || {
            Index::open_unmigrated(&library)
                .unwrap()
                .read_revision()
                .unwrap()
        };
        let before = revision();
        let (code, found) = cli(
            &deps(&root),
            &library,
            &["search", "pricing", "--mode", "keyword"],
        );
        assert_eq!(code, 0, "{found}");
        assert_eq!(found["results"][0]["meeting_id"], id.as_str());
        assert_eq!(revision(), before);

        let query = json!({"query": "pricing", "mode": "keyword"});
        let found = ok(&client, "search_utterances", query.clone()).await;
        assert_eq!(found["results"][0]["meeting_id"], id.as_str());
        assert_eq!(revision(), before);
        assert!(Index::review_upgrade_pending(&library).unwrap());

        std::fs::write(&path, canonical).unwrap();
        let found = ok(&client, "search_utterances", query).await;
        assert_eq!(found["results"][0]["meeting_id"], id.as_str());
        assert!(!Index::review_upgrade_pending(&library).unwrap());
    });
}

#[test]
fn mcp_speaker_and_people_review_each_backfill_writable_legacy_indexes() {
    with_parity_client(|client, root, _| async move {
        let library = root.join("library");
        for (tool, key) in [
            ("list_speaker_reviews", "speakers"),
            ("people_review", "identification"),
        ] {
            make_legacy_review_index(&library);
            let result = ok(&client, tool, json!({})).await;
            assert_eq!(result[key].as_array().unwrap().len(), 2, "{tool}: {result}");
            assert!(!Index::review_upgrade_pending(&library).unwrap(), "{tool}");
        }
    });
}

#[test]
fn identity_conflict_cli_and_mcp_hide_grouped_and_dismissed_speakers() {
    use broscribe_core::ops::IdentityConflict;
    use broscribe_core::schema::{GroupOrigin, Person, SpeakerGroup};

    with_parity_client(|client, root, id| async move {
        let lib = Library::open_existing(root.join("library")).unwrap();
        let mut meeting = lib.load_meeting(&id).unwrap();
        let kept = SpeakerId::new(1).unwrap();
        let member = SpeakerId::new(2).unwrap();
        let dismissed = SpeakerId::new(3).unwrap();
        meeting
            .speakers
            .push(Speaker::new(dismissed, meeting.speakers[0].track.clone()));
        meeting.speakers[2].review_dismissed_at = Some(meeting.started_at);
        meeting.speaker_groups = vec![SpeakerGroup::new(kept, [kept, member], GroupOrigin::User)];
        let person = Person::new(broscribe_core::PersonId::parse("p-aabbcc").unwrap(), "Ari");
        for speaker in &mut meeting.speakers {
            speaker.identity_conflict = Some(IdentityConflict {
                candidate: Some(person.id.clone()),
                lines: vec![],
                rejected: true,
                unlinked_caption: None,
            });
        }
        let mut notes = Vec::new();
        for sid in [member, dismissed, kept] {
            let speaker = meeting.speaker(sid).unwrap();
            notes.push(
                speaker
                    .identity_conflict
                    .as_ref()
                    .unwrap()
                    .message(sid, &Default::default()),
            );
        }
        meeting.set_review_notes(ReviewSource::SpeakerIdentity, notes);
        // The regular note sits at position 4, behind the stored identity notes.
        meeting.review_notes.rotate_left(1);
        lib.write(|tx| {
            tx.save_person(&person)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();

        let result = ok(&client, "get_meeting", json!({"meeting_id": id})).await;
        let (_, cli) = cli_on(&deps(&root), None, &["show", id.as_str()]);
        for answer in [&result, &cli] {
            let rows = answer["speakers"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            assert!(rows[0]["identity_conflict"].is_object());
            assert!(rows[1]["identity_conflict"].is_null());
            assert!(rows[2]["identity_conflict"].is_null());
            let notes = answer["review_notes"].as_array().unwrap();
            assert_eq!(notes.len(), 2);
            assert_eq!(notes[0]["source"], "reprocess");
            assert_eq!(notes[1]["source"], "speaker_identity");
            assert_eq!(
                notes[1]["text"],
                "Review Voice 1. You ruled out Ari for this speaker."
            );
        }
        let notes = same_cli(
            &client,
            &root,
            "list_meeting_review_notes",
            json!({"meeting_id": id}),
            &["meeting", "review-notes", id.as_str()],
        )
        .await;
        assert_eq!(notes["review_notes"][0]["position"], 4);
        assert_eq!(notes["review_notes"][1]["position"], Value::Null);
        assert_eq!(notes["review_notes"][1]["revision"], Value::Null);
        assert_eq!(result["review_note_positions"], json!([4, null]));
        assert_eq!(result["review_note_revisions"][1], Value::Null);

        let revision = broscribe_core::ops::review_note_revision(&meeting.review_notes[2]);
        let refused = call(
            &client,
            "check_review_note",
            json!({
                "meeting_id": id, "position": 3, "revision": revision,
            }),
        )
        .await;
        assert_eq!(refused.is_error, Some(true));
        let (_, cli) = cli_on(
            &deps(&root),
            None,
            &["meeting", "review-notes", id.as_str(), "--dismiss", "3"],
        );
        let error = &refused.structured_content.unwrap()["error"];
        assert_eq!(error["code"], "speaker_identity_note");
        assert_eq!(cli["error"], *error);
        let saved = lib.load_meeting(&id).unwrap();
        assert_eq!(saved.review_notes, meeting.review_notes);
        assert_eq!(
            saved.speaker(kept).unwrap().identity_conflict,
            meeting.speaker(kept).unwrap().identity_conflict
        );

        let check = |position| {
            json!({
                "meeting_id": id, "position": position, "revision": result["review_note_revisions"][0],
            })
        };
        let wrong_position = call(&client, "check_review_note", check(2)).await;
        assert_eq!(wrong_position.is_error, Some(true));
        assert_eq!(
            wrong_position.structured_content.unwrap()["error"]["code"],
            "review_note_changed"
        );
        assert_eq!(
            ok(&client, "check_review_note", check(4)).await["checked"],
            4
        );
    });
}

#[test]
fn identity_notes_use_current_people_and_voice_labels_on_read() {
    use broscribe_core::ops::IdentityConflict;
    use broscribe_core::schema::Person;

    with_parity_client(|client, root, id| async move {
        let lib = Library::open_existing(root.join("library")).unwrap();
        let mut meeting = lib.load_meeting(&id).unwrap();
        let mut first = Person::new(broscribe_core::PersonId::parse("p-aabbcc").unwrap(), "Ari");
        first.emails.push("ari@example.test".into());
        let mut second = Person::new(broscribe_core::PersonId::parse("p-aabbdd").unwrap(), "Ari");
        second.needs_review = true;
        meeting.speakers[0].identity_conflict = Some(
            serde_json::from_value::<IdentityConflict>(json!({
                "candidate": first.id,
                "lines": [{ "segment_id": 1, "person_id": second.id, "start": 2.0, "end": 3.0 }],
                "rejected": false,
            }))
            .unwrap(),
        );
        let expected = "Review Voice 1. BroScribe found Ari (ari@example.test) and you named these lines Ari (from captions) at 00:00:02.";
        for stale in [
            "Review Voice 1. BroScribe found Ari and you named these lines Ari at 00:00:02.",
            "Review Speaker 1.",
        ] {
            meeting.set_review_notes(ReviewSource::SpeakerIdentity, [stale.into()]);
            lib.write(|tx| {
                tx.save_person(&first)?;
                tx.save_person(&second)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();

            let mcp = ok(&client, "get_meeting", json!({"meeting_id": id})).await;
            let (code, cli) = cli_on(&deps(&root), None, &["show", id.as_str()]);
            assert_eq!(code, 0, "{cli}");
            let list = same_cli(
                &client,
                &root,
                "list_meeting_review_notes",
                json!({"meeting_id": id}),
                &["meeting", "review-notes", id.as_str()],
            )
            .await;
            for answer in [&mcp, &cli, &list] {
                assert_eq!(answer["review_notes"][1]["text"], expected, "{stale}");
            }
            assert_eq!(
                lib.load_meeting(&id).unwrap().review_notes,
                meeting.review_notes
            );
        }
    });
}

#[test]
fn dismissed_cli_and_mcp_use_indexed_candidates_and_pending_canonical_files() {
    with_parity_client(|client, root, id| async move {
        let library = root.join("library");
        let lib = Library::open_existing(&library).unwrap();
        let pending = seed(&library);
        for (meeting_id, indexed) in [(&id, true), (&pending, false)] {
            lib.write(|tx| {
                let mut meeting = tx.load_meeting(meeting_id)?;
                meeting.speakers[0].review_dismissed_at = Some(meeting.started_at);
                tx.save_meeting(&meeting)?;
                if indexed {
                    Index::open(tx.root())?.upsert_meeting(tx, &meeting)?;
                }
                Ok(())
            })
            .unwrap();
        }
        // An unrelated file added outside the writer is not an indexed or
        // journaled candidate. This probes whether the read scans all files.
        let outside_id = lib.new_meeting_id().unwrap();
        let mut outside = lib.load_meeting(&id).unwrap();
        outside.id = outside_id.clone();
        let dir = lib.root().join(broscribe_core::paths::meeting_rel_dir(
            &outside.started_at,
            outside.title.as_deref(),
            &outside.id,
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(broscribe_core::paths::MEETING_JSON),
            serde_json::to_vec(&outside).unwrap(),
        )
        .unwrap();
        assert_eq!(
            broscribe_core::ops::dismissed_speakers(&lib).unwrap().len(),
            3
        );

        let answer = same_cli(
            &client,
            &root,
            "list_speaker_reviews",
            json!({"dismissed": true}),
            &["speakers", "review", "--dismissed"],
        )
        .await;
        assert_eq!(answer["dismissed"], 2);
        let rows = answer["speakers"].as_array().unwrap();
        for expected in [id, pending] {
            assert!(
                rows.iter()
                    .any(|row| row["meeting_id"] == expected.as_str()),
                "{answer}"
            );
        }
    });
}

#[test]
fn people_review_orders_group_members_with_the_active_configuration() {
    use broscribe_core::PersonId;
    use broscribe_core::schema::{Assignment, Suggestion};

    with_parity_client(|client, root, id| async move {
        const MODEL: &str = "synthetic-alternate-embedder";
        Config::update(&root.join("data"), |config| {
            config.profile.speaker_embedding = MODEL.into();
            config.set_review_min_speech_s(1.0)
        })
        .unwrap();
        let lib = Library::open_existing(root.join("library")).unwrap();
        lib.write(|tx| {
            let mut meeting = tx.load_meeting(&id)?;
            meeting.speakers[0].talk_s = 2.0;
            meeting.speakers[1].talk_s = 1.0;
            meeting.speakers[1].assignment = Assignment::Suggested;
            meeting.speakers[1].suggestion = Some(Suggestion {
                person_id: PersonId::parse("p-001234").unwrap(),
                score: 0.7,
            });
            for speaker in &mut meeting.speakers {
                speaker.centroid = Some(Centroid::new(MODEL, &[1.0, 0.0], 1));
            }
            tx.save_meeting(&meeting)?;
            Index::open(tx.root())?.upsert_meeting(tx, &meeting)
        })
        .unwrap();

        let answer = same_cli(
            &client,
            &root,
            "people_review",
            json!({}),
            &["people", "review"],
        )
        .await;
        let groups = answer["identification"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{answer}");
        let occurrences = groups[0]["occurrences"].as_array().unwrap();
        assert_eq!(occurrences.len(), 2, "{answer}");
        assert_eq!(
            occurrences[0]["speaker_id"], "S1",
            "the active minimum keeps the longer voice first"
        );
        assert_eq!(occurrences[1]["speaker_id"], "S2");
    });
}

#[test]
fn mcp_identity_checks_keep_reopen_unconfirm_and_remove_sample() {
    use broscribe_core::schema::{
        Meeting, Person, ProcessingStatus, Source, Speaker, Strength, Voiceprint, VoiceprintKind,
        VoiceprintSource, encode_vector, now,
    };
    use broscribe_core::{MeetingId, PersonId, SpeakerId, ops};

    with_parity_client(|client, root, _| async move {
        let lib = Library::open_existing(root.join("library")).unwrap();
        let model = Config::load(&root.join("data"))
            .unwrap()
            .profile
            .speaker_embedding;
        let person = Person::new(PersonId::parse("p-009901").unwrap(), "Synthetic Robin");
        let other = Person::new(PersonId::parse("p-009902").unwrap(), "Synthetic Jules");
        lib.write(|tx| {
            tx.save_person(&person)?;
            tx.save_person(&other)
        })
        .unwrap();
        let sid = SpeakerId::new(1).unwrap();
        for n in 1..=4 {
            let mid = MeetingId::parse(&format!("m-00990{n}")).unwrap();
            let mut m = Meeting::new(
                mid.clone(),
                Source::Import,
                chrono::DateTime::parse_from_rfc3339("2026-11-02T10:00:00Z").unwrap(),
            );
            m.processing.status = ProcessingStatus::Done;
            let mut s = Speaker::new(sid, "t0");
            s.talk_s = 5.0;
            let vec = if n == 1 { [1.0, 0.0] } else { [0.0, 1.0] };
            s.centroid = Some(Centroid::new(&model, &vec, 1));
            m.speakers.push(s);
            ops::with_index(&lib, |tx, index| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                ops::name_speaker(tx, index, &mid, sid, person.id.as_str(), vec![], &model)?;
                Ok(())
            })
            .unwrap();
        }
        // Give `other` two independent recordings matching m-009901 ([1.0, 0.0]).
        lib.write(|tx| {
            let prints = ["m-009911", "m-009912"]
                .into_iter()
                .map(|m_id| Voiceprint {
                    id: format!("vp-{m_id}"),
                    model: model.clone(),
                    dim: 2,
                    vector_b64: encode_vector(&[1.0, 0.0]),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Confirmation,
                        meeting_id: Some(MeetingId::parse(m_id).unwrap()),
                        sha256: None,
                        start: 0.0,
                        end: 3.0,
                        ranges: Vec::new(),
                        speaker_id: Some(sid),
                        speaker_track: None,
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: now(),
                })
                .collect();
            tx.upsert_voiceprints(&other.id, prints)
        })
        .unwrap();

        // Verify destructive_hint contract on unconfirm_speaker, remove_voice_sample, and edit_meeting_session.
        let tools = client.list_all_tools().await.unwrap();
        for destructive_tool in [
            "unconfirm_speaker",
            "remove_voice_sample",
            "edit_meeting_session",
        ] {
            let tool = tools
                .iter()
                .find(|t| t.name == destructive_tool)
                .unwrap_or_else(|| panic!("missing MCP tool {destructive_tool}"));
            assert_eq!(
                tool.annotations.as_ref().and_then(|a| a.destructive_hint),
                Some(true),
                "{destructive_tool} must advertise destructive_hint = true"
            );
        }

        let checks = ok(
            &client,
            "recheck_identifications",
            json!({"person": person.id}),
        )
        .await;
        assert_eq!(checks["alerts"].as_array().unwrap().len(), 1);
        assert_eq!(
            checks["alerts"][0]["closer_person"]["person_id"],
            other.id.as_str()
        );
        let decision = checks["alerts"][0]["decision"].clone();
        // IDs as the CLI takes them: any case, spaces around them.
        let mut typed = decision.clone();
        typed["meeting_id"] = " m-009901 ".into();
        typed["speaker_id"] = "s1".into();
        let _ = ok(&client, "keep_identification", typed).await;
        let after_keep = ok(
            &client,
            "recheck_identifications",
            json!({"person": person.id}),
        )
        .await;
        assert!(after_keep["alerts"].as_array().unwrap().is_empty());
        assert_eq!(after_keep["kept"].as_array().unwrap().len(), 1);

        let reopened = ok(
            &client,
            "reopen_identification",
            json!({"person": person.id, "meeting_id": " m-009901 ", "speaker_id": "s1"}),
        )
        .await;
        assert_eq!(reopened["reopened"], 1);

        // Preview mode (confirm omitted / false) validates without mutating.
        let preview = ok(
            &client,
            "unconfirm_speaker",
            json!({"meeting_id": "m-009901", "speaker_id": "S1", "person": person.id}),
        )
        .await;
        assert_eq!(preview["preview"], true);
        assert_eq!(
            lib.load_meeting(&MeetingId::parse("m-009901").unwrap())
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            broscribe_core::schema::Assignment::Confirmed
        );

        // Stale fence is refused with speakers_regrouped.
        let stale_res = call(
            &client,
            "unconfirm_speaker",
            json!({
                "meeting_id": "m-009901",
                "speaker_id": "S1",
                "person": person.id,
                "fence": { "speaker_namespace": "", "grouping_revision": "stale-rev" },
                "confirm": true,
            }),
        )
        .await;
        assert_eq!(stale_res.is_error, Some(true));
        let stale_body = stale_res.structured_content.unwrap();
        assert_eq!(stale_body["error"]["code"], "speakers_regrouped");

        // Confirm with exact current speaker revision from get_meeting succeeds.
        let meeting_view = ok(&client, "get_meeting", json!({"meeting_id": "m-009901"})).await;
        let speaker_rev = meeting_view["speakers"][0]["revision"]
            .as_str()
            .unwrap()
            .to_owned();
        let unconfirmed = ok(
            &client,
            "unconfirm_speaker",
            json!({
                "meeting_id": "m-009901",
                "speaker_id": "S1",
                "person": person.id,
                "revision": speaker_rev,
                "confirm": true,
            }),
        )
        .await;
        assert_eq!(unconfirmed["previous_person_id"], person.id.as_str());
        assert_eq!(unconfirmed["samples_removed"], 1);
        assert!(unconfirmed.get("vectors_error").is_none());

        // Add an outlier enrollment sample, keep it, reopen it by sample_id,
        // preview removal, then commit removal via MCP.
        lib.write(|tx| {
            tx.upsert_voiceprints(
                &person.id,
                vec![Voiceprint {
                    id: "vp-mcp-outlier".into(),
                    model: model.clone(),
                    dim: 2,
                    vector_b64: encode_vector(&[1.0, 0.0]),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Enrollment,
                        meeting_id: None,
                        sha256: Some("aa".repeat(32)),
                        start: 0.0,
                        end: 3.0,
                        ranges: Vec::new(),
                        speaker_id: None,
                        speaker_track: None,
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: now(),
                }],
            )
        })
        .unwrap();
        let with_sample = ok(
            &client,
            "recheck_identifications",
            json!({"person": person.id}),
        )
        .await;
        let outlier = with_sample["sample_outliers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["sample_id"] == "vp-mcp-outlier")
            .unwrap();
        let kept_sample = ok(
            &client,
            "keep_sample_outlier",
            json!({
                "person": person.id,
                "sample_id": "vp-mcp-outlier",
                "revision": outlier["revision"],
            }),
        )
        .await;
        assert_eq!(kept_sample["kept"]["sample_id"], "vp-mcp-outlier");
        let reopened_sample = ok(
            &client,
            "reopen_identification",
            json!({"person": person.id, "sample_id": "vp-mcp-outlier"}),
        )
        .await;
        assert_eq!(reopened_sample["reopened"], 1);

        let sample_preview = ok(
            &client,
            "remove_voice_sample",
            json!({"person": person.id, "sample_id": "vp-mcp-outlier"}),
        )
        .await;
        assert_eq!(sample_preview["preview"], true);
        assert!(
            lib.load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-mcp-outlier")
        );

        let removed = ok(
            &client,
            "remove_voice_sample",
            json!({"person": person.id, "sample_id": "vp-mcp-outlier", "confirm": true}),
        )
        .await;
        assert_eq!(removed["sample_id"], "vp-mcp-outlier");
    });
}

#[test]
fn mcp_edit_meeting_session_replays_unconfirm_and_remove_sample_with_confirm_gate() {
    use broscribe_core::{
        MeetingId, PersonId, SpeakerId,
        schema::{
            Assignment, Centroid, Meeting, Person, ProcessingStatus, Source, Speaker, Strength,
            Voiceprint, VoiceprintKind, VoiceprintSource, encode_vector, now,
        },
    };

    with_parity_client(|client, root, _| async move {
        let lib = Library::open_existing(root.join("library")).unwrap();
        let config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        let ana = Person::new(PersonId::parse("p-009801").unwrap(), "Ana Session");
        let sid = SpeakerId::new(1).unwrap();
        let mid = MeetingId::parse("m-009801").unwrap();
        let mut m = Meeting::new(mid.clone(), Source::Import, now());
        m.processing.status = ProcessingStatus::Done;
        m.duration_s = 12.0;
        let mut sp = Speaker::new(sid, "t0");
        sp.talk_s = 10.0;
        sp.centroid = Some(Centroid {
            model: model.clone(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            n_turns: 1,
            ranges: Vec::new(),
        });
        m.speakers.push(sp);
        lib.write(|tx| {
            tx.save_person(&ana)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
        broscribe_core::ops::with_index(&lib, |tx, index| {
            broscribe_core::ops::name_speaker(
                tx,
                index,
                &mid,
                sid,
                ana.id.as_str(),
                Vec::new(),
                &model,
            )
        })
        .unwrap();
        lib.write(|tx| {
            tx.upsert_voiceprints(
                &ana.id,
                vec![Voiceprint {
                    id: "vp-mcp-session-enroll".into(),
                    model: model.clone(),
                    dim: 2,
                    vector_b64: encode_vector(&[0.0, 1.0]),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Enrollment,
                        meeting_id: None,
                        sha256: Some("dd".repeat(32)),
                        start: 0.0,
                        end: 4.0,
                        ranges: Vec::new(),
                        speaker_id: None,
                        speaker_track: None,
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: now(),
                }],
            )
        })
        .unwrap();

        // 1. remove_sample without confirm:true returns read-only preview and leaves sample intact.
        let sample_preview = ok(
            &client,
            "edit_meeting_session",
            json!({
                "edit": {
                    "action": "remove_sample",
                    "person": ana.id,
                    "sample_id": "vp-mcp-session-enroll",
                }
            }),
        )
        .await;
        assert_eq!(sample_preview["result"]["preview"], true);
        assert_eq!(sample_preview["can_undo"], false);
        assert!(
            lib.load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-mcp-session-enroll")
        );

        // 2. remove_sample with confirm:true -> undo -> redo.
        let removed = ok(
            &client,
            "edit_meeting_session",
            json!({
                "edit": {
                    "action": "remove_sample",
                    "person": ana.id,
                    "sample_id": "vp-mcp-session-enroll",
                    "confirm": true,
                }
            }),
        )
        .await;
        assert_eq!(removed["can_undo"], true);
        assert!(
            !lib.load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-mcp-session-enroll")
        );

        let undone = ok(
            &client,
            "edit_meeting_session",
            json!({"edit": {"action": "undo"}}),
        )
        .await;
        assert_eq!(undone["result"], "undone");
        assert!(
            lib.load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-mcp-session-enroll")
        );

        let redone = ok(
            &client,
            "edit_meeting_session",
            json!({"edit": {"action": "redo"}}),
        )
        .await;
        assert_eq!(redone["result"], "redone");
        assert!(
            !lib.load_voiceprints(&ana.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-mcp-session-enroll")
        );

        // 3. unconfirm without confirm:true returns read-only preview; confirm:true -> undo -> redo.
        let unconfirm_preview = ok(
            &client,
            "edit_meeting_session",
            json!({
                "edit": {
                    "action": "unconfirm",
                    "meeting": mid,
                    "speaker": "S1",
                    "person": ana.id,
                }
            }),
        )
        .await;
        assert_eq!(unconfirm_preview["result"]["preview"], true);
        assert_eq!(
            lib.load_meeting(&mid)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::Confirmed
        );

        let unconfirmed = ok(
            &client,
            "edit_meeting_session",
            json!({
                "edit": {
                    "action": "unconfirm",
                    "meeting": mid,
                    "speaker": "S1",
                    "person": ana.id,
                    "confirm": true,
                }
            }),
        )
        .await;
        assert_eq!(unconfirmed["can_undo"], true);
        assert_eq!(
            lib.load_meeting(&mid)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::None
        );

        let _ = ok(
            &client,
            "edit_meeting_session",
            json!({"edit": {"action": "undo"}}),
        )
        .await;
        assert_eq!(
            lib.load_meeting(&mid)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::Confirmed
        );

        let _ = ok(
            &client,
            "edit_meeting_session",
            json!({"edit": {"action": "redo"}}),
        )
        .await;
        assert_eq!(
            lib.load_meeting(&mid)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::None
        );
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_unconfirm_exact_fenced_retry_resumes_grouped_separation() {
    use broscribe_core::{
        MeetingId, PersonId, SpeakerId,
        schema::{
            Assignment, Centroid, GroupOrigin, Meeting, Person, ProcessingStatus, Source, Speaker,
            SpeakerGroup, Strength, Voiceprint, VoiceprintKind, VoiceprintSource, encode_vector,
            now,
        },
    };

    with_parity_client(|client, root, _| async move {
        let lib = Library::open_existing(root.join("library")).unwrap();
        let config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        let ana = Person::new(PersonId::parse("p-009701").unwrap(), "Ana Grouped");
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let mid = MeetingId::parse("m-009701").unwrap();
        let mut m = Meeting::new(mid.clone(), Source::Import, now());
        m.processing.status = ProcessingStatus::Done;
        m.duration_s = 12.0;
        let mut sp1 = Speaker::new(s1, "t0");
        sp1.talk_s = 10.0;
        sp1.assignment = Assignment::Confirmed;
        sp1.person_id = Some(ana.id.clone());
        sp1.centroid = Some(Centroid {
            model: model.clone(),
            dim: 2,
            vector_b64: encode_vector(&[1.0, 0.0]),
            n_turns: 1,
            ranges: Vec::new(),
        });
        let mut sp2 = Speaker::new(s2, "t0");
        sp2.talk_s = 8.0;
        sp2.assignment = Assignment::Auto;
        sp2.person_id = Some(ana.id.clone());
        sp2.centroid = Some(Centroid {
            model: model.clone(),
            dim: 2,
            vector_b64: encode_vector(&[0.0, 1.0]),
            n_turns: 1,
            ranges: Vec::new(),
        });
        m.speakers.extend([sp1, sp2]);
        m.speaker_groups.push(SpeakerGroup {
            id: "G1".into(),
            kept: s1,
            members: vec![s2],
            origin: GroupOrigin::User,
            at: now(),
        });
        lib.write(|tx| {
            tx.save_person(&ana)?;
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
        let loaded = lib.load_meeting(&mid).unwrap();
        let original_fence = broscribe_core::ops::SpeakerFence::of(&loaded);
        let rev_s1 = broscribe_core::ops::speaker_revision(&loaded, loaded.speaker(s1).unwrap());
        let before_state = broscribe_core::ops::SpeakerState::of(loaded.speaker(s1).unwrap());

        lib.write(|tx| {
            tx.upsert_voiceprints(
                &ana.id,
                vec![Voiceprint {
                    id: "vp-s1-grouped".into(),
                    model: model.clone(),
                    dim: 2,
                    vector_b64: encode_vector(&[1.0, 0.0]),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Confirmation,
                        meeting_id: Some(mid.clone()),
                        sha256: None,
                        start: 0.0,
                        end: 4.0,
                        ranges: Vec::new(),
                        speaker_id: Some(s1),
                        speaker_track: None,
                        speaker_namespace: loaded.speaker_namespace.clone(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: now(),
                }],
            )
        })
        .unwrap();

        // Simulate a crash immediately after `save_meeting`: S1 is unconfirmed,
        // S2 was separated, Ana still owns `vp-s1-grouped`, and pending marker exists.
        let mut published = loaded.clone();
        published.speaker_groups.clear();
        let sp = published.speaker_mut(s1).unwrap();
        sp.assignment = Assignment::None;
        sp.person_id = None;
        sp.rejected_person_ids.push(ana.id.clone());
        lib.write(|tx| tx.save_meeting(&published)).unwrap();
        let pending_path = lib
            .root()
            .join(broscribe_core::paths::PEOPLE_DIR)
            .join(".unconfirm-pending.json");
        let pending_json = json!({
            format!("{mid}/{s1}/{ana}", ana = ana.id): {
                "meeting_id": mid,
                "speaker_id": s1,
                "speaker_namespace": loaded.speaker_namespace,
                "previous_person_id": ana.id,
                "affected_speakers": [s1],
                "removed_sample_ids": ["vp-s1-grouped"],
                "model": model,
                "dropped_models": [model],
                "before_state": before_state,
                "original_fence": original_fence,
                "original_revisions": { "S1": rev_s1 },
                "separated": [{
                    "speaker_id": s2,
                    "kept": s1,
                    "reason": "captions",
                    "person_id": ana.id,
                    "message": "S2 was separated"
                }]
            }
        });
        std::fs::write(&pending_path, serde_json::to_vec(&pending_json).unwrap()).unwrap();

        // 1. Preview with exact fence+revision reports `resuming_pending: true`.
        let preview = ok(
            &client,
            "unconfirm_speaker",
            json!({
                "meeting_id": mid,
                "speaker_id": "S1",
                "person": ana.id,
                "fence": original_fence,
                "revision": rev_s1,
                "confirm": false,
            }),
        )
        .await;
        assert_eq!(preview["preview"], true);
        assert_eq!(preview["resuming_pending"], true);

        // 2. Wrong revision is still rejected with `speaker_changed`.
        let stale = call(
            &client,
            "unconfirm_speaker",
            json!({
                "meeting_id": mid,
                "speaker_id": "S1",
                "person": ana.id,
                "fence": original_fence,
                "revision": "wrong-rev",
                "confirm": true,
            }),
        )
        .await;
        assert_eq!(stale.is_error, Some(true));
        assert_eq!(
            stale.structured_content.unwrap()["error"]["code"],
            "speaker_changed"
        );

        // 3. Exact fenced retry completes cleanup and preserves `separated`.
        let resumed = ok(
            &client,
            "unconfirm_speaker",
            json!({
                "meeting_id": mid,
                "speaker_id": "S1",
                "person": ana.id,
                "fence": original_fence,
                "revision": rev_s1,
                "confirm": true,
            }),
        )
        .await;
        assert_eq!(resumed["samples_removed"], 1);
        assert_eq!(resumed["separated"].as_array().unwrap().len(), 1);
        assert_eq!(resumed["separated"][0]["speaker_id"], "S2");
        assert!(!pending_path.exists());
        let remaining = lib.load_voiceprints(&ana.id).unwrap().embeddings;
        assert!(
            !remaining.iter().any(|e| e.id == "vp-s1-grouped"),
            "S1's rejected sample must be removed on retry"
        );
        assert!(
            remaining.iter().all(|e| e.source.speaker_id == Some(s2)),
            "only separated S2's reconciled weak sample may remain: {remaining:?}"
        );
        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_app_language_validates_tags_and_reports_unknown_stored() {
    with_parity_client(|client, root, _| async move {
        let initial = ok(&client, "get_app_language", json!({})).await;
        assert_eq!(initial, json!({ "language": "system" }));

        for tag in ["en-US", "pt-BR", "fr-FR", "system"] {
            let saved = ok(&client, "set_app_language", json!({ "language": tag })).await;
            assert_eq!(saved, json!({ "language": tag }));
            let read = ok(&client, "get_app_language", json!({})).await;
            assert_eq!(read, json!({ "language": tag }));
        }

        // Strict canonical BCP-47 casing on write: lowercase or unsupported tags are rejected.
        for bad in ["de-DE", "en-us"] {
            let args = json!({ "language": bad }).as_object().cloned().unwrap();
            let err = client
                .call_tool(
                    CallToolRequestParams::new("set_app_language".to_owned()).with_arguments(args),
                )
                .await;
            assert!(
                err.as_ref().is_err() || err.as_ref().is_ok_and(|r| r.is_error == Some(true)),
                "expected invalid language {bad:?} to be rejected: {err:?}"
            );
        }

        // Unrecognized stored tag reports `"system"` plus `"stored"` and stays intact across
        // unrelated settings writes until `set_app_language` overwrites it.
        let data = root.join("data");
        std::fs::write(
            Config::path(&data),
            "[mcp]\nenabled = true\ntools = \"all\"\n\n[app]\nlanguage = \"de-DE\"\n",
        )
        .unwrap();
        let read_unknown = ok(&client, "get_app_language", json!({})).await;
        assert_eq!(
            read_unknown,
            json!({ "language": "system", "stored": "de-DE" })
        );

        let _ = ok(&client, "set_theme", json!({ "theme": "dark" })).await;
        let still_unknown = ok(&client, "get_app_language", json!({})).await;
        assert_eq!(
            still_unknown,
            json!({ "language": "system", "stored": "de-DE" })
        );

        let overwritten = ok(&client, "set_app_language", json!({ "language": "pt-BR" })).await;
        assert_eq!(overwritten, json!({ "language": "pt-BR" }));
        assert!(overwritten.get("stored").is_none());

        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_preferred_languages_validates_strictly_and_separates_setup_completion() {
    with_parity_client(|client, root, _| async move {
        let data = root.join("data");

        let initial = ok(&client, "get_preferred_languages", json!({})).await;
        assert_eq!(
            initial,
            json!({"preferred_languages": ["en"], "configured": false})
        );

        let saved = ok(
            &client,
            "set_preferred_languages",
            json!({"languages": ["PT-br", "en", "pt-br", "fr"]}),
        )
        .await;
        assert_eq!(
            saved,
            json!({"preferred_languages": ["pt-BR", "en", "fr"], "configured": true})
        );
        assert!(
            !Config::load(&data)
                .unwrap()
                .setup
                .completed_steps
                .iter()
                .any(|s| s == "languages"),
            "ordinary preference write must not mark setup languages complete"
        );

        let too_many: Vec<String> = (0..=broscribe_core::config::MAX_PREFERRED_LANGUAGES)
            .map(|i| {
                let a = (b'a' + (i / 26) as u8) as char;
                let b = (b'a' + (i % 26) as u8) as char;
                format!("{a}{b}")
            })
            .collect();
        for bad in [
            json!({"languages": []}),
            json!({"languages": ["und"]}),
            json!({"languages": ["auto"]}),
            json!({"languages": ["bad tag"]}),
            json!({"languages": too_many}),
            json!({"languages": vec!["en"; broscribe_core::config::MAX_PREFERRED_LANGUAGES + 1]}),
        ] {
            let reply = call(&client, "set_preferred_languages", bad.clone()).await;
            assert_eq!(reply.is_error, Some(true), "expected error for {bad}");
        }
        let extra = client
            .call_tool(
                CallToolRequestParams::new("set_preferred_languages".to_owned()).with_arguments(
                    json!({"languages": ["en"], "extra": true})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await;
        assert!(
            extra.is_err() || matches!(extra, Ok(ref r) if r.is_error == Some(true)),
            "expected unknown-field rejection: {extra:?}"
        );
        assert_eq!(
            ok(&client, "get_preferred_languages", json!({})).await,
            json!({"preferred_languages": ["pt-BR", "en", "fr"], "configured": true})
        );

        let completed = ok(&client, "complete_setup_step", json!({"step": "languages"})).await;
        assert!(
            completed["completed_steps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s == "languages"),
            "complete_setup_step(languages) should record completion: {completed}"
        );

        client.cancel().await.unwrap();
    });
}

#[test]
fn mcp_use_model_turns_text_embedding_off() {
    with_parity_client(|client, root, _| async move {
        let data = root.join("data");
        let off = ok(
            &client,
            "use_model",
            json!({"role":"text_embedding","id":"off"}),
        )
        .await;
        assert_eq!(off["role"], "text_embedding");
        assert_eq!(off["id"], "off");
        assert_eq!(off["previous"], "multilingual-e5-small");
        assert_eq!(off["changed"], true);
        assert_eq!(off["kind"], "off");
        assert_eq!(Config::load(&data).unwrap().profile.text_embedding, "");

        let back = ok(
            &client,
            "use_model",
            json!({"role":"text_embedding","id":"multilingual-e5-small"}),
        )
        .await;
        assert_eq!(back["previous"], "off");
        assert_eq!(back["changed"], true);
        assert_eq!(
            Config::load(&data).unwrap().profile.text_embedding,
            "multilingual-e5-small"
        );
        client.cancel().await.unwrap();
    });
}
