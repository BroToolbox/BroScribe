//! AX observations are accepted only for the current, unpaused session and
//! its current reader incarnation.
//!
//! Reader incarnations are daemon-issued. `start_reader` names the current
//! one; a reader host that (re)starts a reader (first start, after its own
//! crash, a reconnect, a lagged event stream or a failed snapshot) asks for
//! a fresh one with `reader.attach`, naming the generation it was told. The
//! daemon issues it only while that generation is still current, so the
//! new reader's sequences start afresh while every batch of the earlier
//! incarnation is `stale_reader`. A plain subscription only reports the
//! current generation and never resets a running reader; neither does the
//! bounded re-announcement of [`tick`], which only a host that no longer
//! runs that incarnation acts on.
use crate::daemon::{Active, Shared, lock};
use broscribe_detect::DetectRules;
use broscribe_ipc::{Event, IpcError, ReaderDegraded, ReaderStatus, RecordingStatus};
use broscribe_readers::{IncompleteReason, ReaderBatch, ReaderEvent};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[cfg(all(test, unix))]
thread_local! {
    static BEFORE_CAPTIONS_PROOF: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
pub(crate) fn on_next_captions_proof(hook: Option<Box<dyn FnOnce()>>) {
    BEFORE_CAPTIONS_PROOF.with(|cell| {
        *cell.borrow_mut() = hook;
    });
}

/// A reader sends a batch (its heartbeat at least) every two seconds; one
/// silent for this long, or with no batch this long after its incarnation
/// was issued (its start failed and the host could not say why), is
/// degraded.
const READER_SILENT: Duration = Duration::from_secs(10);

/// `RecordingState.reader`: what the session's meeting reader is doing,
/// apart from the live preview and capture health. `None`: the recording
/// has no meeting app to read.
pub(crate) fn status(active: &Active, recording: RecordingStatus) -> Option<ReaderStatus> {
    if active.reader.is_none() && active.auto_stop.app().is_none() && active.app.is_none() {
        return None;
    }
    Some(if recording == RecordingStatus::Paused {
        ReaderStatus::Paused
    } else if active.reader.is_none() {
        ReaderStatus::Unavailable
    } else {
        let silent = |since: Instant| since.elapsed() > READER_SILENT;
        match (active.reader_seen, active.reader_refusal) {
            // The host said why it could not start this incarnation.
            (None, Some(refusal)) => ReaderStatus::Refused { refusal },
            (None, None) if silent(active.reader_issued) => ReaderStatus::Degraded {
                reason: ReaderDegraded::Silent,
            },
            (None, None) => ReaderStatus::Starting,
            (Some((at, _)), _) if silent(at) => ReaderStatus::Degraded {
                reason: ReaderDegraded::Silent,
            },
            (Some((_, false)), _) => ReaderStatus::Degraded {
                reason: ReaderDegraded::UnusableCallState,
            },
            (Some((_, true)), _) => ReaderStatus::Reading,
        }
    })
}

/// A new reader incarnation of `active` (start, pause, resume, relink,
/// `reader.attach`): earlier batches become `stale_reader`, and nothing the
/// earlier one reported (when it was last heard of, its health, why it
/// could not start) carries over. The issuance time bounds how long it may
/// show as starting.
pub(crate) fn new_incarnation(s: &Shared, active: &mut Active) -> u64 {
    let generation = s.next_reader_generation();
    active.auto_stop.new_reader_generation(generation);
    active.reader_seen = None;
    active.reader_health = None;
    active.reader_refusal = None;
    active.reader_issued = Instant::now();
    active.reader_announced = Instant::now();
    generation
}

/// The 1 Hz reader check: publishes a state whose shown reader status
/// changed (a reader going silent), and announces the current incarnation
/// again when no reader of it is known to run (see [`announce_again`]). A
/// host that could not start it (no permission yet, a failed start, even
/// one it reported as refused), lost the answer of its `reader.attach`,
/// stopped it after a failed snapshot or abandoned it without a word has
/// forgotten it, so the announcement restarts it through `reader.attach`
/// from the incarnation that is current now; a host running it ignores
/// it. Opens the accessory host when a reader should run and no app is open.
pub(crate) fn tick(s: &Shared) {
    tick_at(s, Instant::now());
}

/// [`tick`] as of `now`: the one instant an announcement is measured
/// against and stamped with.
pub(crate) fn tick_at(s: &Shared, now: Instant) {
    recover(s, now);
    let (started, changed, again) = lock(&s.session).as_mut().map_or((false, false, None), |a| {
        (
            matches!(event(a), Some(Event::StartReader { .. })),
            reader_shown_changed(a),
            announce_again(a, now),
        )
    });
    if let Some(event) = again {
        s.bus.publish(event);
    }
    if changed {
        s.publish_state();
    }
    if started {
        s.launch_accessory();
    }
}

/// The current incarnation's announcement when it is due again at `now`
/// (see [`tick`]): only while a recovery announcement may be needed (see
/// [`recovery_may_be_needed`]), and at most once per [`READER_SILENT`]
/// since it was issued or last announced. A reader whose healthy
/// heartbeats keep arriving is never announced again; a host still
/// running the incarnation ignores the announcement.
fn announce_again(active: &mut Active, now: Instant) -> Option<Event> {
    if !recovery_may_be_needed(active, now)
        || now.saturating_duration_since(active.reader_announced) <= READER_SILENT
    {
        return None;
    }
    let start = event(active).filter(|e| matches!(e, Event::StartReader { .. }))?;
    active.reader_announced = now;
    Some(start)
}

/// Whether the host may no longer run the current incarnation at `now`:
/// nothing of it was heard, its latest batch reports a `Failed` snapshot
/// (after which a host stops the reader and forgets it), or its latest
/// batch is older than [`READER_SILENT`] (a host may have abandoned it
/// without saying so). None of these proves the reader stopped: the
/// announcement names the incarnation the host may still run, which it
/// then ignores, and only `reader.attach` issues a new one. A healthy
/// reader's heartbeat, or a transient failure's capped backoff, arrives
/// within [`READER_SILENT`].
fn recovery_may_be_needed(active: &Active, now: Instant) -> bool {
    active.reader_seen.is_none_or(|(at, _)| {
        now.saturating_duration_since(at) > READER_SILENT
            || active
                .reader_health
                .as_ref()
                .is_some_and(|h| h.incomplete == Some(IncompleteReason::Failed))
    })
}

/// The reader of `app` on the mic now, by the rules detection actually
/// runs on (the user's `detect.toml` when it loaded, else what detection
/// fell back to), never a second, independent load of `detect.toml` that
/// a broken file would make fail. Without a detector: the built-in rules.
/// Locks in session → detector → monitor order.
pub(crate) fn resolve_for(s: &Shared, app: Option<&str>, again: bool) -> Option<(String, u32)> {
    let app = app?;
    let rules = match lock(&s.detector).as_ref() {
        Some(detector) => detector.rules().clone(),
        None => DetectRules::builtin().ok()?,
    };
    let monitor = lock(&s.reader_monitor).clone();
    resolve(app, &rules, monitor.as_ref(), again)
}

/// `again`: the call is under way, so its process is taken only when the mic
/// alone proves it: one process, of a rule known to mean one app.
pub(crate) fn resolve(
    app: &str,
    rules: &DetectRules,
    monitor: &dyn broscribe_platform::MicUsageMonitor,
    again: bool,
) -> Option<(String, u32)> {
    let rule = rules.app(app).or_else(|| rules.app_for_bundle(app))?;
    // Only an unchanged built-in rule without a window title is known to.
    if again && (rule.needs_title() || DetectRules::builtin().ok()?.app(&rule.id) != Some(rule)) {
        return None;
    }
    let users = monitor.mic_users().ok()?;
    let readers = broscribe_readers::rules::builtin_rules_shared().ok()?;
    let mut found = users.iter().filter_map(|u| {
        let native = rules.resolve_app_bundle(u)?;
        if !rule.matches_bundle(&native) {
            return None;
        }
        // macOS bundle ids, Linux application ids and Windows executable
        // names all select AX/AT-SPI/UIA rules; anything else gets no reader.
        let reader = readers.iter().find(|r| r.matches_app(&native))?;
        Some((reader.id.clone(), u.responsible_pid.unwrap_or(u.pid)))
    });
    let first = found.next()?;
    (!again || found.all(|other| other == first)).then_some(first)
}

/// Looks again for the reader of a linked call that had none on the
/// microphone when it was looked for (the list could not be read, say), or
/// whose cached process exited while the reader was silent or failed, at
/// most once per [`READER_SILENT`]. The rest of [`tick_at`] opens the app
/// and publishes the state.
fn recover(s: &Shared, now: Instant) {
    let wanted = lock(&s.session).as_mut().and_then(|a| {
        if a.handle.status().status == RecordingStatus::Paused
            || now.saturating_duration_since(a.reader_announced) <= READER_SILENT
        {
            return None;
        }
        let old_reader = a.reader.clone();
        if old_reader.is_some() && !recovery_may_be_needed(a, now) {
            return None;
        }
        let app = a
            .auto_stop
            .app()
            .map(|app| app.app_id.clone())
            .or_else(|| old_reader.as_ref().and(a.app.clone()))?;
        if old_reader.is_none() {
            // Only advance the announcement stamp here when no reader exists; with an
            // existing reader, `announce_again` keeps the cadence if the old PID lives.
            a.reader_announced = now;
        }
        Some((
            a.handle.session_id().to_owned(),
            app,
            a.auto_stop.reader_generation(),
            old_reader,
        ))
    });
    let Some((session_id, app, generation, old_reader)) = wanted else {
        return;
    };
    // Outside the session lock: a slow process probe or microphone list never holds capture.
    if let Some((_, old_pid)) = &old_reader
        && s.probe.is_alive(*old_pid)
    {
        return;
    }
    let Some(reader) = resolve_for(s, Some(&app), true) else {
        return;
    };
    if old_reader.as_ref() == Some(&reader) {
        return;
    }
    let mut session = lock(&s.session);
    // A pause, resume, relink or another recording issued a newer one.
    let Some(active) = session.as_mut().filter(|a| {
        a.handle.session_id() == session_id
            && a.handle.status().status != RecordingStatus::Paused
            && a.auto_stop.reader_generation() == generation
            && a.reader == old_reader
    }) else {
        return;
    };
    active.reader = Some(reader);
    new_incarnation(s, active);
    active.reader_announced = now;
    if let Some(start) = event(active) {
        s.bus.publish(start);
    }
}

pub(crate) fn lifecycle(s: &Shared, active: &Active) {
    if let Some(event) = event(active) {
        if matches!(&event, Event::StartReader { .. }) {
            s.launch_accessory();
        }
        s.bus.publish(event);
    }
}

pub(crate) fn event(active: &Active) -> Option<Event> {
    let id = active.handle.session_id().to_owned();
    let status = active.handle.status();
    if status.status == RecordingStatus::Paused {
        Some(Event::StopReader { session_id: id })
    } else {
        active
            .reader
            .as_ref()
            .map(|(app_id, pid)| Event::StartReader {
                session_id: id,
                app_id: app_id.clone(),
                pid: *pid,
                elapsed_s: status.elapsed_s,
                reader_generation: active.auto_stop.reader_generation(),
            })
    }
}

pub(crate) fn restart(s: &Shared) {
    if let Some(active) = lock(&s.session).as_ref() {
        lifecycle(s, active);
    }
}

/// `reader.attach`: a fresh incarnation for the reader host that was told
/// `told` for `session_id`, while that is still the session's current,
/// unpaused reader generation. Earlier batches become `stale_reader`, call
/// evidence starts afresh (an end needs a fresh active call), and the new
/// reader's sequence 1 is accepted. Nothing is published: the host starts
/// the returned incarnation itself, and later subscriptions report it.
pub(crate) fn attach(s: &Shared, session_id: &str, told: u64) -> Result<Value, IpcError> {
    let mut session = lock(&s.session);
    let active = session
        .as_mut()
        .filter(|a| a.handle.session_id() == session_id)
        .ok_or_else(|| IpcError::from(broscribe_core::lifecycle::stale_session(session_id)))?;
    let Some((app_id, pid)) = active.reader.clone() else {
        return Err(IpcError::new(
            IpcError::STALE_READER,
            "this recording has no meeting reader now",
        ));
    };
    if active.handle.status().status == RecordingStatus::Paused
        || active.auto_stop.reader_generation() != told
    {
        return Err(IpcError::new(
            IpcError::STALE_READER,
            "the reader of this recording changed meanwhile",
        ));
    }
    let generation = new_incarnation(s, active);
    drop(session);
    s.publish_state();
    Ok(json!({
        "session_id": session_id,
        "app_id": app_id,
        "pid": pid,
        "reader_generation": generation,
    }))
}

/// `reader.refused`: the reader host could not start incarnation `told` of
/// `session_id` for `reader` (app ID and process). Kept, diagnostics only,
/// while that is the session's current, unpaused incarnation of that
/// reader and none of its batches arrived; a stale report (an older or
/// guessed generation, one superseded by an attach, a reader that did
/// report) changes nothing. Never call evidence: automatic stop, the
/// incarnation's announcement and its health are untouched, so the reader
/// is announced again and a new incarnation clears the refusal.
pub(crate) fn refused(
    s: &Shared,
    session_id: &str,
    reader: (&str, u32),
    told: u64,
    refusal: broscribe_readers::ReaderStartRefusal,
) -> Result<Value, IpcError> {
    let mut session = lock(&s.session);
    let active = session
        .as_mut()
        .filter(|a| a.handle.session_id() == session_id)
        .ok_or_else(|| IpcError::from(broscribe_core::lifecycle::stale_session(session_id)))?;
    if active
        .reader
        .as_ref()
        .is_none_or(|(app, pid)| (app.as_str(), *pid) != reader)
    {
        return Err(IpcError::new(
            "invalid_input",
            "reader app does not own this session",
        ));
    }
    if active.handle.status().status == RecordingStatus::Paused
        || active.auto_stop.reader_generation() != told
        || active.reader_seen.is_some()
    {
        return Err(IpcError::new(
            IpcError::STALE_READER,
            "the reader of this recording changed or reported meanwhile",
        ));
    }
    active.reader_refusal = Some(refusal);
    let changed = reader_shown_changed(active);
    drop(session);
    if changed {
        s.publish_state();
    }
    Ok(json!({ "retained": true }))
}

/// A reader batch of the active, unpaused session from its current reader
/// incarnation (`reader_generation`); an older incarnation's batch is
/// `stale_reader` and changes nothing. Its call observation feeds the
/// session's automatic stop, timed by the detector's clock on receipt.
pub(crate) fn append(s: &Shared, session_id: &str, batch: ReaderBatch) -> Result<Value, IpcError> {
    // Read before the session mutex; the detector is never locked inside it here.
    let received = lock(&s.detector).as_ref().map(|d| d.reading());
    let mut session = lock(&s.session);
    let active = session
        .as_mut()
        .ok_or_else(|| IpcError::new("not_found", "no active recording"))?;
    if batch.session_id != session_id
        || active.handle.session_id() != session_id
        || active.handle.status().status == RecordingStatus::Paused
    {
        return Err(IpcError::new(
            "invalid_input",
            "reader batch does not belong to the active recording",
        ));
    }
    if active.reader.as_ref() != Some(&(batch.app.clone(), batch.pid)) {
        return Err(IpcError::new(
            "invalid_input",
            "reader app does not own this session",
        ));
    }
    if batch.reader_generation != active.auto_stop.reader_generation() {
        return Err(IpcError::new(
            IpcError::STALE_READER,
            "reader batch comes from an earlier reader of this recording",
        ));
    }
    let before = active.auto_stop.status(&[]);
    let call_state = received.map(|at| active.auto_stop.accept(batch.call_observation, at));
    let auto_stop_changed = before != active.auto_stop.status(&[]);
    let usable = call_state.map(|a| a == crate::autostop::Accepted::Evidence);
    // Without a detector clock nothing judges its call state: usable unless
    // it said otherwise.
    active.reader_seen = Some((Instant::now(), usable.unwrap_or(true)));
    // The incarnation did start after all: a refusal of it no longer holds.
    active.reader_refusal = None;
    // Diagnostics only, kept once the batch proved its incarnation current.
    let health_changed = active.reader_health.as_ref() != Some(&batch.health);
    if health_changed {
        active.reader_health = Some(batch.health);
    }
    let reader_changed = reader_shown_changed(active) || health_changed;
    let dir = s.cfg.journal_root().join(session_id);
    let mut appended_captions: Vec<u8> = Vec::new();
    let mut roster_changed = false;
    let count = batch.events.len();
    for event in batch.events {
        match &event {
            ReaderEvent::Roster(roster) => {
                if roster.members.is_empty() {
                    continue;
                }
                let mut next_roster = active.observed_roster.clone();
                merge_roster(&mut next_roster, &roster.members);
                let changed = next_roster != active.observed_roster;
                if !changed && active.roster_mark.is_some() {
                    continue;
                }
                let union = broscribe_readers::RosterEvent {
                    observed_s: roster.observed_s,
                    members: next_roster.clone(),
                };
                let mark = broscribe_core::cleanup::write_journal_metadata_checked(
                    &dir.join("roster.json"),
                    &union,
                    active.roster_mark.as_ref(),
                )
                .map_err(IpcError::from)?;
                if changed {
                    roster_changed = true;
                }
                active.observed_roster = next_roster;
                active.roster_mark = Some(mark);
            }
            ReaderEvent::Caption(_)
            | ReaderEvent::ActiveSpeaker(_)
            | ReaderEvent::SpeakerActivity(_) => {
                serde_json::to_writer(&mut appended_captions, &event)
                    .map_err(|_| IpcError::new("io", "serializing reader event"))?;
                appended_captions.push(b'\n');
            }
        }
    }
    if !appended_captions.is_empty() {
        let path = dir.join("captions.jsonl");
        broscribe_core::cleanup::check_journal_metadata_proof(&path, active.captions_mark.as_ref())
            .map_err(IpcError::from)?;
        let mut options = broscribe_core::fsutil::open_options_append_rollback();
        let created = active.captions_mark.is_none();
        let mut file = if created {
            options.create_new(true).open(&path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    IpcError::new(
                        "already_exists",
                        format!("{} is unlisted or changed", path.display()),
                    )
                } else {
                    IpcError::new("io", "opening reader journal")
                }
            })?
        } else {
            if !broscribe_core::cleanup::regular_file(&path).map_err(IpcError::from)? {
                return Err(IpcError::new("io", "reader journal changed"));
            }
            options
                .open(&path)
                .map_err(|_| IpcError::new("io", "opening reader journal"))?
        };
        let created_id = created
            .then(|| broscribe_core::cleanup::FileIdentity::from_file(&file).ok())
            .flatten();
        // Process now (a worker process) reads under a shared lock
        // so it sees the append and its proof as one revision.
        if let Err(error) = file.lock() {
            if let Some(id) = created_id {
                drop(file);
                let _ = broscribe_core::cleanup::remove_owned_journal_file(
                    &path,
                    id,
                    &broscribe_core::ledger::full_bytes_mark(&[]),
                );
            }
            return Err(IpcError::from(broscribe_core::Error::io_at(&path, error)));
        }
        let mark = match &active.captions_mark {
            None => {
                let (written, write_res) =
                    broscribe_core::ledger::write_all_counting(&mut file, &appended_captions);
                if let Err(error) =
                    write_res.and_then(|()| broscribe_core::fsutil::sync_file_data(&file))
                {
                    if let Some(id) = created_id
                        && broscribe_core::cleanup::path_identifies_file(&path, &file)
                    {
                        let empty_mark = broscribe_core::ledger::full_bytes_mark(&[]);
                        if let broscribe_core::ledger::Mark::FullFile { sha256, .. } = &empty_mark
                            && broscribe_core::ledger::rollback_verified_append(
                                &mut file,
                                0,
                                sha256,
                                &appended_captions,
                                written,
                            )
                        {
                            drop(file);
                            let _ = broscribe_core::cleanup::remove_owned_journal_file(
                                &path,
                                id,
                                &empty_mark,
                            );
                        }
                    }
                    return Err(IpcError::from(broscribe_core::Error::io_at(&path, error)));
                }
                let actual_len = file
                    .metadata()
                    .map_err(|e| IpcError::from(broscribe_core::Error::io_at(&path, e)))?
                    .len();
                if actual_len != appended_captions.len() as u64 {
                    return Err(IpcError::new("io", "reader journal changed"));
                }
                broscribe_core::ledger::full_bytes_mark(&appended_captions)
            }
            Some(prev) => broscribe_core::ledger::verify_and_append_full_mark(
                &path,
                &mut file,
                prev,
                &appended_captions,
            )
            .map_err(IpcError::from)?
            .ok_or_else(|| IpcError::new("io", "reader journal changed"))?,
        };
        #[cfg(all(test, unix))]
        if let Some(hook) = BEFORE_CAPTIONS_PROOF.with(|cell| cell.borrow_mut().take()) {
            hook();
        }
        match broscribe_core::cleanup::record_journal_metadata_mark_checked(
            &path,
            active.captions_mark.as_ref(),
            &mark,
        ) {
            Ok(()) => {
                active.captions_mark = Some(mark);
            }
            Err(error) => {
                // Verify the proof file separately without reopening `captions.jsonl`
                // (Windows mandatory LockFileEx denies a second-handle read while locked).
                let proof_committed =
                    broscribe_core::cleanup::proof_file_matches_mark(&path, &mark)
                        && broscribe_core::cleanup::path_identifies_file(&path, &file)
                        && mark.matches_handle(&path, &mut file).unwrap_or(false);
                if proof_committed {
                    if let Err(sync_err) = broscribe_core::fsutil::sync_dir(&dir) {
                        tracing::warn!(
                            code = sync_err.code(),
                            "retrying captions proof directory sync failed"
                        );
                    }
                    active.captions_mark = Some(mark);
                } else {
                    let owned_partial = broscribe_core::cleanup::check_journal_metadata_proof(
                        &path,
                        active.captions_mark.as_ref(),
                    )
                    .is_ok()
                        && broscribe_core::cleanup::path_identifies_file(&path, &file)
                        && mark.matches_handle(&path, &mut file).unwrap_or(false);
                    if owned_partial {
                        match &active.captions_mark {
                            None => {
                                let rollback_id =
                                    broscribe_core::cleanup::FileIdentity::from_file(&file)
                                        .ok()
                                        .or(created_id);
                                drop(file);
                                if let Some(id) = rollback_id {
                                    let _ = broscribe_core::cleanup::remove_owned_journal_file(
                                        &path, id, &mark,
                                    );
                                }
                            }
                            Some(broscribe_core::ledger::Mark::FullFile { len, .. }) => {
                                let _ = file.set_len(*len);
                                let _ = broscribe_core::fsutil::sync_file_data(&file);
                            }
                            Some(_) => {}
                        }
                    }
                    return Err(IpcError::from(error));
                }
            }
        }
    }
    drop(session);
    // Quiet heartbeats and journal-only caption/activity writes change nothing
    // in the status snapshot: no state event, no redraw.
    if roster_changed || auto_stop_changed || reader_changed {
        s.publish_state();
    }
    Ok(json!({ "accepted": count, "call_state_usable": usable }))
}

/// Records the reader status now shown for `active`; whether it changed
/// since the last one shown (a state event is due).
pub(crate) fn reader_shown_changed(active: &mut Active) -> bool {
    let now = status(active, active.handle.status().status);
    let changed = active.reader_shown != now;
    active.reader_shown = now;
    changed
}

fn merge_roster(
    union: &mut Vec<broscribe_readers::RosterMember>,
    snapshot: &[broscribe_readers::RosterMember],
) {
    use std::collections::HashMap;

    use broscribe_readers::captions::folded_name;

    if snapshot.is_empty() {
        return;
    }
    let mut by_email: HashMap<String, usize> = HashMap::with_capacity(union.len());
    let mut by_name_any: HashMap<String, usize> = HashMap::with_capacity(union.len());
    let mut by_name_no_email: HashMap<String, Vec<usize>> = HashMap::new();
    let mut union_folded: Vec<String> = Vec::with_capacity(union.len() + snapshot.len());

    for (idx, old) in union.iter().enumerate() {
        if let Some(email) = old.email.as_deref() {
            by_email.entry(email.to_ascii_lowercase()).or_insert(idx);
        }
        let folded = folded_name(&old.name);
        by_name_any.entry(folded.clone()).or_insert(idx);
        if old.email.is_none() {
            by_name_no_email
                .entry(folded.clone())
                .or_default()
                .push(idx);
        }
        union_folded.push(folded);
    }

    for member in snapshot {
        let email_key = member.email.as_deref().map(str::to_ascii_lowercase);
        let folded = folded_name(&member.name);
        let email_match = email_key
            .as_deref()
            .and_then(|key| by_email.get(key).copied());
        let name_match = if email_key.is_none() {
            by_name_any.get(&folded).copied()
        } else {
            by_name_no_email
                .get(&folded)
                .and_then(|indices| indices.first().copied())
        };
        let found = match (email_match, name_match) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(idx) = found {
            let existing = &mut union[idx];
            if existing.email.is_none()
                && let Some(key) = email_key
            {
                existing.email = member.email.clone();
                by_email
                    .entry(key)
                    .and_modify(|cur| *cur = (*cur).min(idx))
                    .or_insert(idx);
                if let Some(indices) = by_name_no_email.get_mut(&union_folded[idx]) {
                    indices.retain(|&i| i != idx);
                }
            }
            existing.is_self |= member.is_self;
        } else {
            let idx = union.len();
            if let Some(key) = email_key {
                by_email.entry(key).or_insert(idx);
            } else {
                by_name_no_email
                    .entry(folded.clone())
                    .or_default()
                    .push(idx);
            }
            by_name_any.entry(folded.clone()).or_insert(idx);
            union_folded.push(folded);
            union.push(member.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn record_roster_is_additive_across_empty_and_folded_snapshots() {
        let member = |name: &str, email: Option<&str>| broscribe_readers::RosterMember {
            name: name.into(),
            email: email.map(str::to_owned),
            is_self: false,
        };
        let mut roster = vec![member("Álex Example", None)];
        merge_roster(
            &mut roster,
            &[member("Alex Example", Some("alex@example.invalid"))],
        );
        merge_roster(&mut roster, &[]);
        merge_roster(&mut roster, &[member("Casey Example", None)]);
        assert_eq!(roster.len(), 2);
        assert_eq!(roster[0].email.as_deref(), Some("alex@example.invalid"));
    }
    #[test]
    fn record_reader_rule_is_resolved_from_bundle_not_detector_id() {
        let rules = broscribe_readers::builtin_rules().unwrap();
        for (bundle, expected) in [
            ("com.google.Chrome", "meet-chrome"),
            ("com.microsoft.edgemac", "meet-edge"),
            ("com.apple.Safari", "meet-safari"),
            ("Cisco-Systems.Spark", "webex"),
            ("com.cisco.webexmeetingsapp", "webex"),
        ] {
            let reader = broscribe_readers::rules::reader_for_app(&rules, bundle).unwrap();
            assert_eq!(reader.id, expected);
        }
    }

    /// Detected identities without a meeting UI to read; they record without
    /// a reader on purpose.
    const NO_READER: &[&str] = &["ptoneclk.exe"];

    #[test]
    fn every_detected_native_identity_selects_its_reader_or_explicitly_none() {
        let detect = broscribe_detect::DetectRules::builtin().unwrap();
        let readers = broscribe_readers::builtin_rules().unwrap();
        for app in detect.apps() {
            for id in &app.bundle_ids {
                let reader = broscribe_readers::rules::reader_for_app(&readers, id);
                if NO_READER.contains(&id.as_str()) {
                    assert!(reader.is_none(), "{id} must have no reader");
                    continue;
                }
                let reader = reader.unwrap_or_else(|| panic!("{id} has no reader rule"));
                let family = reader.id.split('-').next().unwrap();
                assert_eq!(family, app.id, "{id} selects {}", reader.id);
            }
        }
    }

    #[test]
    fn linux_and_windows_mic_users_resolve_reader_rules() {
        use broscribe_platform::{MicUser, fakes::FakeMicUsageMonitor};
        let rules = broscribe_detect::DetectRules::builtin().unwrap();
        let user = |id: &str| MicUser {
            pid: 4242,
            bundle_id: Some(id.into()),
            responsible_pid: None,
            responsible_bundle_id: None,
        };
        for (detected, native, expected) in [
            ("teams", "teams-for-linux", Some("teams")),
            ("teams", "MS-Teams.exe", Some("teams")),
            ("zoom", "us.zoom.Zoom", Some("zoom")),
            ("meet", "google-chrome-stable", Some("meet-chrome")),
            ("meet", "msedge.exe", Some("meet-edge")),
            ("slack", "com.slack.Slack", Some("slack")),
            ("discord", "discord.exe", Some("discord")),
            ("webex", "CiscoCollabHost.exe", Some("webex")),
            ("webex", "ptoneclk.exe", None),
        ] {
            let monitor = FakeMicUsageMonitor::new(vec![user(native)]);
            let resolved = resolve(detected, &rules, &monitor, false);
            assert_eq!(
                resolved,
                expected.map(|id| (id.to_owned(), 4242)),
                "{native}"
            );
        }
    }

    /// A browser's audio helper captures the mic; the reader must target the
    /// browser process the platform monitor named responsible for it.
    #[test]
    fn browser_audio_helper_reader_targets_the_responsible_browser() {
        use broscribe_platform::{MicUser, fakes::FakeMicUsageMonitor};
        let rules = broscribe_detect::DetectRules::builtin().unwrap();
        for (helper, browser, expected) in [
            (
                "google-chrome-stable",
                "google-chrome-stable",
                "meet-chrome",
            ),
            ("msedge.exe", "msedge.exe", "meet-edge"),
        ] {
            let monitor = FakeMicUsageMonitor::new(vec![MicUser {
                pid: 5001,
                bundle_id: Some(helper.into()),
                responsible_pid: Some(5000),
                responsible_bundle_id: Some(browser.into()),
            }]);
            assert_eq!(
                resolve("meet", &rules, &monitor, false),
                Some((expected.to_owned(), 5000)),
                "{helper}"
            );
        }
    }

    /// The first look follows any rule, also a user's own with a `*`. The
    /// second one follows only a built-in rule that means one app.
    #[test]
    fn only_a_builtin_rule_for_one_app_is_looked_for_again() {
        use broscribe_platform::{MicUser, fakes::FakeMicUsageMonitor};
        let builtin = broscribe_detect::DetectRules::builtin().unwrap();
        let mut own = builtin.clone();
        let rules = r#"apps = [
            { id = "zoom", name = "Zoom", policy = "auto", bundle_ids = ["us.zoom.*"] },
            { id = "meet", name = "Meet", policy = "auto",
              bundle_ids = ["com.google.Chrome*", "com.microsoft.edgemac"] }]"#;
        own.apply_override(rules, "synthetic").unwrap();
        let found = [
            (&builtin, "teams", "com.microsoft.teams2"),
            (&builtin, "zoom", "us.zoom.xos"),
            (&builtin, "discord", "discord.exe"),
            (&builtin, "webex", "CiscoCollabHost.exe"),
            (&own, "zoom", "us.zoom.xos"),
            (&own, "meet", "com.microsoft.edgemac"),
        ]
        .map(|(rules, app, native)| {
            let monitor = FakeMicUsageMonitor::new(vec![MicUser {
                pid: 7,
                bundle_id: Some(native.into()),
                ..Default::default()
            }]);
            [false, true].map(|again| resolve(app, rules, &monitor, again).is_some())
        });
        let (both, first) = ([true, true], [true, false]);
        assert_eq!(found, [both, both, both, both, first, first]);
    }

    #[test]
    fn merge_roster_email_upgrade_keeps_earliest_member_precedence() {
        let mut union = vec![
            broscribe_readers::RosterMember {
                name: "Alice Example".into(),
                email: None,
                is_self: false,
            },
            broscribe_readers::RosterMember {
                name: "Other Example".into(),
                email: Some("a@example.test".into()),
                is_self: false,
            },
        ];
        let snapshot = vec![
            broscribe_readers::RosterMember {
                name: "Alice Example".into(),
                email: Some("a@example.test".into()),
                is_self: false,
            },
            broscribe_readers::RosterMember {
                name: "Bob Example".into(),
                email: Some("a@example.test".into()),
                is_self: true,
            },
        ];
        merge_roster(&mut union, &snapshot);
        assert_eq!(union.len(), 2);
        assert_eq!(union[0].email.as_deref(), Some("a@example.test"));
        assert!(
            union[0].is_self,
            "earliest upgraded member must win is_self"
        );
        assert!(!union[1].is_self);
    }
}
