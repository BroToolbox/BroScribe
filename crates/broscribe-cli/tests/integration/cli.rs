//! CLI integration: `run` in process with fake models, a synthetic WAV and
//! temporary library and data folders (no real data).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use broscribe_cli::{Deps, run_isolated as run};
use broscribe_core::config::{CONFIRM_MAX_CAPTURE_S, CONFIRM_MIN_SPEECH_S, Config};
use broscribe_core::lock::LibraryLock;
use broscribe_core::queue::{CONFIRM_KIND, JobState, Queue};
use broscribe_core::{Library, MeetingId, PersonId};
use broscribe_models::DiarSegment;
use broscribe_models::fakes::{FakeModelProvider, sine};
use broscribe_pipeline::worker::wav_16k_bytes;
use broscribe_platform::DecoderChain;
use broscribe_platform::fakes::{
    FakeMicCapture, FakePaths, FakeProcessProbe, wait_for_queued_writer,
};
use broscribe_platform::symphonia_decoder::SymphoniaDecoder;
use serde_json::Value;

/// Resolves `paths` without reading ambient `BROSCRIBE_DATA_DIR` /
/// `BROSCRIBE_LIBRARY` so in-process CLI tests stay isolated to `FakePaths`.
fn resolve_paths(
    paths: &dyn broscribe_platform::AppPaths,
) -> broscribe_core::Result<broscribe_platform::ResolvedPaths> {
    broscribe_platform::paths::resolve_paths_from(paths, |_| None)
}

#[path = "cli/forget_cleanup.rs"]
mod forget_cleanup;

/// Writes 16-bit PCM mono WAV at 16 kHz.
fn write_wav(path: &Path, samples: &[f32]) {
    std::fs::write(path, wav_16k_bytes(samples).unwrap()).unwrap();
}

fn silence(seconds: f64) -> Vec<f32> {
    vec![0.0; (seconds * 16_000.0) as usize]
}

/// Two synthetic voices (200 Hz, then 440 Hz) separated by silence.
fn conversation() -> Vec<f32> {
    let mut a = silence(0.5);
    a.extend(sine(200.0, 4.0, 0.5));
    a.extend(silence(1.0));
    a.extend(sine(440.0, 4.0, 0.5));
    a.extend(silence(0.5));
    a
}

pub(super) fn conversation_wav_bytes() -> &'static [u8] {
    static WAV: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    WAV.get_or_init(|| wav_16k_bytes(&conversation()).unwrap())
}

type ToneWavCache =
    std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u32, std::sync::Arc<Vec<u8>>>>>;

fn cached_tone_wav(
    cache: &ToneWavCache,
    freq: f32,
    build: impl FnOnce() -> Vec<f32>,
) -> std::sync::Arc<Vec<u8>> {
    let map = cache.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let key = freq.to_bits();
    if let Some(bytes) = map.lock().unwrap().get(&key) {
        return std::sync::Arc::clone(bytes);
    }
    let bytes = std::sync::Arc::new(wav_16k_bytes(&build()).unwrap());
    let mut guard = map.lock().unwrap();
    std::sync::Arc::clone(guard.entry(key).or_insert(bytes))
}

fn schedule() -> Vec<DiarSegment> {
    vec![
        DiarSegment {
            start_s: 0.5,
            end_s: 4.5,
            speaker: 0,
        },
        DiarSegment {
            start_s: 5.5,
            end_s: 9.5,
            speaker: 1,
        },
    ]
}

fn synthetic_deps(tmp: &Path) -> Deps {
    Deps {
        models: Box::new(FakeModelProvider {
            asr_words: vec!["pricing".into(), "roadmap".into(), "review".into()],
            schedule: schedule(),
            embed_dim: 16,
        }),
        decoder: DecoderChain::new(vec![Box::new(SymphoniaDecoder::new())]),
        mic: Box::new(fake_mic()),
        ..Deps::fake(tmp)
    }
}

struct Fixture {
    tmp: tempfile::TempDir,
    deps: Deps,
}

impl Fixture {
    fn new() -> Self {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let tmp = tempfile::tempdir_in(broscribe_platform::plain_verbatim(&parent)).unwrap();
        std::fs::create_dir_all(tmp.path().join("in")).unwrap();
        let deps = Deps {
            paths: Box::new(FakePaths::new(tmp.path().join("root"))),
            ..synthetic_deps(tmp.path())
        };
        Self { tmp, deps }
    }

    fn lib(&self) -> PathBuf {
        self.tmp.path().join("lib")
    }

    fn wav(&self, name: &str) -> PathBuf {
        let p = self.tmp.path().join("in").join(name);
        std::fs::write(&p, conversation_wav_bytes()).unwrap();
        p
    }

    /// Change one sample so imports with different markers never deduplicate.
    fn import_distinct(&self, name: &str, marker: f32) -> MeetingId {
        let path = self.tmp.path().join("in").join(name);
        let mut samples = conversation();
        samples[0] = marker;
        write_wav(&path, &samples);
        MeetingId::parse(
            self.json(&["import", path.to_str().unwrap()])["meeting_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    }

    /// Runs `broscribe --library <lib> <args…>`.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        self.run_input(args, None)
    }

    /// [`Fixture::run`] with `stdin` injected; `binary_stdin_readers_smoke` pipes it for real.
    fn run_stdin(&self, args: &[&str], stdin: &str) -> (i32, String, String) {
        self.run_input(args, Some(stdin.to_owned()))
    }

    fn run_input(&self, args: &[&str], input: Option<String>) -> (i32, String, String) {
        let lib = self.lib();
        let mut argv: Vec<OsString> = vec!["broscribe".into(), "--library".into(), lib.into()];
        argv.extend(args.iter().map(OsString::from));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = broscribe_cli::run_with_input(argv, &self.deps, input, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    /// Runs with `--json` and parses stdout; panics unless the exit code is 0.
    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let (code, out, err) = self.run(&all);
        assert_eq!(code, 0, "{args:?} failed: {out}{err}");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}"))
    }

    /// [`Fixture::json`] with `stdin` injected.
    fn json_stdin(&self, args: &[&str], stdin: &str) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let (code, stdout, stderr) = self.run_stdin(&all, stdin);
        assert_eq!(code, 0, "{args:?} failed: {stdout}{stderr}");
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {stdout}"))
    }

    fn data_dir(&self) -> PathBuf {
        resolve_paths(self.deps.paths.as_ref()).unwrap().data_dir
    }

    fn cache_dir(&self) -> PathBuf {
        resolve_paths(self.deps.paths.as_ref()).unwrap().cache_dir
    }

    /// Sets `setup.voice_session` as the app does.
    fn set_session(&self, id: Option<&str>) {
        let dir = self.data_dir();
        let mut c = Config::load(&dir).unwrap();
        c.setup.voice_session = id.map(str::to_owned);
        c.save(&dir).unwrap();
    }

    /// A 20 s "read passage" in one voice (200 Hz) between short silences.
    fn passage_wav(&self, name: &str, freq: f32) -> PathBuf {
        static CACHE: ToneWavCache = ToneWavCache::new();
        let p = self.tmp.path().join("in").join(name);
        let bytes = cached_tone_wav(&CACHE, freq, || {
            let mut a = silence(0.5);
            a.extend(sine(freq, 21.0, 0.5));
            a.extend(silence(0.5));
            a
        });
        std::fs::write(&p, bytes.as_slice()).unwrap();
        p
    }

    /// A 9 s confirmation: over the minimum detected speech, under the
    /// reading's ten-second `short_speech` warning.
    fn phrase_wav(&self, name: &str, freq: f32) -> PathBuf {
        static CACHE: ToneWavCache = ToneWavCache::new();
        let p = self.tmp.path().join("in").join(name);
        let bytes = cached_tone_wav(&CACHE, freq, || sine(freq, 9.0, 0.5));
        std::fs::write(&p, bytes.as_slice()).unwrap();
        p
    }

    fn library(&self) -> Library {
        Library::open_existing(self.lib())
            .unwrap()
            .with_cleanup_profile(&self.data_dir())
            .with_playback_cache(&broscribe_platform::stable_path(&self.cache_dir()))
    }
}

#[test]
fn library_meeting_and_transcript_filters_share_the_same_source_and_app() {
    use broscribe_core::schema::{Meeting, ProcessingStatus, Segment, Source, now};
    let fixture = Fixture::new();
    let library = Library::open(fixture.lib()).unwrap();
    let mut expected = None;
    for (source, app) in [(Source::Recording, "zoom"), (Source::Import, "teams")] {
        let mut meeting = Meeting::new(MeetingId::random(), source, now());
        meeting.title = Some("Synthetic orbit".into());
        meeting.app = Some(app.into());
        meeting.processing.status = ProcessingStatus::Done;
        meeting.segments.push(Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: 1,
            track: "mic".into(),
            speaker: None,
            start: 0.0,
            end: 1.0,
            text: "Synthetic orbit".into(),
            words: vec![],
        });
        meeting.duration_s = 1.0;
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        if source == Source::Recording {
            expected = Some(meeting.id);
        }
    }
    let expected = expected.unwrap();
    let meetings = fixture.json(&["meetings", "--app", "ZOOM", "--source", "recorded"]);
    let hits = meetings["meetings"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["meeting_id"], expected.as_str());
    assert_eq!(hits[0]["processing_status"], "done");
    assert_eq!(hits[0]["participant_count"], 0);
    let transcript = fixture.json(&[
        "search", "orbit", "--mode", "keyword", "--app", "zoom", "--source", "recorded",
    ]);
    assert_eq!(transcript["results"].as_array().unwrap().len(), 1);
    assert_eq!(transcript["results"][0]["meeting_id"], expected.as_str());
    let mismatch = fixture.json(&["meetings", "--app", "zoom", "--source", "imported"]);
    assert!(mismatch["meetings"].as_array().unwrap().is_empty());
}

#[track_caller]
fn assert_maintenance_busy(f: &Fixture) {
    let (code, out, _) = f.run(&["maintenance", "enable", "--json"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["error"]["code"],
        "maintenance_busy"
    );
}

#[test]
fn maintenance_refuses_active_clients_and_unreadable_admission_without_changing_mode() {
    use broscribe_core::maintenance::{Mode, ModeLease};
    let f = Fixture::new();
    let lease = ModeLease::acquire(&f.data_dir(), Duration::ZERO).unwrap();
    assert_maintenance_busy(&f);
    assert_eq!(lease.mode(), Mode::Normal);
    drop(lease);
    let admission = broscribe_ipc::install_admission::Persisted::path(&f.data_dir());
    broscribe_platform_native::ipc::ensure_private_dir(admission.parent().unwrap()).unwrap();
    std::fs::write(&admission, b"damaged").unwrap();
    let (code, _, _) = f.run(&["maintenance", "enable", "--json"]);
    assert_eq!(code, 1);
    assert!(!f.data_dir().join("maintenance.request").exists());
}

#[test]
fn maintenance_denies_index_provider_and_write_commands_before_config_or_library_access() {
    let f = Fixture::new();
    f.json(&["maintenance", "enable"]);
    std::fs::write(f.data_dir().join("config.toml"), b"invalid = [").unwrap();
    for args in [
        vec!["meetings"],
        vec!["search", "synthetic"],
        vec!["people"],
        vec!["models", "list"],
        vec!["providers", "list"],
        vec!["queue", "work"],
        vec!["export", "m-synthetic", "--out", "private.txt"],
        vec!["export", "m-synthetic", "--spec-stdin"],
        vec!["update", "check"],
    ] {
        let mut command = vec!["--json"];
        command.extend(args);
        let (code, out, _) = f.run(&command);
        assert_eq!(code, 1, "{command:?}: {out}");
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["error"]["code"],
            "maintenance",
            "{command:?}"
        );
    }
    assert!(!f.lib().exists());
    assert!(!f.cache_dir().exists());
    let status = f.json(&["maintenance", "status"]);
    assert_eq!(status["configured_mode"], "maintenance");
    assert_eq!(status["inventory"], "unassessed");
    assert_eq!(status["agent"]["observation"], "absent");
    f.json(&["maintenance", "disable"]);
    assert!(!f.data_dir().join("maintenance.request").exists());
}

#[test]
fn offline_maintenance_distinguishes_ended_holds_from_durable_update_work() {
    let f = Fixture::new();
    let path = broscribe_ipc::install_admission::Persisted::path(&f.data_dir());
    broscribe_platform_native::ipc::ensure_private_dir(path.parent().unwrap()).unwrap();
    for held in [
        None,
        Some(broscribe_ipc::InstallHold {
            fence: 9,
            durable: false,
        }),
    ] {
        let record = broscribe_ipc::install_admission::Persisted {
            last_fence: 9,
            held,
        };
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        f.json(&["maintenance", "enable"]);
        f.json(&["maintenance", "disable"]);
    }
    let record = broscribe_ipc::install_admission::Persisted {
        last_fence: 9,
        held: Some(broscribe_ipc::InstallHold {
            fence: 9,
            durable: true,
        }),
    };
    let bytes = serde_json::to_vec(&record).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    assert_maintenance_busy(&f);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(!f.data_dir().join("maintenance.request").exists());
    std::fs::remove_file(&path).unwrap();
    let handoff = broscribe_update_runner::Handoff {
        schema: broscribe_update_runner::Handoff::SCHEMA,
        data_dir: f.data_dir(),
        executable: f.tmp.path().join("synthetic-cli"),
        installation_root: f.tmp.path().join("synthetic-installation"),
        protected_paths: Vec::new(),
        profile_dirs: Vec::new(),
        config_base: PathBuf::new(),
        agent_library: None,
        contained_paths: Vec::new(),
        wait_pids: Vec::new(),
        fence: 9,
        action: broscribe_update_runner::HandoffAction::Recover,
    };
    handoff.save().unwrap();
    assert_maintenance_busy(&f);
    assert_eq!(
        broscribe_update_runner::Handoff::load(&f.data_dir()).unwrap(),
        Some(handoff)
    );
    assert!(!f.data_dir().join("maintenance.request").exists());
}

fn speaker_names(show: &Value) -> Vec<(String, String)> {
    show["speakers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_owned(),
                s["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn import_search_name_rebuild_forget_tag() {
    let f = Fixture::new();
    let wav = f.wav("weekly-sync.wav");

    let (code, output, notices) = f.run(&[
        "--json",
        "import",
        wav.to_str().unwrap(),
        "--title",
        "Weekly sync",
        "--lang",
        "en",
    ]);
    assert_eq!(code, 0, "{output}{notices}");
    let imported: Value = serde_json::from_str(&output).unwrap();
    // Pipeline callbacks belong to this invocation's injected stream,
    // never process-global stderr or the machine-readable result. The
    // notice may name the canonical path (Windows runners' TEMP is an 8.3
    // short name such as RUNNER~1, shown as \\?\C:\Users\runneradmin).
    let canonical = std::fs::canonicalize(&wav).unwrap();
    assert!(
        notices.contains(wav.to_str().unwrap()) || notices.contains(canonical.to_str().unwrap()),
        "{notices}"
    );
    assert!(!output.contains("decoding"), "{output}");
    let id = imported["meeting_id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("m-"));
    assert!(
        imported["notes"][0].as_str().unwrap().contains("no effect"),
        "Parakeet ignores --lang: {imported}"
    );

    let found = f.json(&["search", "pricing"]);
    let results = found["results"].as_array().unwrap();
    assert!(!results.is_empty(), "{found}");
    assert_eq!(results[0]["meeting_id"], id.as_str());
    assert!(
        results[0]["timestamp"]
            .as_str()
            .unwrap()
            .starts_with("00:00:")
    );

    let (code, text, _) = f.run(&["transcript", &id]);
    assert_eq!(code, 0);
    assert!(text.contains("pricing"), "{text}");
    assert!(text.lines().all(|l| l.starts_with("[00:00:")), "{text}");

    let show = f.json(&["show", &id]);
    let speakers = speaker_names(&show);
    assert!(speakers.len() >= 2, "{show}");
    let first = speakers[0].0.clone();

    let named = f.json(&["speakers", "name", &id, &first, "Ana Example"]);
    assert_eq!(named["created"], true);
    assert_eq!(named["person_name"], "Ana Example");
    let person_id = named["person_id"].as_str().unwrap().to_owned();

    let transcript = f.json(&["transcript", &id, "--speaker", "Ana Example"]);
    let segs = transcript["segments"].as_array().unwrap();
    assert!(!segs.is_empty());
    assert!(segs.iter().all(|s| s["speaker_name"] == "Ana Example"));
    assert!(segs.iter().all(|s| s["speaker"] == first.as_str()));

    // Rebuilding the index from the files gives the same answers.
    let before_search = f.json(&["search", "pricing"]);
    let before_show = speaker_names(&f.json(&["show", &id]));
    let before_people = f.json(&["people"]);
    std::fs::remove_dir_all(f.lib().join(".index")).unwrap();
    let rebuilt = f.json(&["index", "rebuild"]);
    assert_eq!(rebuilt["meetings"], 1);
    assert_eq!(f.json(&["search", "pricing"]), before_search);
    assert_eq!(speaker_names(&f.json(&["show", &id])), before_show);
    assert_eq!(f.json(&["people"]), before_people);
    assert!(before_show.iter().any(|(_, n)| n == "Ana Example"));

    let person = f.json(&["people", "show", "Ana Example"]);
    assert_eq!(person["id"], person_id.as_str());
    assert!(!person["voiceprints"].as_array().unwrap().is_empty());

    let forgot = f.json(&["people", "forget-voice", "Ana Example", "--yes"]);
    assert_eq!(forgot["voiceprints_deleted"], true);
    let person = f.json(&["people", "show", &person_id]);
    assert!(person["voiceprints"].as_array().unwrap().is_empty());
    // The name stays.
    assert!(
        speaker_names(&f.json(&["show", &id]))
            .iter()
            .any(|(_, n)| n == "Ana Example")
    );

    let tagged = f.json(&["tag", &id, "+decision", "+pricing", "-pricing"]);
    assert_eq!(tagged["tags"], serde_json::json!(["decision"]));
    let by_tag = f.json(&["search", "pricing", "--tag", "decision"]);
    assert!(!by_tag["results"].as_array().unwrap().is_empty());
    let other = f.json(&["search", "pricing", "--tag", "other"]);
    assert!(other["results"].as_array().unwrap().is_empty());
    let since = f.json(&[
        "search",
        "pricing",
        "--since",
        "30d",
        "--until",
        "2999-01-01",
    ]);
    assert_eq!(since["results"], by_tag["results"]);

    // Errors carry stable codes.
    let (code, out, _) = f.run(&["--json", "show", "m-000000"]);
    assert_eq!(code, 1);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["error"]["code"], "not_found");
    // `--handling move` takes the file into the library.
    let moved = f.tmp.path().join("in").join("moved.wav");
    let mut audio = conversation();
    audio.extend(silence(1.0));
    write_wav(&moved, &audio);
    let v = f.json(&["import", moved.to_str().unwrap(), "--handling", "move"]);
    assert_eq!(v["already_exists"], false, "{v}");
    assert!(!moved.exists());
    let m = Library::open_existing(f.lib())
        .unwrap()
        .load_meeting(&MeetingId::parse(v["meeting_id"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(
        m.recording.unwrap().handling,
        broscribe_core::schema::Handling::Move
    );
}

#[test]
fn library_busy_when_the_lock_is_held() {
    let f = Fixture::new();
    let wav = f.wav("a.wav");
    let id = f.json(&["import", wav.to_str().unwrap()])["meeting_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let guard = LibraryLock::acquire(&f.lib(), Duration::ZERO).unwrap();
    let (code, out, _) = f.run(&["--json", "tag", &id, "+x"]);
    assert_eq!(code, 1);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["error"]["code"], "library_busy", "{out}");
    // Reads never take the lock.
    let shown = f.json(&["show", &id]);
    drop(guard);
    assert_eq!(shown["id"], id, "{shown}");
    assert_eq!(shown["tags"], serde_json::json!([]), "{shown}");
}

#[test]
fn manifest_reports_a_bad_entry_and_imports_the_rest() {
    let f = Fixture::new();
    let good = f.wav("good.wav");
    let missing = f.tmp.path().join("in").join("missing.wav");
    let manifest = serde_json::json!({
        "format": "broscribe-import-manifest",
        "version": 1,
        "people": [{"name": "Ana Example", "email": "ana@example.com"}],
        "meetings": [
            {
                "source_id": "demo-1",
                "audio_path": good,
                "title": "Good one",
                "started_at": "2026-11-10T14:00:00Z",
                "participants": [{"name": "Ana Example", "email": "ana@example.com", "is_self": false}],
                "speaker_hints": [
                    {"name": "Ana Example", "email": "ana@example.com", "is_self": false, "ranges": [[0.5, 4.5]]}
                ]
            },
            {"source_id": "demo-2", "audio_path": missing, "title": "Missing file"},
            {"source_id": "demo-3", "title": "No audio path"}
        ]
    });
    let path = f.tmp.path().join("manifest.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();

    let summary = f.json(&["import", "--manifest", path.to_str().unwrap()]);
    let problems =
        summary["issues"].as_array().unwrap().len() + summary["failed"].as_array().unwrap().len();
    // The missing file and the entry without `audio_path`, each reported once
    // (as a manifest issue or a per-meeting failure).
    assert_eq!(problems, 2, "{summary}");
    assert!(summary.to_string().contains("demo-2"), "{summary}");

    let found = f.json(&["search", "pricing"]);
    let results = found["results"].as_array().unwrap();
    assert!(!results.is_empty(), "{found}");
    assert_eq!(results[0]["meeting_title"], "Good one");
    let people = f.json(&["people"]);
    assert!(
        people["people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "Ana Example"),
        "{people}"
    );
}

#[test]
fn r39_manifest_job_folders_belong_to_individual_entries() {
    let f = Fixture::new();
    let path = f.tmp.path().join("manifest.json");
    let manifest = serde_json::json!({
        "format": "broscribe-import-manifest",
        "version": 1,
        "meetings": [
            {"source_id": "synthetic-1", "audio_path": f.wav("one.wav")},
            {"source_id": "synthetic-2", "audio_path": f.phrase_wav("two.wav", 400.0)},
        ],
    });
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert_eq!(
        f.json(&["import", "--manifest", path.to_str().unwrap()])["analyzed"],
        2
    );
    let lib = f.library();
    // Completion removes the checkpoints, so inspect their recorded owners.
    use broscribe_core::ledger::{Owner, Store};
    use broscribe_core::queue::{JobId, MANIFEST_KIND};
    let expected = ["synthetic-1", "synthetic-2"].map(|key| JobId::for_key(MANIFEST_KIND, key));
    let store = Store::library(lib.root());
    let mut jobs = std::collections::BTreeSet::new();
    for dir in lib.list_meeting_dirs().unwrap() {
        let meeting = lib.load_meeting_at(&dir).unwrap();
        let ledger = store.read(&Owner::Meeting(meeting.id)).unwrap().unwrap();
        let job = ledger
            .entries
            .into_iter()
            .find(|entry| expected.iter().any(|id| entry.path.ends_with(id.as_str())))
            .unwrap();
        assert!(jobs.insert(job.path));
    }
    assert_eq!(jobs.len(), 2);
    let dir = lib.list_meeting_dirs().unwrap().pop().unwrap();
    let meeting = lib.load_meeting_at(&dir).unwrap();
    let result = f.json(&["delete", meeting.id.as_str(), "--yes"]);
    assert_eq!(result["state"], "deleted", "{result}");
    let original = meeting.recording.unwrap().original_path.unwrap();
    let expected = serde_json::json!([{ "path": original, "reason": "original" }]);
    assert_eq!(result["left_in_place"], expected, "{result}");
}

#[test]
fn meeting_delete_binds_manual_actions_and_the_saved_choice_to_the_preview() {
    use broscribe_core::{manual_actions, ops};

    for keep in [true, false] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        let lib = f.library();
        let action = ops::with_index(&lib, |tx, index| {
            manual_actions::create(
                tx,
                index,
                manual_actions::Create {
                    text: "Send the sample".into(),
                    meeting_id: Some(id.clone()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let preview = f.json(&["delete", id.as_str(), "--dry-run"]);
        assert_eq!(preview["manual_actions"], 1);
        assert_eq!(preview["manual_actions_disposition"], "ask");
        assert_eq!(preview["manual_actions_to_delete"], 0);
        assert_eq!(preview["manual_actions_to_keep"], 0);
        let token = preview["preview_confirmation"].as_str().unwrap();
        let (_, refusal) = json_fail(&f, &["delete", id.as_str(), "--yes"]);
        assert_eq!(refusal["error"]["code"], "invalid_input");
        assert!(!broscribe_core::lifecycle::deletion_pending(&lib, &id).unwrap());

        ops::with_index(&lib, |tx, index| {
            manual_actions::edit(
                tx,
                index,
                &action.id,
                manual_actions::Edit {
                    text: Some("Send the revised sample".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let changed = f.json(&[
            "delete",
            id.as_str(),
            "--yes",
            "--expect-preview",
            token,
            "--manual-actions",
            "delete",
        ]);
        assert_eq!(changed["preview_changed"], true);
        let token = changed["preview_confirmation"].as_str().unwrap();
        f.json(&["settings", "manual-actions-on-delete", "delete"]);
        assert_eq!(
            f.json(&["settings", "manual-actions-on-delete"])["on_meeting_delete"],
            "delete"
        );
        let changed = f.json(&["delete", id.as_str(), "--yes", "--expect-preview", token]);
        assert_eq!(changed["preview_changed"], true);
        assert_eq!(changed["manual_actions_disposition"], "delete");
        assert_eq!(changed["manual_actions_to_delete"], 1);
        assert_eq!(changed["manual_actions_to_keep"], 0);
        let (code, out, err) = f.run(&["delete", id.as_str(), "--dry-run"]);
        assert_eq!(code, 0, "{out}{err}");
        assert!(
            out.contains("1 will be deleted and 0 will be kept"),
            "{out}"
        );
        assert!(lib.meeting_exists(&id).unwrap());
        let token = changed["preview_confirmation"].as_str().unwrap();
        let mut args = vec!["delete", id.as_str(), "--yes", "--expect-preview", token];
        if keep {
            args.extend(["--manual-actions", "keep"]);
        }
        let deleted = f.json(&args);
        assert_eq!(deleted["state"], "deleted", "{deleted}");
        assert_eq!(deleted["manual_actions_admitted"], true);
        let saved = manual_actions::load(&lib).unwrap();
        assert_eq!(saved.len(), usize::from(keep));
        if keep {
            assert_eq!(saved[0].id, action.id);
            assert!(saved[0].meeting_id.is_none());
        }
        assert_eq!(
            f.json(&["actions"])["actions"].as_array().unwrap().len(),
            saved.len()
        );
    }
}

#[test]
fn r39_delete_confirmation_rejects_a_changed_plan() {
    let f = Fixture::new();
    let id = copied_meeting(&f).to_string();
    let preview = f.json(&["delete", &id, "--dry-run"]);
    let token = preview["preview_confirmation"]
        .as_str()
        .expect("preview digest");
    let lib = f.library();
    let meeting = lib.load_meeting(&MeetingId::parse(&id).unwrap()).unwrap();
    let dir = lib.meeting_dir(&meeting.id).unwrap();
    let audio = dir.join(meeting.recording.unwrap().path);
    std::fs::write(&audio, b"replacement recording").unwrap();
    let refreshed = f.json(&["delete", &id, "--yes", "--expect-preview", token]);
    assert_eq!(refreshed["preview_changed"], true, "{refreshed}");
    assert!(dir.join("meeting.json").is_file());
    assert!(audio.is_file());
    let token = refreshed["preview_confirmation"].as_str().unwrap();
    assert_eq!(
        f.json(&["delete", &id, "--yes", "--expect-preview", token])["state"],
        "deleted"
    );
    assert!(audio.is_file());
}

#[test]
fn r39_recording_confirmation_rejects_a_changed_plan() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let m = lib.load_meeting(&id).unwrap();
    let file = lib
        .meeting_dir(&id)
        .unwrap()
        .join(m.recording.unwrap().path);
    let original = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"changed").unwrap();
    let preview = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    let fence = preview["recording_fence"].as_str().unwrap();
    std::fs::write(&file, original).unwrap();
    let result = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--yes",
        "--expected-recording",
        fence,
    ]);
    assert_eq!(result["preview_changed"], true, "{result}");
    assert!(file.is_file());
}

#[test]
fn unchanged_manifest_replay_keeps_owned_audio_when_retention_becomes_due() {
    let f = Fixture::new();
    let path = f.tmp.path().join("manifest.json");
    let manifest = serde_json::json!({
        "format": "broscribe-import-manifest",
        "version": 1,
        "meetings": [{"source_id": "synthetic-1", "audio_path": f.wav("one.wav")}],
    });
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let mut config = Config::load(&f.data_dir()).unwrap();
    config.retention = broscribe_core::config::Retention::KeepForever;
    config.save(&f.data_dir()).unwrap();
    let args = [
        "import",
        "--manifest",
        path.to_str().unwrap(),
        "--handling",
        "copy",
    ];
    assert_eq!(f.json(&args)["analyzed"], 1);
    let lib = f.library();
    let dir = lib.list_meeting_dirs().unwrap().pop().unwrap();
    let first = lib.load_meeting_at(&dir).unwrap();
    let audio = dir.join(&first.recording.as_ref().unwrap().path);
    assert!(audio.is_file());

    config.retention = broscribe_core::config::Retention::DeleteImmediately {
        wait_until_named: false,
    };
    config.save(&f.data_dir()).unwrap();
    let replay = f.json(&args);
    assert_eq!(replay["analyzed"], 0);
    assert_eq!(replay["existing"], 1);
    let current = lib.load_meeting_at(&dir).unwrap();
    assert_eq!(first.segments, current.segments);
    assert_eq!(first.speakers, current.speakers);
    assert!(
        audio.is_file(),
        "unchanged manifest replay removed owned audio"
    );

    // A genuinely new publication still follows the newly due policy.
    let other = f.phrase_wav("two.wav", 400.0);
    let mut manifest = manifest;
    manifest["meetings"][0] = serde_json::json!({"source_id": "synthetic-2", "audio_path": other});
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert_eq!(f.json(&args)["analyzed"], 1);
    let other = lib
        .list_meeting_dirs()
        .unwrap()
        .into_iter()
        .find(|p| p != &dir)
        .unwrap();
    let recording = lib.load_meeting_at(&other).unwrap().recording.unwrap();
    assert!(!other.join(recording.path).is_file());
    assert!(audio.is_file());
}

#[test]
fn settings_remove_word_matches_the_saved_term() {
    let f = Fixture::new();
    let file = f.tmp.path().join("words.txt");
    std::fs::write(&file, "Sabiá release\nAcorn Labs\n").unwrap();
    f.json(&[
        "setup",
        "--non-interactive",
        "--words-file",
        file.to_str().unwrap(),
    ]);
    assert_eq!(
        f.json(&["settings", "remove-word", "sabiá release"])["removed"],
        false
    );
    assert_eq!(
        f.json(&["settings", "remove-word", "Sabiá release"])["removed"],
        true
    );
    assert_eq!(
        f.json(&["settings", "remove-word", "Sabiá release"])["removed"],
        false
    );
    assert_eq!(
        f.json(&["settings", "word-list"])["words"],
        serde_json::json!(["Acorn Labs"])
    );
}

#[test]
fn word_usage_keeps_local_spellings_separate_and_checks_the_default_summary_chain() {
    use broscribe_core::config::ProviderConfig;
    use broscribe_core::dictation::{DictationStore, Spelling};

    let f = Fixture::new();
    Library::open(f.lib()).unwrap();
    Config::update(&f.data_dir(), |config| {
        config.hotwords = vec!["BlueBird".into(), "Bluebird".into(), "OPS<QA>".into()];
        config.dictation.asr_model = Some("unavailable-synthetic".into());
        config.providers.insert(
            "openai-http".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                word_list: true,
                ..Default::default()
            },
        );
        config.profile.llm = vec!["other".into()];
        Ok(())
    })
    .unwrap();
    let pair = Spelling {
        heard: "Blue Bird".into(),
        written: "BlueBird".into(),
    };
    DictationStore::new(&f.data_dir())
        .set_spelling(&pair, true)
        .unwrap();
    let check = || f.json(&["settings", "word-usage"]);
    let initial = check();
    assert_eq!(initial["summary_providers"], serde_json::json!([]));
    let rows = initial["terms"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["recognition"], "unsupported");
    assert_eq!(rows[0]["local_spelling"], true);
    assert_eq!(rows[1]["local_spelling"], false);
    assert!(rows.iter().all(|row| row["summary_word"].is_null()));
    assert!(!initial.to_string().contains(&pair.heard));
    Config::update(&f.data_dir(), |config| {
        config.profile.llm.clear();
        Ok(())
    })
    .unwrap();
    let allowed = f.json(&["settings", "word-usage", "--dictation"]);
    assert_eq!(allowed["terms"][0]["recognition"], "unavailable");
    assert_eq!(allowed["terms"][2]["summary_word"], "OPS QA");
    Config::update(&f.data_dir(), |config| {
        config.providers.get_mut("openai-http").unwrap().word_list = false;
        Ok(())
    })
    .unwrap();
    assert!(check()["terms"][0]["summary_word"].is_null());
}

#[test]
fn settings_replace_words_saves_the_complete_list_only_over_its_baseline() {
    use serde_json::json;

    let fixture = Fixture::new();
    let (code, help, _) = fixture.run(&["settings", "replace-words", "--help"]);
    assert_eq!(code, 0);
    assert!(
        help.contains("baseline") && help.contains("--json"),
        "{help}"
    );
    assert_ne!(fixture.run(&["settings", "replace-words"]).0, 0);

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let call = |args: &[&str], input: &str| in_process_stdin(tmp.path(), args, input);
    let edit = |input: Value| {
        call(
            &["settings", "replace-words", "--spec-stdin"],
            &input.to_string(),
        )
    };
    let seed = json!(["Sabiá release", "Acorn Labs"]);
    assert_eq!(
        edit(json!({ "baseline": [], "words": seed })),
        (true, json!({ "words": seed, "changed": true }))
    );
    let (ok, listed) = call(&["settings", "word-list"], "");
    assert!(ok);
    let baseline = &listed["words"];
    assert_eq!(baseline, &seed);

    // A separate Settings write leaves this editor's list baseline valid.
    assert!(call(&["settings", "default-language", "pt-BR"], "").0);
    let next = json!(["Acorn Release", "Sabiá release", "#Orchard", "US", "us"]);
    assert_eq!(
        edit(json!({
            "baseline": baseline,
            "words": ["  Acorn Release ", "", "Sabiá release", "Acorn Release", "#Orchard", " US ", "us", "US"]
        })),
        (true, json!({ "words": next, "changed": true }))
    );
    let saved = Config::load(&data).unwrap();
    assert_eq!(saved.default_language.as_deref(), Some("pt-BR"));

    let (ok, stale) = edit(json!({ "baseline": baseline, "words": [] }));
    assert!(!ok);
    assert_eq!(stale["error"]["code"], "word_list_changed", "{stale}");
    for input in [
        json!({ "words": [] }),
        json!({ "baseline": next }),
        json!({ "baseline": next, "words": ["two\nlines"] }),
    ] {
        let (ok, error) = edit(input);
        assert!(!ok);
        assert_eq!(error["error"]["code"], "invalid_input", "{error}");
    }
    assert_eq!(
        edit(json!({ "baseline": next, "words": next })),
        (true, json!({ "words": next, "changed": false }))
    );
    assert_eq!(Config::load(&data).unwrap().revision(), saved.revision());
    assert_eq!(
        edit(json!({ "baseline": next, "words": [] })),
        (true, json!({ "words": [], "changed": true }))
    );
}

#[test]
fn setup_flags_create_me_and_doctor_reports() {
    let f = Fixture::new();
    let wav = f.wav("me.wav");
    let words = f.tmp.path().join("words.txt");
    std::fs::write(&words, "Kubernetes\n# comment\nExampleCorp\n").unwrap();
    let contacts = f.tmp.path().join("people.csv");
    std::fs::write(&contacts, "Name,Email\nBo Test,bo@example.com\n").unwrap();

    let out = f.json(&[
        "setup",
        "--lang",
        "en",
        "--name",
        "Robin Example",
        "--email",
        "robin@example.com",
        "--words-file",
        words.to_str().unwrap(),
        "--people-file",
        contacts.to_str().unwrap(),
        "--enroll-me",
        wav.to_str().unwrap(),
        "--range",
        "0.5-4.5",
    ]);
    assert_eq!(out["words_added"], 2);
    assert_eq!(out["people"]["created"], 1);
    assert!(
        out["enrollment"]["voiceprints"].as_u64().unwrap() >= 1,
        "{out}"
    );
    let me_id = out["me"]["person_id"].as_str().unwrap().to_owned();
    assert_eq!(out["enrollment"]["person_id"], me_id.as_str());

    let doctor = f.json(&["doctor"]);
    assert_eq!(doctor["library_source"], "--library");
    let me = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "me")
        .unwrap();
    assert_eq!(me["ok"], true, "{doctor}");

    // The enrolled voice names the matching speaker of a new import.
    let id = f.json(&["import", f.wav("later.wav").to_str().unwrap()])["meeting_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let show = f.json(&["show", &id]);
    assert!(
        show["speakers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["person_id"] == me_id.as_str()
                || s["suggestion"]["person_id"] == me_id.as_str()),
        "{show}"
    );
}

#[test]
fn setup_people_file_saves_every_contact_under_their_own_name() {
    // The people in the library after importing `text`, as "Name <address>".
    let import = |f: &Fixture, text: &str| -> Vec<String> {
        let file = f.tmp.path().join("people.csv");
        std::fs::write(&file, text).unwrap();
        let file = file.to_str().unwrap();
        f.json(&["setup", "--non-interactive", "--people-file", file]);
        let people = f.library().list_people().unwrap();
        let mut saved: Vec<String> = people
            .iter()
            .map(|p| match p.emails.join(" ") {
                none if none.is_empty() => p.name.clone(),
                emails => format!("{} <{emails}>", p.name),
            })
            .collect();
        saved.sort();
        saved
    };
    let cases: &[(&str, &[&str])] = &[
        // No header, with and without names.
        (
            "Ana Example,ana@gmail.com\nBo Test,bo@example.com\n",
            &["Ana Example <ana@gmail.com>", "Bo Test <bo@example.com>"],
        ),
        (
            "ana@hotmail.com\nbo@company.test\n",
            &[
                "ana@hotmail.com <ana@hotmail.com>",
                "bo@company.test <bo@company.test>",
            ],
        ),
        (
            "ana@x.test; bo@x.test; cy@x.test\n",
            &["ana@x.test <ana@x.test>"],
        ),
        // Google: split names, a label column, two addresses in one cell.
        (
            "First Name,Middle Name,Last Name,E-mail 1 - Label,E-mail 1 - Value,E-mail 2 - Value\n\
             Ana,,Example,* Work,ana.e@x.test ::: ana@y.test,\nAna,,Sample,,,ana.s@x.test\n",
            &["Ana Example <ana.e@x.test>", "Ana Sample"],
        ),
        (
            "First Name,Middle Name,Last Name,E-mail 1 - Type,E-mail 1 - Value\n\
             Ana,Luz,Silva,,luz@x.test\nAna,Sol,Silva,,sol@x.test\n",
            &["Ana Silva <luz@x.test>", "Ana Silva <sol@x.test>"],
        ),
        // Outlook in Portuguese and French.
        (
            "Título;Nome;Sobrenome;Endereço de e-mail\n\
             Sra.;Ana;Exemplo;ana.e@x.test\n;Ana;Amostra;ana.a@x.test\n",
            &["Ana Amostra <ana.a@x.test>", "Ana Exemplo <ana.e@x.test>"],
        ),
        (
            "Titre;Prénom;Nom;Adresse de messagerie\n\
             Mme;Ana;Exemple;ana.e@x.test\n;;Modèle;modele@x.test\n",
            &["Ana Exemple <ana.e@x.test>", "Modèle <modele@x.test>"],
        ),
        // Someone else's address, or a shared one, joins nobody.
        (
            "Name,Manager e-mail,E-mail 1 - Value\nAna Example,cy@x.test,ana@x.test\n\
             Bo Test,cy@x.test,bo@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Name,Manager e-mail\nAna Example,cy@x.test\nBo Test,cy@x.test\n",
            &["Ana Example", "Bo Test"],
        ),
        (
            "Name,E-mail,Manager e-mail\nAna Example,ana@x.test,cy@x.test\n\
             Bo Test,bo@x.test,cy@x.test\nCy Sample,cy@x.test,\n",
            &[
                "Ana Example <ana@x.test>",
                "Bo Test <bo@x.test>",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Name,Business Email,Manager e-mail\nAna Example,ana@x.test,cy@x.test\n\
             Bo Test,bo@x.test,cy@x.test\nCy Sample,cy@x.test,\n",
            &[
                "Ana Example <ana@x.test>",
                "Bo Test <bo@x.test>",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Nome;E-mail corporativo;E-mail do gestor\nAna Exemplo;ana@x.test;cy@x.test\n\
             Bo Teste;bo@x.test;cy@x.test\nCy Amostra;cy@x.test;\n",
            &[
                "Ana Exemplo <ana@x.test>",
                "Bo Teste <bo@x.test>",
                "Cy Amostra <cy@x.test>",
            ],
        ),
        (
            "Ana Example;ana@x.test;cy@x.test\nBo Test;bo@x.test;cy@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Name,E-mail Address,E-mail 2 Address\n\
             Ana Example,ana@x.test,desk@x.test\nBo Test,bo@x.test,desk@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Name,Business Email,Manager e-mail\nAna Example,,cy@x.test\n\
             Bo Test,bo@x.test,cy@x.test\nCy Sample,cy@x.test,\n",
            &[
                "Ana Example",
                "Bo Test <bo@x.test>",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Ana Example,,cy@x.test\nBo Test,bo@x.test,cy@x.test\nCy Sample,cy@x.test,\n",
            &[
                "Ana Example",
                "Bo Test <bo@x.test>",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Name,E-mail,Manager e-mail\nAna Example,,cy@x.test\nBo Test,,cy@x.test\n",
            &["Ana Example", "Bo Test"],
        ),
        (
            "Name,E-mail,Manager e-mail\nAna Example,N/A,cy@x.test\nBo Test,,cy@x.test\n",
            &["Ana Example", "Bo Test"],
        ),
        (
            "Name,Primary Email,Email 2\nAna Example,ana@x.test,desk@x.test\n\
             Bo Test,bo@x.test,desk@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Name,Work Email,Email 2\nAna Example,ana@x.test,\nBo Test,bo@x.test,desk@x.test\n\
             Cy Sample,cy@x.test,desk@x.test\n",
            &[
                "Ana Example <ana@x.test>",
                "Bo Test <bo@x.test>",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Name,Manager,Work Email\nAna Example,cy@x.test,ana@x.test\n\
             Bo Test,cy@x.test,bo@x.test\nCy Sample,,cy@x.test\n",
            &[
                "Ana Example <ana@x.test>",
                "Bo Test <bo@x.test>",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Owner,Contact Name,Contact Email\nrep@y.test,Ana Example,ana@x.test\n\
             rep@y.test,Bo Test,bo@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Login,Full Name,Work Email\na1@sso.test,Ana Example,ana@x.test\n\
             b2@sso.test,Bo Test,bo@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Name,Phone,Added By\nAna Example,555-0100,cy@x.test\nBo Test,555-0101,cy@x.test\n",
            &["Ana Example", "Bo Test"],
        ),
        (
            "Nom;Adresse électronique\nAna Exemple;ana@x.test\n",
            &["Ana Exemple <ana@x.test>"],
        ),
        (
            "Nome completo;Telefone;Gestor\nAna Exemplo;555-0100;cy@x.test\n\
             Bo Teste;555-0101;cy@x.test\n",
            &["Ana Exemplo", "Bo Teste"],
        ),
        (
            "Ana Mendes,\nBo Test,bo@x.test\n",
            &["Ana Mendes", "Bo Test <bo@x.test>"],
        ),
        (
            "Nomura,\nBo Test,bo@x.test\n",
            &["Bo Test <bo@x.test>", "Nomura"],
        ),
        // Notes and phones are never names.
        (
            "Email,Name,Notes\nana@x.test,Ana Example,Copy bo@x.test\n\
             bo@x.test,Bo Test,Call after five\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Ana Example,ana@x.test,555-0100\n,bo@x.test,555-0101\n",
            &["Ana Example <ana@x.test>", "bo@x.test <bo@x.test>"],
        ),
        // Labels as programs write them.
        (
            "Employee Name,Email\nAna Example,ana@x.test\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Employee Name,Work Email\nAna Example,ana@x.test\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Nome do funcionário;E-mail corporativo\nAna Exemplo;ana@x.test\n",
            &["Ana Exemplo <ana@x.test>"],
        ),
        (
            "first_name,last_name,email\nAna,Example,ana@x.test\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Nom et prénom;Courriel\nExemple Ana;ana@x.test\n",
            &["Exemple Ana <ana@x.test>"],
        ),
        (
            "DisplayName,Mail\nAna Example,ana@x.test\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Name (Original Name),User Email,Guest\nAna Example,ana@x.test,No\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "userPrincipalName,displayName,surname,mail,givenName\n\
             a@y.test,Ana Silva,Silva,ana@x.test,Ana\nb@y.test,Bo Silva,Silva,bo@x.test,Bo\n",
            &["Ana Silva <ana@x.test>", "Bo Silva <bo@x.test>"],
        ),
        (
            "Name,Surname,Email\nAna,Example,ana.e@x.test\nAna,Sample,ana.s@x.test\n",
            &["Ana Example <ana.e@x.test>", "Ana Sample <ana.s@x.test>"],
        ),
        (
            "ID,EmployeeName,WorkEmail\n1,Ana Example,ana@x.test\n2,Bo Test,bo@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "employeeId,employeeName,workEmail\nstaff-101,Ana Example,ana@x.test\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Name,Display Name,Email\nAna Example,,ana@x.test\nBo Test,,\n",
            &["Ana Example <ana@x.test>", "Bo Test"],
        ),
        (
            "Email,Surname,Name\nana@x.test,Example,Ana Example\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Name,Email\nAna Example,Ana Example <ana@x.test>\nBo Test,c/o ana@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test"],
        ),
        (
            "Name;Email\nAna Example;ana@x.test, Cy Sample <cy@x.test>\nCy Sample;cy@x.test\n\
             Bo Test;Bo Test <pending>, Cy Sample <cy@x.test>\n",
            &[
                "Ana Example <ana@x.test>",
                "Bo Test",
                "Cy Sample <cy@x.test>",
            ],
        ),
        (
            "Primeiro nome;Último nome;E-mail\nAna;Exemplo;ana@x.test\n",
            &["Ana Exemplo <ana@x.test>"],
        ),
        // Two people with one name, by file format.
        (
            "Ana;Example;ana.e@x.test\nAna;Sample;ana.s@x.test\n",
            &["Ana <ana.e@x.test>", "Ana <ana.s@x.test>"],
        ),
        (
            "BEGIN:VCARD\nFN:Ana\nEMAIL:ana.e@x.test\nEND:VCARD\n\
             BEGIN:VCARD\nFN:Ana\nEMAIL:ana.s@x.test\nEND:VCARD\n",
            &["Ana <ana.e@x.test>", "Ana <ana.s@x.test>"],
        ),
        // Excel "CSV UTF-8", without and with a header; a comma in a name.
        (
            "\u{feff}Ana Example;ana@x.test\r\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "\u{feff}Nome;E-mail\r\nExemplo, Ana;ana@x.test\r\n",
            &["Exemplo, Ana <ana@x.test>"],
        ),
        (
            "\u{feff}BEGIN:VCARD\r\nFN:Ana Example\r\nEND:VCARD\r\n",
            &["Ana Example"],
        ),
        // The separator is the file's, not the first row's or a cell's.
        (
            "Ana Example,ana@x.test;ana@y.test\nBo Test,bo@x.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Ana Example;ana@x.test,ana@y.test\nBo Test;bo@x.test,bo@y.test\n",
            &["Ana Example <ana@x.test>", "Bo Test <bo@x.test>"],
        ),
        (
            "Ana Example,ana@x.test;ana@y.test;ana@z.test\n",
            &["Ana Example <ana@x.test>"],
        ),
        (
            "Email;Name (Last, First)\nana@x.test;Exemplo, Ana\nbo@x.test;Bo Teste\n",
            &["Bo Teste <bo@x.test>", "Exemplo, Ana <ana@x.test>"],
        ),
        (
            "Email\tName (Last, First)\nana@x.test\tExemplo, Ana\nbo@x.test\tBo Teste\n",
            &["Bo Teste <bo@x.test>", "Exemplo, Ana <ana@x.test>"],
        ),
        ("Ari\nBo;bo@x.test\n", &["Ari", "Bo <bo@x.test>"]),
        // A header alone, or with rows that name nobody.
        ("E-mail\n", &[]),
        ("Email,Notes\n,Call after five\n", &[]),
        // Known limits: the first contact e-mail column is the one read, a
        // label with more words is no first or last name, and a first row with
        // "mail" or "name" in it and no address is a header.
        (
            "Name,Home Email,Work Email\n,ana@x.test,\nBo Test,,bo@x.test\n",
            &["Bo Test", "ana@x.test <ana@x.test>"],
        ),
        (
            "First Name [Required],Last Name [Required],Email Address [Required],Manager Email\n\
             Ana,Example,ana@x.test,cy@x.test\nBo,Test,bo@x.test,cy@x.test\n",
            &["Ana <ana@x.test>", "Bo <bo@x.test>"],
        ),
        ("Maillard\nana@x.test\n", &["ana@x.test <ana@x.test>"]),
        ("McNamee,\nBo Test,bo@x.test\n", &["Bo Test"]),
    ];
    for (text, expected) in cases {
        let f = Fixture::new();
        assert_eq!(import(&f, text), *expected, "{text}");
        assert_eq!(import(&f, text), *expected, "again: {text}");
    }

    // A name alone finds someone from before, unless their address is in the
    // file too: then the two rows are two people, in either order.
    let f = Fixture::new();
    import(&f, "Ana Example,ana@x.test\nBo Test,\n");
    assert_eq!(
        import(
            &f,
            "Ana Example,ana@y.test\nAna Example,ana@x.test\nBo Test,bo@x.test\n"
        ),
        [
            "Ana Example <ana@x.test>",
            "Ana Example <ana@y.test>",
            "Bo Test <bo@x.test>"
        ]
    );
}

#[test]
fn setup_profile_switches_the_asr_and_keeps_the_embedder() {
    let f = Fixture::new();
    let active = |v: &Value| -> Vec<String> {
        v["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["active"] == true)
            .filter_map(|p| p["id"].as_str().map(str::to_owned))
            .collect()
    };
    let v = f.json(&["models", "list"]);
    assert_eq!(active(&v), ["default"], "{v}");
    let multi = v["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "multilingual")
        .unwrap();
    assert_eq!(multi["asr"], "whisper-large-v3-turbo");
    // PL02: the active profile's models, live preview included, each once.
    assert_eq!(
        v["profile_models"],
        serde_json::json!([
            "silero-vad",
            "parakeet-tdt-0.6b-v3",
            "pyannote-segmentation-3.0",
            "nemo-titanet-large"
        ]),
        "{v}"
    );
    assert!(v.get("profile_models_error").is_none(), "{v}");
    let before = Config::load(&f.data_dir()).unwrap().profile;

    let v = f.json(&["setup", "--non-interactive", "--profile", "multilingual"]);
    assert_eq!(v["profile"], "multilingual", "{v}");
    assert!(v["reembed"].is_null(), "{v}");
    let after = Config::load(&f.data_dir()).unwrap().profile;
    assert_eq!(after.asr, "whisper-large-v3-turbo");
    assert_eq!(after.speaker_embedding, before.speaker_embedding);
    assert_eq!(after.text_embedding, before.text_embedding);
    let v = f.json(&["models", "list"]);
    assert_eq!(active(&v), ["multilingual"]);
    // Whisper has no live role: the live model it declares is required
    // (and active for `live`), never another installed one.
    assert_eq!(
        v["profile_models"],
        serde_json::json!([
            "silero-vad",
            "whisper-large-v3-turbo",
            "parakeet-tdt-0.6b-v3",
            "pyannote-segmentation-3.0",
            "nemo-titanet-large"
        ]),
        "{v}"
    );
    let parakeet = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "parakeet-tdt-0.6b-v3")
        .unwrap();
    assert_eq!(parakeet["active_for"], serde_json::json!(["live"]), "{v}");

    let (code, out, err) = f.run(&[
        "--json",
        "setup",
        "--non-interactive",
        "--profile",
        "no-such-profile",
    ]);
    assert_ne!(code, 0, "{out}{err}");
}

/// A 200 Hz voice for 25 s: the confirmation capture's full length, so a
/// fixed-length capture never waits for chunks the fake will not send.
fn fake_mic() -> FakeMicCapture {
    let mut mic = FakeMicCapture::new(16_000);
    mic.frequency_hz = 200.0;
    mic.chunk_len = 1_600;
    mic.chunks = 250;
    mic
}

/// One imported (done) synthetic meeting; its ID.
fn import_one(f: &Fixture, name: &str) -> String {
    let wav = f.wav(name);
    f.json(&["import", wav.to_str().unwrap()])["meeting_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn import_pair(f: &Fixture, first: &str, second: &str) -> (MeetingId, MeetingId) {
    let first = MeetingId::parse(&import_one(f, first)).unwrap();
    let second = f.import_distinct(second, 0.5);
    assert_ne!(first, second);
    (first, second)
}

#[test]
fn import_succeeds_with_a_damaged_pending_removal_list() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let list = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    std::fs::write(&list, b"damaged list").unwrap();
    let id = MeetingId::parse(&import_one(&f, "fresh.wav")).unwrap();
    assert!(lib.meeting_exists(&id).unwrap());
    assert_eq!(std::fs::read(&list).unwrap(), b"damaged list");
}

/// Another recording saved over a referenced file teaches no voice; the name
/// is still saved, with the voice the first analysis found.
#[test]
fn naming_a_speaker_ignores_a_replaced_reference_file() {
    let f = Fixture::new();
    let file = f.wav("call.wav");
    let imported = f.json(&["import", file.to_str().unwrap(), "--handling", "reference"]);
    let id = imported["meeting_id"].as_str().unwrap();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[44..].fill(0);
    std::fs::write(&file, bytes).unwrap();
    let named = f.json(&["speakers", "name", id, "S1", "Ana Example"]);
    let lib = f.library();
    let person = PersonId::parse(named["person_id"].as_str().unwrap()).unwrap();
    let voice = lib.load_voiceprints(&person).unwrap();
    f.run(&["queue", "work"]);
    let job = &Queue::open(lib.root()).unwrap().list(CONFIRM_KIND).unwrap()[0];
    let error = job.error.as_deref().unwrap();
    assert!(
        error.contains(broscribe_core::ops::RECORDING_CHANGED),
        "{error}"
    );
    assert_eq!(lib.load_voiceprints(&person).unwrap(), voice);
    let meeting = lib.load_meeting(&MeetingId::parse(id).unwrap()).unwrap();
    assert_eq!(meeting.speakers[0].named_person(), Some(&person));
}

#[test]
fn enrolling_from_a_meeting_refuses_a_replaced_reference_file() {
    let f = Fixture::new();
    let file = f.wav("call.wav");
    let imported = f.json(&["import", file.to_str().unwrap(), "--handling", "reference"]);
    let id = imported["meeting_id"].as_str().unwrap();
    let enroll = || {
        f.run(&[
            "setup",
            "--name",
            "Robin Example",
            "--enroll-me",
            id,
            "--range",
            "0.5-4.5",
        ])
    };
    let samples = || {
        let lib = f.library();
        let people = lib.list_people().unwrap();
        let prints = people.iter().map(|p| lib.load_voiceprints(&p.id).unwrap());
        prints.map(|p| p.embeddings.len()).sum::<usize>()
    };
    let original = std::fs::read(&file).unwrap();
    let mut other = original.clone();
    other[44..].reverse();
    std::fs::write(&file, other).unwrap();
    let (code, _, err) = enroll();
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains(broscribe_core::ops::RECORDING_CHANGED),
        "{err}"
    );
    assert_eq!(samples(), 0);
    std::fs::write(&file, original).unwrap();
    let (code, _, err) = enroll();
    assert_eq!(code, 0, "{err}");
    assert!(samples() > 0);
}

#[test]
fn queue_work_runs_jobs_with_json_progress_and_status() {
    let f = Fixture::new();
    let id = import_one(&f, "q.wav");
    let named = f.json(&["speakers", "name", &id, "S1", "Ana Example"]);
    let person = named["person_id"].as_str().unwrap().to_owned();
    // Naming requested the speaker recheck; no agent runs in tests, so it
    // waits for a worker.
    assert_eq!(named["agent_notified"], false, "{named}");
    assert_eq!(named["learning"]["source_meeting"], id.as_str(), "{named}");
    let recheck = named["learning"]["job_id"].as_str().unwrap().to_owned();
    assert!(named.get("retro_candidates").is_none(), "{named}");
    let lib = f.library();
    let queue = Queue::open(lib.root()).unwrap();
    let model = Config::load(&f.data_dir())
        .unwrap()
        .profile
        .speaker_embedding;
    // The recording's voice samples wait with it.
    assert_eq!(named["samples_pending"], true, "{named}");
    let confirm = queue.list(CONFIRM_KIND).unwrap().remove(0);
    assert_eq!(named["confirm_job_id"], confirm.id.as_str(), "{named}");
    assert_eq!(
        confirm.key.split("/explicit/").next(),
        Some(format!("{id}/S1/{person}/{model}").as_str())
    );
    lib.write(|tx| {
        queue.enqueue(
            tx,
            "playback-cache",
            &format!("{id}/sha"),
            serde_json::json!({ "meeting_id": id }),
        )
    })
    .unwrap();

    let status = f.json(&["queue", "status"]);
    assert_eq!(status["jobs"].as_array().unwrap().len(), 3, "{status}");
    assert_eq!(status["counts"]["queued"], 3);
    let job = status["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == recheck.as_str())
        .unwrap();
    assert_eq!(job["kind"], "reidentify");
    assert_eq!(job["label"], "Checking other speakers");
    assert!(
        status["learning"]["requested"].as_u64() > status["learning"]["processed"].as_u64(),
        "{status}"
    );

    let (code, out, err) = f.run(&["queue", "work", "--json-progress"]);
    assert_eq!(code, 0, "{out}{err}");
    let events: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    assert_eq!(events.last().unwrap()["event"], "idle", "{out}");
    let done = events.iter().filter(|e| e["event"] == "job_done").count();
    assert_eq!(done, 3, "{out}");
    assert!(events.iter().all(|e| e["event"] != "job_failed"), "{out}");

    let playback = f.json(&["meeting", "prepare-audio", &id]);
    assert_eq!(playback["ready"], true, "{playback}");
    assert!(
        Path::new(playback["cache"].as_str().unwrap()).is_file(),
        "{playback}"
    );
    // Finished jobs are cleared, except the speaker recheck, which keeps
    // its committed counts for later readers.
    let finished_only_recheck = |status: &Value| {
        status["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["id"] == recheck.as_str() && j["state"] == "done")
    };
    let status = f.json(&["queue", "status"]);
    assert!(finished_only_recheck(&status), "{status}");
    assert_eq!(
        status["learning"]["requested"], status["learning"]["processed"],
        "{status}"
    );
    assert!(status["learning"]["report"].is_object(), "{status}");

    // A closed progress pipe does not stop the worker.
    lib.write(|tx| {
        queue.enqueue(
            tx,
            "playback-cache",
            &format!("{id}/again"),
            serde_json::json!({ "meeting_id": id }),
        )
    })
    .unwrap();
    struct Closed;
    impl std::io::Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }
    let argv: Vec<OsString> = ["broscribe", "--library"]
        .into_iter()
        .map(OsString::from)
        .chain([f.lib().into_os_string()])
        .chain(["queue", "work", "--json-progress"].map(OsString::from))
        .collect();
    let mut err = Vec::new();
    let code = run(argv, &f.deps, &mut Closed, &mut err);
    assert_eq!(code, 0);
    assert!(
        String::from_utf8(err)
            .unwrap()
            .contains("progress output closed")
    );
    assert!(finished_only_recheck(&f.json(&["queue", "status"])));
}

/// Naming says the name is saved and other speakers are being rechecked
/// (never that they were named); `identity status` reports the queued
/// recheck, this meeting first, then the committed counts once a worker
/// ran it: counts and meeting IDs only, no names.
#[test]
fn naming_reports_the_recheck_and_identity_status_follows_it() {
    let f = Fixture::new();
    let id = import_one(&f, "recheck.wav");
    let none = f.json(&["identity", "status"]);
    assert_eq!(none["learning"], Value::Null, "{none}");
    let (code, human, err) = f.run(&["speakers", "name", &id, "S1", "Ana Example"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        human.contains("Checking other speakers: this meeting first"),
        "{human}"
    );
    assert!(!human.contains("Similar speakers"), "{human}");
    assert!(
        human.contains("Voice samples from the recording are pending"),
        "{human}"
    );
    assert!(err.contains("no agent is running"), "{err}");

    let queued = f.json(&["identity", "status"]);
    assert_eq!(
        queued["learning"]["source_meetings"],
        serde_json::json!([id]),
        "{queued}"
    );
    let (_, human, _) = f.run(&["identity", "status"]);
    assert!(human.contains("Checking other speakers: queued"), "{human}");
    assert!(human.contains(&id), "{human}");

    let (code, _, err) = f.run(&["queue", "work"]);
    assert_eq!(code, 0, "{err}");
    let done = f.json(&["identity", "status"]);
    assert_eq!(
        done["learning"]["requested"], done["learning"]["processed"],
        "{done}"
    );
    assert!(done["learning"]["report"].is_object(), "{done}");
    let (_, human, _) = f.run(&["identity", "status"]);
    assert!(human.contains("Other speakers are up to date."), "{human}");
    assert!(human.contains("Last results:"), "{human}");
    for text in [done.to_string(), human] {
        assert!(!text.contains("Ana Example"), "{text}");
    }
}

#[test]
fn audio_devices_lists_the_microphone() {
    let mut f = Fixture::new();
    let mut mic = fake_mic();
    for (id, channels) in [("interface", 8), ("unknown", 0)] {
        mic.devices.push(broscribe_platform::AudioDevice {
            id: id.into(),
            name: id.into(),
            is_default: false,
            input_channels: std::num::NonZeroU16::new(channels),
            sample_rates: vec![],
        });
    }
    f.deps.mic = Box::new(mic);
    let v = f.json(&["audio", "devices"]);
    assert_eq!(v["devices"][0]["id"], "fake-mic");
    assert_eq!(v["devices"][0]["is_default"], true);
    assert_eq!(v["devices"][0]["input_channels"], 1);
    assert_eq!(v["devices"][1]["input_channels"], 8);
    assert_eq!(
        v["devices"][2].get("input_channels"),
        Some(&serde_json::Value::Null)
    );

    let (code, out, err) = f.run(&["audio", "devices"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "* Fake microphone  (fake-mic)  1 input channel",
            "  interface  (interface)  8 input channels",
            "  unknown  (unknown)",
        ]
    );
}

#[test]
fn audio_pin_saves_a_connected_microphone_and_clears_it() {
    let f = Fixture::new();
    let pinned = || {
        broscribe_core::config::Config::load(&f.data_dir())
            .unwrap()
            .audio
            .pinned_mic
    };
    assert_eq!(
        f.json(&["audio", "pin", "fake-mic"])["pinned_mic"],
        "fake-mic"
    );
    assert_eq!(pinned().as_deref(), Some("fake-mic"));
    let (code, _, _) = f.run(&["audio", "pin", "no-such-mic"]);
    assert_ne!(code, 0);
    assert_eq!(pinned().as_deref(), Some("fake-mic"));
    assert!(f.json(&["audio", "pin", "--clear"])["pinned_mic"].is_null());
    assert_eq!(pinned(), None);
}

#[test]
fn setup_voice_from_file_commits_only_for_the_current_session() {
    let f = Fixture::new();
    f.set_session(Some("s-2"));

    // A superseded session commits nothing and preserves its input.
    let old = f.passage_wav("old.wav", 200.0);
    let v = f.json(&[
        "setup",
        "voice",
        "--from-file",
        old.to_str().unwrap(),
        "--session",
        "s-1",
        "--keep-as-enrollment",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(v["committed"], false, "{v}");
    assert!(old.exists());
    let lib = Library::open(f.lib()).unwrap();
    assert!(lib.self_person().unwrap().is_none());

    // The current session commits voiceprints and keeps the passage.
    let wav = f.passage_wav("p.wav", 200.0);
    let phrase = f.phrase_wav("c.wav", 200.0);
    let v = f.json(&[
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--confirm-file",
        phrase.to_str().unwrap(),
        "--session",
        "s-2",
        "--keep-as-enrollment",
        "--device",
        "Desk mic",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(v["committed"], true, "{v}");
    assert!(v["voiceprints"].as_u64().unwrap() >= 4, "{v}");
    assert_eq!(v["confirmation"]["passed"], true);
    assert!(wav.exists() && phrase.exists());
    let kept = PathBuf::from(v["enrollment_file"].as_str().unwrap());
    assert!(kept.is_file());
    let me = lib.self_person().unwrap().unwrap();
    let vps = lib.load_voiceprints(&me.id).unwrap();
    assert!(
        vps.embeddings
            .iter()
            .all(|e| e.device.as_deref() == Some("Desk mic"))
    );
    assert!(
        vps.embeddings
            .iter()
            .all(|e| e.source.sha256.as_deref() == kept.file_stem().and_then(|s| s.to_str()))
    );
    // A sample of the kept passage exports exactly its stretch.
    let sample = &vps.embeddings.last().unwrap().id;
    let cut = f.tmp.path().join("passage-cut.wav");
    let out = cut.to_str().unwrap();
    let v = f.json(&["people", "clip", me.id.as_str(), sample, "--out", out]);
    let frame = |key: &str| (v[key].as_f64().unwrap() * 16_000.0).round() as usize;
    let whole = broscribe_pipeline::audio::decode_16k(&f.deps.decoder, &kept).unwrap();
    let stretch = &whole.samples[frame("from_s")..frame("to_s")];
    let expected = broscribe_pipeline::worker::wav_16k_bytes(stretch).unwrap();
    assert!(std::fs::read(&cut).unwrap() == expected);
    let config = Config::load(&f.data_dir()).unwrap();
    assert!(config.setup.completed_steps.iter().any(|s| s == "voice"));

    // A mismatched phrase changes nothing, and its quality diagnostics survive
    // the CLI error path for both ways of choosing the comparison threshold.
    for suggest in [None, Some(0.9)] {
        set_suggest(&f, suggest);
        let wav = f.passage_wav("p2.wav", 200.0);
        let other = f.phrase_wav("c2.wav", 440.0);
        write_wav(&other, &sine(440.0, 9.0, 1.0));
        let (code, out, _) = f.run(&[
            "--json",
            "setup",
            "voice",
            "--from-file",
            wav.to_str().unwrap(),
            "--confirm-file",
            other.to_str().unwrap(),
            "--session",
            "s-2",
        ]);
        assert_eq!(code, 1, "{out}");
        let e: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(e["error"]["code"], "invalid_input");
        let message = e["error"]["message"].as_str().unwrap();
        assert!(message.contains("voice similarity"), "{message}");
        assert!(message.contains("threshold"), "{message}");
        assert!(
            message.contains(if suggest.is_some() {
                "calibrated"
            } else {
                "relative"
            }),
            "{message}"
        );
        assert!(
            message.contains("Audio warnings (confirmation reading): clipping"),
            "{message}"
        );
        // A short confirmation is expected, not a failed ten-second reading.
        assert!(!message.contains("short_speech"), "{message}");
        assert_eq!(lib.load_voiceprints(&me.id).unwrap(), vps);
        assert!(wav.exists() && other.exists());
    }

    // The kept passage can be deleted; the voiceprints stay.
    let v = f.json(&["setup", "voice", "--delete-enrollment"]);
    assert_eq!(v["deleted_files"], 1);
    assert!(!kept.exists());
    assert_eq!(lib.load_voiceprints(&me.id).unwrap(), vps);
}

#[test]
fn setup_voice_mic_and_from_meeting_and_passage() {
    let f = Fixture::new();
    let before = Config::load(&f.data_dir()).unwrap().default_language;
    let p = f.json(&["setup", "voice", "--show-passage", "--lang", "pt"]);
    assert_eq!(p["lang"], "pt-BR");
    assert!(!p["confirmation_phrase"].as_str().unwrap().is_empty());
    let (code, text, _) = f.run(&["setup", "voice", "--show-passage"]);
    assert_eq!(code, 0);
    assert!(text.contains("Confirmation reading:"));
    assert_eq!(
        Config::load(&f.data_dir()).unwrap().default_language,
        before
    );

    let v = f.json(&[
        "setup",
        "voice",
        "--mic",
        "--seconds",
        "22",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(v["committed"], true, "{v}");
    assert!(v["voiceprints"].as_u64().unwrap() >= 4, "{v}");
    assert!(v["enrollment_file"].is_null());
    let me = v["person_id"].as_str().unwrap().to_owned();

    let id = import_one(&f, "m.wav");
    // A misplaced voice file refuses an enrollment before the name is saved.
    let folder = |id: &str| {
        let id = broscribe_core::PersonId::parse(id).unwrap();
        f.library().person_dir(&id)
    };
    let profile = || std::fs::read_to_string(folder(&me).join("person.md")).unwrap();
    let before = profile();
    let named = f.json(&["speakers", "name", &id, "S2", "Bo Example"]);
    let bo = named["person_id"].as_str().unwrap();
    let wav = f.wav("enroll.wav");
    let voice = &["setup", "voice"][..];
    for (owner, command, source) in [
        (&*me, voice, &["--mic", "--seconds", "22"][..]),
        (&me, voice, &["--from", &id, "--speaker", "S2"]),
        // The speaker's previous name counts too.
        (bo, voice, &["--from", &id, "--speaker", "S2"]),
        (
            &me,
            &["setup"],
            &["--enroll-me", wav.to_str().unwrap(), "--range", "0.5-4.5"],
        ),
    ] {
        let file = folder(owner).join("voiceprints.json");
        let own = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, own.replacen(owner, "p-00000f", 1)).unwrap();
        let args = [command, &["--name", "Robin Renamed"], source].concat();
        let (_, refused) = json_fail(&f, &args);
        assert_eq!(refused["error"]["code"], "invalid_input", "{refused}");
        assert_eq!(profile(), before, "{args:?}");
        std::fs::write(&file, own).unwrap();
    }
    let v = f.json(&["setup", "voice", "--from", &id, "--speaker", "S2"]);
    assert_eq!(v["person_id"], me.as_str());
    let show = f.json(&["show", &id]);
    assert!(
        show["speakers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "S2" && s["person_id"] == me.as_str()),
        "{show}"
    );
}

/// `seconds` of one synthetic voice (200 Hz) between half-second silences.
fn spoken(seconds: f64, amplitude: f32) -> Vec<f32> {
    let mut a = silence(0.5);
    a.extend(sine(200.0, seconds, amplitude));
    a.extend(silence(0.5));
    a
}

/// Loads only the VAD and counts it; any other model load fails the test.
struct VadOnlyProvider(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl broscribe_models::ModelProvider for VadOnlyProvider {
    fn load(
        &self,
        _: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        panic!("the readiness check must not load the full model set")
    }
    fn load_vad(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::Vad + Send>> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        broscribe_models::ModelProvider::load_vad(&FakeModelProvider::default(), model)
    }
    fn load_asr(&self, _: &str) -> broscribe_core::Result<Box<dyn broscribe_models::Asr + Send>> {
        panic!("the readiness check must not load a speech-recognition model")
    }
    fn load_embedder(
        &self,
        _: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        panic!("the readiness check must not load a speaker-embedding model")
    }
}

#[test]
fn setup_voice_check_recording_counts_parts_and_writes_nothing() {
    let mut f = Fixture::new();
    let loads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    f.deps.models = Box::new(VadOnlyProvider(loads.clone()));
    f.set_session(Some("configured-session"));
    let config_file = f.data_dir().join(broscribe_core::config::CONFIG_FILE);
    let config_before = std::fs::read(&config_file).unwrap();
    let input = |name: &str, samples: &[f32]| {
        let p = f.tmp.path().join("in").join(name);
        write_wav(&p, samples);
        p
    };
    let check = |file: &Path, extra: &[&str]| {
        let mut args = vec![
            "setup",
            "voice",
            "--check-recording",
            "--from-file",
            file.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let v = f.json(&args);
        assert!(file.exists(), "the input is preserved: {v}");
        v
    };

    // No library, no Me and no name: the check needs none of them, and a
    // session other than the configured one is only a cache folder.
    let session = ["--session", "other-session"];
    let v = check(&input("short.wav", &spoken(18.0, 0.5)), &session);
    assert_eq!(v["ready"], false, "{v}");
    assert_eq!(v["usable_parts"], 3, "{v}");
    assert_eq!(v["required_parts"], 4, "{v}");
    for key in [
        "duration_s",
        "speech_s",
        "speech_rms_dbfs",
        "noise_rms_dbfs",
        "noise_reference_s",
        "snr_db",
        "clipped_fraction",
        "warnings",
    ] {
        assert!(v["checks"].get(key).is_some(), "{key}: {v}");
    }
    assert!((v["checks"]["duration_s"].as_f64().unwrap() - 19.0).abs() < 0.01);

    let v = check(&input("enough.wav", &spoken(25.0, 0.5)), &session);
    assert_eq!(v["ready"], true, "{v}");
    assert_eq!(v["usable_parts"], 5, "{v}");
    assert_eq!(v["checks"]["warnings"], serde_json::json!([]), "{v}");

    // --range limits the analysis like enrollment's.
    let v = check(
        &input("ranged.wav", &spoken(25.0, 0.5)),
        &["--range", "0-12", "--session", "configured-session"],
    );
    assert_eq!(v["ready"], false, "{v}");
    assert_eq!(v["usable_parts"], 2, "{v}");

    // Silence and a voice too quiet to count as speech.
    for (name, samples) in [
        ("silent.wav", silence(26.0)),
        ("quiet.wav", spoken(25.0, 0.01)),
    ] {
        let v = check(&input(name, &samples), &[]);
        assert_eq!(v["ready"], false, "{name}: {v}");
        assert_eq!(v["usable_parts"], 0, "{name}: {v}");
        let warnings = v["checks"]["warnings"].as_array().unwrap();
        assert!(warnings.iter().any(|w| w == "low_level"), "{name}: {v}");
    }

    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 5);
    assert_eq!(std::fs::read(&config_file).unwrap(), config_before);
    assert!(!f.lib().exists(), "no library was created");
    let cache = f.cache_dir();
    for session in ["other-session", "configured-session"] {
        let dir = cache.join("setup-capture").join(session);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "{session}");
    }
    assert!(
        !cache
            .join("setup-capture-cli")
            .join(std::process::id().to_string())
            .exists()
    );

    // Commit flags and other sources are refused before the file is touched.
    let kept = input("kept.wav", &spoken(25.0, 0.5));
    let kept = kept.to_str().unwrap();
    let refused: [&[&str]; 10] = [
        &["--name", "Robin Example"],
        &["--email", "robin@example.invalid"],
        &["--keep-as-enrollment"],
        &["--confirm-file", kept],
        &["--report-unconfirmed"],
        &["--confirm-file", kept, "--report-unconfirmed"],
        &["--device", "fake-mic"],
        &["--mic"],
        &["--show-passage"],
        &["--delete-enrollment"],
    ];
    for extra in refused {
        let mut args = vec!["setup", "voice", "--check-recording", "--from-file", kept];
        args.extend_from_slice(extra);
        let (code, out, err) = f.run(&args);
        assert_eq!(code, 2, "{extra:?}: {out}{err}");
    }
    let (code, _, _) = f.run(&["setup", "voice", "--check-recording", "--mic"]);
    assert_eq!(code, 2);
    assert!(Path::new(kept).is_file());
    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 5);
}

macro_rules! fake_speech_loaders {
    () => {
        fn load_vad(
            &self,
            model: &str,
        ) -> broscribe_core::Result<Box<dyn broscribe_models::Vad + Send>> {
            broscribe_models::ModelProvider::load_vad(&FakeModelProvider::default(), model)
        }
        fn load_asr(
            &self,
            model: &str,
        ) -> broscribe_core::Result<Box<dyn broscribe_models::Asr + Send>> {
            broscribe_models::ModelProvider::load_asr(&FakeModelProvider::default(), model)
        }
    };
}

/// The full fake model set with an embedder that never returns a vector, as
/// a speaker model does for audio it cannot embed.
struct UnembeddableProvider;
impl broscribe_models::ModelProvider for UnembeddableProvider {
    fn load(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        let mut set =
            broscribe_models::ModelProvider::load(&FakeModelProvider::default(), profile)?;
        set.embedder = Box::new(UnembeddableEmbedder(set.embedder.model_id().to_owned()));
        Ok(set)
    }
    fake_speech_loaders!();
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        Ok(Box::new(UnembeddableEmbedder(model.to_owned())))
    }
}
struct UnembeddableEmbedder(String);
impl broscribe_models::SpeakerEmbedder for UnembeddableEmbedder {
    fn model_id(&self) -> &str {
        &self.0
    }
    fn dim(&self) -> usize {
        16
    }
    fn embed(&self, _: &[f32]) -> broscribe_core::Result<Option<Vec<f32>>> {
        Ok(None)
    }
}

/// Sets the calibrated `suggest` threshold of the configured speaker model.
fn set_suggest(f: &Fixture, suggest: Option<f32>) {
    let mut config = Config::load(&f.data_dir()).unwrap();
    let model = config.profile.speaker_embedding.clone();
    let naming = broscribe_core::config::SpeakerNaming::custom(None, None, None).unwrap();
    config.set_speaker_naming(&model, naming).unwrap();
    config.identity.get_mut(&model).unwrap().suggest = suggest;
    config.save(&f.data_dir()).unwrap();
}

#[test]
fn people_recheck_json_groups_confirmed_mismatches_with_the_comparison_evidence() {
    use broscribe_core::ops::{name_speaker, with_index};
    use broscribe_core::schema::{Centroid, Meeting, Person, ProcessingStatus, Source, Speaker};
    use broscribe_core::{PersonId, SpeakerId};

    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let model = Config::default().profile.speaker_embedding;
    let person = Person::new(PersonId::parse("p-000001").unwrap(), "Synthetic Lee");
    lib.write(|tx| tx.save_person(&person)).unwrap();
    let speaker_id = SpeakerId::new(1).unwrap();
    for n in 1..=5 {
        let id = MeetingId::parse(&format!("m-{n:06}")).unwrap();
        let mut meeting = Meeting::new(
            id.clone(),
            Source::Import,
            chrono::DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z").unwrap(),
        );
        meeting.processing.status = ProcessingStatus::Done;
        let mut speaker = Speaker::new(speaker_id, "t0");
        speaker.talk_s = 5.0;
        let voice = if n <= 2 { [1.0, 0.0] } else { [0.0, 1.0] };
        speaker.centroid = Some(Centroid::new(&model, &voice, 1));
        meeting.speakers.push(speaker);
        with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            name_speaker(
                tx,
                index,
                &id,
                speaker_id,
                person.id.as_str(),
                vec![],
                &model,
            )?;
            Ok(())
        })
        .unwrap();
    }

    let checks = f.json(&["people", "recheck"]);
    assert_eq!(checks["compared"], 5);
    assert_eq!(
        checks["groups"],
        serde_json::json!([{
            "person_id": person.id,
            "person_name": "Synthetic Lee",
            "meeting_count": 2,
            "alert_indices": [0, 1],
        }])
    );
    let alerts = checks["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 2);
    for (i, alert) in alerts.iter().enumerate() {
        assert_eq!(alert["decision"]["meeting_id"], format!("m-{:06}", i + 1));
        assert!(alert["decision"]["revision"].is_string());
        assert_eq!(alert["talk_s"], 5.0);
        assert_eq!(alert["score"], 0.0);
        assert_eq!(alert["reference_recordings"], 4);
        assert_eq!(alert["recordings_below_floor"], 3);
        assert_eq!(alert["similarity_floor"].as_f64().unwrap() as f32, 0.35);
    }

    // Keep, then reopen (single and --all), then unconfirm, then remove a bad enrollment sample.
    let decision = alerts[0]["decision"].clone();
    let kept = f.json_stdin(
        &["people", "keep-identification", "--spec-stdin"],
        &decision.to_string(),
    );
    assert_eq!(kept["kept"], decision);
    let after_keep = f.json(&["people", "recheck"]);
    assert_eq!(after_keep["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(after_keep["kept"].as_array().unwrap().len(), 1);

    let reopened = f.json(&[
        "people",
        "reopen-identification",
        person.id.as_str(),
        "--meeting",
        " m-000001 ",
        "--speaker",
        "s1",
    ]);
    assert_eq!(reopened["reopened"], 1);
    let after_reopen = f.json(&["people", "recheck"]);
    assert_eq!(after_reopen["alerts"].as_array().unwrap().len(), 2);
    assert!(after_reopen.get("kept").is_none());

    // Keep again and reopen via --spec-stdin with all: true.
    let _ = f.json_stdin(
        &["people", "keep-identification", "--spec-stdin"],
        &decision.to_string(),
    );
    let reopened_all = f.json_stdin(
        &["people", "reopen-identification", "--spec-stdin"],
        &serde_json::json!({ "person_id": person.id, "all": true }).to_string(),
    );
    assert_eq!(reopened_all["reopened"], 1);

    // Unconfirm m-000001 S1 with --fence-stdin: stale grouping fence is refused,
    // current fence succeeds and drops its sample.
    let stale_fence = serde_json::json!({
        "speaker_namespace": "",
        "grouping_revision": "stale-grouping-rev",
    });
    let (code, out, err) = f.run_stdin(
        &[
            "--json",
            "speakers",
            "unconfirm",
            "m-000001",
            "S1",
            "--person",
            person.id.as_str(),
            "--fence-stdin",
        ],
        &stale_fence.to_string(),
    );
    assert_eq!(code, 1, "{out}{err}");
    let fence_err: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        fence_err["error"]["code"], "speakers_regrouped",
        "{fence_err}"
    );

    let current_fence = broscribe_core::ops::SpeakerFence::of(
        &lib.load_meeting(&MeetingId::parse("m-000001").unwrap())
            .unwrap(),
    );
    let unconfirmed = f.json_stdin(
        &[
            "speakers",
            "unconfirm",
            "m-000001",
            "S1",
            "--person",
            person.id.as_str(),
            "--fence-stdin",
        ],
        &serde_json::to_string(&current_fence).unwrap(),
    );
    assert_eq!(unconfirmed["previous_person_id"], person.id.as_str());
    assert_eq!(unconfirmed["samples_removed"], 1);
    assert_eq!(unconfirmed["after"]["assignment"], "none");
    let after_unconfirm = f.json(&["people", "recheck"]);
    assert_eq!(after_unconfirm["alerts"].as_array().unwrap().len(), 1);

    // Add a standalone outlier enrollment sample, keep it, reopen it via --sample,
    // and then remove it via `people remove-sample`.
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &person.id,
            vec![broscribe_core::schema::Voiceprint {
                id: "vp-outlier-enroll".into(),
                model: model.clone(),
                dim: 2,
                vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0]),
                source: broscribe_core::schema::VoiceprintSource {
                    kind: broscribe_core::schema::VoiceprintKind::Enrollment,
                    meeting_id: None,
                    sha256: Some("ee".repeat(32)),
                    start: 0.0,
                    end: 4.0,
                    ranges: Vec::new(),
                    speaker_id: None,
                    speaker_track: None,
                    speaker_namespace: String::new(),
                    line: None,
                },
                device: None,
                strength: broscribe_core::schema::Strength::Confirmed,
                created_at: broscribe_core::schema::now(),
            }],
        )
    })
    .unwrap();
    let with_outlier = f.json(&["people", "recheck"]);
    let outlier = with_outlier["sample_outliers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["sample_id"] == "vp-outlier-enroll")
        .expect("enrollment outlier detected");
    let keep_sample_spec = serde_json::json!({
        "person_id": person.id,
        "sample_id": "vp-outlier-enroll",
        "revision": outlier["revision"],
    });
    let kept_sample = f.json_stdin(
        &["people", "keep-sample", "--spec-stdin"],
        &keep_sample_spec.to_string(),
    );
    assert_eq!(kept_sample["kept"]["sample_id"], "vp-outlier-enroll");
    let after_keep_sample = f.json(&["people", "recheck"]);
    assert!(
        after_keep_sample
            .get("kept_sample_outliers")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| arr.iter().any(|s| s["sample_id"] == "vp-outlier-enroll"))
    );
    let reopened_sample = f.json(&[
        "people",
        "reopen-identification",
        person.id.as_str(),
        "--sample",
        "vp-outlier-enroll",
    ]);
    assert_eq!(reopened_sample["reopened"], 1);
    // Missing --dry-run / --yes is refused.
    let missing_confirm = f.run(&[
        "people",
        "remove-sample",
        person.id.as_str(),
        "vp-outlier-enroll",
    ]);
    assert_ne!(missing_confirm.0, 0);

    let preview_remove = f.json(&[
        "people",
        "remove-sample",
        person.id.as_str(),
        "vp-outlier-enroll",
        "--dry-run",
    ]);
    assert_eq!(preview_remove["preview"], true);
    assert_eq!(preview_remove["sample_id"], "vp-outlier-enroll");
    let still_present = f.json(&["people", "recheck"]);
    assert!(
        still_present
            .get("sample_outliers")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| arr.iter().any(|s| s["sample_id"] == "vp-outlier-enroll"))
    );
    let removed = f.json(&[
        "people",
        "remove-sample",
        person.id.as_str(),
        "vp-outlier-enroll",
        "--yes",
    ]);
    assert_eq!(removed["sample_id"], "vp-outlier-enroll");
    let after_remove = f.json(&["people", "recheck"]);
    assert!(
        !after_remove
            .get("sample_outliers")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .any(|s| s["sample_id"] == "vp-outlier-enroll")
    );
}

/// A saved sample that holds a line given to someone else is listed with the
/// reason, and what the list returns keeps it.
#[test]
fn people_recheck_lists_saved_voices_to_keep_or_remove() {
    use broscribe_core::schema::{self, Assignment, Meeting, Person, Speaker, VoiceprintKind};
    use broscribe_core::{PersonId, SpeakerId, ops};

    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let model = Config::default().profile.speaker_embedding;
    let [ana, bia] = [("p-000001", "Ana Example"), ("p-000002", "Bia Example")]
        .map(|(id, name)| Person::new(PersonId::parse(id).unwrap(), name));
    let speaker_id = SpeakerId::new(1).unwrap();
    let mut meeting = Meeting::new(
        MeetingId::parse("m-000001").unwrap(),
        schema::Source::Import,
        chrono::DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z").unwrap(),
    );
    meeting.processing.status = schema::ProcessingStatus::Done;
    let mut speaker = Speaker::new(speaker_id, "t0");
    speaker.person_id = Some(ana.id.clone());
    speaker.assignment = Assignment::Confirmed;
    meeting.speakers.push(speaker);
    meeting.segments = [(0.0, 64.1), (64.1, 64.8)]
        .into_iter()
        .enumerate()
        .map(|(id, (start, end))| {
            serde_json::from_value(serde_json::json!({
                "id": id, "track": "t0", "speaker": "S1", "start": start, "end": end,
                "text": format!("Line {id}"),
            }))
            .unwrap()
        })
        .collect();
    let mut print: schema::Voiceprint = serde_json::from_value(serde_json::json!({
        "id": "vp-old", "model": model, "dim": 2, "strength": "confirmed",
        "vector_b64": schema::encode_vector(&[1.0, 0.0]),
        "source": {"kind": "confirmation", "meeting_id": meeting.id, "start": 0.0, "end": 66.0},
        "created_at": schema::now(),
    }))
    .unwrap();
    print.source.set_speaker(&meeting, speaker_id);
    assert_eq!(print.source.kind, VoiceprintKind::Confirmation);
    ops::with_index(&lib, |tx, index| {
        tx.save_person(&ana)?;
        tx.save_person(&bia)?;
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        tx.upsert_voiceprints(&ana.id, vec![print])?;
        let line = [ops::segment_fingerprint(&meeting.segments[1])];
        ops::set_utterance_people(tx, index, &meeting.id, &line, Some("Bia Example"), &model)
    })
    .unwrap();

    let found = f.json(&["people", "recheck"])["saved_voices"].clone();
    assert_eq!(found["checked"], 1);
    let sample = &found["samples"][0];
    assert_eq!(sample["doubt"], "other_voice");
    assert_eq!(sample["stretch"], serde_json::json!([64.1, 64.8]));
    let text = f.run(&["people", "recheck", "Ana Example"]).1;
    let row = "Ana Example · sample vp-old · m-000001 · someone else speaks from 00:01:04.1 to 00:01:04.8";
    assert!(text.contains(row), "{text}");
    let spec = serde_json::json!({
        "person_id": sample["person_id"],
        "sample_id": sample["sample_id"],
        "revision": sample["revision"],
    });
    f.json_stdin(
        &["people", "keep-sample", "--spec-stdin"],
        &spec.to_string(),
    );
    let kept = f.json(&["people", "recheck"]);
    assert_eq!(kept["saved_voices"]["samples"][0]["kept"], true);
    let text = f
        .run(&["people", "remove-sample", "Ana Example", "vp-old", "--yes"])
        .1;
    assert!(
        text.contains("name the speaker again in the meeting"),
        "{text}"
    );
    let empty = f.json(&["people", "recheck"]);
    assert_eq!(empty["saved_voices"]["samples"], serde_json::json!([]));
}

#[test]
fn both_self_enrollment_paths_cap_confirmed_samples_and_request_rechecking() {
    use broscribe_core::identity::MAX_CONFIRMED;
    use broscribe_core::queue::Queue;
    use broscribe_core::schema::{self, Voiceprint, VoiceprintKind, VoiceprintSource};

    for passage in [false, true] {
        let f = Fixture::new();
        let lib = Library::open(f.lib()).unwrap();
        let model = Config::default().profile.speaker_embedding;
        let mut person = schema::Person::new(lib.new_person_id(), "Synthetic Lee");
        person.is_self = true;
        lib.write(|tx| {
            tx.save_person(&person)?;
            tx.upsert_voiceprints(
                &person.id,
                (0..MAX_CONFIRMED)
                    .map(|i| {
                        let mut vector = vec![0.0; 16];
                        vector[i % 16] = 1.0;
                        Voiceprint {
                            id: format!("synthetic-voice-{i}"),
                            model: model.clone(),
                            dim: vector.len(),
                            vector_b64: schema::encode_vector(&vector),
                            source: VoiceprintSource {
                                kind: VoiceprintKind::Hint,
                                meeting_id: None,
                                sha256: None,
                                start: 0.0,
                                end: 2.0,
                                ranges: Vec::new(),
                                speaker_id: None,
                                speaker_track: None,
                                speaker_namespace: String::new(),
                                line: None,
                            },
                            device: None,
                            strength: schema::Strength::Confirmed,
                            created_at: schema::now(),
                        }
                    })
                    .collect(),
            )
        })
        .unwrap();
        let result = if passage {
            let wav = f.passage_wav("full-passages.wav", 200.0);
            f.json(&["setup", "voice", "--from-file", wav.to_str().unwrap()])
        } else {
            let wav = f.wav("full-range.wav");
            f.json(&[
                "setup",
                "--enroll-me",
                wav.to_str().unwrap(),
                "--range",
                "0.5-4.5",
            ])["enrollment"]
                .clone()
        };
        assert_eq!(result["person_id"], person.id.as_str());
        let prints = lib.load_voiceprints(&person.id).unwrap().embeddings;
        assert_eq!(prints.len(), MAX_CONFIRMED);
        assert!(
            prints
                .iter()
                .any(|print| print.source.kind == VoiceprintKind::Enrollment)
        );
        let queue = Queue::open(lib.root()).unwrap();
        let job = queue
            .get(&broscribe_core::learning::profile_job_id(
                &f.library(),
                &model,
            ))
            .unwrap();
        assert_eq!(
            broscribe_core::learning::ReidentifyInput::of(&job)
                .unwrap()
                .requested,
            1
        );
    }
}

#[track_caller]
fn assert_unconfirmed(v: &Value, issue: &str) {
    assert_eq!(v["committed"], false, "{v}");
    assert_eq!(v["reason"], "confirmation_unconfirmed", "{v}");
    assert_eq!(v["confirmation_issue"], issue, "{v}");
    assert_eq!(v["voiceprints"], 0, "{v}");
    assert!(v["enrollment_file"].is_null(), "{v}");
    assert_eq!(
        v["confirmation_min_speech_s"].as_f64(),
        Some(CONFIRM_MIN_SPEECH_S),
        "{v}"
    );
}

#[test]
fn setup_voice_report_unconfirmed_saves_nothing_until_an_explicit_save() {
    let f = Fixture::new();
    f.set_session(Some("s-1"));
    let config_file = f.data_dir().join(broscribe_core::config::CONFIG_FILE);
    let short_phrase = |name: &str| {
        let p = f.tmp.path().join("in").join(name);
        write_wav(&p, &sine(200.0, 0.1, 0.5));
        p
    };
    let flagged = |passage: &Path, phrase: &Path| {
        let v = f.json(&[
            "setup",
            "voice",
            "--from-file",
            passage.to_str().unwrap(),
            "--confirm-file",
            phrase.to_str().unwrap(),
            "--report-unconfirmed",
            "--session",
            "s-1",
            "--keep-as-enrollment",
            "--name",
            "Robin Example",
        ]);
        assert!(passage.exists() && phrase.exists(), "preserved: {v}");
        v
    };
    let assert_report = |v: &Value, issue: &str| {
        assert_unconfirmed(v, issue);
        assert!(v["model"].is_string(), "{v}");
        assert!(v.get("person_id").is_none(), "{v}");
        assert!(v["checks"]["duration_s"].is_number(), "{v}");
        let phrase_checks = &v["confirmation_checks"];
        assert!(phrase_checks["duration_s"].is_number(), "{v}");
        let warnings = phrase_checks["warnings"].as_array().unwrap();
        assert!(!warnings.iter().any(|w| w == "short_speech"), "{v}");
        let speech_s = phrase_checks["speech_s"].as_f64().unwrap();
        assert_eq!(issue == "too_short", speech_s < CONFIRM_MIN_SPEECH_S, "{v}");
    };

    // Without the flag, a phrase too short to compare stays an error.
    let config_before = std::fs::read(&config_file).unwrap();
    let wav = f.passage_wav("p0.wav", 200.0);
    let phrase = short_phrase("c0.wav");
    let (code, out, _) = f.run(&[
        "--json",
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--confirm-file",
        phrase.to_str().unwrap(),
        "--session",
        "s-1",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(code, 1, "{out}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["error"]["code"], "invalid_input", "{e}");

    // A different voice: a report with the real comparison, nothing saved.
    let v = flagged(
        &f.passage_wav("p1.wav", 200.0),
        &f.phrase_wav("c1.wav", 440.0),
    );
    assert_report(&v, "below_threshold");
    assert_eq!(v["confirmation"]["passed"], false, "{v}");
    assert_eq!(v["confirmation"]["method"], "calibrated", "{v}");
    let score = v["confirmation"]["score"].as_f64().unwrap();
    assert!(
        score < v["confirmation"]["threshold"].as_f64().unwrap(),
        "{v}"
    );

    // Too short to compare: no comparison and no score to report.
    let v = flagged(&f.passage_wav("p2.wav", 200.0), &short_phrase("c2.wav"));
    assert_report(&v, "too_short");
    assert!(v["confirmation"].is_null(), "{v}");

    // The text output says the check was inconclusive, not that the session
    // was cancelled or that the voice was enrolled.
    let wav = f.passage_wav("p3.wav", 200.0);
    let phrase = f.phrase_wav("c3.wav", 440.0);
    let (code, out, err) = f.run(&[
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--confirm-file",
        phrase.to_str().unwrap(),
        "--report-unconfirmed",
        "--session",
        "s-1",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("inconclusive"), "{out}");
    assert!(out.contains("without --confirm-file"), "{out}");
    assert!(
        !out.contains("cancelled") && !out.contains("Enrolled"),
        "{out}"
    );

    assert!(f.library().self_person().unwrap().is_none());
    assert_eq!(std::fs::read(&config_file).unwrap(), config_before);

    // The user's explicit save of the first recording without the phrase.
    let wav = f.passage_wav("p4.wav", 200.0);
    let v = f.json(&[
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--session",
        "s-1",
        "--keep-as-enrollment",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(v["committed"], true, "{v}");
    assert!(v["confirmation"].is_null(), "{v}");
    let kept = PathBuf::from(v["enrollment_file"].as_str().unwrap());
    let sha = kept.file_stem().unwrap().to_str().unwrap().to_owned();
    let lib = f.library();
    let me = lib.self_person().unwrap().unwrap();
    let vps = lib.load_voiceprints(&me.id).unwrap();
    assert_eq!(
        vps.embeddings.len() as u64,
        v["voiceprints"].as_u64().unwrap()
    );
    assert!(
        vps.embeddings
            .iter()
            .all(|e| e.source.sha256.as_deref() == Some(sha.as_str())),
        "only the first recording is enrolled"
    );
    let (_, out, _) = f.run(&["setup", "voice", "--delete-enrollment"]);
    assert!(out.contains("Deleted 1"), "{out}");

    // A later unconfirmed redo (same voice, unreachable calibrated
    // threshold) leaves the saved profile and config alone.
    set_suggest(&f, Some(1.5));
    let config_before = std::fs::read(&config_file).unwrap();
    let v = flagged(
        &f.passage_wav("p5.wav", 200.0),
        &f.phrase_wav("c5.wav", 200.0),
    );
    assert_report(&v, "below_threshold");
    assert_eq!(v["confirmation"]["method"], "calibrated", "{v}");
    assert_eq!(lib.load_voiceprints(&me.id).unwrap(), vps);
    assert_eq!(std::fs::read(&config_file).unwrap(), config_before);
    assert!(
        !lib.person_dir(&me.id).join("enrollment").exists(),
        "no passage kept"
    );

    // A matching phrase with the flag commits as usual.
    set_suggest(&f, None);
    let v = flagged(
        &f.passage_wav("p6.wav", 200.0),
        &f.phrase_wav("c6.wav", 200.0),
    );
    assert_eq!(v["committed"], true, "{v}");
    assert!(v.get("reason").is_none(), "{v}");
    assert_eq!(v["confirmation"]["passed"], true, "{v}");
    assert!(v["voiceprints"].as_u64().unwrap() >= 4, "{v}");
    let config = Config::load(&f.data_dir()).unwrap();
    assert!(config.setup.completed_steps.iter().any(|s| s == "voice"));
}

#[test]
fn setup_voice_report_unconfirmed_keeps_cancellation_and_reading_errors() {
    let mut f = Fixture::new();
    f.set_session(Some("s-new"));
    let run_flagged = |f: &Fixture, passage: &Path, phrase: &Path, session: &str| {
        f.run(&[
            "--json",
            "setup",
            "voice",
            "--from-file",
            passage.to_str().unwrap(),
            "--confirm-file",
            phrase.to_str().unwrap(),
            "--report-unconfirmed",
            "--session",
            session,
            "--name",
            "Robin Example",
        ])
    };

    // A superseded session reports its cancellation, not an offer to save.
    let (code, out, _) = run_flagged(
        &f,
        &f.passage_wav("old.wav", 200.0),
        &f.phrase_wav("old-c.wav", 440.0),
        "s-old",
    );
    assert_eq!(code, 0, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["committed"], false, "{v}");
    assert_eq!(v["reason"], "session_superseded", "{v}");
    assert!(v.get("confirmation_issue").is_none(), "{v}");

    // A first recording with too few usable parts stays an error.
    let short = f.tmp.path().join("in").join("short.wav");
    write_wav(&short, &spoken(18.0, 0.5));
    let (code, out, _) = run_flagged(&f, &short, &f.phrase_wav("c1.wav", 440.0), "s-new");
    assert_eq!(code, 1, "{out}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["error"]["code"], "invalid_input", "{e}");

    // So does a reading whose parts the speaker model cannot embed.
    f.deps.models = Box::new(UnembeddableProvider);
    let (code, out, _) = run_flagged(
        &f,
        &f.passage_wav("p2.wav", 200.0),
        &f.phrase_wav("c2.wav", 200.0),
        "s-new",
    );
    assert_eq!(code, 1, "{out}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["error"]["code"], "invalid_input", "{e}");
    assert!(f.library().self_person().unwrap().is_none());

    // The flag needs both recordings and no other source or mode.
    let wav = f.passage_wav("p3.wav", 200.0);
    let phrase = f.phrase_wav("c3.wav", 200.0);
    let (wav, phrase) = (wav.to_str().unwrap(), phrase.to_str().unwrap());
    let refused: [&[&str]; 4] = [
        &["--from-file", wav, "--report-unconfirmed"],
        &["--mic", "--report-unconfirmed"],
        &["--confirm-file", phrase, "--report-unconfirmed"],
        &["--show-passage", "--report-unconfirmed"],
    ];
    for extra in refused {
        let mut args = vec!["setup", "voice"];
        args.extend_from_slice(extra);
        let (code, out, err) = f.run(&args);
        assert_eq!(code, 2, "{extra:?}: {out}{err}");
    }
    assert!(Path::new(wav).is_file() && Path::new(phrase).is_file());
}

/// Shares a fake microphone with the test so it can count captures.
struct SharedMic(std::sync::Arc<FakeMicCapture>);
impl broscribe_platform::MicCapture for SharedMic {
    fn devices(&self) -> broscribe_core::Result<Vec<broscribe_platform::AudioDevice>> {
        broscribe_platform::MicCapture::devices(self.0.as_ref())
    }
    fn start(
        &self,
        device: Option<&str>,
        sink: broscribe_platform::MicSink,
    ) -> broscribe_core::Result<Box<dyn broscribe_platform::CaptureSession>> {
        broscribe_platform::MicCapture::start(self.0.as_ref(), device, sink)
    }
}

#[test]
fn setup_voice_mic_stops_after_a_first_recording_without_enough_parts() {
    let mut f = Fixture::new();
    let mut mic = fake_mic();
    mic.chunks = 180; // 18 s: three usable parts
    let mic = std::sync::Arc::new(mic);
    f.deps.mic = Box::new(SharedMic(mic.clone()));
    let phrase = f.json(&["setup", "voice", "--show-passage"])["confirmation_phrase"]
        .as_str()
        .unwrap()
        .to_owned();
    let (code, out, err) = f.run(&[
        "--json",
        "setup",
        "voice",
        "--mic",
        "--seconds",
        "18",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(code, 1, "{out}{err}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["error"]["code"], "invalid_input", "{e}");
    assert_eq!(mic.started.lock().unwrap().len(), 1, "no second capture");
    assert!(
        !err.contains(&phrase),
        "the phrase was never asked for: {err}"
    );
    assert!(f.library().self_person().unwrap().is_none());
}

type VadInputs = std::sync::Arc<std::sync::Mutex<Vec<usize>>>;

/// The fake VAD, recording the length of every input it analyses.
struct RecordingVad(VadInputs, broscribe_models::fakes::EnergyVad);
impl broscribe_models::Vad for RecordingVad {
    fn segments(
        &mut self,
        samples: &[f32],
    ) -> broscribe_core::Result<Vec<broscribe_models::SpeechSegment>> {
        self.0.lock().unwrap().push(samples.len());
        broscribe_models::Vad::segments(&mut self.1, samples)
    }
}
struct RecordingVadProvider(VadInputs);
impl broscribe_models::ModelProvider for RecordingVadProvider {
    fn load(
        &self,
        _: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        panic!("an enrollment must not load speech recognition or diarization")
    }
    fn load_vad(&self, _: &str) -> broscribe_core::Result<Box<dyn broscribe_models::Vad + Send>> {
        Ok(Box::new(RecordingVad(self.0.clone(), Default::default())))
    }
    fn load_asr(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::Asr + Send>> {
        broscribe_models::ModelProvider::load_asr(&FakeModelProvider::default(), model)
    }
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        broscribe_models::ModelProvider::load_embedder(&FakeModelProvider::default(), model)
    }
}

#[test]
fn setup_voice_mic_analyses_the_first_recording_once() {
    let mut f = Fixture::new();
    let inputs = VadInputs::default();
    f.deps.models = Box::new(RecordingVadProvider(inputs.clone()));
    let mic = std::sync::Arc::new(fake_mic());
    f.deps.mic = Box::new(SharedMic(mic.clone()));
    let v = f.json(&[
        "setup",
        "voice",
        "--mic",
        "--seconds",
        "22",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(v["committed"], true, "{v}");
    assert_eq!(mic.started.lock().unwrap().len(), 2);
    // The 22 s reading once (the early check, reused by enrollment), then
    // the fixed-length confirmation capture.
    assert_eq!(
        *inputs.lock().unwrap(),
        [22 * 16_000, CONFIRM_MAX_CAPTURE_S as usize * 16_000]
    );
}

#[test]
fn setup_voice_mic_needs_the_voice_model_before_the_reading() {
    let mut f = Fixture::new();
    f.deps.models = Box::new(InstalledOnlyProvider {
        data_dir: f.data_dir(),
    });
    let mic = std::sync::Arc::new(fake_mic());
    f.deps.mic = Box::new(SharedMic(mic.clone()));
    let (code, out, _) = f.run(&[
        "--json",
        "setup",
        "voice",
        "--mic",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(code, 1, "{out}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["error"]["code"], "model_missing", "{e}");
    assert!(mic.started.lock().unwrap().is_empty());
}

/// Saves its meeting once, while the speaker model embeds the first turn: what
/// another process can do to a meeting being sampled. The model then returns
/// its vector.
#[derive(Clone)]
struct ChangeWhileEmbedding(
    std::sync::Arc<std::sync::Mutex<Option<(Library, broscribe_core::schema::Meeting)>>>,
    Option<Vec<f32>>,
);
impl broscribe_models::ModelProvider for ChangeWhileEmbedding {
    fn load(
        &self,
        _: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        unreachable!()
    }
    fn load_vad(&self, _: &str) -> broscribe_core::Result<Box<dyn broscribe_models::Vad + Send>> {
        unreachable!()
    }
    fn load_asr(&self, _: &str) -> broscribe_core::Result<Box<dyn broscribe_models::Asr + Send>> {
        unreachable!()
    }
    fn load_embedder(
        &self,
        _: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        Ok(Box::new(self.clone()))
    }
}
impl broscribe_models::SpeakerEmbedder for ChangeWhileEmbedding {
    fn model_id(&self) -> &str {
        "synthetic"
    }
    fn dim(&self) -> usize {
        16
    }
    fn embed(&self, _: &[f32]) -> broscribe_core::Result<Option<Vec<f32>>> {
        if let Some((lib, changed)) = self.0.lock().unwrap().take() {
            lib.write(|tx| tx.save_meeting(&changed))?;
        }
        Ok(self.1.clone())
    }
}

#[test]
fn setup_voice_from_meeting_checks_the_speaker_before_changing_me() {
    use broscribe_core::SpeakerId;
    let mut f = Fixture::new();
    f.json(&["setup", "--non-interactive", "--name", "Robin Example"]);
    // Me on disk, in the index and in the config.
    let state = |f: &Fixture| {
        (
            f.library().self_person().unwrap().unwrap(),
            f.json(&["people"]),
            Config::load(&f.data_dir()).unwrap(),
        )
    };
    let me = state(&f);
    let [s1, s2] = [1, 2].map(|n| SpeakerId::new(n).unwrap());
    let refused = |f: &Fixture, id: &str, speaker: &str| {
        let (code, out, _) = f.run(&[
            "--json",
            "setup",
            "voice",
            "--from",
            id,
            "--speaker",
            speaker,
            "--name",
            "New Example",
        ]);
        assert_eq!(code, 1, "{out}");
        assert_eq!(state(f), me);
        let e: Value = serde_json::from_str(&out).unwrap();
        e["error"]["code"].as_str().unwrap().to_owned()
    };

    // Without the voice model there are no samples, so only the meeting
    // itself can refuse the speaker.
    let id = import_one(&f, "sampled.wav");
    f.deps.models = Box::new(InstalledOnlyProvider {
        data_dir: f.data_dir(),
    });
    assert_eq!(refused(&f, &id, "S9"), "not_found");

    // The speakers are grouped, or the speaker's turns move, while sampled.
    let mid = MeetingId::parse(&id).unwrap();
    let original = f.library().load_meeting(&mid).unwrap();
    let mut grouped = original.clone();
    grouped
        .speaker_groups
        .push(broscribe_core::schema::SpeakerGroup::new(
            s1,
            [s2],
            broscribe_core::schema::GroupOrigin::User,
        ));
    let mut moved = original.clone();
    for s in &mut moved.segments {
        s.speaker = Some(s1);
    }
    // Merging a speaker's last line removes them; no turn left, no sample.
    let mut removed = moved.clone();
    removed.speakers.retain(|s| s.id != s2);
    let vector = Some(vec![0.25; 16]);
    for (expected, changed, vector) in [
        ("speakers_regrouped", grouped, vector.clone()),
        ("invalid_input", moved, vector),
        ("not_found", removed, None),
    ] {
        let lib = f.library();
        lib.write(|tx| tx.save_meeting(&original)).unwrap();
        f.deps.models = Box::new(ChangeWhileEmbedding(
            std::sync::Arc::new(std::sync::Mutex::new(Some((lib, changed)))),
            vector,
        ));
        assert_eq!(refused(&f, &id, "S2"), expected);
    }

    // What only a reading has is refused, not ignored.
    for reading in [
        &["--keep-as-enrollment"][..],
        &["--device", "desk"],
        &["--seconds", "20"],
    ] {
        let from = ["setup", "voice", "--from", &id, "--speaker", "S2"];
        let (code, _, _) = f.run(&[&from[..], reading].concat());
        assert_eq!(code, 2, "{reading:?}");
    }
}

/// The confirmation voice of the probe tests: quieter than the 0.5 reading,
/// so the speaker model can tell which recording an input came from.
const PHRASE_AMPLITUDE: f32 = 0.3;
/// What the probing speaker model does with confirmation audio.
const PHRASE_EMBEDS: u8 = 0;
const PHRASE_NO_VECTOR: u8 = 1;
const PHRASE_FAILS: u8 = 2;

/// The fake model set with a speaker model that counts the confirmation
/// inputs it is given and treats them as `mode` says; the reading's inputs
/// embed as usual.
#[derive(Clone, Default)]
struct PhraseProbe {
    phrase_inputs: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    mode: std::sync::Arc<std::sync::atomic::AtomicU8>,
}
impl PhraseProbe {
    fn set_mode(&self, mode: u8) {
        self.mode.store(mode, std::sync::atomic::Ordering::SeqCst);
    }
    /// Confirmation inputs embedded since the last call.
    fn take_phrase_inputs(&self) -> usize {
        self.phrase_inputs
            .swap(0, std::sync::atomic::Ordering::SeqCst)
    }
    fn embedder(
        &self,
        inner: Box<dyn broscribe_models::SpeakerEmbedder + Send>,
    ) -> Box<dyn broscribe_models::SpeakerEmbedder + Send> {
        Box::new(ProbeEmbedder {
            inner,
            probe: self.clone(),
        })
    }
}
impl broscribe_models::ModelProvider for PhraseProbe {
    fn load(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        let set = broscribe_models::ModelProvider::load(&FakeModelProvider::default(), profile)?;
        Ok(broscribe_models::ModelSet {
            embedder: self.embedder(set.embedder),
            vad: set.vad,
            asr: set.asr,
            diarizer: set.diarizer,
        })
    }
    fake_speech_loaders!();
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        let inner =
            broscribe_models::ModelProvider::load_embedder(&FakeModelProvider::default(), model)?;
        Ok(self.embedder(inner))
    }
}
struct ProbeEmbedder {
    inner: Box<dyn broscribe_models::SpeakerEmbedder + Send>,
    probe: PhraseProbe,
}
impl broscribe_models::SpeakerEmbedder for ProbeEmbedder {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn dim(&self) -> usize {
        self.inner.dim()
    }
    fn embed(&self, samples: &[f32]) -> broscribe_core::Result<Option<Vec<f32>>> {
        let peak = samples.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        if (PHRASE_AMPLITUDE - peak).abs() < 0.05 {
            self.probe
                .phrase_inputs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.probe.mode.load(std::sync::atomic::Ordering::SeqCst) {
                PHRASE_NO_VECTOR => return Ok(None),
                PHRASE_FAILS => {
                    return Err(broscribe_core::Error::Inference(
                        "synthetic speaker model failure".into(),
                    ));
                }
                _ => {}
            }
        }
        self.inner.embed(samples)
    }
}

/// `seconds` of the probe tests' confirmation voice.
fn phrase_voice(freq: f32, seconds: f64) -> Vec<f32> {
    sine(freq, seconds, PHRASE_AMPLITUDE)
}

#[test]
fn setup_voice_confirmation_needs_detected_speech_before_comparing() {
    let mut f = Fixture::new();
    let probe = PhraseProbe::default();
    f.deps.models = Box::new(probe.clone());
    f.set_session(Some("s-1"));
    let config_file = f.data_dir().join(broscribe_core::config::CONFIG_FILE);
    let config_before = std::fs::read(&config_file).unwrap();
    // Runs with both recordings (the reading at 200 Hz); returns the exit
    // code and the JSON output, after checking both inputs were preserved.
    let run = |name: &str, phrase: &[f32], flagged: bool| {
        let passage = f.passage_wav(&format!("{name}-p.wav"), 200.0);
        let phrase_file = f.tmp.path().join("in").join(format!("{name}-c.wav"));
        write_wav(&phrase_file, phrase);
        let mut args = vec![
            "--json",
            "setup",
            "voice",
            "--from-file",
            passage.to_str().unwrap(),
            "--confirm-file",
            phrase_file.to_str().unwrap(),
            "--session",
            "s-1",
            "--keep-as-enrollment",
            "--name",
            "Robin Example",
        ];
        if flagged {
            args.push("--report-unconfirmed");
        }
        let (code, out, err) = f.run(&args);
        assert!(
            passage.exists() && phrase_file.exists(),
            "preserved: {out}{err}"
        );
        let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}{err}"));
        (code, v)
    };
    let report = |name: &str, phrase: &[f32], issue: &str| {
        let (code, v) = run(name, phrase, true);
        assert_eq!(code, 0, "{v}");
        assert_unconfirmed(&v, issue);
        if issue == "below_threshold" {
            assert!(v["confirmation"]["score"].is_number(), "{v}");
        } else {
            assert!(
                v["confirmation"].is_null(),
                "no score without a comparison: {v}"
            );
        }
        v
    };
    let speech_s = |v: &Value| v["confirmation_checks"]["speech_s"].as_f64().unwrap();
    let rejected = |code: i32, v: &Value| {
        assert_eq!(code, 1, "{v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{v}");
        v["error"]["message"].as_str().unwrap().to_owned()
    };

    // Four short bursts spread over a 25 s capture: the speech span and the
    // capture are far longer than the minimum, the detected speech is not.
    let mut scattered = silence(3.0);
    for _ in 0..4 {
        scattered.extend(phrase_voice(440.0, 1.8));
        scattered.extend(silence(3.0));
    }
    scattered.extend(silence(2.8));
    let v = report("scattered", &scattered, "too_short");
    let scattered_s = speech_s(&v);
    assert!((7.0..CONFIRM_MIN_SPEECH_S).contains(&scattered_s), "{v}");
    assert!((v["confirmation_checks"]["duration_s"].as_f64().unwrap() - 25.0).abs() < 0.01);
    assert_eq!(
        probe.take_phrase_inputs(),
        0,
        "never given to the speaker model"
    );
    // Without the flag: an error, still without a comparison or model call.
    let (code, v) = run("scattered-plain", &scattered, false);
    let message = rejected(code, &v);
    assert!(!message.contains("threshold"), "{message}");
    assert_eq!(probe.take_phrase_inputs(), 0);

    // The exact boundary (whole 32 ms VAD frames): one frame short is too
    // short; exactly the minimum is compared (a different voice here).
    let v = report("below", &phrase_voice(440.0, 7.968), "too_short");
    assert!((speech_s(&v) - 7.968).abs() < 1e-9, "{v}");
    assert_eq!(probe.take_phrase_inputs(), 0);
    let v = report("exact", &phrase_voice(440.0, 8.0), "below_threshold");
    assert_eq!(speech_s(&v), CONFIRM_MIN_SPEECH_S, "{v}");
    assert_eq!(probe.take_phrase_inputs(), 1);

    // Enough speech, but the speaker model gives no vector: unusable, not
    // too short; with or without the flag.
    probe.set_mode(PHRASE_NO_VECTOR);
    let v = report("unusable", &phrase_voice(200.0, 9.0), "unusable");
    assert!(speech_s(&v) >= CONFIRM_MIN_SPEECH_S, "{v}");
    assert_eq!(probe.take_phrase_inputs(), 1);
    let (code, v) = run("unusable-plain", &phrase_voice(200.0, 9.0), false);
    let message = rejected(code, &v);
    assert!(message.contains("9.0 s"), "{message}");
    assert!(!message.contains("threshold"), "{message}");
    assert_eq!(probe.take_phrase_inputs(), 1);

    // A real speaker-model failure stays an error, even with the flag.
    probe.set_mode(PHRASE_FAILS);
    let (code, v) = run("failed", &phrase_voice(200.0, 9.0), true);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "inference", "{v}");
    assert_eq!(probe.take_phrase_inputs(), 1);
    probe.set_mode(PHRASE_EMBEDS);

    // None of that saved anything or marked the step.
    assert!(f.library().self_person().unwrap().is_none());
    assert_eq!(std::fs::read(&config_file).unwrap(), config_before);

    // Enough speech in the same voice between long silences confirms.
    let mut padded = silence(8.0);
    padded.extend(phrase_voice(200.0, 9.0));
    padded.extend(silence(8.0));
    let (code, v) = run("padded", &padded, true);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["committed"], true, "{v}");
    assert_eq!(v["confirmation"]["passed"], true, "{v}");
    assert_eq!(probe.take_phrase_inputs(), 1);
    let me = f.library().self_person().unwrap().unwrap();
    let vps = f.library().load_voiceprints(&me.id).unwrap();

    // A later too-short redo leaves that enrollment alone; the explicit
    // save without the phrase still works.
    let config_before = std::fs::read(&config_file).unwrap();
    report("redo", &phrase_voice(200.0, 5.0), "too_short");
    assert_eq!(f.library().load_voiceprints(&me.id).unwrap(), vps);
    assert_eq!(std::fs::read(&config_file).unwrap(), config_before);
    let wav = f.passage_wav("skip.wav", 200.0);
    let v = f.json(&[
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--session",
        "s-1",
        "--name",
        "Robin Example",
    ]);
    assert_eq!(v["committed"], true, "{v}");
    assert!(v["confirmation"].is_null(), "{v}");
    let config = Config::load(&f.data_dir()).unwrap();
    assert!(config.setup.completed_steps.iter().any(|s| s == "voice"));
}

/// A microphone that plays one scripted recording per capture.
struct ScriptedMic(std::sync::Mutex<std::collections::VecDeque<Vec<f32>>>);
impl broscribe_platform::MicCapture for ScriptedMic {
    fn devices(&self) -> broscribe_core::Result<Vec<broscribe_platform::AudioDevice>> {
        broscribe_platform::MicCapture::devices(&fake_mic())
    }
    fn start(
        &self,
        _: Option<&str>,
        mut sink: broscribe_platform::MicSink,
    ) -> broscribe_core::Result<Box<dyn broscribe_platform::CaptureSession>> {
        let samples = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted capture");
        for chunk in samples.chunks(1_600) {
            sink(broscribe_platform::MicChunk::new(chunk.to_vec(), 16_000));
        }
        Ok(Box::new(ScriptedSession(Some(sink))))
    }
}
struct ScriptedSession(Option<broscribe_platform::MicSink>);
impl broscribe_platform::CaptureSession for ScriptedSession {
    fn sample_rate(&self) -> u32 {
        16_000
    }
    fn failure(&self) -> Option<String> {
        None
    }
    fn stop(mut self: Box<Self>) -> broscribe_core::Result<()> {
        drop(self.0.take());
        Ok(())
    }
}

#[test]
fn setup_voice_mic_confirmation_counts_detected_speech_not_capture_time() {
    let mut f = Fixture::new();
    let capture = CONFIRM_MAX_CAPTURE_S as f64;
    // A full-length confirmation capture holding `speech` seconds of voice.
    let confirmation = |speech: f64| {
        let mut a = silence(3.0);
        a.extend(sine(200.0, speech, 0.5));
        a.extend(silence(capture - 3.0 - speech));
        a
    };
    f.deps.mic = Box::new(ScriptedMic(std::sync::Mutex::new(
        [
            sine(200.0, 22.0, 0.5),
            confirmation(6.0),
            sine(200.0, 22.0, 0.5),
            confirmation(10.0),
        ]
        .into(),
    )));
    let text = f.json(&["setup", "voice", "--show-passage"])["confirmation_phrase"]
        .as_str()
        .unwrap()
        .to_owned();
    let args = [
        "--json",
        "setup",
        "voice",
        "--mic",
        "--seconds",
        "22",
        "--name",
        "Robin Example",
    ];

    // 6 s of voice in a 25 s capture: refused, nothing saved.
    let (code, out, err) = f.run(&args);
    assert_eq!(code, 1, "{out}{err}");
    let e: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(e["error"]["code"], "invalid_input", "{e}");
    assert!(
        err.contains(&text),
        "the confirmation text was shown: {err}"
    );
    assert!(f.library().self_person().unwrap().is_none());
    let config = Config::load(&f.data_dir()).unwrap();
    assert!(!config.setup.completed_steps.iter().any(|s| s == "voice"));

    // 10 s of voice in the same capture length is compared and confirms.
    let v = f.json(&args[1..]);
    assert_eq!(v["committed"], true, "{v}");
    assert_eq!(v["confirmation"]["passed"], true, "{v}");
}

#[test]
fn setup_try_preserves_source_with_or_without_saving_a_meeting() {
    let f = Fixture::new();
    let wav = f.wav("try.wav");
    let original = std::fs::read(&wav).unwrap();
    let v = f.json(&["setup", "try", "--from-file", wav.to_str().unwrap()]);
    assert!(v["transcript"].as_str().unwrap().contains("pricing"), "{v}");
    assert!(v["meeting_id"].is_null());
    assert_eq!(v["me"], "none");
    assert_eq!(v["recognised_me"], false);
    assert_eq!(std::fs::read(&wav).unwrap(), original);

    let wav = f.wav("Synthetic sample.WAV");
    let v = f.json(&[
        "setup",
        "try",
        "--from-file",
        wav.to_str().unwrap(),
        "--save-as-meeting",
    ]);
    assert_eq!(v["me"], "none");
    let id = v["meeting_id"].as_str().unwrap().to_owned();
    assert!(wav.exists());
    let (code, out, _) = f.run(&["show", &id]);
    assert_eq!(code, 0, "{out}");
    let library = f.library();
    let meeting = library
        .load_meeting(&broscribe_core::MeetingId::parse(&id).unwrap())
        .unwrap();
    assert_eq!(meeting.recording.unwrap().path, Path::new("audio.wav"));
    assert_eq!(meeting.title.as_deref(), Some("Synthetic sample"));

    let v = f.json(&["setup", "try", "--seconds", "5"]);
    assert!(v["duration_s"].as_f64().unwrap() > 4.0, "{v}");
}

#[test]
fn confirmed_repair_reports_completed_scopes_and_kicks_recheck_when_index_changes() {
    let (code, report, notes) = run_repair_with_pending_deletion();
    assert_eq!(code, 1, "{report}");
    assert_eq!(report["status"], "partly_done", "{report}");
    let scopes = &report["scopes"];
    for scope in ["temps", "identity"] {
        assert_eq!(scopes[scope]["status"], "done", "{report}");
    }
    assert_eq!(scopes["temps"]["removed"], 1);
    assert_eq!(scopes["deletions"]["status"], "done");
    assert_eq!(scopes["deletions"]["finished"], 0);
    assert_eq!(scopes["identity"]["samples_removed"], 1);
    assert_eq!(scopes["identity"]["rechecks_requested"], 1);
    assert_eq!(scopes["index"]["status"], "preview_changed");
    assert!(
        scopes["index"]["message"]
            .as_str()
            .unwrap()
            .contains("Meeting files changed")
    );
    assert_eq!(report["agent_notified"], false);
    assert!(notes.contains("rechecked in the background"), "{notes}");
}

#[test]
fn r27_discard_legacy_deletion_keeps_journal_and_intent_obligations() {
    use broscribe_core::lifecycle as life;

    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let deleting = lib.root().join(".deleting");
    let journal = f.data_dir().join("journal");
    let session = journal.join("s-0000a2");
    std::fs::create_dir_all(&session).unwrap();
    let audio = session.join("synthetic.wav");
    std::fs::write(&audio, b"synthetic audio").unwrap();
    life::write_discard_intent(&journal, "s-0000a2").unwrap();
    let intent = life::discard_intent_path(&journal, "s-0000a2").unwrap();
    std::fs::create_dir_all(&deleting).unwrap();
    let marker = deleting.join("m-0000a2.json");
    std::fs::write(
        &marker,
        serde_json::json!({
            "meeting_id": "m-0000a2", "journal_root": journal, "session_id": "s-0000a2",
            "owns_journal": true, "created_at": broscribe_core::schema::now(),
        })
        .to_string(),
    )
    .unwrap();

    let list = f.json(&["cleanup", "list"]);
    assert_pending(
        &serde_json::json!({ "pending": list["pending"][0] }),
        &session,
        "legacy",
    );
    std::fs::write(&marker, b"damaged marker").unwrap();
    move_out(&f, &marker);
    let target = "meeting:m-0000a2";
    let retry = f.json(&["cleanup", "retry", target]);
    assert_eq!(retry["state"], "pending");
    assert_pending(&retry, &session, "legacy");
    assert!(audio.exists());
    move_out(&f, &session);
    let retry = f.json(&["cleanup", "retry", target]);
    assert_eq!(retry["state"], "pending");
    assert_pending(&retry, &intent, "legacy");
    move_out(&f, &intent);
    assert_eq!(f.json(&["cleanup", "retry", target])["state"], "deleted");
}

fn list_session_journal(lib: &Library, root: &Path, session: &str, journal: &Path) {
    use broscribe_core::ledger::{Kind, Owner, Store};
    Store::journal(root, lib.root())
        .record(&Owner::Session(session.into()), journal, Kind::Journal)
        .unwrap();
}

#[test]
fn r47_cleanup_retry_confirms_only_the_listed_legacy_discard() {
    use broscribe_core::cleanup::{self, Doubt, PendingEntry, Target};
    use broscribe_core::lifecycle as life;

    let f = Fixture::new();
    let data_dir = f.data_dir();
    std::fs::create_dir_all(&data_dir).unwrap();
    let lib = Library::open(f.lib())
        .unwrap()
        .with_cleanup_profile(&data_dir);
    let root = life::journal_root(&data_dir.canonicalize().unwrap());
    let session = "s-0000a2";
    let journal = root.join(session);
    let audio = journal.join("mic/000000.f32");
    std::fs::create_dir_all(audio.parent().unwrap()).unwrap();
    std::fs::write(&audio, [0u8; 16]).unwrap();
    let mark = broscribe_core::ledger::file_mark(&audio).unwrap();
    let file_id = cleanup::file_identity(&std::fs::File::open(&audio).unwrap()).unwrap();
    let manifest = serde_json::json!({
        "version": broscribe_core::lifecycle::SESSION_MANIFEST_VERSION, "session_id": session, "state": "stopped", "owner_pid": 4242,
        "started_at": "2026-11-02T10:00:00Z",
        "meta": {"library_root": lib.root().canonicalize().unwrap()},
        "mic": {"chunks": [{"seq": 0, "owned": true, "mark": mark, "file_id": file_id}]},
    });
    std::fs::write(journal.join("session.json"), manifest.to_string()).unwrap();
    list_session_journal(&lib, &root, session, &journal);
    let intent = life::discard_intent_path(&root, session).unwrap();
    std::fs::create_dir_all(intent.parent().unwrap()).unwrap();
    std::fs::write(&intent, serde_json::json!({
        "session_id": session, "created_at": broscribe_core::schema::now(), "journal_only": true,
    }).to_string()).unwrap();

    let entry: PendingEntry = serde_json::from_value(serde_json::json!({
        "target": Target::Session(session.into()), "profile": root,
        "items": [{"path": journal, "reason": Doubt::ConfirmDiscard}],
        "advice": cleanup::ADVICE, "at": broscribe_core::schema::now(),
    }))
    .unwrap();
    let entry_token = lib
        .write(|tx| cleanup::put_pending(tx, &entry))
        .unwrap()
        .retry_token();
    let target = "session:s-0000a2";
    let retry = ["cleanup", "retry", target, "--expect-entry", &entry_token];
    let preview = f.json(&retry);
    assert_eq!(preview["target"], target);
    let preview = &preview["discard_preview"];
    // macOS's default temporary directory can use the /var symlink.
    let expected_audio = audio.canonicalize().unwrap();
    assert!(preview["files"].as_array().unwrap().iter().any(|file| {
        Path::new(file.as_str().unwrap()).canonicalize().unwrap() == expected_audio
    }));
    assert!(audio.exists());
    let token = preview["token"].as_str().unwrap();
    let mut confirm = vec!["--json"];
    confirm.extend(retry);
    confirm.extend(["--confirm-discard", token]);
    std::fs::write(&audio, b"changed synthetic audio").unwrap();
    let (code, out, err) = f.run(&confirm);
    assert_ne!(code, 0, "{out}{err}");
    assert!(format!("{out}{err}").contains("preview_changed"));
    assert!(audio.exists());
    std::fs::write(&audio, [0u8; 16]).unwrap();
    assert_eq!(f.json(&confirm[1..])["state"], "deleted");
    assert!(!journal.exists());
}

/// What the one removal left pending (design.md "Deletion and cleanup
/// invariants"): the items of `v`'s `pending` entry with their reasons,
/// after checking the matching waiting or recovery instruction.
fn pending_items(v: &Value) -> Vec<(String, String)> {
    let entry = &v["pending"];
    let items = entry["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no pending items: {v}"));
    let advice = if items
        .iter()
        .all(|i| matches!(i["reason"].as_str(), Some("in_use" | "recording_in_use")))
    {
        "Try again when it finishes."
    } else {
        broscribe_core::cleanup::ADVICE
    };
    assert_eq!(entry["advice"], advice, "{v}");
    items
        .iter()
        .map(|i| {
            (
                i["path"].as_str().unwrap().to_owned(),
                i["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// `path` with `reason` is among the pending items of `v`.
fn assert_pending(v: &Value, path: &Path, reason: &str) {
    let items = pending_items(v);
    assert!(
        items
            .iter()
            .any(|(p, r)| Path::new(p) == path && r == reason),
        "expected the specified path with reason {reason} among {} pending items",
        items.len()
    );
}

/// Moves `path` out of the library, kept beside the test's data: what the
/// one instruction asks.
fn move_out(f: &Fixture, path: &Path) {
    let kept = f.data_dir().parent().unwrap().join("kept-outside");
    std::fs::create_dir_all(&kept).unwrap();
    let n = std::fs::read_dir(&kept).unwrap().count();
    std::fs::rename(path, kept.join(n.to_string())).unwrap();
}

// ---- R13A: deletion, discard and retention regressions (CLI) ----
//
// The round-13 reproductions, kept as written against the public surface:
// each failed on `redesign/integration-16`.

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// An imported copy of the synthetic conversation; its ID.
fn copied_meeting(f: &Fixture) -> MeetingId {
    let v = f.json(&[
        "import",
        f.wav("copied.wav").to_str().unwrap(),
        "--handling",
        "copy",
    ]);
    MeetingId::parse(v["meeting_id"].as_str().unwrap()).unwrap()
}

#[test]
#[cfg(unix)]
fn r43_deletions_report_legacy_playback_copies() {
    for recording_only in [false, true] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        let lib = f.library();
        let sha = lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
        let cache_dir = f.cache_dir();
        let file = broscribe_core::ops::playback_cache_path(&cache_dir, &sha);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        write_wav(&file, &sine(250.0, 0.5, 0.1));
        let original = std::fs::read(&file).unwrap();
        assert!(
            broscribe_core::ops::ready_playback_cache(&lib, &cache_dir, &id, &sha)
                .unwrap()
                .is_none()
        );

        let mut command = if recording_only {
            vec!["retention", "delete-now", id.as_str(), "--dry-run"]
        } else {
            vec!["delete", id.as_str(), "--dry-run"]
        };
        let preview = f.json(&command);
        command.pop();
        command.push("--yes");
        let result = f.json(&command);
        assert_eq!(std::fs::read(&file).unwrap(), original);
        if recording_only {
            assert_eq!(result["deleted"], true);
        } else {
            assert_eq!(result["state"], "deleted");
        }
        assert!(
            result["left_in_place_details"]
                .as_str()
                .is_some_and(|details| details.contains(file.to_str().unwrap()))
        );
        let expected = serde_json::json!({ "path": file, "reason": "unlisted" });
        for reply in [preview, result] {
            let left = reply["left_in_place"].as_array().unwrap();
            assert!(left.contains(&expected), "{reply}");
        }
    }
}

#[test]
#[cfg(unix)]
fn r43_prepare_audio_restarts_a_retained_completed_job() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let queue = Queue::open(lib.root()).unwrap();
    let prepare = || f.json(&["meeting", "prepare-audio", id.as_str()]);
    let first = prepare();
    let job = first["job_id"].as_str().unwrap().parse().unwrap();
    let file = Path::new(first["cache"].as_str().unwrap());

    // The worker must keep this completed job because a meeting uses its staged audio.
    let staged = queue.job_dir(&job).join("audio.wav");
    let mut dependent = lib.load_meeting(&id).unwrap();
    dependent.id = "m-030aac".parse().unwrap();
    let reference = dependent.recording.as_mut().unwrap();
    std::fs::copy(lib.meeting_dir(&id).unwrap().join(&reference.path), &staged).unwrap();
    reference.handling = broscribe_core::schema::Handling::Reference;
    reference.path = staged.clone();
    lib.write(|tx| {
        tx.create_meeting_dir(&dependent)?;
        tx.save_meeting(&dependent)
    })
    .unwrap();

    f.json(&["queue", "work"]);
    assert_eq!(prepare()["ready"], true);
    assert_eq!(queue.get(&job).unwrap().state, JobState::Done);

    write_wav(file, &sine(440.0, 1.0, 0.1));
    let replacement = std::fs::read(file).unwrap();
    let retry = prepare();
    assert_eq!(retry["ready"], false);
    assert_eq!(retry["job_id"], first["job_id"]);
    assert_eq!(queue.get(&job).unwrap().state, JobState::Queued);
    f.json(&["queue", "work"]);
    let ready = prepare();
    assert_eq!(ready["ready"], true);
    assert_ne!(ready["cache"], first["cache"]);
    assert_eq!(std::fs::read(file).unwrap(), replacement);
    assert!(staged.is_file());
}

/// A finished import job of the meeting's recording with a staged copy left
/// in its folder: the job and the copy.
#[cfg(unix)]
fn finished_job_with_copy(f: &Fixture, id: &MeetingId) -> (broscribe_core::queue::JobId, PathBuf) {
    let lib = f.library();
    let sha = lib.load_meeting(id).unwrap().recording.unwrap().sha256;
    let q = Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| q.enqueue(tx, "import", &sha, serde_json::json!({ "sha256": sha })))
        .unwrap();
    let lease = q
        .claim(&lib, &job, f.deps.process.as_ref())
        .unwrap()
        .unwrap();
    lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
    lease.release(&lib).unwrap();
    let audio = q.job_dir(&job).join("audio.wav");
    std::fs::write(&audio, [1, 2, 3]).unwrap();
    lib.write(|tx| q.record_owned_file(tx, &job, &audio))
        .unwrap();
    (job, audio)
}

/// R13A-2: a finished job folder that cannot be read when the delete is
/// confirmed may hold the recording's staged copy; the delete is pending on
/// it and changes nothing (it used to answer `deleted` and leave the copy).
/// Readable again, the delete removes it.
#[test]
#[cfg(unix)]
fn deleting_with_an_unreadable_finished_job_is_pending_and_changes_nothing() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let job_dir = Queue::open(lib.root()).unwrap().job_dir(&job);
    let preview = f.json(&["delete", id.as_str(), "--dry-run"]);
    assert_eq!(preview["state"], "planned");
    chmod(&job_dir, 0o000);
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(&job_dir, 0o700);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_pending(&v, &job_dir, "unreadable");
    assert!(lib.meeting_exists(&id).unwrap());
    assert!(audio.is_file());

    let done = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(done["state"], "deleted", "{done}");
    assert!(!audio.exists());
    assert!(!broscribe_core::lifecycle::meeting_deleted(&lib, &id));
}

/// R13A-1: a deletion stopped by a staged copy it could not remove stays
/// pending (never `deleted`); the job folder is then reused under a live
/// lease: Try again is pending on the folder in use and leaves the copy;
/// once the reused job settles, Try again removes it and finishes.
#[test]
#[cfg(unix)]
fn try_again_waits_while_a_reused_job_holds_the_staged_copy() {
    use broscribe_core::lifecycle as life;

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let job_dir = q.job_dir(&job);
    // Readable, so the plan proves it; its copy cannot be removed.
    chmod(&job_dir, 0o500);
    let first = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(&job_dir, 0o700);
    assert_eq!(first["state"], "cleanup_pending", "{first}");
    assert_pending(&first, &audio, "not_removed");
    assert!(life::meeting_deleted(&lib, &id) && audio.exists());
    assert!(
        lib.meeting_exists(&id).unwrap(),
        "stopped before the folder"
    );
    let activity = f.json(&["activity"]);
    let command = activity["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == format!("cleanup-meeting:{id}"))
        .unwrap()["actions"][0]["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect::<Vec<_>>();

    let sha = q.get(&job).unwrap().key;
    lib.write(|tx| q.restart_finished(tx, "import", &sha, serde_json::json!({ "sha256": sha })))
        .unwrap();
    let live = q
        .claim(&lib, &job, f.deps.process.as_ref())
        .unwrap()
        .unwrap();
    let target = format!("meeting:{id}");
    let v = f.json(&["cleanup", "retry", &target]);
    assert_eq!(v["state"], "pending", "{v}");
    assert_pending(&v, &job_dir, "in_use");
    let (_, refused) = json_fail(&f, &["cleanup", "dismiss", &target]);
    assert_eq!(
        refused["error"]["code"], "cleanup_cannot_dismiss",
        "{refused}"
    );
    assert!(audio.is_file(), "the reused folder is left alone");

    live.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
    live.release(&lib).unwrap();
    let (_, stale) = json_fail(&f, &command);
    assert_eq!(stale["error"]["code"], "cleanup_not_pending", "{stale}");
    assert!(lib.meeting_exists(&id).unwrap() && audio.is_file());
    let v = f.json(&["cleanup", "retry", &target]);
    assert_eq!(v["state"], "deleted", "{v}");
    assert!(!life::meeting_deleted(&lib, &id));
    assert!(!audio.exists());
    assert!(!lib.meeting_exists(&id).unwrap());
}

/// A recording meeting of synthetic session `session`: the copied import
/// turned into one (its audio stays the copy's).
#[cfg(unix)]
fn recording_meeting(
    f: &Fixture,
    session: &str,
    status: broscribe_core::schema::ProcessingStatus,
) -> MeetingId {
    use broscribe_core::schema::Source;
    let id = copied_meeting(f);
    f.library()
        .write(|tx| {
            tx.update_meeting(&id, |m| {
                m.source = Source::Recording;
                m.source_id = Some(format!("recording:{session}"));
                m.processing.status = status;
                Ok(())
            })
        })
        .unwrap();
    id
}

#[test]
#[cfg(unix)]
fn r27_discard_pending_request_cannot_be_dismissed() {
    use broscribe_core::{lifecycle as life, schema::ProcessingStatus};

    let f = Fixture::new();
    let session = "s-synthetic-discard";
    let id = recording_meeting(&f, session, ProcessingStatus::Provisional);
    let lib = f.library().with_cleanup_profile(&f.data_dir());
    let root = life::journal_root(&f.data_dir());
    let journal = root.join(session);
    std::fs::create_dir_all(&journal).unwrap();
    std::fs::write(
        journal.join(life::SESSION_MANIFEST),
        serde_json::json!({
            "version": broscribe_core::lifecycle::SESSION_MANIFEST_VERSION, "session_id": session, "state": "recording", "owner_pid": std::process::id(),
        })
        .to_string(),
    )
    .unwrap();
    let audio = journal.join("synthetic.wav");
    std::fs::write(&audio, b"synthetic audio").unwrap();
    life::write_discard_intent(&root, session).unwrap();
    let report = life::discard_session(
        &lib,
        f.deps.process.as_ref(),
        &life::DeleteOptions {
            journal_root: root.clone(),
            cache_dir: None,
        },
        session,
        life::CaptureOwnership::Agent { live: true },
    )
    .unwrap();
    assert!(report.pending.unwrap().untouched);

    let target = format!("session:{session}");
    let activity = f.json(&["activity"]);
    let row = activity["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == format!("cleanup-{target}"))
        .unwrap();
    let (code, refusal) = json_fail(&f, &["cleanup", "dismiss", &target]);
    assert_ne!(code, 0, "{row}, {refusal}");
    assert_eq!(refusal["error"]["code"], "cleanup_cannot_dismiss");
    assert_eq!(row["actions"].as_array().unwrap().len(), 1);
    assert_eq!(row["actions"][0]["verb"], "retry");
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"][0]["target"]["id"],
        session
    );
    assert!(life::publication_blocked(lib.root(), &journal, session));
    assert!(audio.is_file() && lib.meeting_exists(&id).unwrap());
}

/// The folder name alone cannot establish the remaining audio’s owner.
#[test]
#[cfg(unix)]
fn deleting_a_recording_preserves_an_unverified_session_folder() {
    use broscribe_core::lifecycle as life;
    use broscribe_core::schema::ProcessingStatus;

    let f = Fixture::new();
    let session = "s-synthetic-test";
    let id = recording_meeting(&f, session, ProcessingStatus::Done);
    let journal = life::journal_root(&f.data_dir()).join(session);
    std::fs::create_dir_all(&journal).unwrap();
    let chunk = journal.join("mic-0001.f32");
    std::fs::write(&chunk, b"synthetic").unwrap();

    // No ledger links it to the meeting: it stays, and the deletion is not
    // held back by it.
    let report = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(report["state"], "deleted", "{report}");
    assert!(chunk.is_file() && !f.library().meeting_exists(&id).unwrap());
}

/// R14A-1: a finished import whose `job.json` is gone keeps the staged copy
/// in its folder without a file mark. A folder that cannot be listed first
/// holds deletion pending. Once readable, deletion reports the unmarked copy.
#[test]
#[cfg(unix)]
fn deleting_reports_a_staged_copy_whose_job_record_is_gone() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let job_dir = Queue::open(lib.root()).unwrap().job_dir(&job);
    std::fs::remove_file(job_dir.join("job.json")).unwrap();

    chmod(&job_dir, 0o000);
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(&job_dir, 0o700);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_pending(&v, &job_dir, "unreadable");
    assert!(lib.meeting_exists(&id).unwrap() && audio.is_file());

    let report = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(report["state"], "deleted", "{report}");
    assert!(audio.is_file());
    assert!(
        report["left_in_place"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({ "path": audio, "reason": "unlisted" }))
    );
    assert!(!broscribe_core::lifecycle::meeting_deleted(&lib, &id));
}

/// A stopped recording `s` with a final record job that recorded meeting
/// `m-00abcd` and left its unpublished audio in the library: the journal
/// root, the job's folder and the audio.
#[cfg(unix)]
fn unpublished_record(f: &Fixture, s: &str) -> (PathBuf, PathBuf, PathBuf) {
    use broscribe_core::lifecycle as life;
    let lib = Library::open(f.lib()).unwrap();
    let journals = life::journal_root(&f.data_dir());
    let journal = journals.join(s);
    std::fs::create_dir_all(&journal).unwrap();
    std::fs::write(
        journal.join(life::SESSION_MANIFEST),
        serde_json::json!({"version": broscribe_core::lifecycle::SESSION_MANIFEST_VERSION, "session_id": s, "state": "stopped", "owner_pid": 44,
            "started_at": "2026-11-16T10:00:00Z",
            "meta": {"library_root": lib.root().canonicalize().unwrap()}})
        .to_string(),
    )
    .unwrap();
    let q = Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            q.enqueue(
                tx,
                "record-final",
                s,
                serde_json::json!({ "session_id": s, "journal_dir": journal }),
            )
        })
        .unwrap();
    let job_dir = q.job_dir(&job);
    q.write_metadata(&job, life::RECORD_MEETING_ID_FILE, b"m-00abcd")
        .unwrap();
    let output = lib.root().join("2026/11/2026-11-16-1000-untitled-00abcd");
    std::fs::create_dir_all(&output).unwrap();
    let audio = output.join("audio.m4a");
    std::fs::write(&audio, b"synthetic").unwrap();
    // What capture and the failed attempt listed: the journal for the
    // session, then (publication reserved m-00abcd) its folder and audio.
    {
        use broscribe_core::ledger::{Kind, Owner, Store};
        let reserved = MeetingId::parse("m-00abcd").unwrap();
        let journal_store = Store::journal(&journals, lib.root());
        journal_store
            .record(&Owner::Session(s.into()), &journal, Kind::Journal)
            .unwrap();
        journal_store.adopt(s, &reserved).unwrap();
        let store = Store::library(lib.root());
        store.adopt(s, &reserved).unwrap();
        store
            .record(&Owner::Meeting(reserved.clone()), &output, Kind::Folder)
            .unwrap();
        let file_id =
            broscribe_core::cleanup::FileIdentity::from_file(&std::fs::File::open(&audio).unwrap())
                .unwrap();
        let mark = broscribe_core::ledger::full_file_mark(&audio).unwrap();
        store
            .record_owned_mark(
                &Owner::Meeting(reserved),
                &audio,
                Kind::Recording,
                mark,
                file_id,
            )
            .unwrap();
    }
    life::write_discard_intent(&journals, s).unwrap();
    (journals, job_dir, audio)
}

/// R14A-2: the discarded session's own final record job lost its input and
/// holds a state this build cannot read. Its kind and key name the session,
/// so the discard is pending on it, keeping the intent, journal, job and
/// audio (it used to answer complete, drop the journal and intent and leave
/// the job and audio). Readable again, the discard removes them all.
#[test]
#[cfg(unix)]
fn discard_keeps_everything_while_its_own_record_job_cannot_be_read() {
    use broscribe_core::lifecycle as life;

    let f = Fixture::new();
    let s = "s-synthetic-test";
    let (journals, job_dir, audio) = unpublished_record(&f, s);
    let lib = f.library();
    let file = job_dir.join("job.json");
    let good = std::fs::read(&file).unwrap();
    let mut damaged: Value = serde_json::from_slice(&good).unwrap();
    damaged.as_object_mut().unwrap().remove("input");
    damaged["state"] = Value::from("paused");
    std::fs::write(&file, damaged.to_string()).unwrap();
    let opts = life::DeleteOptions {
        journal_root: journals.clone(),
        cache_dir: None,
    };
    let none = life::CaptureOwnership::NoneRunning;

    let pending = life::discard_session(&lib, f.deps.process.as_ref(), &opts, s, none).unwrap();
    assert!(!pending.complete, "{pending:?}");
    let entry = pending.pending.expect("its own record job cannot be read");
    assert!(
        entry
            .items
            .iter()
            .any(|i| i.path == job_dir && i.reason == broscribe_core::cleanup::Doubt::Unreadable),
        "{entry:#?}"
    );
    assert!(life::has_discard_intent(&journals, s));
    assert!(journals.join(s).join(life::SESSION_MANIFEST).exists());
    assert!(file.exists() && audio.exists());

    std::fs::write(&file, &good).unwrap();
    let report = life::discard_session(&lib, f.deps.process.as_ref(), &opts, s, none).unwrap();
    assert!(report.complete, "{report:?}");
    assert_eq!(report.unpublished_removed, 1);
    assert!(!audio.exists() && !job_dir.exists());
    assert!(!life::has_discard_intent(&journals, s));
}

fn owned_hints(lib: &Library, key: &str, people: Value) -> PathBuf {
    let queue = Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            queue.enqueue(
                tx,
                broscribe_core::queue::MANIFEST_KIND,
                key,
                serde_json::json!({}),
            )
        })
        .unwrap();
    let hints = serde_json::json!({
        "schema_version": broscribe_core::ops::HINTS_SCHEMA_VERSION,
        "meeting_id": "m-00abcd", "sha256": "a".repeat(64), "model": "fake", "people": people,
    });
    queue
        .write_metadata(&job, "hints.json", hints.to_string().as_bytes())
        .unwrap();
    queue.job_dir(&job).join("hints.json")
}

/// R14A-4: a full forget scrubs the readable hint file, reports the one it
/// could not read and removes the profile. Retried by person ID once the
/// file reads again, it removes the name-only hint there too (it used to
/// report nothing pending while the name and sample stayed): the forget
/// keeps the name's digest in the ID's tombstone until then, and drops it
/// once nothing is left to scrub.
#[test]
#[cfg(unix)]
fn retrying_a_full_forget_by_id_scrubs_a_name_only_hint() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = lib.new_person_id();
    let person = broscribe_core::schema::Person::new(id.clone(), "Fixture Person");
    lib.write(|tx| tx.save_person(&person)).unwrap();
    let people = serde_json::json!([{"person_key": "fixture person",
        "name": "Fixture Person", "samples": [{"start": 0.0, "end": 2.0, "dim": 2,
        "vector_b64": "AACAPgAAQD8="}]}]);
    let files = ["a", "b"].map(|key| owned_hints(&lib, key, people.clone()));
    chmod(&files[0], 0o000);
    let first = f.json(&["people", "forget", id.as_str(), "--yes"]);
    chmod(&files[0], 0o600);
    assert_eq!(first["hints_removed"], 1, "{first}");
    assert_eq!(
        first["hints_unscrubbed"].as_array().unwrap().len(),
        1,
        "{first}"
    );
    assert_eq!(first["state"], "pending");
    assert_eq!(first["person_deleted"], false);

    let retry = f.json(&["cleanup", "retry", &format!("person:{id}")]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    let retry = &retry["forget"];
    assert_eq!(retry["hints_removed"], 1, "{retry}");
    assert_eq!(retry["hints_unscrubbed"], serde_json::json!([]), "{retry}");
    let left = std::fs::read_to_string(&files[0]).unwrap();
    assert!(
        !left.contains("Fixture Person") && !left.contains("AACAPgAAQD8="),
        "{left}"
    );
    for entry in std::fs::read_dir(lib.root().join("people/.forgotten")).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(
            !text.contains("scrub:"),
            "the digests go once scrubbed: {text}"
        );
    }
}

/// A finished import job of the meeting's recording with a staged copy,
/// whose last holder is a live process that renewed its lease `age_s` ago.
#[cfg(unix)]
fn stalled_holder(f: &Fixture, id: &MeetingId, age_s: i64) -> (PathBuf, PathBuf) {
    let (job, audio) = finished_job_with_copy(f, id);
    let file = Queue::open(f.lib()).unwrap().job_dir(&job).join("job.json");
    set_lease_age(&file, age_s);
    (file, audio)
}

#[cfg(unix)]
fn set_lease_age(file: &Path, age_s: i64) {
    let mut record: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    record["lease"] = serde_json::json!({"pid": std::process::id(), "token": "synthetic",
        "renewed_at": broscribe_core::schema::now() - chrono::TimeDelta::seconds(age_s)});
    std::fs::write(file, record.to_string()).unwrap();
}

/// R14A-5: a finished job's live holder renewed its lease a minute ago:
/// stale for claims, but inside the revoked-holder grace, so it may still
/// write into its folder. Deleting the meeting keeps the staged copy and
/// the marker and says why (it used to remove the copy and answer
/// `deleted`); once the grace is over, the delete finishes.
#[test]
#[cfg(unix)]
fn deleting_waits_for_a_stalled_holder_before_removing_its_staged_copy() {
    use broscribe_core::lifecycle as life;

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (record, audio) = stalled_holder(&f, &id, 60);
    let first = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(first["state"], "cleanup_pending", "{first}");
    assert_pending(&first, audio.parent().unwrap(), "in_use");
    assert_eq!(first["cleanup_failures"][0], "1 item may still be in use.");
    assert!(audio.is_file(), "the holder's folder is left alone");
    assert!(life::meeting_deleted(&f.library(), &id));
    assert!(f.library().meeting_exists(&id).unwrap(), "nothing removed");

    set_lease_age(&record, 3_600);
    let done = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(done["state"], "deleted", "{done}");
    assert!(!audio.exists());
    assert!(!life::meeting_deleted(&f.library(), &id));
}

#[cfg(unix)]
fn registered_playback_cache(f: &Fixture, meeting: &broscribe_core::schema::Meeting) -> PathBuf {
    let sha = &meeting.recording.as_ref().unwrap().sha256;
    let cache =
        broscribe_core::ops::playback_cache_candidate(&f.cache_dir(), meeting.started_at, sha, 1)
            .unwrap();
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, b"synthetic cache").unwrap();
    list_playback_cache(f, &meeting.id, &cache);
    cache
}

#[test]
#[cfg(unix)]
fn r43_delete_now_previews_related_removals_and_keep_in_plain_text() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let mut meeting = lib.load_meeting(&id).unwrap();
    meeting.recording.as_mut().unwrap().delete_after = Some(broscribe_core::schema::now());
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let audio = lib.meeting_audio_path(&meeting).unwrap().unwrap();
    let cache = registered_playback_cache(&f, &meeting);
    let (_, staged) = finished_job_with_copy(&f, &id);
    use broscribe_core::ledger::{Kind, Owner, Store};
    Store::library(lib.root())
        .record(
            &Owner::Meeting(id.clone()),
            staged.parent().unwrap(),
            Kind::Job,
        )
        .unwrap();
    std::fs::write(&audio, b"changed synthetic recording").unwrap();

    let (code, out, err) = f.run(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(code, 0, "{out}{err}");
    let (preview, command) = out.split_once("Run this command to confirm").unwrap();
    let (_, rest) = preview
        .split_once("What goes:")
        .unwrap_or_else(|| panic!("{out}"));
    let (goes, rest) = rest.split_once("What changes:").unwrap();
    let (changes, stays) = rest.split_once("What stays:").unwrap();
    assert!(
        goes.contains(cache.file_name().unwrap().to_str().unwrap()),
        "{out}"
    );
    assert!(
        goes.lines()
            .any(|line| line == format!("  {}", staged.display())),
        "{out}"
    );
    assert!(
        changes.contains("clear the scheduled deletion date"),
        "{out}"
    );
    assert!(
        changes.contains("Choose Stop keeping to use the Storage rule again."),
        "{out}"
    );
    assert!(
        stays
            .lines()
            .any(|line| line.starts_with(&format!("  {} — ", audio.display())))
            && stays.contains("transcript"),
        "{out}"
    );
    assert!(
        preview.ends_with("Nothing has been deleted yet.\n"),
        "{out}"
    );
    assert!(cache.is_file() && staged.is_file(), "{out}");

    let token = command.split_whitespace().last().unwrap();
    let (code, out, err) = f.run(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--yes",
        "--expected-recording",
        token,
    ]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(audio.is_file());
    assert!(!cache.exists() && !staged.exists(), "{out}");
    assert!(out.contains(audio.to_str().unwrap()), "{out}");
    assert!(out.contains("changed since BroScribe created it"), "{out}");
    assert!(
        out.contains("Choose Stop keeping to use the Storage rule again."),
        "{out}"
    );
    let recording = lib.load_meeting(&id).unwrap().recording.unwrap();
    assert_eq!(
        recording.retention_override,
        Some(broscribe_core::schema::RetentionOverride::Keep)
    );
    assert_eq!(recording.delete_after, None);
}

#[test]
fn r40_retention_counts_only_recordings_it_removes() {
    let f = Fixture::new();
    let [kept, gone, absent] = [240.0, 360.0, 480.0].map(|frequency| {
        let source = f.passage_wav(&format!("{frequency}.wav"), frequency);
        let imported = f.json(&["import", source.to_str().unwrap(), "--handling", "copy"]);
        let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
        let lib = f.library();
        lib.meeting_audio_path(&lib.load_meeting(&id).unwrap())
            .unwrap()
            .unwrap()
    });
    std::fs::write(&kept, b"changed synthetic recording").unwrap();
    std::fs::remove_file(absent).unwrap();
    let bytes = std::fs::metadata(&gone).unwrap().len();

    let preview = f.json(&["retention", "apply", "--dry-run", "--policy", "processed"]);
    assert_eq!(preview["recordings"], 1, "{preview}");
    assert_eq!(preview["recordings_left_in_place"], 1, "{preview}");
    assert_eq!(preview["recordings_already_absent"], 1, "{preview}");
    assert_eq!(preview["bytes"], bytes, "{preview}");

    Config::update(&f.data_dir(), |config| {
        config.retention = broscribe_core::config::Retention::parse_cli("processed").unwrap();
        Ok(())
    })
    .unwrap();
    let (code, out, err) = f.run(&["retention", "apply"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(
        out.contains(&format!("Deleted 1 recording(s) ({bytes} bytes)")),
        "{out}"
    );
    assert!(out.contains("1 recording(s) left in place"), "{out}");
    assert!(kept.is_file());
    assert!(!gone.exists());
}

/// R14A-5: A stalled holder may still write its staged copy during the grace
/// period. Delete-now refuses without queuing a deletion. A fresh request
/// after the grace period removes the recording and staged copy.
#[test]
#[cfg(unix)]
fn delete_now_refuses_a_stalled_holders_staged_copy_until_stale() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (record, audio) = stalled_holder(&f, &id, 60);
    // Refused without saving a pending request while the holder is still fresh.
    let (code, refused) = json_fail(&f, &["retention", "delete-now", id.as_str(), "--yes"]);
    assert_ne!(code, 0, "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("briefly using this recording’s job folder")),
        "{refused}"
    );
    assert!(!f.lib().join(broscribe_core::cleanup::PENDING_FILE).exists());
    assert!(audio.is_file(), "the holder's folder is left alone");

    set_lease_age(&record, 3_600);
    let deleted = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_eq!(deleted["deleted"], true, "{deleted}");
    assert!(!audio.exists());
}

/// Delete recording reports a staged copy that lost its per-file mark when
/// the job record was removed.
#[test]
#[cfg(unix)]
fn delete_now_reports_a_staged_copy_whose_job_record_is_gone() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let job_dir = Queue::open(f.lib()).unwrap().job_dir(&job);
    std::fs::remove_file(job_dir.join("job.json")).unwrap();
    let v = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_eq!(v["deleted"], true, "{v}");
    assert!(v.get("pending_copies").is_none(), "{v}");
    assert!(audio.is_file());
    assert!(
        v["left_in_place"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({ "path": audio, "reason": "unlisted" }))
    );
}

/// Self-attack (R14A-1's class, only copies): the recording's import job
/// folder lost its record but keeps a move journal beside the staged audio
/// (the user's only copy of a moved file). The delete refuses before any
/// change, as it does for a readable job holding one (it used to go ahead
/// without seeing the folder).
#[test]
#[cfg(unix)]
fn a_record_less_import_folder_holding_a_move_journal_keeps_the_delete_pending() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let job_dir = Queue::open(f.lib()).unwrap().job_dir(&job);
    std::fs::remove_file(job_dir.join("job.json")).unwrap();
    std::fs::write(job_dir.join("move.json"), b"{}").unwrap();
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_pending(&v, &job_dir, "only_copy");
    assert!(f.library().meeting_exists(&id).unwrap());
    assert!(audio.is_file() && job_dir.join("move.json").is_file());
}

/// Self-attack (R14A-4's class): a retry by person ID whose ID tombstone
/// (holding the digests the retry matches by) cannot be read fails and
/// changes nothing, instead of scrubbing less than it reports; readable
/// again, it removes the hint.
#[test]
#[cfg(unix)]
fn a_forget_retry_refuses_while_the_person_tombstone_cannot_be_read() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = lib.new_person_id();
    let person = broscribe_core::schema::Person::new(id.clone(), "Fixture Person");
    lib.write(|tx| tx.save_person(&person)).unwrap();
    let file = owned_hints(
        &lib,
        "retry",
        serde_json::json!([{"person_key": "fixture person", "name": "Fixture Person"}]),
    );
    chmod(&file, 0o000);
    let first = f.json(&["people", "forget", id.as_str(), "--yes"]);
    chmod(&file, 0o600);
    assert_eq!(
        first["hints_unscrubbed"].as_array().unwrap().len(),
        1,
        "{first}"
    );
    let tombstone = std::fs::read_dir(lib.root().join("people/.forgotten"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| std::fs::read_to_string(p).unwrap().contains("scrub:"))
        .expect("the ID's tombstone keeps the digests");

    chmod(&tombstone, 0o000);
    let (code, v) = json_fail(&f, &["people", "forget", id.as_str(), "--yes"]);
    chmod(&tombstone, 0o600);
    assert_eq!(code, 1, "{v}");
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("Fixture Person")
    );

    let retry = f.json(&["people", "forget", id.as_str(), "--yes"]);
    assert_eq!(retry["hints_removed"], 1, "{retry}");
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("Fixture Person")
    );
}

/// Self-attack (R14A-2's way out): the refusal says to move an unreadable
/// record's folder aside whole (`queue prune --quarantine-invalid`). Done
/// for the session's own final record job, the next discard still reads the
/// meeting ID in the quarantined folder and removes the unpublished audio
/// (it would otherwise answer complete and leave it with nothing naming it).
#[test]
#[cfg(unix)]
fn discard_after_quarantining_its_own_record_job_removes_the_unpublished_audio() {
    use broscribe_core::lifecycle as life;

    let f = Fixture::new();
    let s = "s-synthetic-test";
    let (journals, job_dir, audio) = unpublished_record(&f, s);
    let lib = f.library();
    let file = job_dir.join("job.json");
    let mut damaged: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    damaged["state"] = Value::from("paused");
    std::fs::write(&file, damaged.to_string()).unwrap();
    let q = Queue::open(lib.root()).unwrap();
    let job = broscribe_core::queue::JobId::for_key("record-final", s);
    let moved = lib.write(|tx| q.quarantine_invalid(tx, &job)).unwrap();
    assert!(moved.is_some() && !job_dir.exists());

    let opts = life::DeleteOptions {
        journal_root: journals.clone(),
        cache_dir: None,
    };
    let report = life::discard_session(
        &lib,
        f.deps.process.as_ref(),
        &opts,
        s,
        life::CaptureOwnership::NoneRunning,
    )
    .unwrap();
    assert!(report.complete, "{report:?}");
    assert_eq!(report.unpublished_removed, 1, "{report:?}");
    assert!(!audio.exists(), "the unpublished audio goes");
    assert!(
        moved.unwrap().exists(),
        "the quarantined folder is the user's to look at"
    );
}

/// R13A-4: with deletion due immediately and the naming hold off, a full
/// reprocess that turns a failed transcription into a finished one with
/// identical content applies retention: it is a new finalisation (it used
/// to keep the recording as unchanged Search work).
#[test]
#[cfg(unix)]
fn full_reprocess_finalising_a_failed_meeting_applies_due_retention() {
    use broscribe_core::config::Retention;
    use broscribe_core::publication::TranscriptRevision;
    use broscribe_core::schema::{ProcessingStatus, RecordingState};

    let f = Fixture::new();
    let id = copied_meeting(&f);
    f.json(&["reprocess", id.as_str()]);
    let lib = f.library();
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            m.processing.status = ProcessingStatus::Failed;
            m.processing.error = Some("synthetic failure".into());
            Ok(())
        })
    })
    .unwrap();
    let before = lib.load_meeting(&id).unwrap();
    let audio = lib
        .meeting_dir(&id)
        .unwrap()
        .join(&before.recording.as_ref().unwrap().path);
    assert!(audio.is_file());
    let mut c = Config::load(&f.data_dir()).unwrap();
    c.retention = Retention::DeleteImmediately {
        wait_until_named: false,
    };
    c.save(&f.data_dir()).unwrap();
    f.json(&["reprocess", id.as_str()]);
    let after = lib.load_meeting(&id).unwrap();
    assert_eq!(after.processing.status, ProcessingStatus::Done);
    assert_eq!(
        TranscriptRevision::capture(&after).unwrap(),
        TranscriptRevision::capture(&before).unwrap(),
        "identical content"
    );
    assert_eq!(
        after.recording.as_ref().unwrap().state,
        RecordingState::Deleted
    );
    assert!(!audio.exists());
}

fn run_repair_with_pending_deletion() -> (i32, Value, String) {
    use broscribe_core::{
        index::Index,
        paths,
        queue::{JobState, Queue},
        schema::{Meeting, Person, Source, Voiceprints, now},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EditDuringSweep {
        meeting_path: PathBuf,
        replacement: Vec<u8>,
        temp_checks: AtomicUsize,
    }

    impl broscribe_core::process::ProcessProbe for EditDuringSweep {
        fn is_alive(&self, pid: u32) -> bool {
            // The orphan is inspected once during admission and again during
            // cleanup, under the writer lock. Simulate an external file edit.
            if pid == 999 && self.temp_checks.fetch_add(1, Ordering::SeqCst) == 1 {
                std::fs::write(&self.meeting_path, &self.replacement).unwrap();
            }
            false
        }

        fn current_pid(&self) -> u32 {
            4242
        }
    }

    let mut f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let mut edited = Meeting::new(MeetingId::parse("m-0000a1").unwrap(), Source::Import, now());
    let deleted = Meeting::new(MeetingId::parse("m-0000a2").unwrap(), Source::Import, now());
    let person = Person::new(
        broscribe_core::PersonId::parse("p-0000a1").unwrap(),
        "Avery Example",
    );
    let mut voiceprints = Voiceprints::empty(person.id.clone());
    voiceprints.embeddings.push(
        serde_json::from_value(serde_json::json!({
            "id": "broken-example", "model": "synthetic-model", "dim": 1, "vector_b64": "!",
            "source": {"kind": "enrollment", "start": 0.0, "end": 1.0},
            "strength": "confirmed", "created_at": now(),
        }))
        .unwrap(),
    );
    lib.write(|tx| {
        tx.save_person(&person)?;
        tx.save_voiceprints(&voiceprints)?;
        Index::rebuild(tx)?;
        for meeting in [&edited, &deleted] {
            tx.create_meeting_dir(meeting)?;
            tx.save_meeting(meeting)?;
        }
        Ok(())
    })
    .unwrap();

    let deleting = lib.root().join(".deleting");
    std::fs::create_dir(&deleting).unwrap();
    let marker = deleting.join(format!("{}.json", deleted.id));
    std::fs::write(&marker, serde_json::to_vec(&serde_json::json!({
        "meeting_id": deleted.id, "journal_root": f.data_dir().join("journal"), "created_at": now(),
    })).unwrap()).unwrap();
    let orphan = deleting.join(".meeting.json.tmp-999-0000abcd");
    std::fs::write(&orphan, b"synthetic orphan").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();

    let scopes = "temps,deletions,identity,index";
    let preview = f.json(&["library", "repair", "--only", scopes, "--dry-run"]);
    let expected = preview["preview_confirmation"].as_str().unwrap();
    edited.title = Some("Synthetic edit during repair".into());
    f.deps.process = Box::new(EditDuringSweep {
        meeting_path: lib
            .meeting_dir(&edited.id)
            .unwrap()
            .join(paths::MEETING_JSON),
        replacement: serde_json::to_vec(&edited).unwrap(),
        temp_checks: AtomicUsize::new(0),
    });
    let (code, out, notes) = f.run(&[
        "--json",
        "library",
        "repair",
        "--only",
        scopes,
        "--yes",
        "--expect-preview",
        expected,
    ]);
    assert!(!orphan.exists());
    assert!(marker.exists());
    assert!(lib.meeting_exists(&deleted.id).unwrap());
    assert!(
        lib.load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .is_empty()
    );
    let queue = Queue::open_existing(lib.root()).unwrap().unwrap();
    assert_eq!(
        queue
            .get(&broscribe_core::learning::profile_job_id(
                &f.library(),
                "synthetic-model"
            ))
            .unwrap()
            .state,
        JobState::Queued
    );
    assert!(
        Index::health(lib.root())
            .unwrap()
            .meetings
            .contains(&edited.id)
    );
    (code, serde_json::from_str(&out).unwrap(), notes)
}

fn seed_index_repair(lib: &Library, create_empty_index: bool) -> (MeetingId, MeetingId) {
    use broscribe_core::{
        index::Index,
        paths,
        schema::{Meeting, Source, now},
    };

    let good = Meeting::new(MeetingId::parse("m-0000a1").unwrap(), Source::Import, now());
    let bad = Meeting::new(MeetingId::parse("m-0000a2").unwrap(), Source::Import, now());
    lib.write(|tx| {
        if create_empty_index {
            Index::rebuild(tx)?;
        }
        for meeting in [&good, &bad] {
            tx.create_meeting_dir(meeting)?;
            tx.save_meeting(meeting)?;
        }
        Ok(())
    })
    .unwrap();
    std::fs::write(
        lib.meeting_dir(&bad.id).unwrap().join(paths::MEETING_JSON),
        "{ not JSON",
    )
    .unwrap();
    (good.id, bad.id)
}

#[test]
fn confirmed_incremental_index_repair_skips_a_malformed_meeting() {
    use broscribe_core::index::Index;

    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let (good, bad) = seed_index_repair(&lib, true);

    let preview = f.json(&["library", "repair", "--only", "index", "--dry-run"]);
    assert_eq!(preview["scopes"]["index"]["pending"]["rebuild"], false);
    assert_eq!(
        preview["scopes"]["index"]["pending"]["meetings"],
        serde_json::json!([good, bad])
    );
    assert_eq!(
        preview["scopes"]["index"]["pending"]["skipped_meetings"],
        serde_json::json!([bad])
    );
    let report = f.json(&[
        "library",
        "repair",
        "--only",
        "index",
        "--yes",
        "--expect-preview",
        preview["preview_confirmation"].as_str().unwrap(),
    ]);
    assert_eq!(report["scopes"]["index"]["repaired"]["meetings"], 1);
    assert_eq!(report["scopes"]["index"]["repaired"]["skipped"], 1);
    assert_eq!(
        report["scopes"]["index"]["pending"]["meetings"],
        serde_json::json!([bad])
    );
    assert_eq!(
        Index::open_readonly(lib.root())
            .unwrap()
            .meeting_ids()
            .unwrap(),
        vec![good]
    );
}

#[test]
fn index_repair_keeps_full_rebuild_counts_when_a_meeting_is_unreadable() {
    use broscribe_core::{index::Index, paths};

    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let (good, _) = seed_index_repair(&lib, false);
    std::fs::remove_dir_all(lib.root().join(paths::INDEX_DIR)).unwrap();

    let preview = f.json(&["library", "repair", "--only", "index", "--dry-run"]);
    assert_eq!(preview["scopes"]["index"]["pending"]["rebuild"], true);
    let report = f.json(&["library", "repair", "--only", "index", "--yes"]);
    let repaired = &report["scopes"]["index"]["repaired"];
    assert_eq!(repaired["meetings"], 0);
    assert_eq!(repaired["skipped"], 0);
    assert_eq!(repaired["rebuilt"]["meetings"], 1);
    assert_eq!(repaired["rebuilt"]["skipped"], 1);
    assert_eq!(
        Index::open_readonly(lib.root())
            .unwrap()
            .meeting_ids()
            .unwrap(),
        vec![good]
    );
}

#[test]
fn import_respects_automatic_and_explicit_language_for_files_and_folders() {
    let f = Fixture::new();
    Config::update(&f.data_dir(), |config| {
        config.default_language = Some("en".into());
        Ok(())
    })
    .unwrap();

    let file = f.wav("auto.wav");
    let imported = f.json(&["import", file.to_str().unwrap(), "--auto-language"]);
    let read = |id: &Value| f.json(&["show", id.as_str().unwrap()]);
    assert_eq!(
        read(&imported["meeting_id"])["languages"],
        serde_json::json!([])
    );

    for (i, (flags, expected)) in [
        (&["--auto-language"][..], None),
        (&["--lang", "pt-BR"][..], Some("pt-BR")),
        (&[][..], Some("en")),
    ]
    .into_iter()
    .enumerate()
    {
        let folder = f.tmp.path().join(format!("folder-{i}"));
        std::fs::create_dir(&folder).unwrap();
        for n in 0..2 {
            let samples = sine(230.0 + (i * 2 + n) as f32, 4.0, 0.5);
            write_wav(&folder.join(format!("clip-{n}.wav")), &samples);
        }
        let args = ["import", folder.to_str().unwrap()]
            .into_iter()
            .chain(flags.iter().copied())
            .collect::<Vec<_>>();
        let result = f.json(&args);
        let imported = result["imported"].as_array().unwrap();
        assert_eq!(imported.len(), 2, "{result}");
        for outcome in imported {
            let shown = read(&outcome["meeting_id"]);
            assert_eq!(shown["languages"][0]["lang"].as_str(), expected, "{shown}");
        }
    }
}

#[test]
fn forget_previews_and_refuses_without_explicit_confirmation() {
    let f = Fixture::new();
    let source = f.passage_wav("synthetic-reading.wav", 200.0);
    let enrollment = f.json(&[
        "setup",
        "voice",
        "--from-file",
        source.to_str().unwrap(),
        "--name",
        "Robin Synthetic",
        "--keep-as-enrollment",
    ]);
    let reading = PathBuf::from(enrollment["enrollment_file"].as_str().unwrap());
    let id = import_one(&f, "synthetic-meeting.wav");
    f.json(&["speakers", "name", &id, "S1", "Robin Synthetic"]);
    let before = f.json(&["people", "show", "Robin Synthetic"]);
    let shown = f.json(&["show", &id]);
    for command in ["forget-voice", "forget"] {
        assert_eq!(f.run(&["people", command, "Robin Synthetic"]).0, 2);
        let preview = f.json(&["people", command, "Robin Synthetic", "--dry-run"]);
        assert_eq!(preview["plan"]["kept_readings"], 1, "{preview}");
        assert!(preview["plan"]["voice_samples"].as_u64().unwrap() > 0);
        assert_eq!(preview["plan"]["named_meetings"], 1);
        assert_eq!(preview["voice_only"], command == "forget-voice");
        for section in ["goes", "changes", "stays"] {
            assert!(!preview[section].as_array().unwrap().is_empty());
        }
        assert!(reading.is_file());
        assert_eq!(f.json(&["people", "show", "Robin Synthetic"]), before);
        assert_eq!(f.json(&["show", &id]), shown);
    }
    let forgotten = f.json(&["people", "forget", "Robin Synthetic", "--yes"]);
    assert_eq!(forgotten["person_deleted"], true);
    assert!(!reading.exists());
    assert!(f.json(&["show", &id])["speakers"][0]["person_id"].is_null());
}

#[test]
fn import_participants_and_people_edit() {
    let f = Fixture::new();
    let wav = f.wav("p.wav");
    let v = f.json(&[
        "import",
        wav.to_str().unwrap(),
        "--participant",
        "Ana Example <ana@example.com>",
        "--participant",
        "Bo Test",
    ]);
    let id = v["meeting_id"].as_str().unwrap().to_owned();
    let m = f
        .library()
        .load_meeting(&MeetingId::parse(&id).unwrap())
        .unwrap();
    assert_eq!(m.participants.len(), 2);
    assert_eq!(m.participants[0].email.as_deref(), Some("ana@example.com"));
    assert_eq!(m.participants[1].name.as_deref(), Some("Bo Test"));

    f.json(&["speakers", "name", &id, "S1", "Ana Example"]);
    let notes = f.tmp.path().join("notes.txt");
    std::fs::write(&notes, "Leads pricing.\n").unwrap();
    let v = f.json(&[
        "people",
        "edit",
        "Ana Example",
        "--name",
        "Ana B. Example",
        "--alias",
        "+Ani",
        "--email",
        "ana@example.com",
        "--notes-file",
        notes.to_str().unwrap(),
    ]);
    assert_eq!(v["changed"], true, "{v}");
    assert!(v["meetings_rerendered"].as_u64().unwrap() >= 1);
    let p = f.json(&["people", "show", "Ani"]);
    assert_eq!(p["name"], "Ana B. Example");
    assert_eq!(p["emails"], serde_json::json!(["ana@example.com"]));
    assert!(p["notes"].as_str().unwrap().contains("Leads pricing."));
    let v = f.json(&["people", "edit", "Ana B. Example", "--alias", "-Ani"]);
    assert_eq!(v["person"]["aliases"], serde_json::json!([]));
    let (code, out, _) = f.run(&["--json", "people", "edit", "Nobody Here", "--name", "X"]);
    assert_eq!(code, 1);
    assert!(out.contains("not_found"), "{out}");
}

#[test]
fn read_commands_do_not_create_a_library() {
    let f = Fixture::new();
    for args in [
        &["--json", "search", "pricing"][..],
        &["--json", "identity", "re-resolve", "--dry-run"],
        &["--json", "speakers", "review", "--dismissed"],
    ] {
        let (code, out, _) = f.run(args);
        assert_eq!(code, 1, "{args:?}");
        assert!(out.contains("not_found"), "{args:?}: {out}");
        assert!(!f.lib().exists(), "{args:?}");
    }
}

#[test]
fn retention_commands_and_filter_only_search() {
    let f = Fixture::new();
    let id = import_one(&f, "r.wav");
    f.json(&["tag", &id, "+kept"]);
    let by_tag = f.json(&["search", "--tag", "kept", "--mode", "keyword"]);
    assert!(
        !by_tag["results"].as_array().unwrap().is_empty(),
        "{by_tag}"
    );
    let (code, out, _) = f.run(&["--json", "search"]);
    assert_eq!(code, 1, "{out}");

    let dry = f.json(&["retention", "apply", "--dry-run"]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["checked"], 1);

    let kept = f.json(&["retention", "keep", &id]);
    assert_eq!(kept["retention_override"], "keep", "{kept}");
    assert_eq!(kept["recording_state"], "available");

    // delete-now asks for a dry run or an explicit --yes.
    let (code, _, _) = f.run(&["--json", "retention", "delete-now", &id]);
    assert_eq!(code, 2);
    let plan = f.json(&["retention", "delete-now", &id, "--dry-run"]);
    assert_eq!(plan["dry_run"], true, "{plan}");
    assert_eq!(plan["verdict"], "delete", "{plan}");
    // The dry run saved nothing: the keep choice still holds.
    let explained = f.json(&["retention", "explain", &id]);
    assert_eq!(explained["meetings"][0]["verdict"], "keep", "{explained}");
    assert_eq!(
        explained["meetings"][0]["reason"], "override",
        "{explained}"
    );

    let gone = f.json(&["retention", "delete-now", &id, "--yes"]);
    assert_eq!(gone["deleted"], true, "{gone}");
    assert_eq!(gone["recording_state"], "deleted");
    // The transcript stays.
    let (code, text, _) = f.run(&["transcript", &id]);
    assert_eq!(code, 0);
    assert!(text.contains("pricing"));
}

#[test]
#[cfg(unix)]
fn retention_apply_plain_text_counts_only_removed_recordings() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let meeting = lib.load_meeting(&id).unwrap();
    let path = lib.meeting_audio_path(&meeting).unwrap().unwrap();
    let cache = registered_playback_cache(&f, &meeting);
    std::fs::write(&path, b"changed synthetic file").unwrap();
    delete_immediately(&f);
    let (code, out, err) = f.run(&["retention", "apply", "--meeting", id.as_str()]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(path.is_file());
    assert!(!cache.exists());
    assert!(out.contains("Deleted 0 recording(s)"), "{out}");
    assert!(out.contains(path.to_str().unwrap()), "{out}");
    assert!(out.contains("changed since BroScribe created it"), "{out}");
}

#[test]
fn retention_stop_keeping_restores_the_policy_on_the_next_pass() {
    let f = Fixture::new();
    let id = import_one(&f, "stop-keeping.wav");
    f.json(&["retention", "keep", &id]);
    delete_immediately(&f);
    assert_eq!(
        f.json(&["retention", "apply", "--meeting", &id])["deleted"],
        serde_json::json!([])
    );
    let cleared = f.json(&["retention", "stop-keeping", &id]);
    assert!(cleared["retention_override"].is_null(), "{cleared}");
    assert_eq!(cleared["recording_state"], "available");
    let preview = f.json(&["retention", "explain", &id]);
    assert_eq!(preview["meetings"][0]["reason"], "immediately", "{preview}");
    let applied = f.json(&["retention", "apply", "--meeting", &id]);
    assert_eq!(applied["deleted"].as_array().unwrap().len(), 1);
}

#[test]
fn retention_apply_previews_due_meeting_overrides_under_keep_forever() {
    use broscribe_core::schema::{RecordingState, RetentionOverride};

    let f = Fixture::new();
    let id = MeetingId::parse(&import_one(&f, "due-override.wav")).unwrap();
    let lib = f.library();
    let path = lib
        .meeting_dir(&id)
        .unwrap()
        .join(lib.load_meeting(&id).unwrap().recording.unwrap().path);
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&id)?;
        meeting.recording.as_mut().unwrap().retention_override = Some(RetentionOverride::DeleteNow);
        tx.save_meeting(&meeting)
    })
    .unwrap();
    let preview = f.json(&["retention", "apply", "--dry-run", "--policy", "keep"]);
    assert_eq!(preview["recordings"], 1);
    assert!(path.is_file());
    let applied = f.json(&["retention", "apply", "--expect-policy", "keep"]);
    assert_eq!(applied["recordings"], 1);
    assert!(!path.exists());
    assert_eq!(
        lib.load_meeting(&id).unwrap().recording.unwrap().state,
        RecordingState::Deleted
    );
}

#[test]
fn retention_apply_publications_only_deletes_for_the_current_revision() {
    use broscribe_core::publication::TranscriptRevision;
    use broscribe_core::schema::RetentionOverride;

    let f = Fixture::new();
    let id = MeetingId::parse(&import_one(&f, "publication.wav")).unwrap();
    let lib = f.library();
    let (published, current, audio) = lib
        .write(|tx| {
            let mut meeting = tx.load_meeting(&id)?;
            let recording = meeting.recording.as_mut().unwrap();
            recording.retention_override = Some(RetentionOverride::DeleteNow);
            let audio = lib.meeting_dir(&id)?.join(&recording.path);
            let published = TranscriptRevision::capture(&meeting)?;
            meeting.segments[0]
                .text
                .push_str(" A later transcript edit.");
            tx.save_meeting(&meeting)?;
            Ok((published, TranscriptRevision::capture(&meeting)?, audio))
        })
        .unwrap();
    let apply =
        |input: &str| in_process_stdin(f.tmp.path(), &["retention", "apply-publications"], input);
    for revisions in [vec![], vec![published]] {
        let (ok, report) = apply(&serde_json::to_string(&revisions).unwrap());
        assert!(ok, "{report}");
        assert_eq!(report["recordings"], 0);
        assert!(audio.is_file());
    }
    let (ok, report) = apply(&serde_json::to_string(&[current]).unwrap());
    assert!(ok, "{report}");
    assert_eq!(report["recordings"], 1);
    assert!(!audio.exists());
}

#[test]
fn keyword_search_and_directory_commands_work_without_configured_integrations() {
    let f = Fixture::new();
    let id = import_one(&f, "directory.wav");
    let result = f.json(&["search", "pricing", "--mode", "keyword"]);
    assert_eq!(result["mode"], "keyword");
    assert!(result["note"].is_null());
    assert!(!result["results"].as_array().unwrap().is_empty());
    let lookup = f.json(&["people", "lookup", "Synthetic", "--integration", "google"]);
    assert!(lookup["results"].as_array().unwrap().is_empty());
    // Without --integration, signed-out accounts are skipped, not errors.
    let lookup = f.json(&["people", "lookup", "Synthetic"]);
    assert!(lookup["results"].as_array().unwrap().is_empty(), "{lookup}");
    assert!(lookup["errors"].as_array().unwrap().is_empty(), "{lookup}");
    let (code, _, _) = f.run(&["people", "lookup", "   "]);
    assert_ne!(code, 0);
    let (code, _, _) = f.run(&["people", "photo", "Nobody Synthetic"]);
    assert_ne!(code, 0);
    f.json(&["speakers", "name", &id, "S1", "Casey Synthetic"]);
    f.json(&[
        "people",
        "edit",
        "Casey Synthetic",
        "--email",
        "+casey@example.invalid",
    ]);
    let photo = f.json(&["people", "photo", "Casey Synthetic"]);
    assert!(photo["photos"].as_array().unwrap().is_empty(), "{photo}");
    assert!(photo["errors"].as_array().unwrap().is_empty(), "{photo}");
}

#[test]
fn people_edit_with_expected_generation_commits_only_for_that_sign_in() {
    use broscribe_integrations::{AccountState, AccountStatus, IntegrationId, account_dir};
    let f = Fixture::new();
    let id = import_one(&f, "link.wav");
    f.json(&["speakers", "name", &id, "S1", "Casey Synthetic"]);
    let account = |generation, status| {
        let dir = account_dir(&f.data_dir(), IntegrationId::Google);
        std::fs::create_dir_all(&dir).unwrap();
        let state = AccountState {
            generation,
            status,
            ..Default::default()
        };
        broscribe_core::fsutil::write_json_atomic(&dir.join("state.json"), &state).unwrap();
    };
    let link = |expect: &str| {
        f.run(&[
            "--json",
            "people",
            "edit",
            "Casey Synthetic",
            "--email=+casey@example.invalid",
            &format!("--expect-generation={expect}"),
        ])
    };
    let emails = || f.json(&["people", "show", "Casey Synthetic"])["emails"].clone();
    // The search ran at generation 2; the account was replaced (now 3).
    account(3, AccountStatus::Active);
    let (code, out, _) = link("google:2");
    assert_ne!(code, 0, "{out}");
    let error: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(error["error"]["code"], "superseded");
    assert_eq!(emails(), serde_json::json!([]));
    // Signed out since (the generation is kept, the account is gone).
    account(3, AccountStatus::SignedOut);
    assert_ne!(link("google:3").0, 0);
    assert_eq!(emails(), serde_json::json!([]));
    for bad in ["google", "google:x", "nowhere:3"] {
        assert_ne!(link(bad).0, 0, "{bad}");
    }
    assert_eq!(emails(), serde_json::json!([]));
    // Still signed in at the search's generation: the address is added.
    account(3, AccountStatus::Active);
    let (code, out, _) = link("google:3");
    assert_eq!(code, 0, "{out}");
    assert_eq!(emails(), serde_json::json!(["casey@example.invalid"]));
}

#[test]
fn immediate_retention_never_keeps_enrollment_passage() {
    let f = Fixture::new();
    let mut config = Config::load(&f.data_dir()).unwrap();
    config.retention = broscribe_core::config::Retention::DeleteImmediately {
        wait_until_named: true,
    };
    config.save(&f.data_dir()).unwrap();
    let wav = f.passage_wav("immediate.wav", 200.0);
    let result = f.json(&[
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--name",
        "Robin Synthetic",
        "--keep-as-enrollment",
    ]);
    assert_eq!(result["committed"], true);
    assert!(result["enrollment_file"].is_null());
    let lib = f.library();
    let me = lib.self_person().unwrap().unwrap();
    assert!(!lib.person_dir(&me.id).join("enrollment").exists());
    assert!(!lib.load_voiceprints(&me.id).unwrap().embeddings.is_empty());
}

#[test]
fn try_it_resolves_people_read_only_with_configured_thresholds() {
    let f = Fixture::new();
    let id = import_one(&f, "known.wav");
    let named = f.json(&["speakers", "name", &id, "S1", "Robin Synthetic"]);
    let person = broscribe_core::PersonId::parse(named["person_id"].as_str().unwrap()).unwrap();
    let library = f.library();
    let mut me = library.load_person(&person).unwrap();
    me.is_self = true;
    library.write(|tx| tx.save_person(&me)).unwrap();
    let before = library.list_people().unwrap();
    let wav = f.wav("try-known.wav");
    let result = f.json(&["setup", "try", "--from-file", wav.to_str().unwrap()]);
    assert!(
        result["transcript"]
            .as_str()
            .unwrap()
            .contains("Robin Synthetic"),
        "{result}"
    );
    assert_eq!(result["me"], "named");
    assert_eq!(result["recognised_me"], true);
    assert_eq!(f.library().list_people().unwrap(), before);
    assert_eq!(f.library().list_meeting_dirs().unwrap().len(), 1);
    let mut config = Config::load(&f.data_dir()).unwrap();
    let model = config.profile.speaker_embedding.clone();
    let naming = broscribe_core::config::SpeakerNaming::custom(None, None, None).unwrap();
    config.set_speaker_naming(&model, naming).unwrap();
    config.save(&f.data_dir()).unwrap();
    let wav = f.wav("try-suggested.wav");
    let result = f.json(&["setup", "try", "--from-file", wav.to_str().unwrap()]);
    assert_eq!(result["me"], "suggested");
    assert_eq!(result["recognised_me"], false);
    config.identity.insert(
        model,
        broscribe_core::config::Thresholds {
            auto_name: Some(1.1),
            suggest: Some(1.1),
            ..Default::default()
        },
    );
    config.save(&f.data_dir()).unwrap();
    let wav = f.wav("try-threshold.wav");
    let result = f.json(&["setup", "try", "--from-file", wav.to_str().unwrap()]);
    assert!(
        !result["transcript"]
            .as_str()
            .unwrap()
            .contains("Robin Synthetic"),
        "{result}"
    );
    assert_eq!(result["me"], "none");
    assert_eq!(result["recognised_me"], false);
}

struct AbortingEmbedder(broscribe_models::fakes::ToneEmbedder);
impl broscribe_models::SpeakerEmbedder for AbortingEmbedder {
    fn model_id(&self) -> &str {
        &self.0.model_id
    }
    fn dim(&self) -> usize {
        self.0.dim
    }
    fn embed(&self, _: &[f32]) -> broscribe_core::Result<Option<Vec<f32>>> {
        std::process::abort()
    }
}
struct AbortingProvider;
impl broscribe_models::ModelProvider for AbortingProvider {
    fn load(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        broscribe_models::ModelProvider::load(&FakeModelProvider::default(), profile)
    }
    fake_speech_loaders!();
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        Ok(Box::new(AbortingEmbedder(
            broscribe_models::fakes::ToneEmbedder::new(model, 16),
        )))
    }
}

#[test]
fn confirm_aborting_embedding_child() {
    let Some(root) = std::env::var_os("BROSCRIBE_CONFIRM_ABORT_TEST") else {
        return;
    };
    let mut f = Fixture::new();
    f.deps.paths = Box::new(FakePaths::new(PathBuf::from(&root).join("root")));
    f.deps.models = Box::new(AbortingProvider);
    let args = vec![
        OsString::from("broscribe"),
        OsString::from("--library"),
        PathBuf::from(root).join("lib").into_os_string(),
        OsString::from("queue"),
        OsString::from("work"),
    ];
    let code = run(args, &f.deps, &mut Vec::new(), &mut Vec::new());
    panic!("embedding child should abort, returned {code}");
}

#[test]
fn confirm_embedding_child_abort_never_partially_confirms() {
    let f = Fixture::new();
    let id = import_one(&f, "confirm-crash.wav");
    let named = f.json(&["speakers", "name", &id, "S1", "Robin Synthetic"]);
    let person = broscribe_core::PersonId::parse(named["person_id"].as_str().unwrap()).unwrap();
    let lib = f.library();
    let queue = Queue::open(lib.root()).unwrap();
    // The naming's speaker recheck runs to the end first, so the snapshot
    // below changes only through the aborted job.
    f.json(&["queue", "work"]);
    let recheck =
        broscribe_core::queue::JobId::parse(named["learning"]["job_id"].as_str().unwrap()).unwrap();
    assert_eq!(
        queue.get(&recheck).unwrap().state,
        broscribe_core::queue::JobState::Done
    );
    let meeting = lib.load_meeting(&MeetingId::parse(&id).unwrap()).unwrap();
    let before = lib.load_voiceprints(&person).unwrap();
    let model = Config::load(&f.data_dir())
        .unwrap()
        .profile
        .speaker_embedding;
    let job = lib
        .write(|tx| {
            queue.enqueue_confirmation(
                tx,
                "aborting",
                serde_json::json!({
                    "meeting_id": id, "speaker_id": "S1", "person_id": person, "model": model,
                }),
                &broscribe_core::publication::TranscriptRevision::capture(&meeting)?,
            )
        })
        .unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cli::confirm_aborting_embedding_child"])
        .env("BROSCRIBE_CONFIRM_ABORT_TEST", f.tmp.path())
        .status()
        .unwrap();
    assert!(!status.success());
    // The aborted child still holds a (dead) lease; plain claims count no
    // attempt, so the crash counts when that lease is taken over.
    let aborted = queue.get(&job).unwrap();
    assert_eq!(aborted.attempts, 0);
    assert!(aborted.lease.is_some());
    let takeover = queue
        .claim(&lib, &job, &FakeProcessProbe::new(std::process::id()))
        .unwrap()
        .unwrap();
    takeover.release(&lib).unwrap();
    assert_eq!(queue.get(&job).unwrap().attempts, 1);
    assert_eq!(lib.load_meeting(&meeting.id).unwrap(), meeting);
    assert_eq!(lib.load_voiceprints(&person).unwrap(), before);
}

struct PausedProvider {
    entered: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}
impl broscribe_models::ModelProvider for PausedProvider {
    fn load(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        self.entered.send(()).unwrap();
        self.release.lock().unwrap().recv().unwrap();
        broscribe_models::ModelProvider::load(&FakeModelProvider::default(), profile)
    }
    fake_speech_loaders!();
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        broscribe_models::ModelProvider::load_embedder(&FakeModelProvider::default(), model)
    }
}

#[test]
fn naming_and_search_continue_while_a_fake_import_is_paused() {
    let f = Fixture::new();
    let id = import_one(&f, "available.wav");
    let wav = f.passage_wav("slow.wav", 440.0);
    let library = f.lib();
    let root = f.tmp.path().join("root");
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let child = std::thread::spawn(move || {
        let mut child = Fixture::new();
        child.deps.paths = Box::new(FakePaths::new(root));
        child.deps.models = Box::new(PausedProvider {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        let args = vec![
            "broscribe".into(),
            "--library".into(),
            library.into_os_string(),
            "import".into(),
            wav.into_os_string(),
        ];
        run(args, &child.deps, &mut Vec::new(), &mut Vec::new())
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let named = f.json(&["speakers", "name", &id, "S1", "Robin Synthetic"]);
    assert!(named["person_id"].is_string());
    let results = f.json(&["search", "pricing", "--mode", "keyword"]);
    assert!(!results["results"].as_array().unwrap().is_empty());
    release_tx.send(()).unwrap();
    assert_eq!(child.join().unwrap(), 0);
}

#[test]
fn try_it_superseded_session_saves_no_meeting() {
    let f = Fixture::new();
    f.set_session(Some("current"));
    let wav = f.wav("superseded-try.wav");
    let result = f.json(&[
        "setup",
        "try",
        "--from-file",
        wav.to_str().unwrap(),
        "--save-as-meeting",
        "--session",
        "old",
    ]);
    assert_eq!(result["committed"], false);
    assert!(f.library().list_meeting_dirs().unwrap().is_empty());
    assert!(wav.exists());
}

#[test]
fn repeated_speaker_rejection_cannot_trigger_retention() {
    let f = Fixture::new();
    let id = import_one(&f, "repeated-rejection.wav");
    let lib = f.library();
    let meeting_id = MeetingId::parse(&id).unwrap();
    let meeting = lib.load_meeting(&meeting_id).unwrap();
    let audio = lib.meeting_audio_path(&meeting).unwrap().unwrap();
    let person = broscribe_core::schema::Person::new(lib.new_person_id(), "Riley Synthetic");
    lib.write(|tx| tx.save_person(&person)).unwrap();
    let speaker = meeting.speakers[0].id.to_string();
    let reject = ["speakers", "reject", &id, &speaker, person.id.as_str()];
    f.json(&reject);
    delete_immediately(&f);

    f.json(&reject);
    assert!(audio.is_file());
    assert_eq!(
        lib.load_meeting(&meeting_id)
            .unwrap()
            .recording
            .unwrap()
            .state,
        broscribe_core::schema::RecordingState::Available
    );
}

#[test]
fn queue_confirmation_commit_runs_after_naming_retention() {
    use broscribe_core::schema::RecordingState;

    let f = Fixture::new();
    let id = import_one(&f, "retained-until-confirm.wav");
    let other_path = f.tmp.path().join("in").join("unrelated-due.wav");
    let mut other_samples = conversation();
    other_samples[0] = 0.5;
    write_wav(&other_path, &other_samples);
    let other = f.json(&["import", other_path.to_str().unwrap()]);
    let other = other["meeting_id"].as_str().unwrap();
    assert_ne!(id, other);
    let lib = f.library();
    let mid = MeetingId::parse(&id).unwrap();
    let mut config = Config::load(&f.data_dir()).unwrap();
    f.json(&["speakers", "name", &id, "S2", "Morgan Synthetic"]);
    f.json(&["speakers", "name", other, "S1", "Robin Synthetic"]);
    f.json(&["speakers", "name", other, "S2", "Morgan Synthetic"]);
    // Only the last name's voice samples are still to be learned.
    f.json(&["queue", "work"]);
    config.retention = broscribe_core::config::Retention::DeleteImmediately {
        wait_until_named: true,
    };
    config.save(&f.data_dir()).unwrap();
    let named = f.json(&["speakers", "name", &id, "S1", "Robin Synthetic"]);
    assert_eq!(named["samples_pending"], true, "{named}");
    let other = MeetingId::parse(other).unwrap();
    let untouched = lib.load_meeting(&other).unwrap();
    let untouched_audio = lib.meeting_audio_path(&untouched).unwrap().unwrap();
    assert!(
        lib.meeting_audio_path(&lib.load_meeting(&mid).unwrap())
            .unwrap()
            .is_some()
    );
    f.json(&["queue", "work"]);
    assert_eq!(
        lib.load_meeting(&mid).unwrap().recording.unwrap().state,
        RecordingState::Deleted
    );
    assert_eq!(lib.load_meeting(&other).unwrap(), untouched);
    assert!(untouched_audio.is_file());
}

/// A voice with no turn long enough to sample leaves no job behind, so
/// "delete at once when everyone is named" deletes with the name, or as soon
/// as the job of an earlier name has ended.
#[test]
fn naming_a_last_voice_without_a_usable_turn_deletes_the_recording_at_once() {
    for earlier_job_waits in [false, true] {
        name_a_last_voice_without_a_usable_turn(earlier_job_waits);
    }
}

fn name_a_last_voice_without_a_usable_turn(earlier_job_waits: bool) {
    let f = Fixture::new();
    let id = import_one(&f, "short-turns.wav");
    f.json(&["speakers", "name", &id, "S1", "Robin Synthetic"]);
    if !earlier_job_waits {
        f.json(&["queue", "work"]);
    }
    let lib = f.library();
    let mid = MeetingId::parse(&id).unwrap();
    let last = broscribe_core::SpeakerId::parse("S2").unwrap();
    lib.write(|tx| {
        tx.update_meeting(&mid, |m| {
            for segment in m.segments.iter_mut().filter(|s| s.speaker == Some(last)) {
                segment.end = segment.start + 1.0;
                segment.words.clear();
            }
            for turn in &mut m.speaker_mut(last).unwrap().clean_speech {
                turn[1] = turn[0] + 1.0;
            }
            Ok(())
        })
    })
    .unwrap();
    let mut config = Config::load(&f.data_dir()).unwrap();
    config.retention = broscribe_core::config::Retention::DeleteImmediately {
        wait_until_named: true,
    };
    config.save(&f.data_dir()).unwrap();
    let named = f.json(&["speakers", "name", &id, "S2", "Morgan Synthetic"]);
    assert_eq!(named["samples_pending"], false, "{named}");
    assert!(named.get("confirm_job_id").is_none(), "{named}");
    let deleted = || {
        let recording = lib.load_meeting(&mid).unwrap().recording.unwrap();
        recording.state == broscribe_core::schema::RecordingState::Deleted
    };
    assert_eq!(deleted(), !earlier_job_waits);
    f.json(&["queue", "work"]);
    assert!(deleted());
}

#[test]
fn integrations_sync_all_reports_google_failure_and_ignores_provider_wide_microsoft_state() {
    use broscribe_integrations::{AccountState, AccountStatus, IntegrationId, account_dir};
    let f = Fixture::new();
    // Only Google can sync from provider-wide state. Its selected calendar
    // needs a missing credential, so it fails before reaching the network.
    let mut config = Config::load(&f.data_dir()).unwrap();
    for id in [IntegrationId::MicrosoftGraph, IntegrationId::Google] {
        config.integration.insert(
            id.as_str().into(),
            toml::Value::Table(toml::Table::from_iter([(
                "client_id".to_owned(),
                toml::Value::String("synthetic-client".into()),
            )])),
        );
    }
    config.save(&f.data_dir()).unwrap();
    let active = |selected: &[&str]| AccountState {
        status: AccountStatus::Active,
        client_id: Some("synthetic-client".into()),
        native_calendar_ids: selected.iter().map(|s| (*s).to_owned()).collect(),
        ..Default::default()
    };
    for id in [IntegrationId::MicrosoftGraph, IntegrationId::Google] {
        let dir = account_dir(&f.data_dir(), id);
        std::fs::create_dir_all(&dir).unwrap();
        let state = match id {
            IntegrationId::Google => active(&["synthetic-calendar"]),
            _ => active(&[]),
        };
        broscribe_core::fsutil::write_json_atomic(&dir.join("state.json"), &state).unwrap();
    }
    let result = f.json(&["integrations", "sync"]);
    let results = result["synced"].as_array().unwrap();
    // A provider-wide Microsoft state is never guessed into an account.
    assert_eq!(results.len(), 1, "{result}");
    assert_eq!(results[0]["integration"], "google");
    assert!(results[0]["error"]["code"].is_string(), "{result}");
    let status = f.json(&["integrations", "status", "microsoft-graph"]);
    assert_eq!(status["state"]["status"], "signed_out");
    assert_eq!(
        f.json(&["integrations", "accounts", "microsoft-graph"]),
        serde_json::json!([])
    );
    let (code, _, _) = f.run(&["integrations", "sync", "google"]);
    assert_ne!(code, 0);
}

#[test]
fn microsoft_provider_sync_attempts_accounts_after_a_blocked_account() {
    use broscribe_integrations::{IntegrationId, account_dir};
    use std::sync::Arc;
    let mut f = Fixture::new();
    let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
    f.deps.browser = browser.clone();
    let mut config = Config::load(&f.data_dir()).unwrap();
    config.integration.insert(
        "microsoft-graph".into(),
        toml::Value::Table(toml::Table::from_iter([(
            "client_id".into(),
            toml::Value::String("synthetic-client".into()),
        )])),
    );
    config.save(&f.data_dir()).unwrap();
    let blocked = "11111111111111111111111111111111";
    let available = "22222222222222222222222222222222";
    let accounts = [blocked, available].iter().map(|handle| {
        let key = format!("integration/microsoft-graph/accounts/{handle}/tokens/33333333333333333333333333333333");
        f.deps.secrets.set(&key, r#"{"access_token":"synthetic-access","expires_at":4102444800,"scope":"User.Read Calendars.Read"}"#).unwrap();
        serde_json::json!({"view":{
            "account":{"integration":"microsoft-graph","account_id":handle},
            "identity":{"authority_host":"login.microsoftonline.com","resource_tenant_id":"synthetic-tenant",
                "object_id":handle,"client_id":"synthetic-client","verified_addresses":[]},
            "generation":4,"selection_generation":1,"status":"active",
            "access_error":if *handle == blocked {Some("conditional_access_blocked")} else {None},
            "granted_scopes":["User.Read","Calendars.Read"],"selected_calendars":[],
            "calendar":"available","directory":"not_requested","shared_calendars":"not_requested",
            "microsoft365_groups":"not_requested","target_results":[]
        },"secret_key":key,"authorized_scopes":["User.Read","Calendars.Read"]})
    }).collect::<Vec<_>>();
    let dir = account_dir(&f.data_dir(), IntegrationId::MicrosoftGraph);
    std::fs::create_dir_all(&dir).unwrap();
    broscribe_core::fsutil::write_json_atomic(
        &dir.join("accounts.json"),
        &serde_json::json!({
            "version":1,"accounts":accounts,"pending_secrets":[],"attempts":[],
            "legacy_quarantined":false,"legacy_checked":true
        }),
    )
    .unwrap();
    for args in [
        vec!["integrations", "sync", "microsoft-graph"],
        vec!["integrations", "sync"],
    ] {
        let output = f.json(&args);
        let outcomes = output["synced"].as_array().unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0]["account"]["account_id"], blocked);
        assert_eq!(outcomes[0]["error"]["code"], "conditional_access_blocked");
        assert_eq!(outcomes[1]["account"]["account_id"], available);
        assert_eq!(outcomes[1]["outcome"], "no_selection");
        assert_eq!(outcomes[1]["targets"].as_array().unwrap().len(), 0);
    }
    config
        .integration
        .get_mut("microsoft-graph")
        .unwrap()
        .as_table_mut()
        .unwrap()
        .insert("directory".into(), toml::Value::String("none".into()));
    config.save(&f.data_dir()).unwrap();
    let (code, out, _) = f.run(&[
        "--json",
        "integrations",
        "grant-account",
        "microsoft-graph",
        "--account",
        available,
        "--generation",
        "4",
        "--permission",
        "directory",
    ]);
    assert_ne!(code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["error"]["code"],
        "not_configured"
    );
    assert!(browser.opened.lock().unwrap().is_empty());
}

#[track_caller]
fn integration_error(f: &Fixture, args: &[&str]) -> Value {
    let mut all = vec!["--json", "integrations"];
    all.extend_from_slice(args);
    let (code, out, _) = f.run(&all);
    assert_ne!(code, 0, "{args:?}: {out}");
    serde_json::from_str::<Value>(&out).unwrap()["error"].clone()
}

#[test]
fn corporate_account_commands_return_typed_json_and_refuse_ambiguous_mutations() {
    let f = Fixture::new();
    assert_eq!(f.json(&["integrations", "accounts"]), serde_json::json!([]));
    let refused = |args: &[&str]| integration_error(&f, args)["code"].clone();
    for command in ["login", "logout"] {
        assert_eq!(refused(&[command, "microsoft-graph"]), "account_required");
    }
    let handle = "0123456789abcdef0123456789abcdef";
    for command in ["calendars", "sync-account"] {
        assert_eq!(
            refused(&[command, "microsoft-graph", "--account", handle]),
            "account_not_found"
        );
    }
    // Google has one provider-wide account; Microsoft always names one.
    assert_eq!(
        refused(&["calendars", "google", "--account", handle]),
        "invalid_input"
    );
    assert_eq!(
        refused(&["calendars", "microsoft-graph"]),
        "account_required"
    );
    // Refused from argv alone, before any selection is read from stdin.
    for (args, code) in [
        (
            vec![
                "select-calendars",
                "google",
                "--account",
                handle,
                "--generation",
                "1",
                "--selection-generation",
                "1",
                "--spec-stdin",
            ],
            "invalid_input",
        ),
        (
            vec![
                "select-calendars",
                "google",
                "--generation",
                "1",
                "--spec-stdin",
            ],
            "invalid_input",
        ),
        (
            vec![
                "select-calendars",
                "microsoft-graph",
                "--generation",
                "1",
                "--selection-generation",
                "1",
                "--spec-stdin",
            ],
            "account_required",
        ),
        (
            vec![
                "select-calendars",
                "microsoft-graph",
                "--account",
                handle,
                "--generation",
                "1",
                "--spec-stdin",
            ],
            "invalid_input",
        ),
    ] {
        assert_eq!(refused(&args), code, "{args:?}");
    }
}

/// `broscribe --json integrations <args>` in process against `tmp`'s
/// data folder, with `stdin` injected: calendar selections never travel in argv.
fn integrations_stdin(tmp: &Path, args: &[&str], stdin: &str) -> (bool, Value) {
    let mut all = vec!["integrations"];
    all.extend_from_slice(args);
    in_process_stdin(tmp, &all, stdin)
}

/// `broscribe --json <args>` in process against `tmp`'s library and
/// data folder, with `stdin` injected.
fn in_process_stdin(tmp: &Path, args: &[&str], stdin: &str) -> (bool, Value) {
    let mut argv: Vec<OsString> = vec![
        "broscribe".into(),
        "--json".into(),
        "--library".into(),
        tmp.join("lib").into_os_string(),
    ];
    argv.extend(args.iter().map(OsString::from));
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = broscribe_cli::run_with_input(
        argv,
        &synthetic_deps(tmp),
        Some(stdin.to_owned()),
        &mut out,
        &mut err,
    );
    let text = String::from_utf8(out).unwrap();
    (
        code == 0,
        serde_json::from_str(&text).unwrap_or(Value::Null),
    )
}

/// `broscribe --json <args>` as its own process against `tmp`'s library and
/// data folder, working in `cwd`, with `stdin` piped (smoke-tests real binary
/// stdio piping and cwd-relative path resolution).
fn binary_stdin_in_cwd(tmp: &Path, cwd: &Path, args: &[&str], stdin: &str) -> (bool, Value) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_broscribe"))
        .arg("--json")
        .arg("--library")
        .arg(tmp.join("lib"))
        .args(args)
        .current_dir(cwd)
        .env("BROSCRIBE_DATA_DIR", tmp.join("data"))
        .env_remove("BROSCRIBE_LIBRARY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // A refusal can end the child before it reads stdin (broken pipe).
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    (
        out.status.success(),
        serde_json::from_str(&text).unwrap_or(Value::Null),
    )
}

/// Real-binary smoke coverage for the three stdin readers not exercised by
/// `setup --spec-stdin` / `import --spec-stdin`:
/// (a) `query::read_stdin_whole` (`title <id> --stdin`),
/// (b) `cmd::identity_review` stdin loop (`identity edit-session`),
/// (c) raw `Ctx::input_bytes` (`update verify-manifest --envelope-stdin`).
#[test]
fn binary_stdin_readers_smoke() {
    use broscribe_core::SpeakerId;
    use broscribe_core::index::Index;
    use broscribe_core::schema::{
        Meeting, Person, ProcessingStatus, Segment, Source, Speaker, Track, TrackRole,
    };

    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path().join("lib")).unwrap();
    let id = lib.new_meeting_id().unwrap();
    let started = chrono::DateTime::parse_from_rfc3339("2026-10-05T14:00:00Z").unwrap();
    let mut meeting = Meeting::new(id.clone(), Source::Import, started);
    meeting.title = Some("Initial synthetic title".into());
    meeting.duration_s = 4.0;
    meeting.tracks = vec![Track {
        id: "mixed".into(),
        role: TrackRole::Mixed,
    }];
    meeting
        .speakers
        .push(Speaker::new(SpeakerId::new(1).unwrap(), "mixed"));
    meeting.segments.push(Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id: 0,
        track: "mixed".into(),
        speaker: Some(SpeakerId::new(1).unwrap()),
        start: 0.0,
        end: 4.0,
        text: "Synthetic status update".into(),
        words: Vec::new(),
    });
    meeting.processing.status = ProcessingStatus::Done;
    let person_id = lib.new_person_id();
    let person = Person::new(person_id.clone(), "Robin Synthetic");
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        tx.save_person(&person)?;
        Index::open(tx.root())?.upsert_meeting(tx, &meeting)
    })
    .unwrap();

    // (a) `query::read_stdin_whole` via `title <id> --stdin`.
    let (ok, value) = binary_stdin_in_cwd(
        tmp.path(),
        tmp.path(),
        &["title", id.as_str(), "--stdin"],
        "Renamed via real stdin\n",
    );
    assert!(ok, "{value}");
    assert_eq!(
        lib.load_meeting(&id).unwrap().title.as_deref(),
        Some("Renamed via real stdin")
    );

    // (b) `cmd/identity_review.rs` stdin loop via `identity edit-session`.
    let request = format!(
        "{}\n",
        serde_json::json!({
            "action": "name",
            "meeting": id.as_str(),
            "speaker": "S1",
            "person": person_id.as_str(),
        })
    );
    let (ok, value) = binary_stdin_in_cwd(
        tmp.path(),
        tmp.path(),
        &["identity", "edit-session"],
        &request,
    );
    assert!(ok, "{value}");
    assert_eq!(value["result"]["person_id"], person_id.as_str(), "{value}");

    // (c) raw `input_bytes` via `update verify-manifest --envelope-stdin`.
    let (ok, value) = binary_stdin_in_cwd(
        tmp.path(),
        tmp.path(),
        &["update", "verify-manifest", "--envelope-stdin"],
        r#"{"format":"synthetic-other-envelope","schema":1,"manifest":"","signatures":[]}"#,
    );
    assert!(!ok, "{value}");
    assert_eq!(
        value["error"]["code"],
        broscribe_updates::codes::MANIFEST_INVALID,
        "{value}"
    );
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("schema 1"),
        "{value}"
    );
}

#[test]
fn google_selection_reads_explicit_ids_from_stdin_under_the_catalog_generation() {
    use broscribe_integrations::{AccountState, AccountStatus, IntegrationId, account_dir};
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let dir = account_dir(&data, IntegrationId::Google);
    std::fs::create_dir_all(&dir).unwrap();
    broscribe_core::fsutil::write_json_atomic(
        &dir.join("state.json"),
        &AccountState {
            generation: 3,
            selection_generation: 5,
            status: AccountStatus::Active,
            client_id: Some("synthetic-client".into()),
            native_calendar_ids: vec!["synthetic-old".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let select = |generation: &str, selection: &str, spec: &str| {
        integrations_stdin(
            tmp.path(),
            &[
                "select-calendars",
                "google",
                "--generation",
                generation,
                "--selection-generation",
                selection,
                "--spec-stdin",
            ],
            spec,
        )
    };
    let state = || -> AccountState {
        serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap()
    };
    let pair = |state: &AccountState| (state.generation, state.selection_generation);
    // Malformed specs and routing targets change nothing.
    for spec in [
        r#"{"calendar_ids":[""]}"#,
        r#"{"targets":[{"kind":"own","calendar_id":"x"}]}"#,
        r#"{"calendar_ids":[],"unknown":true}"#,
        "not json",
    ] {
        let (ok, value) = select("3", "5", spec);
        assert!(!ok, "{spec}: {value}");
        assert_eq!(value["error"]["code"], "invalid_input", "{spec}: {value}");
        assert_eq!(pair(&state()), (3, 5));
    }
    // A catalog of another account generation or of an older selection is
    // refused before anything changes.
    for (generation, selection) in [("2", "5"), ("3", "4")] {
        let (ok, value) = select(generation, selection, r#"{"calendar_ids":[]}"#);
        assert!(!ok, "{value}");
        assert_eq!(value["error"]["code"], "superseded");
        assert_eq!(state().native_calendar_ids, ["synthetic-old"]);
    }
    // An explicit empty selection reads nothing and fences the old one by its
    // selection generation only: the account (directory/photo) one stays.
    let (ok, value) = select("3", "5", r#"{"calendar_ids":[]}"#);
    assert!(ok, "{value}");
    assert_eq!(value["state"]["generation"], 3);
    assert_eq!(value["state"]["selection_generation"], 6);
    assert_eq!(value["agent_notified"], false);
    let saved = state();
    assert_eq!(pair(&saved), (3, 6));
    assert!(saved.native_calendar_ids.is_empty());
    // A selection made under the catalog's old selection is refused.
    let (ok, value) = select("3", "5", r#"{"calendar_ids":[]}"#);
    assert!(!ok, "{value}");
    assert_eq!(value["error"]["code"], "superseded");
    assert_eq!(pair(&state()), (3, 6));
}

/// CL02: `setup --spec-stdin` seeds people from the contacts file it names (a
/// relative path resolving against the working directory, as in argv) and
/// sets Me, with nothing of either in argv.
#[test]
fn setup_spec_seeds_people_from_its_contacts_file_and_names_me() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("in");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join("contacts.csv"),
        "Name,Email\nBo Example,bo@example.invalid\nCy Example,cy@example.invalid\n",
    )
    .unwrap();
    // Unknown fields and a missing contacts file are refused; nobody is added.
    for spec in [
        r#"{"people_file":"contacts.csv","words_file":"words.txt"}"#,
        r#"{"people_file":"absent.csv"}"#,
    ] {
        let (ok, value) = in_process_stdin(
            tmp.path(),
            &["setup", "--non-interactive", "--spec-stdin"],
            spec,
        );
        assert!(!ok, "{spec}: {value}");
    }
    let (ok, value) = binary_stdin_in_cwd(
        tmp.path(),
        &cwd,
        &["setup", "--non-interactive", "--spec-stdin"],
        r#"{"name":"Robin Example","emails":["robin@example.invalid"],"people_file":"contacts.csv"}"#,
    );
    assert!(ok, "{value}");
    assert_eq!(value["people"]["contacts"], 2, "{value}");
    assert_eq!(value["people"]["created"], 2, "{value}");
    assert_eq!(value["me"]["name"], "Robin Example", "{value}");
    assert_eq!(
        value["me"]["emails"],
        serde_json::json!(["robin@example.invalid"])
    );
    let (ok, people) = in_process_stdin(tmp.path(), &["people"], "");
    assert!(ok, "{people}");
    let mut names: Vec<&str> = people["people"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Bo Example", "Cy Example", "Robin Example"]);
    // Seeding again updates the same people instead of adding others.
    let (ok, value) = in_process_stdin(
        tmp.path(),
        &["setup", "--non-interactive", "--spec-stdin"],
        &serde_json::json!({"people_file": cwd.join("contacts.csv")}).to_string(),
    );
    assert!(ok, "{value}");
    assert_eq!(value["people"]["created"], 0, "{value}");
    assert!(value.get("me").is_none(), "{value}");
}

#[test]
fn temporary_transcript_exports_before_setup_then_saves_the_previewed_text() {
    use broscribe_core::schema::Handling;
    use serde_json::json;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    Config::update(&root.join("data"), |c| {
        c.import_handling = Handling::Move;
        Ok(())
    })
    .unwrap();
    let source = root.join("original.wav");
    std::fs::write(&source, conversation_wav_bytes()).unwrap();
    let transcript = root.join("prepared.json");
    let spec = json!({"path":source, "out":transcript, "title":"Synthetic title", "participants":["Synthetic Guest"]});
    let run = |args: &[&str], spec: &Value| in_process_stdin(root, args, &spec.to_string());
    let (ok, reply) = run(&["import", "--transcribe-only", "--spec-stdin"], &spec);
    assert!(ok, "{reply}");
    assert_eq!(reply["out"], json!(transcript));
    assert_eq!(reply["import_kind"], "meeting");
    assert!(!reply.to_string().contains("pricing"));
    let prepared: Value = serde_json::from_slice(&std::fs::read(&transcript).unwrap()).unwrap();
    let meeting = &prepared["meeting"];
    assert!(meeting["models"]["speaker_embedding"].is_null());
    assert!(
        meeting["speakers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|speaker| speaker["centroid"].is_null())
    );
    assert!(meeting["segments"].to_string().contains("pricing"));
    let subtitle = root.join("example.srt");
    let export = |out: &Path| {
        run(
            &["import", "export-transcript", "--spec-stdin"],
            &json!({"transcript":transcript,"out":out,"format":"srt"}),
        )
    };
    let (ok, reply) = export(&subtitle);
    assert!(ok, "{reply}");
    let srt = std::fs::read_to_string(&subtitle).unwrap();
    assert!(srt.contains(" --> ") && srt.contains("pricing"), "{srt}");
    #[cfg(unix)]
    for path in [&transcript, &subtitle] {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(!export(&source).0);
    assert!(!export(&root.join("data").join("export.srt")).0);
    assert!(!export(&root.join("lib")).0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let out = root.join("refused.srt");
        std::fs::set_permissions(&transcript, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!export(&out).0);
        assert!(!out.exists());
        std::fs::set_permissions(&transcript, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let json_export = root.join("transcript.json");
    let (ok, reply) = run(
        &["import", "export-transcript", "--spec-stdin"],
        &json!({"transcript":transcript,"out":json_export,"format":"json"}),
    );
    assert!(ok, "{reply}");
    let content = std::fs::read_to_string(&json_export).unwrap();
    assert!(content.contains("pricing"));
    for private in [
        "Synthetic Guest",
        "centroid",
        "sha256",
        "turns",
        "original.wav",
    ] {
        assert!(!content.contains(private), "{private}");
    }
    assert_eq!(std::fs::read(&source).unwrap(), conversation_wav_bytes());
    assert!(!root.join("lib").exists());
    let (ok, saved) = run(
        &[
            "import",
            "save-transcript",
            "--spec-stdin",
            "--handling",
            "copy",
        ],
        &json!({"transcript":transcript,"path":source}),
    );
    assert!(ok, "{saved}");
    assert_eq!(saved["participants"], 1);
    assert!(source.exists());
    let id = MeetingId::parse(saved["meeting_id"].as_str().unwrap()).unwrap();
    let actual = Library::open_existing(root.join("lib"))
        .unwrap()
        .load_meeting(&id)
        .unwrap();
    assert_eq!(actual.title.as_deref(), Some("Synthetic title"));
    assert_eq!(
        actual.participants[0].name.as_deref(),
        Some("Synthetic Guest")
    );
    assert_eq!(json!(actual.segments), meeting["segments"]);
    assert!(actual.models.speaker_embedding.is_some());
}

#[test]
fn saved_other_audio_keeps_timed_lines_and_refuses_speaker_splits() {
    let f = Fixture::new();
    let wave = f.wav("timed.wav");
    let saved = f.json(&["import", wave.to_str().unwrap(), "--no-diarize"]);
    let id = saved["meeting_id"].as_str().unwrap();
    let duplicate = f.json(&[
        "import",
        wave.to_str().unwrap(),
        "--participant",
        "Synthetic Guest",
    ]);
    assert_eq!(duplicate["already_exists"], true);
    assert_eq!(duplicate["participants"], 0);
    let folder = wave.parent().unwrap().join("duplicates");
    std::fs::create_dir(&folder).unwrap();
    std::fs::copy(&wave, folder.join("copy.wav")).unwrap();
    let batch = f.json(&[
        "import",
        folder.to_str().unwrap(),
        "--participant",
        "Synthetic Guest",
    ]);
    assert_eq!(batch["participants"], 0, "{batch}");
    assert!(
        f.library()
            .load_meeting(&MeetingId::parse(id).unwrap())
            .unwrap()
            .participants
            .is_empty()
    );
    let before = f.json(&["transcript", id]);
    let segments = before["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 2, "{before}");
    let (code, text, _) = f.run(&["transcript", id]);
    assert_eq!(code, 0);
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(!text.contains("Unknown"), "{text}");
    let hits = f.json_stdin(&["transcript", id, "--find-stdin"], "pricing");
    assert_eq!(hits["matches"][1]["start"], segments[1]["start"]);
    assert_eq!(hits["matches"][1]["speaker_name"], "");
    let search = f.json(&["search", "pricing", "--mode", "keyword"]);
    let results = search["results"].as_array().unwrap();
    assert_eq!(results.len(), segments.len());
    for (hit, segment) in results.iter().zip(segments) {
        assert_eq!(hit["start"], segment["start"]);
        assert_eq!(hit["speaker_name"], "");
    }

    let (code, out, _) = f.run(&[
        "--json",
        "transcript",
        "split",
        id,
        "--segment",
        "0",
        "--at-word",
        "1",
    ]);
    assert_ne!(code, 0, "{out}");
    let error = serde_json::from_str::<Value>(&out).unwrap();
    assert_eq!(error["error"]["code"], "invalid_input", "{out}");
    assert!(out.contains("Other audio"), "{out}");
    assert_eq!(f.json(&["transcript", id]), before);
}

#[test]
fn import_refuses_incompatible_modes_before_creating_a_library() {
    let f = Fixture::new();
    let wave = f.wav("one.wav");
    let path = wave.to_str().unwrap();
    let folder = wave.parent().unwrap().to_str().unwrap();
    for args in [
        vec!["--transcribe-only", folder],
        vec!["--transcribe-only", path, path],
        vec!["--transcribe-only", "--manifest", path],
        vec!["--transcribe-only", "--handling", "move", path],
        vec!["--transcribe-only", "--enrich", path],
        vec!["--manifest", path, "--kind", "other-audio"],
        vec!["--manifest", path, "--no-diarize"],
        vec!["--kind", "meeting", "--no-diarize", path],
        vec!["--kind", "other-audio", "--enrich", path],
        vec![
            "--kind",
            "other-audio",
            "--participant",
            "Synthetic Guest",
            path,
        ],
        vec!["save-transcript"],
        vec!["export-transcript"],
    ] {
        let mut argv = vec!["--json", "import"];
        argv.extend(args);
        let (code, out, _) = f.run(&argv);
        assert_ne!(code, 0, "{argv:?}");
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["error"]["code"],
            "invalid_input",
            "{argv:?} {out}"
        );
    }
    let prepared = f.json(&["import", path, "--no-diarize", "--transcribe-only"]);
    let m = &prepared["meeting"];
    assert_eq!(m["import_kind"], "other_audio");
    assert!(m["models"]["diarization"].is_null());
    assert!(m["speakers"].as_array().unwrap().is_empty());
    assert!(m["segments"].to_string().contains("pricing"));
    assert!(!f.lib().exists());
}

/// CL02: `import --spec-stdin` with `{"manifest"}` reads the manifest file
/// where it is (relative to the working directory, as in argv) and refuses
/// what argv refuses beside `--manifest`.
#[test]
fn import_spec_reads_the_manifest_it_names_relative_to_the_working_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("in");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join("batch.json"),
        r#"{"format":"synthetic-other-format","version":1,"meetings":[]}"#,
    )
    .unwrap();
    // The file at the relative path was read and parsed: its own format is
    // what is refused.
    let (ok, value) = binary_stdin_in_cwd(
        tmp.path(),
        &cwd,
        &["import", "--spec-stdin"],
        r#"{"manifest":"batch.json"}"#,
    );
    assert!(!ok, "{value}");
    assert_eq!(value["error"]["code"], "invalid_manifest", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("synthetic-other-format"),
        "{value}"
    );
    // Another working directory has no such manifest.
    let (ok, value) = binary_stdin_in_cwd(
        tmp.path(),
        tmp.path(),
        &["import", "--spec-stdin"],
        r#"{"manifest":"batch.json"}"#,
    );
    assert!(!ok, "{value}");
    assert_eq!(value["error"]["code"], "io", "{value}");
    // A manifest carries its own title, participants, language and date.
    for (extra, spec) in [
        (&["--lang", "en"][..], r#"{"manifest":"batch.json"}"#),
        (
            &["--date", "2026-11-10"][..],
            r#"{"manifest":"batch.json"}"#,
        ),
        (&[][..], r#"{"manifest":"batch.json","title":"Synthetic"}"#),
        (&[][..], r#"{"manifest":"batch.json","path":"a.wav"}"#),
    ] {
        let mut args = vec!["import", "--spec-stdin"];
        args.extend_from_slice(extra);
        let (ok, value) = in_process_stdin(tmp.path(), &args, spec);
        assert!(!ok, "{extra:?} {spec}: {value}");
        assert_eq!(
            value["error"]["code"], "invalid_input",
            "{extra:?} {spec}: {value}"
        );
    }
}

/// CL02: `integrations setup system-calendar --spec-stdin` hands the agent
/// exactly the selection on stdin (address-like IDs included, repeats once,
/// empty as an explicit clear); it never needs argv for a calendar.
#[test]
fn native_calendar_selection_from_stdin_reaches_the_agent_exactly() {
    use broscribe_ipc::{Call, Request, Response, SystemCalendarAction};
    use broscribe_platform_native::ipc::Listener;
    // A short folder on Unix: the agent's socket lives under the data folder.
    let tmp = if cfg!(unix) {
        tempfile::tempdir_in("/tmp").unwrap()
    } else {
        tempfile::tempdir().unwrap()
    };
    let data = tmp.path().join("data");
    let address = "synthetic.owner@example.invalid";
    let expected = [vec![address.to_owned(), "cal-b".to_owned()], Vec::new()];
    let replies = expected.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let agent = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let mut listener = Listener::bind(&data).unwrap();
                ready_tx.send(()).unwrap();
                for ids in replies {
                    loop {
                        let connection = listener.accept().await.unwrap();
                        let (mut reader, mut writer) = connection.into_split();
                        let Some(line) = reader.read_line().await.unwrap() else {
                            continue;
                        };
                        let request = Request::parse(&line).unwrap();
                        assert_eq!(
                            request.call,
                            Call::SystemCalendar {
                                action: SystemCalendarAction::Configure {
                                    calendar_ids: ids.clone()
                                }
                            }
                        );
                        let reply = serde_json::json!({
                            "integration": "system-calendar",
                            "configured": true,
                            "state": {"generation": 4, "status": "active", "native_calendar_ids": ids},
                        });
                        let response = Response {
                            id: request.id,
                            outcome: Ok(reply),
                        };
                        writer
                            .write_line(response.to_line().unwrap())
                            .await
                            .unwrap();
                        break;
                    }
                }
            });
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("fake agent listening");
    let configure = |spec: &str| {
        integrations_stdin(
            tmp.path(),
            &["setup", "system-calendar", "--spec-stdin"],
            spec,
        )
    };
    // Malformed selections are refused before the agent is asked.
    for spec in [
        r#"{}"#,
        r#"{"calendar_ids":[" "]}"#,
        r#"{"calendar_ids":["cal-b"],"targets":[]}"#,
    ] {
        let (ok, value) = configure(spec);
        assert!(!ok, "{spec}: {value}");
        assert_eq!(value["error"]["code"], "invalid_input", "{spec}: {value}");
    }
    let selection = serde_json::json!({"calendar_ids": [address, "cal-b", address]}).to_string();
    let (ok, value) = configure(&selection);
    assert!(ok, "{value}");
    assert_eq!(
        value["state"]["native_calendar_ids"],
        serde_json::json!(expected[0])
    );
    let (ok, value) = configure(r#"{"calendar_ids":[]}"#);
    assert!(ok, "{value}");
    assert_eq!(value["state"]["native_calendar_ids"], serde_json::json!([]));
    agent.join().unwrap();
    // Other integrations refuse the native spec before reading it.
    let (ok, value) = integrations_stdin(
        tmp.path(),
        &["setup", "google", "--spec-stdin"],
        r#"{"calendar_ids":[]}"#,
    );
    assert!(!ok, "{value}");
    assert_eq!(value["error"]["code"], "invalid_input", "{value}");
}

#[test]
fn microsoft_selection_and_removal_read_typed_targets_from_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    let handle = "0123456789abcdef0123456789abcdef";
    let account = [
        "--account",
        handle,
        "--generation",
        "1",
        "--selection-generation",
        "1",
        "--spec-stdin",
    ];
    let run = |command: &str, spec: &str| {
        let mut args = vec![command, "microsoft-graph"];
        args.extend(account);
        let (ok, value) = integrations_stdin(tmp.path(), &args, spec);
        assert!(!ok, "{command} {spec}: {value}");
        value["error"]["code"].clone()
    };
    assert_eq!(
        run(
            "select-calendars",
            r#"{"targets":[{"kind":"delegated","mailbox":"","calendar_id":null}]}"#
        ),
        "invalid_calendar_target"
    );
    assert_eq!(
        run("select-calendars", r#"{"calendar_ids":["x"]}"#),
        "invalid_input"
    );
    assert_eq!(
        run(
            "select-calendars",
            r#"{"targets":[{"kind":"own","calendar_id":"synthetic"}]}"#
        ),
        "account_not_found"
    );
    assert_eq!(
        run(
            "remove-calendar",
            r#"{"target":{"kind":"delegated","mailbox":"","calendar_id":null}}"#
        ),
        "invalid_calendar_target"
    );
    assert_eq!(
        run(
            "remove-calendar",
            r#"{"target":{"kind":"own","calendar_id":"synthetic"}}"#
        ),
        "account_not_found"
    );
}

#[test]
fn sign_in_attempts_are_cancelled_durably_and_report_terminal_results() {
    use std::sync::Arc;
    let mut f = Fixture::new();
    let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
    f.deps.browser = browser.clone();
    let refused = |args: &[&str]| integration_error(&f, args);
    // Cancelled before it started: that ID can never sign in.
    let cancelled = f.json(&[
        "integrations",
        "cancel-login",
        "google",
        "--attempt",
        "synthetic-cancelled",
    ]);
    assert_eq!(cancelled["integration"], "google");
    assert_eq!(cancelled["attempt"], "synthetic-cancelled");
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(
        refused(&["login", "google", "--attempt", "synthetic-cancelled"])["code"],
        "login_cancelled"
    );
    assert_eq!(
        f.json(&[
            "integrations",
            "login-attempt",
            "google",
            "--attempt",
            "synthetic-cancelled"
        ])["status"],
        "cancelled"
    );
    // A failed sign-in keeps its sanitized terminal result; its ID is spent.
    assert_eq!(
        refused(&["login", "google", "--attempt", "synthetic-failed"])["code"],
        "not_configured"
    );
    let failed = f.json(&[
        "integrations",
        "login-attempt",
        "google",
        "--attempt",
        "synthetic-failed",
    ]);
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["code"], "not_configured");
    // Cancelling after the end returns that end, unchanged.
    assert_eq!(
        f.json(&[
            "integrations",
            "cancel-login",
            "google",
            "--attempt",
            "synthetic-failed"
        ])["status"],
        "failed"
    );
    assert_eq!(
        refused(&["login", "google", "--attempt", "synthetic-failed"])["code"],
        "login_attempt_used"
    );
    assert_eq!(
        f.json(&[
            "integrations",
            "login-attempt",
            "microsoft-graph",
            "--attempt",
            "synthetic-unknown"
        ])["status"],
        "not_found"
    );
    // Native calendars connect through macOS permission: no sign-in attempt.
    assert_eq!(
        refused(&["login", "system-calendar", "--attempt", "synthetic-native"])["code"],
        "invalid_input"
    );
    assert_eq!(
        refused(&[
            "cancel-login",
            "system-calendar",
            "--attempt",
            "synthetic-native"
        ])["code"],
        "login_unsupported"
    );
    assert_eq!(
        refused(&["cancel-login", "google", "--attempt", "not valid!"])["code"],
        "invalid_input"
    );
    assert!(browser.opened.lock().unwrap().is_empty());
    assert_eq!(
        f.json(&["integrations", "status", "google"])["state"]["status"],
        "signed_out"
    );
}

#[test]
fn a_malformed_integration_table_disables_only_that_integration() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.data_dir()).unwrap();
    std::fs::write(
        Config::path(&f.data_dir()),
        "[integration.google]\nclient_id = 123\n\n\
         [integration.integration]\nclient_id = 456\n\n\
         [integration.microsoft-graph]\nclient_id = \"synthetic-client\"\n",
    )
    .unwrap();
    let all = f.json(&["integrations", "status"]);
    let statuses = all["integrations"].as_array().unwrap();
    let of = |id: &str| {
        statuses
            .iter()
            .find(|s| s["integration"] == id)
            .unwrap()
            .clone()
    };
    let google = of("google");
    assert_eq!(google["configured"], false);
    assert!(
        google["config_error"]
            .as_str()
            .is_some_and(|m| m.contains("integration.google")),
        "{google}"
    );
    let graph = of("microsoft-graph");
    assert_eq!(graph["configured"], true);
    assert!(graph.get("config_error").is_none(), "{graph}");
    assert!(
        of("system-calendar")["helper_error"]["code"].is_string(),
        "{all}"
    );
    assert_eq!(
        f.json(&["integrations", "accounts", "microsoft-graph"]),
        serde_json::json!([])
    );
    let (code, out, _) = f.run(&["--json", "integrations", "login", "google"]);
    assert_ne!(code, 0);
    let error = &serde_json::from_str::<Value>(&out).unwrap()["error"];
    assert_eq!(error["code"], "not_configured");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("integration.google")),
        "{error}"
    );
}

#[test]
fn explicit_import_title_is_user_authored() {
    let f = Fixture::new();
    let wav = f.wav("title.wav");
    let result = f.json(&[
        "import",
        wav.to_str().unwrap(),
        "--title",
        "Synthetic user title",
    ]);
    let meeting = f
        .library()
        .load_meeting(&MeetingId::parse(result["meeting_id"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(
        meeting.title_source,
        Some(broscribe_core::schema::TitleSource::User)
    );
}

#[test]
fn setup_voice_session_changed_during_inference_commits_nothing() {
    let f = Fixture::new();
    f.set_session(Some("capturing"));
    let lib = Library::open(f.lib()).unwrap();
    let library = f.lib();
    let root = f.tmp.path().join("root");
    let wav = f.passage_wav("racing-voice.wav", 200.0);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let child = std::thread::spawn(move || {
        let mut child = Fixture::new();
        child.deps.paths = Box::new(FakePaths::new(root));
        child.deps.models = Box::new(PausedEmbedderProvider {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        let args = vec![
            "broscribe".into(),
            "--json".into(),
            "--library".into(),
            library.into_os_string(),
            "setup".into(),
            "voice".into(),
            "--from-file".into(),
            wav.into_os_string(),
            "--name".into(),
            "Robin Synthetic".into(),
            "--session".into(),
            "capturing".into(),
        ];
        let mut out = Vec::new();
        let code = run(args, &child.deps, &mut out, &mut Vec::new());
        (code, serde_json::from_slice::<Value>(&out).unwrap())
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    lib.write(|_| {
        let mut config = Config::load(&f.data_dir())?;
        config.setup.voice_session = None;
        config.save(&f.data_dir())
    })
    .unwrap();
    release_tx.send(()).unwrap();
    let (code, result) = child.join().unwrap();
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["committed"], false);
    assert!(lib.self_person().unwrap().is_none());
}

#[test]
fn enrollment_applies_expired_retention_immediately_after_commit() {
    let f = Fixture::new();
    let mut config = Config::load(&f.data_dir()).unwrap();
    config.retention = broscribe_core::config::Retention::DeleteAfterDays { days: 0 };
    config.save(&f.data_dir()).unwrap();
    let wav = f.passage_wav("expired-enrollment.wav", 200.0);
    let result = f.json(&[
        "setup",
        "voice",
        "--from-file",
        wav.to_str().unwrap(),
        "--name",
        "Robin Synthetic",
        "--keep-as-enrollment",
    ]);
    assert_eq!(result["committed"], true);
    assert!(result["enrollment_file"].is_null(), "{result}");
    let lib = f.library();
    let me = lib.self_person().unwrap().unwrap();
    assert!(
        std::fs::read_dir(lib.person_dir(&me.id).join("enrollment"))
            .map(|entries| entries.count() == 0)
            .unwrap_or(true)
    );
    assert!(!lib.load_voiceprints(&me.id).unwrap().embeddings.is_empty());
}

#[test]
fn reimport_adds_new_participants_once_to_the_existing_meeting() {
    let f = Fixture::new();
    let wav = f.wav("again.wav");
    let first = f.json(&[
        "import",
        wav.to_str().unwrap(),
        "--participant",
        "Ana Example",
    ]);
    let id = first["meeting_id"].as_str().unwrap().to_owned();
    let again = f.json(&[
        "import",
        wav.to_str().unwrap(),
        "--participant",
        "ana example",
        "--participant",
        "Bo Test <bo@example.com>",
        "--participant",
        "<BO@example.com>",
    ]);
    assert_eq!(again["already_exists"], true, "{again}");
    assert_eq!(again["meeting_id"], id.as_str());
    let m = f
        .library()
        .load_meeting(&MeetingId::parse(&id).unwrap())
        .unwrap();
    let names: Vec<_> = m
        .participants
        .iter()
        .map(|p| (p.name.as_deref(), p.email.as_deref()))
        .collect();
    assert_eq!(
        names,
        [
            (Some("Ana Example"), None),
            (Some("Bo Test"), Some("bo@example.com")),
        ]
    );
}

#[test]
fn keyword_search_ignores_an_invalid_text_embedding_model() {
    let f = Fixture::new();
    import_one(&f, "invalid-embedding.wav");
    let mut config = Config::load(&f.data_dir()).unwrap();
    // A registry model of another role: building the text model fails.
    config.profile.text_embedding = config.profile.asr.clone();
    config.save(&f.data_dir()).unwrap();
    let result = f.json(&["search", "pricing", "--mode", "keyword"]);
    assert_eq!(result["mode"], "keyword");
    assert!(
        !result["results"].as_array().unwrap().is_empty(),
        "{result}"
    );
    // Ranking by meaning does need the model: the error names it.
    let (code, out, _) = f.run(&["--json", "search", "pricing", "--mode", "semantic"]);
    assert_ne!(code, 0, "{out}");
}

#[test]
fn queue_discard_setup_removes_only_setup_imports_of_ended_or_named_sessions() {
    let f = Fixture::new();
    // A library with a queue: one ordinary import first.
    import_one(&f, "ordinary-first.wav");
    let lib = f.library();
    let queue = Queue::open(lib.root()).unwrap();
    let data = f.data_dir();
    f.set_session(Some("killed"));
    let enqueue = |name: &str, session: Option<&str>, handling: &str| {
        let wav = f.wav(name);
        let input = serde_json::json!({
            "path": wav,
            "sha256": name,
            "handling": handling,
            "setup_session": session.map(|s| (data.clone(), s)),
        });
        let id = lib
            .write(|tx| queue.enqueue(tx, "import", name, input))
            .unwrap();
        // A killed child left its staged copy behind.
        let staged = queue.job_dir(&id).join("audio.wav");
        std::fs::copy(&wav, &staged).unwrap();
        lib.write(|tx| queue.record_owned_file(tx, &id, &staged))
            .unwrap();
        id
    };
    let killed = enqueue("killed.wav", Some("killed"), "copy");
    let ended = enqueue("ended.wav", Some("ended"), "copy");
    let moved = enqueue("moved.wav", Some("killed"), "move");
    let ordinary = enqueue("ordinary.wav", None, "copy");

    // The killed child's session (still current in the config).
    let out = f.json(&["queue", "discard-setup", "--session", "killed"]);
    assert_eq!(out["discarded"], serde_json::json!([killed.to_string()]));
    assert!(!queue.job_dir(&killed).exists());
    assert!(queue.job_dir(&ended).join("audio.wav").is_file());

    // Startup recovery: every import whose session ended.
    let out = f.json(&["queue", "discard-setup"]);
    assert_eq!(out["discarded"], serde_json::json!([ended.to_string()]));
    assert_eq!(out["unchecked"], serde_json::json!([]), "{out}");
    assert!(!queue.job_dir(&ended).exists());
    // Never a move (its staged file is the user's original) or an ordinary import.
    assert!(queue.job_dir(&moved).join("audio.wav").is_file());
    assert!(queue.job_dir(&ordinary).join("audio.wav").is_file());
}

/// The JSON row of provider `id` in `providers list`.
fn provider_row(f: &Fixture, id: &str) -> Value {
    let list = f.json(&["providers", "list"]);
    list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("{id} missing: {list}"))
        .clone()
}

#[test]
fn providers_list_shows_consent_text_and_key_presence_only() {
    let f = Fixture::new();
    let reg = broscribe_models::llm::ProviderRegistry::builtin().unwrap();
    for id in ["claude-cli", "openai-http", "openai-embeddings"] {
        let row = provider_row(&f, id);
        assert_eq!(
            row["consent_text"],
            reg.get(id).unwrap().consent_text(),
            "{row}"
        );
    }
    assert_eq!(provider_row(&f, "claude-cli")["has_key"], Value::Null);
    assert_eq!(provider_row(&f, "openai-http")["has_key"], false);

    // An invented key: the list says that it exists, never what it is.
    f.deps
        .secrets
        .set("provider/openai-http/api_key", "sk-synthetic-list")
        .unwrap();
    assert_eq!(provider_row(&f, "openai-http")["has_key"], true);
    let (code, out, err) = f.run(&["providers", "list"]);
    assert_eq!(code, 0, "{err}");
    let (_, json_out, _) = f.run(&["--json", "providers", "list"]);
    assert!(!out.contains("sk-synthetic") && !json_out.contains("sk-synthetic"));

    // Enabling goes through the locked config edit and shows in the list.
    f.json(&["providers", "enable", "claude-cli", "--accept"]);
    assert_eq!(provider_row(&f, "claude-cli")["enabled"], true);
    f.json(&["providers", "disable", "claude-cli"]);
    assert_eq!(provider_row(&f, "claude-cli")["enabled"], false);
}

#[cfg(unix)]
#[test]
fn providers_list_asks_the_installed_agent_clis_at_once() {
    use std::os::unix::fs::PermissionsExt;

    let mut f = Fixture::new();
    let bin = f.tmp.path().join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    // Each fake CLI tells its version only once the other one has started too.
    for (name, other) in [("claude", "codex"), ("codex", "claude")] {
        let cli = bin.join(name);
        let started = |name: &str| f.tmp.path().join(format!("started-{name}"));
        std::fs::write(
            &cli,
            format!(
                "#!/bin/sh\n: > '{}'\nn=0\nwhile [ ! -e '{}' ]; do\n\
                 n=$((n+1)); [ $n -gt 100 ] && exit 1; /bin/sleep 0.1\ndone\necho 'fake 1.0'\n",
                started(name).display(),
                started(other).display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    f.deps.agents.search = broscribe_models::llm::SearchPaths::new(vec![bin]);

    let v = f.json(&["providers", "list"]);
    let rows = v["providers"].as_array().unwrap();
    let registry = broscribe_models::llm::ProviderRegistry::builtin().unwrap();
    assert!(
        rows.iter()
            .map(|row| row["id"].as_str().unwrap())
            .eq(registry.providers.iter().map(|entry| entry.id.as_str())),
        "the list keeps the registry's order"
    );
    for row in rows {
        let id = row["id"].as_str().unwrap();
        let version = ["claude-cli", "codex-cli"]
            .contains(&id)
            .then_some("fake 1.0");
        assert_eq!(row["detection"]["version"].as_str(), version, "{row}");
    }
}

#[test]
fn providers_delete_key_is_idempotent_and_set_key_refuses_agent_clis() {
    let f = Fixture::new();
    let account = "provider/openai-embeddings/api_key";
    f.deps.secrets.set(account, "sk-synthetic-delete").unwrap();
    let v = f.json(&["providers", "delete-key", "openai-embeddings"]);
    assert_eq!(
        v,
        serde_json::json!({ "provider": "openai-embeddings", "deleted": true })
    );
    assert_eq!(f.deps.secrets.get(account).unwrap(), None);
    let v = f.json(&["providers", "delete-key", "openai-embeddings"]);
    assert_eq!(v["deleted"], false);

    // Agent CLIs sign in on their own: no key is read or stored for them.
    for cmd in ["set-key", "delete-key"] {
        let (code, out, _) = f.run(&["--json", "providers", cmd, "claude-cli"]);
        assert_eq!(code, 1, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], "invalid_input", "{out}");
    }
    let (code, out, _) = f.run(&["--json", "providers", "set-key", "no-such-provider"]);
    assert_eq!(code, 1, "{out}");
    assert!(
        f.deps
            .secrets
            .get("provider/claude-cli/api_key")
            .unwrap()
            .is_none()
    );
}

#[test]
fn models_use_text_embedding_accepts_models_and_embedding_providers() {
    let f = Fixture::new();
    let v = f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
    assert_eq!(v["role"], "text_embedding");
    assert_eq!(v["changed"], true);
    assert_eq!(v["kind"], "provider");
    assert_eq!(v["enabled"], false);
    let config = Config::load(&f.data_dir()).unwrap();
    assert_eq!(config.profile.text_embedding, "openai-embeddings");

    let v = f.json(&["models", "use", "text-embedding", "multilingual-e5-small"]);
    assert_eq!(v["kind"], "model");
    assert_eq!(v["previous"], "openai-embeddings");
    let config = Config::load(&f.data_dir()).unwrap();
    assert_eq!(config.profile.text_embedding, "multilingual-e5-small");

    // An LLM provider, a model of another role and an unknown ID are refused.
    for id in ["openai-http", "nemo-titanet-large", "no-such-model"] {
        let (code, out, _) = f.run(&["--json", "models", "use", "text_embedding", id]);
        assert_eq!(code, 1, "{id}: {out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], "invalid_input", "{id}: {out}");
    }
    let config = Config::load(&f.data_dir()).unwrap();
    assert_eq!(config.profile.text_embedding, "multilingual-e5-small");
}

#[test]
fn import_enrich_is_refused_before_importing_without_a_consented_provider() {
    let f = Fixture::new();
    let file = f.wav("enrich-refused.wav");
    let folder = file.parent().unwrap().to_path_buf();
    for path in [&file, &folder] {
        let (code, out, _) = f.run(&["--json", "import", path.to_str().unwrap(), "--enrich"]);
        assert_eq!(code, 1, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], "invalid_input", "{out}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no LLM provider is enabled with consent"),
            "{out}"
        );
    }
    // Nothing was imported: the library was not even created.
    assert!(!f.lib().exists());
}

/// `models.toml` can change between the question and the pull: another
/// licence, also one that needs no question, or another system.
#[test]
fn a_pull_refuses_a_model_that_is_not_the_accepted_one() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.data_dir()).unwrap();
    for (accepted, verified, system, code) in [
        ("Old terms", false, std::env::consts::OS, "models_changed"),
        ("Old terms", true, std::env::consts::OS, "models_changed"),
        ("New terms", false, "another-system", "unsupported"),
        // This one is asked for, and nobody answers there.
        ("New terms", false, std::env::consts::OS, "io"),
    ] {
        std::fs::write(
            f.data_dir().join("models.toml"),
            format!(
                "[[model]]\nid = \"acorn\"\nroles = [\"asr\"]\nruntime = \"onnx\"\n\
                 languages = [\"*\"]\nlicense = \"New terms\"\nlicense_verified = {verified}\n\
                 platforms = [\"{system}\"]\naccepts_hotwords = false\n[[model.files]]\n\
                 url = \"http://127.0.0.1:9/a.onnx\"\nsha256 = \"{}\"\nbytes = 1\n\
                 archive = false\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        let license = format!("--expect-license={accepted}");
        let pull = [
            "models",
            "pull",
            "acorn",
            "--allow-unverified-license",
            &license,
        ];
        let (_, v) = json_fail(&f, &pull);
        assert_eq!(v["error"]["code"], code, "{accepted}, {verified}: {v}");
    }
}

fn set_auto_enrich(f: &Fixture, auto: broscribe_core::config::AutoEnrich) -> Config {
    use broscribe_core::config::ProviderConfig;

    let dir = f.data_dir();
    let mut c = Config::load(&dir).unwrap();
    c.auto_enrich = auto;
    c.providers.insert(
        "openai-http".into(),
        ProviderConfig {
            enabled: true,
            consented_at: Some(broscribe_core::schema::now()),
            model: Some("synthetic-model".into()),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            ..Default::default()
        },
    );
    c.save(&dir).unwrap();
    c
}

/// PL10: the enrichment asked for while importing (`--enrich`) is queued as
/// requested, never `auto` (the worker's `auto_enrich` check cannot drop
/// it); the one `auto_enrich = new` gives a plain import is automatic.
#[test]
fn import_enrich_queues_requested_passes_and_auto_enrich_automatic_ones() {
    use broscribe_core::config::AutoEnrich;
    use broscribe_core::queue::JobId;
    use broscribe_pipeline::enrich::ENRICH_KIND;
    let f = Fixture::new();
    // The `auto` flag of the one enrichment job an import queued.
    let auto_of = |v: &Value| {
        let queued = v["enrichment"]["queued"]
            .as_array()
            .unwrap_or_else(|| panic!("{v}"));
        assert_eq!(queued.len(), 1, "{v}");
        let job = Queue::open(f.lib())
            .unwrap()
            .get(&JobId::parse(queued[0].as_str().unwrap()).unwrap())
            .unwrap();
        assert_eq!(job.kind, ENRICH_KIND);
        job.input.get("auto").cloned()
    };

    set_auto_enrich(&f, AutoEnrich::Off);
    let requested = f.wav("requested.wav");
    let v = f.json(&["import", requested.to_str().unwrap(), "--enrich"]);
    assert_eq!(auto_of(&v), None, "{v}");

    set_auto_enrich(&f, AutoEnrich::New);
    let automatic = f.tmp.path().join("in").join("automatic.wav");
    let mut audio = conversation();
    audio.extend(silence(1.0));
    write_wav(&automatic, &audio);
    let v = f.json(&["import", automatic.to_str().unwrap()]);
    assert_eq!(auto_of(&v), Some(Value::Bool(true)), "{v}");

    let speech = f.tmp.path().join("other");
    std::fs::create_dir(&speech).unwrap();
    audio.extend(silence(1.0));
    write_wav(&speech.join("example.wav"), &audio);
    let v = f.json(&["import", "--kind", "other-audio", speech.to_str().unwrap()]);
    assert_eq!(v["imported"][0]["import_kind"], "other_audio", "{v}");
    assert_eq!(v["imported"][0]["speakers"], 0);
    audio.extend(silence(1.0));
    let file = speech.join("another.wav");
    write_wav(&file, &audio);
    let v = f.json(&["import", "--no-diarize", file.to_str().unwrap()]);
    assert_eq!(v["import_kind"], "other_audio", "{v}");
    assert!(v["enrichment"].is_null());
    let summary = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert_eq!(summary["meetings"], 2, "{summary}");
    assert_eq!(
        Queue::open(f.lib())
            .unwrap()
            .list(ENRICH_KIND)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn import_enrich_refuses_a_transcript_changed_before_summary_reservation() {
    let f = Fixture::new();
    let (llm_port, requests) = observe_requests();
    enable_http(&f, "openai-http", llm_port);
    let lib_path = f.lib();
    let (search_port, search) = serve_once_with(
        serde_json::json!({"data":[{"index":0,"embedding":[1.0,0.0]}]}).to_string(),
        move || {
            // Search starts after import publication and before the summary
            // job is reserved. Publish a different revision in that gap.
            let lib = Library::open(&lib_path).unwrap();
            let ids = lib.list_meeting_ids().unwrap();
            assert_eq!(ids.len(), 1);
            broscribe_core::ops::with_index(&lib, |tx, index| {
                let mut meeting = tx.load_meeting(&ids[0])?;
                meeting.segments[0].text = "A later synthetic transcript.".into();
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        },
    );
    enable_http(&f, "openai-embeddings", search_port);
    let source = f.wav("superseded-import.wav");
    let result = f.json(&["import", source.to_str().unwrap(), "--enrich"]);
    assert_eq!(
        result["enrichment"]["queued"],
        serde_json::json!([]),
        "{result}"
    );
    assert_eq!(
        result["enrichment"]["failed"][0]["code"], "consent_required",
        "{result}"
    );
    assert!(
        Queue::open(f.lib())
            .unwrap()
            .list(broscribe_core::queue::ENRICH_KIND)
            .unwrap()
            .is_empty()
    );
    assert!(search.join().unwrap().contains("/embeddings"));
    let _ = f.json(&["queue", "work"]);
    assert_eq!(
        requests(),
        0,
        "a later transcript must receive no LLM requests"
    );
}

#[test]
fn a_manifest_date_makes_the_summary_stale_and_enrich_queues_it_once() {
    let f = Fixture::new();
    let wav = f.wav("undated.wav");
    let id = f.json(&["import", wav.to_str().unwrap()])["meeting_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let summarise = || {
        broscribe_core::ops::with_index(&f.library(), |tx, index| {
            let mut m = tx.load_meeting(&MeetingId::parse(&id).unwrap())?;
            m.enrichment = Some(
                serde_json::from_value(serde_json::json!({
                    "provider": "synthetic", "created_at": broscribe_core::schema::now(),
                    "revision": broscribe_core::index::meeting_window_revision(&m),
                    "summary": "Synthetic summary."
                }))
                .unwrap(),
            );
            tx.save_meeting(&m)?;
            index.upsert_meeting(tx, &m)
        })
        .unwrap();
    };
    let stale = || f.json(&["show", &id])["enrichment"]["stale"].clone();
    summarise();
    assert_eq!(stale(), false);
    enable_http(&f, "openai-http", 9);
    let manifest = f.tmp.path().join("dated.json");
    let import = |start: &str| {
        let content = serde_json::json!({
            "format": "broscribe-import-manifest", "version": 1,
            "meetings": [{"audio_path": wav, "started_at": start}],
        });
        std::fs::write(&manifest, content.to_string()).unwrap();
        let args = [
            "import",
            "--manifest",
            manifest.to_str().unwrap(),
            "--enrich",
        ];
        f.json(&args)["enrichment"]["queued"]
            .as_array()
            .unwrap()
            .len()
    };
    let tuesday = "2026-11-24T22:30:00-03:00";
    assert_eq!((import(tuesday), stale()), (1, serde_json::json!(true)));
    // Bare `--all` defaults to missing-only; `--include-outdated` picks up the stale summary.
    let missing_only = f.json(&["enrich", "--all"]);
    assert_eq!(missing_only["enriched"].as_array().unwrap().len(), 0);
    let (_, refused) = json_fail(&f, &["enrich", "--all", "--include-outdated"]);
    assert!(
        refused
            .to_string()
            .contains("send the dates and transcripts of 1 meeting(s)"),
        "{refused}"
    );
    // The same date again changes nothing for a summary written with it.
    summarise();
    assert_eq!((import(tuesday), stale()), (0, serde_json::json!(false)));
    // Only the offset is corrected: the same instant, but a Wednesday.
    let wednesday = "2026-11-25T02:30:00+01:00";
    assert_eq!((import(wednesday), stale()), (1, serde_json::json!(true)));
    assert_eq!(f.json(&["show", &id])["started_at"], wednesday);
    summarise();
    assert_eq!((import(wednesday), stale()), (0, serde_json::json!(false)));
}

#[test]
fn import_enrich_reports_busy_meetings_without_hiding_queued_work() {
    use broscribe_core::config::AutoEnrich;
    use broscribe_core::queue::{ENRICH_KIND, JobId, JobState};
    let f = Fixture::new();
    let mut config = set_auto_enrich(&f, AutoEnrich::New);
    let first = f.wav("first.wav");
    let first_import = f.json(&["import", first.to_str().unwrap()]);
    let second = f.tmp.path().join("in").join("second.wav");
    let mut audio = conversation();
    audio.extend(silence(1.0));
    write_wav(&second, &audio);
    let second_import = f.json(&["import", second.to_str().unwrap()]);
    let first_job =
        JobId::parse(first_import["enrichment"]["queued"][0].as_str().unwrap()).unwrap();
    let second_job =
        JobId::parse(second_import["enrichment"]["queued"][0].as_str().unwrap()).unwrap();
    let lib = f.library();
    let queue = Queue::open(f.lib()).unwrap();
    let lease = queue
        .claim(&lib, &second_job, f.deps.process.as_ref())
        .unwrap()
        .expect("the automatic enrichment is claimable");
    let claimed = lease.claimed_job().input.clone();
    assert_eq!(claimed["auto"], true);
    config.auto_enrich = AutoEnrich::Off;
    config.save(&f.data_dir()).unwrap();
    let manifest = f.tmp.path().join("enrich.json");
    std::fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "format": "broscribe-import-manifest", "version": 1,
            "meetings": [{"audio_path": first}, {"audio_path": second}],
        }))
        .unwrap(),
    )
    .unwrap();
    let result = f.json(&[
        "import",
        "--manifest",
        manifest.to_str().unwrap(),
        "--enrich",
    ]);
    assert_eq!(
        result["enrichment"]["queued"],
        serde_json::json!([first_job])
    );
    assert_eq!(
        result["enrichment"]["failed"][0]["meeting_id"],
        second_import["meeting_id"]
    );
    assert_eq!(result["enrichment"]["failed"][0]["code"], "library_busy");
    assert_eq!(result["enrichment"]["failed"].as_array().unwrap().len(), 1);
    let promoted = queue.get(&first_job).unwrap();
    assert_eq!(promoted.kind, ENRICH_KIND);
    assert_ne!(promoted.input["auto"], true);
    let running = queue.get(&second_job).unwrap();
    assert_eq!(running.state, JobState::Running);
    assert_eq!(running.input, claimed);
    lease.release(&lib).unwrap();
}

#[test]
fn global_library_flag_after_tag_values_is_not_a_tag() {
    let f = Fixture::new();
    let id = import_one(&f, "talk.wav");
    let lib = f.lib();
    for flag in [
        vec![OsString::from("--library"), lib.clone().into()],
        vec![format!("--library={}", lib.display()).into()],
    ] {
        let mut argv: Vec<OsString> = ["broscribe", "--json", "tag", &id, "+kept"]
            .iter()
            .map(OsString::from)
            .collect();
        argv.extend(flag);
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(argv, &f.deps, &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{out}{}", String::from_utf8_lossy(&err));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["tags"], serde_json::json!(["kept"]), "{v}");
    }
}

#[test]
fn setup_keeps_config_written_by_another_process_meanwhile() {
    let f = Fixture::new();
    Library::open(f.lib()).unwrap();
    let library = f.lib();
    let root = f.tmp.path().join("root");
    // The lock holds `setup` between loading its config and naming Me.
    let guard = LibraryLock::acquire(&f.lib(), Duration::ZERO).unwrap();
    let child = std::thread::spawn(move || {
        let mut child = Fixture::new();
        child.deps.paths = Box::new(FakePaths::new(root));
        let args = [
            "broscribe",
            "--json",
            "--library",
            library.to_str().unwrap(),
            "setup",
            "--non-interactive",
            "--name",
            "Robin Synthetic",
        ];
        let mut out = Vec::new();
        let code = run(
            args.iter().map(OsString::from).collect(),
            &child.deps,
            &mut out,
            &mut Vec::new(),
        );
        (code, String::from_utf8(out).unwrap())
    });
    wait_for_queued_writer(&f.lib());
    // Another process (the app) stores a setting meanwhile.
    let data = f.data_dir();
    let mut c = Config::load(&data).unwrap();
    c.integration
        .insert("synthetic".into(), toml::Value::Boolean(true));
    c.save(&data).unwrap();
    drop(guard);
    let (code, out) = child.join().unwrap();
    assert_eq!(code, 0, "{out}");
    let c = Config::load(&data).unwrap();
    assert_eq!(c.setup.name.as_deref(), Some("Robin Synthetic"));
    assert!(c.integration.contains_key("synthetic"), "{c:?}");
}

/// Names every other name writer refuses: a right-to-left override, a
/// control character, and one character over the length limit.
fn refused_me_names() -> [String; 3] {
    [
        "Ana\u{202e}elpmaxE".to_owned(),
        "Ana\u{7}Example".to_owned(),
        "a".repeat(201),
    ]
}

#[test]
fn setup_refuses_a_me_name_from_stdin_before_saving_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let words = tmp.path().join("words.txt");
    std::fs::write(&words, "ExampleCorp\n").unwrap();
    let setup = |spec: Value| {
        in_process_stdin(
            tmp.path(),
            &[
                "setup",
                "--non-interactive",
                "--lang",
                "en",
                "--words-file",
                words.to_str().unwrap(),
                "--spec-stdin",
            ],
            &spec.to_string(),
        )
    };
    for name in refused_me_names() {
        let spec = serde_json::json!({ "name": name, "emails": ["robin@example.com"] });
        let (ok, v) = setup(spec);
        assert!(!ok, "{v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    }
    // Neither Me nor the steps saved before it in a run were saved.
    let config = Config::load(&data).unwrap();
    assert_eq!(config.setup.name, None);
    assert!(config.setup.emails.is_empty(), "{config:?}");
    assert!(config.setup.completed_steps.is_empty(), "{config:?}");
    assert!(config.default_language.is_none() && config.hotwords.is_empty());
    let lib = Library::open(tmp.path().join("lib")).unwrap();
    assert!(lib.self_person().unwrap().is_none());
    assert!(
        lib.find_person_by_email("robin@example.com")
            .unwrap()
            .is_none()
    );

    // A valid invented name is saved trimmed, and a later run that gives no
    // name keeps it.
    let spec = serde_json::json!({ "name": "  Robin Example ", "emails": ["robin@example.com"] });
    let (ok, v) = setup(spec);
    assert!(ok, "{v}");
    assert_eq!(v["me"]["name"], "Robin Example", "{v}");
    let (ok, v) = setup(serde_json::json!({ "emails": ["robin@work.example"] }));
    assert!(ok, "{v}");
    let me = lib.self_person().unwrap().unwrap();
    assert_eq!(me.name, "Robin Example");
    assert_eq!(me.emails, ["robin@example.com", "robin@work.example"]);
    let config = Config::load(&data).unwrap();
    assert_eq!(config.setup.name.as_deref(), Some("Robin Example"));
    assert_eq!(config.default_language.as_deref(), Some("en"));
}

#[test]
fn setup_refuses_a_people_file_with_a_refused_name_before_saving_anything() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let contacts = tmp.path().join("people.csv");
    let setup = || {
        let spec = serde_json::json!({
            "name": "Robin Example",
            "people_file": contacts.to_str().unwrap(),
        });
        in_process_stdin(
            tmp.path(),
            &["setup", "--non-interactive", "--lang", "en", "--spec-stdin"],
            &spec.to_string(),
        )
    };
    // The second contact's name is refused: not even the first is seeded.
    for bad in refused_me_names() {
        std::fs::write(
            &contacts,
            format!("Name,Email\nBo Test,bo@example.com\n{bad},cy@example.com\n"),
        )
        .unwrap();
        let (ok, v) = setup();
        assert!(!ok, "{v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    }
    let config = Config::load(&data).unwrap();
    assert_eq!(config.setup.name, None);
    assert!(config.setup.completed_steps.is_empty(), "{config:?}");
    assert!(config.default_language.is_none());
    let lib = Library::open(tmp.path().join("lib")).unwrap();
    assert!(lib.self_person().unwrap().is_none());
    for email in ["bo@example.com", "cy@example.com"] {
        assert!(
            lib.find_person_by_email(email).unwrap().is_none(),
            "{email}"
        );
    }

    // Valid invented contacts are seeded; one without a name goes by its
    // e-mail.
    std::fs::write(
        &contacts,
        "Name,Email\nBo Test,bo@example.com\n ,dee@example.com\n",
    )
    .unwrap();
    let (ok, v) = setup();
    assert!(ok, "{v}");
    assert_eq!(v["people"]["created"], 2, "{v}");
    let bo = lib.find_person_by_email("bo@example.com").unwrap().unwrap();
    assert_eq!(bo.name, "Bo Test");
    let dee = lib
        .find_person_by_email("dee@example.com")
        .unwrap()
        .unwrap();
    assert_eq!(dee.name, "dee@example.com");
    assert_eq!(lib.self_person().unwrap().unwrap().name, "Robin Example");
    let config = Config::load(&data).unwrap();
    assert!(config.setup.completed_steps.iter().any(|s| s == "people"));
}

#[test]
fn setup_voice_refuses_a_me_name_from_stdin_before_saving_anything() {
    let f = Fixture::new();
    let data = f.tmp.path().join("data");
    let voice = |args: &[&str], spec: Value| {
        let mut all = vec!["setup", "voice"];
        all.extend_from_slice(args);
        all.push("--spec-stdin");
        in_process_stdin(f.tmp.path(), &all, &spec.to_string())
    };
    // A name `setup` saved before names were checked is not given to a new
    // Me either.
    let legacy = "Ana\u{202e}elpmaxE";
    let mut config = Config::default();
    config.setup.name = Some(legacy.to_owned());
    config.save(&data).unwrap();
    let specs = refused_me_names()
        .map(|name| serde_json::json!({ "name": name }))
        .into_iter()
        .chain([serde_json::json!({})]);
    let wav = f.passage_wav("p.wav", 200.0);
    for spec in specs {
        let (ok, v) = voice(&["--from-file", wav.to_str().unwrap()], spec.clone());
        assert!(!ok, "{spec}: {v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{spec}: {v}");
    }
    assert!(f.library().self_person().unwrap().is_none());
    let config = Config::load(&data).unwrap();
    assert!(config.setup.completed_steps.is_empty(), "{config:?}");
    assert_eq!(config.setup.name.as_deref(), Some(legacy));

    // A valid invented name names Me (here from a meeting's speaker, by its
    // stored centroid: the process has no installed models).
    let id = import_one(&f, "m.wav");
    let (ok, v) = voice(
        &["--from", &id, "--speaker", "S2"],
        serde_json::json!({ "name": " Robin Example " }),
    );
    assert!(ok, "{v}");
    let me = f.library().self_person().unwrap().unwrap();
    assert_eq!(v["person_id"], me.id.as_str(), "{v}");
    assert_eq!(me.name, "Robin Example");
    let config = Config::load(&data).unwrap();
    assert_eq!(config.setup.name.as_deref(), Some("Robin Example"));
    assert!(config.setup.completed_steps.iter().any(|s| s == "voice"));
}

#[test]
fn setup_profile_switching_the_speaker_model_reembeds_the_library() {
    let f = Fixture::new();
    let mut c = Config::default();
    c.profile.speaker_embedding = "wespeaker-resnet34-lm".into();
    c.save(&f.data_dir()).unwrap();
    let id = MeetingId::parse(&import_one(&f, "talk.wav")).unwrap();
    let models = |f: &Fixture| -> Vec<String> {
        let m = f.library().load_meeting(&id).unwrap();
        m.speakers
            .iter()
            .filter_map(|s| s.centroid.as_ref().map(|c| c.model.clone()))
            .collect()
    };
    let before = models(&f);
    assert!(!before.is_empty());
    assert!(before.iter().all(|m| m == "wespeaker-resnet34-lm"));

    let v = f.json(&["setup", "--non-interactive", "--profile", "default"]);
    assert_eq!(v["reembed"]["model"], "nemo-titanet-large", "{v}");
    assert!(models(&f).iter().all(|m| m == "nemo-titanet-large"));
    assert_eq!(
        Config::load(&f.data_dir())
            .unwrap()
            .profile
            .speaker_embedding,
        "nemo-titanet-large"
    );
}

/// A profile the re-embedding cannot read is reported after the other steps.
#[test]
fn setup_does_its_other_steps_before_reporting_a_bad_profile() {
    let f = Fixture::new();
    let mut c = Config::default();
    c.profile.speaker_embedding = "wespeaker-resnet34-lm".into();
    c.save(&f.data_dir()).unwrap();
    import_one(&f, "talk.wav");
    let id = broscribe_core::PersonId::parse("p-00000a").unwrap();
    let profile = f.library().person_dir(&id);
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("person.md"), "---\nnot: [valid\n").unwrap();
    let args = [
        "--json",
        "setup",
        "--non-interactive",
        "--profile",
        "default",
        "--name",
        "Robin Example",
    ];
    let (code, out, err) = f.run(&args);
    assert_eq!(code, 1, "{out}{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["error"]["code"], "io", "{v}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(message.contains("did its other steps"), "{v}");
    let me = f.library().self_person().unwrap().unwrap();
    assert_eq!(me.name, "Robin Example");
}

/// Loads a speaker-embedding model only once it is installed in `data_dir`,
/// as the real provider does.
struct InstalledOnlyProvider {
    data_dir: PathBuf,
}
impl broscribe_models::ModelProvider for InstalledOnlyProvider {
    fn load(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        broscribe_models::ModelProvider::load(&FakeModelProvider::default(), profile)
    }
    fake_speech_loaders!();
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        if !broscribe_models::ModelStore::new(&self.data_dir).is_installed(model) {
            return Err(broscribe_core::Error::ModelMissing(model.into()));
        }
        broscribe_models::ModelProvider::load_embedder(&FakeModelProvider::default(), model)
    }
}

/// Serves `body` over plain HTTP on a local port for every request.
fn serve_forever(body: &'static [u8]) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body);
        }
    });
    port
}

#[test]
fn setup_pull_models_downloads_before_loading_the_new_embedder() {
    const BODY: &[u8] = b"synthetic model bytes";
    let mut f = Fixture::new();
    let data = f.data_dir();
    f.deps.models = Box::new(InstalledOnlyProvider {
        data_dir: data.clone(),
    });
    let mut c = Config::default();
    c.profile.speaker_embedding = "wespeaker-resnet34-lm".into();
    c.save(&data).unwrap();
    // The default profile's models, plus the multilingual profile's Whisper
    // (no live role; it declares Parakeet as its live model), served as
    // tiny synthetic files.
    let port = serve_forever(BODY);
    let profile = broscribe_core::config::Profile::default();
    let models = [
        (profile.vad.as_str(), "\"vad\"", "onnx", ""),
        (profile.asr.as_str(), "\"asr\", \"live\"", "onnx", ""),
        (profile.diarization.as_str(), "\"diarization\"", "onnx", ""),
        (
            profile.speaker_embedding.as_str(),
            "\"speaker_embedding\"",
            "onnx",
            "",
        ),
        (
            "whisper-large-v3-turbo",
            "\"asr\"",
            "whisper",
            "live_model = \"parakeet-tdt-0.6b-v3\"\n",
        ),
    ];
    let mut registry = String::new();
    for (id, roles, runtime, extra) in models {
        registry.push_str(&format!(
            "[[model]]\nid = \"{id}\"\nroles = [{roles}]\nruntime = \"{runtime}\"\n\
             languages = [\"*\"]\nlicense = \"MIT\"\nlicense_verified = true\n\
             accepts_hotwords = false\n{extra}\n[[model.files]]\n\
             url = \"http://127.0.0.1:{port}/{id}.onnx\"\nsha256 = \"{}\"\nbytes = {}\n\
             archive = false\n\n",
            broscribe_core::schema::sha256_hex(BODY),
            BODY.len()
        ));
    }
    std::fs::write(
        data.join(broscribe_models::registry::USER_REGISTRY_FILE),
        registry,
    )
    .unwrap();
    let speaker = |f: &Fixture| {
        Config::load(&f.data_dir())
            .unwrap()
            .profile
            .speaker_embedding
    };

    // Without the download the new embedder cannot load: nothing is saved.
    let (code, out, err) = f.run(&[
        "--json",
        "setup",
        "--non-interactive",
        "--profile",
        "default",
    ]);
    assert_ne!(code, 0, "{out}{err}");
    assert!(out.contains("model_missing"), "{out}{err}");
    assert_eq!(speaker(&f), "wespeaker-resnet34-lm");

    // A refused word stops the setup before the download: every model is
    // still to install below.
    let words = f.tmp.path().join("words.txt");
    std::fs::write(&words, "Acorn Labs\nAcorn\trelease\n").unwrap();
    let (code, out, err) = f.run(&[
        "--json",
        "setup",
        "--non-interactive",
        "--profile",
        "default",
        "--pull-models",
        "--words-file",
        words.to_str().unwrap(),
    ]);
    assert_ne!(code, 0, "{out}{err}");
    assert!(out.contains("invalid_input"), "{out}{err}");

    let v = f.json(&[
        "setup",
        "--non-interactive",
        "--profile",
        "default",
        "--pull-models",
    ]);
    let pulled = v["models"].as_array().unwrap();
    assert_eq!(pulled.len(), 4, "{v}");
    assert!(pulled.iter().all(|m| m["outcome"] == "installed"), "{v}");
    assert!(
        v["completed_steps"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("models")),
        "{v}"
    );
    // The ASR model is the live model too: listed once, with both roles.
    assert_eq!(pulled[1]["id"], profile.asr.as_str(), "{v}");
    assert_eq!(
        pulled[1]["roles"],
        serde_json::json!(["asr", "live"]),
        "{v}"
    );
    assert_eq!(speaker(&f), profile.speaker_embedding);

    // PL02: a profile whose ASR model has no live role installs the live
    // model it declares, never another one already installed.
    let v = f.json(&[
        "setup",
        "--non-interactive",
        "--profile",
        "multilingual",
        "--pull-models",
    ]);
    let pulled: Vec<(&str, &str)> = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["id"].as_str().unwrap(), m["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(
        pulled,
        [
            (profile.vad.as_str(), "already_installed"),
            ("whisper-large-v3-turbo", "installed"),
            (profile.asr.as_str(), "already_installed"),
            (profile.diarization.as_str(), "already_installed"),
            (profile.speaker_embedding.as_str(), "already_installed"),
        ],
        "{v}"
    );
    assert_eq!(v["models"][2]["roles"], serde_json::json!(["live"]), "{v}");
}

fn cache_verified_file(
    store: &broscribe_models::ModelStore,
    id: &str,
    name: &str,
    bytes: &[u8],
) -> PathBuf {
    use broscribe_models::{VerifiedMarker, store::InstalledFile};

    let dir = store.model_dir(id).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), bytes).unwrap();
    store
        .mark_verified(&VerifiedMarker {
            params: Default::default(),
            id: id.into(),
            sources: Vec::new(),
            files: vec![InstalledFile {
                path: name.into(),
                bytes: bytes.len() as u64,
                sha256: String::new(),
            }],
        })
        .unwrap();
    dir
}

fn cache_registered_model(
    store: &broscribe_models::ModelStore,
    registry: &broscribe_models::Registry,
    id: &str,
) {
    let entry = registry.require(id).unwrap();
    cache_verified_file(store, id, entry.files[0].file_name(), b"cached");
}

#[test]
fn unrelated_provider_and_model_commands_leave_active_dictation_alone() {
    use broscribe_ipc::{
        Call, IpcError, Request, Response,
        dictation::{DictationState, DictationStatus, DictationWorkerState},
    };
    use broscribe_models::{ModelStore, Registry};
    use broscribe_platform_native::ipc::Listener;

    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let run = |args: &[&str]| in_process_stdin(temp.path(), args, "");
    Config::update(&data, |config| {
        for id in ["codex-cli", "openai-embeddings"] {
            let provider = config.providers.entry(id.into()).or_default();
            provider.enabled = true;
            provider.consented_at = Some(broscribe_core::schema::now());
        }
        Ok(())
    })
    .unwrap();
    let registry = Registry::builtin().unwrap();
    let store = ModelStore::new(&data);
    let asr_id = "whisper-small";
    let embedding_id = "bge-m3";
    cache_registered_model(&store, &registry, embedding_id);

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let agent = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let mut listener = Listener::bind(&data).unwrap();
                ready_tx.send(()).unwrap();
                let status = DictationStatus {
                    state: DictationState::Recording,
                    worker: DictationWorkerState::Ready,
                    dictation_id: Some(broscribe_core::dictation::DictationId::generate()),
                    last_issue: None,
                    metrics: Default::default(),
                };
                // Only removal of a downloaded ASR and switching the default
                // ASR should request an unload. Refuse the latter after save.
                let status = serde_json::to_value(status).unwrap();
                for (expected, outcome) in [
                    (Call::DictationUnload, Ok(status.clone())),
                    (
                        Call::DictationUnload,
                        Err(IpcError::new(IpcError::BUSY, "synthetic refusal")),
                    ),
                    (Call::DictationStatus, Ok(status)),
                ] {
                    let connection =
                        tokio::time::timeout(Duration::from_secs(10), listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                    let (mut reader, mut writer) = connection.into_split();
                    let line = reader.read_line().await.unwrap().unwrap();
                    let request = Request::parse(&line).unwrap();
                    assert_eq!(request.call, expected);
                    writer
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
            });
    });
    ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();

    for args in [
        &["providers", "disable", "openai-http"][..],
        &["providers", "delete-key", "openai-http"],
        &["providers", "enable", "codex-cli", "--accept"],
        &["providers", "disable", "openai-embeddings"],
    ] {
        let (ok, reply) = run(args);
        assert!(ok, "{args:?}: {reply}");
    }
    for (id, removed) in [(embedding_id, true), (asr_id, false)] {
        let (ok, reply) = run(&["models", "remove", id, "--yes"]);
        assert!(ok, "{reply}");
        assert_eq!(reply["removed"], removed);
    }

    cache_registered_model(&store, &registry, asr_id);
    let (ok, reply) = run(&["models", "remove", asr_id, "--yes"]);
    assert!(!ok, "{reply}");
    assert_eq!(reply["error"]["code"], "dictation_busy");
    assert!(store.has_model_files(registry.require(asr_id).unwrap()));
    let selected = "whisper-large-v3-turbo";
    let (ok, reply) = run(&["models", "use", "asr", selected]);
    assert!(!ok, "{reply}");
    assert_eq!(reply["error"]["code"], IpcError::BUSY);
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("asr is now {selected}")),
        "{reply}"
    );
    assert!(
        message.contains("unloading the dictation worker failed"),
        "{reply}"
    );
    assert!(message.contains("broscribe dictate unload"), "{reply}");
    assert_eq!(
        Config::load(&temp.path().join("data")).unwrap().profile.asr,
        selected
    );
    let (ok, status) = run(&["dictate", "status"]);
    assert!(ok, "{status}");
    assert_eq!(status["state"], "recording");
    assert_eq!(status["worker"], "ready");
    agent.join().unwrap();
}

#[test]
fn model_removal_protects_configured_roles_and_in_progress_downloads() {
    use broscribe_core::config::Config;
    use broscribe_models::{ModelStore, Registry};

    let f = Fixture::new();
    let data = f.data_dir();
    let store = ModelStore::new(&data);
    let whisper = "whisper-small";
    let unused = "whisper-large-v3";
    Config::update(&data, |config| {
        config.profile.asr = whisper.into();
        Ok(())
    })
    .unwrap();

    let registry = Registry::builtin().unwrap();
    let protect = [
        "parakeet-tdt-0.6b-v3",
        whisper,
        "silero-vad",
        "nemo-titanet-large",
        "multilingual-e5-small",
        "pyannote-segmentation-3.0",
    ];
    for id in protect {
        cache_registered_model(&store, &registry, id);
    }
    // An unfinished download: its file sits in staging with its record.
    let partial = store.model_dir(unused).unwrap().join(".partial");
    let name = registry.require(unused).unwrap().files[0].file_name();
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join(name), b"cached").unwrap();
    broscribe_platform::profile_cleanup::ModelPartialEntries {
        id: unused.into(),
        files: vec![name.into()],
        ..Default::default()
    }
    .save(&partial)
    .unwrap();
    let fail = |args: &[&str], code: &str| {
        let (status, out, err) = f.run(args);
        assert_ne!(status, 0, "{args:?}: {out}{err}");
        assert!(format!("{out}{err}").contains(code), "{args:?}: {out}{err}");
    };
    for id in protect {
        fail(&["--json", "models", "remove", id, "--yes"], "model_in_use");
        assert!(store.has_model_files(registry.require(id).unwrap()));
    }
    fail(&["models", "remove", unused], "--yes");
    let entry = registry.require(unused).unwrap();
    let lock = store.lock_for_id_removal(&entry.id).unwrap().unwrap();
    fail(
        &["--json", "models", "remove", unused, "--yes"],
        "model_busy",
    );
    drop(lock);
    assert!(store.has_model_files(registry.require(unused).unwrap()));
    let models = f.json(&["models", "list"]);
    let row = models["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == unused)
        .unwrap();
    assert_eq!(row["has_model_files"], true);
    assert_eq!(row["state"], "missing");
    let revision = Config::load(&data).unwrap().revision();
    let unrelated = store.model_dir(unused).unwrap().join("my-notes.txt");
    std::fs::write(&unrelated, b"keep").unwrap();
    assert_eq!(
        f.json(&["models", "remove", "--yes", "--", unused])["removed"],
        true
    );
    assert_eq!(
        f.json(&["models", "remove", unused, "--yes"])["removed"],
        false
    );
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
    assert!(!store.has_model_files(registry.require(unused).unwrap()));
    fail(
        &[
            "--json",
            "models",
            "use",
            "asr",
            unused,
            "--require-installed",
        ],
        "model_missing",
    );
    fail(
        &[
            "--json",
            "models",
            "use",
            "text_embedding",
            "bge-m3",
            "--require-installed",
        ],
        "model_missing",
    );
    let config = Config::load(&data).unwrap();
    assert_eq!(config.revision(), revision);
    assert_eq!(config.profile.asr, whisper);
    assert_eq!(config.profile.text_embedding, "multilingual-e5-small");

    // A current registry marker authorises a switch through Settings' strict
    // path, but a damaged payload must leave the active model alone.
    let dir = store.model_dir(unused).unwrap();
    let target = dir.join(entry.files[0].file_name());
    for file in &entry.files {
        std::fs::File::create(dir.join(file.file_name()))
            .unwrap()
            .set_len(file.bytes)
            .unwrap();
    }
    store
        .mark_verified(&broscribe_models::VerifiedMarker {
            params: Default::default(),
            id: unused.into(),
            sources: entry
                .files
                .iter()
                .map(|file| broscribe_models::store::SourceHash {
                    file: file.file_name().into(),
                    sha256: file.sha256.clone(),
                })
                .collect(),
            files: entry
                .files
                .iter()
                .map(|file| broscribe_models::store::InstalledFile {
                    path: file.file_name().into(),
                    bytes: file.bytes,
                    sha256: file.sha256.clone(),
                })
                .collect(),
        })
        .unwrap();
    assert_eq!(
        f.json(&["models", "use", "asr", unused, "--require-installed"])["installed"],
        true
    );
    std::fs::write(&target, b"damaged payload").unwrap();
    fail(
        &[
            "--json",
            "models",
            "use",
            "asr",
            unused,
            "--require-installed",
        ],
        "model_missing",
    );

    let fresh = Fixture::new();
    let fresh_store = ModelStore::new(&fresh.data_dir());
    assert_eq!(
        fresh.json(&["models", "remove", unused, "--yes"])["removed"],
        false
    );
    assert!(!fresh_store.root().exists());
}

/// Pauses in `load_embedder` until released, to interleave another
/// process's config write while a command loads the voice model.
struct PausedEmbedderProvider {
    entered: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}
impl broscribe_models::ModelProvider for PausedEmbedderProvider {
    fn load(
        &self,
        profile: &broscribe_core::config::Profile,
    ) -> broscribe_core::Result<broscribe_models::ModelSet> {
        broscribe_models::ModelProvider::load(&FakeModelProvider::default(), profile)
    }
    fake_speech_loaders!();
    fn load_embedder(
        &self,
        model: &str,
    ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
        self.entered.send(()).unwrap();
        self.release.lock().unwrap().recv().unwrap();
        broscribe_models::ModelProvider::load_embedder(&FakeModelProvider::default(), model)
    }
}

#[test]
fn models_use_keeps_config_written_by_another_process_meanwhile() {
    let f = Fixture::new();
    let data = f.data_dir();
    Config::default().save(&data).unwrap();
    let library = f.lib();
    let root = f.tmp.path().join("root");
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let child = std::thread::spawn(move || {
        let mut child = Fixture::new();
        child.deps.paths = Box::new(FakePaths::new(root));
        child.deps.models = Box::new(PausedEmbedderProvider {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        let args = [
            "broscribe",
            "--json",
            "--library",
            library.to_str().unwrap(),
            "models",
            "use",
            "speaker_embedding",
            "wespeaker-resnet34-lm",
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            args.iter().map(OsString::from).collect(),
            &child.deps,
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap() + &String::from_utf8_lossy(&err),
        )
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // Another process (the app) stores settings while the model loads.
    let mut c = Config::load(&data).unwrap();
    c.integration
        .insert("synthetic".into(), toml::Value::Boolean(true));
    c.profile.asr = "synthetic-asr".into();
    c.save(&data).unwrap();
    release_tx.send(()).unwrap();
    let (code, out) = child.join().unwrap();
    assert_eq!(code, 0, "{out}");
    let c = Config::load(&data).unwrap();
    assert_eq!(c.profile.speaker_embedding, "wespeaker-resnet34-lm");
    assert_eq!(c.profile.asr, "synthetic-asr");
    assert!(c.integration.contains_key("synthetic"), "{c:?}");
}

#[test]
fn setup_try_asr_only_loads_only_asr_and_leaves_onboarding_incomplete() {
    struct AsrOnlyProvider(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl broscribe_models::ModelProvider for AsrOnlyProvider {
        fn load(
            &self,
            _: &broscribe_core::config::Profile,
        ) -> broscribe_core::Result<broscribe_models::ModelSet> {
            panic!("--asr-only must not load VAD/diarizer/embedder")
        }
        fn load_vad(
            &self,
            _: &str,
        ) -> broscribe_core::Result<Box<dyn broscribe_models::Vad + Send>> {
            panic!("--asr-only must not load VAD")
        }
        fn load_asr(
            &self,
            model: &str,
        ) -> broscribe_core::Result<Box<dyn broscribe_models::Asr + Send>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            broscribe_models::ModelProvider::load_asr(&FakeModelProvider::default(), model)
        }
        fn load_embedder(
            &self,
            _: &str,
        ) -> broscribe_core::Result<Box<dyn broscribe_models::SpeakerEmbedder + Send>> {
            panic!("--asr-only must not load speaker embedder")
        }
    }

    let mut f = Fixture::new();
    let loads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    f.deps.models = Box::new(AsrOnlyProvider(loads.clone()));
    let v = f.json(&["setup", "try", "--model-example", "--asr-only"]);
    assert_eq!(loads.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(v["model"], Config::default().profile.asr, "{v}");
    assert!(
        (v["duration_s"].as_f64().unwrap() - 5.0).abs() < 0.01,
        "{v}"
    );
    assert!(v["load_ms"].is_u64(), "{v}");
    assert!(v["transcribe_ms"].is_u64(), "{v}");
    assert!(v["meeting_id"].is_null(), "{v}");
    assert_eq!(v["text"], "hello world", "{v}");
    assert!(v.get("segments").is_none(), "{v}");
    assert!(
        !Config::load(&f.data_dir())
            .unwrap()
            .setup
            .completed_steps
            .iter()
            .any(|s| s == "try")
    );

    let (code, _, err) = f.run(&[
        "setup",
        "try",
        "--model-example",
        "--asr-only",
        "--session",
        "s1",
    ]);
    assert_ne!(code, 0);
    assert!(err.contains("--session"), "{err}");
}

#[test]
fn orphaned_model_removal_deletes_verified_files_and_refuses_unrecognised_dirs() {
    let f = Fixture::new();
    let data = f.data_dir();
    let store = broscribe_models::ModelStore::new(&data);

    // Recognised orphan left behind by a retired model (`whisper-base`).
    let orphan_dir = cache_verified_file(&store, "whisper-base", "ggml-base-q5_1.bin", b"weights");
    std::fs::write(orphan_dir.join("my-notes.txt"), b"keep me").unwrap();

    // Unrecognised folder without .verified/.partial, and an unrelated folder
    // holding a bogus `.verified` file, must both be left untouched.
    let stranger_dir = store.model_dir("not-a-broscribe-cache").unwrap();
    std::fs::create_dir_all(&stranger_dir).unwrap();
    std::fs::write(stranger_dir.join("notes.txt"), b"leave untouched").unwrap();

    let bogus_dir = store.root().join("bogus-marker-dir");
    std::fs::create_dir_all(&bogus_dir).unwrap();
    std::fs::write(bogus_dir.join(".verified"), b"{ not valid json").unwrap();

    // Interrupted replacement cache living only in `.model-replacements/<id>`.
    let replacement_dir = data.join(".model-replacements/interrupted-orphan");
    std::fs::create_dir_all(&replacement_dir).unwrap();
    std::fs::write(replacement_dir.join("weights.bin"), b"1234").unwrap();
    let rep_marker = broscribe_models::VerifiedMarker {
        params: Default::default(),
        id: "interrupted-orphan".into(),
        sources: Vec::new(),
        files: vec![broscribe_models::store::InstalledFile {
            path: "weights.bin".into(),
            bytes: 4,
            sha256: String::new(),
        }],
    };
    broscribe_core::fsutil::write_json_atomic(&replacement_dir.join(".verified"), &rep_marker)
        .unwrap();

    let list = f.json(&["models", "list"]);
    let orphans = list["orphaned_models"].as_array().unwrap();
    let orphan_ids: Vec<&str> = orphans.iter().map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(orphan_ids, ["interrupted-orphan", "whisper-base"], "{list}");
    assert!(
        orphans
            .iter()
            .all(|o| o["disk_bytes"].as_u64().unwrap() >= 4),
        "{list}"
    );

    let removed = f.json(&["models", "remove", "whisper-base", "--yes"]);
    assert_eq!(removed["removed"], true, "{removed}");
    assert_eq!(removed["orphan"], true, "{removed}");
    assert!(!orphan_dir.join("ggml-base-q5_1.bin").exists());
    assert_eq!(
        std::fs::read(orphan_dir.join("my-notes.txt")).unwrap(),
        b"keep me"
    );

    let removed_rep = f.json(&["models", "remove", "interrupted-orphan", "--yes"]);
    assert_eq!(removed_rep["removed"], true, "{removed_rep}");
    assert_eq!(removed_rep["orphan"], true, "{removed_rep}");
    assert!(!replacement_dir.exists());

    for bad in ["not-a-broscribe-cache", "bogus-marker-dir"] {
        let (code, out, err) = f.run(&["--json", "models", "remove", bad, "--yes"]);
        assert_ne!(code, 0, "{bad}: {out}{err}");
        assert!(out.contains("model_missing"), "{bad}: {out}{err}");
    }
    assert!(stranger_dir.join("notes.txt").exists());
    assert_eq!(
        std::fs::read(bogus_dir.join(".verified")).unwrap(),
        b"{ not valid json"
    );
}

#[test]
fn retired_model_migrations_report_in_text_respect_user_registry_and_reembed_on_use() {
    let f = Fixture::new();
    let data = f.data_dir();
    let meeting_id = MeetingId::parse(&import_one(&f, "talk.wav")).unwrap();
    let lib = f.library();
    let mut meeting = lib.load_meeting(&meeting_id).unwrap();
    for speaker in &mut meeting.speakers {
        if let Some(centroid) = &mut speaker.centroid {
            centroid.model = "nemo-titanet-small".into();
        }
    }
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();

    std::fs::write(
        Config::path(&data),
        "[profile]\nasr = \"whisper-base\"\nspeaker_embedding = \"nemo-titanet-small\"\n",
    )
    .unwrap();
    let store = broscribe_models::ModelStore::new(&data);
    cache_verified_file(&store, "whisper-base", "ggml-base.bin", b"weights");

    // `models list` surfaces migrations in JSON and plain text without mutating `config.toml`.
    let (code, list_text, err) = f.run(&["models", "list"]);
    assert_eq!(code, 0, "{list_text}{err}");
    assert!(
        list_text.contains("migrated asr: whisper-base -> whisper-small"),
        "{list_text}"
    );
    assert!(list_text.contains("re-embed saved voices"), "{list_text}");
    let list_json = f.json(&["models", "list"]);
    assert_eq!(
        list_json["migrations"].as_array().unwrap().len(),
        2,
        "{list_json}"
    );
    assert_eq!(Config::load(&data).unwrap().revision(), 0);

    let models_doc = f.json(&["models", "doctor"]);
    assert_eq!(
        models_doc["migrations"].as_array().unwrap().len(),
        2,
        "{models_doc}"
    );

    let (_code, doc_out, _err) = f.run(&["--json", "doctor"]);
    let doc_json: Value = serde_json::from_str(&doc_out).unwrap();
    assert!(
        doc_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["check"] == "model_migration"),
        "{doc_json}"
    );

    // Direct import while `config.toml` still says `whisper-base` must record
    // the migrated `whisper-small` in meeting provenance, and `setup try
    // --model-example` must look for `whisper-small`, not `whisper-base`.
    let migrated_wav = f.tmp.path().join("in/migrated.wav");
    write_wav(&migrated_wav, &sine(330.0, 5.0, 0.5));
    let imported = MeetingId::parse(
        f.json(&["import", migrated_wav.to_str().unwrap()])["meeting_id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        f.library()
            .load_meeting(&imported)
            .unwrap()
            .models
            .asr
            .as_deref(),
        Some("whisper-small")
    );
    let (code, try_out, try_err) = f.run(&["--json", "setup", "try", "--model-example"]);
    assert_ne!(code, 0);
    assert!(
        try_out.contains("example clip for whisper-small"),
        "{try_out}{try_err}"
    );

    // Since `whisper-base` is not in the effective profile, orphan removal succeeds.
    let removed = f.json(&["models", "remove", "whisper-base", "--yes"]);
    assert_eq!(removed["removed"], true, "{removed}");

    // Switching speaker_embedding to the replacement persists the change and re-embeds.
    let switched = f.json(&["models", "use", "speaker_embedding", "nemo-titanet-large"]);
    assert_eq!(switched["changed"], true, "{switched}");
    assert_eq!(switched["previous"], "nemo-titanet-small", "{switched}");
    assert_eq!(
        switched["reembed"]["model"], "nemo-titanet-large",
        "{switched}"
    );
    assert!(
        f.library()
            .load_meeting(&meeting_id)
            .unwrap()
            .speakers
            .iter()
            .filter_map(|s| s.centroid.as_ref())
            .all(|c| c.model == "nemo-titanet-large")
    );
    assert_eq!(
        Config::load(&data).unwrap().profile.speaker_embedding,
        "nemo-titanet-large"
    );

    // If the user restores `whisper-base` in `models.toml`, migration leaves it active and removable=false.
    std::fs::write(Config::path(&data), "[profile]\nasr = \"whisper-base\"\n").unwrap();
    std::fs::write(
        data.join(broscribe_models::registry::USER_REGISTRY_FILE),
        "[[model]]\nid = \"whisper-base\"\nroles = [\"asr\"]\nruntime = \"whisper\"\nlanguages = [\"*\"]\nlicense = \"MIT\"\nlive_model = \"parakeet-tdt-0.6b-v3\"\n",
    )
    .unwrap();
    let custom_list = f.json(&["models", "list"]);
    assert!(
        custom_list["migrations"].as_array().unwrap().is_empty(),
        "{custom_list}"
    );
    let custom_row = custom_list["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "whisper-base")
        .unwrap();
    assert_eq!(custom_row["active_for"], serde_json::json!(["asr"]));
    let (code, out, err) = f.run(&["--json", "models", "remove", "whisper-base", "--yes"]);
    assert_ne!(code, 0, "{out}{err}");
    assert!(out.contains("model_in_use"), "{out}{err}");
}

#[test]
fn retired_model_migrations_in_doctor_are_advisory_while_missing_required_models_fail() {
    let f = Fixture::new();
    let data = f.data_dir();
    let wav = f.wav("me.wav");
    f.json(&[
        "setup",
        "--lang",
        "en",
        "--name",
        "Robin Example",
        "--enroll-me",
        wav.to_str().unwrap(),
        "--range",
        "0.5-4.5",
    ]);

    // Install synthetic verified entries for the default required speech models
    // so every required `doctor` check passes before testing migrations.
    let body = b"synthetic";
    let sha256 = broscribe_core::schema::sha256_hex(body);
    let profile = Config::default().profile;
    let store = broscribe_models::ModelStore::new(&data);
    let mut user_registry = String::new();
    for (id, roles) in [
        (&profile.vad, "\"vad\""),
        (&profile.asr, "\"asr\", \"live\""),
        (&profile.diarization, "\"diarization\""),
        (&profile.speaker_embedding, "\"speaker_embedding\""),
    ] {
        let file = format!("{id}.onnx");
        user_registry.push_str(&format!(
            "[[model]]\nid = \"{id}\"\nroles = [{roles}]\nruntime = \"onnx\"\n\
             languages = [\"*\"]\nlicense = \"MIT\"\nlicense_verified = true\n\
             [[model.files]]\nurl = \"https://example.invalid/{file}\"\n\
             sha256 = \"{sha256}\"\nbytes = {}\narchive = false\n\n",
            body.len()
        ));
        store
            .mark_verified(&broscribe_models::VerifiedMarker {
                params: Default::default(),
                id: id.clone(),
                sources: vec![broscribe_models::store::SourceHash {
                    file: file.clone(),
                    sha256: sha256.clone(),
                }],
                files: vec![broscribe_models::store::InstalledFile {
                    path: file.clone(),
                    bytes: body.len() as u64,
                    sha256: sha256.clone(),
                }],
            })
            .unwrap();
        std::fs::write(store.model_dir(id).unwrap().join(file), body).unwrap();
    }
    std::fs::write(
        data.join(broscribe_models::registry::USER_REGISTRY_FILE),
        user_registry,
    )
    .unwrap();

    let baseline = f.json(&["doctor"]);
    assert_eq!(baseline["ok"], true, "{baseline}");

    // 1. Optional role (`text_embedding`) pointing at a retired built-in model:
    //    `model_migration` is advisory (`required: false`) so `doctor` stays `ok: true`.
    Config::update(&data, |c| {
        c.profile.text_embedding = "potion-multilingual-128m".into();
        Ok(())
    })
    .unwrap();

    let doc = f.json(&["doctor"]);
    assert_eq!(doc["ok"], true, "{doc}");
    let migration = doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "model_migration")
        .unwrap_or_else(|| panic!("missing model_migration check: {doc}"));
    assert_eq!(migration["ok"], false, "{doc}");
    assert_eq!(migration["state"], "problem", "{doc}");
    assert_eq!(migration["required"], false, "{doc}");
    let detail = migration["detail"].as_str().unwrap();
    assert!(
        detail.contains("text_embedding")
            && detail.contains("potion-multilingual-128m")
            && detail.contains("multilingual-e5-small"),
        "{detail}"
    );

    let (code, text, err) = f.run(&["doctor"]);
    assert_eq!(code, 0, "{text}{err}");
    assert!(text.contains("[warn] model_migration:"), "{text}");
    assert!(!text.contains("[FAIL] model_migration:"), "{text}");
    assert!(text.contains("Everything needed is in place."), "{text}");

    // 2. Retired required role (`asr`) migrating to a missing replacement model:
    //    `model_migration` stays advisory while the required `model` check fails `doctor`.
    Config::update(&data, |c| {
        c.profile.asr = "whisper-base".into();
        Ok(())
    })
    .unwrap();

    let doc = f.json(&["doctor"]);
    assert_eq!(doc["ok"], false, "{doc}");
    let checks = doc["checks"].as_array().unwrap();
    let asr_migration = checks
        .iter()
        .find(|c| {
            c["check"] == "model_migration"
                && c["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("whisper-base") && d.contains("whisper-small"))
        })
        .unwrap_or_else(|| panic!("missing asr model_migration check: {doc}"));
    assert_eq!(asr_migration["ok"], false, "{doc}");
    assert_eq!(asr_migration["state"], "problem", "{doc}");
    assert_eq!(asr_migration["required"], false, "{doc}");

    let missing_model = checks
        .iter()
        .find(|c| {
            c["check"] == "model"
                && c["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("whisper-small"))
        })
        .unwrap_or_else(|| panic!("missing whisper-small model check: {doc}"));
    assert_eq!(missing_model["ok"], false, "{doc}");
    assert_eq!(missing_model["state"], "problem", "{doc}");
    assert_eq!(missing_model["required"], true, "{doc}");

    let (code, text, err) = f.run(&["doctor"]);
    assert_eq!(code, 0, "{text}{err}");
    assert!(text.contains("[warn] model_migration:"), "{text}");
    assert!(!text.contains("[FAIL] model_migration:"), "{text}");
    assert!(
        text.lines()
            .any(|line| line.starts_with("[FAIL] model:") && line.contains("whisper-small")),
        "{text}"
    );
    assert!(text.contains("Some checks failed."), "{text}");
}

#[test]
fn settings_and_setup_use_effective_migrated_speaker_model_without_rewriting_config() {
    let f = Fixture::new();
    let data = f.data_dir();
    let _meeting_id = MeetingId::parse(&import_one(&f, "talk.wav")).unwrap();
    let lib = f.library();
    std::fs::write(
        Config::path(&data),
        "[profile]\nspeaker_embedding = \"nemo-titanet-small\"\n",
    )
    .unwrap();

    // Naming with `--expected-model nemo-titanet-large` succeeds against the
    // effective model, saves presets and queues learning under `nemo-titanet-large`,
    // and leaves `config.toml`'s profile field unrewritten.
    let naming = f.json(&[
        "settings",
        "speaker-naming",
        "--expected-model",
        "nemo-titanet-large",
        "conservative",
    ]);
    assert_eq!(naming["model"], "nemo-titanet-large", "{naming}");
    assert_eq!(naming["preset"], "conservative", "{naming}");
    assert_eq!(f.json(&["settings", "speaker-naming"]), {
        let mut read = naming.clone();
        read["recheck"] = serde_json::Value::Null;
        read["agent_notified"] = serde_json::json!(false);
        read
    });
    let jobs = Queue::open(lib.root())
        .unwrap()
        .list(broscribe_core::learning::REIDENTIFY_KIND)
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].input["model"], "nemo-titanet-large");
    assert_eq!(
        Config::load(&data).unwrap().profile.speaker_embedding,
        "nemo-titanet-small"
    );

    // Grouping writes and reads also target `nemo-titanet-large`.
    let grouping = f.json(&["settings", "speaker-grouping", "conservative"]);
    assert_eq!(grouping["model"], "nemo-titanet-large", "{grouping}");
    assert_eq!(grouping["preset"], "conservative", "{grouping}");
    assert_eq!(f.json(&["settings", "speaker-grouping"]), grouping);
    assert_eq!(
        Config::load(&data).unwrap().profile.speaker_embedding,
        "nemo-titanet-small"
    );

    // Combined `setup --name … --enroll-me … --range …` updates config mid-command
    // and still enrolls under `nemo-titanet-large`.
    let wav = f.wav("me.wav");
    let setup = f.json(&[
        "setup",
        "--non-interactive",
        "--name",
        "Robin Example",
        "--enroll-me",
        wav.to_str().unwrap(),
        "--range",
        "0.5-4.5",
    ]);
    assert_eq!(
        setup["enrollment"]["model"], "nemo-titanet-large",
        "{setup}"
    );
    let me_id =
        broscribe_core::PersonId::parse(setup["me"]["person_id"].as_str().unwrap()).unwrap();
    let vps = lib.load_voiceprints(&me_id).unwrap();
    assert!(!vps.embeddings.is_empty());
    assert!(
        vps.embeddings
            .iter()
            .all(|vp| vp.model == "nemo-titanet-large")
    );
    assert_eq!(
        Config::load(&data).unwrap().profile.speaker_embedding,
        "nemo-titanet-small"
    );
}

#[test]
fn cohere_transcribe_2_selects_offline_asr_and_honours_language_hints() {
    let f = Fixture::new();
    let id = "cohere-transcribe-2.0";
    let used = f.json(&["models", "use", "asr", id]);
    assert_eq!(used["live_model"]["id"], "parakeet-tdt-0.6b-v3");
    let list = f.json(&["models", "list"]);
    let row = list["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .unwrap();
    assert_eq!(row["runtime"], "transcribe");
    assert!(row["language_scores"]["pt"].is_number());
    assert_eq!(row["active_for"], serde_json::json!(["asr"]));
    assert!(
        list["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == id && p["active"] == true)
    );

    let wav = f.wav("synthetic.wav");
    let imported = f.json(&["import", wav.to_str().unwrap(), "--lang", "pt-BR"]);
    assert_eq!(imported["notes"], serde_json::json!([]));
    let meeting = f.json(&["show", imported["meeting_id"].as_str().unwrap()]);
    assert_eq!(meeting["languages"][0]["lang"], "pt-BR");

    // A second copy of the same recording would reopen the first import.
    let wav = f.tmp.path().join("in/automatic.wav");
    write_wav(&wav, &sine(230.0, 4.0, 0.5));
    let imported = f.json(&["import", wav.to_str().unwrap(), "--lang", "ru-RU"]);
    assert!(imported["notes"][0].as_str().unwrap().contains("no effect"));
    let meeting = f.json(&["show", imported["meeting_id"].as_str().unwrap()]);
    assert_eq!(meeting["languages"][0]["lang"], "ru-RU");

    f.json(&["models", "use", "asr", "whisper-small"]);
    let (code, _, notices) = f.run(&[
        "import",
        wav.to_str().unwrap(),
        "--transcribe-only",
        "--lang",
        "pt-BR",
    ]);
    assert_eq!(code, 0, "{notices}");
    assert!(!notices.contains("no effect"), "{notices}");
}

// Build the sibling with cargo build -p broscribe-transcribe. The CLI
// verifies downloads (or BROSCRIBE_MODEL_MIRROR) in its own temporary profile.
#[test]
#[ignore = "needs both Cohere GGUF downloads and the built inference helper"]
fn cohere_ggufs_transcribe_with_automatic_language_and_word_times() {
    let f = Fixture::new();
    let clip = f.tmp.path().join("in/example.wav");
    write_wav(&clip, &broscribe_models::sample_clip_5s_pcm16k());
    let run = |args: &[&str]| {
        let (ok, value) = binary_stdin_in_cwd(f.tmp.path(), f.tmp.path(), args, "");
        assert!(ok && value.is_object(), "{args:?}: {value}");
        value
    };
    run(&["models", "use", "vad", "webrtc-vad"]);
    // A preference for Portuguese must not force Portuguese on an English clip.
    run(&["settings", "preferred-languages", "pt-BR"]);
    for id in ["cohere-transcribe-2.0", "cohere-transcribe-2.0-nano"] {
        run(&["models", "pull", id]);
        run(&["models", "use", "asr", id, "--require-installed"]);
        let result = run(&[
            "import",
            clip.to_str().unwrap(),
            "--auto-language",
            "--transcribe-only",
            "--no-diarize",
        ]);
        let meeting = &result["meeting"];
        assert_eq!(meeting["models"]["asr"], id);
        let segments = meeting["segments"].as_array().unwrap();
        let words: Vec<_> = segments
            .iter()
            .flat_map(|s| s["words"].as_array().unwrap())
            .collect();
        assert!(words.len() >= 4, "{id}");
        assert!(
            words
                .iter()
                .any(|w| w["text"].as_str().unwrap().eq_ignore_ascii_case("fellow"))
        );
        for w in words {
            let (start, end) = (w["start"].as_f64().unwrap(), w["end"].as_f64().unwrap());
            assert!(start >= 0.0 && start < end && end <= 5.001, "{id}");
        }
    }
}

#[test]
fn builtin_webrtc_vad_lifecycle_and_moonshine_base_catalogue() {
    let f = Fixture::new();

    // Catalogue reports built-in `webrtc-vad` already installed with zero download bytes,
    // and includes `moonshine-base` and its profile.
    let list = f.json(&["models", "list"]);
    let models = list["models"].as_array().unwrap();
    let webrtc = models.iter().find(|m| m["id"] == "webrtc-vad").unwrap();
    assert_eq!(webrtc["is_built_in"], true, "{webrtc}");
    assert_eq!(webrtc["state"], "installed", "{webrtc}");
    assert_eq!(webrtc["bytes"], 0, "{webrtc}");
    assert_eq!(webrtc["disk_bytes"], 0, "{webrtc}");
    assert_eq!(webrtc["has_model_files"], false, "{webrtc}");

    let moonshine = models.iter().find(|m| m["id"] == "moonshine-base").unwrap();
    assert_eq!(moonshine["languages"], serde_json::json!(["en"]));
    assert!(
        list["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "moonshine-base")
    );

    // `models pull webrtc-vad` is a no-op returning already_installed without network.
    let pulled = f.json(&["models", "pull", "webrtc-vad"]);
    assert_eq!(pulled["outcome"], "already_installed", "{pulled}");

    // `models use vad webrtc-vad --require-installed` activates cleanly.
    let used = f.json(&["models", "use", "vad", "webrtc-vad", "--require-installed"]);
    assert_eq!(used["changed"], true, "{used}");
    assert_eq!(used["installed"], true, "{used}");
    assert_eq!(
        Config::load(&f.data_dir()).unwrap().profile.vad,
        "webrtc-vad"
    );

    // `models doctor` includes active built-in `webrtc-vad` as installed.
    let doc = f.json(&["models", "doctor"]);
    let doc_row = doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "webrtc-vad")
        .unwrap();
    assert_eq!(doc_row["state"], "installed", "{doc}");
    assert_eq!(doc_row["active_for"], serde_json::json!(["vad"]), "{doc}");

    // Built-in models cannot be removed.
    let (code, rm_out, rm_err) = f.run(&["--json", "models", "remove", "webrtc-vad", "--yes"]);
    assert_ne!(code, 0);
    assert!(rm_out.contains("invalid_input"), "{rm_out}{rm_err}");
}

#[test]
fn direct_import_keeps_its_recording_when_the_policy_switches_meanwhile() {
    let f = Fixture::new();
    let data = f.data_dir();
    let mut config = Config::default();
    config.retention = broscribe_core::config::Retention::DeleteImmediately {
        wait_until_named: false,
    };
    config.save(&data).unwrap();
    let state = |f: &Fixture, id: &Value| {
        let id = MeetingId::parse(id.as_str().unwrap()).unwrap();
        f.library()
            .load_meeting(&id)
            .unwrap()
            .recording
            .unwrap()
            .state
    };
    // Control: under delete_immediately a direct import deletes its copy.
    let wav = f.passage_wav("deleted.wav", 300.0);
    let v = f.json(&["import", wav.to_str().unwrap()]);
    assert_eq!(
        state(&f, &v["meeting_id"]),
        broscribe_core::schema::RecordingState::Deleted
    );

    let wav = f.passage_wav("kept.wav", 440.0);
    let library = f.lib();
    let root = f.tmp.path().join("root");
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let child = std::thread::spawn(move || {
        let mut child = Fixture::new();
        child.deps.paths = Box::new(FakePaths::new(root));
        child.deps.models = Box::new(PausedProvider {
            entered: entered_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        let args = [
            "broscribe",
            "--json",
            "--library",
            library.to_str().unwrap(),
            "import",
            wav.to_str().unwrap(),
        ];
        let mut out = Vec::new();
        let code = run(
            args.iter().map(OsString::from).collect(),
            &child.deps,
            &mut out,
            &mut Vec::new(),
        );
        (code, String::from_utf8(out).unwrap())
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // The user switches to keep forever while the import runs.
    let mut c = Config::load(&data).unwrap();
    c.retention = broscribe_core::config::Retention::KeepForever;
    c.save(&data).unwrap();
    release_tx.send(()).unwrap();
    let (code, out) = child.join().unwrap();
    assert_eq!(code, 0, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_ne!(
        state(&f, &v["meeting_id"]),
        broscribe_core::schema::RecordingState::Deleted
    );
}

/// Under `auto_enrich = new` with a consented synthetic provider, a `move`
/// import that published its meeting, its job and journal put back as a
/// crash right after the source was removed leaves them. That import's
/// result.
fn interrupted_move_import(f: &Fixture) -> Value {
    use broscribe_core::config::AutoEnrich;
    use broscribe_core::queue::IMPORT_KIND;
    set_auto_enrich(f, AutoEnrich::New);
    let moved = f.tmp.path().join("in").join("moved.wav");
    let mut audio = conversation();
    audio.extend(silence(1.0));
    write_wav(&moved, &audio);
    let v = f.json(&["import", moved.to_str().unwrap(), "--handling", "move"]);
    let lib = f.library();
    let meeting = lib
        .load_meeting(&MeetingId::parse(v["meeting_id"].as_str().unwrap()).unwrap())
        .unwrap();
    let publication = broscribe_core::publication::TranscriptRevision::capture(&meeting).unwrap();
    let recording = meeting.recording.unwrap();
    let source = recording.original_path.clone().unwrap();
    let queue = Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            queue.enqueue(
                tx,
                IMPORT_KIND,
                &recording.sha256,
                serde_json::json!({
                    "path": source,
                    "sha256": recording.sha256,
                    "handling": "move",
                    "folder": false,
                }),
            )
        })
        .unwrap();
    std::fs::write(
        queue.job_dir(&job).join("move.json"),
        serde_json::json!({
            "source": source,
            "staged": "staged.wav",
            "sha256": recording.sha256,
            "bytes": recording.bytes,
            "renamed": true,
            "state": "source_removed",
            "publication": publication,
        })
        .to_string(),
    )
    .unwrap();
    v
}

#[test]
fn an_unrelated_import_gives_a_completed_interrupted_move_its_follow_ups() {
    use broscribe_core::queue::IMPORT_KIND;
    use broscribe_pipeline::enrich::ENRICH_KIND;
    let f = Fixture::new();
    let moved_id = interrupted_move_import(&f)["meeting_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let other = f.wav("other.wav");
    let v = f.json(&["import", other.to_str().unwrap()]);
    assert_eq!(v["already_exists"], false, "{v}");
    assert_ne!(v["meeting_id"], moved_id.as_str(), "{v}");
    assert_eq!(
        v["completed_moves"][0]["meeting_id"],
        moved_id.as_str(),
        "{v}"
    );
    // Both meetings get enrichment under `auto_enrich = new`.
    assert_eq!(
        v["enrichment"]["queued"].as_array().unwrap().len(),
        2,
        "{v}"
    );
    assert_eq!(v["enrichment"]["failed"], serde_json::json!([]), "{v}");
    assert_eq!(v["enrichment"]["errors"], serde_json::json!([]), "{v}");
    let queue = Queue::open(f.lib()).unwrap();
    assert!(queue.list(IMPORT_KIND).unwrap().is_empty());
    assert_eq!(queue.list(ENRICH_KIND).unwrap().len(), 2);
}

/// The completed move's enrichment is refused (its job record is
/// unreadable) while the unrelated import's is queued: the result reports
/// both, and neither hides the other.
#[test]
fn a_completed_interrupted_move_reports_its_refused_enrichment_beside_queued_work() {
    use broscribe_core::queue::{ENRICH_KIND, IMPORT_KIND, JOB_JSON, JobId};
    let f = Fixture::new();
    let first = interrupted_move_import(&f);
    let moved_id = first["meeting_id"].clone();
    let moved_job = JobId::parse(first["enrichment"]["queued"][0].as_str().unwrap()).unwrap();
    let record = Queue::open(f.lib())
        .unwrap()
        .job_dir(&moved_job)
        .join(JOB_JSON);
    std::fs::write(&record, "{ not a job record").unwrap();

    let other = f.wav("other.wav");
    let v = f.json(&["import", other.to_str().unwrap()]);
    assert_eq!(v["completed_moves"][0]["meeting_id"], moved_id, "{v}");
    let failed = v["enrichment"]["failed"].as_array().unwrap();
    assert_eq!(failed.len(), 1, "{v}");
    assert_eq!(failed[0]["meeting_id"], moved_id, "{v}");
    assert_eq!(failed[0]["code"], "schema", "{v}");
    assert_eq!(v["enrichment"]["errors"], serde_json::json!([]), "{v}");
    let queued = v["enrichment"]["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1, "{v}");
    // The unrelated meeting's job is durable; the refused record is untouched.
    let queue = Queue::open(f.lib()).unwrap();
    let job = queue
        .get(&JobId::parse(queued[0].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(job.kind, ENRICH_KIND);
    assert_eq!(job.key, v["meeting_id"].as_str().unwrap(), "{v}");
    assert_eq!(
        std::fs::read_to_string(&record).unwrap(),
        "{ not a job record"
    );
    assert!(queue.list(IMPORT_KIND).unwrap().is_empty());
}

/// Runs `--json <args…>` expecting a command error: the exit code and the
/// parsed error document (`Null` for usage errors, which print to stderr).
fn json_fail(f: &Fixture, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let (code, out, _) = f.run(&all);
    (code, serde_json::from_str(&out).unwrap_or(Value::Null))
}

/// Only the first meeting needs a summary. Keep both audio paths for retention checks.
fn import_summary_pair(
    f: &Fixture,
    eligible: &str,
    other: &str,
    summary: &str,
) -> (MeetingId, [PathBuf; 2]) {
    use broscribe_core::schema::{Enrichment, now};

    let (eligible, other) = import_pair(f, eligible, other);
    let lib = f.library();
    let paths = [&eligible, &other].map(|id| {
        let recording = lib.load_meeting(id).unwrap().recording.unwrap();
        lib.meeting_dir(id).unwrap().join(recording.path)
    });
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&other)?;
        meeting.enrichment = Some(
            serde_json::from_value::<Enrichment>(serde_json::json!({
                "provider": "synthetic", "created_at": now(), "summary": summary
            }))
            .unwrap(),
        );
        tx.save_meeting(&meeting)
    })
    .unwrap();
    (eligible, paths)
}

#[test]
fn bulk_summary_preview_counts_due_synthetic_audio_in_its_scope_without_writing() {
    use broscribe_core::config::{ProviderConfig, Retention};
    use broscribe_core::schema::now;

    let f = Fixture::new();
    let (eligible, paths) = import_summary_pair(
        &f,
        "needs-summary.wav",
        "has-summary.wav",
        "Synthetic summary",
    );
    let lib = f.library();
    Config::update(&f.data_dir(), |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let id = "openai-embeddings";
        config.profile.text_embedding = id.into();
        config.providers.insert(
            id.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                model: Some("synthetic-search".into()),
                base_url: Some("https://search.example.invalid/v1".into()),
                ..Default::default()
            },
        );
        Ok(())
    })
    .unwrap();
    enable_http(&f, "openai-http", 9);
    let before = paths.each_ref().map(|path| std::fs::read(path).unwrap());

    let preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert_eq!(preview["meetings"], 1);
    assert_eq!(preview["after_save"]["retention"]["recordings"], 1);
    assert_eq!(preview["after_save"]["retention"]["policy"], "processed");
    assert_eq!(
        preview["after_save"]["remote_search_provider"],
        "OpenAI-compatible embeddings API (https://search.example.invalid)"
    );
    assert!(!preview.to_string().contains("/v1"));
    assert_eq!(paths.map(std::fs::read).map(Result::unwrap), before);
    assert!(lib.load_meeting(&eligible).unwrap().enrichment.is_none());

    let recheck = f.json(&["identity", "re-resolve", "--dry-run"]);
    assert_eq!(
        recheck["after_save"]["remote_search_provider"],
        preview["after_save"]["remote_search_provider"]
    );
    assert_eq!(recheck["after_save"]["retention"]["policy"], "processed");

    let repair = f.json(&[
        "library",
        "repair",
        "--only",
        "deletions,identity",
        "--dry-run",
    ]);
    assert_eq!(repair["retention_policy"], "processed");
    assert_eq!(
        repair["scopes"]["deletions"]["unreadable_deletion_markers"],
        0
    );
    assert_eq!(
        repair["remote_search_provider"],
        preview["after_save"]["remote_search_provider"]
    );

    let index = broscribe_core::index::Index::path(lib.root());
    std::fs::remove_file(&index).unwrap();
    let rebuild = f.json(&["index", "rebuild", "--dry-run"]);
    assert_eq!(
        rebuild["remote_search_provider"],
        preview["after_save"]["remote_search_provider"]
    );
    assert!(!index.exists(), "a dry run must not rebuild the index");

    Config::update(&f.data_dir(), |config| {
        config
            .providers
            .get_mut("openai-embeddings")
            .unwrap()
            .base_url = Some("http://localhost:11434/v1".into());
        Ok(())
    })
    .unwrap();
    let local = f.json(&["index", "rebuild", "--dry-run"]);
    assert_eq!(
        local["remote_search_provider"],
        "OpenAI-compatible embeddings API (http://localhost:11434)"
    );
}

#[test]
fn enrich_queue_returns_its_job_and_one_request_at_a_time() {
    use broscribe_core::queue::JobId;
    use broscribe_pipeline::enrich::ENRICH_KIND;

    let f = Fixture::new();
    let id = import_one(&f, "queue-me.wav");
    let queue = Queue::open(f.lib()).unwrap();

    // Without consent nothing is queued.
    let (code, v) = json_fail(&f, &["enrich", &id, "--queue", "--provider", "claude-cli"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    assert!(queue.list(ENRICH_KIND).unwrap().is_empty());

    f.json(&["providers", "enable", "claude-cli", "--accept"]);
    // Model names are checked before anything is queued.
    for model in [&["--model", "two words"][..], &["--model=-x"][..]] {
        let mut args = vec!["enrich", id.as_str(), "--queue", "--provider", "claude-cli"];
        args.extend_from_slice(model);
        let (code, v) = json_fail(&f, &args);
        assert_eq!(code, 1, "{model:?}: {v}");
        assert_eq!(v["error"]["code"], "invalid_input", "{model:?}: {v}");
    }
    assert!(queue.list(ENRICH_KIND).unwrap().is_empty());
    // --queue takes one meeting.
    let (code, _) = json_fail(&f, &["enrich", "--all", "--queue"]);
    assert_eq!(code, 2);
    // A model is chosen only together with its provider.
    let (code, _) = json_fail(&f, &["enrich", &id, "--queue", "--model", "chosen-1"]);
    assert_eq!(code, 2);

    let v = f.json(&[
        "enrich",
        &id,
        "--queue",
        "--provider",
        "claude-cli",
        "--model",
        "chosen-1",
    ]);
    assert_eq!(v["queued"], true, "{v}");
    let job_id = v["job_id"].as_str().unwrap();
    // The baseline is the enrichment saved when the job was queued (none
    // yet): the app waits for a newer one than that.
    let saved = f
        .library()
        .load_meeting(&MeetingId::parse(&id).unwrap())
        .unwrap()
        .enrichment
        .map(|e| e.created_at);
    assert_eq!(saved, None);
    assert_eq!(v.get("baseline"), Some(&serde_json::json!(saved)), "{v}");
    let job = queue.get(&JobId::parse(job_id).unwrap()).unwrap();
    assert_eq!(job.kind, ENRICH_KIND);
    assert_eq!(job.input["meeting_id"], id.as_str());
    assert_eq!(job.input["provider"], "claude-cli");
    assert_eq!(job.input["model"], "chosen-1");
    assert!(
        job.input
            .get("interactive")
            .is_none_or(|v| v == &Value::Bool(false)),
        "{}",
        job.input
    );

    // A second request while it waits is refused, and so is a line
    // correction (the enrichment reads the transcript).
    let (code, v) = json_fail(&f, &["enrich", &id, "--queue"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "library_busy", "{v}");
    let (code, v) = json_fail(
        &f,
        &[
            "transcript",
            "attribute",
            &id,
            "--segment",
            "0",
            "--person",
            "Ida Invented",
        ],
    );
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "library_busy", "{v}");
    assert_eq!(queue.list(ENRICH_KIND).unwrap().len(), 1);
}

/// A recorded meeting, and a consented provider at `base_url`.
fn recorded_meeting(f: &Fixture, base_url: String) -> String {
    let id = import_one(f, "recorded.wav");
    f.library()
        .write(|tx| {
            let mut meeting = tx.load_meeting(&MeetingId::parse(&id)?)?;
            meeting.source = broscribe_core::schema::Source::Recording;
            tx.save_meeting(&meeting)
        })
        .unwrap();
    Config::update(&f.data_dir(), |config| {
        config.providers.insert(
            "openai-http".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(base_url),
                ..Default::default()
            },
        );
        Ok(())
    })
    .unwrap();
    id
}

/// On is for the providers of now, as the command does it.
fn switch_recorded_summaries(data: &Path, on: bool) {
    let registry = broscribe_models::llm::ProviderRegistry::load(data).unwrap();
    Config::update(data, |config| {
        let to = broscribe_models::outbound::recorded_recipients(config, &registry)?;
        config.approve_recorded(on.then_some(&to));
        Ok(())
    })
    .unwrap();
}

/// The text for a Search provider does not name the Word list, so a chat
/// provider that takes its place in `models.toml` does not get the list.
#[test]
fn turning_search_on_does_not_share_the_word_list_with_summaries() {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sent, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let (mut len, mut line) = (0, String::new());
            while line != "\r\n" {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            if first.starts_with("GET ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            sent.send(String::from_utf8(body).unwrap()).unwrap();
            let summary = r#"{"summary":"Synthetic.","topics":[],"keywords":[],"tags":[],"decisions":[],"actions":[]}"#;
            let reply = serde_json::json!({"choices": [{"message": {"content": summary}}]});
            let reply = reply.to_string();
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", reply.len());
            stream.write_all((head + &reply).as_bytes()).unwrap();
        }
    });
    let f = Fixture::new();
    let id = import_one(&f, "search-consent.wav");
    Config::update(&f.data_dir(), |config| {
        config.hotwords.push("Juniper".into());
        Ok(())
    })
    .unwrap();
    let consent = || {
        provider_row(&f, "acorn-http")["consent_text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let enable = |purpose: &str| {
        let entry = |purpose: &str| {
            let endpoint = if purpose == "llm" {
                "chat/completions"
            } else {
                "embeddings"
            };
            let entry = format!(
                "[[provider]]\nid = \"acorn-http\"\nname = \"Acorn\"\nvendor = \"Nobody\"\n\
                 runtime = \"openai-compatible-http\"\npurpose = \"{purpose}\"\n\
                 endpoint = \"{endpoint}\"\n"
            );
            std::fs::write(f.data_dir().join("models.toml"), entry).unwrap();
        };
        entry(purpose);
        let server = ["--base-url", &base, "--model", "synthetic-model"];
        f.json(&[&["providers", "configure", "acorn-http"], &server[..]].concat());
        f.json(&["providers", "enable", "acorn-http", "--accept"]);
        let shown = consent();
        entry("llm");
        f.json(&["enrich", &id, "--provider", "acorn-http"]);
        (shown, requests.recv().unwrap())
    };
    let (search, request) = enable("text_embedding");
    assert!(!request.contains("Juniper"), "{request}");
    // Nor does the text of Search count for the chat provider that replaced
    // it while the question was open.
    let shown = consent();
    let accept = |text: &str| {
        let text = format!("--expect-consent={text}");
        let args = [
            "--json",
            "providers",
            "enable",
            "acorn-http",
            "--accept",
            &text,
        ];
        let (code, out, _) = f.run(&args);
        let config = Config::load(&f.data_dir()).unwrap();
        let listed = config.provider("acorn-http").unwrap().word_list;
        (code, out.contains("consent_required"), listed)
    };
    assert_eq!(accept(&search), (1, true, false));
    assert_eq!(accept(&shown), (0, false, true));
    assert!(
        enable("llm").1.contains("Juniper"),
        "the text for chat names it"
    );
}

/// An approval names its recipients. A provider that is put in front, or that
/// `models.toml` brings back, gets nothing, neither what waits nor what is
/// saved next, until the user switches it on again; nor does anyone when the
/// file holds a word the switch did not write.
#[test]
fn recorded_meetings_never_go_to_a_provider_the_user_did_not_approve() {
    const ENTRY: &str = "[[provider]]\nid = \"local-http\"\nname = \"Second server\"\n\
        vendor = \"a second test server\"\nruntime = \"openai-compatible-http\"\n\
        endpoint = \"chat/completions\"\n";
    for change in ["preferred", "restored", "off", ""] {
        let [(first, a), (second, b)] = std::array::from_fn(|_| {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            server.set_nonblocking(true).unwrap();
            let base = format!("http://{}/v1", server.local_addr().unwrap());
            (server, base)
        });
        let f = Fixture::new();
        let id = recorded_meeting(&f, a);
        let registry = f.data_dir().join("models.toml");
        Config::update(&f.data_dir(), |config| {
            let mut provider = config.providers["openai-http"].clone();
            provider.base_url = Some(b);
            config.providers.insert("local-http".into(), provider);
            if change == "preferred" {
                config.profile.llm = vec!["openai-http".into()];
            }
            Ok(())
        })
        .unwrap();
        if change == "preferred" {
            std::fs::write(&registry, ENTRY).unwrap();
        }
        let on = ["settings", "automatic-summaries", "--recorded", "on"];
        let approved = f.json(&on);
        assert_eq!(approved["recorded_meetings"], true, "{approved}");
        assert!(!approved["providers"].to_string().contains("Second server"));
        assert!(f.json(&["reprocess", &id])["enrichment"]["queued"].is_array());

        match change {
            // MCP `prefer_provider` runs this command.
            "preferred" => drop(f.json(&["providers", "prefer", "local-http"])),
            "restored" => std::fs::write(&registry, ENTRY).unwrap(),
            word => drop(
                Config::update(&f.data_dir(), |config| {
                    config.auto_enrich_recorded_opt_in = Some(word.into());
                    Ok(())
                })
                .unwrap(),
            ),
        }
        f.json(&["queue", "work"]);
        let answer = f.json(&["reprocess", &id]);
        assert!(answer["enrichment"].is_null(), "{change:?}: {answer}");
        f.json(&["queue", "work"]);
        for server in [&first, &second] {
            assert_eq!(
                server.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "{change:?}"
            );
        }
        let now = f.json(&["settings", "automatic-summaries"]);
        assert_eq!(now["recorded_meetings"], false, "{change:?}: {now}");
        let named = now["providers"][0].as_str().unwrap();
        let joined = matches!(change, "preferred" | "restored");
        assert_eq!(named.starts_with("Second server"), joined, "{now}");
        assert_eq!(f.json(&on)["recorded_meetings"], true);
        assert!(f.json(&["reprocess", &id])["enrichment"]["queued"].is_array());
    }
}

/// A command line tool can name its server in an argument. With another one
/// there, the same tool gets nothing until the user switches it on again. One
/// without a name is shown by its ID.
#[cfg(unix)]
#[test]
fn recorded_meetings_never_go_to_another_server_of_the_same_tool() {
    let f = Fixture::new();
    let id = recorded_meeting(&f, "http://127.0.0.1:9/v1".into());
    let (bin, sent) = (f.tmp.path().join("fakebin"), f.tmp.path().join("sent"));
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\n\
         case \"$1\" in --version) echo 'tool 1.0.0'; exit 0;; --help) echo '  -p'; exit 0;; esac\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         cat > /dev/null\n\
         printf '%s\\n' '{{\"summary\":\"Synthetic.\",\"topics\":[],\"keywords\":[],\"tags\":[],\"decisions\":[],\"actions\":[]}}'\n",
        sent.display()
    );
    broscribe_platform::fakes::write_script(&bin.join("synthetic-tool"), script);
    let server = |name: &str| {
        let entry = format!(
            "[[provider]]\nid = \"synthetic-tool\"\nname = \" \"\nvendor = \"Nobody\"\n\
             runtime = \"agent-cli\"\nbinary = \"synthetic-tool\"\nprompt_transport = \"stdin\"\n\
             args = [{{ flag = \"-p\", need = \"required\" }}]\n\
             trailing_args = [\"--server\", \"{name}\"]\n"
        );
        std::fs::write(f.data_dir().join("models.toml"), entry).unwrap();
    };
    let sent_to = |name: &str| {
        let sent = std::fs::read_to_string(&sent).unwrap_or_default();
        sent.matches(&format!("--server {name}")).count()
    };
    let summarize = || {
        // As for a new recording: nothing summarized yet.
        f.library()
            .write(|tx| {
                let mut meeting = tx.load_meeting(&MeetingId::parse(&id)?)?;
                meeting.enrichment = None;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let queued = f.json(&["reprocess", &id])["enrichment"]["queued"].is_array();
        // A queued job looks for tools on the PATH of its process.
        let work = std::process::Command::new(env!("CARGO_BIN_EXE_broscribe"))
            .args(["--json", "--library"])
            .arg(f.library().root())
            .args(["queue", "work"])
            .env("BROSCRIBE_DATA_DIR", f.data_dir())
            .env("HOME", f.tmp.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        assert!(work.status.success(), "{work:?}");
        queued
    };
    server("a");
    f.json(&["providers", "enable", "synthetic-tool", "--accept"]);
    f.json(&["providers", "disable", "openai-http"]);
    let on = ["settings", "automatic-summaries", "--recorded", "on"];
    assert_eq!(
        f.json(&on)["providers"],
        serde_json::json!(["synthetic-tool"])
    );
    assert!(summarize());
    assert_eq!((sent_to("a"), sent_to("b")), (1, 0));

    server("b");
    let queued = summarize();
    assert_eq!((queued, sent_to("a"), sent_to("b")), (false, 1, 0));
    let now = f.json(&["settings", "automatic-summaries"]);
    assert_eq!(now["recorded_meetings"], false, "{now}");
    f.json(&on);
    assert!(summarize());
    assert_eq!((sent_to("a"), sent_to("b")), (1, 1));
}

/// Reprocessing a recorded meeting follows the setting for recorded meetings,
/// never the one for imports.
#[test]
fn reprocess_summarizes_a_recorded_meeting_only_when_that_is_on() {
    let f = Fixture::new();
    let id = recorded_meeting(&f, "http://127.0.0.1:9/v1".into());
    for recorded in [false, true] {
        switch_recorded_summaries(&f.data_dir(), recorded);
        let queued = &f.json(&["reprocess", &id])["enrichment"]["queued"];
        assert_eq!(queued.is_array(), recorded, "{queued}");
    }
}

/// What counts is the approval while the transcript was saved: one switched on
/// while Search still embeds that transcript is for later ones.
#[test]
fn reprocess_never_sends_a_transcript_saved_while_that_was_off() {
    use super::mcp::{gated_embedding_server, use_embedding_server};
    let provider = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let f = Fixture::new();
    let base = format!("http://{}/v1", provider.local_addr().unwrap());
    let id = recorded_meeting(&f, base);
    let (search, _server, arrived, release) = gated_embedding_server();
    use_embedding_server(&f.data_dir(), search);
    let data = f.data_dir();
    let switch = std::thread::spawn(move || {
        arrived
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("Search embeds the saved transcript");
        switch_recorded_summaries(&data, true);
        release.send(()).unwrap();
    });
    let answer = f.json(&["reprocess", &id]);
    switch.join().unwrap();
    assert!(answer["enrichment"].is_null(), "{answer}");
    f.json(&["queue", "work"]);
    assert_eq!(
        provider.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

/// CL03: `reprocess` runs through the meeting's leased `reprocess` job (a
/// finished run leaves no job behind), and a reprocessing already queued
/// for the meeting refuses the synchronous one (`library_busy`) instead of
/// running both or replacing the queued request.
#[test]
fn reprocess_runs_leased_and_excludes_a_queued_reprocessing() {
    use broscribe_core::queue::JobState;
    use broscribe_core::queue::REPROCESS_KIND;

    let f = Fixture::new();
    let id = import_one(&f, "reprocess.wav");
    let v = f.json(&["reprocess", &id]);
    assert!(v.get("queued").is_none(), "{v}");
    assert_eq!(v["meeting_id"], id.as_str(), "{v}");
    let queue = Queue::open(f.lib()).unwrap();
    assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());

    // A queued reprocessing request for the worker.
    let lib = f.library();
    lib.write(|tx| {
        queue.enqueue(
            tx,
            REPROCESS_KIND,
            &id,
            serde_json::json!({ "meeting_id": id, "asr_only": true }),
        )
    })
    .unwrap();
    drop(lib);
    let (code, v) = json_fail(&f, &["reprocess", &id]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "library_busy", "{v}");
    let jobs = queue.list(REPROCESS_KIND).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, JobState::Queued, "{:?}", jobs[0]);
    // The queued request is left as it was, never replaced by this one.
    assert_eq!(jobs[0].input["asr_only"], true, "{}", jobs[0].input);
}

#[test]
fn reprocess_queue_pins_the_speech_models_across_settings_changes() {
    use broscribe_core::queue::REPROCESS_KIND;
    use broscribe_pipeline::reprocess::{SpeechProfile, profile_named};

    for name in [None, Some("whisper-small")] {
        let f = Fixture::new();
        let id = import_one(&f, "reprocess-pinned.wav");
        let queue = Queue::open(f.lib()).unwrap();
        let mut settings = Config::load(&f.data_dir()).unwrap();
        let choices = f.json(&["models", "list"]);
        let stale = choices["active_speech_profile"]["speech_profile_fingerprint"]
            .as_str()
            .unwrap();
        settings.profile.asr = "synthetic-selected-asr".into();
        settings.save(&f.data_dir()).unwrap();

        let (code, v) = json_fail(
            &f,
            &[
                "reprocess",
                &id,
                "--queue",
                "--expect-speech-profile",
                stale,
            ],
        );
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (1, Some("preview_changed"))
        );
        let (code, v) = json_fail(&f, &["reprocess", &id, "--queue", "--profile", "unknown"]);
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (1, Some("invalid_input"))
        );
        assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());

        let resolved = SpeechProfile::from(&profile_named(&settings.profile, name).unwrap());
        let mut args = vec!["reprocess", &id, "--queue"];
        if let Some(name) = name {
            let choice = choices["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == name)
                .unwrap();
            let fingerprint = choice["speech_profile_fingerprint"].as_str().unwrap();
            args.extend(["--profile", name, "--expect-speech-profile", fingerprint]);
        }
        let v = f.json(&args);
        assert_eq!(v["queued"], true);
        assert_eq!(v["meeting_id"], id);
        assert_eq!(v["agent_notified"], false);
        let jobs = queue.list(REPROCESS_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        let job = &jobs[0];
        assert_eq!(v["job_id"], job.id.as_str());
        assert_eq!(
            v["speech_profile"],
            serde_json::to_value(&resolved).unwrap()
        );
        assert_eq!(job.input["speech_profile"], v["speech_profile"]);
        assert_eq!(job.input["profile"].as_str(), name);

        settings.profile.vad = "synthetic-new-vad".into();
        settings.profile.asr = "synthetic-new-asr".into();
        settings.profile.diarization = "synthetic-new-diarization".into();
        settings.profile.speaker_embedding = "synthetic-new-embedding".into();
        settings.save(&f.data_dir()).unwrap();
        f.json(&["queue", "work"]);
        let meeting = f
            .library()
            .load_meeting(&MeetingId::parse(&id).unwrap())
            .unwrap();
        assert_eq!(meeting.models.vad.as_deref(), Some(resolved.vad.as_str()));
        assert_eq!(meeting.models.asr.as_deref(), Some(resolved.asr.as_str()));
        assert_eq!(
            meeting.models.diarization.as_deref(),
            Some(resolved.diarization.as_str())
        );
        assert_eq!(
            meeting.models.speaker_embedding.as_deref(),
            Some(resolved.speaker_embedding.as_str())
        );
        assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());
    }
}

/// `reprocess --lang`: a language the chosen model takes is queued, one it
/// ignores is queued with a note, and one it does not know queues nothing.
#[test]
fn reprocess_checks_the_language_against_the_chosen_model() {
    use broscribe_core::queue::REPROCESS_KIND;

    let f = Fixture::new();
    let id = import_one(&f, "reprocess-language.wav");
    // The app offers what this list names.
    let models = f.json(&["models", "list"]);
    let choices = |id: &str| {
        let mut rows = models["models"].as_array().unwrap().iter();
        rows.find(|row| row["id"] == id).unwrap()["language_choices"].clone()
    };
    let whisper = choices("whisper-small");
    let whisper = whisper.as_array().unwrap();
    assert!(whisper.contains(&"he".into()) && !whisper.contains(&"yue".into()));
    assert!(!whisper.contains(&"*".into()));
    assert!(choices("parakeet-tdt-0.6b-v3").is_null());

    let queue = Queue::open(f.lib()).unwrap();
    for (profile, lang) in [
        ("cohere-transcribe-2.0-nano", "hi"),
        ("whisper-small", "tlh"),
        ("whisper-small", "yue"),
        ("whisper-small", "Portuguese"),
        ("default", "ja"),
    ] {
        let args = [
            "reprocess",
            &id,
            "--queue",
            "--profile",
            profile,
            "--lang",
            lang,
        ];
        let (_, v) = json_fail(&f, &args);
        assert_eq!(v["error"]["code"], "invalid_input", "{profile} {lang}: {v}");
    }
    // Without its registry entry nobody knows what the active model can do.
    let mut settings = Config::load(&f.data_dir()).unwrap();
    let active = std::mem::replace(&mut settings.profile.asr, "synthetic-missing-asr".into());
    settings.save(&f.data_dir()).unwrap();
    let (_, v) = json_fail(&f, &["reprocess", &id, "--queue", "--lang", "pt-BR"]);
    assert_eq!(v["error"]["code"], "model_missing", "{v}");
    settings.profile.asr = active;
    settings.save(&f.data_dir()).unwrap();
    assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());

    for (profile, lang, saved, ignored) in [
        ("whisper-small", "PT-br", &["pt-BR"][..], false),
        ("default", "Auto", &[], false),
        ("default", "pt-PT", &["pt-PT"], true),
    ] {
        let v = f.json(&[
            "reprocess",
            &id,
            "--queue",
            "--profile",
            profile,
            "--lang",
            lang,
        ]);
        let notes = v["notes"].as_array().unwrap();
        assert_eq!(notes.len(), usize::from(ignored), "{notes:?}");
        if ignored {
            assert!(
                notes[0].as_str().unwrap().contains("no effect"),
                "{notes:?}"
            );
        }
        f.json(&["queue", "work"]);
        let id = MeetingId::parse(&id).unwrap();
        let meeting = f.library().load_meeting(&id).unwrap();
        let languages: Vec<_> = meeting.languages.iter().map(|l| l.lang.as_str()).collect();
        assert_eq!(languages, saved);
    }
}

#[test]
fn templates_run_queue_holds_one_job_per_meeting_and_template() {
    use broscribe_core::queue::{JobId, TEMPLATE_KIND};

    let f = Fixture::new();
    let id = import_one(&f, "templates.wav");
    let queue = Queue::open(f.lib()).unwrap();
    let run = |template: &str| {
        json_fail(
            &f,
            &[
                "templates",
                "run",
                &id,
                template,
                "--queue",
                "--provider",
                "claude-cli",
            ],
        )
    };

    // Without consent nothing is queued.
    let (code, v) = run("bant");
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    assert!(queue.list(TEMPLATE_KIND).unwrap().is_empty());

    f.json(&["providers", "enable", "claude-cli", "--accept"]);
    let (code, v) = run("no-such-template");
    assert_eq!(
        (code, &v["error"]["code"]),
        (1, &Value::from("not_found")),
        "{v}"
    );
    let (code, _) = json_fail(&f, &["templates", "run", &id, "bant", "--model", "m-1"]);
    assert_eq!(code, 2, "a model needs its provider");

    let v = f.json(&[
        "templates",
        "run",
        &id,
        "bant",
        "--queue",
        "--provider",
        "claude-cli",
        "--model",
        "chosen-1",
    ]);
    assert_eq!(v["queued"], true, "{v}");
    let job = queue
        .get(&JobId::parse(v["job_id"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(job.kind, TEMPLATE_KIND);
    assert_eq!(job.input["meeting_id"], id.as_str());
    assert_eq!(job.input["template_id"], "bant");
    assert_eq!(job.input["provider"], "claude-cli");
    assert_eq!(job.input["model"], "chosen-1");

    // One reservation per (meeting, template): the same template is busy,
    // another one queues beside it.
    let (code, v) = run("bant");
    assert_eq!(
        (code, &v["error"]["code"]),
        (1, &Value::from("library_busy")),
        "{v}"
    );
    let other = f.json(&[
        "templates",
        "run",
        &id,
        "meeting-notes",
        "--queue",
        "--provider",
        "claude-cli",
    ]);
    assert_eq!(other["queued"], true, "{other}");
    assert_eq!(queue.list(TEMPLATE_KIND).unwrap().len(), 2);

    // `queue status` names jobs by what they do.
    let status = f.json(&["queue", "status"]);
    let labels: Vec<&str> = status["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["kind"] == TEMPLATE_KIND)
        .map(|j| j["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels.len(), 2, "{status}");
    assert!(
        labels.iter().all(|l| l.starts_with("Running ")),
        "{labels:?}"
    );
    // Their place in line: the later one waits behind the earlier one.
    let ahead: Vec<u64> = status["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["kind"] == TEMPLATE_KIND)
        .map(|j| j["jobs_ahead"].as_u64().unwrap())
        .collect();
    assert_eq!(ahead[1], ahead[0] + 1, "{status}");
    let (code, human, _) = f.run(&["queue", "status"]);
    assert_eq!(code, 0);
    assert!(human.contains("Running "), "{human}");
    assert!(!human.contains(&format!("  {TEMPLATE_KIND} ")), "{human}");

    // No result yet.
    let (code, v) = json_fail(&f, &["templates", "result", &id, "bant"]);
    assert_eq!(
        (code, &v["error"]["code"]),
        (1, &Value::from("not_found")),
        "{v}"
    );
}

#[test]
fn transcript_attribute_names_lines_and_refuses_stale_or_bad_input() {
    let f = Fixture::new();
    let id = import_one(&f, "lines.wav");
    let t = f.json(&["transcript", &id]);
    let segs = t["segments"].as_array().unwrap();
    assert!(!segs.is_empty(), "{t}");
    for s in segs {
        assert_eq!(s["attribution"], "speaker", "{s}");
        assert!(s.get("person_id").is_some() && s.get("person_name").is_some());
    }
    let first = segs[0]["id"].as_u64().unwrap().to_string();
    let speaker = segs[0]["speaker"].clone();

    let v = f.json(&[
        "transcript",
        "attribute",
        &id,
        "--segment",
        &first,
        "--segment",
        &first,
        "--person",
        "Ida Invented",
    ]);
    let person_id = v["person_id"].as_str().unwrap().to_owned();
    assert_eq!(
        v,
        serde_json::json!({
            "meeting_id": id,
            "segments": [first.parse::<u32>().unwrap()],
            "person_id": person_id,
        })
    );
    let t = f.json(&["transcript", &id]);
    let line = &t["segments"][0];
    assert_eq!(line["attribution"], "line");
    assert_eq!(line["person_id"], person_id.as_str());
    assert_eq!(line["person_name"], "Ida Invented");
    assert_eq!(line["speaker"], speaker, "the speaker is unchanged");
    let (code, text, err) = f.run(&["transcript", &id]);
    assert_eq!(code, 0, "{err}");
    assert!(
        text.lines().next().unwrap().contains("] Ida Invented: "),
        "{text}"
    );
    // The person filter finds the corrected line.
    let only = f.json(&["transcript", &id, "--speaker", "Ida Invented"]);
    assert_eq!(only["segments"].as_array().unwrap().len(), 1);

    // Refusals: unknown segment, unknown e-mail, missing or conflicting
    // choices (usage errors), nothing changed by any of them.
    let (code, v) = json_fail(
        &f,
        &[
            "transcript",
            "attribute",
            &id,
            "--segment",
            "9999",
            "--clear",
        ],
    );
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("reload"));
    let (code, v) = json_fail(
        &f,
        &[
            "transcript",
            "attribute",
            &id,
            "--segment",
            &first,
            "--person",
            "nobody@example.invalid",
        ],
    );
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "not_found", "{v}");
    for args in [
        &[
            "transcript",
            "attribute",
            id.as_str(),
            "--segment",
            first.as_str(),
        ][..],
        &[
            "transcript",
            "attribute",
            id.as_str(),
            "--segment",
            first.as_str(),
            "--person",
            "X",
            "--clear",
        ][..],
        &["transcript", "attribute", id.as_str(), "--clear"][..],
    ] {
        let (code, _) = json_fail(&f, args);
        assert_eq!(code, 2, "{args:?}");
    }
    assert_eq!(
        f.json(&["transcript", &id])["segments"][0]["person_id"],
        person_id.as_str()
    );

    let v = f.json(&[
        "transcript",
        "attribute",
        &id,
        "--segment",
        &first,
        "--clear",
    ]);
    assert_eq!(v["person_id"], Value::Null, "{v}");
    assert_eq!(
        f.json(&["transcript", &id])["segments"][0]["attribution"],
        "speaker"
    );
}

#[cfg(unix)]
fn install_grok_listing(f: &mut Fixture) -> PathBuf {
    let bin = f.tmp.path().join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let calls = f.tmp.path().join("calls");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nprintf '* g-2 (default)\\n- g-1\\n'\n",
        calls.display()
    );
    let grok = bin.join("grok");
    broscribe_platform::fakes::write_script(&grok, script);
    f.deps.agents.search = broscribe_models::llm::SearchPaths::new(vec![bin]);
    calls
}

#[cfg(unix)]
#[test]
fn providers_models_lists_only_with_consent() {
    let mut f = Fixture::new();
    let calls = install_grok_listing(&mut f);

    let (code, v) = json_fail(&f, &["providers", "models", "grok-cli"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "consent_required", "{v}");
    assert!(!calls.exists(), "nothing ran without consent");

    f.json(&["providers", "enable", "grok-cli", "--accept"]);
    let v = f.json(&["providers", "models", "grok-cli"]);
    assert_eq!(
        v,
        serde_json::json!({
            "provider": "grok-cli",
            "source": "cli",
            "configured_model": null,
            "models": [
                {"id": "g-2", "name": null, "default": true},
                {"id": "g-1", "name": null, "default": false},
            ],
            "default_resolved": null,
        })
    );
    assert_eq!(std::fs::read_to_string(&calls).unwrap(), "models\n");
    let (code, text, err) = f.run(&["providers", "models", "grok-cli"]);
    assert_eq!(code, 0, "{err}");
    assert!(text.contains("g-2  (default)"), "{text}");

    // No listing for this provider: says so and runs nothing.
    std::fs::write(
        f.data_dir().join("models.toml"),
        "[[provider]]\nid = \"custom-cli\"\nname = \"Custom\"\nvendor = \"Nobody\"\n\
         runtime = \"agent-cli\"\nbinary = \"custom\"\n",
    )
    .unwrap();
    f.json(&["providers", "enable", "custom-cli", "--accept"]);
    let v = f.json(&["providers", "models", "custom-cli"]);
    assert_eq!(v["source"], "none");
    assert_eq!(v["models"], serde_json::json!([]));

    let (code, v) = json_fail(&f, &["providers", "models", "openai-embeddings"]);
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "invalid_input", "{v}");
    let (code, v) = json_fail(&f, &["providers", "models", "no-such-provider"]);
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "not_found", "{v}");
}

/// A meeting whose enrichment came from `provider`, written through core
/// and indexed.
#[cfg(unix)]
fn seed_enrichment(
    lib: &Library,
    at: &str,
    provider: &str,
    requested: Option<&str>,
    model: &str,
    reported: bool,
) {
    use broscribe_core::index::Index;
    use broscribe_core::schema::{Meeting, Source};

    let started = chrono::DateTime::parse_from_rfc3339(at).unwrap();
    let mut m = Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, started);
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
    lib.write(|tx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        Index::open(tx.root())?.upsert_meeting(tx, &m)
    })
    .unwrap();
}

#[cfg(unix)]
#[test]
fn providers_models_shows_what_requests_last_resolved_to() {
    let mut f = Fixture::new();
    install_grok_listing(&mut f);
    f.json(&["providers", "enable", "grok-cli", "--accept"]);

    // No library yet: no hints, no error.
    let v = f.json(&["providers", "models", "grok-cli"]);
    assert_eq!(v["default_resolved"], Value::Null, "{v}");
    assert!(v["models"][0].get("resolved").is_none(), "{v}");

    let lib = Library::open(f.lib()).unwrap();
    let seed = |at, provider, requested, model, reported| {
        seed_enrichment(&lib, at, provider, requested, model, reported)
    };
    seed(
        "2026-11-10T10:00:00-03:00",
        "grok-cli",
        None,
        "g-2-old",
        true,
    );
    seed(
        "2026-11-12T10:00:00-03:00",
        "grok-cli",
        None,
        "g-2-build",
        true,
    );
    seed(
        "2026-11-11T10:00:00-03:00",
        "grok-cli",
        Some("g-1"),
        "g-1-0915",
        true,
    );
    // Requested only (nothing reported), and another provider: no hints.
    seed(
        "2026-11-13T10:00:00-03:00",
        "grok-cli",
        Some("g-2"),
        "g-2",
        false,
    );
    seed(
        "2026-11-14T10:00:00-03:00",
        "claude-cli",
        None,
        "other-m",
        true,
    );

    let v = f.json(&["providers", "models", "grok-cli"]);
    assert_eq!(v["default_resolved"], "g-2-build", "{v}");
    assert_eq!(
        v["models"],
        serde_json::json!([
            {"id": "g-2", "name": null, "default": true},
            {"id": "g-1", "name": null, "default": false, "resolved": "g-1-0915"},
        ])
    );
    let (code, text, err) = f.run(&["providers", "models", "grok-cli"]);
    assert_eq!(code, 0, "{err}");
    assert!(text.contains("g-1  (last run: g-1-0915)"), "{text}");
    assert!(
        text.contains("Provider default last ran as g-2-build"),
        "{text}"
    );
}

#[test]
fn providers_models_asks_an_http_server_with_the_stored_key() {
    let f = Fixture::new();
    let (port, server) =
        serve_once(r#"{"object":"list","data":[{"id":"local-a"},{"id":"local-b"}]}"#.into());
    let address = format!("http://127.0.0.1:{port}/v1");
    f.json(&[
        "providers",
        "configure",
        "openai-http",
        "--base-url",
        &address,
        "--model",
        "local-a",
    ]);
    f.json(&["providers", "enable", "openai-http", "--accept"]);
    f.deps
        .secrets
        .set("provider/openai-http/api_key", "sk-synthetic-models")
        .unwrap();

    let (code, out, err) = f.run(&["--json", "providers", "models", "openai-http"]);
    assert_eq!(code, 0, "{out}{err}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["source"], "api");
    assert_eq!(v["configured_model"], "local-a");
    assert_eq!(v["models"][1]["id"], "local-b");
    assert!(!out.contains("sk-synthetic") && !err.contains("sk-synthetic"));
    let request = server.join().unwrap();
    let (head, _) = request.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("GET /v1/models "), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer sk-synthetic-models")
    );
}

fn model_of(v: &Value) -> (Value, Value, Value) {
    (
        v["model"].clone(),
        v["requested_model"].clone(),
        v["model_reported"].clone(),
    )
}

/// `providers test` names the model that answered only when the provider
/// reported one or was given one: an agent CLI whose help lacks the model
/// flag runs its own default, whatever model is configured, and the reply
/// names none (SET-63).
#[cfg(unix)]
#[test]
fn providers_test_names_only_the_model_that_ran() {
    let mut f = Fixture::new();
    let bin = f.tmp.path().join("fakebin");
    std::fs::create_dir_all(&bin).unwrap();
    let reply = r#"{"modelUsage":{"synthetic-reported-1":{"outputTokens":3}},"structured_output":{"summary":"S1 and S2 move the picnic to Saturday.","topics":[],"keywords":[],"tags":[],"decisions":[],"actions":[]}}"#;
    let flags = "  -p, --print\n  --json-schema <s>\n  --tools <t>";
    for (name, help) in [
        ("flagless", flags.to_owned()),
        ("flagged", format!("{flags}\n  --model <m>")),
    ] {
        let script = format!(
            "#!/bin/sh\n\
             case \"$1\" in --version) echo '{name} 1.0.0'; exit 0;; esac\n\
             for a in \"$@\"; do case \"$a\" in --help) printf '%s\\n' '{help}'; exit 0;; esac; done\n\
             printf '%s\\n' \"$@\" > '{argv}'\n\
             cat > /dev/null\n\
             printf '%s\\n' '{reply}'\n",
            argv = f.tmp.path().join(format!("{name}.argv")).display(),
        );
        let path = bin.join(name);
        broscribe_platform::fakes::write_script(&path, script);
    }
    f.deps.agents.search =
        broscribe_models::llm::SearchPaths::new(vec![bin, "/usr/bin".into(), "/bin".into()]);
    let entry = |id: &str, binary: &str, extra: &str| {
        format!(
            "[[provider]]\nid = \"{id}\"\nname = \"Synthetic {id}\"\nvendor = \"Nobody\"\n\
             runtime = \"agent-cli\"\nbinary = \"{binary}\"\nprompt_transport = \"stdin\"\n\
             output_keys = [\"structured_output\"]\nmodel_args = [\"--model\", \"{{model}}\"]\n\
             {extra}args = [\n\
               {{ flag = \"-p\", need = \"required\" }},\n\
               {{ flag = \"--json-schema\", values = [\"{{schema}}\"], need = \"required\" }},\n\
               {{ flag = \"--tools\", values = [\"\"], need = \"safety\" }},\n\
             ]\n\n"
        )
    };
    let reports = "reported_model = { json_object = \"modelUsage\", rank_by = \"outputTokens\" }\n";
    let data = f.data_dir();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join(broscribe_models::registry::USER_REGISTRY_FILE),
        [
            entry("synthetic-flagless", "flagless", ""),
            entry("synthetic-flagged", "flagged", ""),
            entry("synthetic-reporting", "flagged", reports),
        ]
        .concat(),
    )
    .unwrap();
    let ids = [
        "synthetic-flagless",
        "synthetic-flagged",
        "synthetic-reporting",
    ];
    for id in ids {
        f.json(&["providers", "enable", id, "--accept"]);
    }
    let mut config = Config::load(&data).unwrap();
    for id in ids {
        config.providers.get_mut(id).unwrap().model = Some("synthetic-configured".into());
    }
    config.save(&data).unwrap();
    let argv = |name: &str| std::fs::read_to_string(f.tmp.path().join(format!("{name}.argv")));

    // The help lacks --model and the entry reads no report: the CLI runs
    // its own default and the reply names no model, though one is
    // configured.
    let v = f.json(&["providers", "test", "synthetic-flagless"]);
    assert_eq!(v["ok"], true, "{v}");
    let flagless = argv("flagless").unwrap();
    assert!(
        !flagless.contains("--model") && !flagless.contains("synthetic-configured"),
        "{flagless}"
    );
    assert_eq!(
        model_of(&v),
        (Value::Null, Value::Null, Value::Bool(false)),
        "{v}"
    );
    let (code, text, err) = f.run(&["providers", "test", "synthetic-flagless"]);
    assert_eq!(code, 0, "{err}");
    assert!(text.contains(": ok — a valid reply in "), "{text}");

    // Given --model, with no report read: the requested model.
    let v = f.json(&["providers", "test", "synthetic-flagged"]);
    assert!(
        argv("flagged")
            .unwrap()
            .contains("--model\nsynthetic-configured\n")
    );
    assert_eq!(
        model_of(&v),
        (
            Value::String("synthetic-configured".into()),
            Value::String("synthetic-configured".into()),
            Value::Bool(false)
        ),
        "{v}"
    );

    // Given --model and read the report: the reported model.
    let v = f.json(&["providers", "test", "synthetic-reporting"]);
    assert_eq!(
        model_of(&v),
        (
            Value::String("synthetic-reported-1".into()),
            Value::String("synthetic-configured".into()),
            Value::Bool(true)
        ),
        "{v}"
    );
    let (code, text, err) = f.run(&["providers", "test", "synthetic-reporting"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        text.contains("a valid reply from synthetic-reported-1 in "),
        "{text}"
    );
}

/// A loopback server answering one request with `body`; joining it gives
/// that request (head and body).
fn serve_once(body: String) -> (u16, std::thread::JoinHandle<String>) {
    serve_once_with(body, || {})
}

fn serve_once_with(
    body: String,
    on_request: impl FnOnce() + Send + 'static,
) -> (u16, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || answer_request(&listener, &body, |_| on_request()));
    (port, server)
}

fn serve_requests(
    count: usize,
    body: String,
    on_each: impl Fn(usize, &str) + Send + 'static,
) -> (u16, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::with_capacity(count);
        for idx in 0..count {
            requests.push(answer_request(&listener, &body, |request| {
                on_each(idx, request)
            }));
        }
        requests
    });
    (port, server)
}

/// Run the hook after reading the entire request, before sending the JSON reply.
fn answer_request(
    listener: &std::net::TcpListener,
    body: &str,
    on_request: impl FnOnce(&str),
) -> String {
    use std::io::{BufRead, BufReader, Read, Write};

    let skip_get_probes = body.contains("\"choices\"");
    loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        let mut len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            request.push_str(&line);
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        if skip_get_probes && request.starts_with("GET ") {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            continue;
        }
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).unwrap();
        request.push_str(&String::from_utf8(payload).unwrap());
        on_request(&request);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(reply.as_bytes()).unwrap();
        return request;
    }
}

fn enable_http(f: &Fixture, id: &str, port: u16) {
    use broscribe_core::config::ProviderConfig;
    Config::update(&f.data_dir(), |config| {
        config.providers.insert(
            id.into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(format!("http://127.0.0.1:{port}/private-path")),
                ..Default::default()
            },
        );
        if id == "openai-embeddings" {
            config.profile.text_embedding = id.into();
        }
        Ok(())
    })
    .unwrap();
}

fn pending_rewrite(f: &Fixture) -> broscribe_core::dictation::DictationEntry {
    use broscribe_core::dictation::*;
    let now = broscribe_core::schema::now();
    DictationStore::new(&f.data_dir())
        .append(
            DictationEntry {
                schema_version: DictationEntry::SCHEMA_VERSION,
                id: DictationId::generate(),
                created_at: now,
                target_app: None,
                text: "Bonjour.".into(),
                original_text: Some("Hello.".into()),
                source_language: Some("en".into()),
                target_language: Some("fr".into()),
                ai_rewritten: false,
                stage: Some(DictationStage::AwaitingRewrite),
                audio_file: None,
                audio_expires_at: None,
                rewrite_review: None,
                audio_sha256: None,
                outcome: DictationDeliveryRecord::SavedOnly {
                    reason: Some("Interrupted".into()),
                },
            },
            None,
            now,
        )
        .unwrap()
}

#[test]
fn glossary_import_requires_selected_file_lines_and_never_extends_the_word_list() {
    let f = Fixture::new();
    let path = f.tmp.path().join("in/terms.tsv");
    std::fs::write(
        &path,
        "preferred\tvariant\nTestTerm\ttest term\nOther\tother",
    )
    .unwrap();
    let list = ["dictate", "spelling", "list"];
    let preview = ["dictate", "spelling", "import", path.to_str().unwrap()];
    let apply = [&preview[..], &["--spec-stdin"]].concat();
    let words = ["settings", "word-list"];
    let original = f.json(&words);
    let shown = f.json(&preview);
    assert_eq!(shown["rows"][0]["status"], "new");
    assert_eq!(f.json(&list), serde_json::json!([]));
    let spec = serde_json::json!({"revision": shown["revision"], "selected":[2]}).to_string();
    let result = f.json_stdin(&apply, &spec);
    assert_eq!(result["added"], 1);
    assert_ne!(f.run_stdin(&apply, &spec).0, 0);
    assert_eq!(f.json(&preview)["rows"][0]["status"], "duplicate");
    assert_eq!(
        f.json(&list),
        serde_json::json!([{"heard":"test term","written":"TestTerm","batch":result["batch"]}])
    );
    assert_eq!(f.json(&words), original);
    let batch = result["batch"].as_str().unwrap();
    assert_eq!(
        f.json(&["dictate", "spelling", "undo-import", batch])["removed"],
        1
    );
    assert_eq!(f.json(&list), serde_json::json!([]));
}

#[test]
fn approved_spellings_apply_only_selected_hits_and_reject_stale_previews() {
    use broscribe_core::schema::{Meeting, ProcessingStatus, Segment, Source, now};
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let mut m = Meeting::new(MeetingId::random(), Source::Import, now());
    m.processing.status = ProcessingStatus::Done;
    m.duration_s = 5.0;
    let original = "café x café x café";
    let padding = "x".repeat(broscribe_core::ops::MAX_SEGMENT_TEXT_BYTES - " café".len());
    m.segments = vec![
        Segment::new(2, "mic", None, 4., 5., "later café"),
        Segment::new(1, "mic", None, 0., 1., original),
        Segment::new(3, "mic", None, 1., 2., "café  twice"),
        Segment::new(4, "mic", None, 2., 3., "café twin"),
        Segment::new(5, "mic", None, 2., 3., "café twin"),
        Segment::new(6, "mic", None, 3., 4., "café"),
        Segment::new(7, "mic", None, 3., 4., "CaféGrande"),
        Segment::new(8, "mic", None, 3., 4., format!("{padding} café")),
    ];
    broscribe_core::ops::with_index(&lib, |tx, index| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        index.upsert_meeting(tx, &m)
    })
    .unwrap();
    let pair = r#"{"heard":"café","written":"CaféGrande"}"#;
    let add = ["dictate", "spelling", "add", "--spec-stdin"];
    f.json_stdin(&add, pair);
    let preview = f.json(&["dictate", "spelling", "preview", m.id.as_str()]);
    let segments: Vec<_> = preview["occurrences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["segment_id"].as_u64().unwrap())
        .collect();
    assert_eq!(segments, [1, 1, 1, 2]);
    let apply = [
        "dictate",
        "spelling",
        "apply",
        m.id.as_str(),
        "--spec-stdin",
    ];
    let selection = |selected: &[usize]| {
        serde_json::json!({"revision":preview["revision"],"selected": selected}).to_string()
    };
    for invalid in [&[][..], &[0], &[1, 5]] {
        assert_ne!(f.run_stdin(&apply, &selection(invalid)).0, 0);
    }
    let spec = selection(&[1, 3]);
    f.json_stdin(&["dictate", "spelling", "remove", "--spec-stdin"], pair);
    assert_ne!(f.run_stdin(&apply, &spec).0, 0);
    assert_eq!(lib.load_meeting(&m.id).unwrap().segments[1].text, original);
    f.json_stdin(&add, pair);
    assert_eq!(f.json_stdin(&apply, &spec)["changed"], true);
    assert_ne!(f.run_stdin(&apply, &spec).0, 0);
    let updated = lib.load_meeting(&m.id).unwrap();
    assert_eq!(updated.segments[1].text, "CaféGrande x café x CaféGrande");
    assert_eq!(updated.segments[1].original_text.as_deref(), Some(original));
}

#[test]
fn meeting_drafts_are_read_only_and_use_the_existing_confirmed_writes() {
    use broscribe_core::dictation::*;
    let f = Fixture::new();
    let meeting = copied_meeting(&f);
    let id = meeting.as_str();
    let lib = f.library();
    let store = DictationStore::new(&f.data_dir());
    let mut entry = pending_rewrite(&f);
    let args = [
        "dictate",
        "recents",
        "draft",
        entry.id.as_str(),
        "--meeting",
        id,
    ];
    assert_ne!(f.run(&args).0, 0);
    entry.id = DictationId::generate();
    entry.stage = Some(DictationStage::Finished);
    entry.text = "Send the report.\r\nCheck the sample.".into();
    let entry = store
        .append(entry, None, broscribe_core::schema::now())
        .unwrap();
    let args = [
        "dictate",
        "recents",
        "draft",
        entry.id.as_str(),
        "--meeting",
        id,
    ];
    f.json_stdin(&["meeting", "notes", id, "--stdin"], "Original");
    let file = lib.meeting_dir(&meeting).unwrap().join("meeting.json");
    let before = std::fs::read(&file).unwrap();
    let draft = f.json(&args);
    assert_eq!(
        draft["notes"],
        "Original\nSend the report.\nCheck the sample."
    );
    let action = f.json(&[&args[..], &["--action"]].concat())["action"].clone();
    assert_eq!(
        action,
        serde_json::json!({"text":"Send the report. Check the sample.","meeting_id":id,"at_s":null,"owner":null,"due":null})
    );
    assert_eq!(std::fs::read(file).unwrap(), before);
    assert!(
        broscribe_core::manual_actions::load(&lib)
            .unwrap()
            .is_empty()
    );

    let save = [
        "meeting",
        "notes",
        id,
        "--stdin",
        "--expect",
        draft["notes_revision"].as_str().unwrap(),
    ];
    f.json_stdin(&save, "Concurrent edit");
    assert_ne!(f.run_stdin(&save, draft["notes"].as_str().unwrap()).0, 0);
    assert_eq!(
        lib.load_meeting(&meeting).unwrap().notes_body.as_deref(),
        Some("Concurrent edit")
    );
    f.json_stdin(&["actions", "add", "--spec-stdin"], &action.to_string());
    let actions = broscribe_core::manual_actions::load(&lib).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].meeting_id.as_ref(), Some(&meeting));
    assert!(actions[0].at_s.is_none());
    store.remove(&entry.id).unwrap();
    assert_ne!(f.run(&args).0, 0);
}

#[test]
fn last_dictation_prints_only_delivered_text_or_fails_without_output() {
    use broscribe_core::dictation::*;
    let f = Fixture::new();
    let store = DictationStore::new(&f.data_dir());
    let args = ["dictate", "recents", "last"];
    let mut entry = pending_rewrite(&f);
    let (code, out, _) = f.run(&args);
    assert_ne!(code, 0);
    assert!(out.is_empty());
    entry.id = DictationId::generate();
    entry.target_app = Some("Example Editor".into());
    entry.stage = Some(DictationStage::Finished);
    entry.outcome = DictationDeliveryRecord::Pasted;
    store
        .append(entry.clone(), None, broscribe_core::schema::now())
        .unwrap();
    assert_eq!(f.run(&args).1, entry.text);
    assert_eq!(
        f.json(&args),
        serde_json::json!({"id":entry.id,"text":entry.text})
    );
}

#[test]
fn dictation_review_uses_the_saved_suggestion_without_a_provider() {
    use broscribe_core::dictation::*;
    let f = Fixture::new();
    let store = DictationStore::new(&f.data_dir());
    let mut entry = pending_rewrite(&f);
    entry.id = DictationId::generate();
    entry.rewrite_review = Some(RewriteReview {
        warning: RewriteWarning::Answer,
        suggestion: "Voici ma réponse.".into(),
    });
    let entry = store
        .append(entry, None, broscribe_core::schema::now())
        .unwrap();
    let id = entry.id.as_str();
    assert!(store.preview_retry(&entry, "Other text").is_err());
    let preview = f.json(&["dictate", "recents", "retry", id]);
    assert_eq!(preview["before"], "Bonjour.");
    assert_eq!(preview["after"], "Voici ma réponse.");
    assert_eq!(store.get(&entry.id).unwrap().as_ref(), Some(&entry));
    let apply = ["dictate", "recents", "apply-retry", id, "--yes"];
    let saved = f.json_stdin(&apply, &preview.to_string());
    assert_eq!(saved["original_text"], "Hello.");
    assert_eq!(saved["ai_rewritten"], true);
    assert_eq!(saved["text"], preview["after"]);
    assert!(saved.get("rewrite_review").is_none());
    assert!(store.last_delivered().unwrap().is_none());
    assert_ne!(f.run_stdin(&apply, &preview.to_string()).0, 0);
}

#[test]
fn dictation_review_and_provider_retry_cannot_replace_each_other() {
    use broscribe_core::dictation::*;
    let f = Fixture::new();
    let store = DictationStore::new(&f.data_dir());
    let mut pending = pending_rewrite(&f);
    pending.id = DictationId::generate();
    pending.text = "Only 15.".into();
    pending.original_text = Some("Um, only 15.".into());
    pending.target_language = None;
    let now = broscribe_core::schema::now();
    let pending = store.append(pending, None, now).unwrap();
    let id = pending.id.as_str();
    let (port, observed) = observe_requests();
    enable_http(&f, "openai-http", port);
    let args = ["dictate", "recents", "retry", id, "--plan"];
    let mut plan = f.json(&args);
    let reject = |args: &[&str], stdin: &str| {
        let (status, out, _) = f.run_stdin(&[&["--json"][..], args].concat(), stdin);
        assert_ne!(status, 0);
        assert!(out.contains("preview_changed"), "{out}");
    };

    // The same ID and stage now have a saved suggestion. Neither an old
    // plan nor a plan with a substituted revision can authorize a send.
    let mut held = pending.clone();
    held.rewrite_review = Some(RewriteReview {
        warning: RewriteWarning::Numbers,
        suggestion: "Only 50.".into(),
    });
    store.remove(&held.id).unwrap();
    let held = store.append(held, None, now).unwrap();
    assert_eq!(json_fail(&f, &args).1["error"]["code"], "invalid_input");
    let send = ["dictate", "recents", "retry", id, "--plan-stdin"];
    reject(&send, &plan.to_string());
    let revision = store.retry_revision(&held).unwrap();
    plan["revision"] = Value::String(revision.clone());
    reject(&send, &plan.to_string());

    // A revision-only local preview cannot become a provider retry or
    // overwrite the interrupted input when the suggestion disappears.
    let local = ["dictate", "recents", "retry", id, "--expect-revision"];
    let preview = f.json_stdin(&local, &revision);
    assert_eq!(preview["after"], "Only 50.");
    store.remove(&held.id).unwrap();
    store.append(pending.clone(), None, now).unwrap();
    reject(&local, &revision);
    reject(
        &["dictate", "recents", "apply-retry", id, "--yes"],
        &preview.to_string(),
    );
    assert_eq!(store.get(&held.id).unwrap(), Some(pending));
    assert_eq!(observed(), 0);
}

#[test]
fn dictation_retry_rewrites_only_the_translation_and_waits_for_confirmation() {
    use broscribe_core::dictation::DictationStore;
    let f = Fixture::new();
    let input = pending_rewrite(&f);
    let store = DictationStore::new(&f.data_dir());
    let id = input.id.as_str();
    let (_, unapproved) = json_fail(&f, &["dictate", "recents", "retry", id]);
    assert_eq!(unapproved["error"]["code"], "consent_required");
    let content = serde_json::json!({"text":"Bonjour à tous."}).to_string();
    // Even valid-looking text from a refused rewrite must leave the completed
    // translation and its original intact for a later, user-initiated retry.
    let (port, server) = serve_once(
        serde_json::json!({"choices":[{"message":{"content":content,"refusal":"declined"}}]})
            .to_string(),
    );
    enable_http(&f, "openai-http", port);
    let (code, out, err) = f.run(&["--json", "dictate", "recents", "retry", id]);
    assert_ne!(code, 0);
    assert!(server.join().unwrap().contains("Bonjour."));
    let reply: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(reply["error"]["code"], "inference");
    for private in ["Bonjour", "Hello.", "declined"] {
        assert!(!out.contains(private) && !err.contains(private));
    }
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));

    let (port, server) = serve_once(
        serde_json::json!({
            "choices":[{"message":{"content":content}}]
        })
        .to_string(),
    );
    enable_http(&f, "openai-http", port);
    let args = ["dictate", "recents", "retry", id, "--expect-revision"];
    let expect_changed = |revision: &str| {
        let (code, out, err) = f.run_stdin(&[&["--json"][..], &args].concat(), revision);
        assert_ne!(code, 0);
        assert!(format!("{out}{err}").contains("preview_changed"));
    };
    let mut stale = input.clone();
    stale.text = "Earlier version.".into();
    expect_changed(&store.retry_revision(&stale).unwrap());
    let revision = store.retry_revision(&input).unwrap();
    let preview = f.json_stdin(&args, &revision);
    let request = server.join().unwrap();
    let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
    let prompt = body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(prompt.contains("Rewrite"));
    assert!(prompt.contains(r#""language":"fr""#));
    assert!(prompt.contains("Bonjour."));
    assert!(!request.contains("Hello."));
    assert_eq!(preview["before"], input.text);
    assert_eq!(preview["after"], "Bonjour à tous.");
    let json = preview.to_string();
    let apply = ["dictate", "recents", "apply-retry", id, "--yes"];
    assert_ne!(f.run_stdin(&apply[..4], &json).0, 0);
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));
    let saved = f.json_stdin(&apply, &json);
    assert_eq!(saved["original_text"], "Hello.");
    assert_eq!(saved["text"], preview["after"]);
    assert_eq!(saved["stage"]["kind"], "finished");
    assert_eq!(saved["ai_rewritten"], true);
    assert_ne!(f.run_stdin(&apply, &json).0, 0);
    expect_changed(&revision);
    store.remove(&input.id).unwrap();
    expect_changed(&revision);
}

#[cfg(unix)]
#[test]
fn dictation_retry_eof_stops_the_provider_and_removes_its_private_prompt() {
    check_retry_cancellation(false, false);
}

#[cfg(unix)]
#[test]
fn dictation_retry_with_reviewed_recipients_cleans_up_on_eof_and_ctrl_c() {
    check_retry_cancellation(true, false);
    check_retry_cancellation(true, true);
}

#[cfg(unix)]
fn check_retry_cancellation(with_plan: bool, interrupt: bool) {
    use broscribe_core::dictation::DictationStore;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let f = Fixture::new();
    let input = pending_rewrite(&f);
    let store = DictationStore::new(&f.data_dir());
    f.json(&["providers", "enable", "grok-cli", "--accept"]);
    // Signal only once the provider has received a real, file-backed request.
    let dir = f.tmp.path();
    broscribe_platform::fakes::write_script(
        &dir.join("grok"),
        r#"#!/bin/sh
case "$1" in
    --version) echo '1.0.77' ;;
    --help) printf '  %s\n' --prompt-file --output-format --json-schema --tools --disable-web-search --no-subagents --no-plan ;;
    --prompt-file) test -s "$2" && echo "$2" > "$0.ready" && exec /bin/sleep 30 ;;
    *) exit 1 ;;
esac
"#,
    );
    let spec = if with_plan {
        let plan = f.json(&["dictate", "recents", "retry", input.id.as_str(), "--plan"]);
        format!("{plan}\n")
    } else {
        store.retry_revision(&input).unwrap()
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_broscribe"))
        .env("BROSCRIBE_DATA_DIR", f.data_dir())
        .env("PATH", dir)
        .env("TMPDIR", dir)
        .arg("--library")
        .arg(f.lib())
        .args(["--json", "dictate", "recents", "retry", input.id.as_str()])
        .args((!interrupt).then_some("--expect-revision"))
        .args(with_plan.then_some("--plan-stdin"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(spec.as_bytes()).unwrap();
    // Ordinary terminal input ends after the plan. Desktop stdin stays
    // open while the provider runs and closes only on cancellation.
    let pipe = (!interrupt).then_some(pipe);
    let ready = dir.join("grok.ready");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.metadata().is_ok_and(|m| m.len() > 0)
        && child.try_wait().unwrap().is_none()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    if interrupt && child.try_wait().unwrap().is_none() {
        assert!(
            Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
    drop(pipe);
    let output = child.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["error"]["code"], "interrupted", "{reply}");
    let prompt = std::fs::read_to_string(ready).unwrap();
    assert!(!prompt.trim().is_empty() && !Path::new(prompt.trim()).exists());
    assert_eq!(store.get(&input.id).unwrap().as_ref(), Some(&input));
}

#[test]
fn dictation_retry_plan_fences_the_step_and_recipients_before_sending() {
    use broscribe_core::dictation::DictationStore;
    let f = Fixture::new();
    let input = pending_rewrite(&f);
    let id = input.id.as_str();
    let (port, observed) = observe_requests();
    enable_http(&f, "openai-http", port);
    let args = ["dictate", "recents", "retry", id, "--plan"];
    let send = ["--json", "dictate", "recents", "retry", id, "--plan-stdin"];
    let plan = f.json(&args);
    assert_eq!(
        plan["revision"],
        DictationStore::new(&f.data_dir())
            .retry_revision(&input)
            .unwrap()
    );
    assert!(
        plan["providers"][0]
            .as_str()
            .unwrap()
            .contains(&port.to_string())
    );
    assert!(!plan.to_string().contains("private-path"));
    assert!(!plan.to_string().contains("Bonjour."));
    Config::update(&f.data_dir(), |config| {
        config.providers.get_mut("openai-http").unwrap().model = Some("changed".into());
        Ok(())
    })
    .unwrap();
    let refused = |plan: &Value| {
        let (status, out, _) = f.run_stdin(&send, &plan.to_string());
        assert_ne!(status, 0);
        assert!(out.contains("preview_changed"), "{out}");
    };
    refused(&plan);
    let plan = f.json(&args);
    Config::update(&f.data_dir(), |config| {
        config.dictation.ai_prompt = Some("Synthetic revised instructions.".into());
        Ok(())
    })
    .unwrap();
    refused(&plan);
    let plan = f.json(&args);
    let store = DictationStore::new(&f.data_dir());
    let proposal = store.preview_retry(&input, "Salut.").unwrap();
    store.apply_retry(&input.id, &proposal).unwrap();
    assert_ne!(f.run_stdin(&send, &plan.to_string()).0, 0);
    assert_eq!(observed(), 0);
}

#[test]
fn dictation_retry_rechecks_consent_and_saved_input_before_provider_retries() {
    use broscribe_core::dictation::DictationStore;
    for remove in [false, true] {
        let f = Fixture::new();
        let input = pending_rewrite(&f);
        let id = input.id.clone();
        let data = f.data_dir();
        // An invalid result would normally cause another request to the same endpoint.
        let (port, server) = serve_once_with(
            serde_json::json!({"choices":[{"message":{"content":"{}"}}]}).to_string(),
            move || {
                if remove {
                    assert!(DictationStore::new(&data).remove(&id).unwrap());
                } else {
                    Config::update(&data, |config| {
                        config.providers.get_mut("openai-http").unwrap().enabled = false;
                        Ok(())
                    })
                    .unwrap();
                }
            },
        );
        enable_http(&f, "openai-http", port);
        let (code, out, err) = f.run(&["--json", "dictate", "recents", "retry", input.id.as_str()]);
        assert_ne!(code, 0);
        let result: Value = serde_json::from_str(&out).unwrap();
        let expected = if remove {
            "preview_changed"
        } else {
            "consent_required"
        };
        assert_eq!(result["error"]["code"], expected, "{out}{err}");
        assert!(server.join().unwrap().contains("Bonjour."));
        assert!(!out.contains("Bonjour.") && !err.contains("Bonjour."));
        assert_eq!(
            DictationStore::new(&f.data_dir()).get(&input.id).unwrap(),
            (!remove).then_some(input)
        );
    }
}

/// A destination which records unintended connections without hanging its caller.
fn observe_requests() -> (u16, impl FnOnce() -> usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let finished = std::sync::Arc::new(AtomicBool::new(false));
    let stop = finished.clone();
    let thread = std::thread::spawn(move || {
        let mut requests = 0;
        loop {
            let done = finished.load(Ordering::Acquire);
            match listener.accept() {
                Ok(_) => requests += 1,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if done {
                        return requests;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("test listener: {e}"),
            }
        }
    });
    (port, move || {
        stop.store(true, Ordering::Release);
        thread.join().unwrap()
    })
}

#[test]
fn bulk_summary_does_not_send_search_excerpts_after_consent_is_revoked() {
    let f = Fixture::new();
    let (meeting, [edited_audio, other_audio]) = import_summary_pair(
        &f,
        "revoke-during-summary.wav",
        "already-summarised.wav",
        "Existing synthetic summary.",
    );
    assert!(edited_audio.is_file() && other_audio.is_file());
    delete_immediately(&f);
    let (search_port, requests) = observe_requests();
    enable_http(&f, "openai-embeddings", search_port);

    let data_dir = f.data_dir();
    let summary = serde_json::json!({"summary":"A synthetic summary.", "decisions":[], "actions":[], "topics":[], "keywords":[], "tags":[]});
    let (llm_port, call) = serve_once_with(
        serde_json::json!({
            "choices":[{"message":{"content":summary.to_string()}}]
        })
        .to_string(),
        move || {
            Config::update(&data_dir, |config| {
                let search = config.providers.get_mut("openai-embeddings").unwrap();
                search.enabled = false;
                search.consented_at = None;
                Ok(())
            })
            .unwrap();
        },
    );
    enable_http(&f, "openai-http", llm_port);
    let response = f.json(&["enrich", "--all", "--missing-only", "--yes"]);
    assert_eq!(
        response["enriched"][0]["meeting_id"],
        meeting.as_str(),
        "{response}"
    );
    assert!(!edited_audio.exists());
    assert!(other_audio.is_file());
    assert!(call.join().unwrap().contains("/chat/completions"));
    assert_eq!(requests(), 0, "revoked Search received a connection");
}

#[test]
fn confirmed_maintenance_refuses_a_new_search_destination() {
    let f = Fixture::new();
    import_one(&f, "preview-destination.wav");
    enable_http(&f, "openai-http", 9);
    let operations = [
        vec!["enrich", "--all", "--missing-only"],
        vec!["identity", "re-resolve"],
        vec!["index", "rebuild"],
        vec!["library", "repair", "--only", "identity"],
    ];
    let preview = |operation: &[&str]| {
        let mut args = operation.to_vec();
        args.push("--dry-run");
        f.json(&args)
    };
    let local = operations.each_ref().map(|operation| preview(operation));
    let (approved_port, approved_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", approved_port);
    let approved = operations.each_ref().map(|operation| preview(operation));
    let (unapproved_port, unapproved_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", unapproved_port);
    let search_report = |index: usize, answer: &Value| {
        if index < 2 {
            answer["after_save"].clone()
        } else {
            answer.clone()
        }
    };
    for (index, operation) in operations.into_iter().enumerate() {
        let local_search = search_report(index, &local[index]);
        assert!(local_search["remote_search_provider"].is_null());
        let approved_search = search_report(index, &approved[index]);
        let label = approved_search["remote_search_provider"].as_str().unwrap();
        assert!(label.contains(&format!("http://127.0.0.1:{approved_port}")));
        assert!(!label.contains("private-path"));
        for shown in [&local[index], &approved[index]] {
            let search = search_report(index, shown);
            let mut args = operation.clone();
            if index == 0 || index == 3 {
                args.push("--yes");
            }
            if index == 2 {
                args.extend([
                    "--expect-search",
                    search["search_confirmation"].as_str().unwrap(),
                ]);
            } else {
                args.extend([
                    "--expect-preview",
                    shown["preview_confirmation"].as_str().unwrap(),
                ]);
            }
            let (code, answer) = json_fail(&f, &args);
            assert_eq!(code, 1, "{answer}");
            assert_eq!(answer["error"]["code"], "preview_changed", "{answer}");
        }
    }
    assert_eq!(approved_requests(), 0);
    assert_eq!(unapproved_requests(), 0);
}

#[test]
fn r54_maintenance_accepts_unchanged_plans_and_reports_bulk_summary_retention() {
    let f = Fixture::new();
    let meeting = import_one(&f, "maintenance-preview-round-trip.wav");
    let summary = serde_json::json!({"summary":"A synthetic summary.", "decisions":[], "actions":[], "topics":[], "keywords":[], "tags":[]});
    let (port, call) = serve_once(
        serde_json::json!({
            "choices": [{"message": {"content": summary.to_string()}}]
        })
        .to_string(),
    );
    enable_http(&f, "openai-http", port);

    for operation in [
        vec!["identity", "re-resolve"],
        vec!["library", "repair", "--only", "index,identity"],
    ] {
        let mut dry_run = operation.clone();
        dry_run.push("--dry-run");
        let preview = f.json(&dry_run);
        let mut apply = operation;
        if apply[0] == "library" {
            apply.push("--yes");
        }
        apply.extend([
            "--expect-preview",
            preview["preview_confirmation"].as_str().unwrap(),
        ]);
        assert_eq!(f.json(&apply)["dry_run"], false);
    }

    delete_immediately(&f);
    let preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    let apply = [
        "enrich",
        "--all",
        "--missing-only",
        "--yes",
        "--expect-preview",
        preview["preview_confirmation"].as_str().unwrap(),
    ];
    let result = f.json(&apply);
    assert_eq!(result["enriched"][0]["meeting_id"], meeting);
    assert_eq!(result["retention"]["recordings"], 1, "{result}");
    assert!(call.join().unwrap().contains("/chat/completions"));
    let (code, response) = json_fail(&f, &apply);
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["error"]["code"], "preview_changed", "{response}");
}

#[test]
fn r54_voice_recheck_reports_completed_follow_up_retention() {
    let f = Fixture::new();
    let id = MeetingId::parse(&import_one(&f, "recheck-retention.wav")).unwrap();
    let lib = f.library();
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&id)?;
        meeting.speakers[0].assignment = broscribe_core::schema::Assignment::Suggested;
        meeting.speakers[0].suggestion = Some(broscribe_core::schema::Suggestion {
            person_id: broscribe_core::PersonId::parse("p-000001")?,
            score: 0.9,
        });
        tx.save_meeting(&meeting)
    })
    .unwrap();
    delete_immediately(&f);
    let preview = f.json(&["identity", "re-resolve", "--dry-run"]);
    assert_eq!(
        preview["after_save"]["retention"]["recordings"], 1,
        "{preview}"
    );
    let result = f.json(&[
        "identity",
        "re-resolve",
        "--expect-preview",
        preview["preview_confirmation"].as_str().unwrap(),
    ]);
    assert_eq!(result["retention"]["recordings"], 1, "{result}");
}

#[test]
fn confirmed_bulk_summary_refuses_an_edited_transcript_in_the_same_scope() {
    let f = Fixture::new();
    let meeting = MeetingId::parse(&import_one(&f, "approved-transcript.wav")).unwrap();
    let (port, requests) = observe_requests();
    enable_http(&f, "openai-http", port);
    let preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert_eq!(preview["meetings"], 1);
    let lib = f.library();
    lib.write(|tx| {
        let mut current = tx.load_meeting(&meeting)?;
        current.segments[0].text = "Replacement synthetic speech.".into();
        tx.save_meeting(&current)
    })
    .unwrap();

    let (code, response) = json_fail(
        &f,
        &[
            "enrich",
            "--all",
            "--missing-only",
            "--yes",
            "--expect-preview",
            preview["preview_confirmation"].as_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["error"]["code"], "preview_changed");
    assert!(lib.load_meeting(&meeting).unwrap().enrichment.is_none());
    assert_eq!(requests(), 0);
}

#[test]
fn confirmed_bulk_summary_keeps_its_result_when_retention_changes_after_admission() {
    use broscribe_core::config::Retention;

    let f = Fixture::new();
    let meeting = import_one(&f, "retention-during-summary.wav");
    let id = MeetingId::parse(&meeting).unwrap();
    let lib = f.library();
    let recording = lib.load_meeting(&id).unwrap().recording.unwrap();
    let audio = lib.meeting_dir(&id).unwrap().join(recording.path);
    Config::update(&f.data_dir(), |config| {
        config.retention = Retention::KeepForever;
        Ok(())
    })
    .unwrap();

    let data_dir = f.data_dir();
    let summary = serde_json::json!({"summary":"A synthetic summary.", "decisions":[], "actions":[], "topics":[], "keywords":[], "tags":[]});
    let (port, call) = serve_once_with(
        serde_json::json!({"choices":[{"message":{"content":summary.to_string()}}]}).to_string(),
        move || {
            Config::update(&data_dir, |config| {
                config.retention = Retention::DeleteImmediately {
                    wait_until_named: false,
                };
                Ok(())
            })
            .unwrap();
        },
    );
    enable_http(&f, "openai-http", port);
    let preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert_eq!(preview["after_save"]["retention"]["recordings"], 0);
    let (code, output, notes) = f.run(&[
        "--json",
        "enrich",
        "--all",
        "--missing-only",
        "--yes",
        "--expect-preview",
        preview["preview_confirmation"].as_str().unwrap(),
    ]);

    assert_eq!(code, 0, "{output}\n{notes}");
    let response: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(response["enriched"][0]["meeting_id"], meeting);
    assert!(call.join().unwrap().contains("/chat/completions"));
    assert!(notes.contains("preview_changed"), "{notes}");
    assert!(lib.load_meeting(&id).unwrap().enrichment.is_some());
    assert!(audio.is_file());
}

#[test]
fn confirmed_bulk_summary_pins_admitted_template_across_config_change_and_falls_back_when_deleted()
{
    fn apply(f: &Fixture, preview: &Value) -> Value {
        f.json(&[
            "enrich",
            "--all",
            "--missing-only",
            "--yes",
            "--expect-preview",
            preview["preview_confirmation"].as_str().unwrap(),
        ])
    }

    let summary = serde_json::json!({"summary":"A synthetic summary.", "decisions":[], "actions":[], "topics":[], "keywords":[], "tags":[]});
    let llm_reply =
        serde_json::json!({"choices":[{"message":{"content":summary.to_string()}}]}).to_string();

    // Part 0: Standard previewed (no default_template) stays Standard even if
    // `[enrichment] default_template` is set mid-batch after request 1.
    let f0 = Fixture::new();
    let (s1, s2) = import_pair(&f0, "std-first.wav", "std-second.wav");
    broscribe_core::templates::save_user(
        &f0.data_dir(),
        "weekly-late",
        "Weekly Late",
        "",
        "SENTINEL_LATE_BODY",
    )
    .unwrap();
    let data_dir0 = f0.data_dir();
    let (port0, server0) = serve_requests(2, llm_reply.clone(), move |idx, _| {
        if idx == 0 {
            Config::update(&data_dir0, |config| {
                config.enrichment.default_template = Some("weekly-late".into());
                Ok(())
            })
            .unwrap();
        }
    });
    enable_http(&f0, "openai-http", port0);
    let preview0 = f0.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert!(preview0["template"].is_null());
    apply(&f0, &preview0);
    let reqs0 = server0.join().unwrap();
    assert_eq!(reqs0.len(), 2);
    assert!(!reqs0[1].contains("SENTINEL_LATE_BODY"), "{}", reqs0[1]);
    let lib0 = f0.library();
    for id in [&s1, &s2] {
        let e = lib0.load_meeting(id).unwrap().enrichment.unwrap();
        assert_eq!(e.template_id, None, "{id}");
    }

    // Part 1: changing `[enrichment] default_template` mid-batch does not switch the
    // template used for subsequent meetings after `--expect-preview` admission.
    let f = Fixture::new();
    let (m1, m2) = import_pair(&f, "pin-first.wav", "pin-second.wav");

    broscribe_core::templates::save_user(
        &f.data_dir(),
        "weekly-alpha",
        "Weekly Alpha",
        "",
        "SENTINEL_ALPHA_BODY",
    )
    .unwrap();
    broscribe_core::templates::save_user(
        &f.data_dir(),
        "weekly-beta",
        "Weekly Beta",
        "",
        "SENTINEL_BETA_BODY",
    )
    .unwrap();
    f.json(&["enrich", "template", "set", "weekly-alpha"]);

    let data_dir = f.data_dir();
    let (port, server) = serve_requests(2, llm_reply.clone(), move |idx, _| {
        if idx == 0 {
            Config::update(&data_dir, |config| {
                config.enrichment.default_template = Some("weekly-beta".into());
                Ok(())
            })
            .unwrap();
        }
    });
    enable_http(&f, "openai-http", port);
    let preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert_eq!(preview["meetings"], 2);
    assert_eq!(preview["template"]["id"], "weekly-alpha");
    let result = apply(&f, &preview);
    let reqs = server.join().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].contains("SENTINEL_ALPHA_BODY"), "{}", reqs[0]);
    assert!(
        reqs[1].contains("SENTINEL_ALPHA_BODY") && !reqs[1].contains("SENTINEL_BETA_BODY"),
        "{}",
        reqs[1]
    );
    let lib = f.library();
    for id in [&m1, &m2] {
        let e = lib.load_meeting(id).unwrap().enrichment.unwrap();
        assert_eq!(e.template_id.as_deref(), Some("weekly-alpha"));
        assert_eq!(e.template_name.as_deref(), Some("Weekly Alpha"));
    }
    assert_eq!(result["enriched"].as_array().unwrap().len(), 2);

    // Part 2: if the admitted template itself is deleted mid-batch, the remaining
    // meeting still falls back cleanly to Standard with a fallback notice.
    let f2 = Fixture::new();
    let (d1, d2) = import_pair(&f2, "del-first.wav", "del-second.wav");
    broscribe_core::templates::save_user(
        &f2.data_dir(),
        "ephemeral-tpl",
        "Ephemeral Template",
        "",
        "EPHEMERAL_BODY",
    )
    .unwrap();
    f2.json(&["enrich", "template", "set", "ephemeral-tpl"]);

    let data_dir2 = f2.data_dir();
    let (port2, server2) = serve_requests(2, llm_reply, move |idx, _| {
        if idx == 0 {
            broscribe_core::templates::delete_user(&data_dir2, "ephemeral-tpl").unwrap();
        }
    });
    enable_http(&f2, "openai-http", port2);
    let preview2 = f2.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    let result2 = apply(&f2, &preview2);
    let reqs2 = server2.join().unwrap();
    assert_eq!(reqs2.len(), 2);
    assert!(reqs2[0].contains("EPHEMERAL_BODY"), "{}", reqs2[0]);
    assert!(!reqs2[1].contains("EPHEMERAL_BODY"), "{}", reqs2[1]);

    let enriched = result2["enriched"].as_array().unwrap();
    assert_eq!(enriched.len(), 2);
    let first_id = MeetingId::parse(enriched[0]["meeting_id"].as_str().unwrap()).unwrap();
    let second_id = MeetingId::parse(enriched[1]["meeting_id"].as_str().unwrap()).unwrap();
    assert_ne!(first_id, second_id);
    assert!([&d1, &d2].contains(&&first_id) && [&d1, &d2].contains(&&second_id));
    let lib2 = f2.library();
    let first_enr = lib2.load_meeting(&first_id).unwrap().enrichment.unwrap();
    let second_enr = lib2.load_meeting(&second_id).unwrap().enrichment.unwrap();
    assert_eq!(first_enr.template_id.as_deref(), Some("ephemeral-tpl"));
    assert_eq!(second_enr.template_id, None);
    assert_eq!(second_enr.template_name, None);
    let fallback_row = &enriched[1];
    assert!(
        fallback_row["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg.as_str().unwrap_or("").contains("ephemeral-tpl")),
        "{fallback_row}"
    );
}

#[test]
fn summary_and_template_refuse_replaced_approved_provider() {
    let f = Fixture::new();
    let meeting = import_one(&f, "generation-destination.wav");
    let (old_port, old_requests) = observe_requests();
    let (new_port, new_requests) = observe_requests();
    enable_http(&f, "openai-http", old_port);
    let preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    let provider = provider_row(&f, "openai-http");
    let approved = provider["provider_confirmation"].as_str().unwrap();
    assert!(
        preview["summary_providers"][0]
            .as_str()
            .unwrap()
            .contains(&format!("127.0.0.1:{old_port}"))
    );
    f.json(&[
        "enrich",
        &meeting,
        "--queue",
        "--provider",
        "openai-http",
        "--expect-providers",
        approved,
    ]);
    f.json(&[
        "templates",
        "run",
        &meeting,
        "bant",
        "--queue",
        "--provider",
        "openai-http",
        "--expect-providers",
        approved,
    ]);

    enable_http(&f, "openai-http", new_port);
    for command in [
        vec![
            "enrich",
            "--all",
            "--missing-only",
            "--yes",
            "--expect-providers",
            preview["provider_confirmation"].as_str().unwrap(),
        ],
        vec![
            "templates",
            "run",
            &meeting,
            "bant",
            "--provider",
            "openai-http",
            "--expect-providers",
            approved,
        ],
    ] {
        let (code, answer) = json_fail(&f, &command);
        assert_eq!(code, 1, "{answer}");
        assert_eq!(
            answer["error"]["code"],
            if command[0] == "enrich" {
                "preview_changed"
            } else {
                "consent_required"
            },
            "{answer}",
        );
    }
    let (_, _, err) = f.run(&["queue", "work"]);
    let jobs = Queue::open(f.lib()).unwrap().jobs().unwrap();
    for kind in ["enrich", "template"] {
        let job = jobs.iter().find(|job| job.kind == kind).expect(kind);
        assert_eq!(job.state, JobState::Failed, "{job:?} {err}");
    }
    assert_eq!(old_requests(), 0);
    assert_eq!(new_requests(), 0);
}

#[test]
fn search_model_selection_rejects_a_stale_picker_grant_without_writes() {
    use broscribe_core::config::ProviderConsent;

    let f = Fixture::new();
    import_one(&f, "search-picker.wav");
    let (old_port, old_requests) = observe_requests();
    let (new_port, new_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", old_port);
    let shown = Config::load(&f.data_dir()).unwrap();
    let grant = ProviderConsent::capture(&shown, "openai-embeddings", true).unwrap();
    assert_eq!(
        grant.origin(),
        Some(format!("http://127.0.0.1:{old_port}").as_str())
    );
    let displayed = grant
        .search_fingerprint(
            shown
                .provider("openai-embeddings")
                .and_then(|p| p.model.as_deref()),
        )
        .unwrap();
    enable_http(&f, "openai-embeddings", new_port);
    Config::update(&f.data_dir(), |config| {
        config.profile.text_embedding = Config::default().profile.text_embedding;
        Ok(())
    })
    .unwrap();

    let (code, response) = json_fail(
        &f,
        &[
            "models",
            "use",
            "text_embedding",
            "openai-embeddings",
            "--expect-search",
            &displayed,
        ],
    );
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["error"]["code"], "preview_changed", "{response}");
    assert_eq!(
        Config::load(&f.data_dir()).unwrap().profile.text_embedding,
        Config::default().profile.text_embedding,
    );
    let queue = Queue::open(f.lib()).unwrap();
    assert!(
        queue
            .list(broscribe_core::queue::VECTORS_KIND)
            .unwrap()
            .is_empty()
    );
    assert_eq!(old_requests(), 0);
    assert_eq!(new_requests(), 0);
}

#[test]
fn refreshing_vectors_rechecks_the_job_between_http_batches() {
    use broscribe_core::index::Index;
    use broscribe_core::learning::InFlight;
    use broscribe_core::ops::{SpeakerChange, SpeakerState};
    use broscribe_core::queue::{JobId, VECTORS_KIND};
    use broscribe_pipeline::reresolve::{RERESOLVE_IN_FLIGHT, re_resolve};

    let f = Fixture::new();
    let id = MeetingId::parse(&import_one(&f, "search-narrowed.wav")).unwrap();
    let library = f.library();
    library
        .write(|tx| {
            let mut meeting = tx.library().load_meeting(&id)?;
            let segment = meeting.segments[0].clone();
            meeting.segments = (0..70)
                .map(|i| {
                    let mut segment = segment.clone();
                    segment.id = i;
                    segment.start = f64::from(i) * 60.0;
                    segment.end = segment.start + 1.0;
                    segment.text = format!("Original window {i}.");
                    segment.words.clear();
                    segment
                })
                .collect();
            tx.save_meeting(&meeting)?;
            Index::open(tx.root())?.upsert_meeting(tx, &meeting)
        })
        .unwrap();

    let config = Config::load(&f.data_dir()).unwrap();
    let local = broscribe_pipeline::vectors::search_confirmation(&config, &f.data_dir()).unwrap();
    let revised_lib = library.clone();
    let revised_id = id.clone();
    let body = serde_json::json!({
        "data": vec![serde_json::json!({"embedding": [1.0, 0.0]}); 64],
    });
    let (port, first) = serve_once_with(body.to_string(), move || {
        // The worker is waiting for its first HTTP response. Recover a
        // local-only recheck whose revised transcript reached the file.
        let checkpoint = revised_lib.root().join(RERESOLVE_IN_FLIGHT);
        revised_lib
            .write(|tx| {
                let mut meeting = tx.library().load_meeting(&revised_id)?;
                let speaker = &meeting.speakers[0];
                let after = SpeakerState::of(speaker);
                let mut before = after.clone();
                before.assignment = broscribe_core::schema::Assignment::Suggested;
                broscribe_core::fsutil::write_json_atomic(
                    &checkpoint,
                    &InFlight {
                        meeting_id: revised_id.clone(),
                        source: false,
                        changes: vec![SpeakerChange {
                            meeting_id: revised_id.clone(),
                            speaker_id: speaker.id,
                            before,
                            after,
                        }],
                        search_confirmation: Some(local),
                        publication: None,
                        search_revision: None,
                    },
                )?;
                for segment in &mut meeting.segments {
                    segment.text.push_str(" Unapproved revised text.");
                }
                tx.save_meeting(&meeting)
            })
            .unwrap();
        re_resolve(&revised_lib, "synthetic-speaker-model", None).unwrap();
        assert!(!checkpoint.exists());
        let job = Queue::open(revised_lib.root())
            .unwrap()
            .get(&JobId::for_key(VECTORS_KIND, revised_id.as_str()))
            .unwrap();
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.input["search_confirmation"], "");
    });
    enable_http(&f, "openai-embeddings", port);
    f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
    let queue = Queue::open(f.lib()).unwrap();
    assert_eq!(queue.list(VECTORS_KIND).unwrap().len(), 1);
    let done = f.json(&["queue", "work"]);
    assert_eq!(done["done"], 1, "{done}");
    assert_eq!(done["failed"], 0, "{done}");
    assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
    let first = first.join().unwrap();
    assert!(first.contains("Original window"));
    assert!(!first.contains("Unapproved revised text"));
}

#[test]
fn transcribe_again_local_preview_cannot_authorize_a_restored_search_provider() {
    use broscribe_core::queue::REPROCESS_KIND;

    let f = Fixture::new();
    let meeting = import_one(&f, "search-registry-change.wav");
    let (port, requests) = observe_requests();
    enable_http(&f, "openai-embeddings", port);
    let registry = f.data_dir().join("models.toml");
    // A local entry shadows this already-consented provider until removed.
    std::fs::write(
        &registry,
        r#"
[[model]]
id = "openai-embeddings"
roles = ["text_embedding"]
runtime = "rten"
license = "MIT"
license_verified = true
"#,
    )
    .unwrap();
    let config = Config::load(&f.data_dir()).unwrap();
    let resolved = broscribe_pipeline::vectors::search_destination(&config, &f.data_dir()).unwrap();
    let search = &f.json(&["models", "list"])["search"];
    assert!(search["remote_search_provider"].is_null(), "{search}");
    let local = search["search_confirmation"].as_str().unwrap();
    std::fs::remove_file(registry).unwrap();
    // Rendering a destination already resolved for display uses that same
    // value for its token, even after the underlying registry has changed.
    let pair = resolved.preview().unwrap();
    assert!(pair.label.is_none());
    assert_eq!(pair.token, local);
    let restored = &f.json(&["models", "list"])["search"];
    assert!(
        restored["remote_search_provider"]
            .as_str()
            .unwrap()
            .contains(&format!("127.0.0.1:{port}"))
    );
    assert_ne!(restored["search_confirmation"], local);
    let (code, answer) = json_fail(
        &f,
        &["reprocess", &meeting, "--queue", "--expect-search", local],
    );
    assert_eq!(code, 1, "{answer}");
    assert_eq!(answer["error"]["code"], "preview_changed", "{answer}");
    assert!(
        Queue::open(f.lib())
            .unwrap()
            .list(REPROCESS_KIND)
            .unwrap()
            .is_empty()
    );
    assert_eq!(requests(), 0);
}

#[test]
fn r58_reprocess_rejects_a_token_from_before_the_recording_was_frozen() {
    use broscribe_core::ledger::{Kind, Owner, Store};
    use broscribe_core::queue::REPROCESS_KIND;
    use broscribe_core::retention::reprocess_preview;

    let f = Fixture::new();
    let id = import_one(&f, "recording-origin.wav");
    let lib = f.library();
    let meeting = lib.load_meeting(&MeetingId::parse(&id).unwrap()).unwrap();
    let config = Config::load(&f.data_dir()).unwrap();
    let preview =
        reprocess_preview(&lib, &meeting, &config, broscribe_core::schema::now()).unwrap();
    let store = Store::library(lib.root());
    let mut ledger = store.read(&Owner::Meeting(meeting.id)).unwrap().unwrap();
    ledger
        .entries
        .iter_mut()
        .find(|entry| entry.kind == Kind::Recording)
        .unwrap()
        .legacy = Some(true);
    store.write(&ledger).unwrap();
    let args = [
        "reprocess",
        &id,
        "--queue",
        "--expect-retention",
        &preview.token,
    ];
    let (code, answer) = json_fail(&f, &args);
    assert_eq!(code, 1, "{answer}");
    assert_eq!(answer["error"]["code"], "preview_changed");
    let queue = Queue::open(f.lib()).unwrap();
    assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());
}

#[test]
fn transcribe_again_rechecks_retention_after_waiting_for_the_writer() {
    use broscribe_core::queue::REPROCESS_KIND;
    use broscribe_core::retention::reprocess_preview;
    use broscribe_core::schema::RetentionOverride;

    let f = Fixture::new();
    let id = import_one(&f, "retention-writer.wav");
    let lib = f.library();
    let meeting = MeetingId::parse(&id).unwrap();
    let config = Config::load(&f.data_dir()).unwrap();
    let preview = reprocess_preview(
        &lib,
        &lib.load_meeting(&meeting).unwrap(),
        &config,
        broscribe_core::schema::now(),
    )
    .unwrap();
    assert_eq!(
        preview.label,
        broscribe_core::retention::ReprocessRetention::Keep
    );

    let (code, answer) = std::thread::scope(|scope| {
        let mut command = None;
        lib.write(|tx| {
            let f = &f;
            let id = &id;
            let token = &preview.token;
            command = Some(scope.spawn(move || {
                json_fail(
                    f,
                    &["reprocess", id, "--queue", "--expect-retention", token],
                )
            }));
            wait_for_queued_writer(tx.root());
            let mut saved = tx.load_meeting(&meeting)?;
            saved.recording.as_mut().unwrap().retention_override =
                Some(RetentionOverride::DeleteNow);
            tx.save_meeting(&saved)
        })
        .unwrap();
        command.unwrap().join().unwrap()
    });
    assert_eq!(code, 1, "{answer}");
    assert_eq!(answer["error"]["code"], "preview_changed", "{answer}");
    assert!(
        Queue::open(f.lib())
            .unwrap()
            .list(REPROCESS_KIND)
            .unwrap()
            .is_empty()
    );
    assert!(
        lib.meeting_audio_path(&lib.load_meeting(&meeting).unwrap())
            .unwrap()
            .unwrap()
            .is_file()
    );
}

#[test]
fn confirmed_retention_refuses_a_new_recording_under_the_same_policy() {
    let f = Fixture::new();
    let id = import_one(&f, "retention-confirmation.wav");
    let lib = f.library();
    let id = MeetingId::parse(&id).unwrap();
    let before = f.json(&["retention", "apply", "--dry-run", "--policy", "keep"]);
    let token = before["preview_confirmation"].as_str().unwrap();
    lib.write(|tx| {
        let mut meeting = tx.load_meeting(&id)?;
        meeting.recording.as_mut().unwrap().retention_override =
            Some(broscribe_core::schema::RetentionOverride::DeleteNow);
        tx.save_meeting(&meeting)
    })
    .unwrap();
    let (code, answer) = json_fail(
        &f,
        &[
            "retention",
            "apply",
            "--expect-policy",
            "keep",
            "--expect-preview",
            token,
        ],
    );
    assert_eq!(code, 1, "{answer}");
    assert_eq!(answer["error"]["code"], "preview_changed", "{answer}");
    let current = f.json(&["retention", "apply", "--dry-run", "--policy", "keep"]);
    assert_eq!(current["recordings"], 1);
    let applied = f.json(&[
        "retention",
        "apply",
        "--expect-policy",
        "keep",
        "--expect-preview",
        current["preview_confirmation"].as_str().unwrap(),
    ]);
    assert_eq!(applied["recordings"], 1, "{applied}");
}

#[test]
fn queued_reprocessing_approved_for_local_search_never_sends_to_a_new_server() {
    use broscribe_core::queue::{REPROCESS_KIND, VECTORS_KIND};

    let f = Fixture::new();
    let meeting = import_one(&f, "reprocessing-search.wav");
    let config = Config::load(&f.data_dir()).unwrap();
    let confirmed =
        broscribe_pipeline::vectors::search_confirmation(&config, &f.data_dir()).unwrap();
    f.json(&[
        "reprocess",
        &meeting,
        "--queue",
        "--expect-search",
        &confirmed,
    ]);
    let queue = Queue::open(f.lib()).unwrap();
    let jobs = queue.list(REPROCESS_KIND).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].input["search_confirmation"], confirmed);

    let (port, requests) = observe_requests();
    enable_http(&f, "openai-embeddings", port);
    let selected = f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
    assert_eq!(selected["refresh_queued"], 1, "{selected}");
    assert_eq!(queue.list(VECTORS_KIND).unwrap().len(), 1);
    let report = f.json(&["queue", "work"]);
    assert_eq!(report["done"], 2, "{report}");
    assert_eq!(report["failed"], 0, "{report}");
    assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());
    assert!(queue.list(VECTORS_KIND).unwrap().is_empty());
    assert_eq!(requests(), 0);
}

#[test]
fn a_new_search_model_choice_replaces_older_role_only_work() {
    use broscribe_core::queue::VECTORS_KIND;

    let f = Fixture::new();
    import_one(&f, "search-new-role.wav");
    let (old_port, old_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", old_port);
    f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
    let queue = Queue::open(f.lib()).unwrap();
    let initial = queue.list(VECTORS_KIND).unwrap();
    assert_eq!(initial.len(), 1);
    let (new_port, new_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", new_port);
    f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
    let changed = queue.list(VECTORS_KIND).unwrap();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].id, initial[0].id);
    assert_ne!(
        changed[0].input["search_confirmation"],
        initial[0].input["search_confirmation"]
    );
    assert_eq!(
        changed[0].input["search_confirmation"],
        broscribe_pipeline::vectors::search_confirmation(
            &Config::load(&f.data_dir()).unwrap(),
            &f.data_dir(),
        )
        .unwrap()
    );
    assert_eq!(old_requests(), 0);
    assert_eq!(new_requests(), 0);
}

#[test]
fn queued_search_model_refresh_does_not_follow_a_replacement_server() {
    let f = Fixture::new();
    import_one(&f, "index-queue-destination.wav");
    let (old_port, old_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", old_port);
    let approved = Config::load(&f.data_dir()).unwrap();
    let selection = f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
    assert_eq!(selection["refresh_queued"], 1, "{selection}");
    let queue = Queue::open(f.lib()).unwrap();
    let job = &queue.list(broscribe_core::queue::VECTORS_KIND).unwrap()[0];
    assert!(job.input["search_confirmation"].is_string());
    let (new_port, new_requests) = observe_requests();
    enable_http(&f, "openai-embeddings", new_port);
    let (_, _, err) = f.run(&["queue", "work"]);
    let failed = queue.get(&job.id).unwrap();
    assert_eq!(failed.state, JobState::Failed, "{failed:?} {err}");
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("Search destination")
    );
    Config::update(&f.data_dir(), |config| {
        config.providers.insert(
            "openai-embeddings".into(),
            approved.providers["openai-embeddings"].clone(),
        );
        Ok(())
    })
    .unwrap();
    assert!(!failed.is_claimable(), "{failed:?}");
    assert!(
        queue
            .claim(&f.library(), &job.id, f.deps.process.as_ref())
            .unwrap()
            .is_none()
    );
    assert_eq!(old_requests(), 0);
    assert_eq!(new_requests(), 0);
}

#[test]
fn consent_confirmation_does_not_enable_a_different_http_server() {
    let f = Fixture::new();
    let first = "http://127.0.0.1:11111";
    let next = "http://127.0.0.1:22222/v1";
    f.json(&[
        "providers",
        "configure",
        "openai-embeddings",
        "--base-url",
        next,
        "--model",
        "synthetic",
    ]);
    let (code, response) = json_fail(
        &f,
        &[
            "providers",
            "enable",
            "openai-embeddings",
            "--accept",
            "--expect-origin",
            first,
        ],
    );
    assert_eq!(code, 1, "{response}");
    assert_eq!(response["error"]["code"], "consent_required");
    assert!(
        !Config::load(&f.data_dir())
            .unwrap()
            .provider("openai-embeddings")
            .unwrap()
            .is_consented()
    );
}

/// `providers test` of an HTTP embedding provider names the model the
/// server says answered, as an LLM test does: asked for `embed-latest`, a
/// server answering `embed-v2` gives `model: embed-v2`, `requested_model:
/// embed-latest`, `model_reported: true`; a reply naming no model falls
/// back to the requested one, not reported (SET-63).
#[test]
fn providers_test_of_an_embedding_provider_names_the_model_the_server_reported() {
    let f = Fixture::new();
    let vectors = serde_json::json!([{"index": 0, "embedding": [0.5, 0.25, 0.125]}]);
    let point_at = |port: u16| {
        let dir = f.data_dir();
        let mut c = Config::load(&dir).unwrap();
        let pc = c.providers.entry("openai-embeddings".into()).or_default();
        pc.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
        pc.model = Some("embed-latest".into());
        c.save(&dir).unwrap();
    };

    // The server resolves the alias to a version and says so.
    let (port, server) = serve_once(
        serde_json::json!({"object": "list", "model": "embed-v2", "data": vectors}).to_string(),
    );
    point_at(port);
    f.json(&["providers", "enable", "openai-embeddings", "--accept"]);
    let v = f.json(&["providers", "test", "openai-embeddings"]);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["detail"], "a vector of 3 values", "{v}");
    assert_eq!(
        model_of(&v),
        (
            Value::String("embed-v2".into()),
            Value::String("embed-latest".into()),
            Value::Bool(true)
        ),
        "{v}"
    );
    let request = server.join().unwrap();
    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    let body: Value = serde_json::from_str(&request[request.find("\r\n\r\n").unwrap()..])
        .unwrap_or_else(|e| panic!("{e}: {request}"));
    assert_eq!(body["model"], "embed-latest", "{request}");

    let (port, server) = serve_once(
        serde_json::json!({"object": "list", "model": "embed-v2", "data": vectors}).to_string(),
    );
    point_at(port);
    let (code, text, err) = f.run(&["providers", "test", "openai-embeddings"]);
    server.join().unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(
        text.contains("a vector of 3 values from embed-v2 in "),
        "{text}"
    );

    // No `model` in the reply: the requested model, not reported.
    let (port, server) = serve_once(serde_json::json!({"data": vectors}).to_string());
    point_at(port);
    let v = f.json(&["providers", "test", "openai-embeddings"]);
    server.join().unwrap();
    assert_eq!(
        model_of(&v),
        (
            Value::String("embed-latest".into()),
            Value::String("embed-latest".into()),
            Value::Bool(false)
        ),
        "{v}"
    );
}

#[test]
fn meeting_app_evidence_reports_only_coincident_intervals_and_methods() {
    use broscribe_core::ledger::{self, Kind, Owner, Store};
    use broscribe_core::schema::{
        Assignment, AutoNameSource, GroupOrigin, Person, SpeakerGroup, Suggestion,
    };
    let f = Fixture::new();
    let id = import_one(&f, "activity.wav");
    let args = ["speakers", "evidence", &id, "S2"];
    assert_eq!(f.json(&args)["activity"], Value::Null);
    let lib = f.library();
    let mid = MeetingId::parse(&id).unwrap();
    let person = Person::new(lib.new_person_id(), "Riley Synthetic");
    let other = Person::new(lib.new_person_id(), "Other Synthetic");
    lib.write(|tx| {
        tx.save_person(&other)?;
        tx.save_person(&person)?;
        let mut m = tx.load_meeting(&mid)?;
        let s = &mut m.speakers[0];
        s.assignment = Assignment::Suggested;
        s.auto_source = Some(AutoNameSource::UiActivity);
        s.suggestion = Some(Suggestion {
            person_id: person.id.clone(),
            score: 0.93,
        });
        // Neither fragment can win alone. Only their automatic group
        // passes the eight-second minimum, including via member redirection.
        let kept = s.id;
        let member = m.speakers[1].id;
        m.speaker_groups = vec![SpeakerGroup::new(
            kept,
            [member],
            GroupOrigin::Auto { score: 0.96 },
        )];
        m.segments.truncate(2);
        for (i, (voice, turn)) in m.speakers.iter_mut().zip(&mut m.segments).enumerate() {
            voice.track = "system".into();
            voice.talk_s = 4.5;
            turn.track = "system".into();
            turn.speaker = Some(voice.id);
            turn.start = 0.5 + 4.5 * i as f64;
            turn.end = turn.start + 4.5;
        }
        tx.save_meeting(&m)?;
        broscribe_core::index::Index::rebuild(tx)?;
        Ok(())
    })
    .unwrap();
    let review = f.json(&["speakers", "review"]);
    let entry = review["speakers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["speaker_id"] == "S1")
        .unwrap();
    assert_eq!(entry["suggested_name"], "Riley Synthetic");
    assert!(entry["suggested_score"].is_null());
    let shown = f.json(&["show", &id]);
    assert_eq!(
        shown["speakers"][0]["suggestion"]["name"],
        "Riley Synthetic"
    );
    assert!(shown["speakers"][0]["suggestion"]["score"].is_null());
    let (_, text, _) = f.run(&["show", &id]);
    assert!(text.contains("suggestion: Riley Synthetic") && !text.contains("(0.93)"));
    let path = lib.meeting_dir(&mid).unwrap().join("captions.jsonl");
    let body = br#"{"type":"speaker_activity","data":{"display_name":"Riley Synthetic","participant_key":"riley synthetic","is_self":false,"signal":"active","methods":["accessibility","future_method"],"start_s":0.5,"end_s":9.5}}"#;
    std::fs::write(&path, body).unwrap();
    Store::library(lib.root())
        .record_mark(
            &Owner::Meeting(mid),
            &path,
            Kind::Sidecar,
            ledger::full_bytes_mark(body),
        )
        .unwrap();
    let result = f.json(&args);
    assert_eq!(result["redirected_from"], "S2");
    assert_eq!(result["speaker_id"], "S1");
    assert_eq!(
        result["activity"],
        serde_json::json!({
            "cues":{"active":["accessibility","unknown"]},
            "overlap_s":9.0, "ranges":[[0.5,9.5]], "applied_lag_s":0.0
        })
    );
    assert!(!result.to_string().contains("Riley"));
    let (code, text, error) = f.run(&args);
    assert_eq!(code, 0, "{error}");
    assert!(text.contains("0.500–9.500") && !text.contains("Riley"));
    assert!(text.contains("Speaker highlight: accessibility, unknown method"));
    // Rejecting another person keeps the suggestion, without turning its
    // temporal dominance into voice similarity.
    let rejected = f.json(&["speakers", "reject", &id, "S1", other.id.as_str()]);
    assert_eq!(rejected["after"]["person_id"], person.id.as_str());
    assert_eq!(rejected["after"]["score"], Value::Null);
    std::fs::write(path.with_file_name("roster.json"), b"unverified").unwrap();
    assert!(f.json(&args)["activity"].is_null());
}

/// "Can't tell" from the terminal: every unresolved speaker dismissed
/// leaves no false "all resolved": the empty state counts the dismissed.
#[test]
fn dismissing_every_speaker_reports_the_dismissed_count() {
    let f = Fixture::new();
    let id = import_one(&f, "a.wav");
    let review = f.json(&["speakers", "review"]);
    let pending: Vec<String> = ["speakers", "without_transcript"]
        .iter()
        .flat_map(|k| review[*k].as_array().unwrap().clone())
        .filter(|r| r["meeting_id"] == id.as_str())
        .map(|r| r["speaker_id"].as_str().unwrap().to_owned())
        .collect();
    assert!(!pending.is_empty(), "{review}");
    for s in &pending {
        let (code, out, err) = f.run(&["speakers", "dismiss", &id, s]);
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("speakers restore"), "{out}");
    }
    let (code, out, _) = f.run(&["speakers", "review"]);
    assert_eq!(code, 0);
    assert!(
        out.contains(&format!("Nothing to review · {} dismissed", pending.len())),
        "{out}"
    );
    let review = f.json(&["speakers", "review"]);
    assert_eq!(review["dismissed"], pending.len());
    let (code, out, _) = f.run(&["--json", "speakers", "dismiss", &id, "S9"]);
    assert_eq!(code, 1);
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["error"]["code"],
        "not_found"
    );
}

#[test]
fn commands_on_existing_data_never_create_a_missing_library() {
    let fixture = Fixture::new();
    let commands: &[&[&str]] = &[
        &["queue", "work", "--once"],
        &["retention", "keep", "m-000001"],
        &["identity", "re-resolve"],
        &["index", "rebuild"],
        &["speakers", "name", "m-000001", "S1", "p-000001"],
    ];
    for command in commands {
        let mut args = vec!["--json"];
        args.extend_from_slice(command);
        let (code, out, err) = fixture.run(&args);
        assert_eq!(code, 1, "{command:?}: {out}{err}");
        let output: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(output["error"]["code"], "not_found", "{command:?}: {out}");
        assert!(
            !fixture.lib().exists(),
            "{command:?} created an empty library"
        );
    }
}

#[test]
fn audit_export_preserves_profile_config() {
    let f = Fixture::new();
    let input = f.wav("synthetic-transcript.wav");
    let imported = f.json(&["import", input.to_str().unwrap()]);
    let id = imported["meeting_id"].as_str().unwrap();
    let data = f.data_dir();
    Config::default().save(&data).unwrap();
    let config = data.join("config.toml");
    let before = std::fs::read(&config).unwrap();
    let assert_refused = |destination: &Path| {
        let (code, out, err) = f.run(&[
            "--json",
            "export",
            id,
            "--out",
            destination.to_str().unwrap(),
        ]);
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert_eq!(code, 1, "{out}{err}");
        let result: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(result["error"]["code"], "invalid_input");
    };
    assert_refused(&config);
    #[cfg(unix)]
    {
        let alias = f.tmp.path().join("profile-alias");
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        assert_refused(&alias.join("config.toml"));
    }

    let outside = f.tmp.path().join("synthetic-transcript.md");
    std::fs::write(&outside, "previous export").unwrap();
    f.json(&["export", id, "--out", outside.to_str().unwrap()]);
    assert!(
        std::fs::read_to_string(outside)
            .unwrap()
            .contains("pricing")
    );
}

#[cfg(unix)]
#[test]
fn audit_exports_reject_non_utf8_destinations_before_writing() {
    use std::os::unix::ffi::OsStringExt as _;

    let f = Fixture::new();
    let input = f.wav("synthetic-export.wav");
    let imported = f.json(&["import", input.to_str().unwrap(), "--handling", "reference"]);
    let id = imported["meeting_id"].as_str().unwrap();
    for (command, name) in [
        (vec!["export", id], b"transcript-\xff.txt".as_slice()),
        (
            vec!["meeting", "clip", id, "--from", "0", "--to", "1"],
            b"clip-\xff.wav".as_slice(),
        ),
    ] {
        let target = f.tmp.path().join(OsString::from_vec(name.to_vec()));
        for json in [true, false] {
            let mut argv = vec!["broscribe".into(), "--library".into(), f.lib().into()];
            if json {
                argv.push("--json".into());
            }
            argv.extend(command.iter().map(OsString::from));
            argv.extend(["--out".into(), target.clone().into()]);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run(argv, &f.deps, &mut out, &mut err);
            assert!(!target.exists());
            assert_eq!(code, 1);
            if json {
                let result: Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(result["error"]["code"], "invalid_input", "{command:?}");
            } else {
                assert!(
                    String::from_utf8_lossy(&err).contains("UTF-8"),
                    "{command:?}"
                );
            }
        }
    }
}

#[track_caller]
fn assert_clip_refused(f: &Fixture, id: &str, from: &str, to: &str, spec: &Value, expected: &str) {
    let (code, stdout, stderr) = f.run_stdin(
        &[
            "--json",
            "meeting",
            "clip",
            id,
            "--from",
            from,
            "--to",
            to,
            "--spec-stdin",
        ],
        &spec.to_string(),
    );
    assert_eq!(code, 1, "{stdout}{stderr}");
    let reply: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(reply["error"]["code"], expected, "{reply}");
}

#[test]
fn meeting_clip_spec_stdin_verifies_recording_line_and_destination_guards() {
    use serde_json::json;

    let f = Fixture::new();
    let input = f.wav("synthetic-clip-source.wav");
    let imported = f.json(&["import", input.to_str().unwrap(), "--handling", "reference"]);
    let id = imported["meeting_id"].as_str().unwrap();
    let lib = Library::open(f.lib()).unwrap();
    let mut meeting = lib.load_meeting(&MeetingId::parse(id).unwrap()).unwrap();
    let sha = meeting.recording.as_ref().unwrap().sha256.clone();
    meeting.segments = vec![broscribe_core::schema::Segment {
        id: 7,
        track: "mixed".into(),
        speaker: None,
        start: 0.0,
        end: 1.0,
        text: "Synthetic quote.".into(),
        original_text: None,
        words: vec![],
        speech_overlap: vec![],
    }];
    let fp = broscribe_core::ops::segment_fingerprint(&meeting.segments[0]);
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();

    // Valid clip via --spec-stdin writes a new private WAV.
    let out_dir = f.tmp.path().join("exports");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = out_dir.join("quote.wav");
    let spec = json!({
        "out": out,
        "recording_sha256": sha,
        "expect_segments": [{"id": 7, "fingerprint": fp}],
    });
    let saved = f.json_stdin(
        &[
            "meeting",
            "clip",
            id,
            "--from",
            "0",
            "--to",
            "1",
            "--spec-stdin",
        ],
        &spec.to_string(),
    );
    assert_eq!(
        std::fs::canonicalize(saved["path"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&out).unwrap()
    );
    assert!(out.is_file());

    // Existing destination is refused with already_exists (no clobber).
    assert_clip_refused(&f, id, "0", "1", &spec, "already_exists");

    // Library, data-dir, and symlink-alias destinations are refused with destination_inside_profile.
    let bad_paths = {
        #[cfg(unix)]
        {
            let alias = f.tmp.path().join("lib-alias");
            std::os::unix::fs::symlink(f.lib(), &alias).unwrap();
            vec![
                f.lib().join("inside.wav"),
                f.data_dir().join("inside.wav"),
                alias.join("via-alias.wav"),
            ]
        }
        #[cfg(not(unix))]
        {
            vec![f.lib().join("inside.wav"), f.data_dir().join("inside.wav")]
        }
    };
    for bad in bad_paths {
        let bad_spec = json!({
            "out": bad,
            "recording_sha256": sha,
            "expect_segments": [{"id": 7, "fingerprint": fp}],
        });
        assert_clip_refused(&f, id, "0", "1", &bad_spec, "destination_inside_profile");
        assert!(!bad.exists());
    }

    // Mismatched recording hash is refused with recording_changed.
    let wrong_sha_out = out_dir.join("wrong-sha.wav");
    let wrong_sha = json!({
        "out": wrong_sha_out,
        "recording_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
        "expect_segments": [{"id": 7, "fingerprint": fp}],
    });
    assert_clip_refused(&f, id, "0", "1", &wrong_sha, "recording_changed");
    assert!(!wrong_sha_out.exists());

    // Edited line is refused with line_changed.
    meeting.segments[0].text = "Edited quote.".into();
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let stale_line_out = out_dir.join("stale-line.wav");
    let stale_line = json!({
        "out": stale_line_out,
        "recording_sha256": sha,
        "expect_segments": [{"id": 7, "fingerprint": fp}],
    });
    assert_clip_refused(&f, id, "0", "1", &stale_line, "line_changed");
    assert!(!stale_line_out.exists());
}

#[test]
fn meeting_clip_spec_stdin_hardens_recording_revision_destination_and_cancel() {
    use broscribe_core::schema::{Person, Segment, Speaker};
    use broscribe_core::{Result, SpeakerId};
    use broscribe_platform::{MediaDecoder, MediaInfo, PcmSink};
    use serde_json::json;
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    type DecodeHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    struct HookDecoder {
        inner: SymphoniaDecoder,
        on_decode: DecodeHook,
    }

    impl MediaDecoder for HookDecoder {
        fn name(&self) -> &str {
            "hook-decoder"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn probe(&self, path: &Path) -> Result<MediaInfo> {
            self.inner.probe(path)
        }
        fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            if let Some(hook) = self.on_decode.lock().unwrap().take() {
                hook();
            }
            self.inner.decode(path, sink)
        }
        fn decode_track(
            &self,
            path: &Path,
            index: usize,
            sink: &mut dyn PcmSink,
        ) -> Result<MediaInfo> {
            if let Some(hook) = self.on_decode.lock().unwrap().take() {
                hook();
            }
            self.inner.decode_track(path, index, sink)
        }
    }

    let mut f = Fixture::new();
    let decode_hook: DecodeHook = Arc::new(Mutex::new(None));
    f.deps.decoder = DecoderChain::new(vec![Box::new(HookDecoder {
        inner: SymphoniaDecoder::new(),
        on_decode: Arc::clone(&decode_hook),
    })]);

    // 1. Owned/copied recording (1.0s WAV) + trailing +0.08s ASR padding clamp.
    let short_wav = f.tmp.path().join("in/one-second.wav");
    write_wav(&short_wav, &sine(220.0, 1.0, 0.5));
    let other_wav = f.tmp.path().join("in/other-audio.wav");
    write_wav(&other_wav, &sine(660.0, 1.0, 0.5));
    let copied = f.json(&["import", short_wav.to_str().unwrap(), "--handling", "copy"]);
    let copy_id = copied["meeting_id"].as_str().unwrap();
    let copy_mid = MeetingId::parse(copy_id).unwrap();
    let lib = Library::open(f.lib()).unwrap();
    let copy_dir = lib.meeting_dir(&copy_mid).unwrap();
    let mut m_copy = lib.load_meeting(&copy_mid).unwrap();
    let copy_sha = m_copy.recording.as_ref().unwrap().sha256.clone();
    let owned_audio = copy_dir.join(&m_copy.recording.as_ref().unwrap().path);
    let owned_backup = std::fs::read(&owned_audio).unwrap();
    let s1 = SpeakerId::new(1).unwrap();
    m_copy.speakers = vec![Speaker::new(s1, "mixed")];
    m_copy.segments = vec![
        Segment {
            id: 7,
            track: "mixed".into(),
            speaker: Some(s1),
            start: 0.0,
            end: 0.5,
            text: "First half.".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        },
        Segment {
            id: 8,
            track: "mixed".into(),
            speaker: Some(s1),
            start: 0.5,
            end: 1.08,
            text: "Trailing padded word.".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        },
    ];
    let fp7 = broscribe_core::ops::segment_fingerprint(&m_copy.segments[0]);
    let fp8 = broscribe_core::ops::segment_fingerprint(&m_copy.segments[1]);
    lib.write(|tx| tx.save_meeting(&m_copy)).unwrap();

    let out_dir = f.tmp.path().join("exports");
    std::fs::create_dir_all(&out_dir).unwrap();

    let checked_spec = |out: &Path| {
        json!({
            "out": out,
            "recording_sha256": copy_sha,
            "expect_segments": [
                {"id": 7, "fingerprint": fp7},
                {"id": 8, "fingerprint": fp8},
            ],
        })
    };

    // Checked line clip clamps +0.08s trailing token padding cleanly.
    let padded_out = out_dir.join("padded.wav");
    let saved = f.json_stdin(
        &[
            "meeting",
            "clip",
            copy_id,
            "--from",
            "0",
            "--to",
            "1.08",
            "--spec-stdin",
        ],
        &checked_spec(&padded_out).to_string(),
    );
    assert_eq!(
        std::fs::canonicalize(saved["path"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&padded_out).unwrap()
    );
    assert!(padded_out.is_file());

    // Truly out-of-range clip (start >= duration) returns invalid_input (never destination_inside_profile).
    let oor_out = out_dir.join("oor.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "5",
        "6",
        &json!({ "out": oor_out, "recording_sha256": copy_sha }),
        "invalid_input",
    );
    assert!(!oor_out.exists());

    // Duplicate IDs in expect_segments are refused with line_changed.
    let dup_in_out = out_dir.join("dup-in.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "1.08",
        &json!({
            "out": dup_in_out,
            "recording_sha256": copy_sha,
            "expect_segments": [
                {"id": 7, "fingerprint": fp7},
                {"id": 7, "fingerprint": fp7},
            ],
        }),
        "line_changed",
    );
    assert!(!dup_in_out.exists());

    // Line split/regrouping without text/time change (line-person on segment 8) -> line_changed.
    let person = Person::new(PersonId::random(), "Alex Rivera");
    let mut split_m = m_copy.clone();
    split_m
        .utterance_people
        .push(broscribe_core::schema::UtterancePerson {
            track: split_m.segments[1].track.clone(),
            start: split_m.segments[1].start,
            end: split_m.segments[1].end,
            text_sha256: broscribe_core::schema::sha256_hex(split_m.segments[1].text.as_bytes()),
            person_id: person.id.clone(),
            at: broscribe_core::schema::now(),
            live_decision: None,
        });
    lib.write(|tx| {
        tx.save_person(&person)?;
        tx.save_meeting(&split_m)
    })
    .unwrap();
    let regroup_out = out_dir.join("regrouped.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "1.08",
        &checked_spec(&regroup_out),
        "line_changed",
    );
    assert!(!regroup_out.exists());

    // Duplicate segment IDs in meeting.segments -> line_changed.
    let mut dup_m = m_copy.clone();
    dup_m.segments[1].id = 7;
    lib.write(|tx| tx.save_meeting(&dup_m)).unwrap();
    let dup_stored_out = out_dir.join("dup-stored.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "0.5",
        &json!({
            "out": dup_stored_out,
            "recording_sha256": copy_sha,
            "expect_segments": [{"id": 7, "fingerprint": fp7}],
        }),
        "line_changed",
    );
    assert!(!dup_stored_out.exists());
    lib.write(|tx| tx.save_meeting(&m_copy)).unwrap();

    // Replaced owned/copied recording on disk (meeting.json unchanged) -> recording_changed.
    std::fs::copy(&other_wav, &owned_audio).unwrap();
    let swapped_owned_out = out_dir.join("swapped-owned.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "1.08",
        &checked_spec(&swapped_owned_out),
        "recording_changed",
    );
    assert!(!swapped_owned_out.exists());

    // Destination-only --spec-stdin (`{"out": ...}` with no optional digest/line checks)
    // still verifies owned library recordings on disk -> recording_changed.
    let dest_only_swapped = out_dir.join("dest-only-swapped.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "0.5",
        &json!({ "out": dest_only_swapped }),
        "recording_changed",
    );
    assert!(!dest_only_swapped.exists());

    // Owned recording replaced with a symlink to valid audio -> recording_changed
    // (both with full checks and with destination-only --spec-stdin).
    #[cfg(unix)]
    {
        std::fs::remove_file(&owned_audio).unwrap();
        std::os::unix::fs::symlink(&short_wav, &owned_audio).unwrap();
        let link_owned_out = out_dir.join("link-owned.wav");
        assert_clip_refused(
            &f,
            copy_id,
            "0",
            "1.08",
            &checked_spec(&link_owned_out),
            "recording_changed",
        );
        assert!(!link_owned_out.exists());

        let dest_only_link = out_dir.join("dest-only-link.wav");
        assert_clip_refused(
            &f,
            copy_id,
            "0",
            "0.5",
            &json!({ "out": dest_only_link }),
            "recording_changed",
        );
        assert!(!dest_only_link.exists());
        std::fs::remove_file(&owned_audio).unwrap();
    }
    std::fs::write(&owned_audio, &owned_backup).unwrap();

    // Referenced recording overwritten on disk -> recording_changed (not invalid_input).
    let ref_wav = f.tmp.path().join("in/ref-source.wav");
    write_wav(&ref_wav, &sine(330.0, 1.0, 0.5));
    let ref_imp = f.json(&[
        "import",
        ref_wav.to_str().unwrap(),
        "--handling",
        "reference",
    ]);
    let ref_id = ref_imp["meeting_id"].as_str().unwrap();
    let ref_mid = MeetingId::parse(ref_id).unwrap();
    let mut m_ref = lib.load_meeting(&ref_mid).unwrap();
    let ref_sha = m_ref.recording.as_ref().unwrap().sha256.clone();
    m_ref.segments = vec![Segment {
        id: 1,
        track: "mixed".into(),
        speaker: None,
        start: 0.0,
        end: 1.0,
        text: "Ref quote.".into(),
        original_text: None,
        words: vec![],
        speech_overlap: vec![],
    }];
    let ref_fp = broscribe_core::ops::segment_fingerprint(&m_ref.segments[0]);
    lib.write(|tx| tx.save_meeting(&m_ref)).unwrap();
    std::fs::copy(&other_wav, &ref_wav).unwrap();
    let ref_out = out_dir.join("ref-changed.wav");
    assert_clip_refused(
        &f,
        ref_id,
        "0",
        "1",
        &json!({
            "out": ref_out,
            "recording_sha256": ref_sha,
            "expect_segments": [{"id": 1, "fingerprint": ref_fp}],
        }),
        "recording_changed",
    );
    assert!(!ref_out.exists());

    // Mid-decode meeting edit is caught by pre-publication revision revalidation -> line_changed.
    let lib_for_edit = Library::open(f.lib()).unwrap();
    let mut edited_m = m_copy.clone();
    edited_m.segments[0].text = "Edited mid-decode.".into();
    *decode_hook.lock().unwrap() = Some(Box::new(move || {
        lib_for_edit.write(|tx| tx.save_meeting(&edited_m)).unwrap();
    }));
    let mid_edit_out = out_dir.join("mid-edit.wav");
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "1.08",
        &checked_spec(&mid_edit_out),
        "line_changed",
    );
    assert!(!mid_edit_out.exists());
    lib.write(|tx| tx.save_meeting(&m_copy)).unwrap();

    // Mid-decode concurrent target file creation returns already_exists without clobbering.
    let race_out = out_dir.join("race-exists.wav");
    let race_target = race_out.clone();
    *decode_hook.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(&race_target, b"existing-keep").unwrap();
    }));
    assert_clip_refused(
        &f,
        copy_id,
        "0",
        "1.08",
        &checked_spec(&race_out),
        "already_exists",
    );
    assert_eq!(std::fs::read(&race_out).unwrap(), b"existing-keep");

    // Mid-decode destination folder swapped with symlink to library -> fails closed, zero files in library.
    #[cfg(unix)]
    {
        let swap_dir = f.tmp.path().join("swap-exports");
        let moved_dir = f.tmp.path().join("swap-exports-moved");
        std::fs::create_dir_all(&swap_dir).unwrap();
        let swap_out = swap_dir.join("toctou.wav");
        let swap_dir_hook = swap_dir.clone();
        let moved_dir_hook = moved_dir.clone();
        let lib_root = f.lib();
        *decode_hook.lock().unwrap() = Some(Box::new(move || {
            std::fs::rename(&swap_dir_hook, &moved_dir_hook).unwrap();
            std::os::unix::fs::symlink(&lib_root, &swap_dir_hook).unwrap();
        }));
        assert_clip_refused(
            &f,
            copy_id,
            "0",
            "1.08",
            &checked_spec(&swap_out),
            "destination_changed",
        );
        assert!(!f.lib().join("toctou.wav").exists());
        let lib_temps: Vec<_> = std::fs::read_dir(f.lib())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("broscribe-copy"))
            .collect();
        assert!(
            lib_temps.is_empty(),
            "leftover temp in library: {lib_temps:?}"
        );
    }

    // Deterministic pre-publication cooperative cancel mid-decode leaves destination empty.
    let cancel_dir = f.tmp.path().join("cancel-exports");
    std::fs::create_dir_all(&cancel_dir).unwrap();
    let cancel_out = cancel_dir.join("cancelled-clip.wav");
    let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let trip_cancel = Arc::clone(&cancel_flag);
    *decode_hook.lock().unwrap() = Some(Box::new(move || {
        trip_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }));
    let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
    let code = broscribe_cli::run_with_input_and_cancel(
        [
            "broscribe",
            "--library",
            f.lib().to_str().unwrap(),
            "--json",
            "meeting",
            "clip",
            copy_id,
            "--from",
            "0",
            "--to",
            "1.08",
            "--spec-stdin",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect(),
        &f.deps,
        Some(checked_spec(&cancel_out).to_string()),
        cancel_flag,
        &mut out_buf,
        &mut err_buf,
    );
    assert_eq!(code, 1);
    let reply: Value = serde_json::from_slice(&out_buf).unwrap();
    assert_eq!(reply["error"]["code"], "cancelled", "{reply}");
    let leftovers: Vec<_> = std::fs::read_dir(&cancel_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        leftovers.is_empty(),
        "destination folder must have zero WAV or temp files after cancel: {leftovers:?}"
    );

    // Cooperative stdin-EOF cancellation via the real CLI binary never leaves temp files.
    let eof_out = cancel_dir.join("eof-cancelled-clip.wav");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_broscribe"))
        .env("BROSCRIBE_DATA_DIR", f.data_dir())
        .args([
            "--library",
            f.lib().to_str().unwrap(),
            "--json",
            "meeting",
            "clip",
            copy_id,
            "--from",
            "0",
            "--to",
            "1.08",
            "--spec-stdin",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let mut spec = checked_spec(&eof_out);
        spec["cancel_on_stdin_eof"] = json!(true);
        let line = format!("{spec}\n");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
        // Closing stdin immediately signals cooperative cancel before publication.
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reply: Value = serde_json::from_str(&stdout).unwrap();
    let temps: Vec<_> = std::fs::read_dir(&cancel_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("broscribe-copy"))
        .collect();
    assert!(temps.is_empty(), "leftover temp files: {temps:?}");
    if output.status.success() {
        assert!(eof_out.is_file());
    } else {
        assert_eq!(reply["error"]["code"], "cancelled", "{stdout}");
        assert!(!eof_out.exists());
    }
}

#[test]
fn audit_import_commit_drops_participant_forgotten_during_decode() {
    use broscribe_core::{Result, ops, schema::Person};
    use broscribe_platform::{MediaDecoder, MediaInfo, PcmSink};

    struct ForgetDuringDecode {
        lib: Library,
        person_id: broscribe_core::PersonId,
    }

    impl MediaDecoder for ForgetDuringDecode {
        fn name(&self) -> &str {
            "forget-during-decode"
        }

        fn probe(&self, path: &Path) -> Result<MediaInfo> {
            SymphoniaDecoder::new().probe(path)
        }

        fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            ops::with_index(&self.lib, |tx, index| {
                let outcome = ops::forget_person(tx, index, self.person_id.as_str())?;
                assert!(outcome.person_deleted);
                Ok(())
            })?;
            SymphoniaDecoder::new().decode(path, sink)
        }
    }

    let mut f = Fixture::new();
    let old = f.wav("a-existing.wav");
    let existing = f.json(&["import", old.to_str().unwrap()]);
    let new = old.with_file_name("b-new.wav");
    write_wav(&new, &sine(330.0, 10.0, 0.5));
    let lib = Library::open(f.lib()).unwrap();
    let forgotten = Person::new(lib.new_person_id(), "Robin Synthetic");
    let retained = Person::new(lib.new_person_id(), "Casey Synthetic");
    lib.write(|tx| {
        tx.save_person(&forgotten)?;
        tx.save_person(&retained)
    })
    .unwrap();
    f.deps.decoder = DecoderChain::new(vec![Box::new(ForgetDuringDecode {
        lib: lib.clone(),
        person_id: forgotten.id.clone(),
    })]);
    let result = f.json(&[
        "import",
        old.parent().unwrap().to_str().unwrap(),
        "--participant",
        "Robin Synthetic <robin@example.invalid>",
        "--participant",
        "Casey Synthetic",
    ]);
    assert_eq!(result["failed"].as_array().unwrap().len(), 0, "{result}");
    let imported = result["imported"].as_array().unwrap();
    assert_eq!(imported.len(), 2);
    assert_eq!(imported[0]["meeting_id"], existing["meeting_id"]);
    assert_eq!(imported[0]["already_exists"], true);
    assert_eq!(imported[1]["already_exists"], false);
    let links: Vec<_> = imported
        .iter()
        .map(|outcome| {
            let id: MeetingId = serde_json::from_value(outcome["meeting_id"].clone()).unwrap();
            let meeting = lib.load_meeting(&id).unwrap();
            assert_eq!(
                meeting.participants[0].name.as_deref(),
                Some("Robin Synthetic")
            );
            assert_eq!(
                meeting.participants[0].email.as_deref(),
                Some("robin@example.invalid")
            );
            assert_eq!(
                meeting.participants[1].person_id.as_ref(),
                Some(&retained.id)
            );
            meeting.participants[0].person_id.clone()
        })
        .collect();
    assert_eq!(links, [None, None]);
}

#[test]
fn audit_manifest_preview_requires_explicit_audio_path_to_exist() {
    let f = Fixture::new();
    let wav = f.wav("synthetic-source.wav");
    let missing = wav.with_file_name("missing.wav");
    let manifest = f.tmp.path().join("manifest.json");
    let entry = serde_json::json!({"sources": [{"path": wav, "role": "mic"}]});
    let mut missing_entry = entry.clone();
    missing_entry["audio_path"] = serde_json::json!(missing);
    std::fs::write(
        &manifest,
        serde_json::json!({
            "format": "broscribe-import-manifest",
            "version": 2,
            "meetings": [entry, missing_entry],
        })
        .to_string(),
    )
    .unwrap();
    let report = f.json(&[
        "import",
        "--manifest",
        manifest.to_str().unwrap(),
        "--dry-run",
    ]);
    assert_eq!(report["recordings"], serde_json::json!([wav]));
    assert_eq!(report["skipped"], serde_json::json!([missing]));
}

#[test]
fn audit_folder_import_refuses_a_title_in_preview_and_apply() {
    let f = Fixture::new();
    let wav = f.wav("synthetic-folder-audio.wav");
    let folder = wav.parent().unwrap().to_str().unwrap();
    let answers = [false, true].map(|dry_run| {
        let mut args = vec!["--json", "import", folder, "--title", "Explicit title"];
        if dry_run {
            args.push("--dry-run");
        }
        let (code, out, _) = f.run(&args);
        let result: Value = serde_json::from_str(&out).unwrap();
        (code, result["error"]["code"].clone())
    });
    assert_eq!(
        answers,
        [
            (1, Value::from("invalid_input")),
            (1, Value::from("invalid_input"))
        ]
    );
    assert!(!f.lib().exists());
}

#[test]
fn parity_recording_checks_restore_only_matching_audio_and_clips_keep_existing_files() {
    let f = Fixture::new();
    let original = f.wav("synthetic-parity-recording.wav");
    let input = original.to_str().unwrap();
    let result = f.json(&["import", input, "--handling", "reference"]);
    let id = result["meeting_id"].as_str().unwrap();
    let backup = std::fs::read(&original).unwrap();
    std::fs::remove_file(&original).unwrap();
    assert_eq!(
        f.json(&["meeting", "check-recording", id])["state"],
        "missing"
    );
    std::fs::write(&original, b"different bytes").unwrap();
    assert_eq!(
        f.json(&["meeting", "check-recording", id])["state"],
        "missing"
    );
    std::fs::write(&original, &backup).unwrap();
    assert_eq!(
        f.json(&["meeting", "check-recording", id])["state"],
        "available"
    );
    let cache = f.json(&["meeting", "prepare-audio", id]);
    assert_eq!(cache["ready"], false);
    let queue = f.json(&["queue", "status"]);
    assert!(
        queue["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["id"] == cache["job_id"]
                && job["kind"] == "playback-cache"
                && job["meeting_id"] == id)
    );
    let target = f.tmp.path().join("synthetic-cut.wav");
    let args = [
        "meeting",
        "clip",
        id,
        "--from",
        "0",
        "--to",
        "1",
        "--out",
        target.to_str().unwrap(),
    ];
    f.json(&args);
    let saved = std::fs::read(&target).unwrap();
    assert_eq!(&saved[..4], b"RIFF");
    assert_eq!(saved.len(), 44 + 32_000);
    assert_ne!(f.run(&args).0, 0);
    assert_eq!(std::fs::read(&target).unwrap(), saved);
    assert_eq!(std::fs::read(&original).unwrap(), backup);
}

#[test]
fn parity_preview_and_example_use_no_library_writes() {
    let f = Fixture::new();
    let wav = f.wav("synthetic-candidate.wav");
    let unsupported = wav.with_file_name("synthetic-not-audio.txt");
    std::fs::write(&unsupported, b"synthetic").unwrap();
    let folder = wav.parent().unwrap().to_str().unwrap();
    let preview = f.json(&["import", folder, "--dry-run"]);
    assert_eq!(preview["kind"], "folder");
    assert_eq!(preview["count"], 1);
    assert_eq!(preview["skipped"][0], unsupported.to_str().unwrap());
    let manifest = f.tmp.path().join("synthetic-import.json");
    std::fs::write(
        &manifest,
        serde_json::json!({
            "format": "broscribe-import-manifest", "version": 1,
            "meetings": [{"audio_path": wav}]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        f.json(&[
            "import",
            "--manifest",
            manifest.to_str().unwrap(),
            "--dry-run"
        ])["count"],
        1
    );
    assert!(!f.lib().exists());
    let config = Config::default();
    let model = broscribe_models::ModelStore::new(&f.data_dir())
        .model_dir(&config.profile.asr)
        .unwrap();
    let example = model.join("test_wavs/en.wav");
    std::fs::create_dir_all(example.parent().unwrap()).unwrap();
    std::fs::copy(&wav, &example).unwrap();
    let report = f.json(&["setup", "try", "--model-example"]);
    assert!(report["meeting_id"].is_null());
    assert_eq!(std::fs::read(example).unwrap(), std::fs::read(wav).unwrap());
    assert!(
        !Config::load(&f.data_dir())
            .unwrap()
            .setup
            .completed_steps
            .iter()
            .any(|s| s == "try")
    );
}

#[test]
fn parity_library_search_uses_metadata_then_a_distinct_transcript_match() {
    let f = Fixture::new();
    let one = f.wav("synthetic-pricing-title.wav");
    let two = f.wav("synthetic-other-title.wav");
    let a = f.json(&[
        "import",
        one.to_str().unwrap(),
        "--title",
        "Pricing metadata",
    ]);
    // Distinct bytes make these separate imports.
    let mut samples = conversation();
    samples[17] = 0.4;
    write_wav(&two, &samples);
    let b = f.json(&[
        "import",
        two.to_str().unwrap(),
        "--title",
        "Meeting with a transcript",
    ]);
    let a = a["meeting_id"].as_str().unwrap();
    let b = b["meeting_id"].as_str().unwrap();
    assert_ne!(a, b);
    let lib = Library::open_existing(f.lib()).unwrap();
    let id = MeetingId::parse(a).unwrap();
    broscribe_core::ops::with_index(&lib, |tx, index| {
        let m = tx.update_meeting(&id, |m| {
            m.app = Some("synthetic-app".into());
            m.tags.push("synthetic-tag".into());
            m.bookmarks.push(broscribe_core::schema::Bookmark {
                at_s: 1.0,
                label: Some("Synthetic bookmark".into()),
            });
            Ok(())
        })?;
        index.upsert_meeting(tx, &m)
    })
    .unwrap();
    let matches = f.json(&["meetings", "pricing", "--include-transcripts"]);
    assert_eq!(matches["meetings"][0]["meeting_id"], a);
    assert!(
        matches["meetings"][0]["speakers_need_name"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(matches["transcript_matches"].as_array().unwrap().len(), 1);
    assert_eq!(matches["transcript_matches"][0]["meeting_id"], b);
    let filters = f.json(&["library", "filters"]);
    assert_eq!(filters["tags"][0]["meetings"], 1);
    assert_eq!(filters["apps"][0]["id"], "synthetic-app");
    let shown = f.json(&["show", a]);
    assert_eq!(shown["app"], "synthetic-app");
    assert_eq!(shown["user_tags"][0], "synthetic-tag");
    assert_eq!(shown["bookmarks"][0]["at_s"], 1.0);
    assert_eq!(
        f.json(&["meeting", "timeline", a])["bookmarks"],
        shown["bookmarks"]
    );
    assert_eq!(f.json(&["transcript", a])["bookmarks"], shown["bookmarks"]);
}

#[test]
fn parity_people_search_and_sample_projection_keep_embeddings_private() {
    let f = Fixture::new();
    let path = f.wav("synthetic-speaker.wav");
    let m = f.json(&["import", path.to_str().unwrap(), "--handling", "reference"]);
    let id = m["meeting_id"].as_str().unwrap();
    let named = f.json(&["speakers", "name", id, "S1", "Ágata Synthetic"]);
    let person = named["person_id"].as_str().unwrap();
    let shown = f.json(&["people", "list", "AGATA"]);
    assert_eq!(shown["people"][0]["id"], person);
    assert!(shown["people"][0]["voice_samples"].as_u64().unwrap() > 0);
    // The person's stored hue (1 to 7), the same in the list and in `show`.
    let hue = shown["people"][0]["hue"].as_u64().unwrap();
    assert!((1..=7).contains(&hue));
    assert_eq!(f.json(&["people", "show", person])["hue"], hue);
    let samples = f.json(&["people", "samples", person]);
    let sample = &samples["samples"][0];
    assert_eq!(sample["meeting_id"], id);
    assert_eq!(sample["audio_available"], true);
    assert!(sample.get("vector_b64").is_none());
    let target = f.tmp.path().join("synthetic-voice-cut.wav");
    f.json(&[
        "people",
        "clip",
        person,
        sample["id"].as_str().unwrap(),
        "--out",
        target.to_str().unwrap(),
    ]);
    assert!(target.is_file());
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        f.json(&["people", "samples", person])["samples"][0]["audio_available"],
        false
    );
}

#[test]
fn microphone_check_measures_the_selected_channel_and_reports_fallback() {
    let mut f = Fixture::new();
    let mut mic = FakeMicCapture::new(16_000);
    // The device advertises three inputs but opens in stereo.
    mic.devices[0].input_channels = std::num::NonZeroU16::new(3);
    mic.channel_gains = vec![1., -1.];
    mic.failure = Some("end of test".into());
    f.deps.mic = Box::new(mic);
    let check = |channel: &str| {
        f.json(&["audio", "channel", "fake-mic", "--channel", channel]);
        f.json(&["setup", "mic-test"])
    };
    let selected = check("2");
    assert_eq!(selected["input_channel"]["selected"], 2);
    assert!((selected["peak_dbfs"].as_f64().unwrap() + 6.02).abs() < 0.01);
    let fallback = check("3");
    assert_eq!(
        fallback["input_channel"],
        serde_json::json!({"unavailable":{"requested":3, "available":2}})
    );
    assert_eq!(fallback["status"], "silence");
    assert_eq!(
        selected["channel_peaks_dbfs"],
        fallback["channel_peaks_dbfs"]
    );
    assert_ne!(
        f.run(&["audio", "channel", "fake-mic", "--channel", "4"]).0,
        0
    );
    let listed = f.json(&["audio", "devices"]);
    assert_eq!(listed["devices"][0]["preferred_channel"], 3);
    assert!(f.json(&["audio", "pin-status"])["pinned_mic"].is_null());
    f.json(&["audio", "channel", "fake-mic", "--average"]);
    assert_eq!(f.json(&["setup", "mic-test"])["input_channel"], "average");
}

#[test]
fn microphone_check_drops_peaks_when_resampling_leaves_no_audio() {
    let mut f = Fixture::new();
    let mut mic = FakeMicCapture::new(48_000);
    mic.chunks = 1;
    mic.chunk_len = 2;
    mic.failure = Some("input disconnected".into());
    f.deps.mic = Box::new(mic);
    let check = f.json(&["setup", "mic-test"]);
    assert_eq!(check["status"], "no_audio");
    assert_eq!(check["channel_peaks_dbfs"], serde_json::json!([]));
}

#[test]
fn parity_setup_checks_show_pin_saved_audio_and_voice_readings() {
    let f = Fixture::new();
    assert_eq!(f.json(&["audio", "pin-status"])["pinned_mic"], Value::Null);
    assert!(f.json(&["audio", "check-status"])["last"].is_null());
    let cfg = Config::update(&f.data_dir(), |c| {
        c.audio.pinned_mic = Some("disconnected-synthetic-device".into());
        c.set_audio_check(broscribe_core::config::AudioCheckChoice {
            saved_order: 0,
            input_uid: "synthetic-input".into(),
            input_channel: None,
            output_uid: "synthetic-output".into(),
            output_data_source: Some("Synthetic headphones".into()),
            echo_handling: "none".into(),
        });
        Ok(())
    })
    .unwrap();
    assert_eq!(cfg.0.audio_checks.len(), 1);
    assert_eq!(f.json(&["audio", "pin-status"])["connected"], false);
    assert_eq!(
        f.json(&["audio", "check-status"])["output_name"],
        "Synthetic headphones"
    );
    let check = f.json(&["setup", "mic-test"]);
    assert_eq!(check["seconds"], 2);
    assert!((check["channel_peaks_dbfs"][0].as_f64().unwrap() + 6.02).abs() < 0.01);
    let (code, out, err) = f.run(&["setup", "mic-test"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Channel 1 peak: -6.0 dBFS"), "{out}");
    f.json(&["setup", "--name", "Synthetic Me", "--non-interactive"]);
    let lib = Library::open_existing(f.lib()).unwrap();
    let person = lib.self_person().unwrap().unwrap();
    let folder = lib.person_dir(&person.id).join("enrollment");
    std::fs::create_dir_all(&folder).unwrap();
    let library_bytes = || {
        f.json(&["library", "disk-usage"])["library_bytes"]
            .as_u64()
            .unwrap()
    };
    let before = library_bytes();
    write_wav(&folder.join("synthetic-reading.wav"), &[0.0; 16]);
    assert_eq!(library_bytes(), before + 76);
    let voice = f.json(&["setup", "voice-status"]);
    assert_eq!(voice["readings"], 1);
    assert_eq!(voice["bytes"], 76);
    let plan = f.json(&["setup", "model-check"]);
    assert!(plan["download_bytes"].as_u64().unwrap() > 0);
    assert!(plan["low_disk"].is_boolean());
}

/// The MCP tool runs the command without `--meetings`, so its answer names none.
#[test]
fn disk_usage_names_the_largest_meetings_only_when_asked() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.lib()).unwrap();
    let empty = f.json(&["library", "disk-usage", "--meetings"]);
    assert_eq!(empty["largest_meetings"], serde_json::json!([]));
    let id = import_one(&f, "synthetic-standup.wav");
    let totals = f.json(&["library", "disk-usage"]);
    assert!(totals.get("largest_meetings").is_none());
    let named = f.json(&["library", "disk-usage", "--meetings"]);
    let largest = named["largest_meetings"].as_array().unwrap();
    assert_eq!(largest.len(), 1, "{named}");
    assert_eq!(largest[0]["id"], id.as_str());
    assert!(largest[0]["title"].is_string());
    assert_eq!(largest[0]["audio_bytes"], totals["audio_bytes"]);

    // More audio beside a record linked from elsewhere names nobody.
    #[cfg(unix)]
    {
        use broscribe_core::schema::{Meeting, Source};
        let stray = f.lib().join("2026/01/2026-01-01-0900-stray-ffffff");
        std::fs::create_dir_all(&stray).unwrap();
        std::fs::write(stray.join("audio.wav"), vec![0; 5_000_000]).unwrap();
        let elsewhere = f.tmp.path().join("elsewhere.json");
        let started = "2026-01-01T09:00:00Z".parse().unwrap();
        let mut meeting = Meeting::new("m-ffffff".parse().unwrap(), Source::Recording, started);
        meeting.title = Some("Elsewhere".into());
        std::fs::write(&elsewhere, serde_json::to_vec(&meeting).unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, stray.join("meeting.json")).unwrap();
        // Whoever read the record would have the title.
        let library = Library::open_existing(f.lib()).unwrap();
        let read = library.load_meeting_without_segments_at(&stray).unwrap();
        assert_eq!(read.title, meeting.title);
        let after = f.json(&["library", "disk-usage", "--meetings"]);
        assert_eq!(after["largest_meetings"], named["largest_meetings"]);
        let audio = |report: &Value| report["audio_bytes"].as_u64().unwrap();
        assert_eq!(audio(&after), audio(&named) + 5_000_000);
    }
}

/// An index that is a link may belong to another library, and a folder at the
/// same place in both would take a title from there.
#[cfg(unix)]
#[test]
fn disk_usage_names_no_meeting_from_a_linked_or_missing_index() {
    use broscribe_core::paths::{INDEX_DB, INDEX_DIR};
    use broscribe_core::{fsutil, index::Index};
    use broscribe_platform::release_layout::is_reparse;
    use std::os::unix::fs::symlink;
    let (owner, other) = (Fixture::new(), Fixture::new());
    import_one(&owner, "synthetic-standup.wav");
    let named = owner.json(&["library", "disk-usage", "--meetings"]);
    assert!(named["largest_meetings"][0]["title"].as_str().is_some());
    let home = &Library::open_existing(owner.lib())
        .unwrap()
        .list_meeting_dirs()
        .unwrap()[0];
    let folder = other.lib().join(home.strip_prefix(owner.lib()).unwrap());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("audio.wav"), vec![0; 5000]).unwrap();

    let index = other.lib().join(INDEX_DIR);
    for linked in ["", INDEX_DIR, INDEX_DB] {
        if linked == INDEX_DB {
            std::fs::remove_file(&index).unwrap();
            std::fs::create_dir(&index).unwrap();
        }
        if !linked.is_empty() {
            symlink(owner.lib().join(linked), other.lib().join(linked)).unwrap();
        }
        let report = other.json(&["library", "disk-usage", "--meetings"]);
        assert_eq!(report["audio_bytes"], 5000, "{linked}");
        assert_eq!(
            report["largest_meetings"],
            serde_json::json!([]),
            "{linked}"
        );

        let models = other.tmp.path().join("models");
        let sizes = fsutil::library_breakdown(&other.lib(), &models, &is_reparse, &mut || Ok(()));
        let sizes = sizes.unwrap();
        assert_eq!(sizes.audio_bytes, 5000, "{linked}");
        assert_eq!(
            Index::largest_meetings_at(&other.lib(), &sizes.meeting_audio, &is_reparse).unwrap(),
            [],
            "{linked}"
        );
        // Even with link skipping disabled, `Index::open_unmigrated` refuses
        // symlinked `.index` and `.index/broscribe.sqlite` paths.
        if !linked.is_empty() {
            assert!(
                Index::largest_meetings_at(&other.lib(), &sizes.meeting_audio, &|_| false).is_err(),
                "{linked}"
            );
        }
    }
}

#[test]
fn short_review_list_settings_and_fenced_dry_run_report_retention() {
    use broscribe_core::config::Retention;
    use broscribe_core::retention::{self, KeepReason, Verdict};
    use broscribe_core::schema::Assignment;

    let mut fixture = Fixture::new();
    let root = fixture.tmp.path();
    fixture.deps.paths = Box::new(FakePaths::new(root));
    let id = MeetingId::parse(&import_one(&fixture, "short-voices.wav")).unwrap();
    let library = fixture.library();
    library
        .write(|tx| {
            let mut meeting = tx.load_meeting(&id)?;
            assert_eq!(meeting.speakers.len(), 2);
            meeting.speakers[0].talk_s = 2.999;
            meeting.speakers[1].talk_s = 3.0;
            for speaker in &mut meeting.speakers {
                speaker.assignment = Assignment::None;
                speaker.person_id = None;
                speaker.suggestion = None;
                speaker.centroid = None;
            }
            tx.save_meeting(&meeting)?;
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
    Config::update(&fixture.data_dir(), |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        Ok(())
    })
    .unwrap();
    let setting = |args: &[&str]| fixture.json(args)["review_min_speech_s"].clone();
    assert_eq!(setting(&["settings", "review-min-speech-s"]), 3.0);
    let normal = fixture.json(&["speakers", "review", "--limit", "1"]);
    assert_eq!(normal["speakers"].as_array().unwrap().len(), 1);
    assert_eq!(normal["speakers"][0]["too_short"], false);
    assert_eq!(normal["too_short"][0]["too_short"], true);
    let only = fixture.json(&["speakers", "review", "--too-short"]);
    assert!(only["speakers"].as_array().unwrap().is_empty());
    assert_eq!(only["too_short"], normal["too_short"]);
    assert_eq!(setting(&["settings", "review-min-speech-s", "3.1"]), 3.1);
    let preview = fixture.json(&["speakers", "dismiss-short", "--dry-run"]);
    assert_eq!(preview["voices"], 2);
    assert_eq!(preview["meetings"], 1);
    assert_eq!(preview["targets"].as_array().unwrap().len(), 2);
    assert_eq!(preview["recordings"][0]["meeting_id"], id.as_str());
    assert_eq!(preview["recordings"][0]["eligible_after_s"], 600);
    let (code, words, error) = fixture.run(&["speakers", "dismiss-short", "--dry-run"]);
    assert_eq!(code, 0, "{error}");
    assert!(
        words.contains("2 voices in 1 meeting")
            && words.contains("600 seconds")
            && words.contains("cannot bring deleted audio back"),
        "{words}"
    );
    assert_eq!(
        broscribe_core::ops::review_dismissed_count(&library).unwrap(),
        0
    );
    let (code, _, _) = fixture.run(&["speakers", "dismiss-short"]);
    assert_eq!(code, 2);

    // Another meeting arrives after the preview. Its only unnamed voice
    // must keep holding its recording until that occurrence is previewed.
    let new_id = library
        .write(|tx| {
            let mut arriving = tx.load_meeting(&id)?;
            let source = library.meeting_audio_path(&arriving)?.unwrap();
            arriving.id = MeetingId::random();
            arriving.speakers.truncate(1);
            let speaker = arriving.speakers[0].id;
            arriving
                .segments
                .retain(|line| line.speaker == Some(speaker));
            let dir = tx.create_meeting_dir(&arriving)?;
            std::fs::copy(source, dir.join(&arriving.recording.as_ref().unwrap().path)).unwrap();
            tx.save_meeting(&arriving)?;
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(arriving.id)
        })
        .unwrap();
    let (ok, error) = in_process_stdin(root, &["speakers", "dismiss-short", "--yes"], "");
    assert!(!ok, "{error}");
    assert_eq!(error["error"]["code"], "invalid_input", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--fence-stdin")
    );
    assert_eq!(
        broscribe_core::ops::review_dismissed_count(&library).unwrap(),
        0
    );

    Config::update(&fixture.data_dir(), |config| {
        config.retention = Retention::KeepForever;
        Ok(())
    })
    .unwrap();
    let (ok, refused) = in_process_stdin(
        root,
        &["speakers", "dismiss-short", "--yes", "--fence-stdin"],
        &preview.to_string(),
    );
    assert!(!ok, "{refused}");
    assert_eq!(refused["error"]["code"], "preview_changed", "{refused}");
    assert_eq!(
        broscribe_core::ops::review_dismissed_count(&library).unwrap(),
        0
    );

    Config::update(&fixture.data_dir(), |config| {
        config.retention = Retention::DeleteImmediately {
            wait_until_named: true,
        };
        Ok(())
    })
    .unwrap();

    let (ok, applied) = in_process_stdin(
        root,
        &["speakers", "dismiss-short", "--yes", "--fence-stdin"],
        &preview.to_string(),
    );
    assert!(ok, "{applied}");
    assert_eq!(applied["changed"].as_array().unwrap().len(), 2);
    assert!(
        applied["changed"]
            .as_array()
            .unwrap()
            .iter()
            .all(|target| target["meeting_id"] == id.as_str())
    );
    assert_eq!(
        fixture.json(&["speakers", "review", "--dismissed"])["dismissed"],
        2
    );
    let current = fixture.json(&["speakers", "dismiss-short", "--dry-run"]);
    assert_eq!(current["targets"].as_array().unwrap().len(), 1);
    assert_eq!(current["recordings"][0]["meeting_id"], new_id.as_str());
    assert_eq!(current["recordings"][0]["eligible_after_s"], 600);
    let arriving = library.load_meeting(&new_id).unwrap();
    let config = Config::load(&fixture.data_dir()).unwrap();
    assert_eq!(
        retention::eligible(
            &arriving,
            &config,
            broscribe_core::schema::now() + retention::DISMISS_GRACE,
            false
        ),
        Verdict::Keep(KeepReason::WaitingForNames)
    );
}

#[test]
fn restarted_search_job_cannot_send_to_a_replacement_server() {
    use broscribe_core::queue::{JobId, JobState, VECTORS_KIND, request_vectors};

    for state in [JobState::Failed, JobState::Done] {
        let f = Fixture::new();
        let meeting: broscribe_core::MeetingId =
            import_one(&f, "narrow-search.wav").parse().unwrap();
        let (original, original_requests) = observe_requests();
        enable_http(&f, "openai-embeddings", original);
        let selection = f.json(&["models", "use", "text_embedding", "openai-embeddings"]);
        assert_eq!(selection["refresh_queued"], 1);
        let (replacement, replacement_requests) = observe_requests();
        enable_http(&f, "openai-embeddings", replacement);
        let lib = f.library();
        let queue = Queue::open(f.lib()).unwrap();
        let job_id = JobId::for_key(VECTORS_KIND, &meeting.to_string());
        let approved = queue.get(&job_id).unwrap().input["search_confirmation"].clone();
        lib.write(|tx| {
            queue.set_state(tx, &job_id, state, None)?;
            request_vectors(tx, &meeting, None)?;
            Ok(())
        })
        .unwrap();
        let job = queue.get(&job_id).unwrap();
        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.input["search_confirmation"], approved);
        let (_, _, err) = f.run(&["queue", "work"]);
        assert_eq!(queue.get(&job_id).unwrap().state, JobState::Failed, "{err}");
        assert_eq!(original_requests(), 0);
        assert_eq!(replacement_requests(), 0);
    }
}

#[test]
fn queued_summary_and_template_refuse_a_different_transcript_at_dispatch() {
    use broscribe_core::queue::JobState;

    let f = Fixture::new();
    let meeting = import_one(&f, "generation-revision.wav");
    let (port, requests) = observe_requests();
    enable_http(&f, "openai-http", port);
    f.json(&["enrich", &meeting, "--queue", "--provider", "openai-http"]);
    f.json(&[
        "templates",
        "run",
        &meeting,
        "bant",
        "--queue",
        "--provider",
        "openai-http",
    ]);
    let lib = broscribe_core::Library::open(f.lib()).unwrap();
    broscribe_core::ops::with_index(&lib, |tx, index| {
        let mut saved = tx.load_meeting(&meeting.parse().unwrap())?;
        saved.segments[0].text.push_str(" A subsequent local edit.");
        tx.save_meeting(&saved)?;
        index.upsert_meeting(tx, &saved)
    })
    .unwrap();

    let (_, _, err) = f.run(&["queue", "work"]);
    let jobs = Queue::open(f.lib()).unwrap().jobs().unwrap();
    for kind in ["enrich", "template"] {
        let job = jobs.iter().find(|job| job.kind == kind).expect(kind);
        assert_eq!(job.state, JobState::Failed, "{job:?} {err}");
        assert_eq!(
            job.error.as_deref(),
            Some("The transcript changed. Summarise again."),
            "{job:?}"
        );
        assert!(!job.is_claimable(), "{job:?}");
    }
    assert_eq!(requests(), 0);
}

// ---- Part 4 (council round 15): ownership and holder rules in cleanup ----

/// R15A-3: full forget by person ID while `person.md` exists but cannot be
/// read refuses and changes nothing (it used to delete the profile, report
/// nothing pending and leave a name-only hint with its voice sample that
/// no retry could ever match). With access back, the forget removes them.
#[test]
#[cfg(unix)]
fn r15a3_forget_is_pending_while_the_profile_cannot_be_read() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = lib.new_person_id();
    let person = broscribe_core::schema::Person::new(id.clone(), "Fixture Person");
    lib.write(|tx| tx.save_person(&person)).unwrap();
    let hints = owned_hints(
        &lib,
        "profile",
        serde_json::json!([{
            "person_key": "fixture person", "name": "Fixture Person",
            "samples": [{"vector_b64":"AACAPgAAQD8="}],
        }]),
    );
    let profile = lib.person_dir(&id).join("person.md");
    chmod(&profile, 0o000);
    let (code, v) = json_fail(&f, &["people", "forget", id.as_str(), "--yes"]);
    let listed = f.json(&["cleanup", "list"]);
    chmod(&profile, 0o600);
    // Pending on the profile, in plain words with the one instruction; the
    // item and its path are in `cleanup list`.
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "cleanup_pending", "{v}");
    let message = v["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("Restore access to the person profile"),
        "{message}"
    );
    assert!(!message.contains("person.md"), "{message}");
    assert_eq!(listed["pending"][0]["target"]["kind"], "person", "{listed}");
    assert_eq!(
        listed["pending"][0]["items"][0]["path"],
        Value::from(profile.to_string_lossy().as_ref()),
        "{listed}"
    );
    assert!(profile.is_file());
    assert!(
        std::fs::read_to_string(&hints)
            .unwrap()
            .contains("AACAPgAAQD8=")
    );

    let done = f.json(&["people", "forget", id.as_str(), "--yes"]);
    assert_eq!(done["person_deleted"], true, "{done}");
    assert_eq!(done["hints_removed"], 1, "{done}");
    assert!(
        !std::fs::read_to_string(&hints)
            .unwrap()
            .contains("AACAPgAAQD8=")
    );
}

/// Imports one synthetic manifest entry whose external source ID is
/// `source_id`; the imported meeting.
#[cfg(unix)]
fn manifest_meeting(f: &Fixture, source_id: &str) -> broscribe_core::schema::Meeting {
    let manifest = f.tmp.path().join("manifest.json");
    let entry = serde_json::json!({"format": "broscribe-import-manifest", "version": 1,
        "meetings": [{"audio_path": f.wav("import.wav"), "source_id": source_id,
        "title": "Synthetic import"}]});
    std::fs::write(&manifest, entry.to_string()).unwrap();
    f.json(&["import", "--manifest", manifest.to_str().unwrap()]);
    let lib = f.library();
    let meeting = lib
        .load_meeting_at(&lib.list_meeting_dirs().unwrap()[0])
        .unwrap();
    assert_eq!(meeting.source, broscribe_core::schema::Source::Import);
    assert_eq!(meeting.source_id.as_deref(), Some(source_id));
    meeting
}

/// R15A-4: an imported meeting whose external source ID reads
/// `recording:<session>` is no recording. Deleting it leaves that stopped
/// session's final record job, its meeting-ID record and its unpublished
/// audio alone (it used to cancel the job and remove its folder).
#[test]
#[cfg(unix)]
fn r15a4_deleting_an_import_never_touches_a_recordings_final_job() {
    let f = Fixture::new();
    let s = "s-unrelated";
    let meeting = manifest_meeting(&f, &format!("recording:{s}"));
    let (journals, job_dir, audio) = unpublished_record(&f, s);
    let report = f.json(&["delete", meeting.id.as_str(), "--yes"]);
    assert_eq!(report["state"], "deleted", "{report}");
    assert_eq!(report["jobs_cancelled"], 0, "{report}");
    assert!(
        job_dir
            .join(broscribe_core::lifecycle::RECORD_MEETING_ID_FILE)
            .is_file()
    );
    let job = Queue::open(f.lib())
        .unwrap()
        .get(&broscribe_core::queue::JobId::for_key("record-final", s))
        .unwrap();
    assert_eq!(job.state, JobState::Queued, "{job:?}");
    assert!(journals.join(s).is_dir() && audio.is_file());
}

#[cfg(unix)]
fn discard_unpublished(
    f: &Fixture,
    lib: &Library,
    journal_root: PathBuf,
    session: &str,
) -> broscribe_core::lifecycle::DiscardReport {
    use broscribe_core::lifecycle as life;
    let opts = life::DeleteOptions {
        journal_root,
        cache_dir: None,
    };
    life::discard_session(
        lib,
        f.deps.process.as_ref(),
        &opts,
        session,
        life::CaptureOwnership::NoneRunning,
    )
    .unwrap()
}

/// Self-attack (R15A-4, the other direction): discarding recording `s`
/// never deletes an imported meeting whose external source ID reads
/// `recording:<s>`; the session's own unpublished audio still goes.
#[test]
#[cfg(unix)]
fn discarding_a_recording_never_deletes_an_import_whose_source_id_looks_like_it() {
    let f = Fixture::new();
    let s = "s-unrelated";
    let meeting = manifest_meeting(&f, &format!("recording:{s}"));
    let (journals, _, audio) = unpublished_record(&f, s);
    let lib = f.library();
    let report = discard_unpublished(&f, &lib, journals, s);
    assert!(report.complete, "{report:?}");
    assert_eq!(report.meetings_deleted, 0, "{report:?}");
    assert!(lib.meeting_exists(&meeting.id).unwrap());
    assert!(!audio.exists(), "the session's own unpublished audio goes");
}

/// Self-attack (R15A-4's class, recordings): a recording's source ID is in
/// the session namespace, so a manifest job whose external source ID
/// happens to read `recording:<session>`, for other audio, is not the
/// recording's: deleting the recording leaves it alone.
#[test]
#[cfg(unix)]
fn deleting_a_recording_never_cancels_a_manifest_job_named_like_its_session() {
    use broscribe_core::schema::ProcessingStatus;

    let f = Fixture::new();
    let s = "s-synthetic-test";
    let id = recording_meeting(&f, s, ProcessingStatus::Done);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let key = format!("recording:{s}");
    let other_audio = "d".repeat(64);
    let job = lib
        .write(|tx| {
            q.enqueue(
                tx,
                broscribe_core::queue::MANIFEST_KIND,
                &key,
                serde_json::json!({ "source_id": key, "sha256": other_audio }),
            )
        })
        .unwrap();
    let report = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(report["state"], "deleted", "{report}");
    assert_eq!(report["jobs_cancelled"], 0, "{report}");
    assert_eq!(q.get(&job).unwrap().state, JobState::Queued);
}

/// The recording's import job folder lost its record but keeps a verified
/// move journal: the user's original was renamed into it. Returns the job
/// folder and the staged original.
#[cfg(unix)]
fn record_less_move(f: &Fixture, id: &MeetingId) -> (PathBuf, PathBuf) {
    let (job, audio) = finished_job_with_copy(f, id);
    let dir = Queue::open(f.lib()).unwrap().job_dir(&job);
    std::fs::remove_file(dir.join("job.json")).unwrap();
    let sha = f
        .library()
        .load_meeting(id)
        .unwrap()
        .recording
        .unwrap()
        .sha256;
    let original = f.tmp.path().join("in/copied.wav");
    std::fs::rename(&original, &audio).unwrap();
    let journal = serde_json::json!({"source": original, "staged": "audio.wav", "sha256": sha,
        "bytes": std::fs::metadata(&audio).unwrap().len(), "renamed": true, "state": "verified"});
    std::fs::write(dir.join("move.json"), journal.to_string()).unwrap();
    (dir, audio)
}

/// R15A-5: A verified move journal can still protect the only copy when
/// the job record is gone. Both deletion paths flag the folder as `only_copy`.
/// Move the whole folder out, including the journal, before retrying.
#[test]
#[cfg(unix)]
fn r15a5_a_record_less_move_holds_retention_back_until_its_file_is_moved_out() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (dir, audio) = record_less_move(&f, &id);

    let plan = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(plan["verdict"], "cannot_inspect", "{plan}");
    assert_pending(&plan, &dir, "only_copy");
    let v = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_eq!(v["deleted"], false, "{v}");
    assert_pending(&v, &dir, "only_copy");
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_pending(&v, &dir, "only_copy");
    let lib = f.library();
    let rec = lib.load_meeting(&id).unwrap().recording.unwrap();
    assert_eq!(rec.state, broscribe_core::schema::RecordingState::Available);
    assert!(audio.is_file());

    // Following the instruction: the folder moves out, kept.
    move_out(&f, &dir);
    let retried = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
    assert_eq!(retried["state"], "deleted", "{retried}");
    let gone = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(gone["state"], "deleted", "{gone}");
    assert!(!dir.exists(), "the stale journal's folder went whole");
}

#[test]
#[cfg(unix)]
fn r22_retry_requires_a_pending_meeting_or_person() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let named = f.json(&["speakers", "name", id.as_str(), "S1", "Robin Synthetic"]);
    let person = broscribe_core::PersonId::parse(named["person_id"].as_str().unwrap()).unwrap();
    let lib = f.library();
    for target in [format!("meeting:{id}"), format!("person:{person}")] {
        let (_, answer) = json_fail(&f, &["cleanup", "retry", &target]);
        assert_eq!(answer["error"]["code"], "cleanup_not_pending", "{answer}");
        assert!(lib.meeting_exists(&id).unwrap());
        assert!(lib.load_person(&person).is_ok());
    }
}

#[test]
#[cfg(unix)]
fn r23_wait_is_queued() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let sha = q.get(&job).unwrap().key;
    lib.write(|tx| q.restart_finished(tx, "import", &sha, serde_json::json!({ "sha256": sha })))
        .unwrap();
    let live = q
        .claim(&lib, &job, f.deps.process.as_ref())
        .unwrap()
        .unwrap();
    let target = format!("meeting:{id}");
    let pending = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(pending["state"], "cleanup_pending", "{pending}");

    let feed = f.json(&["activity"]);
    let row = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == format!("cleanup-{target}"))
        .unwrap();
    assert_eq!(row["state"], "queued", "{row}");
    let words = row["progress"]["words"].as_str().unwrap();
    assert!(words.contains("Waiting for the job to finish"), "{row}");
    assert!(!words.contains(broscribe_core::cleanup::ADVICE), "{row}");
    assert!(audio.exists());
    live.release(&lib).unwrap();
}

#[test]
#[cfg(unix)]
fn dismiss_clears_an_untouched_removal() {
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let (blocked, audio) = record_less_move(&f, &id);
    let target = format!("meeting:{id}");
    let pending = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(pending["state"], "cleanup_pending", "{pending}");
    assert!(blocked.exists());
    let other = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
    let original = std::mem::replace(&mut f.deps.paths, other);
    let list = f.json(&["cleanup", "list"]);
    assert_eq!(list["pending"][0]["can_retry"], false, "{list}");
    for action in ["retry", "dismiss"] {
        let (_, error) = json_fail(&f, &["cleanup", action, &target]);
        assert_eq!(error["error"]["code"], "cleanup_other_profile", "{error}");
    }
    f.deps.paths = original;
    let result = f.json(&["cleanup", "dismiss", &target]);
    assert_eq!(result["state"], "dismissed", "{result}");
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
    assert!(audio.exists() && f.library().meeting_exists(&id).unwrap());
}

#[test]
#[cfg(unix)]
fn r25_keep_clears_the_untouched_recording_removal() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (blocked, _) = record_less_move(&f, &id);
    let pending = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_pending(&pending, &blocked, "only_copy");
    f.json(&["retention", "keep", id.as_str()]);

    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
    let lib = f.library();
    let meeting = lib.load_meeting(&id).unwrap();
    assert_eq!(
        meeting.recording.as_ref().unwrap().retention_override,
        Some(broscribe_core::schema::RetentionOverride::Keep)
    );
    let audio = lib.meeting_audio_path(&meeting).unwrap().unwrap();
    assert!(std::fs::File::open(audio).is_ok());
}

#[test]
#[cfg(unix)]
fn listing_keeps_a_moved_recording_pending_until_its_record_is_restored() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let dir = f.library().meeting_dir(&id).unwrap();
    let record = dir.join("meeting.json");
    let original = std::fs::read(&record).unwrap();
    std::fs::write(&record, b"{ damaged").unwrap();
    delete_immediately(&f);
    let applied = f.json(&["retention", "apply"]);
    assert_eq!(
        applied["pending"][0]["items"][0]["reason"],
        "restore_meeting"
    );
    let moved = f.tmp.path().join("moved-recording");
    std::fs::rename(&dir, &moved).unwrap();
    let list = f.json(&["cleanup", "list"]);
    assert_eq!(list["pending"].as_array().unwrap().len(), 1);
    let target = format!("recording:{id}");
    let answer = f.json(&["cleanup", "retry", &target]);
    assert_eq!(answer["state"], "pending", "{answer}");
    assert_eq!(answer["pending"]["items"], list["pending"][0]["items"]);
    std::fs::rename(moved, &dir).unwrap();
    std::fs::write(record, original).unwrap();
    assert_eq!(f.json(&["cleanup", "retry", &target])["state"], "deleted");
    assert!(!f.lib().join(broscribe_core::cleanup::PENDING_FILE).exists());
}

#[test]
#[cfg(unix)]
fn r22_retry_names_the_reading_when_its_pending_profile_was_moved_out() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let person = lib.new_person_id();
    let folder = lib.person_dir(&person);
    let profile = folder.join("person.md");
    let reading = folder.join("enrollment/reading.wav");
    std::fs::create_dir_all(reading.parent().unwrap()).unwrap();
    write_wav(&reading, &conversation());
    std::fs::write(&profile, b"\xff\xfe unreadable").unwrap();
    delete_immediately(&f);
    let applied = f.json(&["retention", "apply"]);
    assert_eq!(applied["pending"][0]["target"]["id"], person.as_str());
    move_out(&f, &profile);

    let target = format!("readings:{person}");
    let answer = f.json(&["cleanup", "retry", &target]);
    assert_eq!(answer["state"], "pending", "{answer}");
    let items = pending_items(&answer);
    assert_eq!(items.len(), 1);
    assert_eq!(Path::new(&items[0].0), reading);
    move_out(&f, &reading);
    assert_eq!(f.json(&["cleanup", "retry", &target])["state"], "gone");
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
}

/// Self-attack (R15A-5's class, automatic retention): a record-less move
/// folder is never cleaned by retention: the recording's removal is pending
/// on it (`only_copy`), never done silently around it.
#[test]
#[cfg(unix)]
fn retention_reports_a_record_less_move_it_leaves() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, audio) = record_less_move(&f, &id);
    let lib = f.library();
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            let rec = m.recording.as_mut().unwrap();
            rec.retention_override = Some(broscribe_core::schema::RetentionOverride::DeleteNow);
            Ok(())
        })
    })
    .unwrap();
    // Pending on the folder keeping the user's original: nothing goes,
    // nothing is reported deleted.
    let report = f.json(&["retention", "apply"]);
    assert!(report["deleted"].as_array().unwrap().is_empty(), "{report}");
    assert_eq!(
        report["pending"][0]["items"][0]["reason"], "only_copy",
        "{report}"
    );
    assert!(audio.is_file(), "the user's original stays");
}

/// Self-attack (R15A-5's class, stranded moves): an import job failed for
/// good while keeping a moved original in its folder. The delete refuses
/// and names the file. Moving it out lets the delete go on and leaves the
/// unmarked move journal in the folder.
#[test]
#[cfg(unix)]
fn a_stranded_move_holds_a_delete_back_only_until_its_file_is_moved_out() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let q = Queue::open(f.lib()).unwrap();
    let dir = q.job_dir(&job);
    let lib = f.library();
    lib.write(|tx| {
        q.set_state(
            tx,
            &job,
            JobState::Failed,
            Some("the move was left unfinished".into()),
        )
    })
    .unwrap();
    let sha = lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
    let journal = serde_json::json!({"source": f.tmp.path().join("in/gone.wav"),
        "staged": "audio.wav", "sha256": sha, "bytes": 3, "renamed": true,
        "state": "verified"});
    std::fs::write(dir.join("move.json"), journal.to_string()).unwrap();
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_pending(&v, &audio, "only_copy");
    assert!(lib.meeting_exists(&id).unwrap() && audio.is_file());

    move_out(&f, &audio);
    let done = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(done["state"], "deleted", "{done}");
    let journal = dir.join("move.json");
    assert!(journal.is_file());
    assert!(
        done["left_in_place"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({ "path": journal, "reason": "unlisted" }))
    );
    assert!(q.get(&job).is_err());
}

/// Self-attack (R15A-5's class, unreadable journal): a move journal that
/// does not read may protect anything, so the refusal never asks to move
/// "the file" (the journal) out, which would leave the audio unprotected:
/// it asks to move the whole folder out, and that lets the delete go on.
#[test]
#[cfg(unix)]
fn an_unreadable_move_journal_asks_for_the_whole_folder() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, audio) = finished_job_with_copy(&f, &id);
    let dir = Queue::open(f.lib()).unwrap().job_dir(&job);
    std::fs::remove_file(dir.join("job.json")).unwrap();
    std::fs::write(dir.join("move.json"), b"{ torn").unwrap();
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_pending(&v, &dir, "only_copy");
    let aside = f.tmp.path().join("set-aside");
    std::fs::rename(&dir, &aside).unwrap();
    let done = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(done["state"], "deleted", "{done}");
    assert!(aside.join("audio.wav").is_file(), "{audio:?} kept outside");
}

/// A running setup Try-it import of ended setup session `old-setup` with a
/// staged copy, whose live holder renewed its lease `age_s` ago.
#[cfg(unix)]
fn running_setup_import(f: &Fixture, age_s: i64) -> (PathBuf, PathBuf) {
    let lib = Library::open(f.lib()).unwrap();
    let admission =
        broscribe_core::maintenance::ModeLease::acquire(&f.data_dir(), std::time::Duration::ZERO)
            .unwrap();
    let lib = lib.with_mode_lease(std::sync::Arc::new(admission)).unwrap();
    let q = Queue::open(lib.root()).unwrap();
    f.set_session(Some("new-setup"));
    let wav = f.wav("old-setup.wav");
    let input = serde_json::json!({"path": wav, "sha256": "old-setup-key", "handling": "copy",
        "setup_session": [f.data_dir(), "old-setup"]});
    let id = lib
        .write(|tx| q.enqueue(tx, "import", "old-setup-key", input))
        .unwrap();
    let dir = q.job_dir(&id);
    let audio = dir.join("audio.wav");
    std::fs::copy(&wav, &audio).unwrap();
    lib.write(|tx| q.record_owned_file(tx, &id, &audio))
        .unwrap();
    let record = dir.join("job.json");
    let mut r: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    r["state"] = Value::from("running");
    std::fs::write(&record, r.to_string()).unwrap();
    set_lease_age(&record, age_s);
    (record, audio)
}

/// R15A-6: the setup sweep takes a job over only once its earlier holder
/// can no longer write into its folder (the shared holder rule, decided
/// under the queue lock by the takeover): a live holder that renewed a
/// minute ago keeps its job and staged copy (it used to be taken over with
/// the claim timeout and removed); past the grace, the sweep discards it.
#[test]
#[cfg(unix)]
fn r15a6_setup_recovery_waits_for_a_stalled_holder() {
    let f = Fixture::new();
    let (record, audio) = running_setup_import(&f, 60);
    let first = f.json(&["queue", "discard-setup"]);
    assert_eq!(first["discarded"], serde_json::json!([]), "{first}");
    assert!(audio.is_file() && record.is_file());

    set_lease_age(&record, 3_600);
    let later = f.json(&["queue", "discard-setup"]);
    assert_eq!(later["discarded"].as_array().unwrap().len(), 1, "{later}");
    assert!(!audio.exists() && !record.exists());
}

/// Self-attack (R15A-2's usability): a saved recording that lost its
/// `source_id` never holds a discard back: a discard deletes only
/// provisional meetings, so it goes on and touches nothing of it.
#[test]
#[cfg(unix)]
fn a_saved_meeting_naming_no_session_does_not_hold_a_discard_back() {
    use broscribe_core::schema::ProcessingStatus;

    let f = Fixture::new();
    let saved = recording_meeting(&f, "s-saved-earlier", ProcessingStatus::Done);
    let lib = f.library();
    lib.write(|tx| {
        tx.update_meeting(&saved, |m| {
            m.source_id = None;
            Ok(())
        })
    })
    .unwrap();
    let s = "s-synthetic-a";
    let (root, _, audio) = unpublished_record(&f, s);
    let report = discard_unpublished(&f, &lib, root, s);
    assert!(report.complete, "{report:?}");
    assert!(report.saved_meeting.is_none());
    assert!(lib.meeting_exists(&saved).unwrap() && !audio.exists());
}

#[test]
#[cfg(unix)]
fn r16a1_delete_keeps_a_final_job_with_the_same_bare_key_as_the_manifest_id() {
    let f = Fixture::new();
    let session = "s-synthetic-47";
    let meeting = manifest_meeting(&f, session);
    let (journals, job, audio) = unpublished_record(&f, session);

    let report = f.json(&["delete", meeting.id.as_str(), "--yes"]);
    assert_eq!(report["state"], "deleted", "{report}");
    assert_eq!(report["jobs_cancelled"], 0, "{report}");
    assert!(job.join("meeting-id").is_file() && journals.join(session).is_dir() && audio.is_file());
}

#[cfg(unix)]
fn external_manifest_copy(f: &Fixture, id: &MeetingId) -> (PathBuf, PathBuf) {
    let lib = f.library();
    let meeting = lib.load_meeting(id).unwrap();
    assert!(meeting.source_id.is_none());
    let rec = meeting.recording.unwrap();
    let q = Queue::open(lib.root()).unwrap();
    let key = "synthetic-archive-47";
    let job = lib
        .write(|tx| {
            q.enqueue(
                tx,
                broscribe_core::queue::MANIFEST_KIND,
                key,
                serde_json::json!({"source_id": key, "sha256": rec.sha256}),
            )
        })
        .unwrap();
    let dir = q.job_dir(&job);
    let audio = dir.join("audio.wav");
    std::fs::copy(lib.meeting_dir(id).unwrap().join(rec.path), &audio).unwrap();
    (dir, audio)
}

#[cfg(unix)]
fn saved_recording_without_source_id(f: &Fixture) -> (MeetingId, PathBuf, PathBuf) {
    use broscribe_core::{lifecycle as life, schema::ProcessingStatus};

    let session = "s-synthetic-partial";
    let id = recording_meeting(f, session, ProcessingStatus::Done);
    let lib = f.library();
    let (journals, job, _) = unpublished_record(f, session);
    let journal = journals.join(session);
    let manifest = journal.join(life::SESSION_MANIFEST);
    let mut meta: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    meta["started_at"] = serde_json::to_value(lib.load_meeting(&id).unwrap().started_at).unwrap();
    std::fs::write(&manifest, meta.to_string()).unwrap();
    std::fs::write(journal.join("system-000000.pcm"), [0u8; 32]).unwrap();
    std::fs::write(job.join(life::RECORD_MEETING_ID_FILE), id.as_str()).unwrap();
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            m.source_id = None;
            Ok(())
        })
    })
    .unwrap();
    (id, journal, job)
}

#[test]
#[cfg(unix)]
fn r16a5_scheduler_exhaustion_preserves_setup_staging_until_holder_grace_ends() {
    let f = Fixture::new();
    let (record, audio) = running_setup_import(&f, 60);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let mut j: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    j["attempts"] = Value::from(2);
    std::fs::write(&record, j.to_string()).unwrap();
    let exhaust = || {
        lib.write(|tx| q.fail_exhausted(tx, f.deps.process.as_ref()))
            .unwrap()
    };

    assert!(exhaust().is_empty(), "scheduler dropped an active holder");
    let first = f.json(&["queue", "discard-setup"]);
    assert_eq!(first["discarded"], serde_json::json!([]), "{first}");
    assert!(record.is_file() && audio.is_file());

    set_lease_age(&record, 3_600);
    assert_eq!(exhaust().len(), 1);
    let later = f.json(&["queue", "discard-setup"]);
    assert_eq!(later["discarded"].as_array().unwrap().len(), 1, "{later}");
    assert!(!record.exists() && !audio.exists());
}

#[test]
#[cfg(unix)]
fn r16a6_protected_invalid_job_recovery_advice_unblocks_delete_and_retention() {
    for retention in [false, true] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        let (dir, audio) = record_less_move(&f, &id);
        std::fs::write(dir.join("job.json"), b"{").unwrap();
        let args = if retention {
            vec!["retention", "delete-now", id.as_str(), "--yes"]
        } else {
            vec!["delete", id.as_str(), "--yes"]
        };
        let answer = f.json(&args);
        assert!(
            answer["state"] == "cleanup_pending" || answer["deleted"] == false,
            "{answer}"
        );
        assert!(
            pending_items(&answer)
                .iter()
                .any(|(p, _)| Path::new(p) == dir),
            "{answer}"
        );
        assert!(audio.is_file());
        let rescued = f.tmp.path().join("rescued");
        std::fs::rename(dir, &rescued).unwrap();
        let done = f.json(&args);
        if retention {
            assert_eq!(done["deleted"], true, "{done}");
        } else {
            assert_eq!(done["state"], "deleted", "{done}");
        }
        assert!(rescued.join("audio.wav").is_file());
    }
}

#[test]
#[cfg(unix)]
fn r17_probe_import_hash_cannot_equal_a_manifest_source_id() {
    let f = Fixture::new();
    let external = "e".repeat(64);
    let meeting = manifest_meeting(&f, &external);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let other = lib
        .write(|tx| {
            q.enqueue(
                tx,
                "import",
                &external,
                serde_json::json!({"sha256": external}),
            )
        })
        .unwrap();

    let report = f.json(&["delete", meeting.id.as_str(), "--yes"]);
    assert_eq!(report["jobs_cancelled"], 0, "{report}");
    assert_eq!(q.get(&other).unwrap().state, JobState::Queued);
}

#[test]
#[cfg(unix)]
fn r17_probe_direct_worker_claim_cannot_drop_an_exhausted_live_holder() {
    let f = Fixture::new();
    let (record, audio) = running_setup_import(&f, 60);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let mut j: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let id = broscribe_core::queue::JobId::parse(j["id"].as_str().unwrap()).unwrap();
    j["attempts"] = Value::from(2);
    std::fs::write(&record, j.to_string()).unwrap();

    assert!(
        q.claim(&lib, &id, f.deps.process.as_ref())
            .unwrap()
            .is_none()
    );
    assert_eq!(q.get(&id).unwrap().state, JobState::Running);
    assert!(q.get(&id).unwrap().lease.is_some());
    assert_eq!(
        f.json(&["queue", "discard-setup"])["discarded"],
        serde_json::json!([])
    );
    assert!(audio.is_file());
}

#[test]
#[cfg(unix)]
fn r16f8_meeting_delete_keeps_the_stalled_last_attempts_copy_after_the_queue_scan() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let (job, audio) = finished_job_with_copy(&f, &id);
    let q = Queue::open(lib.root()).unwrap();
    let record = q.job_dir(&job).join("job.json");
    let mut j: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    j["state"] = Value::from("running");
    j["attempts"] = Value::from(2);
    std::fs::write(&record, j.to_string()).unwrap();
    set_lease_age(&record, 60);

    let probe = f.deps.process.as_ref();
    let scan = q
        .snapshot()
        .unwrap()
        .pending_work(probe, &|_| Duration::ZERO);
    let exhausted = lib.write(|tx| q.fail_exhausted(tx, probe)).unwrap();
    let args = ["delete", id.as_str(), "--yes"];
    let pending = f.json(&args);
    assert_eq!(pending["state"], "cleanup_pending", "{pending}");
    assert!(scan.exhausted.is_empty() && scan.runnable.is_empty() && scan.wake_at.is_some());
    assert!(exhausted.is_empty() && audio.is_file());

    set_lease_age(&record, 3_600);
    assert_eq!(f.json(&args)["state"], "deleted");
    assert!(!audio.exists());
}

#[test]
#[cfg(unix)]
fn r16f9_manifest_source_ids_and_meeting_ids_and_hashes_are_distinct() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let sha = lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
    let q = Queue::open(lib.root()).unwrap();
    let jobs: Vec<_> = [id.as_str(), sha.as_str()]
        .into_iter()
        .map(|key| {
            let job = lib
                .write(|tx| {
                    q.enqueue(
                        tx,
                        broscribe_core::queue::MANIFEST_KIND,
                        key,
                        serde_json::json!({"source_id": key, "sha256": "e".repeat(64)}),
                    )
                })
                .unwrap();
            std::fs::write(q.job_dir(&job).join("audio.wav"), b"unrelated audio").unwrap();
            job
        })
        .collect();

    let answer = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(answer["state"], "deleted", "{answer}");
    assert_eq!(answer["jobs_cancelled"], 0, "{answer}");
    for job in jobs {
        assert_eq!(q.get(&job).unwrap().state, JobState::Queued);
        assert!(q.job_dir(&job).join("audio.wav").is_file());
    }
}

#[test]
#[cfg(unix)]
fn r17_probe_recordless_audio_with_a_different_fingerprint_stays() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (dir, audio) = external_manifest_copy(&f, &id);
    std::fs::remove_file(dir.join("job.json")).unwrap();
    write_wav(&audio, &sine(330.0, 3.0, 0.5));

    let report = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(report["state"], "deleted", "{report}");
    assert!(audio.is_file());
}

#[test]
#[cfg(unix)]
fn r17_probe_a_manifest_hash_shaped_folder_key_cannot_authorize_cleanup() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let hash = lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
    let q = Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            q.enqueue(
                tx,
                broscribe_core::queue::MANIFEST_KIND,
                &hash,
                serde_json::json!({"source_id": hash, "sha256": "e".repeat(64)}),
            )
        })
        .unwrap();
    let dir = q.job_dir(&job);
    let audio = dir.join("audio.wav");
    write_wav(&audio, &sine(330.0, 3.0, 0.5));
    std::fs::remove_file(dir.join("job.json")).unwrap();

    assert_eq!(
        f.json(&["delete", id.as_str(), "--yes"])["state"],
        "deleted"
    );
    assert!(audio.is_file());
}

#[test]
#[cfg(unix)]
fn r17_probe_a_matching_journal_timestamp_is_not_enough_to_delete_it() {
    let f = Fixture::new();
    let (id, journal, job) = saved_recording_without_source_id(&f);
    let lib = f.library();
    std::fs::remove_dir_all(&job).unwrap();

    let args = ["delete", id.as_str(), "--yes"];
    // A timestamp never names a journal: no ledger of the meeting lists it,
    // so it stays where it is.
    let answer = f.json(&args);
    assert_eq!(answer["state"], "deleted", "{answer}");
    assert!(journal.is_dir() && !lib.meeting_exists(&id).unwrap());
}

#[cfg(unix)]
fn cleanup_manifest(f: &Fixture, source_id: Option<&str>) -> Value {
    let path = f.tmp.path().join("cleanup-manifest.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "format": "broscribe-import-manifest",
            "version": 1,
            "meetings": [{
                "audio_path": f.wav("copied.wav"),
                "source_id": source_id,
                "speaker_hints": [{"name": "Synthetic Example", "ranges": [[0.5, 4.5]]}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    f.json(&["import", "--manifest", path.to_str().unwrap()])
}

#[test]
#[cfg(unix)]
fn r17a1_manifest_dedup_never_adopts_an_external_id_into_a_recording() {
    let f = Fixture::new();
    let (id, _, _) = saved_recording_without_source_id(&f);
    std::fs::remove_dir_all(f.lib().join("2026/11/2026-11-16-1000-untitled-00abcd")).unwrap();

    let result = cleanup_manifest(&f, Some("recording:s-other-stop"));
    assert_eq!(result["existing"], 1, "{result}");
    assert!(f.library().load_meeting(&id).unwrap().source_id.is_none());
}

#[test]
#[cfg(unix)]
fn r18_probe_external_ids_do_not_claim_recording_ids_in_manifest_lookup() {
    let f = Fixture::new();
    let session = "s-synthetic-in-library";
    let recorded = recording_meeting(&f, session, broscribe_core::schema::ProcessingStatus::Done);
    let source_id = format!("recording:{session}");
    let other = f.passage_wav("distinct.wav", 900.);
    let path = f.tmp.path().join("namespace-manifest.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "format": "broscribe-import-manifest",
            "version": 1,
            "meetings": [{"audio_path":other, "source_id":source_id}]
        })
        .to_string(),
    )
    .unwrap();
    let args = ["import", "--manifest", path.to_str().unwrap()];
    assert_eq!(f.json(&args)["resolved"], 1);
    assert_eq!(f.json(&args)["existing"], 1);
    let lib = f.library();
    let saved = lib.load_meeting(&recorded).unwrap();
    assert_eq!(saved.source_id.as_deref(), Some(source_id.as_str()));
    assert_eq!(saved.source, broscribe_core::schema::Source::Recording);
}

#[test]
#[cfg(unix)]
fn r18_probe_delete_scrubs_a_settled_jobs_target_hint_checkpoint() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let (job, _) = finished_job_with_copy(&f, &id);
    let folder = Queue::open(lib.root()).unwrap().job_dir(&job);
    let hints = folder.join("hints.json");
    let checkpoint = serde_json::json!({"meeting_id": id}).to_string();
    Queue::open(lib.root())
        .unwrap()
        .write_metadata(&job, "hints.json", checkpoint.as_bytes())
        .unwrap();

    let answer = f.json(&["delete", id.as_str(), "--yes"]);
    assert_eq!(answer["state"], "deleted", "{answer}");
    assert!(!hints.exists());
}

fn delete_immediately(f: &Fixture) {
    Config::update(&f.data_dir(), |c| {
        c.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        Ok(())
    })
    .unwrap();
}

#[test]
#[cfg(unix)]
fn r18a6_keep_refuses_a_recording_that_is_already_deleted() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let deleted = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_eq!(deleted["deleted"], true, "{deleted}");
    let meeting_file = lib.meeting_dir(&id).unwrap().join("meeting.json");
    let saved = std::fs::read(&meeting_file).unwrap();

    for command in ["keep", "stop-keeping"] {
        let (code, refused) = json_fail(&f, &["retention", command, id.as_str()]);
        assert_eq!(code, 1, "{command}: {refused}");
        assert_eq!(
            refused["error"]["code"], "recording_unavailable",
            "{refused}"
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("already deleted")),
            "{refused}"
        );
    }
    assert_eq!(
        std::fs::read(&meeting_file).unwrap(),
        saved,
        "nothing changed"
    );
    let record = lib.load_meeting(&id).unwrap().recording.unwrap();
    assert_eq!(
        record.state,
        broscribe_core::schema::RecordingState::Deleted
    );
    assert_eq!(
        record.retention_override,
        Some(broscribe_core::schema::RetentionOverride::DeleteNow)
    );
}

#[test]
#[cfg(unix)]
fn r18a4_a_blocked_move_waits_before_the_scheduler_runs_it_again() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let original = f.tmp.path().join("in/copied.wav").canonicalize().unwrap();
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            let r = m.recording.as_mut().unwrap();
            r.handling = broscribe_core::schema::Handling::Move;
            r.original_path = Some(original.clone());
            Ok(())
        })
    })
    .unwrap();
    let rec = lib.load_meeting(&id).unwrap().recording.unwrap();
    let dest = lib.meeting_dir(&id).unwrap().join(&rec.path);
    let q = Queue::open(lib.root()).unwrap();
    let jid = lib
        .write(|tx| {
            q.enqueue(
                tx,
                "import",
                &rec.sha256,
                serde_json::json!({"path": original, "sha256": rec.sha256}),
            )
        })
        .unwrap();
    std::fs::write(
        q.job_dir(&jid).join("move.json"),
        serde_json::json!({"source": original, "staged": "audio.wav", "dest": dest, "sha256": rec.sha256, "bytes": rec.bytes, "state": "committed", "renamed": false}).to_string(),
    )
    .unwrap();
    let probe = f.deps.process.as_ref();
    let pending = || {
        q.snapshot()
            .unwrap()
            .pending_work(probe, &|_| Duration::from_secs(3600))
    };

    chmod(&dest, 0);
    let (code, out, err) = f.run(&["--json", "queue", "work", "--once"]);
    let job = q.get(&jid).unwrap();
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(
        job.attempts, 0,
        "a blocked check spends no processing attempt"
    );
    let work = pending();
    assert!(!work.runnable.contains(&jid), "{work:?}");
    let wake = work.wake_at.expect("the blocked move waits for a deadline");
    assert_eq!(Some(wake), job.not_before);
    assert!(wake > broscribe_core::schema::now());
    // Another automatic pass before the deadline leaves it waiting.
    f.run(&["--json", "queue", "work", "--once"]);
    let again = q.get(&jid).unwrap();
    assert_eq!((again.updated_at, again.attempts), (job.updated_at, 0));

    // After access returns and the deadline passes, it settles.
    chmod(&dest, 0o600);
    let path = q.job_dir(&jid).join("job.json");
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["not_before"] = Value::from("2000-01-01T00:00:00+00:00");
    std::fs::write(&path, record.to_string()).unwrap();
    assert!(pending().runnable.contains(&jid));
    f.json(&["queue", "work", "--once"]);
    assert!(q.get(&jid).is_err() || q.get(&jid).unwrap().state == JobState::Done);
    assert!(dest.exists());
}

#[cfg(unix)]
fn use_foreign_centroids(lib: &Library, id: &MeetingId, clear_segments: bool) {
    lib.write(|tx| {
        tx.update_meeting(id, |m| {
            for speaker in &mut m.speakers {
                if let Some(c) = speaker.centroid.as_mut() {
                    c.model = "foreign-model".into();
                }
            }
            if clear_segments {
                m.segments.clear();
            }
            Ok(())
        })
    })
    .unwrap();
}

/// Round 18 Fable 9 (item 8): a manifest whose meeting uses another
/// speaker model names that meeting, and following the advice — running
/// the same import again, the app's Try again — re-embeds it and resolves
/// the batch instead of repeating the same result.
#[test]
#[cfg(unix)]
fn r18_fable9_retrying_a_manifest_reembeds_the_meetings_it_names() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let model = lib.load_meeting(&id).unwrap().speakers[0]
        .centroid
        .as_ref()
        .unwrap()
        .model
        .clone();
    use_foreign_centroids(&lib, &id, false);

    let first = cleanup_manifest(&f, None);
    assert_eq!(first["rerun_requested"], true, "{first}");
    assert_eq!(first["retry_reason"], "reembed_meetings", "{first}");
    assert_eq!(first["reembed_meetings"][0], id.as_str(), "{first}");
    assert_eq!(first["resolved"], 0, "{first}");

    let retry = cleanup_manifest(&f, None);
    assert_eq!(retry["rerun_requested"], false, "{retry}");
    assert!(retry["retry_reason"].is_null(), "{retry}");
    assert_eq!(retry["resolved"], 1, "{retry}");
    let meeting = lib.load_meeting(&id).unwrap();
    assert!(
        meeting
            .speakers
            .iter()
            .filter_map(|s| s.centroid.as_ref())
            .all(|c| c.model == model),
        "the retry re-embedded the meeting with {model}"
    );
}

/// Part 7 probe: Keep and Stop keeping against retention and delete. A
/// Keep under an immediate policy holds the next pass; a recording that
/// retention deleted, or a meeting that was deleted, is reported as it is
/// and nothing is saved.
#[test]
#[cfg(unix)]
fn r19_probe_keep_and_stop_keeping_race_retention_and_delete() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let audio = lib
        .meeting_dir(&id)
        .unwrap()
        .join(lib.load_meeting(&id).unwrap().recording.unwrap().path);
    let kept = f.json(&["retention", "keep", id.as_str()]);
    assert_eq!(kept["retention_override"], "keep", "{kept}");
    delete_immediately(&f);
    let pass = f.json(&["retention", "apply"]);
    assert_eq!(pass["deleted"].as_array().map(Vec::len), Some(0), "{pass}");
    assert!(audio.exists());

    // The file went behind BroScribe's back: Keep says so, changes nothing.
    let hidden = audio.with_extension("hidden");
    std::fs::rename(&audio, &hidden).unwrap();
    let (code, missing) = json_fail(&f, &["retention", "stop-keeping", id.as_str()]);
    assert_eq!(
        (code, &missing["error"]["code"]),
        (1, &Value::from("recording_unavailable")),
        "{missing}"
    );
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is missing")
    );
    std::fs::rename(&hidden, &audio).unwrap();

    f.json(&["retention", "stop-keeping", id.as_str()]);
    let pass = f.json(&["retention", "apply"]);
    assert_eq!(pass["deleted"].as_array().map(Vec::len), Some(1), "{pass}");
    for command in ["keep", "stop-keeping"] {
        let (code, refused) = json_fail(&f, &["retention", command, id.as_str()]);
        assert_eq!(
            (code, &refused["error"]["code"]),
            (1, &Value::from("recording_unavailable")),
            "{refused}"
        );
    }
    let record = lib.load_meeting(&id).unwrap().recording.unwrap();
    assert_eq!(record.retention_override, None);

    f.json(&["delete", id.as_str(), "--yes"]);
    let (code, gone) = json_fail(&f, &["retention", "keep", id.as_str()]);
    assert_eq!(
        (code, &gone["error"]["code"]),
        (1, &Value::from("not_found")),
        "{gone}"
    );
}

// ---- Part 8 (council round 19: R19A-1..8, Fable 9-11) ----

/// R19A-1: a retryable failed reprocess job (lease released) is claimed
/// while retention's locked plan runs. The claim waits for the cleanup
/// fence: when it gets the job, the commit the plan decided has finished
/// (the audio is gone), never between the plan and the unlink.
#[test]
#[cfg(unix)]
fn r19a1_a_claim_during_retention_waits_for_its_commit() {
    use broscribe_core::process::ProcessProbe;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Runs its hook (until it says it fired) whenever the holder of the
    /// sentinel job is asked about.
    struct Hook<F>(AtomicBool, F);
    impl<F: Fn() -> bool + Send + Sync> ProcessProbe for Hook<F> {
        fn is_alive(&self, pid: u32) -> bool {
            if pid == 32121 && !self.0.load(Ordering::SeqCst) && (self.1)() {
                self.0.store(true, Ordering::SeqCst);
            }
            pid != 32121
        }
        fn current_pid(&self) -> u32 {
            1234
        }
    }
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let audio = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    let (retryable, sentinel_job) = lib
        .write(|tx| {
            Ok((
                q.enqueue(
                    tx,
                    "reprocess",
                    id.as_str(),
                    serde_json::json!({"meeting_id": id}),
                )?,
                q.enqueue(
                    tx,
                    "playback-cache",
                    "clock",
                    serde_json::json!({"meeting_id": id}),
                )?,
            ))
        })
        .unwrap();
    let worker = FakeProcessProbe::new(22222);
    let first = q.claim(&lib, &retryable, &worker).unwrap().unwrap();
    first.fail(&lib, "synthetic").unwrap();
    first.release(&lib).unwrap();
    // A settled job whose holder the probe asks about: the hook.
    let sentinel = q
        .claim(&lib, &sentinel_job, &FakeProcessProbe::new(32121))
        .unwrap()
        .unwrap();
    sentinel
        .commit(&lib, JobState::Done, |_, _| Ok(()))
        .unwrap();
    // Keep the probe hook without a lease that could still be committing.
    let path = q.job_dir(&sentinel_job).join("job.json");
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["lease"]["renewed_at"] =
        serde_json::json!(broscribe_core::schema::now() - chrono::TimeDelta::hours(1));
    std::fs::write(path, record.to_string()).unwrap();
    // The meeting's ledger lists it, as its writer would.
    broscribe_core::ledger::Store::library(lib.root())
        .record(
            &broscribe_core::ledger::Owner::Meeting(id.clone()),
            &q.job_dir(&sentinel_job),
            broscribe_core::ledger::Kind::Job,
        )
        .unwrap();
    delete_immediately(&f);
    let cfg = Config::load(&f.data_dir()).unwrap();
    let audio_at_claim = Mutex::new(None);
    let claimed = Mutex::new(None);
    std::thread::scope(|scope| {
        let probe = Hook(AtomicBool::new(false), || {
            // Only once the library lock is held: the locked plan.
            let busy = lib
                .clone()
                .with_lock_wait(Duration::ZERO)
                .write(|_| Ok(()))
                .is_err();
            if !busy {
                return false;
            }
            let (q, lib, worker, audio, job) = (&q, &lib, &worker, &audio, &retryable);
            let (at_claim, claimed) = (&audio_at_claim, &claimed);
            scope.spawn(move || {
                let lease = q.claim(lib, job, worker).unwrap();
                *at_claim.lock().unwrap() = Some(audio.exists());
                *claimed.lock().unwrap() = Some(lease);
            });
            // Long enough for an unfenced claim to land before the commit.
            std::thread::sleep(Duration::from_millis(300));
            true
        });
        let report = broscribe_pipeline::retention::apply(
            &lib,
            &cfg,
            &probe,
            &broscribe_pipeline::retention::RetentionOptions {
                meetings: Some(vec![id.clone()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            probe.0.load(Ordering::SeqCst),
            "the hook ran in the locked plan"
        );
        assert_eq!(report.deleted.len(), 1, "{report:?}");
        assert_eq!(report.kept_for_live_jobs, 0);
    });
    assert_eq!(
        *audio_at_claim.lock().unwrap(),
        Some(false),
        "the claim got the job only after the commit removed the audio"
    );
    let lease = claimed.into_inner().unwrap().unwrap();
    assert!(
        lease.is_some(),
        "the retry is admitted once the commit ends"
    );
    assert!(!audio.exists());
    lease.unwrap().release(&lib).unwrap();
    sentinel.release(&lib).unwrap();
}

/// A blocked playback unlink leaves both files for retry after the meeting
/// record has been updated.
#[test]
#[cfg(unix)]
fn r19a3_a_playback_cache_left_behind_is_reported_and_removed_later() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let meeting = lib.load_meeting(&id).unwrap();
    let rec = meeting.recording.as_ref().unwrap();
    let dir = f
        .cache_dir()
        .join(broscribe_core::retention::PLAYBACK_CACHE_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    let cache = broscribe_core::ops::playback_cache_candidate(
        &f.cache_dir(),
        meeting.started_at,
        &rec.sha256,
        1,
    )
    .unwrap();
    let audio = lib.meeting_dir(&id).unwrap().join(&rec.path);
    std::fs::copy(&audio, &cache).unwrap();
    list_playback_cache(&f, &id, &cache);
    chmod(&dir, 0o500);
    let answer = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    let (code, out, _) = f.run(&["retention", "apply", "--meeting", id.as_str()]);
    chmod(&dir, 0o700);
    // The operation stays pending until the cache and audio are removed.
    assert_eq!(answer["deleted"], false, "{answer}");
    assert_pending(&answer, &cache, "not_removed");
    assert_eq!(
        answer["pending_summary"],
        "1 item couldn't be removed; 1 wasn't removed yet."
    );
    assert_eq!(answer["recording_state"], "deleted", "{answer}");
    assert!(audio.exists() && cache.exists());
    assert_eq!(code, 0);
    assert!(out.contains("pending"), "{out}");
    assert!(out.contains(broscribe_core::cleanup::ADVICE), "{out}");
    let retry = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    assert!(!cache.exists() && !audio.exists(), "{retry}");
}

/// R19A-6: a manifest naming a foreign-model meeting whose recording is
/// gone is no retry: the reason says the recording is unavailable, names
/// the meeting, and no run asks to be repeated.
#[test]
#[cfg(unix)]
fn r19a6_a_reembedding_without_audio_is_not_offered_again() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    use_foreign_centroids(&lib, &id, false);
    let first = cleanup_manifest(&f, None);
    assert_eq!(first["reembed_meetings"][0], id.as_str(), "{first}");
    let audio = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    std::fs::remove_file(audio).unwrap();
    for _ in 0..2 {
        let v = cleanup_manifest(&f, None);
        assert_eq!(v["retry_reason"], "reembed_unavailable", "{v}");
        assert_eq!(v["rerun_requested"], false, "{v}");
        assert!(v["reembed_meetings"].is_null(), "{v}");
        assert_eq!(
            v["reembed_unavailable"][0]["meeting_id"],
            id.as_str(),
            "{v}"
        );
        assert!(
            v["notes"].to_string().contains("put it back where it was"),
            "{v}"
        );
        assert_eq!(v["reembed_unavailable"][0]["reason"], "missing", "{v}");
    }
    // R20B-6: a recording deleted by retention cannot come back (importing
    // the original finds this meeting unchanged): the note says so and
    // never offers a restore.
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            m.recording.as_mut().unwrap().state = broscribe_core::schema::RecordingState::Deleted;
            Ok(())
        })
    })
    .unwrap();
    let v = cleanup_manifest(&f, None);
    assert_eq!(v["reembed_unavailable"][0]["reason"], "deleted", "{v}");
    let notes = v["notes"].to_string();
    assert!(notes.contains("recording was deleted"), "{v}");
    assert!(
        !notes.contains("put it back") && !notes.contains("import"),
        "{v}"
    );
}

/// R20A-8: a re-embedding that ran on a readable recording and found no
/// speech it could use is no retry to offer again: the next run says so
/// (`reason: no_usable_speech`) and asks for no rerun.
#[test]
#[cfg(unix)]
fn r20a8_a_reembedding_that_finds_no_speech_is_not_offered_again() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    // No speech left to embed for any speaker.
    use_foreign_centroids(&lib, &id, true);
    let first = cleanup_manifest(&f, None);
    assert_eq!(first["reembed_meetings"][0], id.as_str(), "{first}");
    for _ in 0..2 {
        let v = cleanup_manifest(&f, None);
        assert_eq!(v["rerun_requested"], false, "{v}");
        assert_eq!(v["retry_reason"], "reembed_unavailable", "{v}");
        assert_eq!(
            v["reembed_unavailable"][0]["reason"], "no_usable_speech",
            "{v}"
        );
        assert!(
            v["notes"]
                .to_string()
                .contains("found no speech it could use"),
            "{v}"
        );
    }
}

/// R19A-7: Keep refuses an owned recording whose path is a dangling
/// symlink (or a folder): available means it opens as audio.
#[test]
#[cfg(unix)]
fn r19a7_keep_refuses_a_recording_that_does_not_open() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let audio = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    std::fs::remove_file(&audio).unwrap();
    std::os::unix::fs::symlink(audio.with_extension("absent"), &audio).unwrap();
    let (code, refused) = json_fail(&f, &["retention", "keep", id.as_str()]);
    assert_eq!(code, 1, "{refused}");
    assert_eq!(
        refused["error"]["code"], "recording_unavailable",
        "{refused}"
    );
    std::fs::remove_file(&audio).unwrap();
    std::fs::create_dir(&audio).unwrap();
    let (code, refused) = json_fail(&f, &["retention", "keep", id.as_str()]);
    assert_eq!(
        (code, &refused["error"]["code"]),
        (1, &Value::from("recording_unavailable"))
    );
    assert!(
        lib.load_meeting(&id)
            .unwrap()
            .recording
            .unwrap()
            .retention_override
            .is_none(),
        "nothing was saved"
    );
}

/// Part 8 probe (interleaving): a claim made while a meeting deletion
/// plans and commits waits for the cleanup fence as well.
#[test]
#[cfg(unix)]
fn r20_probe_a_claim_waits_for_a_held_cleanup_fence() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let job = lib
        .write(|tx| {
            q.enqueue(
                tx,
                "reprocess",
                id.as_str(),
                serde_json::json!({"meeting_id": id}),
            )
        })
        .unwrap();
    let fence = broscribe_core::lock::CleanupFence::acquire(lib.root(), Duration::ZERO).unwrap();
    let waited = std::thread::scope(|scope| {
        let claim = scope.spawn(|| q.claim(&lib, &job, f.deps.process.as_ref()));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!claim.is_finished(), "a claim passed a held fence");
        drop(fence);
        claim.join().unwrap()
    });
    waited.unwrap().unwrap().release(&lib).unwrap();
}

/// Part 8 probe (symlinks): a cache replaced by a link stays in place and is
/// reported; the recording itself still goes (round 43: a link affects only
/// the entries through it). The outside file is never touched.
#[test]
#[cfg(unix)]
fn r20_probe_a_linked_playback_cache_is_left_in_place_not_followed() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let meeting = lib.load_meeting(&id).unwrap();
    let audio = lib.meeting_audio_path(&meeting).unwrap().unwrap();
    let rec = meeting.recording.unwrap();
    let dir = f
        .cache_dir()
        .join(broscribe_core::retention::PLAYBACK_CACHE_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    let outside = f.tmp.path().join("outside.wav");
    std::fs::write(&outside, b"synthetic").unwrap();
    let link = broscribe_core::ops::playback_cache_candidate(
        &f.cache_dir(),
        meeting.started_at,
        &rec.sha256,
        1,
    )
    .unwrap();
    std::fs::write(&link, b"synthetic cache").unwrap();
    list_playback_cache(&f, &id, &link);
    // The cache BroScribe made was replaced by a link: it is no longer what
    // the ledger lists, so it stays (reported), and what it points at too.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let answer = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_eq!(answer["deleted"], true, "{answer}");
    assert_eq!(
        answer["left_in_place"][0]["path"],
        link.display().to_string()
    );
    assert_eq!(answer["left_in_place"][0]["reason"], "changed", "{answer}");
    assert!(!audio.exists());
    assert_eq!(std::fs::read_link(&link).unwrap(), outside);
    assert_eq!(std::fs::read(&outside).unwrap(), b"synthetic");
}

/// Lists `file` in meeting `id`'s ledger of the fixture's cache, as the
/// playback writer does.
#[cfg(unix)]
fn list_playback_cache(f: &Fixture, id: &MeetingId, file: &Path) {
    use broscribe_core::ledger::{Kind, Owner, Store};
    Store::cache(&f.cache_dir(), f.library().root())
        .record(&Owner::Meeting(id.clone()), file, Kind::PlaybackCache)
        .unwrap();
}

#[cfg(unix)]
#[path = "cli/removal_cut.rs"]
mod removal_cut;

#[cfg(unix)]
mod r33_references {
    use super::*;

    fn playback(f: &Fixture, name: &str) -> PathBuf {
        let dir = f.cache_dir().join("playback");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn r33_cache_import_survives_switching_libraries() {
        let f = Fixture::new();
        let original = playback(&f, &format!("{}.wav", "a".repeat(64)));
        write_wav(&original, &conversation());
        let imported = f.json(&[
            "import",
            original.to_str().unwrap(),
            "--handling",
            "reference",
        ]);
        let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
        let lib = f.library();
        let second = Library::open(f.tmp.path().join("second-library")).unwrap();
        for library in [&lib, &second] {
            broscribe_integrations::sweep_profile_caches(library, &f.data_dir(), &f.cache_dir());
        }
        let recording = lib.load_meeting(&id).unwrap().recording.unwrap();
        assert!(lib.meeting_dir(&id).unwrap().join(recording.path).is_file());
        assert_eq!(recording.handling, broscribe_core::schema::Handling::Copy);
        assert!(imported["copied_from_managed_storage"].as_bool().unwrap());
    }

    fn legacy_reference(retention: bool) {
        let f = Fixture::new();
        let first = copied_meeting(&f);
        let lib = f.library();
        let hash = lib.load_meeting(&first).unwrap().recording.unwrap().sha256;
        if retention {
            f.json(&["retention", "policy", "keep", "--yes"]);
            f.json(&["retention", "delete-now", first.as_str(), "--yes"]);
        }
        let source = f.wav("legacy.wav");
        write_wav(&source, &sine(250.0, 3.0, 0.2));
        let imported = f.json(&[
            "import",
            source.to_str().unwrap(),
            "--handling",
            "reference",
        ]);
        let second = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
        let original = playback(&f, &format!("{hash}.wav"));
        let export = playback(&f, &format!("{hash}-personal-export.wav"));
        std::fs::rename(source, &original).unwrap();
        std::fs::write(&export, b"synthetic export").unwrap();
        let mut meeting = lib.load_meeting(&second).unwrap();
        let recording = meeting.recording.as_mut().unwrap();
        recording.path = original.clone();
        recording.original_path = Some(original.clone());
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        if retention {
            f.json(&["retention", "apply"]);
        } else {
            assert_eq!(
                f.json(&["delete", first.as_str(), "--yes"])["state"],
                "deleted"
            );
        }
        assert!(original.is_file());
        assert!(export.is_file());
    }

    #[test]
    fn r33_retention_preserves_existing_cache_references() {
        legacy_reference(true);
    }

    #[test]
    fn r33_meeting_deletion_preserves_existing_cache_references() {
        legacy_reference(false);
    }

    fn dismiss_and_delete(f: &mut Fixture) -> PathBuf {
        let id = copied_meeting(f);
        let lib = f.library();
        let mut meeting = lib.load_meeting(&id).unwrap();
        meeting.title = Some("Synthetic closed review".into());
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let marker = lib.root().join(".deleting").join(format!("{id}.json"));
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, b"{").unwrap();
        f.json(&["cleanup", "list"]);
        f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("profile-b")));
        f.json(&[
            "cleanup",
            "dismiss",
            &format!("meeting:{id}"),
            "--from-other-profile",
        ]);
        assert_eq!(
            f.json(&["delete", id.as_str(), "--yes"])["state"],
            "deleted"
        );
        assert_eq!(
            f.json(&["cleanup", "list"])["pending"],
            serde_json::json!([])
        );
        assert!(marker.is_file());
        marker
    }

    #[test]
    fn r33_dismissed_legacy_marker_allows_orphan_cache_sweep() {
        let mut f = Fixture::new();
        let marker = dismiss_and_delete(&mut f);
        let gone = MeetingId::parse(marker.file_stem().unwrap().to_str().unwrap()).unwrap();
        let orphan = broscribe_core::ops::playback_cache_candidate(
            &f.cache_dir(),
            broscribe_core::schema::now(),
            &"f".repeat(64),
            1,
        )
        .unwrap();
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, b"synthetic cache").unwrap();
        list_playback_cache(&f, &gone, &orphan);
        let t0 = broscribe_core::schema::now();
        broscribe_integrations::sweep_profile_caches_at(
            &f.library(),
            &f.data_dir(),
            &f.cache_dir(),
            t0,
        );
        assert!(orphan.is_file(), "phase 1 keeps copy during 24 h grace");
        broscribe_integrations::sweep_profile_caches_at(
            &f.library(),
            &f.data_dir(),
            &f.cache_dir(),
            t0 + broscribe_integrations::PLAYBACK_ORPHAN_GRACE,
        );
        assert!(!orphan.exists());
    }

    #[test]
    fn r33_completed_deletion_scrubs_dismissed_meeting_title() {
        let mut f = Fixture::new();
        dismiss_and_delete(&mut f);
        let state =
            std::fs::read_to_string(f.lib().join(broscribe_core::cleanup::PENDING_FILE)).unwrap();
        assert!(!state.contains("Synthetic closed review"), "{state}");
    }
}

#[test]
fn r41_reference_imports_copy_from_a_library_awaiting_index_rebuild() {
    let source = Fixture::new();
    let original = source.wav("synthetic-original.wav");
    let moved = source.json(&["import", original.to_str().unwrap(), "--handling", "move"]);
    let owner = MeetingId::parse(moved["meeting_id"].as_str().unwrap()).unwrap();
    let lib = source.library();
    let folder = lib.meeting_dir(&owner).unwrap();
    let audio = folder.join(lib.load_meeting(&owner).unwrap().recording.unwrap().path);
    let index = lib.root().join(".index");
    let parked = source.tmp.path().join("parked-index");
    std::fs::rename(&index, &parked).unwrap();

    let imported: Vec<_> = [&audio, &folder]
        .into_iter()
        .map(|path| {
            let target = Fixture::new();
            let report =
                target.json(&["import", path.to_str().unwrap(), "--handling", "reference"]);
            let row = report["imported"].get(0).unwrap_or(&report);
            let id = MeetingId::parse(row["meeting_id"].as_str().unwrap()).unwrap();
            (target, id, row["copied_from_managed_storage"].clone())
        })
        .collect();

    std::fs::rename(parked, index).unwrap();
    let removed = source.json(&["retention", "delete-now", owner.as_str(), "--yes"]);
    assert_eq!(removed["deleted"], true, "{removed}");
    assert!(!audio.exists());
    for (target, id, copied) in imported {
        assert_eq!(
            target.json(&["meeting", "check-recording", id.as_str()])["state"],
            "available"
        );
        assert_eq!(copied, true);
    }
}

#[test]
fn r39_library_reference_imports_copy_instead() {
    use broscribe_core::schema::Handling;

    let source = Fixture::new();
    let target = Fixture::new();
    let source_lib = Library::open(source.lib()).unwrap();
    let source_dir = source_lib.root().join("inbox");
    std::fs::create_dir_all(&source_dir).unwrap();
    let single = source_dir.join("single.wav");
    write_wav(&single, &conversation());
    let imported = target.json(&[
        "import",
        single.to_str().unwrap(),
        "--handling",
        "reference",
    ]);
    assert_eq!(imported["copied_from_managed_storage"], true, "{imported}");

    let folder = source_dir.join("folder");
    std::fs::create_dir_all(&folder).unwrap();
    let track = folder.join("track.wav");
    write_wav(&track, &sine(250.0, 3.0, 0.2));
    let imported = target.json(&[
        "import",
        folder.to_str().unwrap(),
        "--handling",
        "reference",
    ]);
    assert_eq!(
        imported["imported"][0]["copied_from_managed_storage"], true,
        "{imported}"
    );

    std::fs::remove_file(track).unwrap();
    let lib = target.library();
    let dirs = lib.list_meeting_dirs().unwrap();
    assert_eq!(dirs.len(), 2);
    for dir in dirs {
        let recording = lib.load_meeting_at(&dir).unwrap().recording.unwrap();
        assert_eq!(recording.handling, Handling::Copy);
        assert!(dir.join(recording.path).is_file());
    }
}

#[test]
fn models_use_text_embedding_off_and_retired_potion_migration_work() {
    let f = Fixture::new();

    // Turning text_embedding off clears the saved model, works with
    // --require-installed, and rejects other roles with "off".
    let off = f.json(&[
        "models",
        "use",
        "text_embedding",
        "off",
        "--require-installed",
    ]);
    assert_eq!(off["role"], "text_embedding");
    assert_eq!(off["id"], "off");
    assert_eq!(off["previous"], "multilingual-e5-small");
    assert_eq!(off["changed"], true);
    assert_eq!(off["kind"], "off");
    assert_eq!(off["refresh_queued"], 0);
    assert_eq!(
        Config::load(&f.data_dir()).unwrap().profile.text_embedding,
        ""
    );

    let off_again = f.json(&["models", "use", "text_embedding", "off"]);
    assert_eq!(off_again["previous"], "off");
    assert_eq!(off_again["changed"], false);
    assert_eq!(off_again["kind"], "off");

    let back = f.json(&["models", "use", "text_embedding", "multilingual-e5-small"]);
    assert_eq!(back["previous"], "off");
    assert_eq!(back["changed"], true);

    let (code, out, _) = f.run(&["--json", "models", "use", "asr", "off"]);
    assert_eq!(code, 1, "{out}");
    let err: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(err["error"]["code"], "model_missing", "{err}");

    // Legacy config pointing at retired potion-multilingual-128m migrates in
    // memory, surfaces pending migration in models list, and lets verified
    // orphaned cache be removed cleanly.
    Config::update(&f.data_dir(), |c| {
        c.profile.text_embedding = "potion-multilingual-128m".into();
        Ok(())
    })
    .unwrap();
    let store = broscribe_models::ModelStore::new(&f.data_dir());
    let old_dir = store.model_dir("potion-multilingual-128m").unwrap();
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join("model.safetensors"), b"legacy weights").unwrap();
    store
        .mark_verified(&broscribe_models::VerifiedMarker {
            params: Default::default(),
            id: "potion-multilingual-128m".into(),
            sources: Vec::new(),
            files: vec![broscribe_models::store::InstalledFile {
                path: "model.safetensors".into(),
                bytes: 14,
                sha256: String::new(),
            }],
        })
        .unwrap();

    let listed = f.json(&["models", "list"]);
    let migrations = listed["migrations"].as_array().unwrap();
    assert!(
        migrations.iter().any(|m| m["role"] == "text_embedding"
            && m["from"] == "potion-multilingual-128m"
            && m["to"] == "multilingual-e5-small"),
        "{listed}"
    );
    let orphans = listed["orphaned_models"].as_array().unwrap();
    assert!(
        orphans
            .iter()
            .any(|o| o["id"] == "potion-multilingual-128m"),
        "{listed}"
    );

    let removed = f.json(&["models", "remove", "potion-multilingual-128m", "--yes"]);
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["orphan"], true);
    assert!(!old_dir.exists());

    // A custom provider sharing a retired text_embedding ID is rejected before
    // saving so config.toml cannot persist an immediately-migrated provider ID.
    let before = Config::load(&f.data_dir()).unwrap().profile.text_embedding;
    std::fs::write(
        f.data_dir().join("models.toml"),
        r#"
[[provider]]
id = "potion-multilingual-128m"
name = "Retired ID Provider"
vendor = "Synthetic"
purpose = "text_embedding"
runtime = "openai-compatible-http"
endpoint = "embeddings"
"#,
    )
    .unwrap();
    let (code, out, _) = f.run(&[
        "--json",
        "models",
        "use",
        "text_embedding",
        "potion-multilingual-128m",
    ]);
    assert_eq!(code, 1, "{out}");
    let err: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(err["error"]["code"], "invalid_input", "{err}");
    assert!(
        err["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("retired")),
        "{err}"
    );
    assert_eq!(
        Config::load(&f.data_dir()).unwrap().profile.text_embedding,
        before
    );
}

#[test]
fn f33_bulk_summary_include_outdated_binds_scope_revisions_provider_and_carries_action_edits() {
    use broscribe_core::schema::{Action, ActionOwner, ActionStatus, ImportKind, StatusSource};

    let f = Fixture::new();
    let missing_id = f.import_distinct("f33-missing.wav", 0.1);
    let stale_id = f.import_distinct("f33-stale.wav", 0.2);
    let current_id = f.import_distinct("f33-current.wav", 0.3);
    let other_id = f.import_distinct("f33-other.wav", 0.4);
    assert_eq!(
        std::collections::HashSet::from([
            missing_id.clone(),
            stale_id.clone(),
            current_id.clone(),
            other_id.clone(),
        ])
        .len(),
        4
    );

    let lib = f.library();
    lib.write(|tx| {
        let mut stale = tx.load_meeting(&stale_id)?;
        let action = Action {
            id: "a1".into(),
            text: "Send follow-up checklist".into(),
            owner_speaker: None,
            owner_name: Some("Avery Example".into()),
            original_owner: Some(ActionOwner {
                speaker: None,
                name: Some("Sam Example".into()),
            }),
            due_user_set: true,
            due: Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap()),
            at_s: 0.0,
            status: ActionStatus::Done,
            status_source: StatusSource::User,
            status_updated_at: Some(broscribe_core::schema::now()),
            stale: false,
        };
        stale.enrichment = Some(
            serde_json::from_value(serde_json::json!({
                "provider": "openai-http",
                "created_at": broscribe_core::schema::now(),
                "summary": "Old summary before speaker fix.",
                "stale": true,
                "revision": "old-rev",
                "decisions": [],
                "actions": [action],
                "topics": ["planning"],
                "keywords": [],
                "tags": []
            }))
            .unwrap(),
        );
        tx.save_meeting(&stale)?;

        let mut current = tx.load_meeting(&current_id)?;
        let rev = broscribe_core::index::meeting_window_revision(&current);
        current.enrichment = Some(
            serde_json::from_value(serde_json::json!({
                "provider": "openai-http",
                "created_at": broscribe_core::schema::now(),
                "summary": "Up-to-date summary.",
                "stale": false,
                "revision": rev
            }))
            .unwrap(),
        );
        tx.save_meeting(&current)?;

        let mut other = tx.load_meeting(&other_id)?;
        other.import_kind = ImportKind::OtherAudio;
        tx.save_meeting(&other)?;
        Ok(())
    })
    .unwrap();

    let summary_reply = serde_json::json!({
        "title": null,
        "summary": "Refreshed synthetic summary.",
        "decisions": [],
        "actions": [{
            "text": "Send follow-up checklist",
            "owner_speaker": null,
            "owner_name": "Sam Example",
            "due": null,
            "status": "open",
            "at_s": 0.0
        }],
        "topics": ["planning"],
        "keywords": [],
        "tags": []
    });
    let body = serde_json::json!({
        "choices": [{"message": {"content": summary_reply.to_string()}}]
    })
    .to_string();
    let (port, server) = serve_requests(2, body, |_, _| {});
    enable_http(&f, "openai-http", port);

    // Save a user template as the default so we can prove body-only edits
    // (same ID and name) invalidate the preview confirmation.
    broscribe_core::templates::save_user(
        &f.data_dir(),
        "weekly-batch",
        "Weekly batch",
        "",
        "Original template instructions.",
    )
    .unwrap();
    Config::update(&f.data_dir(), |config| {
        config.enrichment.default_template = Some("weekly-batch".into());
        Ok(())
    })
    .unwrap();

    // Bare `enrich --all --dry-run` defaults to missing-only (excludes stale, current, other-audio).
    let bare_preview = f.json(&["enrich", "--all", "--dry-run"]);
    assert_eq!(bare_preview["scope"], "missing_only", "{bare_preview}");
    assert_eq!(bare_preview["meetings"], 1, "{bare_preview}");
    assert_eq!(bare_preview["missing"], 1, "{bare_preview}");
    assert_eq!(bare_preview["replacing"], 0, "{bare_preview}");

    // Explicit `--missing-only` stays accepted and matches bare `--all`.
    let missing_preview = f.json(&["enrich", "--all", "--missing-only", "--dry-run"]);
    assert_eq!(
        missing_preview["scope"], "missing_only",
        "{missing_preview}"
    );
    assert_eq!(missing_preview["meetings"], 1, "{missing_preview}");
    assert_eq!(missing_preview["missing"], 1, "{missing_preview}");
    assert_eq!(missing_preview["replacing"], 0, "{missing_preview}");

    // `--missing-only` and `--include-outdated` are mutually exclusive.
    assert_eq!(
        f.run(&[
            "enrich",
            "--all",
            "--missing-only",
            "--include-outdated",
            "--dry-run"
        ])
        .0,
        2
    );

    // `--include-outdated` selects both missing and stale, disclosing replacing count.
    let outdated_preview = f.json(&["enrich", "--all", "--include-outdated", "--dry-run"]);
    assert_eq!(
        outdated_preview["scope"], "missing_and_outdated",
        "{outdated_preview}"
    );
    assert_eq!(outdated_preview["meetings"], 2, "{outdated_preview}");
    assert_eq!(outdated_preview["missing"], 1, "{outdated_preview}");
    assert_eq!(outdated_preview["replacing"], 1, "{outdated_preview}");

    #[track_caller]
    fn assert_preview_changed(f: &Fixture, token: &str) {
        let (code, response) = json_fail(
            f,
            &[
                "enrich",
                "--all",
                "--include-outdated",
                "--yes",
                "--expect-preview",
                token,
            ],
        );
        assert_eq!(code, 1, "{response}");
        assert_eq!(response["error"]["code"], "preview_changed", "{response}");
    }

    // A missing-only token cannot be replayed against `--include-outdated`.
    assert_preview_changed(
        &f,
        missing_preview["preview_confirmation"].as_str().unwrap(),
    );

    // A body-only edit to the saved template (keeping ID and name identical)
    // invalidates the bound preview confirmation.
    broscribe_core::templates::save_user(
        &f.data_dir(),
        "weekly-batch",
        "Weekly batch",
        "",
        "Edited template body instructions.",
    )
    .unwrap();
    assert_preview_changed(
        &f,
        outdated_preview["preview_confirmation"].as_str().unwrap(),
    );

    // Changing the existing stale summary invalidates a fresh preview even
    // when the transcript itself did not change.
    let before_stale_edit = f.json(&["enrich", "--all", "--include-outdated", "--dry-run"]);
    lib.write(|tx| {
        let mut stale = tx.load_meeting(&stale_id)?;
        stale.enrichment.as_mut().unwrap().summary = "Edited stale summary.".into();
        tx.save_meeting(&stale)
    })
    .unwrap();
    assert_preview_changed(
        &f,
        before_stale_edit["preview_confirmation"].as_str().unwrap(),
    );

    // Re-preview after the change, then change the provider model (CLI flag and
    // config.toml) to confirm provider binding invalidates the preview.
    let fresh_preview = f.json(&["enrich", "--all", "--include-outdated", "--dry-run"]);
    let fresh_token = fresh_preview["preview_confirmation"].as_str().unwrap();
    let (code, model_changed) = json_fail(
        &f,
        &[
            "enrich",
            "--all",
            "--include-outdated",
            "--yes",
            "--provider",
            "openai-http",
            "--model",
            "other-model",
            "--expect-preview",
            fresh_token,
        ],
    );
    assert_eq!(code, 1, "{model_changed}");
    assert_eq!(model_changed["error"]["code"], "preview_changed");

    Config::update(&f.data_dir(), |config| {
        config.providers.get_mut("openai-http").unwrap().model = Some("changed-in-config".into());
        Ok(())
    })
    .unwrap();
    assert_preview_changed(&f, fresh_token);
    Config::update(&f.data_dir(), |config| {
        config.providers.get_mut("openai-http").unwrap().model = Some("synthetic-model".into());
        Ok(())
    })
    .unwrap();

    // Bare `enrich --all --yes` applies missing-only: summarizes only `missing_id`,
    // leaving `stale_id` untouched.
    let bare_applied = f.json(&["enrich", "--all", "--yes"]);
    assert_eq!(bare_applied["status"], "complete", "{bare_applied}");
    let bare_enriched: Vec<&str> = bare_applied["enriched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["meeting_id"].as_str().unwrap())
        .collect();
    assert_eq!(bare_enriched, [missing_id.as_str()], "{bare_applied}");
    assert_eq!(
        lib.load_meeting(&stale_id)
            .unwrap()
            .enrichment
            .unwrap()
            .summary,
        "Edited stale summary.",
        "bare `enrich --all --yes` must not replace outdated summaries"
    );

    // Explicit `--include-outdated` now previews and replaces only `stale_id`,
    // carrying over user action edits while leaving current and other-audio untouched.
    let stale_only_preview = f.json(&["enrich", "--all", "--include-outdated", "--dry-run"]);
    assert_eq!(stale_only_preview["meetings"], 1, "{stale_only_preview}");
    assert_eq!(stale_only_preview["missing"], 0, "{stale_only_preview}");
    assert_eq!(stale_only_preview["replacing"], 1, "{stale_only_preview}");
    let stale_only_token = stale_only_preview["preview_confirmation"]
        .as_str()
        .unwrap()
        .to_owned();

    let applied = f.json(&[
        "enrich",
        "--all",
        "--include-outdated",
        "--yes",
        "--expect-preview",
        &stale_only_token,
    ]);
    assert_eq!(applied["status"], "complete", "{applied}");
    let enriched: Vec<&str> = applied["enriched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["meeting_id"].as_str().unwrap())
        .collect();
    assert_eq!(enriched, [stale_id.as_str()], "{applied}");

    let refreshed_stale = lib.load_meeting(&stale_id).unwrap();
    let refreshed_enrichment = refreshed_stale.enrichment.as_ref().unwrap();
    assert_eq!(refreshed_enrichment.summary, "Refreshed synthetic summary.");
    assert!(!refreshed_enrichment.stale);
    let carried = &refreshed_enrichment.actions[0];
    assert_eq!(carried.status, ActionStatus::Done);
    assert_eq!(carried.status_source, StatusSource::User);
    assert_eq!(carried.owner_name.as_deref(), Some("Avery Example"));
    assert_eq!(
        carried.due,
        Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap())
    );

    // Current summary and OtherAudio remain untouched.
    assert_eq!(
        lib.load_meeting(&current_id)
            .unwrap()
            .enrichment
            .unwrap()
            .summary,
        "Up-to-date summary."
    );
    assert!(lib.load_meeting(&other_id).unwrap().enrichment.is_none());
    server.join().unwrap();
}

#[test]
fn f33_batch_without_expect_preview_protects_worker_wins_and_continues_after_stale_edit() {
    use broscribe_core::index::windows::meeting_window_revision;
    use broscribe_core::schema::now;

    let f = Fixture::new();

    // Deterministic meeting-ID ordering is enforced by `home_dirs` (meeting IDs
    // sort ascending). Capture three meetings and sort them so we know which
    // runs first, second, and third.
    let mut ids = [
        f.import_distinct("f33-race-1.wav", 0.12),
        f.import_distinct("f33-race-2.wav", 0.23),
        f.import_distinct("f33-race-3.wav", 0.34),
    ];
    ids.sort();
    let (first_id, second_id, third_id) = (ids[0].clone(), ids[1].clone(), ids[2].clone());

    let lib = f.library();
    // Give `second_id` a stale summary and leave `first_id` and `third_id` missing.
    lib.write(|tx| {
        let mut second = tx.load_meeting(&second_id)?;
        second.enrichment = Some(
            serde_json::from_value(serde_json::json!({
                "provider": "openai-http",
                "created_at": now(),
                "summary": "Initial stale summary.",
                "stale": true,
                "revision": "older-rev"
            }))
            .unwrap(),
        );
        tx.save_meeting(&second)
    })
    .unwrap();

    let summary_reply = serde_json::json!({
        "title": null,
        "summary": "Batch generated summary.",
        "decisions": [],
        "actions": [],
        "topics": [],
        "keywords": [],
        "tags": []
    });
    let body = serde_json::json!({
        "choices": [{"message": {"content": summary_reply.to_string()}}]
    })
    .to_string();

    // While `first_id` is in flight, edit `second_id`'s stale summary and finish a fresh
    // summary on `third_id` so `second_id` reports `summary_changed` and `third_id` skips.
    let lib_root = f.lib().to_path_buf();
    let second_clone = second_id.clone();
    let third_clone = third_id.clone();
    let (port, server) = serve_once_with(body, move || {
        let hook_lib = Library::open(&lib_root).unwrap();
        hook_lib
            .write(|tx| {
                // User edits `second_id`'s stale summary while `first_id` runs.
                let mut second = tx.load_meeting(&second_clone)?;
                second.enrichment.as_mut().unwrap().summary = "User edited mid-batch.".into();
                tx.save_meeting(&second)?;

                // Background worker finishes a fresh summary for `third_id` while `first_id` runs.
                let mut third = tx.load_meeting(&third_clone)?;
                let rev = meeting_window_revision(&third);
                third.enrichment = Some(
                    serde_json::from_value(serde_json::json!({
                        "provider": "openai-http",
                        "created_at": now(),
                        "summary": "Worker fresh summary.",
                        "stale": false,
                        "revision": rev
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&third)
            })
            .unwrap();
    });
    enable_http(&f, "openai-http", port);

    // Run `--all --include-outdated --yes` WITHOUT `--expect-preview`.
    let applied = f.json(&["enrich", "--all", "--include-outdated", "--yes"]);
    assert_eq!(applied["status"], "complete", "{applied}");
    assert_eq!(
        applied["enriched"].as_array().unwrap().len(),
        1,
        "{applied}"
    );
    assert_eq!(applied["enriched"][0]["meeting_id"], first_id.as_str());
    assert_eq!(applied["failed"].as_array().unwrap().len(), 1, "{applied}");
    assert_eq!(applied["failed"][0]["meeting_id"], second_id.as_str());
    assert_eq!(applied["failed"][0]["code"], "summary_changed");
    assert_eq!(applied["skipped_existing"], 1, "{applied}");
    assert!(applied["not_started"].as_array().unwrap().is_empty());

    // Neither the edited stale summary nor the worker's fresh summary was overwritten.
    assert_eq!(
        lib.load_meeting(&second_id)
            .unwrap()
            .enrichment
            .unwrap()
            .summary,
        "User edited mid-batch."
    );
    assert_eq!(
        lib.load_meeting(&third_id)
            .unwrap()
            .enrichment
            .unwrap()
            .summary,
        "Worker fresh summary."
    );
    server.join().unwrap();
}

#[test]
fn f27_filtered_batch_export_previews_guards_roots_excludes_saved_notes_and_no_clobbers() {
    let f = Fixture::new();
    let import_distinct = |name: &str, marker: f32, title: &str, tag: &str| -> MeetingId {
        let path = f.tmp.path().join("in").join(name);
        let mut samples = conversation();
        samples[0] = marker;
        write_wav(&path, &samples);
        let id = MeetingId::parse(
            f.json(&["import", path.to_str().unwrap(), "--title", title])["meeting_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let _ = f.json(&["tag", id.as_str(), tag]);
        id
    };

    let m1 = import_distinct("f27-1.wav", 0.11, "Client X Kickoff", "+client-x");
    let m2 = import_distinct("f27-2.wav", 0.22, "Client X Review", "+client-x");
    let _m3 = import_distinct("f27-3.wav", 0.33, "Internal Sync", "+internal");

    // Store private Saved Notes on m1 so we can prove default batch export omits them.
    let lib = f.library();
    broscribe_core::ops::with_index(&lib, |tx, index| {
        let mut meeting = tx.load_meeting(&m1)?;
        meeting.notes_body = Some("SECRET_SAVED_NOTE_BODY".into());
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();

    // Refuse --out-dir inside library or data_dir.
    let lib_str = f.lib().to_string_lossy().into_owned();
    let data_str = f.data_dir().to_string_lossy().into_owned();
    for protected in [&lib_str, &data_str] {
        let (code, err) = json_fail(&f, &["export", "--out-dir", protected, "--tag", "client-x"]);
        assert_eq!(code, 1, "{err}");
        assert_eq!(err["error"]["code"], "invalid_input", "{err}");
    }

    let out_dir = f.tmp.path().join("vault-export");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out_str = out_dir.to_string_lossy().into_owned();

    let dry_run = [
        "export",
        "--out-dir",
        &out_str,
        "--tag",
        "client-x",
        "--dry-run",
    ];
    let apply = |token: &str| {
        json_fail(
            &f,
            &[
                "export",
                "--out-dir",
                &out_str,
                "--tag",
                "client-x",
                "--expect-preview",
                token,
            ],
        )
    };

    // Preview freezes matching IDs + unique filenames without writing any files.
    let preview = f.json(&dry_run);
    assert_eq!(preview["dry_run"], true, "{preview}");
    assert_eq!(preview["meetings"], 2, "{preview}");
    assert_eq!(preview["new_files"], 2, "{preview}");
    assert_eq!(preview["include_saved_notes"], false, "{preview}");
    assert_eq!(preview["existing_conflicts"], 0, "{preview}");
    let planned = preview["planned"].as_array().unwrap();
    assert_eq!(planned.len(), 2, "{preview}");
    let m1_entry = planned
        .iter()
        .find(|row| row["meeting_id"] == m1.as_str())
        .expect("m1 in preview");
    let m2_entry = planned
        .iter()
        .find(|row| row["meeting_id"] == m2.as_str())
        .expect("m2 in preview");
    let m1_file = m1_entry["filename"].as_str().unwrap().to_owned();
    let m2_file = m2_entry["filename"].as_str().unwrap().to_owned();
    assert!(m1_file.ends_with(&format!("-{m1}.md")), "{m1_file}");
    assert!(m2_file.ends_with(&format!("-{m2}.md")), "{m2_file}");
    assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 0);
    let token = preview["preview_confirmation"].as_str().unwrap();

    // Replacing the empty destination directory with a different empty directory
    // at the exact same path invalidates the bound preview token.
    let displaced = f.tmp.path().join("vault-export-displaced");
    std::fs::rename(&out_dir, &displaced).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    let (code, dir_replaced) = apply(token);
    assert_eq!(code, 1, "{dir_replaced}");
    assert_eq!(
        dir_replaced["error"]["code"], "preview_changed",
        "equal-path directory replacement must invalidate preview: {dir_replaced}"
    );
    assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 0);

    // Re-preview on the replacement folder, then pre-create m2's target file:
    // stale --expect-preview fails before writing anything.
    let preview_fresh = f.json(&dry_run);
    let token_fresh = preview_fresh["preview_confirmation"].as_str().unwrap();
    std::fs::write(out_dir.join(&m2_file), b"DO_NOT_OVERWRITE").unwrap();
    let (code, changed) = apply(token_fresh);
    assert_eq!(code, 1, "{changed}");
    assert_eq!(changed["error"]["code"], "preview_changed", "{changed}");
    assert!(!out_dir.join(&m1_file).exists());

    // Refresh preview: discloses existing conflict, and applying writes m1
    // (without Saved Notes, mode 0600 on Unix) while refusing to clobber m2.
    let preview2 = f.json(&dry_run);
    assert_eq!(preview2["new_files"], 1, "{preview2}");
    assert_eq!(preview2["existing_conflicts"], 1, "{preview2}");
    let (text_code, text_preview, _) = f.run(&dry_run);
    assert_eq!(text_code, 0, "{text_preview}");
    assert!(
        text_preview.contains("2 matching meeting(s): 1 new file(s)")
            && text_preview.contains("1 existing file(s)")
            && text_preview.contains("--dry-run --json"),
        "{text_preview}"
    );
    let token2 = preview2["preview_confirmation"].as_str().unwrap();
    let (code, partial) = apply(token2);
    assert_eq!(code, 1, "{partial}");
    assert_eq!(partial["status"], "partial", "{partial}");
    assert_eq!(partial["include_saved_notes"], false, "{partial}");
    assert_eq!(
        partial["exported"].as_array().unwrap().len(),
        1,
        "{partial}"
    );
    assert_eq!(partial["exported"][0]["meeting_id"], m1.as_str());
    assert_eq!(partial["failed"].as_array().unwrap().len(), 1, "{partial}");
    assert_eq!(partial["failed"][0]["meeting_id"], m2.as_str());
    assert_eq!(partial["failed"][0]["code"], "already_exists");
    assert!(partial["not_started"].as_array().unwrap().is_empty());

    // Directory holds ONLY the expected visible files — zero leftover scratch dotfiles.
    let mut actual_entries: Vec<String> = std::fs::read_dir(&out_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    actual_entries.sort();
    let mut expected_entries = vec![m1_file.clone(), m2_file.clone()];
    expected_entries.sort();
    assert_eq!(
        actual_entries, expected_entries,
        "batch export must leave zero hidden temporary files after success or conflict"
    );

    // Verify existing file stayed untouched and exported file omitted Saved Notes.
    assert_eq!(
        std::fs::read_to_string(out_dir.join(&m2_file)).unwrap(),
        "DO_NOT_OVERWRITE"
    );
    let m1_content = std::fs::read_to_string(out_dir.join(&m1_file)).unwrap();
    assert!(m1_content.contains("Client X Kickoff"), "{m1_content}");
    assert!(
        !m1_content.contains("SECRET_SAVED_NOTE_BODY"),
        "default batch export must exclude private Saved Notes"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(out_dir.join(&m1_file))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Opt-in Saved Notes requires explicit --include notes --include-saved-notes.
    let notes_dir = f.tmp.path().join("vault-with-notes");
    std::fs::create_dir_all(&notes_dir).unwrap();
    let notes_str = notes_dir.to_string_lossy().into_owned();
    let with_notes = f.json(&[
        "export",
        "--out-dir",
        &notes_str,
        "--query",
        "Kickoff",
        "--include",
        "notes",
        "--include-saved-notes",
    ]);
    assert_eq!(with_notes["status"], "complete", "{with_notes}");
    assert_eq!(with_notes["include_saved_notes"], true, "{with_notes}");
    let notes_content = std::fs::read_to_string(notes_dir.join(&m1_file)).unwrap();
    assert!(
        notes_content.contains("SECRET_SAVED_NOTE_BODY"),
        "{notes_content}"
    );
    let notes_entries: Vec<String> = std::fs::read_dir(&notes_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(notes_entries, vec![m1_file.clone()]);

    // Maintenance mode refuses `export --out-dir` (including `--dry-run`).
    f.json(&["maintenance", "enable"]);
    let (code, maint) = json_fail(&f, &["export", "--out-dir", &out_str, "--dry-run"]);
    assert_eq!(code, 1, "{maint}");
    assert_eq!(
        maint["error"]["code"],
        broscribe_core::maintenance::ERROR_CODE,
        "{maint}"
    );
    f.json(&["maintenance", "disable"]);
}

#[test]
fn f33_queued_default_template_falls_back_when_deleted_and_terminally_fails_when_edited() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use broscribe_core::queue::JobId;

    let f = Fixture::new();
    let first_id = f.import_distinct("f33-queued-1.wav", 0.14);
    let second_id = f.import_distinct("f33-queued-2.wav", 0.28);
    let third_id = f.import_distinct("f33-queued-3.wav", 0.42);
    let fourth_id = f.import_distinct("f33-queued-4.wav", 0.56);

    let summary_reply = serde_json::json!({
        "title": null,
        "summary": "Queued standard fallback summary.",
        "decisions": [],
        "actions": [],
        "topics": [],
        "keywords": [],
        "tags": []
    });
    let body = serde_json::json!({
        "choices": [{"message": {"content": summary_reply.to_string()}}]
    })
    .to_string();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let payloads = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let hits_bg = hits.clone();
    let stop_bg = stop.clone();
    let payloads_bg = payloads.clone();
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Read, Write};
        for stream in listener.incoming() {
            if stop_bg.load(Ordering::SeqCst) {
                break;
            }
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            if first.starts_with("GET ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut payload = vec![0u8; len];
            reader.read_exact(&mut payload).unwrap();
            payloads_bg
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&payload).into_owned());
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });
    enable_http(&f, "openai-http", port);

    // Part A: queue with a saved default template (no `--template` flag), delete
    // the template via the real `templates delete` command before worker claim,
    // and assert the worker falls back cleanly to Standard summary with a notice.
    f.json_stdin(
        &["templates", "new", "weekly-queued", "--stdin"],
        r#"{"name":"Weekly queued","body":"SENTINEL_DELETED_TEMPLATE_BODY"}"#,
    );
    f.json(&["enrich", "template", "set", "weekly-queued"]);

    let queued_first = f.json(&["enrich", first_id.as_str(), "--queue"]);
    let job1_id = JobId::parse(queued_first["job_id"].as_str().unwrap()).unwrap();
    let queue = Queue::open(f.lib()).unwrap();
    assert_eq!(
        queue.get(&job1_id).unwrap().input["template"],
        "weekly-queued"
    );

    f.json(&["templates", "delete", "weekly-queued"]);
    let (code, _out, err) = f.run(&["queue", "work", "--once"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains(
            "template weekly-queued is unavailable (not_found): the standard summary was used"
        ),
        "expected Standard fallback notice in worker stderr: {err}"
    );
    assert!(
        queue.get(&job1_id).is_err() || queue.get(&job1_id).unwrap().state == JobState::Done,
        "deleted default template job should complete cleanly"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        !payloads.lock().unwrap()[0].contains("SENTINEL_DELETED_TEMPLATE_BODY"),
        "fallback run must use Standard summary instructions"
    );
    let lib = f.library();
    assert_eq!(
        lib.load_meeting(&first_id)
            .unwrap()
            .enrichment
            .expect("first meeting should complete with Standard fallback")
            .summary,
        "Queued standard fallback summary."
    );

    // Part B: re-create default template, queue a second meeting, apply a
    // body-only edit via `templates edit`, and assert `queue work` fails
    // permanently on the first attempt with zero additional provider calls.
    f.json_stdin(
        &["templates", "new", "weekly-queued", "--stdin"],
        r#"{"name":"Weekly queued","body":"Original queued instructions."}"#,
    );
    f.json(&["enrich", "template", "set", "weekly-queued"]);
    let queued_second = f.json(&["enrich", second_id.as_str(), "--queue"]);
    let job2_id = JobId::parse(queued_second["job_id"].as_str().unwrap()).unwrap();

    f.json_stdin(
        &["templates", "edit", "weekly-queued", "--stdin"],
        r#"{"body":"Edited queued instructions."}"#,
    );
    let _ = f.run(&["queue", "work", "--once"]);
    let job2 = queue.get(&job2_id).unwrap();
    assert_eq!(job2.state, JobState::Failed, "{job2:?}");
    assert!(
        job2.attempts >= broscribe_core::queue::MAX_ATTEMPTS,
        "template_changed must fail terminally without retrying: {job2:?}"
    );
    let job2_err = job2
        .error
        .as_deref()
        .expect("terminal template_changed failure should record its message");
    assert!(
        job2_err.contains("The summary template changed"),
        "expected template-changed error message on failed job: {job2_err}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "provider must not be contacted after a body-only template edit"
    );
    assert!(lib.load_meeting(&second_id).unwrap().enrichment.is_none());

    // Part C: queue with no default template saved, then configure a default
    // template before worker claim; the queued job stays pinned to Standard
    // (`""`) and completes cleanly instead of failing with `template_changed`.
    f.json(&["enrich", "template", "clear"]);
    let queued_third = f.json(&["enrich", third_id.as_str(), "--queue"]);
    let job3_id = JobId::parse(queued_third["job_id"].as_str().unwrap()).unwrap();
    assert_eq!(queue.get(&job3_id).unwrap().input["template"], "");

    f.json(&["enrich", "template", "set", "weekly-queued"]);
    let (code, _out, err) = f.run(&["queue", "work", "--once"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        queue.get(&job3_id).is_err() || queue.get(&job3_id).unwrap().state == JobState::Done,
        "job queued with no default template should finish with Standard even after a default is set"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(
        !payloads.lock().unwrap()[1].contains("Edited queued instructions."),
        "pinned Standard job must not send a default template added after queuing"
    );
    assert_eq!(
        lib.load_meeting(&third_id)
            .unwrap()
            .enrichment
            .expect("third meeting should complete with Standard summary")
            .summary,
        "Queued standard fallback summary."
    );

    // Part D: a hand-edited invalid `[enrichment] default_template` in
    // config.toml falls back cleanly to Standard when queuing without an
    // explicit flag, while explicit `--template "Weekly Notes"` stays refused.
    Config::update(&f.data_dir(), |config| {
        config.enrichment.default_template = Some("Weekly Notes".into());
        Ok(())
    })
    .unwrap();
    let (code, bad_explicit) = json_fail(
        &f,
        &[
            "enrich",
            fourth_id.as_str(),
            "--queue",
            "--template",
            "Weekly Notes",
        ],
    );
    assert_eq!(code, 1, "{bad_explicit}");
    assert_eq!(bad_explicit["error"]["code"], "invalid_input");

    let queued_fourth = f.json(&["enrich", fourth_id.as_str(), "--queue"]);
    let job4_id = JobId::parse(queued_fourth["job_id"].as_str().unwrap()).unwrap();
    assert_eq!(queue.get(&job4_id).unwrap().input["template"], "");
    let (code, _out, err) = f.run(&["queue", "work", "--once"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        queue.get(&job4_id).is_err() || queue.get(&job4_id).unwrap().state == JobState::Done,
        "hand-edited invalid default_template should queue and run as Standard"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert_eq!(
        lib.load_meeting(&fourth_id)
            .unwrap()
            .enrichment
            .expect("fourth meeting should complete with Standard fallback")
            .summary,
        "Queued standard fallback summary."
    );

    stop.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    server.join().unwrap();
}

#[test]
fn setup_spec_blank_expected_absent_validates_fence_without_creating_empty_me() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let (ok, reply) = in_process_stdin(
        root,
        &["setup", "--non-interactive", "--spec-stdin"],
        r#"{"emails":[],"expected_absent":true}"#,
    );
    assert!(ok, "{reply}");
    assert!(reply.get("me").is_none(), "{reply}");
    let lib = Library::open(root.join("lib")).unwrap();
    assert!(
        lib.list_people().unwrap().is_empty(),
        "blank expected_absent must never create a nameless Me person"
    );

    // Whitespace-only emails also normalize to blank and create no nameless Me.
    let (ok, reply) = in_process_stdin(
        root,
        &["setup", "--non-interactive", "--spec-stdin"],
        r#"{"emails":[" "],"expected_absent":true}"#,
    );
    assert!(ok, "{reply}");
    assert!(reply.get("me").is_none(), "{reply}");
    assert!(
        lib.list_people().unwrap().is_empty(),
        "whitespace-only emails with expected_absent must not create a nameless Me"
    );

    // Once a Me person exists, the same blank expected_absent spec fails with stale_person.
    let mut me = broscribe_core::schema::Person::new(lib.new_person_id(), "Existing Me");
    me.is_self = true;
    lib.write(|tx| tx.save_person(&me)).unwrap();
    let (ok, reply) = in_process_stdin(
        root,
        &["setup", "--non-interactive", "--spec-stdin"],
        r#"{"emails":[],"expected_absent":true}"#,
    );
    assert!(!ok, "{reply}");
    assert_eq!(reply["error"]["code"], "stale_person", "{reply}");
}

#[test]
fn setup_enroll_me_preserves_people_edits_during_embedding_and_fences_self_replacement() {
    use broscribe_core::config::Profile;
    use broscribe_core::schema::Person;
    use broscribe_models::{Asr, ModelProvider, ModelSet, SpeakerEmbedder, Vad};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct HookEmbedder {
        inner: Box<dyn SpeakerEmbedder + Send>,
        on_embed: Arc<dyn Fn() + Send + Sync>,
        fired: Arc<AtomicBool>,
    }

    impl SpeakerEmbedder for HookEmbedder {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn dim(&self) -> usize {
            self.inner.dim()
        }
        fn max_input_samples(&self) -> Option<usize> {
            self.inner.max_input_samples()
        }
        fn embed(&self, samples_16k: &[f32]) -> broscribe_core::Result<Option<Vec<f32>>> {
            if !self.fired.swap(true, Ordering::SeqCst) {
                (self.on_embed)();
            }
            self.inner.embed(samples_16k)
        }
    }

    struct HookModels {
        inner: Box<dyn ModelProvider>,
        on_embed: Arc<dyn Fn() + Send + Sync>,
    }

    impl ModelProvider for HookModels {
        fn load(&self, profile: &Profile) -> broscribe_core::Result<ModelSet> {
            self.inner.load(profile)
        }
        fn load_vad(&self, model_id: &str) -> broscribe_core::Result<Box<dyn Vad + Send>> {
            self.inner.load_vad(model_id)
        }
        fn load_asr(&self, model_id: &str) -> broscribe_core::Result<Box<dyn Asr + Send>> {
            self.inner.load_asr(model_id)
        }
        fn load_embedder(
            &self,
            model_id: &str,
        ) -> broscribe_core::Result<Box<dyn SpeakerEmbedder + Send>> {
            Ok(Box::new(HookEmbedder {
                inner: self.inner.load_embedder(model_id)?,
                on_embed: Arc::clone(&self.on_embed),
                fired: Arc::new(AtomicBool::new(false)),
            }))
        }
    }

    let run_enroll = |root: &Path,
                      wav: &Path,
                      spec: Value,
                      on_embed: Arc<dyn Fn() + Send + Sync>| {
        let mut deps = synthetic_deps(root);
        deps.models = Box::new(HookModels {
            inner: deps.models,
            on_embed,
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let argv: Vec<OsString> = vec![
            "broscribe".into(),
            "--json".into(),
            "--library".into(),
            root.join("lib").into_os_string(),
            "setup".into(),
            "--non-interactive".into(),
            "--spec-stdin".into(),
            "--enroll-me".into(),
            wav.as_os_str().to_os_string(),
            "--range".into(),
            "0.5-4.5".into(),
        ];
        let code =
            broscribe_cli::run_with_input(argv, &deps, Some(spec.to_string()), &mut out, &mut err);
        let value: Value = serde_json::from_slice(&out).unwrap_or_else(|_| {
            panic!(
                "non-json output (code {code}): out={} err={}",
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            )
        });
        (code, value)
    };

    // Case 1: People renames Me and removes an email while embedding runs —
    // enrollment must NOT undo those edits in the final transaction.
    let tmp1 = tempfile::tempdir().unwrap();
    let wav1 = tmp1.path().join("voice.wav");
    write_wav(&wav1, &sine(440.0, 5.0, 0.5));
    let lib1 = Library::open(tmp1.path().join("lib")).unwrap();
    let mut me1 = Person::new(lib1.new_person_id(), "Original Name");
    me1.is_self = true;
    me1.emails = vec!["keep@example.test".into()];
    lib1.write(|tx| tx.save_person(&me1)).unwrap();

    let lib1_bg = lib1.clone();
    let (code1, reply1) = run_enroll(
        tmp1.path(),
        &wav1,
        serde_json::json!({
            "name": "Setup Name",
            "emails": ["added@example.test"],
            "expected_self_id": me1.id.as_str(),
            "expected_name": "Original Name",
            "expected_emails": ["keep@example.test"],
        }),
        Arc::new(move || {
            let mut edited = lib1_bg.self_person().unwrap().unwrap();
            assert_eq!(edited.name, "Setup Name");
            edited.name = "People Renamed".into();
            edited.emails.retain(|e| e != "added@example.test");
            lib1_bg.write(|tx| tx.save_person(&edited)).unwrap();
        }),
    );
    assert_eq!(code1, 0, "{reply1}");
    let after1 = lib1.self_person().unwrap().unwrap();
    assert_eq!(after1.id, me1.id);
    assert_eq!(after1.name, "People Renamed");
    assert_eq!(after1.emails, vec!["keep@example.test".to_owned()]);
    assert!(
        !lib1
            .load_own_voiceprints(&me1.id)
            .unwrap()
            .embeddings
            .is_empty(),
        "voiceprints must still be saved on the verified Me person"
    );

    // Case 2: Me is replaced by a different self person during embedding —
    // enrollment rejects with stale_person and saves ZERO voiceprints on the new person.
    let tmp2 = tempfile::tempdir().unwrap();
    let wav2 = tmp2.path().join("voice.wav");
    write_wav(&wav2, &sine(440.0, 5.0, 0.5));
    let lib2 = Library::open(tmp2.path().join("lib")).unwrap();
    let mut me2 = Person::new(lib2.new_person_id(), "First Me");
    me2.is_self = true;
    lib2.write(|tx| tx.save_person(&me2)).unwrap();
    let replacement_id = lib2.new_person_id();

    let lib2_bg = lib2.clone();
    let rep_id_bg = replacement_id.clone();
    let (code2, reply2) = run_enroll(
        tmp2.path(),
        &wav2,
        serde_json::json!({
            "name": "Updated First Me",
            "emails": [],
            "expected_self_id": me2.id.as_str(),
            "expected_name": "First Me",
        }),
        Arc::new(move || {
            let mut old_me = lib2_bg.self_person().unwrap().unwrap();
            old_me.is_self = false;
            let mut replacement = Person::new(rep_id_bg.clone(), "Different Self");
            replacement.is_self = true;
            lib2_bg
                .write(|tx| {
                    tx.save_person(&old_me)?;
                    tx.save_person(&replacement)
                })
                .unwrap();
        }),
    );
    assert_ne!(code2, 0, "{reply2}");
    assert_eq!(reply2["error"]["code"], "stale_person", "{reply2}");
    assert!(
        lib2.load_own_voiceprints(&replacement_id)
            .unwrap()
            .embeddings
            .is_empty(),
        "voiceprints must never land on a replaced Me person"
    );
}
