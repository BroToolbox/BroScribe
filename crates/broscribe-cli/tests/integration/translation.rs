//! `transcript translate` and `transcript --translation`: the stored
//! translation is read per segment, a line edited since is flagged and shown
//! in the original language, and a request is refused cleanly without a
//! consented provider or with an invalid tag (exercised in process; the
//! provider calls themselves are covered in `broscribe-pipeline`).

use std::ffi::OsString;
use std::path::Path;

use broscribe_cli::run_with_input;
use broscribe_core::index::Index;
use broscribe_core::queue::{Queue, TRANSLATE_KIND};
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
    let code = run_with_input(argv, &crate::fake_deps(tmp), None, &mut out, &mut err);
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
}
