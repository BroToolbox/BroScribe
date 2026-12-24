//! `transcript translate` and `transcript --translation`: the stored
//! translation is read per segment, a line edited since is flagged and shown
//! in the original language, and a request is refused cleanly without a
//! consented provider or with an invalid tag (exercised in process; the
//! provider calls themselves are covered in `broscribe-pipeline`).

use std::ffi::OsString;
use std::path::Path;

use broscribe_cli::run_with_input;
use broscribe_core::activity::{ActivityVerb, snapshot};
use broscribe_core::index::Index;
use broscribe_core::maintenance::ModeLease;
use broscribe_core::queue::{JobState, Queue, TRANSLATE_KIND, translate_job_key};
use broscribe_core::schema::{
    Meeting, ProcessingStatus, Segment, Source, Speaker, Track, TrackRole, TranscriptTranslation,
    TranslatedSegment, sha256_hex,
};
use broscribe_core::translation::source_fingerprint;
use broscribe_core::{Library, SpeakerId};
use serde_json::Value;

fn seed(lib_dir: &Path) -> String {
    let lib = Library::open(lib_dir).unwrap();
    let id = lib.new_meeting_id().unwrap();
    let started = chrono::DateTime::parse_from_rfc3339("2026-10-05T14:00:00-03:00").unwrap();
    let mut m = Meeting::new(id.clone(), Source::Import, started);
    m.title = Some("Budget sync".into());
    m.duration_s = 10.0;
    m.tracks = vec![Track {
        id: "mixed".into(),
        role: TrackRole::Mixed,
    }];
    for n in 1..=2 {
        m.speakers
            .push(Speaker::new(SpeakerId::new(n).unwrap(), "mixed"));
    }
    for (i, (spk, start, text)) in [
        (1, 0.0, "The budget is approved"),
        (2, 5.0, "Then we start in March"),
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
    m.processing.status = ProcessingStatus::Done;
    m.translations.insert(
        "pt-BR".into(),
        TranscriptTranslation {
            target_lang: "pt-BR".into(),
            provider: "synthetic".into(),
            destination: None,
            model: Some("synthetic-model".into()),
            translated_at: broscribe_core::schema::now(),
            source_fingerprint: source_fingerprint(&m),
            segments: m
                .segments
                .iter()
                .map(|s| TranslatedSegment {
                    segment_id: s.id,
                    track: s.track.clone(),
                    start: s.start,
                    end: s.end,
                    source_text_sha256: sha256_hex(s.text.as_bytes()),
                    text: format!("pt:{}", s.text),
                })
                .collect(),
        },
    );
    lib.write(|tx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
    id.as_str().to_owned()
}

fn run(tmp: &Path, args: &[&str]) -> (bool, Value, String, String) {
    let mut argv: Vec<OsString> = vec![
        "broscribe".into(),
        "--json".into(),
        "--library".into(),
        tmp.join("lib").into_os_string(),
    ];
    argv.extend(args.iter().map(OsString::from));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = run_with_input(
        argv,
        &broscribe_cli::Deps::fake(tmp),
        None,
        &mut out,
        &mut err,
    );
    let text = String::from_utf8(out).unwrap();
    (
        code == 0,
        serde_json::from_str(&text).unwrap_or(Value::Null),
        text,
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn translation_is_read_per_segment_and_flags_changed_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp = tmp.path();
    let id = seed(&tmp.join("lib"));
    let (ok, v, _, _) = run(tmp, &["transcript", &id, "--translation", "PT-br"]);
    assert!(ok, "{v}");
    assert_eq!(v["translation"]["lang"], "pt-BR");
    assert_eq!(v["translation"]["provider"], "synthetic");
    assert_eq!(v["translation"]["stale_segments"], 0);
    assert_eq!(v["segments"][0]["text"], "The budget is approved");
    assert_eq!(v["segments"][0]["translation"], "pt:The budget is approved");
    assert_eq!(v["segments"][1]["translation"], "pt:Then we start in March");
    // Without the flag the reading is unchanged.
    let (_, plain, _, _) = run(tmp, &["transcript", &id]);
    assert!(plain.get("translation").is_none());
    assert!(plain["segments"][0].get("translation").is_none());

    // An edit after translating: that line falls back, the other stays.
    let lib = Library::open_existing(tmp.join("lib")).unwrap();
    lib.write(|tx| {
        tx.update_meeting(&id.parse().unwrap(), |m| {
            m.segments[1].text = "Then we start in April".into();
            Ok(())
        })
        .map(|_| ())
    })
    .unwrap();
    let (ok, v, _, err) = run(tmp, &["transcript", &id, "--translation", "pt-BR"]);
    assert!(ok, "{v}");
    assert_eq!(v["translation"]["stale_segments"], 1);
    assert_eq!(v["segments"][0]["translation"], "pt:The budget is approved");
    assert!(v["segments"][1].get("translation").is_none());
    assert_eq!(v["segments"][1]["translation_stale"], true);
    assert!(err.contains("1 line(s) changed"), "{err}");

    // Missing translation and invalid tags are clean errors.
    let (ok, v, _, _) = run(tmp, &["transcript", &id, "--translation", "fr"]);
    assert!(!ok);
    assert_eq!(v["error"]["code"], "not_found");
    let (ok, v, _, _) = run(tmp, &["transcript", &id, "--translation=-h"]);
    assert!(!ok);
    assert_eq!(v["error"]["code"], "invalid_input");
}

#[test]
fn a_translation_request_needs_a_valid_tag_and_a_consented_provider() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp = tmp.path();
    let id = seed(&tmp.join("lib"));
    for bad in ["--to=-h", "--to=pt_BR", "--to=", "--to=klingon"] {
        let (ok, v, _, _) = run(tmp, &["transcript", "translate", &id, bad]);
        assert!(!ok, "{bad}: {v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{bad}");
    }
    // No provider is enabled: nothing is queued or sent.
    for queue in [false, true] {
        let mut args = vec!["transcript", "translate", &id, "--to", "es"];
        if queue {
            args.push("--queue");
        }
        let (ok, v, _, _) = run(tmp, &args);
        assert!(!ok, "{v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    }
    let lib = Library::open_existing(tmp.join("lib")).unwrap();
    assert!(
        Queue::open(lib.root())
            .unwrap()
            .list(TRANSLATE_KIND)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn retry_expect_providers_refuses_when_destination_changes() {
    use broscribe_core::config::{Config, ProviderConfig};
    use broscribe_models::llm::ProviderRegistry;
    use broscribe_models::outbound::llm_confirmation;

    let tmp = tempfile::tempdir().unwrap();
    let tmp = tmp.path();
    let id = seed(&tmp.join("lib"));
    let data = tmp.join("data");
    std::fs::create_dir_all(&data).unwrap();

    let registry = ProviderRegistry::load(&data).unwrap();
    let mut cfg = Config::default();
    cfg.providers.insert(
        "openai-http".into(),
        ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("model-v1".into()),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            ..Default::default()
        },
    );
    cfg.save(&data).unwrap();
    let (_, token) = llm_confirmation(&cfg, &registry, Some("openai-http")).unwrap();

    // Change the model (and thus destination confirmation) before retrying:
    // `--expect-providers` must refuse with `preview_changed` and queue nothing.
    cfg.providers.get_mut("openai-http").unwrap().model = Some("model-v2".into());
    cfg.save(&data).unwrap();
    let (ok, v, _, _) = run(
        tmp,
        &[
            "transcript",
            "translate",
            &id,
            "--to=es",
            "--queue",
            "--provider",
            "openai-http",
            "--expect-providers",
            &token,
        ],
    );
    assert!(!ok, "{v}");
    assert_eq!(v["error"]["code"], "preview_changed", "{v}");

    // Matching `--expect-providers` queues cleanly with the pinned provider.
    let (_, updated) = llm_confirmation(&cfg, &registry, Some("openai-http")).unwrap();
    let (ok, v, _, _) = run(
        tmp,
        &[
            "transcript",
            "translate",
            &id,
            "--to=es",
            "--queue",
            "--provider",
            "openai-http",
            "--expect-providers",
            &updated,
        ],
    );
    assert!(ok, "{v}");
    assert_eq!(v["queued"], true);
    assert_eq!(v["provider"], "openai-http");
    assert_eq!(v["model"], "model-v2");
    let jobs = Queue::open(tmp.join("lib"))
        .unwrap()
        .list(TRANSLATE_KIND)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].input["model"], "model-v2");
}

#[test]
fn activity_repairs_the_published_interactive_run_locally() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp = tmp.path();
    let root = tmp.join("lib");
    let id = seed(&root).parse().unwrap();
    let data = tmp.join("data");
    drop(ModeLease::acquire(&data, ModeLease::DEFAULT_WAIT).unwrap());
    let lib = Library::open_existing(&root)
        .unwrap()
        .with_cleanup_profile(&data);
    let queue = Queue::open(&root).unwrap();
    let probe = broscribe_cli::Deps::fake(tmp).process;
    let job = lib
        .write(|tx| {
            queue.restart_finished(
                tx,
                TRANSLATE_KIND,
                &translate_job_key(&id, "pt-BR"),
                serde_json::json!({"meeting_id": id, "lang": "pt-BR", "interactive": true}),
            )
        })
        .unwrap();
    let lease = queue.claim(&lib, &job, probe.as_ref()).unwrap().unwrap();
    let run_token = lease.claimed_job().generation_run.clone().unwrap();
    // Saving the canonical receipt without an index update leaves pending repair.
    let meeting = lib
        .write(|tx| {
            tx.update_meeting(&id, |meeting| {
                meeting
                    .published_generation_runs
                    .insert(job.to_string(), run_token.clone());
                Ok(())
            })
        })
        .unwrap();
    lease.fail(&lib, "simulated index update failure").unwrap();
    lease.release(&lib).unwrap();
    let failed = queue.get(&job).unwrap();
    assert!(!failed.claimable_state());
    assert!(!Index::health(&root).unwrap().is_current());

    let activity = snapshot(&lib, probe.as_ref(), broscribe_core::schema::now()).unwrap();
    let row = activity
        .items
        .iter()
        .find(|row| row.id == job.as_str())
        .unwrap();
    let retry = row
        .actions
        .iter()
        .find(|a| a.verb == ActivityVerb::Retry)
        .unwrap();
    let command = retry.command.as_ref().unwrap();
    let args: Vec<_> = command.iter().map(String::as_str).collect();
    assert_eq!(
        args,
        [
            "queue",
            "repair-translation",
            job.as_str(),
            "--run",
            run_token.as_str()
        ]
    );

    let foreign = lib.clone().with_cleanup_profile(&tmp.join("other-profile"));
    let foreign_activity =
        snapshot(&foreign, probe.as_ref(), broscribe_core::schema::now()).unwrap();
    let foreign_row = foreign_activity
        .items
        .iter()
        .find(|row| row.id == job.as_str())
        .unwrap();
    assert!(
        foreign_row
            .actions
            .iter()
            .all(|a| a.verb != ActivityVerb::Retry)
    );
    assert!(
        foreign_row
            .progress
            .words
            .contains("another or unconfirmed BroScribe profile")
    );

    let (ok, reply, _, _) = run(
        tmp,
        &[
            "queue",
            "repair-translation",
            job.as_str(),
            "--run",
            "older-run",
        ],
    );
    assert!(!ok, "{reply}");
    assert_eq!(reply["error"]["code"], "generation_changed");
    assert_eq!(queue.get(&job).unwrap(), failed);

    // The explicit library lets local repair proceed with unreadable settings.
    std::fs::write(data.join("config.toml"), b"[").unwrap();
    std::fs::write(data.join("models.toml"), b"[").unwrap();
    let (ok, reply, _, err) = run(tmp, &args);
    assert!(ok, "{reply}, {err}");
    assert_eq!(reply["repaired"], true);
    let completed = queue.get(&job).unwrap();
    assert_eq!(completed.state, JobState::Done);
    assert_eq!(completed.generation_run, failed.generation_run);
    assert_eq!(completed.attempts, failed.attempts);
    assert_eq!(lib.load_meeting(&id).unwrap(), meeting);
    assert!(Index::health(&root).unwrap().is_current());

    // A later edit can leave the index stale before the Done job is cleaned up.
    lib.write(|tx| {
        tx.update_meeting(&id, |meeting| {
            meeting.set_user_title(Some("Revised title".into()));
            Ok(())
        })
    })
    .unwrap();
    assert!(!Index::health(&root).unwrap().is_current());
    let (ok, reply, _, err) = run(tmp, &args);
    assert!(ok, "{reply}, {err}");
    assert!(Index::health(&root).unwrap().is_current());
    assert_eq!(queue.get(&job).unwrap(), completed);

    // Reprocessing clears the translation but retains the run receipt.
    lib.write(|tx| {
        tx.update_meeting(&id, |meeting| {
            meeting.translations.clear();
            Ok(())
        })
    })
    .unwrap();
    let (ok, reply, _, _) = run(tmp, &args);
    assert!(!ok, "{reply}");
    assert_eq!(reply["error"]["code"], "stale_transcript");
    assert_eq!(queue.get(&job).unwrap(), completed);
}
