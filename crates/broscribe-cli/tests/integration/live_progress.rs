//! Progress reaches the injected error stream while the command is still
//! working (`run` in process, fake models, synthetic audio and temporary
//! folders): a manifest import blocked inside speech recognition has already
//! shown every line before it, however many, and a closed error stream
//! neither blocks nor fails the import.

#[path = "../progress_support/mod.rs"]
mod progress_support;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use broscribe_cli::run_isolated as run;
use progress_support::{GatedModels, Lines, deps, fake_models, write_conversation};
use serde_json::Value;

/// Entries whose audio is missing, before the one real recording.
const MISSING: usize = 100;
const TOTAL: usize = MISSING + 1;
const WAIT: Duration = Duration::from_secs(60);

/// A manifest of `MISSING` entries whose audio does not exist, then one
/// synthetic two-voice recording.
fn manifest(root: &Path) -> PathBuf {
    let input = root.join("in");
    std::fs::create_dir_all(&input).unwrap();
    let good = input.join("good.wav");
    write_conversation(&good);
    let mut meetings: Vec<Value> = (1..=MISSING)
        .map(|n| {
            serde_json::json!({
                "source_id": format!("missing-{n}"),
                "audio_path": input.join(format!("missing-{n}.wav")),
            })
        })
        .collect();
    meetings.push(serde_json::json!({"source_id": "good", "audio_path": good}));
    let path = root.join("manifest.json");
    let manifest = serde_json::json!({
        "format": "broscribe-import-manifest",
        "version": 1,
        "meetings": meetings,
    });
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    path
}

fn import_args(root: &Path) -> Vec<OsString> {
    vec![
        "broscribe".into(),
        "--library".into(),
        root.join("lib").into_os_string(),
        "--json".into(),
        "import".into(),
        "--manifest".into(),
        manifest(root).into_os_string(),
    ]
}

/// An error stream whose reader went away.
struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
}

#[test]
fn manifest_progress_is_written_while_recognition_is_still_blocked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    let (line_tx, line_rx) = mpsc::channel();
    let importer = std::thread::spawn(move || {
        let deps = deps(
            &root,
            Box::new(GatedModels {
                entered: entered_tx,
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        );
        let mut out = Vec::new();
        let code = run(
            import_args(&root),
            &deps,
            &mut out,
            &mut Lines::new(line_tx),
        );
        (code, out)
    });
    entered_rx
        .recv_timeout(WAIT)
        .expect("recognition of the last entry started");

    // Recognition of the last entry is blocked: every line before it,
    // beyond any queue bound, is already on the error stream, in order.
    let last = format!("[{TOTAL}/{TOTAL}] ");
    let mut lines: Vec<String> = Vec::new();
    while !lines.iter().any(|l| l.starts_with(&last)) {
        match line_rx.recv_timeout(WAIT) {
            Ok(line) => lines.push(line),
            Err(_) => panic!("no live progress; so far: {lines:#?}"),
        }
    }
    let mut expected = 1;
    for line in &lines {
        if line.starts_with(&format!("[{expected}/{TOTAL}] ")) {
            expected += 1;
        }
    }
    assert_eq!(expected, TOTAL + 1, "{lines:#?}");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("  failed: ")).count(),
        MISSING,
        "{lines:#?}"
    );

    release_tx.send(()).unwrap();
    let (code, out) = importer.join().unwrap();
    assert_eq!(code, 0);
    // Standard output carries only the JSON result.
    let summary: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(summary["meetings"], TOTAL, "{summary}");
}

#[test]
fn a_closed_error_stream_neither_blocks_nor_fails_a_long_import() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let library = root.join("lib");
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let deps = deps(&root, Box::new(fake_models()));
        let mut out = Vec::new();
        let code = run(import_args(&root), &deps, &mut out, &mut Closed);
        let _ = done_tx.send((code, out));
    });
    let (code, out) = done_rx
        .recv_timeout(WAIT)
        .expect("the import finished with its error stream closed");
    assert_eq!(code, 0);
    let summary: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(summary["meetings"], TOTAL, "{summary}");
    // The recording was imported and kept.
    let saved = broscribe_core::Library::open_existing(library)
        .unwrap()
        .list_meeting_dirs()
        .unwrap();
    assert_eq!(saved.len(), 1);
}

/// The first Ctrl-C's notice reaches the injected error stream while the
/// interrupted work is still blocked, not when the command returns.
///
/// Runs the SIGINT self-kill inside an isolated `current_exe()` child so no
/// sibling test in this binary can see the signal.
#[cfg(unix)]
#[test]
fn first_interrupt_notice_is_written_while_reprocessing_is_still_blocked() {
    const CHILD: &str = "BROSCRIBE_TEST_INTERRUPT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "live_progress::first_interrupt_notice_is_written_while_reprocessing_is_still_blocked",
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "interrupt child failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let library = root.join("lib");
    let wav = root.join("meeting.wav");
    write_conversation(&wav);
    let argv = |args: &[&str]| -> Vec<OsString> {
        [
            "broscribe",
            "--library",
            library.to_str().unwrap(),
            "--json",
        ]
        .iter()
        .chain(args)
        .map(OsString::from)
        .collect()
    };

    let mut out = Vec::new();
    let code = run(
        argv(&["import", wav.to_str().unwrap()]),
        &deps(&root, Box::new(fake_models())),
        &mut out,
        &mut Vec::new(),
    );
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
    let imported: Value = serde_json::from_slice(&out).unwrap();
    let id = imported["meeting_id"].as_str().unwrap().to_owned();
    let meeting_id = broscribe_core::MeetingId::parse(&id).unwrap();
    let before = broscribe_core::Library::open_existing(&library)
        .unwrap()
        .load_meeting(&meeting_id)
        .unwrap();

    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    let (line_tx, line_rx) = mpsc::channel();
    let reprocess = argv(&["reprocess", &id]);
    let worker_root = root.clone();
    let worker = std::thread::spawn(move || {
        let deps = deps(
            &worker_root,
            Box::new(GatedModels {
                entered: entered_tx,
                release: std::sync::Mutex::new(Some(release_rx)),
            }),
        );
        let mut out = Vec::new();
        let code = run(reprocess, &deps, &mut out, &mut Lines::new(line_tx));
        (code, out)
    });
    // Recognition is blocked, and the interrupt watcher installed its
    // handlers before the reprocessing started.
    entered_rx
        .recv_timeout(WAIT)
        .expect("reprocessing reached speech recognition");

    let mut lines: Vec<String> = Vec::new();
    let mut wait_for = |prefix: &str| {
        while !lines.iter().any(|l| l.starts_with(prefix)) {
            match line_rx.recv_timeout(WAIT) {
                Ok(line) => lines.push(line),
                Err(_) => panic!("no {prefix:?} line while blocked; so far: {lines:#?}"),
            }
        }
    };
    wait_for(&format!("{id}: analyzing stored recording tracks"));

    let signalled = std::process::Command::new("kill")
        .args(["-INT", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());
    wait_for("Stopping: the reprocessing saves nothing; press Ctrl-C again to quit now");

    release_tx.send(()).unwrap();
    let (code, out) = worker.join().unwrap();
    assert_eq!(code, 1);
    // Standard output carries only the JSON error; nothing was saved.
    let error: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(error["error"]["code"], "interrupted", "{error}");
    let after = broscribe_core::Library::open_existing(&library)
        .unwrap()
        .load_meeting(&meeting_id)
        .unwrap();
    assert_eq!(after, before);
}

#[cfg(unix)]
#[test]
fn index_rebuild_interrupt_stops_between_batches_and_keeps_completed_vectors() {
    use broscribe_core::config::{Config, ProviderConfig};
    use broscribe_core::index::VectorCache;
    use broscribe_core::schema::{Meeting, Segment, Source, Speaker};
    use broscribe_core::{Library, MeetingId, SpeakerId};
    use broscribe_platform::fakes::FakePaths;
    use broscribe_platform::paths::resolve_paths_from;
    use std::io::{BufRead, BufReader, Read};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const CHILD: &str = "BROSCRIBE_TEST_REBUILD_INTERRUPT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "live_progress::index_rebuild_interrupt_stops_between_batches_and_keeps_completed_vectors",
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "rebuild interrupt child failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let library = root.join("lib");
    let lib = Library::open(&library).unwrap();
    let batch = broscribe_pipeline::vectors::EMBED_BATCH;
    let total_windows = batch + 4;
    let meeting_id = MeetingId::parse("m-0000a1").unwrap();
    let mut meeting = Meeting::new(
        meeting_id,
        Source::Import,
        chrono::DateTime::parse_from_rfc3339("2026-11-10T10:00:00Z").unwrap(),
    );
    meeting.speakers = vec![
        Speaker::new(SpeakerId::new(1).unwrap(), "t0"),
        Speaker::new(SpeakerId::new(2).unwrap(), "t0"),
    ];
    meeting.segments = (0..u32::try_from(total_windows).unwrap())
        .map(|i| Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: i,
            track: "t0".into(),
            speaker: Some(SpeakerId::new((i % 2) + 1).unwrap()),
            start: f64::from(i) * 60.0,
            end: f64::from(i) * 60.0 + 1.0,
            text: format!("Synthetic rebuild window {i}."),
            words: Vec::new(),
        })
        .collect();
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)
    })
    .unwrap();

    // Serve 64-text sub-batches of the first 256-window batch and pause on the
    // 4th request so SIGINT arrives before outer batch 2 starts.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    let server_requests = Arc::clone(&requests);
    let server_stop = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        let mut release_rx = Some(release_rx);
        while !server_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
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
                    let mut payload = vec![0u8; len];
                    reader.read_exact(&mut payload).unwrap();
                    let req: Value = serde_json::from_slice(&payload).unwrap();
                    let count = req["input"].as_array().unwrap().len();
                    if server_requests.fetch_add(1, Ordering::SeqCst) + 1 == 4
                        && let Some(rx) = release_rx.take()
                    {
                        let _ = entered_tx.try_send(());
                        let _ = rx.recv();
                    }
                    let body = serde_json::json!({
                        "data": vec![serde_json::json!({"embedding": [1.0, 0.0]}); count],
                    })
                    .to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(reply.as_bytes()).unwrap();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("loopback accept failed: {e}"),
            }
        }
    });

    let data_dir = resolve_paths_from(&FakePaths::new(root.join("root")), |_| None)
        .unwrap()
        .data_dir;
    Config::update(&data_dir, |config| {
        config.providers.insert(
            "openai-embeddings".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                model: Some("synthetic-model".into()),
                base_url: Some(format!("http://127.0.0.1:{port}/v1")),
                ..Default::default()
            },
        );
        config.profile.text_embedding = "openai-embeddings".into();
        Ok(())
    })
    .unwrap();

    let (line_tx, line_rx) = mpsc::channel();
    let worker_root = root.clone();
    let rebuild_args = vec![
        OsString::from("broscribe"),
        OsString::from("--library"),
        library.as_os_str().to_owned(),
        OsString::from("--json"),
        OsString::from("index"),
        OsString::from("rebuild"),
    ];
    let worker = std::thread::spawn(move || {
        let deps = deps(&worker_root, Box::new(fake_models()));
        let mut out = Vec::new();
        let code = run(rebuild_args, &deps, &mut out, &mut Lines::new(line_tx));
        (code, out)
    });

    entered_rx
        .recv_timeout(WAIT)
        .expect("index rebuild reached fourth embedding request");
    let signalled = std::process::Command::new("kill")
        .args(["-INT", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());

    let mut lines = Vec::new();
    while !lines
        .iter()
        .any(|l: &String| l.starts_with("Stopping search indexing before the next batch:"))
    {
        match line_rx.recv_timeout(WAIT) {
            Ok(line) => lines.push(line),
            Err(_) => panic!("missing rebuild interrupt notice; so far: {lines:#?}"),
        }
    }

    release_tx.send(()).unwrap();
    let (code, out) = worker.join().unwrap();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();

    assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
    let error: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(error["error"]["code"], "interrupted", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("completed batches were kept")),
        "{error}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    assert_eq!(
        VectorCache::open(&library).unwrap().count(None).unwrap(),
        batch
    );
}
