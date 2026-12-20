use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use broscribe_core::activity::{self, ActivityItem, ActivitySnapshot, RecordingSessionLookup};
use broscribe_core::process::ProcessProbe;
use broscribe_core::{Error, Library, Result, schema::now};
use broscribe_ipc::{Call, DaemonState};
use broscribe_platform::LibraryWatcher;
use broscribe_platform_native::NativePlatform;
use serde_json::json;

use crate::Ctx;

// A native stream can start successfully but deliver no events. Only an
// explicit --watch subscriber pays for this periodic reconciliation.
const MAX_WATCH_SILENCE: Duration = Duration::from_secs(15);

pub(super) fn run(ctx: &mut Ctx<'_>, watch: bool) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let cli = ctx.cli_hint(Some(&config));
    let probe = ctx.deps.process.as_ref();
    let data_dir = ctx.data_dir().to_path_buf();
    let read = || snapshot(&lib, probe, &data_dir);
    if !watch {
        let ActivitySnapshot {
            items,
            cleanup_details,
            job_details,
            ..
        } = read()?;
        // The details Copy details gives in the app; `--watch` stays without them.
        let mut details: BTreeMap<_, _> = cleanup_details
            .into_iter()
            .filter(|(_, details)| !details.text.is_empty())
            .map(|(id, details)| (id, details.text))
            .collect();
        for (id, job) in job_details {
            if !job.text.is_empty() {
                details.entry(id).or_insert(job.text);
            }
        }
        let library_fp = super::library_fingerprint(lib.root());
        return ctx.emit(json!({ "items": items, "details": details }), |out| {
            write_items(out, &items, &details, &cli, &library_fp)
        });
    }
    watch_items(
        &lib,
        &*NativePlatform::library_watcher(),
        read,
        ctx.json,
        ctx.out,
        &cli,
        MAX_WATCH_SILENCE,
    )
}

fn snapshot(lib: &Library, probe: &dyn ProcessProbe, data_dir: &Path) -> Result<ActivitySnapshot> {
    let mut sessions: Option<Option<HashMap<String, RecordingSessionLookup>>> = None;
    let mut snap = activity::snapshot_with_recording_sessions(lib, probe, now(), |session| {
        let fetched = sessions.get_or_insert_with(|| {
            let state = super::daemon::optional_call(data_dir, Call::Status)
                .ok()
                .flatten()
                .and_then(|value| serde_json::from_value::<DaemonState>(value).ok())
                .filter(|state| crate::mcp::check_agent_library(lib.root(), state).is_ok());
            state.and_then(|state| state.recording_session_lookups())
        });
        match fetched {
            None => RecordingSessionLookup::Unavailable,
            Some(map) => map
                .get(session)
                .cloned()
                .unwrap_or(RecordingSessionLookup::Gone),
        }
    })?;
    enrich_missing_model_names(&mut snap, data_dir);
    Ok(snap)
}

fn enrich_missing_model_names(snap: &mut ActivitySnapshot, data_dir: &Path) {
    if !snap
        .items
        .iter()
        .any(|item| item.missing_model_id.is_some())
    {
        return;
    }
    let Ok(registry) = broscribe_models::Registry::load(data_dir)
        .or_else(|_| broscribe_models::Registry::builtin())
    else {
        return;
    };
    const GENERIC_CAUSES: [&str; 4] = [
        "A speech model it needs isn't installed.",
        "A speaker model it needs isn't installed.",
        "A search model it needs isn't installed.",
        "A required helper model isn't installed.",
    ];
    for item in &mut snap.items {
        let Some(model_id) = item.missing_model_id.as_deref() else {
            continue;
        };
        let Some(entry) = registry.models.iter().find(|m| m.id == model_id) else {
            continue;
        };
        let Some(display_name) = entry
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let specific = format!("{display_name} isn't installed.");
        for generic in GENERIC_CAUSES {
            if item.progress.words.contains(generic) {
                item.progress.words = item.progress.words.replacen(generic, &specific, 1);
                if let Some(details) = snap.job_details.get_mut(&item.id) {
                    details.text = details.text.replacen(generic, &specific, 1);
                }
                break;
            }
        }
    }
}

fn watch_items(
    lib: &Library,
    watcher: &dyn LibraryWatcher,
    mut read: impl FnMut() -> Result<ActivitySnapshot>,
    json: bool,
    out: &mut dyn Write,
    cli: &str,
    max_silence: Duration,
) -> Result<()> {
    // Subscribe before reading the queue so changes concurrent with the
    // first snapshot are seen. Coalesce bursts into one outstanding refresh.
    let (wake, wakeups) = mpsc::sync_channel(1);
    let changed = move |_| {
        let _ = wake.try_send(());
    };
    let _watch = watcher.watch(lib.root(), Box::new(changed.clone()))?;
    let _profile = lib
        .cleanup_data_dir()
        .filter(|dir| dir.is_dir())
        .map(|dir| watcher.watch(dir, Box::new(changed)))
        .transpose()?;
    let library_fp = super::library_fingerprint(lib.root());
    let mut shown: Option<String> = None;
    loop {
        let ActivitySnapshot {
            items,
            next_lease_check,
            ..
        } = read()?;
        let rendered = if json {
            serde_json::to_string(&json!({ "items": items }))
                .map(|line| format!("{line}\n"))
                .map_err(|e| Error::Internal(format!("serializing activity: {e}")))?
        } else {
            let mut buf = Vec::new();
            write_items(&mut buf, &items, &BTreeMap::new(), cli, &library_fp)
                .map_err(|e| Error::io("formatting activity", e))?;
            String::from_utf8_lossy(&buf).into_owned()
        };
        if shown.as_deref() != Some(rendered.as_str()) {
            let written = out.write_all(rendered.as_bytes());
            match written.and_then(|()| out.flush()) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(Error::io("writing activity", e)),
            }
            shown = Some(rendered);
        }
        let expiry = items
            .iter()
            .filter_map(|item| item.expires_at)
            .chain(next_lease_check)
            .min();
        // Keep earlier completion and worker lease deadlines. A missed
        // change must not leave the initial (possibly empty) snapshot stuck.
        let wait = expiry.map_or(max_silence, |at| {
            at.signed_duration_since(now())
                .to_std()
                .unwrap_or_default()
                .min(max_silence)
        });
        if wakeups.recv_timeout(wait) == Err(RecvTimeoutError::Disconnected) {
            return Ok(());
        }
    }
}

fn write_items(
    out: &mut dyn Write,
    items: &[ActivityItem],
    details: &BTreeMap<String, String>,
    cli: &str,
    library_fp: &str,
) -> io::Result<()> {
    if items.is_empty() {
        return writeln!(out, "No background activity.");
    }
    for item in items {
        write!(out, "{}  {}", item.id, item.label)?;
        if let Some(meeting) = &item.meeting {
            write!(out, " · {}", meeting.title)?;
        } else if let Some(target) = &item.target {
            write!(out, " · {target}")?;
        }
        writeln!(out, " · {}", item.progress.words)?;
        for line in details
            .get(&item.id)
            .into_iter()
            .flat_map(|text| text.lines())
        {
            writeln!(out, "  {line}")?;
        }
        for action in &item.actions {
            if let Some(command) = &action.command {
                let args: Vec<&str> = command.iter().map(String::as_str).collect();
                let line = if matches!(args.as_slice(), ["cleanup", "dismiss" | "retry", ..]) {
                    super::format_bound_removal_command(cli, library_fp, &args)
                } else {
                    format!("{cli} {}", args.join(" "))
                };
                writeln!(out, "  {line}")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use broscribe_core::MeetingId;
    use broscribe_core::activity::ActivityVerb;
    use broscribe_core::config::Config;
    use broscribe_core::queue::{IMPORT_KIND, JOB_JSON, MAX_ATTEMPTS, Queue};
    use broscribe_core::schema::{
        Handling, Meeting, ProcessingStatus, Recording, RecordingState, RetentionOverride, Source,
    };
    use broscribe_pipeline::retention::{self, RetentionOptions};
    use broscribe_platform::fakes::{FakeLibraryWatcher, FakeProcessProbe};

    use super::*;

    #[test]
    fn watch_emits_a_snapshot_then_a_filesystem_driven_update() {
        check_new_job(true, MAX_WATCH_SILENCE);
    }

    #[test]
    fn watch_recovers_a_new_job_when_the_native_stream_stays_silent() {
        check_new_job(false, Duration::from_millis(10));
    }

    fn check_new_job(notify: bool, max_silence: Duration) {
        struct Pipe<'a> {
            lib: &'a Library,
            watcher: Option<&'a FakeLibraryWatcher>,
            bytes: Vec<u8>,
            flushed: bool,
        }

        impl Write for Pipe<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.flushed {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.flushed = true;
                let queue = Queue::open(self.lib.root()).unwrap();
                let job = self
                    .lib
                    .write(|tx| {
                        queue.enqueue(
                            tx,
                            IMPORT_KIND,
                            "synthetic",
                            json!({"path": "synthetic.wav"}),
                        )
                    })
                    .unwrap();
                let record = queue.job_dir(&job).join(broscribe_core::queue::JOB_JSON);
                if let Some(watcher) = self.watcher {
                    assert_eq!(watcher.trigger(self.lib.root(), vec![record]), 1);
                }
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let watcher = FakeLibraryWatcher::default();
        let mut pipe = Pipe {
            lib: &lib,
            watcher: notify.then_some(&watcher),
            bytes: Vec::new(),
            flushed: false,
        };
        let probe = FakeProcessProbe::new(1);
        let started = std::time::Instant::now();
        watch_items(
            &lib,
            &watcher,
            || activity::snapshot(&lib, &probe, now()),
            true,
            &mut pipe,
            "broscribe",
            max_silence,
        )
        .unwrap();
        if notify {
            assert!(
                started.elapsed() < max_silence,
                "the native wakeup must precede reconciliation"
            );
        }
        let lines: Vec<serde_json::Value> = String::from_utf8(pipe.bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], json!({"items": []}));
        assert_eq!(lines[1]["items"][0]["state"], "queued");
        assert_eq!(lines[1]["items"][0]["label"], "Importing synthetic.wav");
        assert_eq!(watcher.active(), 0);
    }

    #[test]
    fn watch_rechecks_a_dead_worker_without_a_filesystem_event() {
        struct Pipe<'a> {
            probe: &'a FakeProcessProbe,
            bytes: Vec<u8>,
            flushed: bool,
        }

        impl Write for Pipe<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.flushed {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.flushed = true;
                self.probe.set_alive(self.probe.current_pid(), false);
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let watcher = FakeLibraryWatcher::default();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = FakeProcessProbe::new(1);
        let id = lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "synthetic", json!({})))
            .unwrap();
        // Leave the recorded lease in place without a heartbeat.
        drop(queue.claim(&lib, &id, &probe).unwrap().unwrap());
        let mut job = queue.get(&id).unwrap();
        let stale_after = chrono::TimeDelta::from_std(queue.stale_after()).unwrap();
        job.lease.as_mut().unwrap().renewed_at =
            now() - stale_after + chrono::TimeDelta::seconds(1);
        let path = queue.job_dir(&id).join(JOB_JSON);
        let before = serde_json::to_vec(&job).unwrap();
        std::fs::write(&path, &before).unwrap();

        let mut pipe = Pipe {
            probe: &probe,
            bytes: Vec::new(),
            flushed: false,
        };
        std::thread::scope(|scope| {
            let (done, finished) = mpsc::channel();
            let (lib, watcher, wake_path) = (&lib, &watcher, path.clone());
            let watchdog = scope.spawn(move || {
                if finished.recv_timeout(Duration::from_secs(5)).is_ok() {
                    return true;
                }
                // Wake a regressed watcher so the test can fail without hanging.
                watcher.trigger(lib.root(), vec![wake_path]);
                false
            });
            let result = watch_items(
                lib,
                watcher,
                || activity::snapshot(lib, &probe, now()),
                true,
                &mut pipe,
                "broscribe",
                MAX_WATCH_SILENCE,
            );
            let _ = done.send(());
            assert!(watchdog.join().unwrap(), "watch missed the lease expiry");
            result.unwrap();
        });
        let rows: Vec<serde_json::Value> = String::from_utf8(pipe.bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["items"][0]["state"], "running");
        assert_eq!(rows[1]["items"][0]["state"], "queued");
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn playback_retry_disappears_after_retention_deletes_the_recording() {
        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-123abc").unwrap(),
            Source::Recording,
            now(),
        );
        meeting.processing.status = ProcessingStatus::Done;
        let sha256 = broscribe_core::schema::sha256_hex(b"fake");
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: "recording.m4a".into(),
            original_path: None,
            sha256: sha256.clone(),
            bytes: 4,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: Some(RetentionOverride::DeleteNow),
            delete_after: None,
        });
        let path = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Ok(dir.join("recording.m4a"))
            })
            .unwrap();
        std::fs::write(&path, b"fake").unwrap();
        broscribe_core::ledger::Store::library(lib.root())
            .record(
                &broscribe_core::ledger::Owner::Meeting(meeting.id.clone()),
                &path,
                broscribe_core::ledger::Kind::Recording,
            )
            .unwrap();
        let id = broscribe_core::ops::enqueue_playback_cache(&lib, &meeting.id, &sha256).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let probe = FakeProcessProbe::new(1);
        for _ in 0..MAX_ATTEMPTS {
            let lease = queue.claim(&lib, &id, &probe).unwrap().unwrap();
            lease.fail(&lib, "synthetic failure").unwrap();
            lease.release(&lib).unwrap();
        }
        let verbs = || {
            activity::snapshot(&lib, &probe, now()).unwrap().items[0]
                .actions
                .iter()
                .map(|action| action.verb)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            verbs(),
            [
                ActivityVerb::Retry,
                ActivityVerb::Open,
                ActivityVerb::Dismiss
            ]
        );
        let report = retention::apply(
            &lib,
            &Config::default(),
            &probe,
            &RetentionOptions::default(),
        )
        .unwrap();
        assert_eq!(report.deleted.len(), 1);
        assert!(!path.exists());
        assert_eq!(verbs(), [ActivityVerb::Open, ActivityVerb::Dismiss]);
    }

    #[test]
    fn p3a_watch_json_dedup_ignores_non_serialized_copy_meta_changes() {
        use broscribe_core::activity::{
            ActivityCopyMeta, ActivityItem, ActivityKind, ActivityProgress, ActivitySnapshot,
            ActivityState,
        };
        use std::cell::Cell;

        let temp = tempfile::tempdir().unwrap();
        let lib = Library::open(temp.path()).unwrap();
        let watcher = FakeLibraryWatcher::default();

        let fixed_now = now();
        let make_snap = |rank: usize, state: ActivityState, words: &str| ActivitySnapshot {
            items: vec![ActivityItem {
                id: "j-001".into(),
                kind: ActivityKind::Import,
                label: "Importing synthetic.wav".into(),
                meeting: None,
                target: None,
                state,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: words.into(),
                },
                started_at: fixed_now,
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                actions: Vec::new(),
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: None,
                session_id: None,
                missing_model_id: None,
                copy_meta: Some(ActivityCopyMeta {
                    local_runnable_rank: Some(rank),
                    ..Default::default()
                }),
            }],
            next_lease_check: None,
            cleanup_details: Default::default(),
            generation_failures: Default::default(),
            job_details: Default::default(),
            suppressed_failures: Default::default(),
            suppressed_import_paths: Default::default(),
            queue_unreadable: false,
            unreadable_job_ids: Default::default(),
            session_meetings: Default::default(),
        };

        struct Driver<'a> {
            lib: &'a Library,
            watcher: &'a FakeLibraryWatcher,
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for Driver<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                if self.flushes == 1 {
                    // Trigger two sequential refreshes:
                    // - call 2 changes ONLY #[serde(skip)] copy_meta (must be deduped)
                    // - call 3 changes state to Running (must emit line 2)
                    assert_eq!(
                        self.watcher
                            .trigger(self.lib.root(), vec![self.lib.root().join(".queue")]),
                        1
                    );
                    Ok(())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "reader closed",
                    ))
                }
            }
        }

        let reads = Cell::new(0usize);
        let mut out = Driver {
            lib: &lib,
            watcher: &watcher,
            bytes: Vec::new(),
            flushes: 0,
        };
        watch_items(
            &lib,
            &watcher,
            || {
                let n = reads.get() + 1;
                reads.set(n);
                match n {
                    1 => Ok(make_snap(2, ActivityState::Queued, "Waiting")),
                    2 => {
                        // Only non-serialized copy_meta changed; schedule a third
                        // wakeup so watch_items observes the real change next.
                        assert_eq!(
                            watcher.trigger(lib.root(), vec![lib.root().join(".queue")]),
                            1
                        );
                        Ok(make_snap(0, ActivityState::Queued, "Waiting"))
                    }
                    _ => Ok(make_snap(0, ActivityState::Running, "Importing")),
                }
            },
            true,
            &mut out,
            "broscribe",
            MAX_WATCH_SILENCE,
        )
        .unwrap();

        let lines: Vec<serde_json::Value> = String::from_utf8(out.bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(reads.get(), 3, "all three snapshots must be evaluated");
        assert_eq!(
            lines.len(),
            2,
            "copy_meta-only change must NOT emit a duplicate JSON line"
        );
        assert_eq!(lines[0]["items"][0]["state"], "queued");
        assert_eq!(lines[1]["items"][0]["state"], "running");
    }

    #[test]
    fn p3a_enrich_missing_model_names_substitutes_known_registry_display_name() {
        use broscribe_core::activity::{
            ActivityItem, ActivityKind, ActivityProgress, ActivitySnapshot, ActivityState,
            JobFailureDetails,
        };

        let registry = broscribe_models::Registry::builtin().unwrap();
        let entry = registry
            .models
            .iter()
            .find(|m| {
                m.display_name
                    .as_deref()
                    .is_some_and(|n| !n.trim().is_empty())
            })
            .expect("builtin registry has a model with display_name");
        let display_name = entry.display_name.as_deref().unwrap().trim();

        let mut snap = ActivitySnapshot {
            items: vec![
                ActivityItem {
                    id: "j-model".into(),
                    kind: ActivityKind::Transcription,
                    label: "Transcription failed".into(),
                    meeting: None,
                    target: None,
                    state: ActivityState::Failed,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "A speech model it needs isn't installed.".into(),
                    },
                    started_at: now(),
                    failure_attempt: Some("queue:1".into()),
                    needs_model: true,
                    holds_only_copy: false,
                    actions: Vec::new(),
                    expires_at: None,
                    related_meetings: Vec::new(),
                    import_path: None,
                    session_id: None,
                    missing_model_id: Some(entry.id.clone()),
                    copy_meta: None,
                },
                ActivityItem {
                    id: "j-model-prefixed".into(),
                    kind: ActivityKind::Transcription,
                    label: "Saving".into(),
                    meeting: None,
                    target: None,
                    state: ActivityState::Queued,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Retrying (attempt 2) · A speech model it needs isn't installed."
                            .into(),
                    },
                    started_at: now(),
                    failure_attempt: None,
                    needs_model: true,
                    holds_only_copy: false,
                    actions: Vec::new(),
                    expires_at: None,
                    related_meetings: Vec::new(),
                    import_path: None,
                    session_id: None,
                    missing_model_id: Some(entry.id.clone()),
                    copy_meta: None,
                },
            ],
            next_lease_check: None,
            cleanup_details: Default::default(),
            generation_failures: Default::default(),
            job_details: [(
                "j-model".into(),
                JobFailureDetails {
                    text: "Job: j-model\nCause: A speech model it needs isn't installed.".into(),
                    discard_name: None,
                    frozen_journal_folder: None,
                },
            )]
            .into_iter()
            .collect(),
            suppressed_failures: Default::default(),
            suppressed_import_paths: Default::default(),
            queue_unreadable: false,
            unreadable_job_ids: Default::default(),
            session_meetings: Default::default(),
        };
        let temp_data = tempfile::tempdir().unwrap();
        enrich_missing_model_names(&mut snap, temp_data.path());
        assert_eq!(
            snap.items[0].progress.words,
            format!("{display_name} isn't installed.")
        );
        assert_eq!(
            snap.items[1].progress.words,
            format!("Retrying (attempt 2) · {display_name} isn't installed.")
        );
        assert!(
            snap.job_details["j-model"]
                .text
                .contains(&format!("Cause: {display_name} isn't installed."))
        );
    }
}
