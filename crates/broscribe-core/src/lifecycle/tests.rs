//! Synthetic libraries, journals and queue jobs only; invented names.

use std::collections::BTreeSet;

use chrono::DateTime;
use tempfile::TempDir;

use super::*;
use crate::cleanup::Target;
use crate::index::SearchQuery;
use crate::ledger;
use crate::queue::LeaseHandle;
use crate::schema::{
    Person, Recording, RecordingSource, RecordingState, Source, Strength, TitleSource, Voiceprint,
    VoiceprintSource, encode_vector,
};

const MODEL: &str = "test-embedder";
const SESSION: &str = "s-20261116-100000-abcd";
const JOURNAL_START: &str = "2026-11-02T10:00:00Z";
// SHA-256 of the default synthetic primary bytes, b"aac!".
const SHA: &str = "fe5f5800fe275d0526f9e0cb2ea5792ca683334d2e6a6937dff1452f691433be";

/// A process probe whose live PIDs the test controls.
struct Probe {
    me: u32,
    alive: std::sync::Mutex<BTreeSet<u32>>,
}

impl Probe {
    fn new() -> Self {
        Self {
            me: 4242,
            alive: std::sync::Mutex::new([4242].into()),
        }
    }
    fn kill(&self, pid: u32) {
        self.alive.lock().unwrap().remove(&pid);
    }
}

impl ProcessProbe for Probe {
    fn is_alive(&self, pid: u32) -> bool {
        self.alive.lock().unwrap().contains(&pid)
    }
    fn current_pid(&self) -> u32 {
        self.me
    }
}

struct Fx {
    tmp: TempDir,
    lib: Library,
    probe: Probe,
}

impl Fx {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        Self {
            tmp,
            lib,
            probe: Probe::new(),
        }
    }
    fn data_dir(&self) -> PathBuf {
        self.tmp.path().join("data")
    }
    fn journal_root(&self) -> PathBuf {
        journal_root(&self.data_dir())
    }
    fn cache(&self) -> PathBuf {
        self.tmp.path().join("cache")
    }
    fn opts(&self) -> DeleteOptions {
        DeleteOptions {
            journal_root: self.journal_root(),
            cache_dir: Some(self.cache()),
        }
    }
    fn queue(&self) -> Queue {
        Queue::open(self.lib.root()).unwrap()
    }
    /// A stopped journal of `session` (only the manifest fields lifecycle
    /// reads; the capture crate owns the rest of the format).
    fn journal(&self, session: &str) -> PathBuf {
        self.journal_in(session, "stopped", 4242, JOURNAL_START)
    }
    fn journal_in(&self, session: &str, state: &str, owner_pid: u32, started_at: &str) -> PathBuf {
        let dir = self.journal_root().join(session);
        fs::create_dir_all(dir.join("mic")).unwrap();
        let chunk = dir.join("mic").join("000000.f32");
        fs::write(&chunk, [0u8; 16]).unwrap();
        let mark = ledger::file_mark(&chunk).unwrap();
        let file_id = cleanup::file_identity(&fs::File::open(&chunk).unwrap()).unwrap();
        let manifest = serde_json::json!({
            "version": SESSION_MANIFEST_VERSION, "session_id": session, "state": state, "owner_pid": owner_pid,
            "started_at": started_at,
            "meta": { "library_root": self.lib.root().canonicalize().unwrap() },
            "mic": { "chunks": [{ "seq": 0, "owned": true, "mark": mark, "file_id": file_id }] },
        });
        fs::write(dir.join(SESSION_MANIFEST), manifest.to_string()).unwrap();
        // As capture lists its journal when it starts.
        self.list(
            &ledger::Owner::Session(session.into()),
            &dir,
            ledger::Kind::Journal,
        );
        dir
    }
    /// What a record job's publication of `id` for `session` records: the
    /// session's journal and jobs are the meeting's from then on.
    fn adopt(&self, session: &str, id: &MeetingId) {
        let root = self.lib.root();
        ledger::Store::library(root).adopt(session, id).unwrap();
        ledger::Store::journal(&self.journal_root(), root)
            .adopt(session, id)
            .unwrap();
    }
    /// Saves `meeting` as its writer does: a recording's publication makes
    /// its session's journal and jobs the meeting's ([`Self::adopt`]).
    fn save(&self, meeting: &Meeting) {
        self.save_unlinked(meeting);
        if let Some(session) = meeting
            .source_id
            .as_deref()
            .and_then(|s| s.strip_prefix("recording:"))
        {
            self.adopt(session, &meeting.id);
        }
    }
    /// Saves `meeting` with no link to a recording session.
    fn save_unlinked(&self, meeting: &Meeting) {
        self.lib
            .write(|tx| {
                if !tx.library().meeting_exists(&meeting.id)? {
                    tx.create_meeting_dir(meeting)?;
                }
                tx.save_meeting(meeting)?;
                Index::open(tx.root())?.upsert_meeting(tx, meeting)
            })
            .unwrap();
    }
    fn dir(&self, id: &MeetingId) -> PathBuf {
        self.lib.meeting_dir(id).unwrap()
    }
    fn person(&self, id: &str, name: &str, prints: Vec<Voiceprint>) -> PersonId {
        let pid = PersonId::parse(id).unwrap();
        self.lib
            .write(|tx| {
                tx.save_person(&Person::new(pid.clone(), name))?;
                tx.upsert_voiceprints(&pid, prints).map(|_| ())
            })
            .unwrap();
        pid
    }
    fn enqueue(&self, kind: &str, key: &str, input: serde_json::Value) -> JobId {
        let q = self.queue();
        self.lib
            .write(|tx| q.enqueue(tx, kind, key, input))
            .unwrap()
    }
    fn reserve_recording(&self, kind: &str, key: &str, journal: &Path, id: &MeetingId) -> JobId {
        let job = self.enqueue(
            kind,
            key,
            serde_json::json!({
                "session_id": SESSION, "journal_dir": journal,
            }),
        );
        fs::write(
            self.queue().job_dir(&job).join(RECORD_MEETING_ID_FILE),
            id.as_str(),
        )
        .unwrap();
        job
    }
    fn damaged_move_journal(&self, id: &MeetingId) -> PathBuf {
        let import = self.enqueue("import", SHA, serde_json::json!({ "sha256": SHA }));
        let dir = self.queue().job_dir(&import);
        self.list_meeting(id, &dir, ledger::Kind::Job);
        let journal = dir.join(crate::queue::MOVE_JOURNAL);
        fs::write(&journal, b"{ not a journal").unwrap();
        journal
    }
    fn claim(&self, id: &JobId) -> LeaseHandle {
        self.queue()
            .claim(&self.lib, id, &self.probe)
            .unwrap()
            .unwrap()
    }
    fn finish_job(&self, id: &JobId) {
        let lease = self.claim(id);
        lease
            .commit(&self.lib, crate::queue::JobState::Done, |_, _| Ok(()))
            .unwrap();
        lease.release(&self.lib).unwrap();
    }
    /// Lists `path` in `owner`'s ledger of the store its kind lives in, as
    /// the writer that created it does.
    fn list(&self, owner: &ledger::Owner, path: &Path, kind: ledger::Kind) {
        let root = self.lib.root();
        let store = match kind {
            ledger::Kind::PlaybackCache => ledger::Store::cache(&self.cache(), root),
            ledger::Kind::Journal => ledger::Store::journal(&self.journal_root(), root),
            _ => ledger::Store::library(root),
        };
        if kind == ledger::Kind::Recording
            && let Ok(file) = fs::File::open(path)
            && let Ok(id) = cleanup::FileIdentity::from_file(&file)
            && let Ok(mark) = ledger::full_file_mark(path)
        {
            store
                .record_owned_mark(owner, path, kind, mark, id)
                .unwrap();
        } else {
            store.record(owner, path, kind).unwrap();
        }
    }
    fn list_meeting(&self, id: &MeetingId, path: &Path, kind: ledger::Kind) {
        self.list(&ledger::Owner::Meeting(id.clone()), path, kind);
    }
    fn search(&self, text: &str) -> Vec<MeetingId> {
        Index::open_readonly(self.lib.root())
            .unwrap()
            .search_meetings(&SearchQuery {
                text: Some(text.into()),
                ..SearchQuery::default()
            })
            .unwrap()
            .into_iter()
            .map(|h| h.meeting_id)
            .collect()
    }
}

fn at(s: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(s).unwrap()
}

fn mid(s: &str) -> MeetingId {
    MeetingId::parse(s).unwrap()
}

fn meeting(id: &str, handling: Handling, path: &str) -> Meeting {
    let mut m = Meeting::new(mid(id), Source::Import, at("2026-11-02T10:00:00Z"));
    m.title = Some("Synthetic planning".into());
    m.duration_s = 60.0;
    m.processing.status = ProcessingStatus::Done;
    m.recording = Some(Recording {
        state: RecordingState::Available,
        handling,
        path: path.into(),
        original_path: None,
        sha256: SHA.into(),
        bytes: 4,
        source_sha256: None,
        sources: Vec::new(),
        retention_override: None,
        delete_after: None,
    });
    m
}

fn recording(id: &str, status: ProcessingStatus) -> Meeting {
    let mut m = meeting(id, Handling::Copy, "audio.m4a");
    m.source = Source::Recording;
    m.source_id = Some(format!("recording:{SESSION}"));
    m.processing.status = status;
    m
}

fn print(person: &PersonId, kind: VoiceprintKind, meeting: Option<&str>, n: u8) -> Voiceprint {
    Voiceprint {
        id: format!("vp-{person}-{n}"),
        model: MODEL.into(),
        dim: 2,
        vector_b64: encode_vector(&[1.0, f32::from(n)]),
        source: VoiceprintSource {
            kind,
            meeting_id: meeting.map(mid),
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
        strength: Strength::Confirmed,
        created_at: at("2026-11-02T10:00:00Z"),
    }
}

// ---- titles ----

#[test]
fn title_precedence_prefers_the_latest_explicit_user_edit() {
    let mut m = meeting("m-000001", Handling::Copy, "audio.m4a");
    m.title_source = Some(TitleSource::Calendar);
    assert!(m.offer_user_title("Typed", at("2026-11-16T10:00:00Z")));
    assert!(!m.offer_user_title("Older", at("2026-11-16T09:00:00Z")));
    assert!(m.offer_user_title("Newer", at("2026-11-16T11:00:00Z")));
    assert_eq!(m.title.as_deref(), Some("Newer"));

    // A legacy user title (no time) is never replaced by calendar or file
    // titles, only by a timestamped explicit edit.
    let mut legacy = meeting("m-000002", Handling::Copy, "audio.m4a");
    legacy.title = Some("Legacy typed".into());
    legacy.title_source = Some(TitleSource::User);
    let mut calendar = legacy.clone();
    calendar.title = Some("Calendar title".into());
    calendar.title_source = Some(TitleSource::Calendar);
    calendar.keep_stronger_title(&legacy);
    assert_eq!(calendar.title.as_deref(), Some("Legacy typed"));
    let mut later = legacy.clone();
    later.keep_stronger_title(&calendar);
    assert_eq!(later.title.as_deref(), Some("Legacy typed"));
    assert!(legacy.offer_user_title("Explicit", at("2026-11-16T10:00:00Z")));

    // A new pass's user title beats the earlier pass's calendar title.
    let mut user = meeting("m-000003", Handling::Copy, "audio.m4a");
    user.offer_user_title("Session edit", at("2026-11-16T10:00:00Z"));
    let mut earlier = user.clone();
    earlier.title = Some("Calendar".into());
    earlier.title_source = Some(TitleSource::Calendar);
    earlier.title_set_at = None;
    user.keep_stronger_title(&earlier);
    assert_eq!(user.title.as_deref(), Some("Session edit"));
}

#[test]
fn set_meeting_title_updates_search_and_keeps_the_folder() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let dir = fx.dir(&m.id);
    let out = set_meeting_title(
        &fx.lib,
        &fx.journal_root(),
        &m.id,
        "  Quarterly zebra review ",
    )
    .unwrap();
    assert_eq!(out.title, "Quarterly zebra review");
    assert_eq!(out.session_id, None);
    let saved = fx.lib.load_meeting(&m.id).unwrap();
    assert_eq!(saved.title_source, Some(TitleSource::User));
    assert!(saved.title_set_at.is_some());
    assert_eq!(fx.dir(&m.id), dir, "the folder is never renamed");
    assert_eq!(fx.search("zebra"), vec![m.id.clone()]);
    for bad in ["", "   ", "two\nlines"] {
        assert_eq!(
            set_meeting_title(&fx.lib, &fx.journal_root(), &m.id, bad)
                .unwrap_err()
                .code(),
            "invalid_input"
        );
    }
}

#[test]
fn renaming_a_provisional_meeting_reaches_its_session_sidecar() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Provisional);
    fx.reserve_recording(
        crate::queue::RECORD_PROVISIONAL_KIND,
        &format!("{SESSION}@mic0"),
        &journal,
        &m.id,
    );
    fx.save(&m);
    let out = set_meeting_title(&fx.lib, &fx.journal_root(), &m.id, "Provisional rename").unwrap();
    assert_eq!(out.session_id.as_deref(), Some(SESSION));
    let sidecar = read_session_title(&journal).unwrap().unwrap();
    assert_eq!(sidecar.title, "Provisional rename");

    // t1 provisional rename, then t2 session rename: t2 wins everywhere.
    let renamed = set_session_title(
        &fx.lib,
        &fx.journal_root(),
        SESSION,
        "Session rename",
        || Ok(()),
    )
    .unwrap();
    assert_eq!(
        renamed,
        SessionTitleOutcome::Saved {
            session_id: SESSION.into(),
            title: "Session rename".into(),
            meeting_id: Some(m.id.clone()),
        }
    );
    assert_eq!(
        read_session_title(&journal).unwrap().unwrap().title,
        "Session rename"
    );
    assert_eq!(
        fx.lib.load_meeting(&m.id).unwrap().title.as_deref(),
        Some("Session rename")
    );
}

#[test]
fn session_title_is_refused_for_stale_sessions_and_routed_after_publication() {
    let fx = Fx::new();
    // No journal: stale, nothing written.
    let err =
        set_session_title(&fx.lib, &fx.journal_root(), SESSION, "Title", || Ok(())).unwrap_err();
    assert_eq!(err.code(), STALE_SESSION);
    let journal = fx.journal(SESSION);
    // The caller's own check refuses: nothing is written.
    let err = set_session_title(&fx.lib, &fx.journal_root(), SESSION, "Title", || {
        Err(stale_session(SESSION))
    })
    .unwrap_err();
    assert_eq!(err.code(), STALE_SESSION);
    assert!(read_session_title(&journal).unwrap().is_none());
    // A stopped session waiting for its final job (no meeting yet).
    set_session_title(
        &fx.lib,
        &fx.journal_root(),
        SESSION,
        "Before saving",
        || Ok(()),
    )
    .unwrap();
    assert_eq!(
        read_session_title(&journal).unwrap().unwrap().title,
        "Before saving"
    );
    // Discarded: stale.
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let err =
        set_session_title(&fx.lib, &fx.journal_root(), SESSION, "Late", || Ok(())).unwrap_err();
    assert_eq!(err.code(), STALE_SESSION);
    fs::remove_file(discard_intent_path(&fx.journal_root(), SESSION).unwrap()).unwrap();
    // Saved: the meeting must be renamed instead.
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    fx.reserve_recording(crate::queue::RECORD_FINAL_KIND, SESSION, &journal, &m.id);
    assert_eq!(
        set_session_title(&fx.lib, &fx.journal_root(), SESSION, "After", || Ok(())).unwrap(),
        SessionTitleOutcome::AlreadyPublished {
            meeting_id: m.id.clone()
        }
    );
}

#[test]
fn publication_is_blocked_by_an_intent_or_a_missing_manifest() {
    let fx = Fx::new();
    let dir = fx.journal_root().join(SESSION);
    assert!(publication_blocked(fx.lib.root(), &dir, SESSION));
    fx.journal(SESSION);
    assert!(!publication_blocked(fx.lib.root(), &dir, SESSION));
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    assert!(publication_blocked(fx.lib.root(), &dir, SESSION));
    assert_eq!(
        check_publication(fx.lib.root(), &dir, SESSION)
            .unwrap_err()
            .code(),
        RECORDING_DISCARDED
    );
    assert_eq!(discard_intents(&fx.journal_root()).unwrap(), [SESSION]);
    let text =
        fs::read_to_string(discard_intent_path(&fx.journal_root(), SESSION).unwrap()).unwrap();
    assert!(text.contains(SESSION) && !text.contains("title"));
    assert!(discard_intent_path(&fx.journal_root(), "../x").is_err());
}

// ---- deletion: the one removal (design.md "Deletion and cleanup invariants") ----

fn populated_playback(cache: &Path, m: &Meeting) -> PathBuf {
    ops::playback_cache_candidate(cache, m.started_at, SHA, 1).unwrap()
}

/// A copied meeting with audio, a playback cache, samples learned from it
/// and a person's unrelated samples and enrollment.
fn populated(fx: &Fx, handling: Handling) -> (Meeting, PersonId) {
    let m = meeting("m-000001", handling, "audio.m4a");
    fx.save(&m);
    fs::write(fx.dir(&m.id).join("audio.m4a"), b"aac!").unwrap();
    let cache = fx.cache().join(PLAYBACK_CACHE_DIR);
    fs::create_dir_all(&cache).unwrap();
    let playback = populated_playback(&fx.cache(), &m);
    fs::write(&playback, b"wav").unwrap();
    fs::write(cache.join("other.wav"), b"wav").unwrap();
    if handling != Handling::Reference {
        fx.list_meeting(
            &m.id,
            &fx.dir(&m.id).join("audio.m4a"),
            ledger::Kind::Recording,
        );
    }
    fx.list_meeting(&m.id, &playback, ledger::Kind::PlaybackCache);
    let pid = PersonId::parse("p-a1a1a1").unwrap();
    let person = fx.person(
        "p-a1a1a1",
        "Ana Example",
        vec![
            print(&pid, VoiceprintKind::Confirmation, Some("m-000001"), 1),
            print(&pid, VoiceprintKind::Auto, Some("m-000001"), 2),
            print(&pid, VoiceprintKind::Confirmation, Some("m-000009"), 3),
            print(&pid, VoiceprintKind::Enrollment, None, 4),
        ],
    );
    (m, person)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A `done` import job of the meeting's recording with a staged copy left
/// in its folder, as a finished import leaves it.
fn finished_import(fx: &Fx, key: &str) -> (JobId, PathBuf) {
    let job = fx.enqueue("import", key, serde_json::json!({ "sha256": key }));
    fx.finish_job(&job);
    let audio = fx.queue().job_dir(&job).join("audio.wav");
    fs::write(&audio, b"synthetic staged audio").unwrap();
    fx.lib
        .write(|tx| fx.queue().record_owned_file(tx, &job, &audio))
        .unwrap();
    (job, audio)
}

/// The pending entry of `target`, as Activity and `cleanup list` read it.
fn entry(fx: &Fx, target: &Target) -> Option<PendingEntry> {
    cleanup::pending_entry(fx.lib.root(), target).unwrap()
}

/// What following the one instruction does: every listed item that is
/// still there is moved out of the library (kept, outside it).
fn follow_the_instruction(fx: &Fx, entry: &PendingEntry) {
    let kept = fx.tmp.path().join("kept-outside");
    fs::create_dir_all(&kept).unwrap();
    for (n, item) in entry.items.iter().enumerate() {
        if fs::symlink_metadata(&item.path).is_ok() {
            fs::rename(&item.path, kept.join(format!("{n}"))).unwrap();
        }
    }
}

#[test]
fn delete_removes_the_meeting_and_its_derived_data_only() {
    let fx = Fx::new();
    let (m, person) = populated(&fx, Handling::Copy);
    let dir = fx.dir(&m.id);
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(plan.state, DeleteState::Planned);
    assert!(plan.pending.is_none(), "{plan:?}");
    assert_eq!(plan.voice_samples, 2);
    assert_eq!(plan.people_affected, 1);
    assert_eq!(plan.playback_caches, 1);
    assert_eq!(plan.owned_audio.len(), 1);
    assert!(plan.owned_audio[0].ends_with("/audio.m4a"));
    assert!(!plan.moved_original);
    // The dry run changed nothing.
    assert!(dir.join("audio.m4a").exists());
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        4
    );

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(report.pending.is_none());
    assert!(!dir.exists());
    assert!(!fx.lib.meeting_exists(&m.id).unwrap());
    assert!(fx.search("Synthetic").is_empty());
    let left = fx.lib.load_voiceprints(&person).unwrap();
    let kinds: Vec<_> = left.embeddings.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(kinds, ["vp-p-a1a1a1-3", "vp-p-a1a1a1-4"]);
    assert_eq!(fx.lib.load_person(&person).unwrap().name, "Ana Example");
    // The identity recheck was requested before the samples changed.
    assert!(fx.queue().get(&learning::job_id(MODEL)).is_ok());
    let cache = fx.cache().join(PLAYBACK_CACHE_DIR);
    assert!(!populated_playback(&fx.cache(), &m).exists());
    assert!(cache.join("other.wav").exists());
    assert!(!meeting_deleted(&fx.lib, &m.id));
    // Deleting again: not found.
    assert_eq!(
        delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id)
            .unwrap_err()
            .code(),
        "not_found"
    );
}

#[test]
fn delete_preserves_unrelated_samples_with_the_same_id() {
    let fx = Fx::new();
    let (m, person) = populated(&fx, Handling::Copy);
    let mut prints = fx.lib.load_voiceprints(&person).unwrap();
    // A restored file can reuse a learned ID for another meeting or an enrollment.
    prints.embeddings[2].id = prints.embeddings[0].id.clone();
    prints.embeddings[3].id = prints.embeddings[1].id.clone();
    prints.embeddings[3].source.meeting_id = Some(m.id.clone());
    fx.lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted);
    assert_eq!(report.voice_samples, 2);
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings,
        prints.embeddings[2..]
    );
}

#[test]
fn pending_meeting_delete_removes_only_the_confirmed_manual_action_revisions() {
    use crate::manual_actions::{self, Create};

    let fx = Fx::new();
    let (m, owner) = populated(&fx, Handling::Copy);
    let create = |text: &str, linked: bool| {
        ops::with_index(&fx.lib, |tx, index| {
            manual_actions::create(
                tx,
                index,
                Create {
                    text: text.into(),
                    meeting_id: linked.then(|| m.id.clone()),
                    ..Default::default()
                },
            )
        })
        .unwrap()
    };
    let mut changed = create("Send the sample", true);
    let mut missing_owner = create("File the sample", true);
    let unchanged = create("Check the draft", true);
    let added = create("Review the sample", false);
    let file = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(m.id.clone()));
    let saved = fs::read(&file).unwrap();
    fs::write(&file, b"{ torn").unwrap();
    let preview =
        remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(())).unwrap();
    assert!(preview.pending.unwrap().preview_only);
    assert!(!manual_action_deletion_pending(&fx.lib, &changed.id).unwrap());

    let request = || {
        delete_meeting_with_actions(
            &fx.lib,
            &fx.probe,
            &fx.opts(),
            &m.id,
            None,
            DeleteActionChoice {
                choice: Some(MeetingDeleteActions::Delete),
                ..Default::default()
            },
            || Ok(()),
        )
        .unwrap()
    };
    let pending = request();
    assert_eq!(pending.state, DeleteState::CleanupPending);
    assert!(!pending.manual_actions_admitted);
    assert_eq!(
        pending.manual_actions_disposition,
        MeetingDeleteActions::Ask
    );
    assert_eq!(
        (
            pending.manual_actions_to_keep,
            pending.manual_actions_to_delete
        ),
        (0, 0)
    );
    assert!(pending.pending.as_ref().unwrap().is_meeting_preview());
    fs::write(&file, saved).unwrap();
    let preview = recheck_delete_preview(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(())).unwrap();
    assert!(preview.preview_confirmation.is_some());
    assert!(!preview.manual_actions_admitted);
    assert!(fx.lib.meeting_exists(&m.id).unwrap());

    // A non-ledger refusal can retain an admitted choice across retries.
    let first = fx.dir(&m.id);
    let duplicate = first.with_file_name(format!("zz-copy-{}", &m.id.as_str()[2..]));
    fs::create_dir(&duplicate).unwrap();
    fs::copy(
        first.join(crate::paths::MEETING_JSON),
        duplicate.join(crate::paths::MEETING_JSON),
    )
    .unwrap();
    let pending = request();
    fs::remove_dir_all(duplicate).unwrap();
    assert_eq!(pending.state, DeleteState::CleanupPending);
    assert!(pending.manual_actions_admitted);
    assert!(!pending.pending.as_ref().unwrap().is_meeting_preview());
    assert!(manual_action_deletion_pending(&fx.lib, &changed.id).unwrap());
    let refusal = ops::with_index(&fx.lib, |tx, index| {
        manual_actions::delete(tx, index, &changed.id, &changed.revision())
    })
    .unwrap_err();
    assert_eq!(refusal.code(), "deletion_pending");

    // Outside changes after admission must not turn a retry into broader consent.
    let keep = delete_meeting_with_actions(
        &fx.lib,
        &fx.probe,
        &fx.opts(),
        &m.id,
        None,
        DeleteActionChoice {
            choice: Some(MeetingDeleteActions::Keep),
            ..Default::default()
        },
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(keep.code(), "manual_action_choice_conflict");
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert_eq!(manual_actions::load(&fx.lib).unwrap().len(), 4);
    changed.owner_person_id = Some(owner);
    // Both this ID and the original empty owner resolve to no live profile.
    missing_owner.owner_person_id = Some(PersonId::parse("p-111111").unwrap());
    let mut items = [changed.clone(), missing_owner.clone(), unchanged, added];
    fx.lib.write(|tx| manual_actions::save(tx, &items)).unwrap();
    let error = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap_err();
    assert_eq!(error.code(), crate::confirmation::CHANGED_CODE);
    assert!(fx.lib.meeting_exists(&m.id).unwrap());

    let fresh = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(!fresh.manual_actions_admitted);
    assert!(fresh.preview_confirmation.is_some());
    assert_eq!(fresh.manual_actions_disposition, MeetingDeleteActions::Ask);

    // A crash after the first unlink must instead let cleanup finish safely.
    let mut entry = pending.pending.unwrap();
    entry.untouched = false;
    items[3].meeting_id = Some(m.id.clone());
    items[3].at_s = Some(1.);
    fx.lib
        .write(|tx| {
            cleanup::put_pending(tx, &entry)?;
            manual_actions::save(tx, &items)
        })
        .unwrap();
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(plan.manual_actions, 4);
    assert_eq!(plan.manual_actions_to_delete, 1);
    assert_eq!(plan.manual_actions_to_keep, 3);
    let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(retry.state, DeleteState::Deleted);
    let saved = manual_actions::load(&fx.lib).unwrap();
    assert_eq!(saved.len(), 3);
    assert_eq!(saved[0].text, changed.text);
    assert_eq!(saved[0].owner_person_id, changed.owner_person_id);
    assert_eq!(saved[1].owner_person_id, missing_owner.owner_person_id);
    assert_eq!(saved[2].id, items[3].id);
    assert_eq!(saved[2].at_s, None);
    assert!(saved.iter().all(|action| action.meeting_id.is_none()));
    assert!(!manual_action_deletion_pending(&fx.lib, &changed.id).unwrap());
}

#[test]
fn delete_never_touches_referenced_originals() {
    let fx = Fx::new();
    let external = fx.tmp.path().join("elsewhere");
    fs::create_dir_all(&external).unwrap();
    let original = external.join("call.wav");
    let track = external.join("track2.wav");
    fs::write(&original, b"original").unwrap();
    fs::write(&track, b"track").unwrap();
    let mut m = meeting("m-000001", Handling::Reference, original.to_str().unwrap());
    if let Some(rec) = m.recording.as_mut() {
        rec.sources = vec![RecordingSource {
            path: track.clone(),
            track_index: 1,
            offset_s: 0.0,
            sha256: SHA.into(),
        }];
    }
    fx.save(&m);
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(plan.owned_audio.is_empty());
    assert_eq!(plan.referenced_originals_kept.len(), 2);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert_eq!(fs::read(&original).unwrap(), b"original");
    assert_eq!(fs::read(&track).unwrap(), b"track");
}

#[test]
fn a_moved_original_is_reported_as_the_only_copy() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Move);
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(plan.moved_original);
    assert_eq!(plan.owned_audio.len(), 1);
}

#[test]
fn relative_library_reports_the_moved_original_once() {
    let tmp = tempfile::tempdir_in(".").unwrap();
    let root = Path::new(tmp.path().file_name().unwrap()).join("library");
    let fx = Fx {
        lib: Library::open(root).unwrap(),
        tmp,
        probe: Probe::new(),
    };
    let (m, _) = populated(&fx, Handling::Move);
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(plan.moved_original);
    assert_eq!(plan.owned_audio.len(), 1);
    assert!(plan.owned_audio[0].ends_with("/audio.m4a"));
}

#[test]
fn an_unreadable_cleanup_list_blocks_even_a_proven_meeting_removal() {
    let fx = Fx::new();
    let (meeting, _) = populated(&fx, Handling::Copy);
    let list = fx.lib.root().join(cleanup::PENDING_FILE);
    fs::write(&list, b"damaged list").unwrap();

    let error = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &meeting.id).unwrap_err();
    assert_eq!(error.code(), "schema");
    assert!(fx.lib.meeting_exists(&meeting.id).unwrap());
    assert_eq!(fs::read(&list).unwrap(), b"damaged list");
}

/// Queued, failed and stale-held jobs of the meeting go with it (their
/// folders, whole): nothing is left to claim and republish it. Another
/// meeting's job stays.
#[test]
fn delete_removes_the_meetings_settled_and_queued_jobs_so_they_never_republish() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let queued = fx.enqueue(
        "enrich",
        m.id.as_str(),
        serde_json::json!({ "meeting_id": m.id }),
    );
    let failed = fx.enqueue(
        "reprocess",
        m.id.as_str(),
        serde_json::json!({ "meeting_id": m.id }),
    );
    let lease = fx.claim(&failed);
    lease.fail(&fx.lib, "synthetic failure").unwrap();
    lease.release(&fx.lib).unwrap();
    let other = fx.enqueue(
        "enrich",
        "m-000777",
        serde_json::json!({ "meeting_id": "m-000777" }),
    );
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert_eq!(report.jobs_cancelled, 2);
    let q = fx.queue();
    for id in [&queued, &failed] {
        assert!(matches!(q.get(id), Err(Error::NotFound(_))), "{id} left");
    }
    assert!(q.get(&other).is_ok());
}

/// A provisional recording (its journal stopped, not saved yet) is in use:
/// its deletion is pending on the journal, and nothing changes.
#[test]
fn an_unsaved_recording_keeps_its_deletion_pending_on_the_journal() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Provisional);
    fx.save(&m);
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    let pending = plan.pending.expect("pending");
    assert_eq!(pending.items.len(), 1, "{pending:?}");
    assert_eq!(pending.items[0].path, journal);
    assert_eq!(pending.items[0].reason, Doubt::RecordingInUse);
    assert!(journal.exists() && fx.lib.meeting_exists(&m.id).unwrap());
}

/// A saved recording whose journal remained (stopped): the journal goes
/// with the meeting, and so does the final job's folder.
#[test]
fn deleting_a_saved_recording_removes_its_leftover_journal() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    cleanup::write_journal_metadata(&journal.join(cleanup::VISUAL_CONTEXT), &["BUG-42"]).unwrap();
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let final_job = fx.enqueue(
        "record-final",
        SESSION,
        serde_json::json!({ "session_id": SESSION, "journal_dir": journal }),
    );
    fx.adopt(SESSION, &m.id);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!journal.exists());
    assert!(!has_discard_intent(&fx.journal_root(), SESSION));
    assert!(fx.queue().get(&final_job).is_err());
}

#[test]
fn af_core_interrupted_first_save_can_be_deleted() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.wav");
    let dir = fx.lib.write(|tx| tx.create_meeting_dir(&m)).unwrap();
    let error = fx
        .lib
        .write(|tx| {
            crate::library::FAIL_AFTER_MEETING_JSON.set(true);
            tx.save_meeting(&m)
        })
        .unwrap_err();
    assert!(error.to_string().contains("failpoint"));
    let canonical = dir.join(crate::paths::MEETING_JSON);
    assert!(canonical.is_file());

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!canonical.exists());
}

#[test]
fn af_core_delete_blocks_on_an_unlisted_canonical_record() {
    let fx = Fx::new();
    let (m, person) = populated(&fx, Handling::Copy);
    let canonical = fx
        .lib
        .meeting_dir(&m.id)
        .unwrap()
        .join(crate::paths::MEETING_JSON);
    let store = ledger::Store::library(fx.lib.root());
    store
        .update(&Owner::Meeting(m.id.clone()), |ledger| {
            ledger
                .entries
                .retain(|entry| store.resolve(entry) != canonical);
        })
        .unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    assert!(
        report
            .pending
            .unwrap()
            .items
            .iter()
            .any(|item| item.reason == Doubt::RestoreLedger)
    );
    assert!(canonical.is_file());
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        4
    );
    assert!(
        canonical
            .with_file_name(m.recording.unwrap().path)
            .is_file()
    );
}

#[test]
fn r66_saved_journal_preserves_foreign_marker_and_proof() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let path = dir.join(".broscribe-saved.json");
    let proof = cleanup::journal_proof_path(&path);
    let prior = br#"{"restored":true}"#;
    fs::write(&path, prior).unwrap();
    fs::write(&proof, prior).unwrap();
    let outcome = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &dir, SESSION, None))
        .unwrap();
    assert!(outcome.iter().any(|item| item.path == path), "{outcome:?}");
    assert!(outcome.iter().any(|item| item.path == proof), "{outcome:?}");
    assert_eq!(fs::read(&path).unwrap().as_slice(), prior);
    assert_eq!(fs::read(&proof).unwrap().as_slice(), prior);
    assert!(retained_journal_is_finished(&dir).unwrap());

    // An existing verified marker for this capture is reused without conflict.
    let dir2 = fx.journal("s-20261116-100500-efgh");
    let unlisted = dir2.join("mic/000099.f32");
    fs::write(&unlisted, b"kept").unwrap();
    let first = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &dir2, "s-20261116-100500-efgh", None))
        .unwrap();
    assert_eq!(first.len(), 1);
    let second = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &dir2, "s-20261116-100500-efgh", None))
        .unwrap();
    assert_eq!(second, first);
    assert!(retained_journal_is_finished(&dir2).unwrap());
}

/// A51-6: with the marker name taken by another file, a session ledger that
/// cannot record completion (damaged, or awaiting its repair) fails the save
/// instead of reporting success; the other file stays untouched.
#[test]
fn r78_unrecordable_ledger_fallback_fails_the_save() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let path = dir.join(SAVED_JOURNAL);
    let prior = br#"{"restored":true}"#;
    fs::write(&path, prior).unwrap();
    let store = ledger::Store::journal(&fx.journal_root(), fx.lib.root());
    let file = store.file(&ledger::Owner::Session(SESSION.into()));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"{ damaged").unwrap();
    let save = || {
        fx.lib
            .write(|tx| finish_saved_journal(tx, &dir, SESSION, None))
            .unwrap_err()
    };
    let err = save();
    assert_eq!(err.code(), "recording_save_unverified");
    assert_eq!(
        crate::activity::final_save_recovery(Some(&err.to_string())),
        Some((
            crate::activity::FINAL_SAVE_KEPT_CAPTURE,
            crate::activity::FINAL_SAVE_UNRECORDED
        ))
    );
    assert!(!retained_journal_is_finished(&dir).unwrap());

    fs::remove_file(&file).unwrap();
    ledger::require_repair(&file).unwrap();
    assert_eq!(save().code(), "recording_save_unverified");
    assert!(!retained_journal_is_finished(&dir).unwrap());
    assert_eq!(fs::read(&path).unwrap().as_slice(), prior);
}

/// A51-7: the Windows uninstall helper reads this exact ledger to accept a
/// saved capture whose marker name was taken; pin what the fallback writes.
#[test]
fn r78_saved_capture_ledger_matches_the_windows_helper_fixture() {
    let fx = Fx::new();
    let store = ledger::Store::journal(&fx.journal_root(), fx.lib.root());
    let session = "s-20261206-100000-abcd";
    let owner = ledger::Owner::Session(session.into());
    let mark = Mark::Capture {
        session: session.into(),
        started_at: "2026-12-06T10:00:00Z".into(),
        library: None,
    };
    record_saved_capture_in_ledger(&store, &owner, &mark).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../broscribe-platform-windows/tests/fixtures/saved-capture-ledger.json");
    assert_eq!(
        String::from_utf8(fs::read(store.file(&owner)).unwrap()).unwrap(),
        fs::read_to_string(fixture).unwrap()
    );
}

/// A42-4 / Neon: post-save cleanup of an owned journal never removes another
/// capture's saved marker, even though it matches its own proof.
#[test]
fn r67_post_save_cleanup_keeps_foreign_marker_and_proof() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let path = dir.join(SAVED_JOURNAL);
    let proof = cleanup::journal_proof_path(&path);
    let foreign = Mark::Capture {
        session: "another-session".into(),
        started_at: "2026-12-06T10:00:00Z".into(),
        library: None,
    };
    cleanup::write_journal_metadata(&path, &foreign).unwrap();
    let before = (fs::read(&path).unwrap(), fs::read(&proof).unwrap());
    assert!(owned_journal_file(&dir, SAVED_JOURNAL).unwrap().is_none());
    let left = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &dir, SESSION, None))
        .unwrap();
    assert!(left.iter().any(|item| item.path == path), "{left:?}");
    assert!(left.iter().any(|item| item.path == proof), "{left:?}");
    assert_eq!(
        (fs::read(&path).unwrap(), fs::read(&proof).unwrap()),
        before
    );
    assert!(retained_journal_is_finished(&dir).unwrap());
}

/// Fable: a save interrupted between this capture's marker and its proof
/// completes the proof on retry instead of reporting its own marker.
#[test]
fn r67_interrupted_saved_marker_gets_its_proof_on_retry() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    fs::write(dir.join("mic/000099.f32"), b"kept").unwrap();
    let path = dir.join(SAVED_JOURNAL);
    let mark = ledger::capture_mark(&dir).unwrap();
    fs::write(&path, fsutil::json_bytes(&path, &mark).unwrap()).unwrap();
    let left = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &dir, SESSION, None))
        .unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].path, dir);
    assert!(owned_journal_file(&dir, SAVED_JOURNAL).unwrap().is_some());

    // Other bytes without a proof are never adopted.
    let other = fx.journal("s-20261116-100500-efgh");
    fs::write(other.join("mic/000099.f32"), b"kept").unwrap();
    let path = other.join(SAVED_JOURNAL);
    fs::write(&path, b"{}").unwrap();
    let left = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &other, "s-20261116-100500-efgh", None))
        .unwrap();
    assert!(left.iter().any(|item| item.path == path), "{left:?}");
    assert!(!cleanup::journal_proof_path(&path).exists());
}

/// A50-4: a saved marker naming this capture proves nothing without its
/// matching proof (a partial restore); only the owned marker counts.
#[test]
fn r77_saved_marker_without_its_proof_is_not_completion() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let path = dir.join(SAVED_JOURNAL);
    let mark = ledger::capture_mark(&dir).unwrap();
    fs::write(&path, fsutil::json_bytes(&path, &mark).unwrap()).unwrap();
    assert!(!retained_journal_is_finished(&dir).unwrap());
    fs::remove_file(&path).unwrap();
    cleanup::write_journal_metadata(&path, &mark).unwrap();
    assert!(retained_journal_is_finished(&dir).unwrap());
}

/// Restoring a provisional meeting's non-user title removes the session's
/// title only when it is the one BroScribe wrote.
#[test]
fn r67_title_restore_keeps_an_unproven_session_title() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Provisional);
    fx.reserve_recording(
        crate::queue::RECORD_PROVISIONAL_KIND,
        &format!("{SESSION}@mic0"),
        &journal,
        &m.id,
    );
    fx.save(&m);
    set_meeting_title(&fx.lib, &fx.journal_root(), &m.id, "Provisional rename").unwrap();
    let title = journal.join(SESSION_TITLE);
    let restored = br#"{"title":"Restored","set_at":"2026-11-02T10:00:00Z"}"#;
    fs::write(&title, restored).unwrap();
    let cleared = MeetingTitle {
        text: None,
        source: None,
        set_at: None,
    };
    let restore =
        || restore_meeting_title_checked(&fx.lib, &fx.journal_root(), &m.id, &cleared, || Ok(()));
    assert_eq!(restore().unwrap_err().code(), "already_exists");
    assert_eq!(fs::read(&title).unwrap(), restored);

    fs::remove_file(&title).unwrap();
    fs::remove_file(cleanup::journal_proof_path(&title)).unwrap();
    set_meeting_title(&fx.lib, &fx.journal_root(), &m.id, "Provisional rename").unwrap();
    restore().unwrap();
    assert!(!title.exists() && !cleanup::journal_proof_path(&title).exists());
}

#[test]
fn r66_journal_metadata_writer_preserves_unlisted_and_changed_files() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let title = dir.join(SESSION_TITLE);
    let proof = cleanup::journal_proof_path(&title);
    let prior = br#"{"restored":"title"}"#;
    fs::write(&title, prior).unwrap();
    assert!(cleanup::write_journal_metadata(&title, &serde_json::json!({"title": "New"})).is_err());
    assert_eq!(fs::read(&title).unwrap().as_slice(), prior);
    assert!(!proof.exists());

    fs::remove_file(&title).unwrap();
    fs::write(&proof, prior).unwrap();
    assert!(cleanup::write_journal_metadata(&title, &serde_json::json!({"title": "New"})).is_err());
    assert!(!title.exists());
    assert_eq!(fs::read(&proof).unwrap().as_slice(), prior);
}

#[test]
fn r65_post_save_cleanup_preserves_a_restored_closed_chunk() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let chunk = journal.join("mic/000000.f32");
    let original = fx.tmp.path().join("original.f32");
    fs::rename(&chunk, &original).unwrap();
    fs::copy(&original, &chunk).unwrap();
    let identity = |path| cleanup::file_identity(&fs::File::open(path).unwrap()).unwrap();
    assert_ne!(identity(&original), identity(&chunk));
    let result = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &journal, SESSION, None))
        .unwrap();
    assert_eq!(fs::read(&chunk).unwrap(), [0u8; 16]);
    assert_eq!(
        result,
        vec![cleanup::LeftItem {
            path: journal.clone(),
            reason: cleanup::Left::Changed,
        }]
    );
    assert!(retained_journal_is_finished(&journal).unwrap());
}

#[cfg(unix)]
#[test]
fn af_core_delete_keeps_the_manifest_until_system_audio_is_unlinked() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let system = journal.join("system");
    fs::create_dir(&system).unwrap();
    let chunk = system.join("000000.f32");
    fs::write(&chunk, [0u8; 16]).unwrap();
    let file_id = cleanup::file_identity(&fs::File::open(&chunk).unwrap()).unwrap();
    let manifest = journal.join(SESSION_MANIFEST);
    let mut raw: serde_json::Value = fsutil::read_json(&manifest).unwrap();
    raw["system"] = serde_json::json!({
        "chunks": [{"seq": 0, "owned": true, "mark": ledger::file_mark(&chunk).unwrap(), "file_id": file_id}],
    });
    fsutil::write_json_atomic(&manifest, &raw).unwrap();
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);

    set_mode(&system, 0o500);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id);
    set_mode(&system, 0o700);
    let report = report.unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending);
    assert!(report.pending.unwrap().capture_files.is_some());
    assert!(manifest.is_file() && chunk.is_file());
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!journal.exists());
}

#[test]
fn af_core_delete_blocks_on_an_unsupported_journal_version() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let manifest = journal.join(SESSION_MANIFEST);
    let mut raw: serde_json::Value = fsutil::read_json(&manifest).unwrap();
    raw["version"] = 999.into();
    fsutil::write_json_atomic(&manifest, &raw).unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    assert!(manifest.is_file() && journal.join("mic/000000.f32").is_file());
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
}

#[test]
fn r33_delete_keeps_a_same_id_journal_owned_by_another_library() {
    let fx = Fx::new();
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let other = Library::open(fx.tmp.path().join("other-library")).unwrap();
    let journal = fx.journal(SESSION);
    fs::write(
        journal.join(SESSION_MANIFEST),
        serde_json::json!({
            "version": SESSION_MANIFEST_VERSION, "session_id": SESSION, "state": "stopped", "owner_pid": 4242,
            "started_at": m.started_at,
            "meta": { "library_root": other.root().canonicalize().unwrap() },
        })
        .to_string(),
    )
    .unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(journal.join("mic/000000.f32").is_file());
}

#[test]
fn r33_owner_discard_retry_keeps_a_peers_reserved_meeting_and_job() {
    let fx = Fx::new();
    let own = fx.journal(SESSION);
    let peer = fx.tmp.path().join("peer/journal").join(SESSION);
    let started: DateTime<FixedOffset> = at("2026-11-03T10:00:00Z");
    fs::create_dir_all(&peer).unwrap();
    let chunk = own.join("mic/000000.f32");
    let own_mark = ledger::file_mark(&chunk).unwrap();
    let file_id = cleanup::file_identity(&fs::File::open(&chunk).unwrap()).unwrap();
    for (dir, started, mic) in [
        (
            &own,
            at("2026-11-02T10:00:00Z"),
            serde_json::json!({ "chunks": [{ "seq": 0, "owned": true, "mark": own_mark, "file_id": file_id }] }),
        ),
        (&peer, started, serde_json::json!({ "chunks": [] })),
    ] {
        fs::write(
            dir.join(SESSION_MANIFEST),
            serde_json::json!({
                "version": SESSION_MANIFEST_VERSION, "session_id": SESSION, "state": "stopped", "owner_pid": 4242,
                "started_at": started, "meta": { "library_root": fx.lib.root().canonicalize().unwrap() },
                "mic": mic,
            })
            .to_string(),
        )
        .unwrap();
    }
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let report = discard_session(
        &fx.lib,
        &fx.probe,
        &fx.opts(),
        SESSION,
        CaptureOwnership::Agent { live: true },
    )
    .unwrap();
    assert!(report.pending.is_some());

    let mut m = recording("m-000001", ProcessingStatus::Provisional);
    m.started_at = started;
    fx.save_unlinked(&m);
    let job = fx.reserve_recording("record-final", SESSION, &peer, &m.id);

    // Ledgers: the peer's job reads the peer's journal, and nothing links
    // the peer's provisional meeting to this profile's session. The discard
    // takes this profile's journal only.
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert!(fx.queue().get(&job).is_ok());
    assert!(!own.exists() && peer.is_dir());
    assert!(report.complete, "{report:?}");
}

/// The rule, table-driven: for every kind of item a meeting deletion may
/// have to take and every way it can be unproven, the deletion is pending
/// — nothing removed, nothing recorded — with one entry naming each item
/// with its reason and the one instruction, and one Activity row with Try
/// again. Following the instruction lets the same operation finish
/// (R20A-10's missing session ID included).
#[test]
#[cfg(unix)]
fn every_unproven_item_keeps_a_deletion_pending_until_the_instruction_is_followed() {
    use std::os::unix::fs::PermissionsExt;
    type Setup = fn(&Fx, &Meeting) -> (PathBuf, Doubt, Option<LeaseHandle>);
    let cases: Vec<(&str, Setup)> = vec![
        ("playback cache folder unreadable", |fx, m| {
            let dir = fx.cache().join(PLAYBACK_CACHE_DIR);
            set_mode(&dir, 0o000);
            (populated_playback(&fx.cache(), m), Doubt::Unreadable, None)
        }),
        ("staged copy held by a live job", |fx, m| {
            let (job, _) = finished_import(fx, SHA);
            fx.list_meeting(&m.id, &fx.queue().job_dir(&job), ledger::Kind::Job);
            let input = serde_json::json!({ "sha256": SHA });
            let q = fx.queue();
            fx.lib
                .write(|tx| q.restart_finished(tx, "import", SHA, input))
                .unwrap();
            let lease = fx.claim(&job);
            (fx.queue().job_dir(&job), Doubt::InUse, Some(lease))
        }),
        ("only copy of a moved original", |fx, m| {
            (fx.damaged_move_journal(&m.id), Doubt::OnlyCopy, None)
        }),
        ("the meeting's ledger damaged", |fx, m| {
            let file =
                ledger::Store::library(fx.lib.root()).file(&ledger::Owner::Meeting(m.id.clone()));
            let saved = fs::read(&file).unwrap();
            fs::write(&file, b"{ torn").unwrap();
            // Following the instruction is restoring it.
            fs::write(file.with_extension("bak"), saved).unwrap();
            (file, Doubt::RestoreLedger, None)
        }),
        ("the meeting's cache ledger damaged", |fx, m| {
            let store = ledger::Store::cache(&fx.cache(), fx.lib.root());
            let file = store.file(&Owner::Meeting(m.id.clone()));
            fs::rename(&file, file.with_extension("bak")).unwrap();
            fs::write(&file, b"{ torn").unwrap();
            (file, Doubt::RestoreLedger, None)
        }),
    ];
    for (name, setup) in cases {
        let fx = Fx::new();
        let (m, person) = populated(&fx, Handling::Copy);
        let dir = fx.dir(&m.id);
        let (path, reason, lease) = setup(&fx, &m);
        let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        // Restore access so the test can look and clean up.
        let playback = fx.cache().join(PLAYBACK_CACHE_DIR);
        if playback.exists() {
            fs::set_permissions(&playback, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!(
            report.state,
            DeleteState::CleanupPending,
            "{name}: {report:?}"
        );
        let pending = report.pending.clone().expect(name);
        assert_eq!(
            plan.pending.as_ref().map(|p| &p.items),
            Some(&pending.items),
            "{name}"
        );
        assert!(
            pending
                .items
                .iter()
                .any(|i| i.path == path && i.reason == reason),
            "{name}: {pending:#?}"
        );
        assert_eq!(pending.wait_message().is_some(), lease.is_some(), "{name}");
        assert_eq!(report.cleanup_failures, [pending.summary()], "{name}");
        assert!(
            !pending.summary().contains('/'),
            "{name}: no paths in words"
        );
        // Nothing removed, nothing recorded.
        assert!(dir.join("audio.m4a").exists(), "{name}");
        assert!(
            fx.cache()
                .join(PLAYBACK_CACHE_DIR)
                .join("other.wav")
                .exists(),
            "{name}"
        );
        assert_eq!(
            fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
            4,
            "{name}"
        );
        assert!(fx.queue().get(&learning::job_id(MODEL)).is_err(), "{name}");
        let target = Target::Meeting(m.id.clone());
        assert_eq!(entry(&fx, &target).as_ref(), Some(&pending), "{name}");
        assert!(
            meeting_deleted(&fx.lib, &m.id),
            "{name}: its ID stays reserved"
        );
        // One Activity row, with Try again.
        let rows = crate::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        let row: Vec<_> = rows
            .items
            .iter()
            .filter(|i| i.id == format!("cleanup-{}", target.key()))
            .collect();
        assert_eq!(row.len(), 1, "{name}");
        let advice = match reason {
            Doubt::RestoreLedger if path.starts_with(fx.cache()) => cleanup::MEETING_LEDGER_ADVICE,
            Doubt::RestoreLedger => cleanup::LEGACY_MEETING_LEDGER_ADVICE,
            Doubt::InUse => "Try again when it finishes.",
            _ => cleanup::ADVICE,
        };
        assert_eq!(pending.advice, advice, "{name}");
        assert!(row[0].progress.words.contains(advice), "{name}");
        assert!(
            row[0]
                .actions
                .iter()
                .any(|a| a.verb == crate::activity::ActivityVerb::Retry),
            "{name}"
        );
        // Follow the one instruction, then Try again.
        if let Some(lease) = lease {
            lease.release(&fx.lib).unwrap();
        } else if path.with_extension("bak").exists() {
            fs::rename(path.with_extension("bak"), &path).unwrap();
        } else {
            follow_the_instruction(&fx, &pending);
        }
        let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_eq!(report.state, DeleteState::Deleted, "{name}: {report:?}");
        assert!(entry(&fx, &target).is_none(), "{name}");
        assert!(!meeting_deleted(&fx.lib, &m.id), "{name}");
        assert!(!dir.exists(), "{name}");
    }
}

/// An unlink that fails after the commit started stops it: what remains is
/// pending (never `deleted`), the record changes only once everything is
/// gone, and Try again finishes it.
#[test]
#[cfg(unix)]
fn an_unlink_failure_mid_commit_is_pending_not_deleted() {
    let fx = Fx::new();
    let (m, person) = populated(&fx, Handling::Copy);
    let (job, audio) = finished_import(&fx, SHA);
    fx.list_meeting(&m.id, &fx.queue().job_dir(&job), ledger::Kind::Job);
    let cache = fx.cache().join(PLAYBACK_CACHE_DIR);
    // The cache can be listed, not written: its copy cannot be unlinked.
    set_mode(&cache, 0o500);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    set_mode(&cache, 0o700);
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    let pending = report.pending.unwrap();
    let playback = populated_playback(&fx.cache(), &m);
    assert!(
        pending
            .items
            .iter()
            .any(|i| i.path == playback && i.reason == Doubt::NotRemoved),
        "{pending:#?}"
    );
    // Stopped there: the rest is listed as waiting, nothing recorded yet.
    assert!(pending.items.iter().any(|i| i.reason == Doubt::Waiting));
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert!(audio.exists() || fx.queue().get(&job).is_err());
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        4
    );
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!audio.exists());
    assert!(!playback.exists());
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        2
    );
}

/// A record change that fails after every file went (a SQLite trigger
/// aborts the vector prune): pending on the record, never `deleted`; Try
/// again makes the record change by ID once the cause is gone.
#[test]
fn a_failed_record_change_is_pending_and_finished_by_try_again() {
    use crate::index::vectors::VectorCache;
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    drop(VectorCache::open(fx.lib.root()).unwrap());
    let conn = rusqlite::Connection::open(VectorCache::path(fx.lib.root())).unwrap();
    conn.execute_batch(
        "INSERT INTO vectors(model, text_sha256, dim, vector)
             VALUES ('test-text', 'unreferenced', 1, x'0000803f');
         CREATE TRIGGER refuse_prune BEFORE DELETE ON vectors
             BEGIN SELECT RAISE(ABORT, 'synthetic prune failure'); END;",
    )
    .unwrap();
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    let pending = report.pending.unwrap();
    assert_eq!(pending.items.len(), 1, "{pending:#?}");
    assert_eq!(pending.items[0].reason, Doubt::NotUpdated);
    // Its ID is not handed out again meanwhile.
    assert!(deletion_pending(&fx.lib, &m.id).unwrap());
    conn.execute_batch("DROP TRIGGER refuse_prune;").unwrap();
    drop(conn);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!meeting_deleted(&fx.lib, &m.id));
    assert!(fx.search("Synthetic").is_empty());
    assert_eq!(
        VectorCache::open(fx.lib.root())
            .unwrap()
            .count(None)
            .unwrap(),
        0
    );
}

/// A claim waits for the fence while a deletion plans and commits: the job
/// the plan proved settled can only be claimed after its folder is gone
/// (then there is nothing to claim).
#[test]
fn a_claim_during_a_deletion_waits_for_its_commit() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let job = fx.enqueue(
        "enrich",
        m.id.as_str(),
        serde_json::json!({ "meeting_id": m.id }),
    );
    let root = fx.lib.root().to_owned();
    let (started, wait) = std::sync::mpsc::channel();
    let report = std::thread::scope(|scope| {
        let report = cleanup::fenced(&root, || {
            let claimer = scope.spawn(|| {
                started.send(()).unwrap();
                fx.queue().claim(&fx.lib, &job, &fx.probe)
            });
            wait.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!claimer.is_finished(), "the claim waits for the fence");
            let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id);
            Ok((report, claimer))
        })
        .unwrap();
        let (report, claimer) = report;
        let claimed = claimer.join().unwrap();
        assert!(
            !matches!(claimed, Ok(Some(_))),
            "the deleted meeting's job cannot be claimed after the commit"
        );
        report
    })
    .unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
}

/// A legacy marker becomes a pending request, with no unlink at discovery.
#[test]
fn a_legacy_marker_waits_for_the_same_manual_removal_as_other_requests() {
    for staged in [false, true] {
        let fx = Fx::new();
        let (m, _) = populated(&fx, Handling::Copy);
        let marker = serde_json::json!({
            "meeting_id": m.id, "title": "Synthetic planning",
            "recording_sha256": [SHA], "cache_dir": fx.cache(),
            "journal_root": fx.journal_root(), "created_at": "2026-11-02T10:00:00Z",
        });
        fs::create_dir_all(fx.lib.root().join(DELETING_DIR)).unwrap();
        fs::write(
            marker_path(fx.lib.root(), &m.id),
            serde_json::to_vec(&marker).unwrap(),
        )
        .unwrap();
        if staged {
            fs::create_dir_all(fx.lib.root().join(DELETED_DIR)).unwrap();
            fs::rename(fx.dir(&m.id), staged_path(fx.lib.root(), &m.id)).unwrap();
        }
        assert!(meeting_deleted(&fx.lib, &m.id));
        register_legacy_removals(&fx.lib, &fx.probe, &fx.opts()).unwrap();
        let target = Target::Meeting(m.id.clone());
        let pending = entry(&fx, &target).unwrap();
        assert!(!pending.untouched);
        assert!(
            pending
                .items
                .iter()
                .any(|i| i.path == marker_path(fx.lib.root(), &m.id))
        );
        assert_eq!(staged_path(fx.lib.root(), &m.id).exists(), staged);
        register_legacy_removals(&fx.lib, &fx.probe, &fx.opts()).unwrap();
        assert_eq!(entry(&fx, &target), Some(pending.clone()));
        follow_the_instruction(&fx, &pending);
        let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_eq!(report.state, DeleteState::Deleted);
        assert!(!fx.lib.meeting_exists(&m.id).unwrap());
        assert!(fx.search("Synthetic").is_empty());
        assert!(!meeting_deleted(&fx.lib, &m.id));
    }
}

/// A pending entry holds what the person needs (the target, the meeting's
/// title, the items and their reasons, the instruction), never people's
/// names.
#[test]
fn a_pending_entry_holds_the_target_title_and_items_only() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    fx.damaged_move_journal(&m.id);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending);
    let text = fs::read_to_string(fx.lib.root().join(cleanup::PENDING_FILE)).unwrap();
    assert!(!text.contains("Ana Example"), "{text}");
    assert!(text.contains("Synthetic planning"), "{text}");
    assert!(text.contains(cleanup::ADVICE), "{text}");
    let entry = report.pending.unwrap();
    assert_eq!(entry.title.as_deref(), Some("Synthetic planning"));
    assert_eq!(entry.target, Target::Meeting(m.id.clone()));
}

/// Rechecking an unchanged plan leaves its pending entry and receipt intact.
#[test]
fn an_unchanged_pending_entry_is_not_rewritten() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    fx.damaged_move_journal(&m.id);
    let first = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    let file = fx.lib.root().join(cleanup::PENDING_FILE);
    let written = fs::read(&file).unwrap();
    let second = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(fs::read(&file).unwrap(), written);
    let (a, b) = (first.pending.unwrap(), second.pending.unwrap());
    assert_eq!(a.retry_token(), b.retry_token());
}

// ---- discard: the same removal ----

/// The running agent, which no longer captures or stops the session.
const AGENT_IDLE: CaptureOwnership = CaptureOwnership::Agent { live: false };

fn discard_with_learned_samples(fx: &Fx) -> (PathBuf, PathBuf, PersonId) {
    let journal = fx.journal(SESSION);
    let job = fx.enqueue(
        "record-final",
        SESSION,
        serde_json::json!({ "session_id": SESSION, "journal_dir": journal }),
    );
    let reservation = fx.queue().job_dir(&job).join(RECORD_MEETING_ID_FILE);
    fs::write(&reservation, "m-000001\n").unwrap();
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let mut meeting = recording("m-000001", ProcessingStatus::Provisional);
    meeting.started_at = at("2026-11-16T10:00:00Z");
    fx.save(&meeting);
    let dir = fx.dir(&meeting.id);
    fs::write(dir.join("audio.m4a"), b"aac!").unwrap();
    fx.list_meeting(&meeting.id, &dir.join("audio.m4a"), ledger::Kind::Recording);
    let pid = PersonId::parse("p-a1a1a1").unwrap();
    fx.person(
        "p-a1a1a1",
        "Ana Example",
        vec![
            print(&pid, VoiceprintKind::Confirmation, Some("m-000001"), 1),
            print(&pid, VoiceprintKind::Confirmation, Some("m-000001"), 2),
        ],
    );
    (dir, reservation, pid)
}

#[test]
#[cfg(unix)]
fn r22_discard_keeps_the_reservation_until_unpublished_audio_is_removed() {
    let fx = Fx::new();
    let (_, reservation, audio) = unpublished_attempt(&fx);
    let mut meeting = recording("m-000001", ProcessingStatus::Provisional);
    meeting.started_at = at("2026-11-16T10:00:00Z");
    fx.save_unlinked(&meeting);
    let output = audio.parent().unwrap();
    set_mode(output, 0o500);
    let first = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE);
    set_mode(output, 0o700);

    let pending = first.unwrap().pending.unwrap();
    assert!(
        pending
            .items
            .iter()
            .any(|i| i.path == audio && i.reason == Doubt::NotRemoved)
    );
    // The ledgers that name what is left are kept until it is gone.
    let ledger = ledger::Store::library(fx.lib.root());
    assert!(
        audio.is_file()
            && ledger
                .file(&ledger::Owner::Meeting(mid("m-00abcd")))
                .is_file()
    );
    assert!(has_discard_intent(&fx.journal_root(), SESSION));
    let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(retry.complete, "{retry:?}");
    assert!(!audio.exists() && !reservation.exists());
}

#[test]
fn r22_discard_inspects_voiceprints_before_removing_a_provisional_meeting() {
    let fx = Fx::new();
    let (dir, reservation, pid) = discard_with_learned_samples(&fx);
    let journal = fx.journal_root().join(SESSION);
    let store = fx.lib.person_dir(&pid).join(crate::paths::VOICEPRINTS_JSON);
    let valid = fs::read(&store).unwrap();
    fs::write(&store, b"not voiceprints").unwrap();
    let hits = fx.search("Synthetic");
    assert!(!hits.is_empty());

    let first = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    let pending = first.pending.unwrap();
    assert!(dir.join("audio.m4a").is_file() && journal.is_dir() && reservation.is_file());
    assert_eq!(pending.advice, cleanup::ADVICE);
    assert_eq!(fx.search("Synthetic"), hits);
    fs::write(&store, valid).unwrap();
    let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(retry.complete, "{retry:?}");
    assert!(!dir.exists() && !journal.exists());
    assert!(fx.lib.load_voiceprints(&pid).unwrap().embeddings.is_empty());
    assert!(fx.search("Synthetic").is_empty());
}

#[test]
#[cfg(unix)]
fn r22_discard_retries_a_failed_voiceprint_write_with_its_evidence_intact() {
    let fx = Fx::new();
    let (dir, _, pid) = discard_with_learned_samples(&fx);
    let person = fx.lib.person_dir(&pid);
    set_mode(&person, 0o500);
    let first = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE);
    set_mode(&person, 0o700);

    let pending = first.unwrap().pending.unwrap();
    assert!(pending.items.iter().any(|i| i.reason == Doubt::NotUpdated));
    assert!(dir.join(crate::paths::MEETING_JSON).is_file());
    let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(retry.complete, "{retry:?}");
    assert!(fx.lib.load_voiceprints(&pid).unwrap().embeddings.is_empty());
    assert!(fx.search("Synthetic").is_empty());
}

#[test]
fn r22_damaged_legacy_marker_keeps_its_staged_meeting_pending() {
    for maintenance in [false, true] {
        let fx = Fx::new();
        let (meeting, _) = populated(&fx, Handling::Copy);
        let target = Target::Meeting(meeting.id.clone());
        let root = fx.lib.root();
        let marker = marker_path(root, &meeting.id);
        let staged = staged_path(root, &meeting.id);
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::create_dir_all(staged.parent().unwrap()).unwrap();
        fs::write(&marker, b"not a marker").unwrap();
        fs::rename(fx.dir(&meeting.id), &staged).unwrap();

        if maintenance {
            register_legacy_removals(&fx.lib, &fx.probe, &fx.opts()).unwrap();
        } else {
            let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &meeting.id).unwrap();
            assert_eq!(report.state, DeleteState::CleanupPending);
        }
        let pending = entry(&fx, &target).expect("damaged marker is pending");
        assert!(pending.advice.starts_with("Restore"));
        assert!(
            pending
                .items
                .iter()
                .any(|i| { i.path == marker && i.reason == Doubt::RestoreRemovalRecord })
        );

        fs::rename(&marker, fx.tmp.path().join("kept-marker.json")).unwrap();
        let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &meeting.id).unwrap();
        assert_eq!(retry.state, DeleteState::CleanupPending);
        let pending = retry.pending.unwrap();
        assert!(pending.items.iter().any(|i| i.path == staged));
        assert!(staged.join("audio.m4a").is_file());

        fs::write(&marker, serde_json::json!({
            "meeting_id": meeting.id, "journal_root": fx.journal_root(), "created_at": schema::now(),
        }).to_string()).unwrap();
        let pending = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &meeting.id)
            .unwrap()
            .pending
            .unwrap();
        follow_the_instruction(&fx, &pending);
        let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &meeting.id).unwrap();
        assert_eq!(retry.state, DeleteState::Deleted);
        assert!(entry(&fx, &target).is_none());
    }
}

/// A provisional job still running for the session is in use: the discard
/// is pending (nothing removed, the intent still fencing publication).
/// Once its process is gone, the discard removes everything.
#[test]
fn discard_after_process_now_waits_for_a_running_job_then_removes_everything() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    cleanup::write_journal_metadata(&journal.join("captions.jsonl"), &serde_json::json!({}))
        .unwrap();
    let visual = journal.join(cleanup::VISUAL_CONTEXT);
    cleanup::write_journal_metadata(&visual, &["BUG-42"]).unwrap();
    assert!(
        owned_journal_file(&journal, cleanup::VISUAL_CONTEXT)
            .unwrap()
            .is_none()
    );
    let m = recording("m-000001", ProcessingStatus::Provisional);
    fx.save(&m);
    fs::write(fx.dir(&m.id).join("audio.m4a"), b"aac!").unwrap();
    fx.list_meeting(
        &m.id,
        &fx.dir(&m.id).join("audio.m4a"),
        ledger::Kind::Recording,
    );
    let provisional = fx.enqueue(
        "record-provisional",
        &format!("{SESSION}@1"),
        serde_json::json!({ "session_id": SESSION, "journal_dir": journal }),
    );
    let running = fx.claim(&provisional);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(!report.complete, "{report:?}");
    let pending = report.pending.expect("pending");
    assert!(pending.items.iter().any(|i| i.reason == Doubt::InUse));
    assert!(has_discard_intent(&fx.journal_root(), SESSION));
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert!(journal.exists());
    assert!(publication_blocked(fx.lib.root(), &journal, SESSION));
    assert!(visual.is_file() && cleanup::journal_proof_path(&visual).is_file());
    // Its commit is blocked by the intent; the job ends.
    running.fail(&fx.lib, "synthetic: discarded").unwrap();
    running.release(&fx.lib).unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert_eq!(report.meetings_deleted, 1);
    assert!(!has_discard_intent(&fx.journal_root(), SESSION));
    assert!(!fx.lib.meeting_exists(&m.id).unwrap());
    assert!(!journal.exists());
    assert!(fx.queue().get(&provisional).is_err());
    assert!(entry(&fx, &Target::Session(SESSION.into())).is_none());
    // Without the journal, publication stays blocked after the intent went.
    assert!(publication_blocked(fx.lib.root(), &journal, SESSION));
}

#[test]
fn visual_context_discard_resumes_between_text_and_proof_removal() {
    let mut fx = Fx::new();
    let data_dir = fx.data_dir();
    fx.lib = fx.lib.with_cleanup_profile(&data_dir);
    let dir = fx.journal(SESSION);
    let visual = dir.join(cleanup::VISUAL_CONTEXT);
    cleanup::write_journal_metadata(&visual, &["BUG-42"]).unwrap();
    let proof = cleanup::journal_proof_path(&visual);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let discard = || discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    crate::fsutil::fail_next_dir_sync_for(Some(SESSION));
    assert!(!discard().complete);
    assert!(!visual.exists());
    assert!(proof.is_file() && dir.join(SESSION_MANIFEST).is_file());
    assert!(discard().complete);
    assert!(!dir.exists());
}

#[test]
fn visual_context_proof_cannot_be_swapped_with_speaker_evidence() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let visual = dir.join(cleanup::VISUAL_CONTEXT);
    let roster = dir.join("roster.json");
    // Same bytes and capture. Only the intended use distinguishes the proofs.
    for path in [&visual, &roster] {
        cleanup::write_journal_metadata(path, &["synthetic"]).unwrap();
    }
    let visual_proof = cleanup::journal_proof_path(&visual);
    let roster_proof = cleanup::journal_proof_path(&roster);
    let original = fs::read(&visual_proof).unwrap();
    fs::copy(&roster_proof, &visual_proof).unwrap();
    fs::write(&roster_proof, original).unwrap();
    assert!(owned_journal_file(&dir, "roster.json").unwrap().is_none());
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(
        report.left_in_place.iter().any(|item| item.path == visual),
        "{report:?}"
    );
    for path in [visual, roster, visual_proof, roster_proof] {
        assert!(path.is_file(), "{path:?}");
    }
}

fn selected_text_doc(fx: &Fx, m: &Meeting, end: DateTime<FixedOffset>) -> serde_json::Value {
    serde_json::json!({
        "version": 1, "profile": fx.lib.job_profile().unwrap(),
        "session": SESSION, "started_at": m.started_at, "capture_ms": 60000, "expires_at": end,
        "excerpts": [{
            "id": 1, "revision": 2, "app": "example.slides", "area": "region",
            "method": "local_ocr", "kind": "ticket", "first_ms": 59820, "last_ms": 59990,
            "text": "BUG-42"
        }]
    })
}

#[test]
fn selected_visual_text_expiry_retires_an_adopted_approval_before_unlink() {
    use ledger::visual::{self, Outcome, SelectionPreview};

    let mut fx = Fx::new();
    let data = fx.data_dir();
    let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    fs::write(
        crate::config::Config::path(&data),
        "[visual_context]\nmeetings = true\n",
    )
    .unwrap();
    let dir = fx.journal_in(SESSION, "recording", 4242, JOURNAL_START);
    let source = dir.join(cleanup::VISUAL_CONTEXT);
    let proof = cleanup::journal_proof_path(&source);
    let m = recording("m-000001", ProcessingStatus::Done);
    let end = at("2099-12-01T10:00:00Z");
    let doc = selected_text_doc(&fx, &m, end);
    let preview = || {
        fx.lib
            .write(|tx| {
                SelectionPreview::prepare(
                    tx,
                    SESSION,
                    m.started_at,
                    60_000u64.try_into().unwrap(),
                    end,
                    serde_json::from_value(doc["excerpts"].clone()).unwrap(),
                )
            })
            .unwrap()
    };
    let pending = preview().unwrap();
    let approved = fx.lib.write(|tx| pending.confirm(tx)).unwrap().unwrap();
    let original = fs::read(&source).unwrap();
    fx.adopt(SESSION, &m.id);
    let expire = |now| {
        fx.lib
            .write(|tx| visual::expire_journal_text(tx, SESSION, now))
    };
    let before = end - chrono::TimeDelta::seconds(1);
    assert_eq!(expire(before).unwrap(), Outcome::NotDue);
    let mut changed = doc.clone();
    changed["excerpts"][0]["text"] = "BUG-99".into();
    let changed_mark =
        cleanup::write_journal_metadata_checked(&source, &changed, Some(&approved)).unwrap();
    assert!(matches!(
        expire(end).unwrap(),
        Outcome::Retained(cleanup::Left::Changed)
    ));
    assert!(source.exists() && proof.exists());
    cleanup::write_journal_metadata_checked(&source, &doc, Some(&changed_mark)).unwrap();
    assert_eq!(fs::read(&source).unwrap(), original);

    // A confirmed discard expects the exact file set, including these two.
    // Pending meeting deletion also takes precedence over scheduled expiry.
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    assert_eq!(expire(before).unwrap(), Outcome::NotDue);
    assert_eq!(
        expire(end).unwrap(),
        Outcome::Retained(cleanup::Left::Unreadable)
    );
    fs::remove_file(discard_intent_path(&fx.journal_root(), SESSION).unwrap()).unwrap();
    fs::remove_file(discard_fence_path(&fx.journal_root(), SESSION).unwrap()).unwrap();
    let marker = marker_path(fx.lib.root(), &m.id);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, b"{}").unwrap();
    assert_eq!(
        expire(end).unwrap(),
        Outcome::Retained(cleanup::Left::Unreadable)
    );
    fs::remove_file(marker).unwrap();
    assert_eq!(expire(before).unwrap(), Outcome::NotDue);
    assert!(source.exists() && proof.exists());

    // Fail the sync between text and proof. Replaying a lost unlink must
    // never bring the approval back, even if the deadline now looks future.
    fsutil::fail_next_dir_sync_for(Some(SESSION));
    assert!(expire(end).is_err());
    assert!(!source.exists() && proof.exists());
    let store = ledger::Store::journal(&fx.journal_root(), fx.lib.root());
    let records = store.read(&ledger::Owner::Meeting(m.id)).unwrap().unwrap();
    let entry = records
        .entries
        .iter()
        .find(|e| e.kind == ledger::Kind::Journal)
        .unwrap();
    assert_eq!(entry.visual_approval, None);
    assert_eq!(entry.visual_expired, Some(approved));
    let proof_bytes = fs::read(&proof).unwrap();
    assert_eq!(expire(before).unwrap(), Outcome::Absent);
    assert!(!proof.exists());
    // Replay the other crash outcome, where both files survived.
    fs::write(&proof, proof_bytes).unwrap();
    fs::write(&source, original).unwrap();
    assert!(matches!(expire(before).unwrap(), Outcome::Removed));
    assert!(!source.exists() && !proof.exists());
    assert!(preview().is_none());
    assert!(dir.join(SESSION_MANIFEST).is_file() && dir.join("mic/000000.f32").is_file());
}

#[test]
fn selected_visual_text_requires_the_exact_confirmed_preview_across_restart() {
    use crate::config::Config;
    use ledger::visual::{self, SelectionPreview};

    use Case::*;
    enum Case {
        NoConsent,
        Replaced,
        BeforePublish,
        AfterUnlink,
    }

    for case in [NoConsent, Replaced, BeforePublish, AfterUnlink] {
        let mut fx = Fx::new();
        let data = fx.data_dir();
        let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
        fx.lib = fx.lib.with_cleanup_profile(&data);
        let journal = fx.journal_in(SESSION, "recording", 4242, JOURNAL_START);
        let source = journal.join(cleanup::VISUAL_CONTEXT);
        let proof = cleanup::journal_proof_path(&source);
        let m = recording("m-000001", ProcessingStatus::Done);
        let end = at("2099-12-01T10:00:00Z");
        let mut doc = selected_text_doc(&fx, &m, end);
        let prepare = || {
            fx.lib
                .write(|tx| {
                    SelectionPreview::prepare(
                        tx,
                        SESSION,
                        m.started_at,
                        60_000u64.try_into().unwrap(),
                        end,
                        serde_json::from_value(doc["excerpts"].clone()).unwrap(),
                    )
                })
                .unwrap()
        };
        let config = Config::path(&data);
        let enabled = "[visual_context]\nmeetings = true\n";
        assert!(prepare().is_none());
        fs::write(&config, enabled).unwrap();
        let stale = prepare().unwrap();
        fs::write(
            &config,
            format!("{enabled}excluded_apps = ['example.slides']\n"),
        )
        .unwrap();
        assert!(prepare().is_none());
        assert!(fx.lib.write(|tx| stale.confirm(tx)).unwrap().is_none());
        fs::write(&config, enabled).unwrap();
        drop(prepare().unwrap());
        assert!(!source.exists() && !proof.exists());
        let pending = prepare().unwrap();
        assert_eq!(pending.excerpts()[0].text, "BUG-42");
        assert_eq!(pending.expires_at(), end);
        let late = prepare().unwrap();
        if matches!(case, BeforePublish) {
            // Provisional publication can precede the save decision.
            fx.adopt(SESSION, &m.id);
        }
        if !matches!(case, NoConsent) {
            let approved = fx.lib.write(|tx| pending.confirm(tx)).unwrap().unwrap();
            assert_eq!(approved, ledger::full_file_mark(&source).unwrap());
            assert!(prepare().is_none());
            if matches!(case, Replaced) {
                doc["excerpts"][0]["text"] = "BUG-99".into();
                cleanup::write_journal_metadata_checked(&source, &doc, Some(&approved)).unwrap();
            }
        }
        let manifest = journal.join(SESSION_MANIFEST);
        let mut stopped: serde_json::Value = fsutil::read_json(&manifest).unwrap();
        stopped["state"] = "stopped".into();
        fs::write(&manifest, stopped.to_string()).unwrap();
        assert!(fx.lib.write(|tx| late.confirm(tx)).unwrap().is_none());
        if matches!(case, NoConsent) {
            // Even a valid file and cleanup proof cannot substitute for consent.
            cleanup::write_journal_metadata_checked(&source, &doc, None).unwrap();
        }
        fx.save(&m);
        let dest = fx.dir(&m.id).join(cleanup::VISUAL_CONTEXT);
        let finish = |lib: &Library| {
            lib.write(|tx| finish_saved_journal(tx, &journal, SESSION, Some(&m.id)))
        };
        if matches!(case, BeforePublish) {
            // A retry without the profile cannot authorize removal either.
            let unbound = Library::open(fx.lib.root()).unwrap();
            assert!(finish(&unbound).is_err());
            assert!(source.is_file() && proof.is_file() && !dest.exists());
            // The reservation is visible, but publication did not happen.
            fsutil::fail_next_dir_sync_for(Some(ledger::LIBRARY_DIR));
            assert!(finish(&fx.lib).is_err());
            assert!(source.is_file() && proof.is_file() && !dest.exists());
        }
        let expected = matches!(case, AfterUnlink);
        if expected {
            // A refused preview can outlive the ledger repair. Wait until
            // the preview is rechecked without consuming the selection.
            let file = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(m.id.clone()));
            let saved = fs::read(&file).unwrap();
            fs::write(&file, b"{ torn").unwrap();
            let preview =
                remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(()))
                    .unwrap();
            assert!(preview.pending.unwrap().is_meeting_preview());
            fs::write(&file, saved).unwrap();
            assert!(finish(&fx.lib).is_err());
            assert!(source.is_file() && proof.is_file() && !dest.exists());
            recheck_delete_preview(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(())).unwrap();

            // Lose the result after unlink, without losing the approved copy.
            fsutil::fail_next_dir_sync_for(Some(SESSION));
            assert!(finish(&fx.lib).is_err());
            assert!(dest.is_file() && !source.exists());
        }
        let reopened = Library::open(fx.lib.root())
            .unwrap()
            .with_cleanup_profile(&data);
        if matches!(case, BeforePublish) {
            assert!(finish(&reopened).is_err());
            assert!(source.is_file() && proof.is_file() && !dest.exists());
            continue;
        }
        assert!(finish(&reopened).unwrap().is_empty());
        assert!(!journal.exists());
        assert_eq!(dest.is_file(), expected);
        let revision = || {
            reopened
                .write(|tx| visual::selected_text_revision(tx, &m.id))
                .unwrap()
        };
        assert_eq!(revision().is_some(), expected);
        if let Some(mark) = revision() {
            let text = reopened
                .write(|tx| visual::with_selected_text(tx, &m.id, &mark, |e, _| e[0].text.clone()))
                .unwrap();
            assert_eq!(text.as_deref(), Some("BUG-42"));
            reopened
                .write(|tx| visual::retire(tx, &m.id, visual::Request::Revoke(&mark)))
                .unwrap();
            assert!(revision().is_none());
        }
    }
}

#[test]
fn selected_visual_text_transfer_retries_only_the_approved_capture() {
    use ledger::visual::{self, Request, transfer_selected_text};
    let mut fx = Fx::new();
    let data = fx.data_dir();
    let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let journal = fx.journal(SESSION);
    let source = journal.join(cleanup::VISUAL_CONTEXT);
    let proof = cleanup::journal_proof_path(&source);
    let m = recording("m-000001", ProcessingStatus::Done);
    let doc = selected_text_doc(&fx, &m, at("2099-12-01T10:00:00Z"));
    let approved = cleanup::write_journal_metadata_checked(&source, &doc, None).unwrap();
    fx.save(&m);
    let dir = fx.dir(&m.id);
    let dest = dir.join(cleanup::VISUAL_CONTEXT);
    let transfer = |lib: &Library, mark: &Mark| {
        lib.write(|tx| transfer_selected_text(tx, &m.id, &journal, mark))
    };
    let other = fx.tmp.path().join("other-profile").join(SESSION);
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join(cleanup::VISUAL_CONTEXT), b"unrelated").unwrap();
    assert!(
        fx.lib
            .write(|tx| transfer_selected_text(tx, &m.id, &other, &approved))
            .is_err()
    );
    assert!(!dest.exists() && source.is_file());
    let manifest = journal.join(SESSION_MANIFEST);
    let stopped = fs::read(&manifest).unwrap();
    let mut active: serde_json::Value = serde_json::from_slice(&stopped).unwrap();
    active["state"] = "recording".into();
    fs::write(&manifest, active.to_string()).unwrap();
    assert!(transfer(&fx.lib, &approved).unwrap().is_none());
    fs::write(&manifest, stopped).unwrap();
    assert!(
        transfer(&fx.lib, &ledger::full_bytes_mark(b"old"))
            .unwrap()
            .is_none()
    );
    let mut other = doc.clone();
    other["session"] = "different".into();
    let changed =
        cleanup::write_journal_metadata_checked(&source, &other, Some(&approved)).unwrap();
    assert!(transfer(&fx.lib, &approved).unwrap().is_none());
    assert!(transfer(&fx.lib, &changed).unwrap().is_none());
    let mut expired = doc.clone();
    expired["expires_at"] = "2026-11-02T10:01:00Z".into();
    let late = cleanup::write_journal_metadata_checked(&source, &expired, Some(&changed)).unwrap();
    assert!(transfer(&fx.lib, &late).unwrap().is_none());
    cleanup::write_journal_metadata_checked(&source, &doc, Some(&late)).unwrap();
    let original_proof = fs::read(&proof).unwrap();
    fs::write(&proof, b"wrong proof").unwrap();
    assert!(transfer(&fx.lib, &approved).unwrap().is_none());
    assert!(source.is_file() && !dest.exists());
    fs::write(&proof, original_proof).unwrap();
    fs::write(&dest, b"unrelated").unwrap();
    assert!(transfer(&fx.lib, &approved).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"unrelated");
    fs::remove_file(&dest).unwrap();

    crate::fsutil::fail_next_dir_sync_for(Some("2026-11-02-1000-synthetic-planning-000001"));
    assert!(transfer(&fx.lib, &approved).is_err());
    assert!(source.is_file() && dest.is_file());
    let identity = || cleanup::FileIdentity::from_file(&fs::File::open(&dest).unwrap()).unwrap();
    let before = identity();
    let reopened = Library::open(fx.lib.root())
        .unwrap()
        .with_cleanup_profile(&data);
    let saved = transfer(&reopened, &approved).unwrap().unwrap();
    assert_eq!(identity(), before);
    assert!(!source.exists() && cleanup::orphaned_visual_proof(&journal).is_some());
    assert_eq!(saved, ledger::full_file_mark(&dest).unwrap());
    let read = || {
        reopened
            .write(|tx| {
                visual::with_selected_text(tx, &m.id, &saved, |cues, _| cues[0].text.clone())
            })
            .unwrap()
    };
    assert_eq!(read().as_deref(), Some("BUG-42"));
    assert!(transfer(&reopened, &approved).unwrap().is_none());

    // A replay of both original journal files cannot undo a revocation.
    let result = reopened
        .write(|tx| visual::retire(tx, &m.id, Request::Revoke(&saved)))
        .unwrap();
    assert!(matches!(result, visual::Outcome::Removed));
    fs::write(&source, crate::fsutil::json_bytes(&source, &doc).unwrap()).unwrap();
    assert!(transfer(&reopened, &approved).unwrap().is_none());
    assert!(read().is_none() && !dest.exists());
    let left = reopened
        .write(|tx| finish_saved_journal(tx, &journal, SESSION, Some(&m.id)))
        .unwrap();
    assert!(left.is_empty() && !journal.exists());
}

#[test]
fn selected_visual_text_search_rechecks_old_results_and_keeps_transcripts_separate() {
    use ledger::visual::{self, Request, ScreenHit, ScreenIndex};
    let mut fx = Fx::new();
    let data = fx.data_dir();
    let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let end = at("2099-12-01T10:00:00Z");
    let save = |id, session, start| {
        let journal = fx.journal_in(session, "stopped", 4242, start);
        let mut m = recording(id, ProcessingStatus::Done);
        m.source_id = Some(format!("recording:{session}"));
        m.started_at = at(start);
        m.recording.as_mut().unwrap().state = RecordingState::Deleted;
        let mut doc = selected_text_doc(&fx, &m, end);
        doc["session"] = session.into();
        let mut early = doc["excerpts"][0].clone();
        early["id"] = 2.into();
        early["first_ms"] = 3200.into();
        early["last_ms"] = 3800.into();
        early["text"] = "État\t BUG-42 / BUG-42".into();
        doc["excerpts"].as_array_mut().unwrap().push(early);
        let source = journal.join(cleanup::VISUAL_CONTEXT);
        let approved = cleanup::write_journal_metadata_checked(&source, &doc, None).unwrap();
        fx.save(&m);
        fx.lib
            .write(|tx| visual::transfer_selected_text(tx, &m.id, &journal, &approved))
            .unwrap()
            .unwrap();
        m.id
    };
    let first = save("m-000001", SESSION, JOURNAL_START);
    let second = save("m-000002", "s-20261103-100000-abce", "2026-11-03T10:00:00Z");
    let rebuild = || fx.lib.write(|tx| ScreenIndex::rebuild(tx)).unwrap();
    let find = |index: &ScreenIndex, query: &str, limit| {
        fx.lib.write(|tx| index.search(tx, query, limit)).unwrap()
    };
    let open = |hit: &ScreenHit| {
        fx.lib
            .write(|tx| {
                hit.with_excerpt(tx, |meeting, cue, expires| {
                    assert_eq!(cue.app.as_str(), "example.slides");
                    assert_eq!(expires, end);
                    (meeting.clone(), cue.first_ms, cue.text.clone())
                })
            })
            .unwrap()
    };
    let index = rebuild();
    let hits = find(&index, "bug-42", 3);
    let expected = vec![
        (second.clone(), 3200, "État\t BUG-42 / BUG-42".to_owned()),
        (second.clone(), 59820, "BUG-42".to_owned()),
        (first.clone(), 3200, "État\t BUG-42 / BUG-42".to_owned()),
    ];
    assert_eq!(hits.iter().filter_map(open).collect::<Vec<_>>(), expected);
    assert_eq!(find(&index, "etat bug-42", 10).len(), 2);
    for query in ["", "---", "BUG 42", "BUG-4", "UG-42", "BUG-42 AND"] {
        assert!(find(&index, query, 10).is_empty());
    }
    fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert!(fx.search("BUG").is_empty());
    assert_eq!(
        find(&rebuild(), "BUG-42", 3)
            .iter()
            .filter_map(open)
            .collect::<Vec<_>>(),
        expected
    );

    // Neither a queued navigation nor the old postings authorize another read.
    let pending = hits[0].reference().unwrap();
    fx.lib
        .write(|tx| {
            visual::save_screen_copy(
                tx,
                visual::ScreenCopy {
                    source: pending.clone(),
                    destination: visual::ScreenDestination::Task,
                    text: "Check estimate".into(),
                },
            )?;
            Index::rebuild(tx)
        })
        .unwrap();
    assert!(fx.search("estimate").is_empty());
    assert!(find(&rebuild(), "estimate", 10).is_empty());
    let outcome = fx
        .lib
        .write(|tx| visual::retire(tx, &second, Request::Expire(end)))
        .unwrap();
    assert!(matches!(outcome, visual::Outcome::Removed));
    assert!(open(&hits[0]).is_none());
    fx.lib
        .write(|tx| {
            assert!(pending.with_excerpt(tx, |_, _, _| ())?.is_none());
            let saved = visual::screen_copies(tx, &second)?;
            assert_eq!(saved.items.len(), 1);
            let task = &saved.items[0];
            assert_eq!(task.text, "Check estimate");
            assert!(task.destination == visual::ScreenDestination::Task);
            assert!(task.source == pending);
            Ok(())
        })
        .unwrap();
    assert_eq!(find(&index, "BUG-42", 10).len(), 2);
    assert_eq!(open(&hits[2]), Some(expected[2].clone()));
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &first).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(open(&hits[2]).is_none());
    assert!(find(&index, "BUG-42", 10).is_empty());
    let dir = fx.dir(&second);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &second).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!dir.exists());
    assert!(find(&rebuild(), "BUG-42", 10).is_empty());
}

fn install_selection(
    fx: &Fx,
    id: &MeetingId,
    path: &Path,
    bytes: &[u8],
    lifetime: Option<ledger::visual::Lifetime>,
) -> Mark {
    let store = ledger::Store::library(fx.lib.root());
    let owner = Owner::Meeting(id.clone());
    fs::write(path, bytes).unwrap();
    let mark = ledger::full_file_mark(path).unwrap();
    let identity = cleanup::FileIdentity::from_file(&fs::File::open(path).unwrap()).unwrap();
    store
        .record_owned_mark(&owner, path, ledger::Kind::Sidecar, mark.clone(), identity)
        .unwrap();
    store
        .update(&owner, |ledger| {
            let entry = ledger
                .entries
                .iter_mut()
                .find(|e| store.resolve(e) == path)
                .unwrap();
            entry.visual_lifetime = lifetime;
        })
        .unwrap();
    mark
}

#[test]
fn selected_visual_text_checks_the_original_revision_on_each_use() {
    use ledger::visual::{self, Area, ExcerptKind, Lifetime, Method};
    let mut fx = Fx::new();
    let data = fx.data_dir();
    let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let path = fx.dir(&m.id).join(cleanup::VISUAL_CONTEXT);
    let end = at("2099-12-01T10:00:00Z");
    let mut doc = selected_text_doc(&fx, &m, end);
    doc["meeting"] = serde_json::json!(m.id);
    let install = |doc: &serde_json::Value, lifetime| {
        install_selection(
            &fx,
            &m.id,
            &path,
            &serde_json::to_vec(doc).unwrap(),
            lifetime,
        )
    };
    let visible = |lib: &Library, mark: &Mark| {
        lib.write(|tx| {
            visual::with_selected_text(tx, &m.id, mark, |excerpts, until| {
                assert_eq!(until, end);
                let [cue] = excerpts else {
                    panic!("expected one selection")
                };
                assert_eq!((cue.id.get(), cue.revision.get()), (1, 2));
                assert_eq!((cue.first_ms, cue.last_ms), (59_820, 59_990));
                assert!(cue.area == Area::Region && cue.method == Method::LocalOcr);
                assert!(cue.kind == ExcerptKind::Ticket);
                assert_eq!(cue.app.as_str(), "example.slides");
                assert_eq!(cue.text, "BUG-42");
            })
        })
        .unwrap()
        .is_some()
    };
    let until = Some(Lifetime::Until(end));
    let mark = install(&doc, until);
    assert!(visible(&fx.lib, &mark));
    let index = fx.lib.write(|tx| visual::ScreenIndex::rebuild(tx)).unwrap();
    let hit = fx
        .lib
        .write(|tx| index.search(tx, "BUG-42", 1))
        .unwrap()
        .pop()
        .unwrap();
    let link = hit.reference().unwrap();
    let resolve = |lib: &Library| {
        lib.write(|tx| link.with_excerpt(tx, |_, cue, _| cue.first_ms))
            .unwrap()
    };
    let mut updated = m.clone();
    updated.processing.status = ProcessingStatus::Queued;
    fx.save_unlinked(&updated);
    assert!(!visible(&fx.lib, &mark));
    updated.processing.status = ProcessingStatus::Done;
    updated.duration_s = 59.9;
    fx.save_unlinked(&updated);
    assert!(visible(&fx.lib, &mark));
    fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert!(fx.search("BUG").is_empty());
    let reopened = Library::open(fx.lib.root())
        .unwrap()
        .with_cleanup_profile(&data);
    assert!(visible(&reopened, &mark));
    assert_eq!(resolve(&reopened), Some(59_820));
    let other = fx.tmp.path().join("other");
    let _other_lease = crate::maintenance::ModeLease::acquire(&other, Duration::ZERO).unwrap();
    assert!(!visible(&reopened.with_cleanup_profile(&other), &mark));

    let original = fx.tmp.path().join("original");
    fs::rename(&path, &original).unwrap();
    fs::copy(&original, &path).unwrap();
    assert!(!visible(&fx.lib, &mark));
    assert!(!visible(&fx.lib, &install(&doc, None)));
    assert!(!visible(&fx.lib, &install(&doc, Some(Lifetime::Revoked))));
    let mut expired = doc.clone();
    let past = at("2026-11-02T10:01:00Z");
    expired["expires_at"] = serde_json::json!(past);
    assert!(!visible(
        &fx.lib,
        &install(&expired, Some(Lifetime::Until(past)))
    ));

    // Even when the ledger describes these exact bytes, never return a
    // partial document or confuse the selection with one from another capture.
    for (field, value) in [
        ("version", 2.into()),
        ("meeting", "m-000002".into()),
        ("session", "another-session".into()),
        ("started_at", "2026-11-02T11:00:00Z".into()),
        ("expires_at", "2099-12-01T11:00:00Z".into()),
        ("thumbnail", "image".into()),
    ] {
        let mut bad = doc.clone();
        bad[field] = value;
        assert!(!visible(&fx.lib, &install(&bad, until)), "{field}");
    }
    let mut bad = doc.clone();
    bad["excerpts"]
        .as_array_mut()
        .unwrap()
        .push(doc["excerpts"][0].clone());
    assert!(!visible(&fx.lib, &install(&bad, until)));
    for (field, value) in [
        ("first_ms", 59_991.into()),
        ("last_ms", 60_001.into()),
        ("text", "é".repeat(81).into()),
        ("text", "bad\u{202e}".into()),
    ] {
        let mut bad = doc.clone();
        bad["excerpts"][0][field] = value;
        assert!(!visible(&fx.lib, &install(&bad, until)), "{field}");
    }

    // A replacement may reuse both the cue ID and its revision. An edited
    // draft must still refer only to the selection it started with.
    let mut next = doc.clone();
    next["excerpts"][0]["text"] = "Replacement BUG-42".into();
    let replacement = install(&next, until);
    assert!(!visible(&fx.lib, &mark));
    assert!(
        fx.lib
            .write(|tx| visual::with_selected_text(tx, &m.id, &replacement, |_, _| ()))
            .unwrap()
            .is_some()
    );
    assert_eq!(resolve(&fx.lib), None);
    let mut next = doc.clone();
    next["excerpts"][0]["revision"] = 3.into();
    install(&next, until);
    assert!(!visible(&fx.lib, &mark));
    fx.lib
        .write(|tx| {
            assert!(hit.with_excerpt(tx, |_, _, _| ())?.is_none());
            assert!(index.search(tx, "BUG-42", 1)?.is_empty());
            assert_eq!(
                visual::ScreenIndex::rebuild(tx)?
                    .search(tx, "BUG-42", 1)?
                    .len(),
                1
            );
            Ok(())
        })
        .unwrap();
    install(&doc, until);
    assert!(visible(&fx.lib, &mark));
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    assert!(!visible(&fx.lib, &mark));
}

#[test]
fn selected_visual_crops_only_publish_the_reviewed_bytes_to_the_final_recording() {
    use crate::config::{Config, VisualAppId};
    use ledger::visual::{self, Area, Crop, CropPreview};
    use std::sync::Arc;

    let mut fx = Fx::new();
    let data = fx.data_dir();
    let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let journal = fx.journal_in(SESSION, "recording", 4242, JOURNAL_START);
    let m = recording("m-000001", ProcessingStatus::Done);
    let end = at("2099-12-01T10:00:00Z");
    let config = Config::path(&data);
    let enabled = "[visual_context]\nmeetings = true\n";
    let grant = Arc::new(());
    let prepare = |grant, pixels: &[u8], split, expiry| {
        let (first, second) = pixels.split_at(split);
        let crop = |id, height, rgb| Crop {
            id: std::num::NonZeroU64::new(id).unwrap(),
            app: VisualAppId::parse("example.slides").unwrap(),
            area: Area::Region,
            at_ms: 420,
            width: 1,
            height,
            rgb,
        };
        fx.lib
            .write(|tx| {
                CropPreview::prepare(
                    tx,
                    SESSION,
                    m.started_at,
                    420u64.try_into().unwrap(),
                    expiry,
                    &[crop(1, 2, first), crop(2, 1, second)],
                    grant,
                )
            })
            .unwrap()
    };
    let original = [0, 10, 255, 4, 5, 6, 7, 8, 9];
    let choice = || prepare(Arc::downgrade(&grant), &original, 6, end);
    assert!(choice().is_none());
    fs::write(&config, enabled).unwrap();
    assert!(prepare(Arc::downgrade(&grant), &original, 5, end).is_none());
    assert!(prepare(Arc::downgrade(&grant), &original, 6, schema::now()).is_none());
    let verify = |crops: &[Crop<'_>], deadline| {
        assert_eq!(deadline, end);
        assert_eq!(crops.len(), 2);
        assert_eq!(crops[0].rgb, &original[..6]);
        assert_eq!(crops[1].rgb, &original[6..]);
        assert_eq!(crops[1].at_ms, 420);
    };
    let review = |mut preview: CropPreview| {
        assert!(
            fx.lib
                .write(|tx| preview.review(tx, |images, deadline| {
                    verify(images, deadline);
                    true
                }))
                .unwrap()
        );
        preview
    };
    let confirm = |preview: CropPreview| fx.lib.write(|tx| preview.confirm(tx)).unwrap();
    assert!(confirm(choice().unwrap()).is_none());
    let mut failed = review(choice().unwrap());
    assert!(!fx.lib.write(|tx| failed.review(tx, |_, _| false)).unwrap());
    assert!(confirm(failed).is_none());
    let stale = review(choice().unwrap());
    fs::write(
        &config,
        format!("{enabled}excluded_apps = ['example.slides']\n"),
    )
    .unwrap();
    assert!(choice().is_none() && confirm(stale).is_none());
    fs::write(&config, enabled).unwrap();
    let cancelled = Arc::new(());
    let pending = confirm(review(
        prepare(Arc::downgrade(&cancelled), &original, 6, end).unwrap(),
    ))
    .unwrap();
    drop(cancelled);
    let mut source = original;
    let preview = prepare(Arc::downgrade(&grant), &source, 6, end).unwrap();
    source.fill(42);
    let approved = confirm(review(preview)).unwrap();
    assert_eq!(approved.expires_at(), end);
    let approve = || confirm(review(choice().unwrap())).unwrap();
    let no_job = approve();
    let replay = approve();
    let mut different = prepare(Arc::downgrade(&grant), &source, 6, end).unwrap();
    assert!(
        fx.lib
            .write(|tx| different.review(tx, |images, _| images[0].rgb == [42; 6]))
            .unwrap()
    );
    let different = confirm(different).unwrap();
    let late = review(choice().unwrap());
    assert!(!journal.join(cleanup::VISUAL_CROPS).exists());
    assert!(!journal.join(cleanup::VISUAL_CONTEXT).exists());

    fx.save(&m);
    let path = fx.dir(&m.id).join(cleanup::VISUAL_CROPS);
    assert!(fx.lib.write(|tx| no_job.publish(tx)).unwrap().is_none());
    fx.reserve_recording(crate::queue::RECORD_FINAL_KIND, SESSION, &journal, &m.id);
    fs::remove_dir_all(&journal).unwrap();
    assert!(confirm(late).is_none());
    assert!(fx.lib.write(|tx| pending.publish(tx)).unwrap().is_none());
    assert!(!path.exists());
    let (id, mark) = fx.lib.write(|tx| approved.publish(tx)).unwrap().unwrap();
    assert_eq!(id, m.id);
    assert_eq!(ledger::full_file_mark(&path).unwrap(), mark);
    let reopened = Library::open(fx.lib.root())
        .unwrap()
        .with_cleanup_profile(&data);
    reopened
        .write(|tx| {
            assert!(different.publish(tx)?.is_none());
            visual::with_selected_crops(tx, &id, &mark, verify)?.unwrap();
            assert_eq!(
                visual::retire_selection(
                    tx,
                    &id,
                    visual::SelectionFile::Crops,
                    visual::Request::Revoke(&mark)
                )?,
                visual::Outcome::Removed,
            );
            assert!(replay.publish(tx)?.is_none());
            Ok(())
        })
        .unwrap();
    assert!(!path.exists());
}

#[test]
fn selected_visual_crops_require_exact_pixels_and_independent_live_permission() {
    use ledger::visual::{self, Lifetime, Outcome, Request, SelectionFile};
    let mut fx = Fx::new();
    let data = fx.data_dir();
    let _lease = crate::maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let dir = fx.dir(&m.id);
    let path = dir.join(cleanup::VISUAL_CROPS);
    let end = at("2099-12-01T10:00:00Z");
    let mut doc = selected_text_doc(&fx, &m, end);
    doc["meeting"] = serde_json::json!(m.id);
    install_selection(
        &fx,
        &m.id,
        &dir.join(cleanup::VISUAL_CONTEXT),
        &serde_json::to_vec(&doc).unwrap(),
        Some(Lifetime::Until(end)),
    );
    doc.as_object_mut().unwrap().remove("excerpts");
    doc["crops"] = serde_json::json!([
        {"id": 1, "app": "example.slides", "area": "region", "at_ms": 100, "width": 1, "height": 2},
        {"id": 2, "app": "example.editor", "area": "window", "at_ms": 60000, "width": 1, "height": 1}
    ]);
    let pixels = [0, 10, 255, 4, 5, 6, 7, 8, 9];
    let install = |doc: &serde_json::Value, rgb: &[u8], end| {
        let mut bytes = serde_json::to_vec(doc).unwrap();
        bytes.push(b'\n');
        bytes.extend_from_slice(rgb);
        install_selection(&fx, &m.id, &path, &bytes, Some(Lifetime::Until(end)))
    };
    let revision = || {
        fx.lib
            .write(|tx| visual::selected_crops_revision(tx, &m.id))
            .unwrap()
    };
    let visible = |lib: &Library, mark: &Mark| {
        lib.write(|tx| {
            visual::with_selected_crops(tx, &m.id, mark, |crops, deadline| {
                assert_eq!(deadline, end);
                assert_eq!(crops.len(), 2);
                assert_eq!(crops[0].rgb, &pixels[..6]);
                assert_eq!(crops[1].rgb, &pixels[6..]);
            })
        })
        .unwrap()
        .is_some()
    };
    for (field, value) in [
        ("/profile", "other".into()),
        ("/meeting", "m-000002".into()),
        ("/crops/1/id", 1.into()),
        ("/crops/1/width", 0.into()),
        ("/crops/1/height", u32::MAX.into()),
        ("/crops/1/at_ms", 60001.into()),
    ] {
        let mut invalid = doc.clone();
        *invalid.pointer_mut(field).unwrap() = value;
        install(&invalid, &pixels, end);
        assert!(revision().is_none(), "{field}");
    }
    let short = install(&doc, &pixels[..8], end);
    assert!(revision().is_none());
    install(&doc, &[1; 10], end);
    assert!(revision().is_none());
    let past = at("2026-12-01T10:00:00Z");
    install(&doc, &pixels, end + chrono::TimeDelta::days(1));
    assert!(revision().is_none());
    let mut expired = doc.clone();
    expired["expires_at"] = serde_json::json!(past);
    let old = install(&expired, &pixels, past);
    assert!(!visible(&fx.lib, &old) && path.is_file());
    let mark = install(&doc, &pixels, end);
    assert_eq!(revision().as_ref(), Some(&mark));
    assert!(!visible(&fx.lib, &short));
    assert!(!visible(&Library::open(fx.lib.root()).unwrap(), &mark));
    assert!(visible(&fx.lib, &mark));

    let retire = |request| {
        fx.lib
            .write(|tx| visual::retire_selection(tx, &m.id, SelectionFile::Crops, request))
            .unwrap()
    };
    assert_eq!(
        retire(Request::Revoke(&old)),
        Outcome::Retained(cleanup::Left::Changed)
    );
    let mut uninstall = visual::uninstall_files(fx.lib.root(), &dir, &m.id).unwrap();
    let original = fx.tmp.path().join("original");
    fs::rename(&path, &original).unwrap();
    fs::copy(&original, &path).unwrap();
    assert!(!visible(&fx.lib, &mark));
    assert!(
        !uninstall
            .remove(&path)
            .unwrap()
            .remove(fx.lib.root())
            .unwrap()
    );
    assert_eq!(
        retire(Request::Revoke(&mark)),
        Outcome::Retained(cleanup::Left::Changed)
    );
    fs::remove_file(&path).unwrap();
    fs::rename(original, &path).unwrap();
    assert!(!visible(&fx.lib, &mark));
    assert_eq!(
        retire(Request::Expire(crate::schema::now())),
        Outcome::Removed
    );
    assert!(!path.exists());
    let hits = fx
        .lib
        .write(|tx| visual::ScreenIndex::rebuild(tx)?.search(tx, "BUG-42", 1))
        .unwrap();
    assert_eq!(hits.len(), 1);
    install(&expired, &pixels, past);
    let mut files = visual::uninstall_files(fx.lib.root(), &dir, &m.id).unwrap();
    assert!(files.remove(&path).unwrap().remove(fx.lib.root()).unwrap());
    assert!(!path.exists());
}

#[test]
fn visual_context_in_a_meeting_is_separate_from_audio_and_speaker_evidence() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let audio = placed_audio(&fx, &m.id, b"synthetic audio");
    let dir = fx.dir(&m.id);
    let path = dir.join(cleanup::VISUAL_CONTEXT);
    fs::write(&path, b"synthetic visual text").unwrap();
    let store = ledger::Store::library(fx.lib.root());
    store
        .record_mark(
            &Owner::Meeting(m.id.clone()),
            &path,
            ledger::Kind::Sidecar,
            ledger::full_file_mark(&path).unwrap(),
        )
        .unwrap();
    assert!(
        store
            .read_meeting_sidecar(&m.id, &dir, cleanup::VISUAL_CONTEXT)
            .is_none()
    );
    let crops = dir.join(cleanup::VISUAL_CROPS);
    install_selection(&fx, &m.id, &crops, b"synthetic pixels", None);
    assert!(
        store
            .read_meeting_sidecar(&m.id, &dir, cleanup::VISUAL_CROPS)
            .is_none()
    );
    let saved = fx.lib.load_meeting(&m.id).unwrap();
    let stores = stores(&fx.lib, None, None);
    let (plan, _) = plan_recording_removal(&fx.probe, &stores, &saved, (&fx.lib, &dir));
    assert!(plan.lists(&audio));
    assert!(!plan.lists(&path));
    assert!(!plan.lists(&crops));
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!path.exists() && !crops.exists());
}

#[test]
fn discard_of_a_saved_session_keeps_the_meeting() {
    let fx = Fx::new();
    fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert_eq!(report.saved_meeting, Some(m.id.clone()));
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert!(!has_discard_intent(&fx.journal_root(), SESSION));
}

#[test]
fn name_only_people_created_during_a_session_survive_its_discard() {
    let fx = Fx::new();
    fx.journal(SESSION);
    let pid = fx.person("p-c3c3c3", "Cara Example", Vec::new());
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    assert!(
        discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE)
            .unwrap()
            .complete
    );
    assert!(fx.lib.load_person(&pid).is_ok());
}

/// A crash after the intent was written but before capture closed the
/// journal leaves it marked `recording`: the cleanup must still finish.
#[test]
fn discard_finishes_a_journal_orphaned_while_recording() {
    let fx = Fx::new();
    let journal = fx.journal_in(SESSION, "recording", 4242, JOURNAL_START);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let report = discard_session(
        &fx.lib,
        &fx.probe,
        &fx.opts(),
        SESSION,
        CaptureOwnership::NoneRunning,
    )
    .unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!journal.exists());
    assert!(!has_discard_intent(&fx.journal_root(), SESSION));
    for owner in [9999, 4242] {
        let fx = Fx::new();
        let journal = fx.journal_in(SESSION, "recording", owner, JOURNAL_START);
        write_discard_intent(&fx.journal_root(), SESSION).unwrap();
        let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert!(report.complete, "owner {owner}: {report:?}");
        assert!(!journal.exists());
    }
}

/// A capture that may still write the journal is never erased under it.
#[test]
fn discard_waits_for_a_live_capture_owner() {
    let fx = Fx::new();
    let m = recording("m-000001", ProcessingStatus::Provisional);
    let journal = fx.journal_in(SESSION, "recording", 4242, JOURNAL_START);
    fx.save(&m);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let report = discard_session(
        &fx.lib,
        &fx.probe,
        &fx.opts(),
        SESSION,
        CaptureOwnership::Agent { live: true },
    )
    .unwrap();
    assert!(!report.complete);
    fx.probe.alive.lock().unwrap().insert(7777);
    let journal = {
        fs::remove_dir_all(&journal).unwrap();
        fx.journal_in(SESSION, "recording", 7777, JOURNAL_START)
    };
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(!report.complete);
    assert!(journal.join("mic").join("000000.f32").exists());
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert!(has_discard_intent(&fx.journal_root(), SESSION));
    fx.probe.kill(7777);
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!journal.exists());
    assert!(!fx.lib.meeting_exists(&m.id).unwrap());
}

/// A damaged manifest keeps the discard fenced. A readable replacement
/// can be identified and left for its own recovery.
#[test]
fn a_discard_leaves_a_changed_journal_in_place() {
    for manifest in [
        "{not json".to_owned(),
        serde_json::json!({ "version": SESSION_MANIFEST_VERSION, "session_id": "s-other", "state": "stopped", "owner_pid": 1,
            "started_at": "2026-11-02T10:00:00Z" })
        .to_string(),
    ] {
        let fx = Fx::new();
        let journal = fx.journal(SESSION);
        write_discard_intent(&fx.journal_root(), SESSION).unwrap();
        fs::write(journal.join(SESSION_MANIFEST), &manifest).unwrap();
        let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert_eq!(report.complete, manifest.contains("s-other"), "{report:?}");
        assert!(journal.join("mic").join("000000.f32").exists());
        assert_eq!(
            has_discard_intent(&fx.journal_root(), SESSION),
            !report.complete
        );
    }
}

/// Every unproven item of a discard (an ownership file or a job record of
/// the session that does not read, a damaged meeting that may be the
/// session's, a live job of its provisional meeting) keeps it pending with
/// nothing changed — no sample removed, no recheck requested — and
/// following the instruction lets it finish.
#[test]
fn every_unproven_item_keeps_a_discard_pending_until_the_instruction_is_followed() {
    type Setup = fn(&Fx) -> (Doubt, Option<LeaseHandle>);
    let cases: Vec<(&str, Setup)> = vec![
        ("the session's ledger damaged", |fx| {
            let file =
                ledger::Store::library(fx.lib.root()).file(&ledger::Owner::Session(SESSION.into()));
            fs::copy(&file, file.with_extension("bak")).unwrap();
            fs::write(&file, b"{ torn").unwrap();
            (Doubt::RestoreLedger, None)
        }),
        ("a record job of the session still running", |fx| {
            let job = fx.enqueue(
                "record-provisional",
                &format!("{SESSION}@1"),
                serde_json::json!({
                    "session_id": SESSION,
                    "journal_dir": fx.journal_root().join(SESSION),
                }),
            );
            let lease = fx.claim(&job);
            (Doubt::InUse, Some(lease))
        }),
    ];
    for (name, setup) in cases {
        let fx = Fx::new();
        let (job, _, audio) = unpublished_attempt(&fx);
        let session_ledger =
            ledger::Store::library(fx.lib.root()).file(&Owner::Session(SESSION.into()));
        let pid = PersonId::parse("p-a1a1a1").unwrap();
        fx.person(
            "p-a1a1a1",
            "Ana Example",
            vec![print(&pid, VoiceprintKind::Auto, Some("m-00abcd"), 1)],
        );
        let (reason, lease) = setup(&fx);
        let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert!(!report.complete, "{name}: {report:?}");
        let pending = report.pending.clone().expect(name);
        assert!(
            pending.items.iter().any(|i| i.reason == reason),
            "{name}: {pending:#?}"
        );
        assert_eq!(pending.wait_message().is_some(), lease.is_some(), "{name}");
        assert!(audio.exists(), "{name}");
        assert!(fx.queue().job_dir(&job).exists(), "{name}");
        assert_eq!(
            fx.lib.load_voiceprints(&pid).unwrap().embeddings.len(),
            1,
            "{name}"
        );
        assert!(fx.queue().get(&learning::job_id(MODEL)).is_err(), "{name}");
        assert!(has_discard_intent(&fx.journal_root(), SESSION), "{name}");
        if let Some(lease) = lease {
            assert_eq!(pending.advice, "Try again when it finishes.", "{name}");
            lease.release(&fx.lib).unwrap();
        } else {
            assert_eq!(reason, Doubt::RestoreLedger, "{name}");
            assert!(pending.advice.starts_with("Restore the required records"));
            fs::remove_file(&session_ledger).unwrap();
            let retry =
                discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
            assert!(!retry.complete && audio.is_file(), "{retry:?}");
            fs::rename(session_ledger.with_extension("bak"), session_ledger).unwrap();
        }
        let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert!(report.complete, "{name}: {report:?}");
        assert!(!has_discard_intent(&fx.journal_root(), SESSION), "{name}");
        assert!(
            entry(&fx, &Target::Session(SESSION.into())).is_none(),
            "{name}"
        );
    }
}

/// Probe: a discard-intent folder that cannot be looked at still fences
/// publication, and the discard is not reported done.
#[test]
#[cfg(unix)]
fn an_unreadable_intent_folder_fences_publication_and_keeps_the_discard() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let intents = fx.journal_root().join(DISCARD_DIR);
    set_mode(&intents, 0o000);
    let fenced = publication_blocked(fx.lib.root(), &journal, SESSION);
    let discarded = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE);
    set_mode(&intents, 0o700);
    assert!(fenced);
    assert_eq!(discarded.unwrap_err().code(), "io");
    assert!(journal.exists());
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!journal.exists());
}

/// Probe: a discard that cannot remove the journal (it is read only) stops
/// there: pending, never complete, the intent kept; the retry completes it.
#[test]
#[cfg(unix)]
fn a_discard_that_cannot_remove_the_journal_keeps_its_intent() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    set_mode(&journal, 0o500);
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE);
    set_mode(&journal, 0o700);
    let report = report.unwrap();
    assert!(!report.complete, "{report:?}");
    let pending = report.pending.unwrap();
    assert!(
        pending
            .items
            .iter()
            .any(|i| i.path.starts_with(&journal) && i.reason == Doubt::NotRemoved),
        "{pending:#?}"
    );
    assert!(has_discard_intent(&fx.journal_root(), SESSION));
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!journal.exists());
}

/// Usability of the strict refusal (narrowed): a job record that cannot be
/// read blocks a delete only when it may be the meeting's. One whose
/// readable remains name another recording (kind and key give back its
/// folder's ID) does not, and its folder is left alone.
#[test]
fn an_unreadable_record_naming_another_meeting_does_not_hold_a_delete_back() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let other = "b".repeat(64);
    let theirs = newer_version_record(
        &fx,
        "import",
        &other,
        serde_json::json!({ "sha256": other }),
    );
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!fx.lib.meeting_exists(&m.id).unwrap());
    assert!(theirs.join("audio.wav").exists(), "never touched");
    assert!(theirs.join("job.json").exists());
}

// ---- diagnostics and repair of legacy markers ----

/// The diagnosis names pending removals, legacy deletions, discards,
/// unpublished folders and dead writers' temporaries by identifier or count
/// only, and repairs nothing.
#[test]
fn diagnosis_reports_pending_fences_by_identifier_and_changes_nothing() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let root = fx.lib.root();
    let deleting = root.join(DELETING_DIR);
    fs::create_dir_all(&deleting).unwrap();
    let marker = serde_json::json!({
        "meeting_id": m.id, "journal_root": fx.journal_root(),
        "created_at": "2026-11-02T10:00:00Z",
    });
    fs::write(marker_path(root, &m.id), marker.to_string()).unwrap();
    fs::create_dir_all(root.join(DELETED_DIR)).unwrap();
    fs::rename(fx.dir(&m.id), staged_path(root, &m.id)).unwrap();
    let unreadable = deleting.join("m-000002.json");
    fs::write(&unreadable, b"not a marker").unwrap();
    fs::create_dir_all(root.join(DELETED_DIR).join("m-000003")).unwrap();
    // A marker filed under the wrong ID cannot account for this staged folder.
    let mut misplaced = marker.clone();
    misplaced["meeting_id"] = "m-000003".into();
    fsutil::write_json_atomic(&deleting.join("m-000005.json"), &misplaced).unwrap();
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let dead = deleting.join(".m-000001.json.tmp-999-0000abcd");
    let mine = deleting.join(".m-000001.json.tmp-4242-0000abcd");
    for path in [&dead, &mine] {
        fs::write(path, b"{").unwrap();
        age(path);
    }
    let month = root.join("2026").join("11");
    fs::create_dir_all(month.join("2026-11-16-1000-old-title-00abcd")).unwrap();
    fs::create_dir_all(month.join("holiday photos")).unwrap();
    // And a pending removal of another meeting.
    let other = meeting("m-000004", Handling::Copy, "audio.m4a");
    fx.save(&other);
    fx.damaged_move_journal(&other.id);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &other.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending);

    let d = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(d.pending_cleanups, vec!["meeting:m-000004".to_owned()]);
    assert_eq!(d.pending_deletions.len(), 1, "{d:?}");
    assert_eq!(d.pending_deletions[0].meeting_id, m.id);
    assert_eq!(d.pending_deletions[0].stage, DeletionStage::Staged);
    assert_eq!(d.unreadable_deletion_markers, 2);
    assert_eq!(d.unaccounted_staged, 1);
    assert_eq!(d.pending_discards, vec![SESSION.to_owned()]);
    assert_eq!(d.unpublished_meetings, vec![mid("m-00abcd")]);
    assert_eq!(d.unidentified_folders, 1);
    assert_eq!(d.orphan_temp_files, 1);
    let text = serde_json::to_string(&d).unwrap();
    for private in [
        "Synthetic",
        "Ana Example",
        "old-title",
        "holiday",
        fx.tmp.path().to_str().unwrap(),
    ] {
        assert!(!text.contains(private), "{private} in {text}");
    }
    assert!(dead.exists() && mine.exists() && unreadable.exists());
    assert!(staged_path(root, &m.id).exists());
    assert!(marker_path(root, &m.id).exists());
    assert!(has_discard_intent(&fx.journal_root(), SESSION));
}

/// A confirmed temporary-file sweep runs only the files it previewed, unchanged.
#[test]
fn confirmed_repair_sweeps_only_admitted_temps() {
    let fx = Fx::new();
    let (meeting, _) = populated(&fx, Handling::Copy);
    let root = fx.lib.root();
    let legacy = |id: &MeetingId| {
        fs::create_dir_all(root.join(DELETING_DIR)).unwrap();
        let marker = serde_json::json!({
            "meeting_id": id, "journal_root": fx.journal_root(),
            "created_at": "2026-11-02T10:00:00Z",
        });
        fs::write(marker_path(root, id), marker.to_string()).unwrap();
    };
    legacy(&meeting.id);
    let temp = |suffix: &str| {
        let path = root
            .join(DELETING_DIR)
            .join(format!(".meeting.json.tmp-999-{suffix}"));
        fs::write(&path, b"{").unwrap();
        age(&path);
        path
    };
    let approved_temp = temp("0000abca");
    let replaced_temp = temp("0000abcb");
    let approved = fx
        .lib
        .admit(|| diagnose(&fx.lib, &fx.data_dir(), &fx.probe))
        .unwrap();
    let later = Meeting::new(mid("m-00010a"), Source::Import, schema::now());
    fx.lib
        .write(|tx| {
            tx.create_meeting_dir(&later)?;
            tx.save_meeting(&later)
        })
        .unwrap();
    legacy(&later.id);
    let later_temp = temp("0000abcc");
    fs::write(&replaced_temp, b"replacement temp").unwrap();
    age(&replaced_temp);

    assert_eq!(
        sweep_admitted_orphan_temps(
            &fx.lib,
            &fx.data_dir(),
            &fx.probe,
            &approved.orphan_temp_targets
        )
        .unwrap(),
        1
    );
    assert!(!approved_temp.exists());
    assert!(replaced_temp.exists() && later_temp.exists());
    for id in [&meeting.id, &later.id] {
        assert!(marker_path(root, id).exists());
        assert!(fx.lib.meeting_exists(id).unwrap());
    }
}

/// Probe: a marker folder that cannot be looked at keeps meeting IDs
/// reserved (a pending deletion would otherwise act on a new meeting given
/// it), and choosing a new ID fails instead of guessing.
#[test]
#[cfg(unix)]
fn an_unreadable_marker_folder_keeps_meeting_ids_reserved() {
    let fx = Fx::new();
    let deleting = fx.lib.root().join(DELETING_DIR);
    fs::create_dir_all(&deleting).unwrap();
    set_mode(&deleting, 0o000);
    let reserved = meeting_deleted(&fx.lib, &mid("m-000001"));
    let pending = deletion_pending(&fx.lib, &mid("m-000001"));
    let fresh = fx.lib.new_meeting_id();
    set_mode(&deleting, 0o700);
    assert!(reserved);
    assert_eq!(pending.unwrap_err().code(), "io");
    assert_eq!(fresh.unwrap_err().code(), "io");
}

// ---- source checks ----

/// One unlink path: no production line of the deletion and discard paths
/// unlinks a file outside `cleanup::remove`, except the named helpers that
/// remove what is no recording- or person-derived file; a violation
/// planted inside the real deletion, discard and planning functions is
/// found.
#[test]
fn lifecycle_unlinks_only_through_the_one_removal() {
    const ALLOWED: &[&str] = &[
        // Atomic-write temporaries of dead writers.
        "pub fn sweep_admitted_orphan_temps(",
        // A session's title sidecar, put back by Undo.
        "pub fn restore_meeting_title_checked(",
    ];
    let source = include_str!("../lifecycle.rs");
    let found = cleanup::unlinks_outside_remove("lifecycle.rs", source, ALLOWED);
    assert!(found.is_empty(), "{found:#?}");
    for region in [
        "pub fn discard_session_checked(",
        "fn plan_deletion(",
        "fn record_meeting_gone(",
        "pub fn register_legacy_removals(",
    ] {
        let planted = cleanup::planted(source, region, "    fs::remove_file(&journal)?;");
        let found = cleanup::unlinks_outside_remove("lifecycle.rs", &planted, ALLOWED);
        assert_eq!(found.len(), 1, "{region}: {found:#?}");
    }
}

/// The forget path removes person-derived files only through the one
/// removal too.
#[test]
fn forget_unlinks_only_through_the_one_removal() {
    let source = include_str!("../ops.rs");
    let regions = ["fn plan_forget(", "fn forget(", "fn forget_records("];
    let lines: Vec<&str> = source.lines().collect();
    let mut scoped = String::new();
    for region in regions {
        let start = lines.iter().position(|l| l.contains(region)).unwrap();
        let stop = start + lines[start..].iter().position(|l| *l == "}").unwrap();
        scoped.push_str(&lines[start..=stop].join("\n"));
        scoped.push('\n');
    }
    let found = cleanup::unlinks_outside_remove("ops.rs", &scoped, &[]);
    assert!(found.is_empty(), "{found:#?}");
    let planted = cleanup::planted(&scoped, "fn forget_records(", "    fs::remove_file(&x)?;");
    assert_eq!(
        cleanup::unlinks_outside_remove("ops.rs", &planted, &[]).len(),
        1
    );
}

#[test]
fn lifecycle_asks_the_file_system_only_through_the_cleanup_helpers() {
    let found =
        cleanup::unchecked_inspections("lifecycle.rs", include_str!("../lifecycle.rs"), &[""]);
    assert!(found.is_empty(), "{found:#?}");
}

/// The same check on the other deletion, discard, forget and queue cleanup
/// paths of this crate: each function that decides what is removed, kept
/// or reported.
#[test]
fn other_core_cleanup_paths_ask_only_through_the_cleanup_helpers() {
    let mut found = Vec::new();
    for (file, source, regions) in [
        (
            "ops.rs",
            include_str!("../ops.rs"),
            &[
                "fn scrub_hints(",
                "fn pending_scrub(",
                "fn write_tombstones(",
                "fn settle_scrub(",
                "fn forget_subject(",
                "fn plan_forget(",
                "fn forget(",
            ][..],
        ),
        (
            "ops/person_edit.rs",
            include_str!("../ops/person_edit.rs"),
            &[
                "pub fn edit_person(",
                "fn read_history(",
                "fn write_history(",
            ][..],
        ),
        (
            "ops/review_history.rs",
            include_str!("../ops/review_history.rs"),
            &["impl MergeFiles {"][..],
        ),
        (
            "queue.rs",
            include_str!("../queue.rs"),
            &[
                "pub fn recorded_meeting_id(",
                "pub fn fail_exhausted(",
                "pub fn fail_exhausted_jobs(",
                "pub fn folder_keeps_only_copy(",
                "pub fn folder_in_use(",
                "pub fn holder_may_write(",
                "fn dir_only_copy(",
                "fn dir_only_copy_file(",
                "pub fn only_copy_of(",
                "pub fn claim_for_cleanup(",
                "pub fn revoke(",
                "pub fn remove_released_report(",
                "pub fn remove_finished(",
                "fn prune_decision(",
            ][..],
        ),
        (
            "ledger/plan.rs",
            include_str!("../ledger/plan.rs"),
            &["pub fn plan_owner(", "fn plan_job(", "fn finish_folders("][..],
        ),
        (
            "ledger.rs",
            include_str!("../ledger.rs"),
            &["pub fn check("][..],
        ),
    ] {
        found.extend(cleanup::unchecked_inspections(file, source, regions));
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// A tag removed during a recording after "Process now" is recorded on the
/// provisional meeting (`tags_removed`), which the final pass keeps, so it
/// cannot come back; re-adding it clears the removal.
#[test]
fn session_tag_changes_reach_the_provisional_meeting() {
    let fx = Fx::new();
    fx.journal(SESSION);
    let mut provisional = recording("m-000001", ProcessingStatus::Provisional);
    provisional.add_tag("alpha");
    fx.save(&provisional);
    let changed =
        apply_session_tags(&fx.lib, &fx.journal_root(), SESSION, &[], &["Alpha".into()]).unwrap();
    assert_eq!(changed, vec![provisional.id.clone()]);
    let saved = fx.lib.load_meeting(&provisional.id).unwrap();
    assert!(saved.effective_tags().is_empty());
    assert_eq!(saved.tags_removed, ["Alpha"]);
    apply_session_tags(&fx.lib, &fx.journal_root(), SESSION, &["alpha".into()], &[]).unwrap();
    let saved = fx.lib.load_meeting(&provisional.id).unwrap();
    assert_eq!(saved.effective_tags(), ["alpha"]);
    assert!(saved.tags_removed.is_empty());
    // A saved final meeting is the user's to tag; the session leaves it alone.
    let mut done = saved;
    done.processing.status = ProcessingStatus::Done;
    fx.save(&done);
    assert!(
        apply_session_tags(&fx.lib, &fx.journal_root(), SESSION, &[], &["alpha".into()])
            .unwrap()
            .is_empty()
    );
}

/// Tags still look in the capture's start minute. Titles follow the bound
/// meeting even with another unreadable record in that minute, and the final
/// job's binding keeps title routing available after the journal is removed.
#[test]
fn session_tags_use_the_start_minute_and_titles_follow_the_binding() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    fs::write(
        journal.join(SESSION_MANIFEST),
        serde_json::json!({
            "version": SESSION_MANIFEST_VERSION, "session_id": SESSION, "state": "stopped", "owner_pid": 4242,
            "started_at": "2026-11-02T10:00:30Z",
            "meta": { "library_root": fx.lib.root().canonicalize().unwrap() },
        })
        .to_string(),
    )
    .unwrap();
    let mut provisional = recording("m-000001", ProcessingStatus::Provisional);
    provisional.started_at = at("2026-11-02T10:00:30Z");
    fx.reserve_recording(
        crate::queue::RECORD_PROVISIONAL_KIND,
        &format!("{SESSION}@mic0"),
        &journal,
        &provisional.id,
    );
    fx.save(&provisional);
    let corrupt = |id: &str, started: &str| {
        let mut m = meeting(id, Handling::Copy, "audio.m4a");
        m.started_at = at(started);
        fx.save(&m);
        fs::write(
            fx.dir(&m.id).join(crate::paths::MEETING_JSON),
            b"{ not json",
        )
        .unwrap();
    };
    corrupt("m-000002", "2026-11-02T09:00:00Z");

    let tags =
        |add: &str| apply_session_tags(&fx.lib, &fx.journal_root(), SESSION, &[add.into()], &[]);
    assert_eq!(tags("beta").unwrap(), vec![provisional.id.clone()]);
    let title = |t: &str| set_session_title(&fx.lib, &fx.journal_root(), SESSION, t, || Ok(()));
    assert_eq!(
        title("Targeted").unwrap(),
        SessionTitleOutcome::Saved {
            session_id: SESSION.into(),
            title: "Targeted".into(),
            meeting_id: Some(provisional.id.clone()),
        }
    );

    corrupt("m-000003", "2026-11-02T10:00:45Z");
    assert_eq!(tags("gamma").unwrap_err().code(), "schema");
    title("Bound").unwrap();
    assert_eq!(
        read_session_title(&journal).unwrap().unwrap().title,
        "Bound"
    );

    let mut saved = fx.lib.load_meeting(&provisional.id).unwrap();
    assert_eq!(saved.title.as_deref(), Some("Bound"));
    saved.processing.status = ProcessingStatus::Done;
    fx.save(&saved);
    fx.reserve_recording(
        crate::queue::RECORD_FINAL_KIND,
        SESSION,
        &journal,
        &saved.id,
    );
    fs::remove_dir_all(&journal).unwrap();
    assert_eq!(
        title("After").unwrap(),
        SessionTitleOutcome::AlreadyPublished {
            meeting_id: provisional.id.clone()
        }
    );
    assert!(tags("delta").unwrap().is_empty());
}

/// A record attempt that failed before publishing left a folder named with
/// the title of that moment; after a title change it is still found by the
/// meeting's stable ID (and start minute), never by the new title's path.
#[test]
fn unpublished_folders_are_found_by_meeting_id_after_a_title_change() {
    let fx = Fx::new();
    let id = mid("m-00abcd");
    let started = at("2026-11-16T10:00:00Z");
    let rel = |title: &str| crate::paths::meeting_rel_dir(&started, Some(title), &id);
    let earlier = fx.lib.root().join(rel("Old synthetic title"));
    fs::create_dir_all(&earlier).unwrap();
    fs::write(earlier.join("audio.m4a"), b"aac!").unwrap();
    let renamed = fx.lib.root().join(rel("New synthetic title"));
    assert_ne!(earlier, renamed);
    assert!(!renamed.exists());

    let minute = started.format("%Y-%m-%d-%H%M").to_string();
    let root = fx.lib.root();
    assert_eq!(
        unpublished_meeting_dirs(root, &id, Some(minute.as_str())).unwrap(),
        vec![earlier.clone()]
    );
    assert_eq!(
        unpublished_meeting_dirs(root, &id, None).unwrap(),
        vec![earlier.clone()]
    );
    assert!(
        unpublished_meeting_dirs(root, &id, Some("2026-11-16-0900"))
            .unwrap()
            .is_empty()
    );
    assert!(
        unpublished_meeting_dirs(root, &mid("m-00abce"), None)
            .unwrap()
            .is_empty()
    );
    // Published: no longer an unpublished folder.
    fs::write(earlier.join(crate::paths::MEETING_JSON), b"{}").unwrap();
    assert!(
        unpublished_meeting_dirs(root, &id, None)
            .unwrap()
            .is_empty()
    );
}

/// Maintenance removes only atomic-write temporaries proven orphaned (the
/// exact pattern, a dead writer, old enough) among the deletion markers; an
/// unreadable marker is reported, never repaired.
#[test]
fn maintenance_removes_only_aged_temporaries_of_dead_writers() {
    let fx = Fx::new();
    let deleting = fx.lib.root().join(DELETING_DIR);
    fs::create_dir_all(&deleting).unwrap();
    let aged_dead = deleting.join(".m-000001.json.tmp-999-0000abcd");
    let aged_mine = deleting.join(".m-000001.json.tmp-4242-0000abcd");
    let fresh_dead = deleting.join(".m-000001.json.tmp-998-0000abce");
    let lookalike = deleting.join(".m-000001.json.tmp-999-not-hex");
    let unreadable = deleting.join("m-000002.json");
    for path in [&aged_dead, &aged_mine, &fresh_dead, &lookalike, &unreadable] {
        fs::write(path, b"{").unwrap();
    }
    for path in [&aged_dead, &aged_mine, &lookalike] {
        age(path);
    }
    assert_eq!(
        sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap(),
        1
    );
    assert!(!aged_dead.exists());
    assert!(aged_mine.exists() && fresh_dead.exists() && lookalike.exists());
    assert!(unreadable.exists());
}

/// Sets `path`'s modification time an hour back: older than the minimum
/// age orphaned temporaries must reach before they count or go.
fn age(path: &Path) {
    let old = std::time::SystemTime::now() - Duration::from_secs(60 * 60);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

/// Every folder the library, the queue and the data folder's templates are
/// written atomically into is diagnosed and swept by one rule: an aged
/// temporary of a dead writer goes from the library root, a meeting
/// folder, its templates, a person's folder, the forget tombstones, the
/// live sidecars, the index, the queue, a job folder, the deletion markers,
/// the discard intents and the user's templates; a live or this process's
/// writer, a recent file, a lookalike name and the files themselves stay.
/// Counted before, none left after.
#[test]
fn orphaned_temporaries_are_counted_and_swept_everywhere_the_library_writes() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    fx.person("p-a1a1a1", "Ana Example", Vec::new());
    let job = fx.enqueue("enrich", "m-000001", serde_json::json!({}));
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let template = crate::templates::save_user(
        &fx.data_dir(),
        "my-notes",
        "My notes",
        "",
        "List what was agreed.",
    )
    .unwrap();
    let root = fx.lib.root();
    let templates = fx.dir(&m.id).join(crate::paths::MEETING_TEMPLATES_DIR);
    fs::create_dir_all(&templates).unwrap();
    let deleting = root.join(DELETING_DIR);
    fs::create_dir_all(&deleting).unwrap();
    let forgotten = root.join(ops::FORGOTTEN_DIR);
    fs::create_dir_all(&forgotten).unwrap();
    let live = root.join(crate::live_identity::LIVE_DIR);
    fs::create_dir_all(&live).unwrap();
    let folders = [
        root.to_path_buf(),
        fx.dir(&m.id),
        templates,
        fx.lib.person_dir(&PersonId::parse("p-a1a1a1").unwrap()),
        forgotten,
        live,
        root.join(crate::paths::INDEX_DIR),
        root.join(crate::paths::QUEUE_DIR),
        fx.queue().job_dir(&job),
        deleting,
        fx.journal_root().join(DISCARD_DIR),
        crate::templates::dir(&fx.data_dir()),
    ];
    fx.probe.alive.lock().unwrap().insert(77);
    let mut orphans = Vec::new();
    let mut kept = Vec::new();
    for dir in &folders {
        let orphan = dir.join(".meeting.json.tmp-999-0000abcd");
        let live = dir.join(".meeting.json.tmp-77-0000abcd");
        let mine = dir.join(".meeting.json.tmp-4242-0000abcd");
        let fresh = dir.join(".meeting.json.tmp-998-0000abcd");
        let lookalike = dir.join(".meeting.json.tmp-999-not-hex");
        for path in [&orphan, &live, &mine, &fresh, &lookalike] {
            fs::write(path, b"{").unwrap();
        }
        for path in [&orphan, &live, &mine, &lookalike] {
            age(path);
        }
        orphans.push(orphan);
        kept.extend([live, mine, fresh, lookalike]);
    }

    let before = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(before.orphan_temp_files, folders.len());
    assert!(
        orphans.iter().all(|p| p.exists()),
        "diagnosis removes nothing"
    );
    assert_eq!(
        sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap(),
        folders.len()
    );
    for path in &orphans {
        assert!(!path.exists(), "{}", path.display());
    }
    for path in &kept {
        assert!(path.exists(), "{}", path.display());
    }
    let after = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(after.orphan_temp_files, 0);
    assert_eq!(fx.lib.load_meeting(&m.id).unwrap().id, m.id);
    assert!(fx.queue().get(&job).is_ok());
    assert_eq!(
        crate::templates::get(&fx.data_dir(), "my-notes").unwrap(),
        template
    );
}

/// Interrupted publication before `meeting.json` is written and interrupted
/// manifest/metadata writes in a recording journal leave atomic temporaries in
/// unpublished meeting folders and `<data_dir>/journal/<session_id>/`.
/// `diagnose` and `sweep_orphan_temps` must remove only aged dead-writer
/// temporaries there while preserving recoverable journal audio, manifest, WAL,
/// unpublished audio and live/recent temporaries — and removing an abandoned
/// `.session.json.tmp-*` unblocks clean post-save journal removal.
#[test]
fn orphan_temp_sweep_cleans_unpublished_meeting_and_journal_session_without_losing_audio() {
    let fx = Fx::new();
    let unpublished = fx.lib.root().join("2026/04/2026-04-17-1000-m-00dead");
    let unpublished_templates = unpublished.join(crate::paths::MEETING_TEMPLATES_DIR);
    fs::create_dir_all(&unpublished_templates).unwrap();
    let unpublished_audio = unpublished.join("audio.m4a");
    fs::write(&unpublished_audio, b"recoverable unpublished audio").unwrap();

    let session_dir = fx.journal(SESSION);
    let mic_chunk = session_dir.join("mic/000001.f32");
    fs::create_dir_all(mic_chunk.parent().unwrap()).unwrap();
    fs::write(&mic_chunk, b"pcm-mic-samples").unwrap();
    let wal = session_dir.join(SESSION_WAL);
    fs::write(&wal, b"wal-bytes").unwrap();
    let manifest_bytes = fs::read(session_dir.join(SESSION_MANIFEST)).unwrap();

    let lib_ledger = fx.lib.root().join(ledger::LIBRARY_DIR);
    let journal_ledger = fx
        .journal_root()
        .join(ledger::JOURNAL_DIR)
        .join(ledger::library_key(fx.lib.root()));
    fs::create_dir_all(&lib_ledger).unwrap();
    fs::create_dir_all(&journal_ledger).unwrap();

    fx.probe.alive.lock().unwrap().insert(77);
    let target_dirs = [
        unpublished.clone(),
        unpublished_templates,
        session_dir.clone(),
        lib_ledger,
        journal_ledger,
    ];
    let mut orphans = Vec::new();
    let mut kept = Vec::new();
    for dir in &target_dirs {
        let orphan = dir.join(".session.json.tmp-999-0000abcd");
        let live = dir.join(".session.json.tmp-77-0000abcd");
        let fresh = dir.join(".session.json.tmp-998-0000abcd");
        for path in [&orphan, &live, &fresh] {
            fs::write(path, b"{").unwrap();
        }
        age(&orphan);
        age(&live);
        orphans.push(orphan);
        kept.extend([live, fresh]);
    }

    let before = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(before.orphan_temp_files, target_dirs.len());
    assert_eq!(
        sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap(),
        target_dirs.len()
    );
    for path in &orphans {
        assert!(
            !path.exists(),
            "orphan should be removed: {}",
            path.display()
        );
    }
    for path in &kept {
        assert!(
            path.exists(),
            "live/fresh temp must stay: {}",
            path.display()
        );
    }
    assert_eq!(
        fs::read(&unpublished_audio).unwrap(),
        b"recoverable unpublished audio"
    );
    assert_eq!(fs::read(&mic_chunk).unwrap(), b"pcm-mic-samples");
    assert_eq!(fs::read(&wal).unwrap(), b"wal-bytes");
    assert_eq!(
        fs::read(session_dir.join(SESSION_MANIFEST)).unwrap(),
        manifest_bytes
    );
    let after = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(after.orphan_temp_files, 0);
}

#[test]
fn orphan_temp_sweep_never_scans_foreign_library_or_unattributed_journals() {
    let fx = Fx::new();
    let other_lib = Library::open(fx.tmp.path().join("other-lib")).unwrap();
    let other_canonical = other_lib.root().canonicalize().unwrap();

    // Own journal session (belongs to fx.lib) -> swept.
    let own_session = fx.journal(SESSION);
    let own_orphan = own_session.join(".session.json.tmp-999-0000abcd");
    fs::write(&own_orphan, b"{").unwrap();
    age(&own_orphan);

    // Foreign library's journal session under the same shared data_dir -> MUST NOT BE TOUCHED.
    let foreign_session = fx.journal_root().join("foreign-session");
    fs::create_dir_all(&foreign_session).unwrap();
    let foreign_manifest = serde_json::json!({
        "version": SESSION_MANIFEST_VERSION,
        "session_id": "foreign-session",
        "state": "stopped",
        "owner_pid": 4242,
        "started_at": JOURNAL_START,
        "meta": { "library_root": other_canonical },
    });
    fs::write(
        foreign_session.join(SESSION_MANIFEST),
        foreign_manifest.to_string(),
    )
    .unwrap();
    let foreign_orphan = foreign_session.join(".session.json.tmp-999-0000abcd");
    fs::write(&foreign_orphan, b"foreign-temp").unwrap();
    age(&foreign_orphan);

    // Unattributed session folder (no manifest and no ledger in fx.lib) -> MUST NOT BE TOUCHED.
    let unattributed_session = fx.journal_root().join("unattributed-session");
    fs::create_dir_all(&unattributed_session).unwrap();
    let unattributed_orphan = unattributed_session.join(".session.json.tmp-999-0000abcd");
    fs::write(&unattributed_orphan, b"unattributed-temp").unwrap();
    age(&unattributed_orphan);

    let before = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(before.orphan_temp_files, 1);
    assert_eq!(
        sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap(),
        1
    );
    assert!(
        !own_orphan.exists(),
        "own library journal orphan temp is swept"
    );
    assert_eq!(
        fs::read(&foreign_orphan).unwrap(),
        b"foreign-temp",
        "foreign library journal must never be swept during this library's repair"
    );
    assert_eq!(
        fs::read(&unattributed_orphan).unwrap(),
        b"unattributed-temp",
        "unattributed journal must never be swept during this library's repair"
    );
}

#[test]
fn orphan_temp_sweep_ignores_stale_ledger_when_journal_manifest_is_unproven() {
    let mut removed = Vec::new();
    for variant in [
        "foreign",
        "foreign_future",
        "mismatched",
        "missing",
        "damaged",
        "own_no_library",
        "own_no_meta",
        "own_current",
    ] {
        let fx = Fx::new();
        let other_lib = Library::open(fx.tmp.path().join("other-lib")).unwrap();
        let session = fx.journal(SESSION);

        // Also keep a second healthy session for library A to prove diagnostics
        // and repair of other valid journals continue unaffected.
        let sibling = fx.journal("healthy-sibling");
        let sibling_tmp = sibling.join(".session.json.tmp-999-0000abce");
        fs::write(&sibling_tmp, b"sibling-orphan").unwrap();
        age(&sibling_tmp);

        // Keep library A's stale ledger entry for SESSION, and replace the
        // original journal folder with a different directory.
        fs::rename(&session, fx.tmp.path().join("previous-journal")).unwrap();
        fs::create_dir(&session).unwrap();
        let manifest = session.join(SESSION_MANIFEST);
        let mut doc = serde_json::json!({
            "version": SESSION_MANIFEST_VERSION,
            "session_id": SESSION,
            "state": "stopped",
            "owner_pid": 4242,
            "started_at": JOURNAL_START,
            "meta": { "library_root": other_lib.root().canonicalize().unwrap() },
        });
        match variant {
            "foreign_future" => doc["version"] = 999.into(),
            "mismatched" => doc["session_id"] = "other-session".into(),
            "own_no_library" => doc["meta"] = serde_json::json!({}),
            "own_no_meta" => {
                doc.as_object_mut().unwrap().remove("meta");
            }
            "own_current" => {
                doc["meta"]["library_root"] =
                    serde_json::json!(fx.lib.root().canonicalize().unwrap());
            }
            _ => {}
        }
        match variant {
            "missing" => {}
            "damaged" => fs::write(&manifest, b"{").unwrap(),
            _ => fs::write(&manifest, doc.to_string()).unwrap(),
        }
        let tmp = session.join(".session.json.tmp-999-0000abcd");
        fs::write(&tmp, b"replaced-journal-temp").unwrap();
        age(&tmp);

        let diag = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
        let expected_count = if variant == "own_current" { 2 } else { 1 };
        assert_eq!(diag.orphan_temp_files, expected_count, "variant {variant}");

        let swept = sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
        assert_eq!(swept, expected_count, "variant {variant}");
        assert_eq!(
            sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap(),
            0,
            "second sweep must be an idempotent no-op for variant {variant}"
        );
        assert!(
            !sibling_tmp.exists(),
            "healthy sibling journal must still be swept in variant {variant}"
        );
        if !tmp.is_file() {
            removed.push(variant);
        }
    }
    assert_eq!(removed, vec!["own_current"]);
}

#[cfg(unix)]
#[test]
fn orphan_temp_sweep_refuses_symlinked_templates_and_symlinked_journal_manifest() {
    use std::os::unix::fs::symlink;

    let fx = Fx::new();
    let other_lib = Library::open(fx.tmp.path().join("other-lib")).unwrap();
    let other_dir = other_lib.root().join("2026/04/other-meeting");
    fs::create_dir_all(&other_dir).unwrap();
    let other_temp = other_dir.join(".meeting.json.tmp-999-0000abcd");
    fs::write(&other_temp, b"library-b-temp").unwrap();
    age(&other_temp);

    // 1. Unpublished meeting folder in A with `templates` symlinked to B -> MUST NOT sweep B.
    let unpub = fx.lib.root().join("2026/04/unpublished-a");
    fs::create_dir_all(&unpub).unwrap();
    symlink(&other_dir, unpub.join(crate::paths::MEETING_TEMPLATES_DIR)).unwrap();

    // 2. Journal session whose `session.json` is a symlink to a valid manifest of A -> MUST NOT sweep.
    let real_own = fx.journal("real-own");
    let linked_session = fx.journal_root().join("symlinked-manifest-session");
    fs::create_dir_all(&linked_session).unwrap();
    symlink(
        real_own.join(SESSION_MANIFEST),
        linked_session.join(SESSION_MANIFEST),
    )
    .unwrap();
    let linked_temp = linked_session.join(".session.json.tmp-999-0000abce");
    fs::write(&linked_temp, b"symlink-manifest-temp").unwrap();
    age(&linked_temp);

    let diag = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(diag.orphan_temp_files, 0);
    assert_eq!(
        sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap(),
        0
    );
    assert_eq!(fs::read(&other_temp).unwrap(), b"library-b-temp");
    assert_eq!(fs::read(&linked_temp).unwrap(), b"symlink-manifest-temp");
}

#[test]
fn sweep_admitted_orphan_temps_revalidates_journal_ownership_under_lock() {
    for mutation in ["switch_to_other_library", "remove_manifest"] {
        let fx = Fx::new();
        let other_lib = Library::open(fx.tmp.path().join("other-lib")).unwrap();
        let session = fx.journal(SESSION);
        let temp = session.join(".session.json.tmp-999-0000abcd");
        fs::write(&temp, b"journal-temp").unwrap();
        age(&temp);

        let approved = diagnose(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
        assert_eq!(approved.orphan_temp_files, 1);

        // Mutate manifest ownership between lockless preview and locked sweep.
        let manifest_path = session.join(SESSION_MANIFEST);
        match mutation {
            "switch_to_other_library" => {
                let mut doc: serde_json::Value =
                    serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
                doc["meta"]["library_root"] =
                    serde_json::json!(other_lib.root().canonicalize().unwrap());
                fs::write(&manifest_path, doc.to_string()).unwrap();
            }
            "remove_manifest" => {
                fs::remove_file(&manifest_path).unwrap();
            }
            _ => unreachable!(),
        }

        let removed = sweep_admitted_orphan_temps(
            &fx.lib,
            &fx.data_dir(),
            &fx.probe,
            &approved.orphan_temp_targets,
        )
        .unwrap();
        assert_eq!(removed, 0, "mutation {mutation}");
        assert_eq!(
            fs::read(&temp).unwrap(),
            b"journal-temp",
            "temp must remain after {mutation}"
        );
    }
}

/// The test-only checkers, which name what they look for.
fn source_checks(file: &Path) -> bool {
    file.ends_with("broscribe-core/src/cleanup/source_checks.rs")
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The ownership rule is one type with one constructor
/// (`cleanup::Ownership::from_evidence`): no source of the workspace outside
/// `cleanup.rs` names one of its variants, so none can answer "another's"
/// without evidence or read "unknown" as "not mine".
#[test]
fn no_source_names_an_ownership_variant_outside_the_cleanup_module() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for krate in fs::read_dir(crates).unwrap() {
        let krate = krate.unwrap().path();
        for sub in ["src", "tests"] {
            if krate.join(sub).is_dir() {
                walk(&krate.join(sub), &mut files);
            }
        }
    }
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cleanup.rs");
    assert!(files.contains(&home), "the walk reaches the cleanup module");
    // Spelled from parts, so this file does not name them itself.
    let variants = ["Mine", "Another", "Unknown"].map(|v| format!("Ownership::{v}"));
    let mut found = Vec::new();
    for file in files.iter().filter(|f| **f != home && !source_checks(f)) {
        let text = fs::read_to_string(file).unwrap();
        for (n, line) in text.lines().enumerate() {
            for variant in &variants {
                if line.contains(variant.as_str()) {
                    found.push(format!("{}:{}: {variant}", file.display(), n + 1));
                }
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// Part 4: whose something is and what a job's holder may still do are
/// decided in `cleanup.rs` only. No function of the engine crates (core,
/// pipeline, CLI, agent) answers an ownership question with a Boolean —
/// except `queue::job_refers_to`, which lists a meeting's jobs from
/// `Ownership::names_target` and is banned on every cleanup path by
/// `cleanup::unchecked_inspections` — and none but the cleanup module and
/// the queue's bridge (`Queue::holder`) builds a holder answer or reads the
/// holder grace.
#[test]
fn no_boolean_ownership_helper_or_holder_rule_outside_the_cleanup_module() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for krate in [
        "broscribe-core",
        "broscribe-pipeline",
        "broscribe-cli",
        "broscribed",
    ] {
        walk(&crates.join(krate).join("src"), &mut files);
    }
    let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (cleanup_rs, queue_rs) = (home.join("cleanup.rs"), home.join("queue.rs"));
    assert!(files.contains(&cleanup_rs) && files.contains(&queue_rs));
    let words = [
        "refers_to",
        "works_on",
        "belongs",
        "owned_by",
        "of_session",
        "is_mine",
        "is_ours",
        "owns",
        "_owner",
        "ownership",
    ];
    // Spelled from parts, so this file does not name them itself.
    let holder_rule = [
        ["Holder", "::of("].concat(),
        ["REVOKED_HOLDER", "_GRACE"].concat(),
    ];
    let lease_clears = [
        [".lease", "=None"].concat(),
        [".lease", ".take("].concat(),
        [".lease", ".replace("].concat(),
    ];
    let mut found = Vec::new();
    for file in files
        .iter()
        .filter(|f| **f != cleanup_rs && !source_checks(f))
    {
        let text = fs::read_to_string(file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (n, line) in lines.iter().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            let compact: String = code.chars().filter(|ch| !ch.is_whitespace()).collect();
            for token in &lease_clears {
                if compact.contains(token.as_str()) {
                    found.push(format!("{}:{}: {token}", file.display(), n + 1));
                }
            }
            if *file != queue_rs {
                for token in &holder_rule {
                    if code.contains(token.as_str()) {
                        found.push(format!("{}:{}: {token}", file.display(), n + 1));
                    }
                }
            }
            let Some((_, rest)) = code.split_once("fn ") else {
                continue;
            };
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !words.iter().any(|w| name.contains(w)) {
                continue;
            }
            let signature: String = lines[n..]
                .iter()
                .take_while(|l| !l.contains('{') && !l.contains(';'))
                .chain(
                    lines[n..]
                        .iter()
                        .find(|l| l.contains('{') || l.contains(';')),
                )
                .copied()
                .collect();
            let listing = *file == queue_rs && name == "job_refers_to";
            if signature.contains("-> bool") && !listing {
                found.push(format!("{}:{}: fn {name} -> bool", file.display(), n + 1));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
}

/// A job record from a newer version (an unknown state) for `kind`/`key`:
/// valid JSON naming exactly its folder's job, unreadable as a job. Its
/// folder keeps a staged copy.
fn newer_version_record(fx: &Fx, kind: &str, key: &str, input: serde_json::Value) -> PathBuf {
    let id = JobId::for_key(kind, key);
    let dir = fx.queue().job_dir(&id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("job.json"),
        serde_json::json!({
            "id": id, "kind": kind, "key": key, "input": input, "state": "paused",
            "created_at": "2026-11-16T10:00:00Z", "updated_at": "2026-11-16T10:00:00Z",
        })
        .to_string(),
    )
    .unwrap();
    fs::write(dir.join("audio.wav"), b"synthetic staged audio").unwrap();
    dir
}

/// The record job and its unpublished attempt of a discarded session.
fn unpublished_attempt(fx: &Fx) -> (JobId, PathBuf, PathBuf) {
    let journal = fx.journal_in(SESSION, "stopped", 4242, "2026-11-16T10:00:00Z");
    let job = fx.enqueue(
        "record-final",
        SESSION,
        serde_json::json!({ "session_id": SESSION, "journal_dir": journal }),
    );
    let owner = fx.queue().job_dir(&job).join(RECORD_MEETING_ID_FILE);
    fx.queue()
        .write_metadata(&job, RECORD_MEETING_ID_FILE, b"m-00abcd\n")
        .unwrap();
    // The attempt reserved m-00abcd, made its folder and placed its audio,
    // and failed before saving the meeting.
    let reserved = mid("m-00abcd");
    fx.adopt(SESSION, &reserved);
    let folder = fx
        .lib
        .root()
        .join("2026")
        .join("11")
        .join("2026-11-16-1000-untitled-00abcd");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("audio.m4a"), b"aac!").unwrap();
    fx.list_meeting(&reserved, &folder, ledger::Kind::Folder);
    fx.list_meeting(
        &reserved,
        &folder.join("audio.m4a"),
        ledger::Kind::Recording,
    );
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    (job, owner, folder.join("audio.m4a"))
}

// ---- the file ledger (round 35) ----

#[test]
fn r61_discard_checks_each_staged_job_file() {
    let fx = Fx::new();
    let (job, owner, _) = unpublished_attempt(&fx);
    let dir = owner.parent().unwrap();
    let owned = dir.join("audio.owned.wav");
    let restored = dir.join("audio.restored.wav");
    for path in [&owned, &restored] {
        fs::write(path, b"synthetic staging").unwrap();
    }
    fx.lib
        .write(|tx| fx.queue().record_owned_file(tx, &job, &owned))
        .unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(report.left_in_place.contains(&cleanup::LeftItem {
        path: restored.clone(),
        reason: cleanup::Left::Unlisted,
    }));
    assert!(!owned.exists() && restored.is_file());
}

/// Meeting `id`'s owned recording as an import places it: written and
/// listed in its ledger.
fn placed_audio(fx: &Fx, id: &MeetingId, bytes: &[u8]) -> PathBuf {
    let audio = fx.dir(id).join("audio.m4a");
    fs::write(&audio, bytes).unwrap();
    fx.list_meeting(id, &audio, ledger::Kind::Recording);
    fx.lib
        .write(|tx| {
            let meeting = tx.update_meeting(id, |meeting| {
                let recording = meeting.recording.as_mut().unwrap();
                recording.sha256 = schema::sha256_hex(bytes);
                recording.bytes = bytes.len() as u64;
                Ok(())
            })?;
            Index::open(tx.root())?.upsert_meeting(tx, &meeting)
        })
        .unwrap();
    audio
}

#[test]
fn r41_invalid_ledgers_block_preview_commit_and_sharing() {
    use ledger::{Entry, Kind, Ledger, Mark, Store};

    let mut failures = Vec::new();
    for kind in [
        Kind::Folder,
        Kind::Record,
        Kind::Recording,
        Kind::Sidecar,
        Kind::Job,
        Kind::PlaybackCache,
        Kind::Journal,
    ] {
        // A link on the way is no damage: it leaves only its own entries
        // in place (r43_a_link_affects_only_the_entries_through_it).
        for invalid in ["absolute", "parent", "version", "mark"] {
            let fx = Fx::new();
            let m = meeting("m-00000a", Handling::Copy, "audio.m4a");
            fx.save(&m);
            let audio = placed_audio(&fx, &m.id, b"owned audio");
            let root = fx.lib.root();
            let store = match kind {
                Kind::PlaybackCache => Store::cache(&fx.cache(), root),
                Kind::Journal => Store::journal(&fx.journal_root(), root),
                _ => Store::library(root),
            };
            let owner = Owner::Meeting(m.id.clone());
            let file = store.file(&owner);
            let mut ledger = store
                .read(&owner)
                .unwrap()
                .unwrap_or_else(|| Ledger::new(owner));
            let outside = fx.tmp.path().join("outside");
            let relative = match kind {
                Kind::Job => PathBuf::from(".queue/j-0000000000000001"),
                Kind::Journal => PathBuf::from(SESSION),
                Kind::PlaybackCache => PathBuf::from("playback/item.wav"),
                // Each in its own place, so only the invalid form rejects it.
                _ => {
                    let own = fx.dir(&m.id).strip_prefix(root).unwrap().to_owned();
                    match kind {
                        Kind::Folder => own.join("templates"),
                        Kind::Record => own.join("templates/notes.md"),
                        _ => own.join("item"),
                    }
                }
            };
            if kind == Kind::Journal && !ledger.sessions.iter().any(|s| s == SESSION) {
                ledger.sessions.push(SESSION.into());
            }
            let target = outside.join(&relative);
            let folder = matches!(kind, Kind::Folder | Kind::Job | Kind::Journal);
            let sentinel = if folder {
                target.join("keep")
            } else {
                target.clone()
            };
            fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
            fs::write(&sentinel, b"outside data").unwrap();
            fs::create_dir_all(store.base()).unwrap();
            let path = match invalid {
                "absolute" => target.clone(),
                "parent" => store
                    .base()
                    .strip_prefix(fx.tmp.path())
                    .unwrap()
                    .components()
                    .fold(PathBuf::new(), |p, _| p.join(".."))
                    .join(target.strip_prefix(fx.tmp.path()).unwrap()),
                _ => relative,
            };
            let mark = match (invalid, kind) {
                ("mark", Kind::Folder) => Mark::Rewritten,
                ("mark", _) | (_, Kind::Folder) => Mark::Folder,
                (_, Kind::Record) => Mark::Rewritten,
                (_, Kind::Job) => Mark::Job {
                    id: "j-0000000000000001".into(),
                    journal: None,
                },
                (_, Kind::Journal) => Mark::Capture {
                    session: SESSION.into(),
                    started_at: "2026-11-02T10:00:00Z".into(),
                    library: None,
                },
                _ => ledger::file_mark(&target).unwrap(),
            };
            ledger.entries.push(Entry {
                path,
                kind,
                mark,
                recording_sha256: None,
                file_id: None,
                visual_lifetime: None,
                visual_approval: None,
                visual_expired: None,
                legacy: Some(false),
            });
            if invalid == "version" {
                ledger.version += 1;
            }
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, serde_json::to_vec(&ledger).unwrap()).unwrap();

            let index_rejected = store.read(&Owner::Meeting(m.id.clone())).is_err();
            let preview = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
            let result = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
            let advice = if matches!(kind, Kind::PlaybackCache | Kind::Journal) {
                cleanup::MEETING_LEDGER_ADVICE
            } else {
                cleanup::LEGACY_MEETING_LEDGER_ADVICE
            };
            let restore = [&preview, &result].into_iter().all(|report| {
                report.pending.as_ref().is_some_and(|pending| {
                    pending.advice == advice
                        && pending
                            .items
                            .iter()
                            .any(|item| item.path == file && item.reason == Doubt::RestoreLedger)
                }) && report.files_removed == 0
            });
            if !(index_rejected && restore && audio.is_file() && sentinel.is_file()) {
                failures.push(format!("{kind:?}/{invalid}: index rejected={index_rejected}, restore advice={restore}, owned kept={}, outside kept={}", audio.is_file(), sentinel.is_file()));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A recording moved to another disk and linked back, at the file or at a
/// folder on the way, affects only the entries through the link: renaming
/// the meeting still works, another meeting deletes as usual, and deleting
/// this one leaves the link and the moved file in place and reports them.
#[test]
#[cfg(unix)]
fn r43_a_link_affects_only_the_entries_through_it() {
    for linked in ["recording", "folder on the way"] {
        let fx = Fx::new();
        let path = match linked {
            "recording" => "audio.m4a",
            _ => "tracks/audio.m4a",
        };
        let a = meeting("m-00000a", Handling::Copy, path);
        fx.save(&a);
        let audio = fx.dir(&a.id).join(path);
        fs::create_dir_all(audio.parent().unwrap()).unwrap();
        fs::write(&audio, b"synthetic recording of a").unwrap();
        fx.list_meeting(&a.id, &audio, ledger::Kind::Recording);
        let b = meeting("m-00000b", Handling::Copy, "audio.m4a");
        fx.save(&b);
        let audio_b = placed_audio(&fx, &b.id, b"synthetic recording of b");
        let moved = fx.tmp.path().join("other-disk");
        fs::create_dir_all(&moved).unwrap();
        let link = match linked {
            "recording" => audio.clone(),
            _ => audio.parent().unwrap().to_owned(),
        };
        let target = moved.join(link.file_name().unwrap());
        fs::rename(&link, &target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        fx.lib
            .write(|tx| {
                tx.update_meeting(&a.id, |m| {
                    m.title = Some("Renamed planning".into());
                    Ok(())
                })
                .map(|_| ())
            })
            .unwrap_or_else(|e| panic!("{linked}: rename: {e}"));

        let other = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &b.id).unwrap();
        assert_eq!(other.state, DeleteState::Deleted, "{linked}: {other:?}");
        assert!(!audio_b.exists(), "{linked}");

        let preview = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
        let own = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
        for report in [&preview, &own] {
            assert!(report.pending.is_none(), "{linked}: {report:?}");
            assert!(
                left(report).contains(&(audio.clone(), cleanup::Left::Changed)),
                "{linked}: {report:?}"
            );
        }
        assert_eq!(own.state, DeleteState::Deleted, "{linked}: {own:?}");
        assert!(
            fs::symlink_metadata(&link).unwrap().is_symlink(),
            "{linked}"
        );
        assert!(moved.join(path).exists(), "{linked}");
    }
}

fn left(report: &DeleteReport) -> Vec<(PathBuf, cleanup::Left)> {
    report
        .left_in_place
        .iter()
        .map(|item| (item.path.clone(), item.reason.clone()))
        .collect()
}

/// A file whose fingerprint no longer matches, and a file no ledger of the
/// meeting lists, are never deleted: the deletion completes and lists them
/// as left in place; the folder that holds them stays.
#[test]
#[cfg(unix)]
fn r35_a_changed_or_unlisted_file_is_left_in_place_and_reported() {
    type Setup = fn(&Fx, &Meeting) -> (PathBuf, cleanup::Left);
    let cases: Vec<(&str, Setup)> = vec![
        ("recording changed since it was placed", |fx, m| {
            let audio = fx.dir(&m.id).join("audio.m4a");
            fs::write(&audio, b"the person's own edit").unwrap();
            (audio, cleanup::Left::Changed)
        }),
        ("playback cache replaced", |fx, m| {
            let cache = populated_playback(&fx.cache(), m);
            fs::remove_file(&cache).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(&cache)
                .status()
                .unwrap();
            assert!(made.success());
            (cache, cleanup::Left::Changed)
        }),
        ("a file the person put in the meeting folder", |fx, m| {
            let notes = fx.dir(&m.id).join("notes.txt");
            fs::write(&notes, b"the person's notes").unwrap();
            (notes, cleanup::Left::Unlisted)
        }),
        ("a listed job folder now holding another job", |fx, m| {
            let job = fx.enqueue(
                "reprocess",
                m.id.as_str(),
                serde_json::json!({ "meeting_id": m.id }),
            );
            let dir = fx.queue().job_dir(&job);
            let other = fx.enqueue("enrich", "m-000777", serde_json::json!({}));
            fs::copy(
                fx.queue().job_dir(&other).join("job.json"),
                dir.join("job.json"),
            )
            .unwrap();
            (dir, cleanup::Left::Changed)
        }),
    ];
    for (name, setup) in cases {
        let fx = Fx::new();
        let (m, _) = populated(&fx, Handling::Copy);
        let (path, why) = setup(&fx, &m);
        let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_eq!(report.state, DeleteState::Deleted, "{name}: {report:?}");
        assert!(
            left(&report).contains(&(path.clone(), why)),
            "{name}: {report:?}"
        );
        assert!(fs::symlink_metadata(&path).is_ok(), "{name}: never deleted");
        assert!(!fx.lib.meeting_exists(&m.id).unwrap(), "{name}");
        if path.starts_with(fx.lib.root().join("2026")) {
            let folder = path.parent().unwrap();
            assert!(folder.is_dir(), "{name}: its folder stays");
            assert!(left(&report).contains(&(folder.into(), cleanup::Left::NotEmpty)));
        }
    }
}

#[test]
fn r39_moving_a_damaged_ledger_aside_does_not_readopt_replacement_audio() {
    let fx = Fx::new();
    let m = meeting("m-00000a", Handling::Move, "audio.m4a");
    fx.save(&m);
    let audio = placed_audio(&fx, &m.id, b"recorded");
    fs::write(&audio, b"replacement recording").unwrap();
    let book = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(m.id.clone()));
    fs::write(&book, b"incomplete ledger").unwrap();
    let first = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(first.pending.is_some() && audio.is_file(), "{first:?}");
    fs::rename(book, fx.tmp.path().join("set-aside-ledger")).unwrap();
    let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(audio.is_file(), "{retry:?}");
}

#[test]
fn r41_renamed_meeting_keeps_the_original_audio_mark() {
    for (changed, migrate) in [(true, false), (true, true), (false, true)] {
        let fx = Fx::new();
        let m = meeting("m-00000a", Handling::Move, "audio.m4a");
        fx.save(&m);
        let original = placed_audio(&fx, &m.id, b"recorded");
        let from = original.parent().unwrap();
        let to = from.with_file_name("2026-11-02-1000-restored-00000a");
        fs::rename(from, &to).unwrap();
        let audio = to.join("audio.m4a");
        if changed {
            fs::write(&audio, b"personal replacement").unwrap();
        }
        if migrate {
            fs::remove_file(fx.lib.root().join(ledger::LIBRARY_DIR).join(".migrated")).unwrap();
        }
        let preview = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        let result = delete_meeting_with_actions(
            &fx.lib,
            &fx.probe,
            &fx.opts(),
            &m.id,
            Some(preview.preview_confirmation.as_ref().unwrap()),
            DeleteActionChoice::default(),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(result.state, DeleteState::Deleted, "{result:?}");
        assert_eq!(audio.exists(), changed, "{result:?}");
        if changed {
            assert!(left(&result).contains(&(audio, cleanup::Left::Changed)));
        }
    }
}

#[test]
fn r41_rename_with_a_reused_folder_keeps_both_recordings() {
    let fx = Fx::new();
    let m = meeting("m-00000a", Handling::Move, "audio.m4a");
    fx.save(&m);
    let original = placed_audio(&fx, &m.id, b"recorded");
    let from = original.parent().unwrap();
    let to = from.with_file_name("2026-11-02-1000-restored-00000a");
    fs::rename(from, &to).unwrap();
    fs::create_dir(from).unwrap();
    fs::write(&original, b"a different recording").unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    assert_eq!(fs::read(original).unwrap(), b"a different recording");
    assert_eq!(fs::read(to.join("audio.m4a")).unwrap(), b"recorded");
}

fn damaged_meeting_ledger(fx: &Fx) -> (Meeting, PathBuf, PathBuf, Vec<u8>) {
    let m = meeting("m-00000a", Handling::Move, "audio.m4a");
    fx.save(&m);
    let audio = placed_audio(fx, &m.id, b"recorded");
    fs::write(&audio, b"personal replacement").unwrap();
    let book = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(m.id.clone()));
    let original = fs::read(&book).unwrap();
    fs::write(&book, b"incomplete ledger").unwrap();
    (m, audio, book, original)
}

#[test]
fn r41_jobs_cannot_replace_the_ledger_needed_for_repair() {
    use crate::queue::{ENRICH_KIND, PLAYBACK_KIND, REPROCESS_KIND};

    for kind in [ENRICH_KIND, PLAYBACK_KIND, REPROCESS_KIND] {
        let fx = Fx::new();
        let (m, audio, book, original) = damaged_meeting_ledger(&fx);
        let first = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert!(first.pending.is_some() && audio.is_file(), "{first:?}");
        fs::rename(&book, fx.tmp.path().join("set-aside-ledger")).unwrap();
        let job = if kind == PLAYBACK_KIND {
            crate::ops::enqueue_playback_cache(&fx.lib, &m.id, &schema::sha256_hex(b"recorded"))
                .unwrap()
        } else {
            fx.enqueue(kind, m.id.as_str(), serde_json::json!({"meeting_id": m.id}))
        };
        assert!(fx.queue().get(&job).is_ok());
        let ledger: ledger::Ledger = crate::fsutil::read_json(&book).unwrap();
        let job_path = Path::new(crate::paths::QUEUE_DIR).join(job.as_str());
        assert!(
            ledger.entries.iter().any(|entry| entry.path == job_path),
            "missing job {job} in recreated ledger"
        );
        assert!(
            ledger
                .entries
                .iter()
                .all(|entry| entry.kind == ledger::Kind::Job)
        );

        let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_ledger_repair(&retry, &book);
        assert_eq!(fs::read(&audio).unwrap(), b"personal replacement");

        fs::write(&book, original).unwrap();
        let repaired = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_eq!(repaired.state, DeleteState::Deleted, "{repaired:?}");
        assert!(left(&repaired).contains(&(audio, cleanup::Left::Changed)));
    }
}

#[test]
fn r41_recording_repair_blocks_deletion_of_the_whole_meeting() {
    let fx = Fx::new();
    let (m, audio, book, _) = damaged_meeting_ledger(&fx);
    fx.lib
        .write(|tx| {
            let dir = fx.dir(&m.id);
            let stores = stores(&fx.lib, Some(&fx.cache()), Some(&fx.journal_root()));
            let (removal, _) = plan_recording_removal(&fx.probe, &stores, &m, (&fx.lib, &dir));
            let pending = removal.pending().unwrap();
            assert_eq!(pending.target, Target::Recording(m.id.clone()));
            cleanup::put_pending(tx, &pending)?;
            Ok(())
        })
        .unwrap();
    fs::rename(&book, fx.tmp.path().join("set-aside-ledger")).unwrap();
    let result = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_ledger_repair(&result, &book);
    assert_eq!(fs::read(audio).unwrap(), b"personal replacement");
}

fn dismiss_request(fx: &Fx, report: &DeleteReport) {
    let entry = report.pending.clone().unwrap();
    fx.lib.write(|tx| cleanup::dismiss(tx, &entry)).unwrap();
    assert!(cleanup::pending_entries(fx.lib.root()).unwrap().is_empty());
}

/// Astra A / Fable r30 #6: dismissing the request withdraws consent only;
/// the damaged ledger's repair outlives it, also for a preview with
/// migration run again.
#[test]
fn r43_dismissed_repair_request_keeps_replacement_audio() {
    for migrate in [false, true] {
        let fx = Fx::new();
        let (m, audio, book, _) = damaged_meeting_ledger(&fx);
        let first = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_ledger_repair(&first, &book);
        fs::rename(&book, fx.tmp.path().join("set-aside-ledger")).unwrap();
        dismiss_request(&fx, &first);
        if migrate {
            fs::remove_file(fx.lib.root().join(ledger::LIBRARY_DIR).join(".migrated")).unwrap();
        }
        let preview = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert!(preview.preview_confirmation.is_none(), "{preview:?}");
        let again = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        assert_ledger_repair(&again, &book);
        assert_eq!(fs::read(&audio).unwrap(), b"personal replacement");
    }
}

/// Restoring the original ledger clears the obligation, and the deletion
/// that then runs takes the obligation's record with the ledger.
#[test]
fn r43_restoring_the_original_ledger_clears_the_obligation() {
    let fx = Fx::new();
    let (m, audio, book, original) = damaged_meeting_ledger(&fx);
    let first = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_ledger_repair(&first, &book);
    let marker = ledger::repair_file(&book);
    assert!(marker.is_file());
    fs::rename(&book, fx.tmp.path().join("set-aside-ledger")).unwrap();
    dismiss_request(&fx, &first);
    crate::ops::enqueue_playback_cache(&fx.lib, &m.id, &schema::sha256_hex(b"recorded")).unwrap();
    assert!(marker.is_file(), "a job-only ledger does not restore it");

    fs::write(&book, original).unwrap();
    let repaired = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(repaired.state, DeleteState::Deleted, "{repaired:?}");
    assert!(left(&repaired).contains(&(audio.clone(), cleanup::Left::Changed)));
    assert!(audio.is_file());
    assert!(!book.exists() && !marker.exists());
}

fn assert_ledger_repair(report: &DeleteReport, book: &Path) {
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    assert!(
        report
            .pending
            .as_ref()
            .unwrap()
            .items
            .iter()
            .any(|item| { item.path == book && item.reason == Doubt::RestoreLedger }),
        "{report:?}"
    );
}

/// A file no ledger lists is never deleted by any removal: a reference
/// into the playback cache that an older version saved (R27A-4) survives
/// deleting the meeting whose recording has that hash, and deleting its
/// own recording.
#[test]
fn r35_an_unlisted_cache_file_is_never_deleted() {
    let fx = Fx::new();
    let (a, _) = populated(&fx, Handling::Copy);
    // B references a cache-shaped file nobody listed.
    let wav = ops::playback_cache_path(&fx.cache(), &a.recording.as_ref().unwrap().sha256);
    fs::write(&wav, b"the only source of b").unwrap();
    let mut b = meeting("m-00000b", Handling::Reference, "");
    b.recording.as_mut().unwrap().path = wav.clone();
    fx.save(&b);
    for id in [&a.id, &b.id] {
        let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), id).unwrap();
        assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
        assert!(wav.is_file());
    }
}

/// Each profile removes only its own cache entries for the target: a copy
/// in another profile's cache (listed in that profile's ledgers) stays.
#[test]
fn r35_a_deletion_takes_only_this_profiles_caches() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let other = fx.tmp.path().join("other-profile-cache");
    let theirs = populated_playback(&other, &m);
    fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    fs::write(&theirs, b"wav").unwrap();
    ledger::Store::cache(&other, fx.lib.root())
        .record(
            &ledger::Owner::Meeting(m.id.clone()),
            &theirs,
            ledger::Kind::PlaybackCache,
        )
        .unwrap();
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!populated_playback(&fx.cache(), &m).exists());
    assert!(theirs.is_file());
}

fn clear_live_mic_turn(fx: &Fx) {
    use crate::live_identity::{LiveAction, LiveRange, NewDecision, record_decision};

    fx.lib
        .write(|tx| {
            record_decision(
                tx,
                SESSION,
                NewDecision {
                    turn_id: "mic-0".into(),
                    epoch: 0,
                    turn_revision: 1,
                    action: LiveAction::Clear,
                    person_id: None,
                    range: LiveRange {
                        track: "mic".into(),
                        from_sample: 0,
                        to_sample: 16_000,
                        from: None,
                        to: None,
                    },
                },
            )
        })
        .unwrap();
}

/// R27A-2: a pending discard never takes a different capture restored at
/// the same journal path — here one that started 333 ms later with other
/// audio. Its ledger recorded the capture it authorized.
#[test]
fn r75_discard_retry_keeps_a_restored_live_sidecar() {
    use crate::live_identity::sidecar_path;

    let fx = Fx::new();
    fx.journal(SESSION);
    fx.lib
        .write(|tx| replace_discard_intent(tx, &fx.journal_root(), SESSION, false))
        .unwrap();
    let first = discard_session(
        &fx.lib,
        &fx.probe,
        &fx.opts(),
        SESSION,
        CaptureOwnership::Agent { live: true },
    )
    .unwrap();
    assert!(first.pending.is_some());

    clear_live_mic_turn(&fx);
    let path = sidecar_path(fx.lib.root(), SESSION).unwrap();
    let bytes = fs::read(&path).unwrap();
    let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(retry.complete, "{retry:?}");
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(
        retry.left_in_place,
        [cleanup::LeftItem {
            path,
            reason: cleanup::Left::Changed
        }]
    );
}

#[test]
fn r75_forget_person_skips_unrelated_foreign_live_sidecars() {
    use crate::live_identity::{LiveSidecar, sidecar_path};

    let fx = Fx::new();
    let id = fx.person("p-000001", "Synthetic Example", Vec::new());
    let path = sidecar_path(fx.lib.root(), SESSION).unwrap();
    let empty = sidecar_path(fx.lib.root(), "session-empty").unwrap();
    fs::create_dir(path.parent().unwrap()).unwrap();
    fsutil::write_json_atomic(&path, &LiveSidecar::new("session-other")).unwrap();
    fs::write(&empty, []).unwrap();
    let bytes = fs::read(&path).unwrap();

    let outcome = ops::with_index(&fx.lib, |tx, index| {
        ops::forget_person(tx, index, id.as_str())
    })
    .unwrap();
    assert!(outcome.person_deleted);
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read(empty).unwrap(), b"");
}

#[test]
fn r35_a_discard_retry_leaves_a_replacement_capture_in_place() {
    for requested_before_the_job in [false, true] {
        let fx = Fx::new();
        let journal = fx.journal(SESSION);
        if requested_before_the_job {
            write_discard_intent(&fx.journal_root(), SESSION).unwrap();
        }
        let job = fx.enqueue(
            "record-provisional",
            &format!("{SESSION}@1"),
            serde_json::json!({ "session_id": SESSION, "journal_dir": journal }),
        );
        let running = fx.claim(&job);
        if !requested_before_the_job {
            write_discard_intent(&fx.journal_root(), SESSION).unwrap();
        }
        let first = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert!(first.pending.is_some(), "{first:?}");
        running.fail(&fx.lib, "synthetic: discarded").unwrap();
        running.release(&fx.lib).unwrap();
        // The journal was moved aside and another capture restored there.
        fs::rename(&journal, fx.tmp.path().join("set-aside")).unwrap();
        fs::create_dir_all(journal.join("mic")).unwrap();
        fs::write(
            journal.join(SESSION_MANIFEST),
            serde_json::json!({
                "version": SESSION_MANIFEST_VERSION, "session_id": SESSION, "state": "stopped", "owner_pid": 4242,
                "started_at": "2026-11-02T10:00:00.333Z",
                "meta": { "library_root": fx.lib.root().canonicalize().unwrap() },
            })
            .to_string(),
        )
        .unwrap();
        fs::write(journal.join("mic").join("000000.f32"), [7u8; 16]).unwrap();
        let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert!(retry.complete, "{retry:?}");
        assert_eq!(
            serde_json::to_value(&retry).unwrap()["left_in_place"],
            serde_json::json!([{ "path": journal, "reason": "changed" }])
        );
        assert!(
            journal.join("mic").join("000000.f32").is_file(),
            "the replacement stays"
        );
        assert!(fx.queue().get(&job).is_err(), "the session's own job went");
    }
}

#[test]
fn r41_discard_live_wait_leaves_the_replacement_capture() {
    for journal_only in [false, true] {
        let fx = Fx::new();
        let journal = fx.journal(SESSION);
        let path = journal.join(SESSION_MANIFEST);
        let mut manifest: serde_json::Value = fsutil::read_json(&path).unwrap();
        if journal_only {
            manifest["meta"] = serde_json::json!({});
            fsutil::write_json_atomic(&path, &manifest).unwrap();
            write_legacy_discard_intent(&fx.journal_root(), SESSION).unwrap();
        } else {
            write_discard_intent(&fx.journal_root(), SESSION).unwrap();
        }
        let waiting = discard_session(
            &fx.lib,
            &fx.probe,
            &fx.opts(),
            SESSION,
            CaptureOwnership::Agent { live: true },
        )
        .unwrap();
        assert!(waiting.pending.is_some());

        manifest["started_at"] = "2026-11-02T10:00:00.333Z".into();
        manifest["meta"]["library_root"] = serde_json::json!(fx.lib.root());
        fsutil::write_json_atomic(&path, &manifest).unwrap();
        let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
        assert!(retry.complete, "{retry:?}");
        assert_eq!(retry.left_in_place.len(), 1, "{retry:?}");
        assert_eq!(retry.left_in_place[0].reason, cleanup::Left::Changed);
        assert_eq!(retry.left_in_place[0].path, journal);
        assert!(path.is_file());
        assert!(!publication_blocked(fx.lib.root(), &journal, SESSION));
    }
}

#[test]
fn r41_first_migration_preserves_an_existing_capture_mark() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let stores = Stores::of(fx.lib.root(), None, Some(&fx.journal_root()));
    let store = stores.journal.as_ref().unwrap();
    let owner = Owner::Session(SESSION.into());
    let original = store.read(&owner).unwrap().unwrap().entries;
    let path = journal.join(SESSION_MANIFEST);
    let mut manifest: serde_json::Value = fsutil::read_json(&path).unwrap();
    manifest["started_at"] = "2026-11-02T10:00:00.333Z".into();
    fsutil::write_json_atomic(&path, &manifest).unwrap();

    fx.lib
        .write(|tx| ledger::migrate_profile(tx.library(), &stores))
        .unwrap();
    assert_eq!(store.read(&owner).unwrap().unwrap().entries, original);
}

#[test]
fn r43_discard_keeps_the_manifest_until_the_tracks_are_gone() {
    let mut fx = Fx::new();
    let data_dir = fx.data_dir();
    fx.lib = fx.lib.with_cleanup_profile(&data_dir);
    let journal = fx.journal(SESSION);
    let sys = journal.join("sys");
    fs::create_dir(&sys).unwrap();
    let audio = sys.join("000000.f32");
    fs::write(&audio, b"synthetic system audio").unwrap();
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();
    let mut removal = Removal::new(Target::Session(SESSION.into()), None, &journal);
    removal.folder_in(&fx.journal_root(), &journal);
    removal.fence_capture(
        &journal,
        Some(discard_capture_mark(&journal).unwrap()),
        None,
    );
    // Simulate a file changing between the plan and the system-track unlink.
    fs::write(&audio, b"changed synthetic system audio").unwrap();
    let result = fx
        .lib
        .write(|tx| {
            cleanup::fenced(fx.lib.root(), || {
                cleanup::remove(tx, cleanup::decide(|| Ok(removal))?, |_| Ok(()))
            })
        })
        .unwrap();
    assert!(result.pending().is_some());
    assert!(journal.join(SESSION_MANIFEST).is_file());
    assert!(audio.is_file());

    fs::remove_file(journal.join(SESSION_MANIFEST)).unwrap();
    let retry = || discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert_eq!(retry().left_in_place[0].reason, cleanup::Left::Changed);
    assert!(audio.is_file());
    fs::write(&audio, b"synthetic system audio").unwrap();
    assert!(retry().complete);
    assert!(!journal.exists());
}

#[test]
fn r43_old_discard_requests_ask_to_confirm_the_listed_journal() {
    check_old_discard_confirmation(false, true);
    check_old_discard_confirmation(true, true);
}

#[test]
fn r58_legacy_discard_reveals_folder_only_to_owner() {
    check_old_discard_confirmation(false, false);
    check_old_discard_confirmation(true, false);
}

fn check_old_discard_confirmation(journal_only: bool, listed: bool) {
    let mut fx = Fx::new();
    let data_dir = fx.data_dir();
    fx.lib = fx.lib.with_cleanup_profile(&data_dir);
    let root = fx.journal_root();
    let journal = fx.journal(SESSION);
    let store = ledger::Store::journal(&root, fx.lib.root());
    if !listed {
        fs::remove_file(store.file(&Owner::Session(SESSION.into()))).unwrap();
    }
    let path = discard_intent_path(&root, SESSION).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fsutil::write_json_atomic(
        &path,
        &serde_json::json!({
            "session_id": SESSION, "created_at": schema::now(), "journal_only": journal_only,
        }),
    )
    .unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    let pending = report.pending.unwrap();
    assert!(journal.is_dir());
    assert!(pending.can_keep_discard());
    if !listed {
        assert!(pending.is_legacy_capture(), "{pending:?}");
        assert!(!pending.needs_discard_confirmation(), "{pending:?}");
        assert_eq!(pending.legacy_capture_folder(), Some(journal.as_path()));
        let msg = pending.message();
        assert!(msg.contains(cleanup::LEGACY_AUDIO_LEFT_MESSAGE), "{msg}");
        assert!(msg.contains("Keep recording"), "{msg}");
        assert!(!msg.contains("Review discard"), "{msg}");
        let snap = crate::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        let row_id = format!("cleanup-{}", pending.target.key());
        let row = snap.items.iter().find(|item| item.id == row_id).unwrap();
        assert!(
            !row.actions
                .iter()
                .any(|action| action.verb == crate::activity::ActivityVerb::Retry),
            "uncompletable Review discard / Try again must not be offered: {row:?}"
        );
        assert!(
            row.actions
                .iter()
                .any(|action| action.verb == crate::activity::ActivityVerb::Cancel),
            "Keep recording must stay offered: {row:?}"
        );
        assert_eq!(
            snap.cleanup_details
                .get(&row_id)
                .and_then(|d| d.folder.as_deref()),
            Some(journal.as_path())
        );
        let other = fx
            .lib
            .clone()
            .with_cleanup_profile(&fx.tmp.path().join("other"));
        let foreign = crate::activity::snapshot(&other, &fx.probe, schema::now()).unwrap();
        assert_eq!(foreign.cleanup_details[&row_id].folder, None);
        assert_eq!(report.left_in_place[0].path, journal);
        assert_eq!(report.left_in_place[0].reason, cleanup::Left::LegacyAudio);
        assert!(journal.is_dir() && publication_blocked(fx.lib.root(), &journal, SESSION));
        let retry_confirm = discard_session_checked(
            &fx.lib,
            &fx.probe,
            &fx.opts(),
            SESSION,
            AGENT_IDLE,
            DiscardConsent::Confirm("unlisted"),
            || Ok(()),
        );
        assert!(retry_confirm.is_err());
        assert!(journal.join("mic/000000.f32").is_file());
        return;
    }
    for words in [pending.message(), pending.details()] {
        assert!(words.contains("Review discard"), "{words}");
        assert!(words.contains("Keep recording"), "{words}");
        assert!(!words.contains("Review discard…"), "{words}");
    }
    let retry = |consent| {
        discard_session_checked(
            &fx.lib,
            &fx.probe,
            &fx.opts(),
            SESSION,
            AGENT_IDLE,
            consent,
            || Ok(()),
        )
    };
    let reviewed = retry(DiscardConsent::Review).unwrap();
    let preview = reviewed.preview.unwrap();
    let audio = journal.join("mic/000000.f32");
    assert!(preview.files.contains(&audio));
    fs::write(&audio, b"changed synthetic mic audio").unwrap();
    let stale = retry(DiscardConsent::Confirm(&preview.token)).unwrap_err();
    assert_eq!(stale.code(), crate::confirmation::CHANGED_CODE);
    assert!(audio.is_file());
    fs::write(&audio, [0u8; 16]).unwrap();
    assert!(
        retry(DiscardConsent::Confirm(&preview.token))
            .unwrap()
            .complete
    );
    assert!(!journal.exists());
}

#[test]
fn r41_an_unbound_legacy_intent_never_adopts_the_current_journal() {
    let fx = Fx::new();
    let root = fx.journal_root();
    let journal = fx.journal(SESSION);
    let path = discard_intent_path(&root, SESSION).unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let intent = serde_json::json!({"session_id": SESSION, "created_at": schema::now(), "journal_only": true});
    fsutil::write_json_atomic(&path, &intent).unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(!report.complete, "{report:?}");
    assert_eq!(report.left_in_place[0].reason, cleanup::Left::Unlisted);
    assert!(journal.is_dir() && publication_blocked(fx.lib.root(), &journal, SESSION));
}

/// Neon r27: a "Process now" job that never recorded a meeting ID (a
/// silent pass, one that finished out of order or after the final one)
/// never blocks deleting the saved recording: its folder is in the
/// session's ledger, the meeting's since publication.
#[test]
fn r35_a_record_job_without_a_meeting_id_never_blocks_deletion() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let input = serde_json::json!({ "session_id": SESSION, "journal_dir": journal });
    let provisional = fx.enqueue("record-provisional", &format!("{SESSION}@1"), input.clone());
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let late = fx.enqueue("record-provisional", &format!("{SESSION}@2"), input);
    let final_job = fx.reserve_recording("record-final", SESSION, &journal, &m.id);
    // The final job removed the journal on success.
    fs::remove_dir_all(&journal).unwrap();
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(plan.pending.is_none(), "{plan:?}");
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(report.pending.is_none(), "{report:?}");
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    for job in [&provisional, &late, &final_job] {
        assert!(fx.queue().get(job).is_err(), "{job} left");
    }
}

/// What an older version left, as the upgrade finds it: the stores of
/// ledgers wiped, then the first write migrates.
fn forget_ledgers(fx: &Fx) {
    for dir in [
        fx.lib.root().join(ledger::LIBRARY_DIR),
        fx.cache().join(ledger::CACHE_DIR),
        fx.journal_root().join(ledger::JOURNAL_DIR),
    ] {
        if dir.exists() {
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
fn r39_a_job_only_ledger_does_not_hide_a_legacy_meeting() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let dir = fx.dir(&m.id);
    fs::write(dir.join("audio.m4a"), b"legacy recording").unwrap();
    let store = ledger::Store::library(fx.lib.root());
    fs::remove_file(store.file(&Owner::Meeting(m.id.clone()))).unwrap();
    let job = fx.enqueue(
        "enrich",
        m.id.as_str(),
        serde_json::json!({ "meeting_id": m.id }),
    );

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!dir.join(crate::paths::MEETING_JSON).exists(), "{report:?}");
    assert!(dir.join("audio.m4a").is_file(), "legacy audio stays frozen");
    assert!(left(&report).contains(&(dir.join("audio.m4a"), cleanup::Left::LegacyAudio)));
    assert!(!fx.queue().job_dir(&job).exists());
}

#[cfg(unix)]
#[test]
fn r39_unreadable_migration_keeps_deletion_pending() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let dir = fx.dir(&m.id);
    fs::write(dir.join("audio.m4a"), b"legacy recording").unwrap();
    forget_ledgers(&fx);
    let blocked = fx.lib.root().join("2025");
    fs::create_dir(&blocked).unwrap();
    set_mode(&blocked, 0o000);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id);
    set_mode(&blocked, 0o700);

    let report = report.unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    assert!(
        report
            .pending
            .unwrap()
            .items
            .iter()
            .any(|i| i.path == blocked)
    );
    assert!(dir.join(crate::paths::MEETING_JSON).is_file());
    let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(retry.state, DeleteState::Deleted, "{retry:?}");
    assert!(!dir.join(crate::paths::MEETING_JSON).exists());
    assert!(dir.join("audio.m4a").is_file(), "legacy audio stays frozen");
    assert!(left(&retry).contains(&(dir.join("audio.m4a"), cleanup::Left::LegacyAudio)));
}

#[test]
fn legacy_migration_leaves_templates_without_original_marks() {
    let fx = Fx::new();
    let mut m = meeting("m-000001", Handling::Copy, "audio.m4a");
    let tpl = |id: &str, name: &str, body: &str| {
        serde_json::from_value(serde_json::json!({
            "template_id": id,
            "template_name": name,
            "instructions_sha256": SHA,
            "provider": "synthetic",
            "created_at": m.started_at,
            "markdown": body,
        }))
        .unwrap()
    };
    m.template_results = vec![
        tpl("meeting-notes", "Meeting notes", "Rendered notes"),
        tpl("edited-notes", "Edited notes", "Original notes"),
    ];
    fx.save(&m);
    let templates = fx.dir(&m.id).join(crate::paths::MEETING_TEMPLATES_DIR);
    let generated = templates.join("meeting-notes.md");
    let edited = templates.join("edited-notes.md");
    let draft = templates.join("my-draft.md");
    fs::write(&edited, b"Hand-edited template notes").unwrap();
    fs::write(&draft, b"Synthetic personal draft").unwrap();
    forget_ledgers(&fx);

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(
        !generated.exists(),
        "proven migrated template must be removed"
    );
    assert_eq!(fs::read(&edited).unwrap(), b"Hand-edited template notes");
    assert!(left(&report).contains(&(edited, cleanup::Left::Unlisted)));
    assert_eq!(fs::read(&draft).unwrap(), b"Synthetic personal draft");
    assert!(left(&report).contains(&(draft, cleanup::Left::Unlisted)));

    // A migrated meeting whose only template output is proven removes the folder cleanly
    // both on a fresh upgrade (no ledger) and from a pre-existing Mark::Rewritten ledger.
    for pre_migrated in [false, true] {
        let fx2 = Fx::new();
        let mut clean = Meeting::new(
            MeetingId::parse("m-000002").unwrap(),
            Source::Import,
            m.started_at,
        );
        clean
            .template_results
            .push(tpl("meeting-notes", "Meeting notes", "Rendered notes"));
        fx2.save(&clean);
        let dir = fx2.dir(&clean.id);
        let file = dir
            .join(crate::paths::MEETING_TEMPLATES_DIR)
            .join("meeting-notes.md");
        if pre_migrated {
            let store = ledger::Store::library(fx2.lib.root());
            let owner = ledger::Owner::Meeting(clean.id.clone());
            let mut led = store.read(&owner).unwrap().unwrap();
            for entry in &mut led.entries {
                if store.resolve(entry) == file {
                    entry.mark = ledger::Mark::Rewritten;
                }
            }
            store.write(&led).unwrap();
        } else {
            forget_ledgers(&fx2);
        }
        let report = delete_meeting(&fx2.lib, &fx2.probe, &fx2.opts(), &clean.id).unwrap();
        assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
        assert!(!file.exists());
        assert!(!dir.exists());
        assert!(report.left_in_place.is_empty(), "{report:?}");
    }
}

#[cfg(unix)]
#[test]
fn failed_profile_migration_keeps_the_matching_capture_pending() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.reserve_recording("record-final", SESSION, &journal, &m.id);
    fx.save(&m);
    let scan = fx.journal_root().join(ledger::JOURNAL_DIR);
    fs::remove_dir_all(&scan).unwrap();
    fs::create_dir(&scan).unwrap();
    set_mode(&scan, 0o555);
    let result = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id);
    set_mode(&scan, 0o755);

    let report = result.unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    let pending = report.pending.unwrap();
    assert!(pending.items.iter().any(|item| item.path == journal));
    assert!(
        pending
            .items
            .iter()
            .any(|item| item.path.starts_with(&scan))
    );
    assert!(fx.lib.meeting_exists(&m.id).unwrap());
    assert!(journal.join("mic/000000.f32").is_file());

    let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(retry.state, DeleteState::Deleted, "{retry:?}");
    assert!(!fx.lib.meeting_exists(&m.id).unwrap());
    assert!(journal.is_dir(), "migrated legacy journal stays frozen");
    assert!(left(&retry).contains(&(journal, cleanup::Left::LegacyJournal)));
}

#[test]
fn old_manifest_reference_to_staged_audio_is_reported_in_both_removal_scopes() {
    let fx = Fx::new();
    let a = meeting("m-00000a", Handling::Copy, "audio.m4a");
    fx.save(&a);
    let (job_id, staged) = finished_import(&fx, SHA);
    let job_dir = fx.queue().job_dir(&job_id);
    let mut b = meeting("m-00000b", Handling::Reference, "");
    let rec = b.recording.as_mut().unwrap();
    rec.sha256 = "b".repeat(64);
    rec.sources.push(RecordingSource {
        path: staged.clone(),
        track_index: 0,
        offset_s: 0.0,
        sha256: SHA.into(),
    });
    fx.save(&b);
    forget_ledgers(&fx);
    fx.lib.write(|_| Ok(())).unwrap();

    let stores = stores(&fx.lib, None, None);
    let (plan, _) = plan_recording_removal(&fx.probe, &stores, &a, (&fx.lib, &fx.dir(&a.id)));
    assert!(
        plan.left()
            .contains(&(staged.clone(), cleanup::Left::LegacyStagedAudio)),
        "{:?}",
        plan.left()
    );
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(
        left(&report).contains(&(job_dir, cleanup::Left::LegacyJob)),
        "{report:?}"
    );
    assert!(staged.is_file());
}

#[test]
fn r39_a_quarantined_job_is_reported_as_left_in_place() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let job = fx.enqueue(
        "enrich",
        m.id.as_str(),
        serde_json::json!({ "meeting_id": m.id }),
    );
    let queue = fx.queue();
    fs::write(
        queue.job_dir(&job).join(crate::queue::JOB_JSON),
        b"{ damaged",
    )
    .unwrap();
    let target = fx
        .lib
        .write(|tx| queue.quarantine_invalid(tx, &job))
        .unwrap()
        .unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(
        left(&report).iter().any(|(path, _)| path == &target),
        "{report:?}"
    );
    assert!(target.is_dir());
}

#[test]
fn r39_interrupted_adoption_does_not_make_transferred_entries_shared() {
    let fx = Fx::new();
    let m = meeting("m-000001", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let job = fx.enqueue(
        "record-final",
        SESSION,
        serde_json::json!({ "session_id": SESSION }),
    );
    let store = ledger::Store::library(fx.lib.root());
    let owner = Owner::Session(SESSION.into());
    let session = store.read(&owner).unwrap().unwrap();
    store.adopt(SESSION, &m.id).unwrap();
    // The durable state between writing the meeting and clearing the session.
    store.write(&session).unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!fx.queue().job_dir(&job).exists(), "{report:?}");
}

/// Rule 4: the migration lists only what BroScribe's own records name this
/// meeting by its ID with matching evidence — its folder's files by their
/// names, jobs keyed by its ID, the record jobs that recorded its ID and
/// their siblings reading the same journal (Neon r27), the journal of that
/// session, its import when no other meeting has the file, and the
/// playback job. Legacy cache files stay unlisted, since another library
/// may reference them.
#[test]
fn r35_the_migration_builds_only_conservative_ledgers() {
    let fx = Fx::new();
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Done);
    fx.save(&m);
    let dir = fx.dir(&m.id);
    for name in ["audio.m4a", "roster.json", "captions.jsonl", "notes.txt"] {
        fs::write(dir.join(name), name).unwrap();
    }
    let input = serde_json::json!({ "session_id": SESSION, "journal_dir": journal });
    let final_job = fx.reserve_recording("record-final", SESSION, &journal, &m.id);
    let sibling = fx.enqueue("record-provisional", &format!("{SESSION}@1"), input);
    let elsewhere = fx.enqueue(
        "record-provisional",
        &format!("{SESSION}@2"),
        serde_json::json!({
            "session_id": SESSION,
            "journal_dir": fx.tmp.path().join("other/journal").join(SESSION),
        }),
    );
    let import = fx.enqueue("import", SHA, serde_json::json!({ "sha256": SHA }));
    let enrich = fx.enqueue("enrich", m.id.as_str(), serde_json::json!({}));
    let playback = fx.enqueue(
        "playback-cache",
        &ops::playback_cache_key(&m.id, SHA),
        serde_json::json!({ "meeting_id": m.id }),
    );
    let cache = ops::playback_cache_path(&fx.cache(), SHA);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, b"wav").unwrap();
    let stranger = ops::playback_cache_path(&fx.cache(), &"c".repeat(64));
    fs::write(&stranger, b"wav").unwrap();
    forget_ledgers(&fx);

    fx.lib.write(|_| Ok(())).unwrap();
    let stores = stores(&fx.lib, Some(&fx.cache()), Some(&fx.journal_root()));
    let owner = ledger::Owner::Meeting(m.id.clone());
    let listed: BTreeSet<PathBuf> = stores
        .all()
        .filter_map(|store| store.read(&owner).unwrap().map(|l| (store.clone(), l)))
        .flat_map(|(store, l)| {
            assert!(l.migrated);
            l.entries
                .iter()
                .map(|e| store.resolve(e))
                .collect::<Vec<_>>()
        })
        .collect();
    let q = fx.queue();
    for expected in [
        dir.clone(),
        dir.join(crate::paths::MEETING_JSON),
        dir.join("audio.m4a"),
        q.job_dir(&final_job),
        q.job_dir(&sibling),
        q.job_dir(&import),
        q.job_dir(&enrich),
        q.job_dir(&playback),
        journal.clone(),
    ] {
        assert!(
            listed.contains(&expected),
            "{} not listed: {listed:#?}",
            expected.display()
        );
    }
    for unlisted in [
        dir.join("roster.json"),
        dir.join("captions.jsonl"),
        dir.join("notes.txt"),
        q.job_dir(&elsewhere),
        cache.clone(),
        stranger.clone(),
    ] {
        assert!(!listed.contains(&unlisted), "{} listed", unlisted.display());
    }

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    // Records go; unproven sidecars, legacy recording, journal, playback and adopted jobs stay.
    assert!(!dir.join(crate::paths::MEETING_JSON).exists());
    assert!(!dir.join(crate::paths::MEETING_MD).exists());
    assert!(dir.join("roster.json").is_file() && dir.join("captions.jsonl").is_file());
    assert!(dir.join("audio.m4a").is_file() && journal.is_dir() && cache.is_file());
    assert!(dir.join("notes.txt").is_file() && stranger.is_file());
    assert!(q.get(&elsewhere).is_ok());
    for job in [&final_job, &sibling, &import, &enrich, &playback] {
        assert!(q.get(job).is_ok(), "migrated legacy job {job} stays frozen");
    }
    assert!(left(&report).contains(&(dir.join("roster.json"), cleanup::Left::Unlisted)));
    assert!(left(&report).contains(&(dir.join("captions.jsonl"), cleanup::Left::Unlisted)));
    assert!(left(&report).contains(&(dir.join("audio.m4a"), cleanup::Left::LegacyAudio)));
    assert!(left(&report).contains(&(journal, cleanup::Left::LegacyJournal)));
}

/// An import keyed by a file two meetings have is ambiguous: the migration
/// lists it for neither.
#[test]
fn r35_the_migration_leaves_an_ambiguous_import_unlisted() {
    let fx = Fx::new();
    let a = meeting("m-00000a", Handling::Copy, "audio.m4a");
    let b = meeting("m-00000b", Handling::Copy, "audio.m4a");
    fx.save(&a);
    fx.save(&b);
    let import = fx.enqueue("import", SHA, serde_json::json!({ "sha256": SHA }));
    forget_ledgers(&fx);
    fx.lib.write(|_| Ok(())).unwrap();
    let store = ledger::Store::library(fx.lib.root());
    for id in [&a.id, &b.id] {
        let l = store
            .read(&ledger::Owner::Meeting(id.clone()))
            .unwrap()
            .unwrap();
        assert!(
            l.entries
                .iter()
                .all(|e| e.path != Path::new(".queue").join(import.as_str()))
        );
    }
}

#[test]
fn r43_queue_cleanup_keeps_nested_recording_references() {
    let fx = Fx::new();
    let (job, _) = finished_import(&fx, SHA);
    let queue = fx.queue();
    let track = queue.job_dir(&job).join("nested/track.wav");
    fs::create_dir(track.parent().unwrap()).unwrap();
    fs::write(&track, b"synthetic track").unwrap();
    fx.save(&meeting(
        "m-00000b",
        Handling::Reference,
        track.to_str().unwrap(),
    ));

    let criteria = crate::queue::PruneCriteria::default();
    let preview = queue.prune_plan(&fx.probe, &criteria).unwrap();
    let removed = fx
        .lib
        .write(|tx| queue.remove_finished(tx, "import", &fx.probe))
        .unwrap();
    let pruned = fx
        .lib
        .write(|tx| queue.prune(tx, &fx.probe, &criteria))
        .unwrap();
    assert_eq!(removed, 0);
    for report in [preview, pruned] {
        assert!(report.removed.is_empty());
        assert_eq!(report.kept.len(), 1);
        assert_eq!(report.kept[0].id, job);
        assert_eq!(report.kept[0].reason, crate::queue::PruneKeep::Shared);
    }
    assert!(track.is_file());
}

// ---- round-27 reproductions (synthetic data; written against the
// pre-ledger engine, where each failed) ----

/// R27A-1 / R27B-1: a meeting that references another meeting's recording
/// keeps it when that other meeting is deleted.
#[test]
fn r35_probe_reference_to_another_meetings_recording() {
    let fx = Fx::new();
    let a = meeting("m-00000a", Handling::Move, "audio.m4a");
    fx.save(&a);
    let audio = fx.dir(&a.id).join("audio.m4a");
    fs::write(&audio, b"synthetic recording of a").unwrap();
    let mut b = meeting("m-00000b", Handling::Reference, "");
    b.recording.as_mut().unwrap().path = audio.clone();
    fx.save(&b);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
    assert!(audio.is_file(), "{report:?}");
}

#[test]
fn r39_copied_profile_cannot_change_original_recording() {
    use crate::maintenance::{ModeLease, PROFILE_LOCATION, PROFILE_MARKER, profile_id};

    let fx = Fx::new();
    let data = fx.data_dir();
    let _original = ModeLease::acquire(&data, Duration::ZERO).unwrap();
    let original = fx.journal(SESSION);
    let meeting = recording("m-000001", ProcessingStatus::Provisional);
    let job = fx.reserve_recording(
        "record-provisional",
        &format!("{SESSION}@1"),
        &original,
        &meeting.id,
    );
    fx.save(&meeting);
    let shared = ledger::Store::library(fx.lib.root()).file(&Owner::Session(SESSION.into()));
    let before = fs::read(&shared).unwrap();

    let copy = fx.tmp.path().join("copy");
    let inherited = journal_root(&copy).join(SESSION);
    fs::create_dir_all(&inherited).unwrap();
    fs::copy(data.join(PROFILE_LOCATION), copy.join(PROFILE_LOCATION)).unwrap();
    fs::copy(data.join(PROFILE_MARKER), copy.join(PROFILE_MARKER)).unwrap();
    fs::copy(
        original.join(SESSION_MANIFEST),
        inherited.join(SESSION_MANIFEST),
    )
    .unwrap();
    let copy_lease = ModeLease::acquire(&copy, Duration::ZERO).unwrap();
    let lib = fx
        .lib
        .clone()
        .with_mode_lease(std::sync::Arc::new(copy_lease))
        .unwrap();
    assert_ne!(profile_id(&data).unwrap(), profile_id(&copy).unwrap());
    assert!(fx.queue().claim(&lib, &job, &fx.probe).unwrap().is_none());
    let root = journal_root(&copy);
    assert!(set_session_title(&lib, &root, SESSION, "Other title", || Ok(())).is_err());
    write_discard_intent(&root, SESSION).unwrap();
    let opts = DeleteOptions {
        journal_root: root,
        cache_dir: None,
    };
    assert!(discard_session(&lib, &fx.probe, &opts, SESSION, AGENT_IDLE).is_err());
    assert!(set_meeting_title(&lib, &opts.journal_root, &meeting.id, "Other title").is_err());
    assert!(delete_meeting(&lib, &fx.probe, &opts, &meeting.id).is_err());
    let stores_for_copy = stores(&lib, None, Some(&opts.journal_root));
    let dir = fx.dir(&meeting.id);
    let (plan, _) = plan_recording_removal(&fx.probe, &stores_for_copy, &meeting, (&lib, &dir));
    let pending = plan.pending().unwrap();
    assert_eq!(
        pending.items[0].reason.words(),
        "belongs to an unfinished recording from another BroScribe profile"
    );
    assert_eq!(pending.items.len(), 1);
    assert_eq!(plan.proven().count(), 0);
    assert!(inherited.is_dir() && original.is_dir() && fx.queue().get(&job).is_ok());
    assert_eq!(fs::read(shared).unwrap(), before);
    assert_eq!(lib.load_meeting(&meeting.id).unwrap().title, meeting.title);

    let mut saved = meeting;
    saved.processing.status = ProcessingStatus::Done;
    fx.save(&saved);
    set_meeting_title(&lib, &opts.journal_root, &saved.id, "Completed meeting").unwrap();
    assert!(plan_deletion(&lib, &fx.probe, &opts, &saved.id).is_ok());
    let stores = stores(&lib, None, Some(&opts.journal_root));
    let (plan, _) = plan_recording_removal(&fx.probe, &stores, &saved, (&lib, &fx.dir(&saved.id)));
    assert!(plan.pending().is_none());
}

#[test]
fn r47_moved_profile_keeps_provisional_titles_in_sync() {
    let (fx, opts, m) = moved_provisional_recording();
    let opened = set_meeting_title(&fx.lib, &opts.journal_root, &m.id, "Library title").unwrap();
    assert_eq!(opened.session_id.as_deref(), Some(SESSION));
    let journal = opts.journal_root.join(SESSION);
    assert_eq!(
        read_session_title(&journal).unwrap().unwrap().title,
        "Library title"
    );

    let renamed = set_session_title(
        &fx.lib,
        &opts.journal_root,
        SESSION,
        "Recording title",
        || Ok(()),
    )
    .unwrap();
    assert!(
        matches!(renamed, SessionTitleOutcome::Saved { meeting_id: Some(id), .. } if id == m.id)
    );
    assert_eq!(
        fx.lib.load_meeting(&m.id).unwrap().title.as_deref(),
        Some("Recording title")
    );
}

#[test]
fn r47_moved_profile_can_discard_its_provisional_recording() {
    let (fx, opts, m) = moved_provisional_recording();
    write_discard_intent(&opts.journal_root, SESSION).unwrap();
    let report = discard_session(&fx.lib, &fx.probe, &opts, SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!opts.journal_root.join(SESSION).exists());
    assert!(!fx.lib.meeting_exists(&m.id).unwrap());
    assert!(fx.queue().jobs().unwrap().is_empty());
}

fn moved_provisional_recording() -> (Fx, DeleteOptions, Meeting) {
    use crate::maintenance::ModeLease;
    use std::sync::Arc;

    let mut fx = Fx::new();
    let original = fx.data_dir();
    let moved = fx.tmp.path().join("moved");
    let claims = fx.tmp.path().join("claims");
    let open = |lib: &Library, path: &Path| {
        let lease = ModeLease::acquire_with_claims(path, Duration::ZERO, Some(&claims)).unwrap();
        lib.clone().with_mode_lease(Arc::new(lease)).unwrap()
    };
    let bare = fx.lib.clone();
    fx.lib = open(&bare, &original);
    let journal = fx.journal(SESSION);
    let m = recording("m-000001", ProcessingStatus::Provisional);
    let kind = crate::queue::RECORD_PROVISIONAL_KIND;
    let key = format!("{SESSION}@1");
    fx.reserve_recording(kind, &key, &journal, &m.id);
    fx.save(&m);
    let before = set_meeting_title(&fx.lib, &fx.journal_root(), &m.id, "Before move").unwrap();
    assert_eq!(before.session_id.as_deref(), Some(SESSION));

    fx.lib = bare;
    fs::rename(&original, &moved).unwrap();
    fx.lib = open(&fx.lib, &moved);
    let opts = DeleteOptions {
        journal_root: journal_root(&moved),
        cache_dir: None,
    };
    let job = fx.queue().get(&JobId::for_key(kind, &key)).unwrap();
    assert!(
        fx.lib
            .matches_recording_job_journal(&job, SESSION, &opts.journal_root.join(SESSION))
    );
    (fx, opts, m)
}

#[test]
fn r39_legacy_playback_file_cannot_gain_ownership_during_migration() {
    let fx = Fx::new();
    let m = meeting("m-00000a", Handling::Copy, "audio.m4a");
    fx.save(&m);
    fx.enqueue(
        "playback-cache",
        &ops::playback_cache_key(&m.id, SHA),
        serde_json::json!({ "meeting_id": m.id }),
    );
    let cache = ops::playback_cache_path(&fx.cache(), SHA);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, b"sole original of a legacy reference").unwrap();
    let closed = Library::open(fx.tmp.path().join("closed-library")).unwrap();
    let mut legacy = meeting("m-00000b", Handling::Reference, "");
    legacy.recording.as_mut().unwrap().path = cache.clone();
    closed
        .write(|tx| {
            tx.create_meeting_dir(&legacy)?;
            tx.save_meeting(&legacy)
        })
        .unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted);
    assert!(cache.is_file());
}

#[test]
fn r47_unrelated_meeting_deletes_while_another_ledger_is_damaged() {
    let fx = Fx::new();
    let a = meeting("m-00000a", Handling::Copy, "audio.m4a");
    let b = meeting("m-00000b", Handling::Copy, "audio.m4a");
    fx.save(&a);
    fx.save(&b);
    let audio_a = placed_audio(&fx, &a.id, b"recording of a");
    let audio_b = placed_audio(&fx, &b.id, b"recording of b");
    let store = ledger::Store::library(fx.lib.root());
    let book_a = store.file(&Owner::Meeting(a.id.clone()));
    fs::write(&book_a, b"{ damaged beyond repair").unwrap();

    // A itself is blocked on its damaged ledger.
    let del_a = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
    assert_ledger_repair(&del_a, &book_a);
    assert!(audio_a.is_file());

    // Unrelated B proceeds: Delete meeting and recording plan are unaffected.
    let plan_b = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &b.id).unwrap();
    assert!(plan_b.pending.is_none(), "{plan_b:?}");
    let del_b = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &b.id).unwrap();
    assert_eq!(del_b.state, DeleteState::Deleted, "{del_b:?}");
    assert!(!audio_b.exists());
    assert!(audio_a.is_file());
}

#[test]
#[cfg(unix)]
fn r47_permission_denied_ledger_persists_repair_obligation() {
    let fx = Fx::new();
    let m = meeting("m-00000a", Handling::Move, "audio.m4a");
    fx.save(&m);
    let audio = placed_audio(&fx, &m.id, b"recorded");
    fs::write(&audio, b"personal replacement").unwrap();
    let store = ledger::Store::library(fx.lib.root());
    let book = store.file(&Owner::Meeting(m.id.clone()));
    set_mode(&book, 0o000);

    let first = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id);
    let marker = ledger::repair_file(&book);
    let marker_exists = marker.is_file();
    let first = match first {
        Ok(report) => report,
        Err(e) => {
            set_mode(&book, 0o644);
            panic!("permission-denied ledger must save a pending request, got error: {e}");
        }
    };
    assert_ledger_repair(&first, &book);
    assert!(marker_exists, "repair obligation must be persisted");

    // Moving the unreadable file aside still keeps the obligation active.
    let set_aside = fx.tmp.path().join("set-aside-unreadable.json");
    fs::rename(&book, &set_aside).unwrap();
    let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_ledger_repair(&retry, &book);
    assert_eq!(fs::read(&audio).unwrap(), b"personal replacement");

    // Restoring the original file with read access satisfies the obligation.
    fs::rename(&set_aside, &book).unwrap();
    set_mode(&book, 0o644);
    let restored = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(restored.state, DeleteState::Deleted, "{restored:?}");
    assert!(left(&restored).contains(&(audio.clone(), cleanup::Left::Changed)));
    assert_eq!(fs::read(&audio).unwrap(), b"personal replacement");
}

#[test]
fn r47_sync_conflict_copy_in_ledger_dir_does_not_block_or_leave_stale_state() {
    for name in [
        "meeting-m-00000a 2.json",
        "meeting-m-00000a (conflicted copy 2026-12-04).json",
        "meeting-m-00000a.sync-conflict-20261204-101010-ABCDEFG.json",
    ] {
        let fx = Fx::new();
        let a = meeting("m-00000a", Handling::Copy, "audio.m4a");
        let b = meeting("m-00000b", Handling::Copy, "audio.m4a");
        fx.save(&a);
        fx.save(&b);
        placed_audio(&fx, &a.id, b"recording of a");
        let audio_b = placed_audio(&fx, &b.id, b"recording of b");
        let store = ledger::Store::library(fx.lib.root());
        let stray = fx.lib.root().join(ledger::LIBRARY_DIR).join(name);
        fs::copy(store.file(&Owner::Meeting(a.id.clone())), &stray).unwrap();

        // Even with a stale pending entry naming the stray file, removing it and retrying works.
        let mut stale = cleanup::Removal::new(
            Target::Meeting(b.id.clone()),
            b.title.clone(),
            fx.dir(&b.id),
        );
        stale.doubt(&stray, Doubt::RestoreLedger);
        fx.lib
            .write(|tx| cleanup::put_pending(tx, &stale.pending().unwrap()).map(|_| ()))
            .unwrap();
        fs::remove_file(&stray).unwrap();
        let retry = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &b.id).unwrap();
        assert_eq!(retry.state, DeleteState::Deleted, "{name}: {retry:?}");
        assert!(!audio_b.exists(), "{name}");

        // And with a conflict copy present, deleting A still succeeds without blocking.
        fs::copy(store.file(&Owner::Meeting(a.id.clone())), &stray).unwrap();
        let del_a = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
        assert_eq!(del_a.state, DeleteState::Deleted, "{name}: {del_a:?}");
    }
}

#[test]
fn r52_damaged_journal_ledger_does_not_hold_an_unrelated_discard() {
    let mut fx = Fx::new();
    let data = fx.data_dir();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let journal = fx.journal(SESSION);
    let mut other = meeting("m-00000a", Handling::Copy, "audio.m4a");
    let other_session = "s-20261116-100001-abcd";
    other.source_id = Some(format!("recording:{other_session}"));
    let other_journal = fx.journal(other_session);
    fx.save(&other);
    let store = ledger::Store::journal(&fx.journal_root(), fx.lib.root());
    fs::write(store.file(&Owner::Meeting(other.id)), b"{ damaged").unwrap();
    write_discard_intent(&fx.journal_root(), SESSION).unwrap();

    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!journal.exists());
    assert!(other_journal.is_dir());
}

#[test]
fn r51_damaged_peer_does_not_hide_a_running_job() {
    let fx = Fx::new();
    let a = meeting("m-00000a", Handling::Copy, "audio.m4a");
    let b = meeting("m-00000b", Handling::Copy, "audio.m4a");
    fx.save(&a);
    fx.save(&b);
    let job = fx.enqueue(
        "enrich",
        a.id.as_str(),
        serde_json::json!({"meeting_id": a.id}),
    );
    let dir = fx.queue().job_dir(&job);
    fx.list_meeting(&a.id, &dir, ledger::Kind::Job);
    let _running = fx.claim(&job);
    let store = ledger::Store::library(fx.lib.root());
    fs::write(store.file(&Owner::Meeting(b.id)), b"{ damaged").unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &a.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending, "{report:?}");
    assert!(
        report
            .pending
            .unwrap()
            .items
            .iter()
            .any(|i| i.path == dir && i.reason == Doubt::InUse)
    );
    assert!(fx.lib.meeting_exists(&a.id).unwrap());
}

#[test]
fn r51_old_peer_ledger_refusal_does_not_show_manual_folder_advice() {
    let fx = Fx::new();
    let (a, _) = populated(&fx, Handling::Copy);
    let b = meeting("m-00000b", Handling::Copy, "audio.m4a");
    let store = ledger::Store::library(fx.lib.root());
    // Round 32 persisted a peer's RestoreLedger item in the healthy target's request.
    let target = Target::Recording(a.id.clone());
    let mut stale = cleanup::Removal::new(target.clone(), a.title, fx.dir(&a.id));
    stale.doubt(store.file(&Owner::Meeting(b.id)), Doubt::RestoreLedger);
    fx.lib
        .write(|tx| cleanup::put_pending(tx, &stale.pending().unwrap()))
        .unwrap();
    let saved = entry(&fx, &target).unwrap();
    assert!(
        !saved.advice.contains("delete its folder yourself"),
        "{saved:?}"
    );
    assert!(saved.ledger_repair_meeting_in(fx.lib.root()).is_none());
}

#[test]
fn r54_index_repair_deletes_nothing_and_publishes_receipt() {
    let mut fx = Fx::new();
    let cache = fx.cache();
    fx.lib = fx.lib.with_playback_cache(&cache);
    let (m, person) = populated(&fx, Handling::Copy);
    let dir = fx.dir(&m.id);
    // Readable-named playback copy (swept later on startup, not by index repair).
    let readable = populated_playback(&cache, &m);
    // Legacy 64-hex playback copy (never removed, reported in Copy details).
    let legacy = cache.join(PLAYBACK_CACHE_DIR).join(format!("{SHA}.wav"));
    fs::write(&legacy, b"legacy playback").unwrap();
    fx.list_meeting(&m.id, &legacy, ledger::Kind::PlaybackCache);
    // Changed readable playback copy (never removed, reported in Copy details).
    let replacement = ops::playback_cache_candidate(&cache, m.started_at, SHA, 2).unwrap();
    fs::write(&replacement, b"preparation").unwrap();
    fx.list_meeting(&m.id, &replacement, ledger::Kind::PlaybackCache);
    fs::write(&replacement, b"replacement").unwrap();

    let store = ledger::Store::library(fx.lib.root());
    let damaged = store.file(&Owner::Meeting(m.id.clone()));
    fs::write(&damaged, b"{ damaged").unwrap();

    let preview =
        remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(())).unwrap();
    assert_ledger_repair(&preview, &damaged);
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_ledger_repair(&report, &damaged);
    assert_eq!(
        report.pending.unwrap().advice,
        cleanup::LEGACY_MEETING_LEDGER_ADVICE
    );
    let stores = stores(&fx.lib, Some(&fx.cache()), Some(&fx.journal_root()));
    let (recording, _) = plan_recording_removal(&fx.probe, &stores, &m, (&fx.lib, &dir));
    let advice = recording.pending().unwrap().advice;
    assert_eq!(advice, cleanup::LEGACY_RECORDING_LEDGER_ADVICE);
    assert!(advice.contains("Some files in this meeting’s folder may belong to older versions"));
    assert!(dir.join("audio.m4a").is_file() && readable.is_file() && legacy.is_file());
    assert!(!fx.search("Synthetic").is_empty());
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        4
    );
    assert_eq!(fs::read(&damaged).unwrap(), b"{ damaged");

    // Manual folder removal + index repair updates ONLY the index and retires the request.
    fs::remove_dir_all(&dir).unwrap();
    let repair = fx.lib.write(Index::repair_pending).unwrap();
    assert_eq!(repair.removed, 1, "{repair:?}");
    assert!(fx.search("Synthetic").is_empty());
    assert!(ledger::repair_file(&damaged).is_file());
    // Index repair deleted NOTHING: playback copies and learned samples remain on disk.
    assert!(
        readable.is_file(),
        "index repair must not delete playback copies"
    );
    assert!(
        legacy.is_file(),
        "index repair must not delete legacy playback copies"
    );
    assert_eq!(fs::read(&replacement).unwrap(), b"replacement");
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        4,
        "index repair must not delete learned voice samples"
    );
    assert!(Index::health(fx.lib.root()).unwrap().is_current());
    let target = Target::Meeting(m.id.clone());
    assert!(entry(&fx, &target).is_none());
    assert!(
        cleanup::dismissed_at(fx.lib.root(), &target, None)
            .unwrap()
            .is_some()
    );

    // Receipt reports the update plainly with no follow-up action; paths stay in Copy details.
    let snapshot = crate::activity::snapshot(&fx.lib, &fx.probe, crate::schema::now()).unwrap();
    let row = snapshot
        .items
        .iter()
        .find(|item| item.id == crate::activity::MANUAL_FOLDER_RECEIPT_ROW)
        .expect("manual-folder receipt");
    assert!(row.actions.is_empty(), "{:?}", row.actions);
    assert!(
        !row.progress.words.contains(cache.to_str().unwrap()),
        "paths belong only in Copy details: {}",
        row.progress.words
    );
    assert!(
        row.progress.words.contains("People"),
        "{}",
        row.progress.words
    );
    let details = &snapshot
        .cleanup_details
        .get(crate::activity::MANUAL_FOLDER_RECEIPT_ROW)
        .expect("Copy details for retained files")
        .text;
    assert!(details.contains(&legacy.display().to_string()), "{details}");
    assert!(
        details.contains(&replacement.display().to_string()),
        "{details}"
    );
    assert!(
        !details.contains(&readable.display().to_string()),
        "normal readable playback copy goes through startup sweep: {details}"
    );
}

#[test]
fn r55_foreign_manual_removal_does_not_drive_index_repair() {
    let mut fx = Fx::new();
    let data = fx.data_dir();
    fx.lib = fx.lib.with_cleanup_profile(&data);
    let other = fx
        .lib
        .clone()
        .with_cleanup_profile(&fx.tmp.path().join("other"));
    let (m, _) = populated(&fx, Handling::Copy);
    fx.lib.write(Index::repair_pending).unwrap();
    assert!(Index::health(fx.lib.root()).unwrap().is_current());
    let store = ledger::Store::library(fx.lib.root());
    fs::write(store.file(&Owner::Meeting(m.id.clone())), b"{ damaged").unwrap();
    remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(())).unwrap();
    fs::remove_dir_all(fx.dir(&m.id)).unwrap();

    assert!(Index::repair_scope(&other).unwrap().health.is_current());
    for _ in 0..2 {
        assert_eq!(other.write(Index::repair_pending).unwrap().removed, 0);
    }
    assert!(entry(&fx, &Target::Meeting(m.id.clone())).is_some());
    assert!(!Index::repair_scope(&fx.lib).unwrap().health.is_current());
    assert_eq!(fx.lib.write(Index::repair_pending).unwrap().removed, 1);
    assert!(entry(&fx, &Target::Meeting(m.id)).is_none());
    assert!(Index::repair_scope(&fx.lib).unwrap().health.is_current());
}

#[test]
#[cfg(unix)]
fn r55_index_repairs_readable_meetings_and_reports_unreadable_branch_once() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let store = ledger::Store::library(fx.lib.root());
    fs::write(store.file(&Owner::Meeting(m.id.clone())), b"{ damaged").unwrap();
    remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &m.id, || Ok(())).unwrap();
    fs::remove_dir_all(fx.dir(&m.id)).unwrap();
    let mut readable = meeting("m-000002", Handling::Copy, "audio.m4a");
    fx.save(&readable);
    readable.title = Some("Repaired title".into());
    // Include an unresolved pending ID too: a partial scan cannot prove absence.
    fx.lib
        .write(|tx| {
            tx.save_meeting(&readable)?;
            tx.index_changed(crate::index::IndexItem::Meeting(m.id.clone()))
        })
        .unwrap();
    let unreadable = fx.lib.root().join("1990");
    fs::create_dir(&unreadable).unwrap();
    set_mode(&unreadable, 0);
    let health = Index::health_for(&fx.lib);
    let repair = fx.lib.write(Index::repair_pending);
    let rebuild = fx.lib.write(|tx| Index::rebuild(tx));
    set_mode(&unreadable, 0o700);
    assert_eq!(health.unwrap().unreadable_folders[0].path, unreadable);
    let repair = repair.unwrap();
    assert_eq!(repair.meetings, 1);
    assert_eq!(repair.removed, 0);
    assert_eq!(repair.skipped.len(), 1, "{repair:?}");
    assert_eq!(repair.skipped[0].path, unreadable);
    let rebuild = rebuild.unwrap();
    assert_eq!(rebuild.meetings, 1);
    assert_eq!(rebuild.skipped.len(), 1);
    assert_eq!(rebuild.skipped[0].path, unreadable);
}

#[test]
fn r54_legacy_64_hex_wav_is_never_removed_and_is_reported() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let readable = populated_playback(&fx.cache(), &m);
    let legacy = fx
        .cache()
        .join(PLAYBACK_CACHE_DIR)
        .join(format!("{SHA}.wav"));
    fs::write(&legacy, b"legacy 64-hex wav").unwrap();
    fx.list_meeting(&m.id, &legacy, ledger::Kind::PlaybackCache);

    let preview = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(
        left(&preview).contains(&(legacy.clone(), cleanup::Left::LegacyPlayback)),
        "{preview:?}"
    );
    let deleted = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(deleted.state, DeleteState::Deleted, "{deleted:?}");
    assert!(
        !readable.exists(),
        "readable playback copy should be removed"
    );
    assert_eq!(
        fs::read(&legacy).unwrap(),
        b"legacy 64-hex wav",
        "legacy 64-hex WAV must stay on disk"
    );
    assert!(
        left(&deleted).contains(&(legacy.clone(), cleanup::Left::LegacyPlayback)),
        "{deleted:?}"
    );
    let details = cleanup::LeftItem::details(&deleted.left_in_place);
    assert!(details.contains(&legacy.display().to_string()), "{details}");
}

#[test]
fn r56_shared_playback_slot_is_reserved_and_kept() {
    let fx = Fx::new();
    let (owner, _) = populated(&fx, Handling::Copy);
    let wav = populated_playback(&fx.cache(), &owner);
    let bytes = fs::read(&wav).unwrap();
    fs::remove_file(&wav).unwrap();
    let peer = Library::open(fx.tmp.path().join("peer")).unwrap();
    let store = ledger::Store::cache(&fx.cache(), peer.root());
    let reserved = store.reserved_paths().contains(&wav);
    // Simulate a slot already shared by older publications.
    fs::write(&wav, bytes).unwrap();
    store
        .record(
            &Owner::Meeting(owner.id.clone()),
            &wav,
            ledger::Kind::PlaybackCache,
        )
        .unwrap();
    let deleted = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &owner.id).unwrap();
    assert!(
        reserved && wav.exists(),
        "slot reserved: {reserved}, copy left: {:?}",
        left(&deleted)
    );
    assert!(left(&deleted).contains(&(wav, cleanup::Left::Shared)));
}

#[test]
fn r54_file_used_by_another_library_stays() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let wav = fx
        .cache()
        .join(PLAYBACK_CACHE_DIR)
        .join(format!("{SHA}.wav"));
    fs::write(&wav, b"shared legacy wav").unwrap();
    fx.list_meeting(&m.id, &wav, ledger::Kind::PlaybackCache);

    // A closed peer library references the same legacy 64-hex WAV and has a
    // damaged cache ledger with NO .repair marker (Astra A 1 / B 1 / C 1 / Neon 1).
    let peer = Library::open(fx.tmp.path().join("peer")).unwrap();
    let mut other = meeting("m-00000b", Handling::Reference, "");
    other.recording.as_mut().unwrap().path = wav.clone();
    peer.write(|tx| {
        tx.create_meeting_dir(&other)?;
        tx.save_meeting(&other)
    })
    .unwrap();
    let peer_store = ledger::Store::cache(&fx.cache(), peer.root());
    let peer_ledger = peer_store.file(&Owner::Meeting(other.id));
    fs::create_dir_all(peer_ledger.parent().unwrap()).unwrap();
    fs::write(&peer_ledger, b"{ newly damaged, no repair marker").unwrap();

    // Open library deletes first: its own files go, peer's shared WAV stays.
    let deleted = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(deleted.state, DeleteState::Deleted, "{deleted:?}");
    assert_eq!(fs::read(&wav).unwrap(), b"shared legacy wav");
    assert!(left(&deleted).contains(&(wav, cleanup::Left::LegacyPlayback)));
}

#[test]
fn r54_delete_with_damaged_peer_ledger_deletes_targets_own_files() {
    let fx = Fx::new();
    let (target, _) = populated(&fx, Handling::Copy);
    let target_dir = fx.dir(&target.id);
    let target_playback = populated_playback(&fx.cache(), &target);
    let peer = meeting("m-00000b", Handling::Copy, "audio.m4a");
    fx.save(&peer);
    let peer_audio = placed_audio(&fx, &peer.id, b"peer audio");
    // Damage all three stores' ledgers for `peer`.
    for file in [
        ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(peer.id.clone())),
        ledger::Store::cache(&fx.cache(), fx.lib.root()).file(&Owner::Meeting(peer.id.clone())),
        ledger::Store::journal(&fx.journal_root(), fx.lib.root())
            .file(&Owner::Meeting(peer.id.clone())),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"{ damaged peer ledger").unwrap();
    }

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &target.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!target_dir.exists());
    assert!(!target_playback.exists());
    assert!(peer_audio.is_file(), "peer's own files stay untouched");

    // Peer's own deletion still refuses with its own damaged ledger + Show folder advice.
    let refused = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &peer.id).unwrap();
    assert_eq!(refused.state, DeleteState::CleanupPending, "{refused:?}");
    let pending = refused.pending.unwrap();
    assert_eq!(pending.advice, cleanup::LEGACY_MEETING_LEDGER_ADVICE);
    assert!(!pending.message().contains(peer.id.as_str()));
    assert!(pending.details().contains(peer.id.as_str()));
}

#[test]
fn r54_copied_library_same_meeting_id_never_gets_other_folders_advice() {
    let fx = Fx::new();
    let (m, _) = populated(&fx, Handling::Copy);
    let copy_root = fx.tmp.path().join("copied-library");
    let copy_lib = Library::open(&copy_root).unwrap();
    copy_lib
        .write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)
        })
        .unwrap();
    let copy_dir = copy_lib.meeting_dir(&m.id).unwrap();
    let copy_audio = copy_dir.join("audio.m4a");
    fs::copy(fx.dir(&m.id).join("audio.m4a"), &copy_audio).unwrap();
    ledger::Store::library(copy_lib.root())
        .record(
            &Owner::Meeting(m.id.clone()),
            &copy_audio,
            ledger::Kind::Recording,
        )
        .unwrap();

    // Damage the original library's cache ledger for the exact same meeting ID.
    let orig_cache_ledger =
        ledger::Store::cache(&fx.cache(), fx.lib.root()).file(&Owner::Meeting(m.id.clone()));
    fs::write(&orig_cache_ledger, b"{ damaged in original library").unwrap();

    // Persisting an older refusal in `copy_lib` that named `orig`'s same-ID ledger
    // (same basename `meeting-m-000001.json`, different library key / root) must
    // NEVER produce manual-folder advice for `copy_lib` (Astra A 3 / B 2).
    let target = Target::Recording(m.id.clone());
    let mut stale = cleanup::Removal::new(target.clone(), m.title.clone(), &copy_dir);
    stale.doubt(&orig_cache_ledger, Doubt::RestoreLedger);
    copy_lib
        .write(|tx| cleanup::put_pending(tx, &stale.pending().unwrap()))
        .unwrap();
    let saved = cleanup::pending_entry(copy_lib.root(), &target)
        .unwrap()
        .unwrap();
    assert!(
        saved.ledger_repair_meeting_in(copy_lib.root()).is_none(),
        "foreign same-ID cache ledger must not match copied library: {saved:?}"
    );
    assert!(
        !saved.advice.contains("delete its folder yourself"),
        "{saved:?}"
    );
    // Dismiss the stale foreign refusal; live deletion in `copy_lib` succeeds
    // without ever reading `orig`'s damaged cache ledger.
    copy_lib
        .write(|tx| cleanup::clear_pending(tx, std::slice::from_ref(&target)))
        .unwrap();
    let deleted = delete_meeting(&copy_lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(deleted.state, DeleteState::Deleted, "{deleted:?}");
    assert!(!copy_dir.exists());
    // Original library's own meeting folder was never touched.
    assert!(fx.dir(&m.id).is_dir());
}

#[test]
fn r56_recording_refusal_retires_after_manual_folder_removal() {
    let mut fx = Fx::new();
    let cache = fx.cache();
    fx.lib = fx.lib.with_playback_cache(&cache);
    let (m, person) = populated(&fx, Handling::Copy);
    let dir = fx.dir(&m.id);
    let damaged = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(m.id.clone()));
    fs::write(&damaged, b"{ damaged").unwrap();

    // Persist a Target::Recording damaged-ledger refusal (Delete recording -> Show folder).
    let stores = stores(&fx.lib, Some(&cache), Some(&fx.journal_root()));
    let (recording, _) = plan_recording_removal(&fx.probe, &stores, &m, (&fx.lib, &dir));
    let pending = recording.pending().expect("recording ledger refusal");
    assert_eq!(pending.advice, cleanup::LEGACY_RECORDING_LEDGER_ADVICE);
    fx.lib
        .write(|tx| cleanup::put_pending(tx, &pending))
        .unwrap();
    let rec_target = Target::Recording(m.id.clone());
    assert!(entry(&fx, &rec_target).is_some());

    // Manually remove the meeting folder and repair the index once.
    fs::remove_dir_all(&dir).unwrap();
    assert!(!Index::health_for(&fx.lib).unwrap().is_current());
    let first = fx.lib.write(Index::repair_pending).unwrap();
    assert_eq!(first.removed, 1, "{first:?}");
    assert!(
        Index::health_for(&fx.lib).unwrap().is_current(),
        "index health must be current after one repair for a recording refusal"
    );
    assert!(
        entry(&fx, &rec_target).is_none(),
        "Target::Recording refusal must retire after manual folder removal"
    );
    assert!(
        cleanup::dismissed_at(fx.lib.root(), &rec_target, None)
            .unwrap()
            .is_some()
    );
    // Activity clears the recording failure and posts one plain receipt with no actions.
    let snapshot = crate::activity::snapshot(&fx.lib, &fx.probe, crate::schema::now()).unwrap();
    assert!(
        snapshot
            .items
            .iter()
            .all(|item| item.state != crate::activity::ActivityState::Failed),
        "{:?}",
        snapshot.items
    );
    let row = snapshot
        .items
        .iter()
        .find(|item| item.id == crate::activity::MANUAL_FOLDER_RECEIPT_ROW)
        .expect("manual-folder receipt");
    assert!(row.actions.is_empty(), "{:?}", row.actions);
    // Learned voice samples stay in People.
    assert_eq!(
        fx.lib.load_voiceprints(&person).unwrap().embeddings.len(),
        4
    );
    // A second repair pass does nothing (no loop).
    let second = fx.lib.write(Index::repair_pending).unwrap();
    assert_eq!(second.removed, 0, "{second:?}");
}

fn write_legacy_meeting(fx: &Fx, id: &str) -> (Meeting, PathBuf) {
    let mut legacy = meeting(id, Handling::Copy, "audio.m4a");
    legacy.ledger_tracked = false;
    let dir = fx.lib.root().join(crate::paths::meeting_rel_dir(
        &legacy.started_at,
        legacy.title.as_deref(),
        &legacy.id,
    ));
    fs::create_dir_all(&dir).unwrap();
    fsutil::write_json_atomic(&dir.join(crate::paths::MEETING_JSON), &legacy).unwrap();
    (legacy, dir)
}

#[test]
fn r57_legacy_meeting_deletion_keeps_audio_and_does_not_reappear_on_rebuild() {
    let fx = Fx::new();
    let (legacy, dir) = write_legacy_meeting(&fx, "m-00570a");
    fs::write(dir.join(crate::paths::MEETING_MD), b"# Legacy notes\n").unwrap();
    fs::write(dir.join("roster.json"), b"[]").unwrap();
    let audio = dir.join("audio.m4a");
    fs::write(&audio, b"synthetic pre-upgrade recording").unwrap();
    let pid = PersonId::parse("p-57570a").unwrap();
    let person = fx.person(
        pid.as_str(),
        "Synthetic Legacy Speaker",
        vec![print(
            &pid,
            VoiceprintKind::Confirmation,
            Some(legacy.id.as_str()),
            1,
        )],
    );
    fx.lib
        .write(|tx| Index::open(tx.root())?.upsert_meeting(tx, &legacy))
        .unwrap();

    // Remove the library migration marker so migration synthesises the legacy ledger.
    let lib_ledger = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(legacy.id.clone()));
    let _ = fs::remove_file(&lib_ledger);
    let _ = fs::remove_file(fx.lib.root().join(".ledger/.migrated"));

    // Current-version readable playback copy SHOULD be removed; legacy 64-hex WAV stays.
    let readable = populated_playback(&fx.cache(), &legacy);
    fs::create_dir_all(readable.parent().unwrap()).unwrap();
    fs::write(&readable, b"RIFF-readable-copy").unwrap();
    ledger::Store::cache(&fx.cache(), fx.lib.root())
        .record(
            &Owner::Meeting(legacy.id.clone()),
            &readable,
            ledger::Kind::PlaybackCache,
        )
        .unwrap();
    let legacy_wav = crate::ops::playback_cache_path(&fx.cache(), SHA);
    fs::write(&legacy_wav, b"RIFF-legacy-64hex").unwrap();

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &legacy.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(!dir.join(crate::paths::MEETING_JSON).exists());
    assert!(!dir.join(crate::paths::MEETING_MD).exists());
    assert!(
        dir.join("roster.json").is_file(),
        "unproven sidecar without a creation mark must stay in place"
    );
    assert!(
        !readable.exists(),
        "current-version playback copy should be deleted"
    );
    assert!(
        audio.is_file(),
        "legacy recording must survive Delete meeting"
    );
    assert!(
        legacy_wav.is_file(),
        "legacy 64-hex playback WAV must survive"
    );
    assert!(left(&report).contains(&(dir.join("roster.json"), cleanup::Left::Unlisted)));
    assert!(left(&report).contains(&(audio.clone(), cleanup::Left::LegacyAudio)));
    assert!(left(&report).contains(&(dir.clone(), cleanup::Left::NotEmpty)));
    assert!(!fx.lib.meeting_exists(&legacy.id).unwrap());
    assert!(
        fx.lib
            .load_voiceprints(&person)
            .unwrap()
            .embeddings
            .is_empty()
    );

    // Rebuilding the index must not resurrect the deleted legacy meeting.
    let rebuilt = fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!(rebuilt.meetings, 0, "{rebuilt:?}");
    assert!(rebuilt.skipped.is_empty(), "{rebuilt:?}");
    assert!(
        Index::open(fx.lib.root())
            .unwrap()
            .meeting_ids()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn r57_current_version_meeting_still_deletes_normally() {
    let fx = Fx::new();
    let (current, _) = populated(&fx, Handling::Copy);
    let dir = fx.dir(&current.id);
    let audio = dir.join("audio.m4a");
    let readable = populated_playback(&fx.cache(), &current);
    assert!(audio.is_file() && readable.is_file());

    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &current.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted, "{report:?}");
    assert!(report.left_in_place.is_empty(), "{report:?}");
    assert!(!audio.exists() && !dir.exists() && !readable.exists());
}

#[test]
fn r58_refusal_advice_requires_matching_owner_ledger() {
    let fx = Fx::new();
    // 1. Legacy meeting with intact migrated library ledger + damaged playback cache ledger.
    let (legacy, legacy_dir) = write_legacy_meeting(&fx, "m-00570b");
    fs::write(legacy_dir.join("audio.m4a"), b"synthetic legacy recording").unwrap();
    let _ = fs::remove_file(fx.lib.root().join(".ledger/.migrated"));
    fx.lib.write(|_| Ok(())).unwrap(); // triggers migration -> migrated legacy library ledger

    let cache_store = ledger::Store::cache(&fx.cache(), fx.lib.root());
    let cache_ledger = cache_store.file(&Owner::Meeting(legacy.id.clone()));
    fs::create_dir_all(cache_ledger.parent().unwrap()).unwrap();
    fs::write(&cache_ledger, b"{ damaged playback ledger").unwrap();

    let meeting_plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &legacy.id).unwrap();
    let meeting_pending = meeting_plan.pending.expect("damaged cache ledger refuses");
    assert_eq!(
        meeting_pending.advice,
        cleanup::LEGACY_MEETING_LEDGER_ADVICE
    );
    assert!(
        !meeting_pending
            .advice
            .contains("delete its folder yourself")
    );
    assert!(
        meeting_pending
            .ledger_repair_meeting_in(fx.lib.root())
            .is_some()
    );

    // 2. Legacy meeting with damaged library ledger itself.
    let lib_ledger = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(legacy.id.clone()));
    fs::write(&lib_ledger, b"{ damaged library ledger").unwrap();
    let rec_plan = plan_recording_removal(
        &fx.probe,
        &stores(&fx.lib, Some(&fx.cache()), Some(&fx.journal_root())),
        &legacy,
        (&fx.lib, &legacy_dir),
    )
    .0;
    let rec_pending = rec_plan.pending().expect("damaged library ledger refuses");
    assert_eq!(rec_pending.advice, cleanup::LEGACY_RECORDING_LEDGER_ADVICE);
    assert!(
        !rec_pending
            .advice
            .contains("Deleting the whole meeting folder")
    );
    assert!(
        rec_pending
            .ledger_repair_meeting_in(fx.lib.root())
            .is_some()
    );

    // A readable owner ledger can prove the folder is safe even if playback fails.
    let (current, _) = populated(&fx, Handling::Copy);
    let owner = Owner::Meeting(current.id.clone());
    fs::write(cache_store.file(&owner), b"{ damaged playback ledger").unwrap();
    let advice = || {
        delete_plan(&fx.lib, &fx.probe, &fx.opts(), &current.id)
            .unwrap()
            .pending
            .expect("damaged ledger refuses")
            .advice
    };
    assert_eq!(advice(), cleanup::MEETING_LEDGER_ADVICE);

    let dir = fx.dir(&current.id);
    for name in ["restored.jsonl", "extra.wav", "audio.m4a"] {
        let path = dir.join(name);
        fs::write(&path, b"restored legacy audio").unwrap();
        assert_eq!(advice(), cleanup::LEGACY_MEETING_LEDGER_ADVICE, "{name}");
        fs::remove_file(path).unwrap();
    }

    let current_ledger = ledger::Store::library(fx.lib.root()).file(&owner);
    fs::write(&current_ledger, b"{ damaged current ledger").unwrap();
    assert_eq!(advice(), cleanup::LEGACY_MEETING_LEDGER_ADVICE);
}

#[test]
fn r57_damaged_legacy_kept_and_libraries_files_are_ignored() {
    let mut fx = Fx::new();
    fx.lib = fx.lib.clone().with_cleanup_profile(&fx.data_dir());
    let (current, _) = populated(&fx, Handling::Copy);

    // Plant malformed dev-build leftovers for both kept.json and libraries.json.
    fs::create_dir_all(fx.data_dir()).unwrap();
    fs::write(fx.data_dir().join("libraries.json"), b"{ corrupt json").unwrap();
    let ledger_dir = fx.lib.root().join(".ledger");
    fs::create_dir_all(&ledger_dir).unwrap();
    fs::write(ledger_dir.join("kept.json"), b"{ corrupt kept json").unwrap();

    // Unrelated edits, config updates, index rebuild and deletions all succeed.
    set_meeting_title(
        &fx.lib,
        &fx.journal_root(),
        &current.id,
        "Renamed Synthetic",
    )
    .unwrap();
    crate::config::Config::update(&fx.data_dir(), |cfg| {
        cfg.library = Some(fx.lib.root().to_owned());
        Ok(())
    })
    .unwrap();
    fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
    let deleted = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &current.id).unwrap();
    assert_eq!(deleted.state, DeleteState::Deleted, "{deleted:?}");
    assert!(!fx.lib.meeting_exists(&current.id).unwrap());
}

#[test]
fn r57_legacy_job_survives_finished_cleanup_queue_prune_and_restart() {
    let fx = Fx::new();
    let queue = fx.queue();
    // Pre-upgrade finished import job holding staged audio (owned_staging absent / false).
    let (legacy_job, staged) = finished_import(&fx, "c".repeat(64).as_str());
    let legacy_dir = queue.job_dir(&legacy_job);
    let legacy_job_json = legacy_dir.join(crate::queue::JOB_JSON);
    let mut raw: serde_json::Value = fsutil::read_json(&legacy_job_json).unwrap();
    raw.as_object_mut().unwrap().remove("owned_staging");
    fsutil::write_json_atomic(&legacy_job_json, &raw).unwrap();

    // Current-version finished import job (owned_staging: true).
    let (current_job, current_staged) = finished_import(&fx, "d".repeat(64).as_str());
    assert!(queue.get(&current_job).unwrap().owned_staging);

    let report = fx
        .lib
        .write(|tx| queue.remove_finished_preserving_report(tx, "import", &fx.probe, &[]))
        .unwrap();
    assert_eq!(report.removed, 1, "{report:?}");
    assert_eq!(report.kept.len(), 1, "{report:?}");
    assert_eq!(report.kept[0].path, legacy_dir);
    assert!(
        staged.is_file(),
        "legacy staged audio must survive finished cleanup"
    );
    assert!(
        !current_staged.exists(),
        "current-version job should be cleaned up"
    );

    let pruned = fx
        .lib
        .write(|tx| queue.prune(tx, &fx.probe, &crate::queue::PruneCriteria::default()))
        .unwrap();
    assert!(pruned.removed.is_empty(), "{pruned:?}");
    assert!(
        pruned
            .kept
            .iter()
            .any(|k| k.id == legacy_job && k.reason == crate::queue::PruneKeep::LegacyAudio),
        "{pruned:?}"
    );
    assert!(
        staged.is_file(),
        "legacy staged audio must survive queue prune"
    );

    // Restarting the legacy job must not flip owned_staging while legacy files remain.
    let restarted = fx.enqueue("import", "c".repeat(64).as_str(), serde_json::json!({}));
    assert_eq!(restarted, legacy_job);
    assert!(
        !queue.get(&legacy_job).unwrap().owned_staging,
        "restarting a legacy job with staged files must keep owned_staging false"
    );
}

#[test]
fn r57_retry_replaces_obsolete_folder_advice() {
    let fx = Fx::new();
    let (owner, _) = populated(&fx, Handling::Copy);
    let broken = ledger::Store::library(fx.lib.root()).file(&Owner::Meeting(owner.id.clone()));
    let saved = fs::read(&broken).unwrap();
    fs::write(&broken, b"{").unwrap();
    let first =
        remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &owner.id, || Ok(()))
            .unwrap();
    assert_eq!(
        first.pending.unwrap().advice,
        cleanup::LEGACY_MEETING_LEDGER_ADVICE
    );
    fs::write(&broken, saved).unwrap();
    let dir = fx.dir(&owner.id);
    fs::write(dir.join(crate::paths::MEETING_JSON), b"{").unwrap();
    let retry = recheck_delete_preview(&fx.lib, &fx.probe, &fx.opts(), &owner.id, || Ok(()))
        .unwrap()
        .pending
        .unwrap();
    let stored = cleanup::pending_entry(fx.lib.root(), &retry.target)
        .unwrap()
        .unwrap();
    assert_eq!(stored.advice, retry.advice);
    assert!(stored.preview_only);
    assert!(dir.exists());
}

#[test]
fn r58_frozen_recording_stays_when_reprocessing_or_stopping_keep() {
    use crate::config::{Config, Retention};
    use crate::ops::{RecordingKeepCheck, RecordingKeepOutcome, set_recording_keep_checked};
    use crate::retention::{KeepReason, ReprocessRetention, Verdict, reprocess_preview};

    let fx = Fx::new();
    let (meeting, _) = populated(&fx, Handling::Copy);
    let store = ledger::Store::library(fx.lib.root());
    let owner = Owner::Meeting(meeting.id.clone());
    let mut listed = store.read(&owner).unwrap().unwrap();
    let mut config = Config::default();
    config.retention = Retention::DeleteImmediately {
        wait_until_named: false,
    };
    config.save(&fx.data_dir()).unwrap();

    let preview = || reprocess_preview(&fx.lib, &meeting, &config, crate::schema::now()).unwrap();
    let current = preview();
    assert_eq!(current.label, ReprocessRetention::DeleteOnCompletion);
    listed
        .entries
        .iter_mut()
        .find(|entry| entry.kind == ledger::Kind::Recording)
        .unwrap()
        .legacy = Some(true);
    store.write(&listed).unwrap();
    let frozen = preview();
    crate::ops::set_recording_keep(&fx.lib, &fx.data_dir(), &meeting.id, true, None).unwrap();
    let outcome = set_recording_keep_checked(
        &fx.lib,
        &fx.data_dir(),
        &meeting.id,
        false,
        None,
        Some(RecordingKeepCheck {
            approved: None,
            probe: &fx.probe,
        }),
    )
    .unwrap();
    let kept = matches!(outcome, RecordingKeepOutcome::Changed(edit, Some(effect))
        if edit.recording.retention_override.is_none()
            && effect.status.verdict == Verdict::Keep(KeepReason::Legacy));
    assert_eq!(
        (frozen.label, kept),
        (ReprocessRetention::Legacy, true),
        "Transcribe again and Stop keeping must both preserve frozen audio",
    );
    assert_ne!(frozen.token, current.token);
}

#[test]
fn r57_manual_removal_receipt_describes_kept_and_eligible_playback() {
    for case in ["eligible", "shared", "damaged", "legacy", "changed"] {
        let fx = Fx::new();
        let cache = fx.cache();
        let lib = fx.lib.clone().with_playback_cache(&cache);
        let (meeting, _) = populated(&fx, Handling::Copy);
        let owner = Owner::Meeting(meeting.id.clone());
        let copy = populated_playback(&cache, &meeting);
        let store = ledger::Store::cache(&cache, lib.root());
        let damaged = store.file(&owner);
        if case == "shared" {
            ledger::Store::cache(&cache, &fx.tmp.path().join("peer"))
                .record(&owner, &copy, ledger::Kind::PlaybackCache)
                .unwrap();
        } else if case == "damaged" {
            fs::write(&damaged, b"{").unwrap();
        } else if case == "legacy" {
            let mut listed = store.read(&owner).unwrap().unwrap();
            let entry = listed
                .entries
                .iter_mut()
                .find(|entry| entry.kind == ledger::Kind::PlaybackCache)
                .unwrap();
            entry.legacy = Some(true);
            store.write(&listed).unwrap();
        } else if case == "changed" {
            fs::write(&copy, b"changed synthetic playback").unwrap();
        }
        let library_ledger = ledger::Store::library(lib.root()).file(&owner);
        fs::write(&library_ledger, b"{").unwrap();
        remember_delete_refusal_checked(&lib, &fx.probe, &fx.opts(), &meeting.id, || Ok(()))
            .unwrap();
        fs::remove_dir_all(fx.dir(&meeting.id)).unwrap();
        assert_eq!(lib.write(Index::repair_pending).unwrap().removed, 1);
        let feed = crate::activity::snapshot(&lib, &fx.probe, crate::schema::now()).unwrap();
        let id = crate::activity::MANUAL_FOLDER_RECEIPT_ROW;
        let row = feed.items.iter().find(|row| row.id == id).unwrap();
        assert_eq!(
            row.progress
                .words
                .contains("If it stays gone, eligible playback copies are removed at a startup at least a day after the first check."),
            case == "eligible",
            "{case}: {row:?}"
        );
        if case != "eligible" {
            let path = if case == "damaged" { &damaged } else { &copy };
            assert!(
                feed.cleanup_details[id]
                    .text
                    .contains(path.to_str().unwrap())
            );
        }
        assert!(copy.is_file());
    }
}

#[test]
fn r59_saved_journal_cleanup_removes_only_listed_marked_chunks() {
    let fx = Fx::new();
    let dir = fx.journal(SESSION);
    let listed = dir.join("mic").join("000000.f32");
    let unlisted = dir.join("mic").join("000099.f32");
    fs::write(&unlisted, b"restored chunk audio").unwrap();

    let kept = fx
        .lib
        .write(|tx| finish_saved_journal(tx, &dir, SESSION, None))
        .unwrap();
    assert_eq!(
        kept,
        vec![cleanup::LeftItem {
            path: dir.clone(),
            reason: cleanup::Left::Unlisted,
        }]
    );
    assert!(!listed.exists(), "listed, marked chunk should be removed");
    assert_eq!(
        fs::read(&unlisted).unwrap(),
        b"restored chunk audio",
        "unlisted chunk must stay"
    );
    assert!(
        retained_journal_is_finished(&dir).unwrap(),
        "retained journal must record completion"
    );
}

#[test]
fn r58_recovered_recording_has_its_own_origin_in_a_migrated_ledger() {
    let fx = Fx::new();
    let m = recording("m-005801", ProcessingStatus::Provisional);
    fx.save(&m);
    let dir = fx.dir(&m.id);
    let audio = dir.join("audio.m4a");
    let store = ledger::Store::library(fx.lib.root());
    let owner = Owner::Meeting(m.id.clone());
    store
        .update(&owner, |ledger| ledger.migrated = true)
        .unwrap();
    fs::write(&audio, b"synthetic new encoding").unwrap();
    fx.list_meeting(&m.id, &audio, ledger::Kind::Recording);
    assert_eq!(
        ledger::recording_origin(&fx.lib, &dir, &m).unwrap(),
        ledger::RecordingOrigin::CurrentVersion
    );

    // A previous writer omitted false. An unspecified entry in a migrated
    // ledger must still stay frozen after an unrelated write.
    let file = store.file(&owner);
    let mut raw: serde_json::Value = fsutil::read_json(&file).unwrap();
    for entry in raw["entries"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("legacy");
    }
    fsutil::write_json_atomic(&file, &raw).unwrap();
    store.update(&owner, |_| {}).unwrap();
    assert_eq!(
        ledger::recording_origin(&fx.lib, &dir, &m).unwrap(),
        ledger::RecordingOrigin::Legacy
    );
}

#[test]
fn r58_delete_removes_new_primary_and_leaves_old_staged_audio() {
    let fx = Fx::new();
    let m = recording("m-005802", ProcessingStatus::Done);
    let journal = fx.journal(SESSION);
    let job = fx.reserve_recording(crate::queue::RECORD_FINAL_KIND, SESSION, &journal, &m.id);
    fx.finish_job(&job);
    let job_dir = fx.queue().job_dir(&job);
    let stage = job_dir.join("audio.wav");
    fs::write(&stage, b"synthetic older staged audio").unwrap();
    let record = job_dir.join(crate::queue::JOB_JSON);
    let mut raw: serde_json::Value = fsutil::read_json(&record).unwrap();
    raw.as_object_mut().unwrap().remove("owned_staging");
    fsutil::write_json_atomic(&record, &raw).unwrap();

    fx.save(&m);
    ledger::Store::library(fx.lib.root())
        .update(&Owner::Meeting(m.id.clone()), |ledger| {
            ledger.migrated = true
        })
        .unwrap();
    let primary = placed_audio(&fx, &m.id, b"synthetic new encoding");
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(plan.owned_audio.len(), 1);
    assert!(plan.owned_audio[0].ends_with("/audio.m4a"));
    assert!(left(&plan).contains(&(stage.clone(), cleanup::Left::LegacyStagedAudio)));
    assert!(plan.legacy_recording_kept.is_none());
    let report = confirm_r58_plan(&fx, &plan).unwrap();
    assert_eq!(report.state, DeleteState::Deleted);
    assert_eq!(report.left_in_place, plan.left_in_place);
    assert!(!primary.exists());
    assert_eq!(fs::read(&stage).unwrap(), b"synthetic older staged audio");
}

#[test]
fn r58_delete_refuses_duplicate_canonical_meeting_folders() {
    let fx = Fx::new();
    let m = meeting("m-005803", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let first = fx.dir(&m.id).join(crate::paths::MEETING_JSON);
    forget_ledgers(&fx);
    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    let duplicate = first
        .parent()
        .unwrap()
        .with_file_name("zz-restored-copy-005803");
    fs::create_dir(&duplicate).unwrap();
    let second = duplicate.join(crate::paths::MEETING_JSON);
    fs::copy(&first, &second).unwrap();
    let rebuilt = fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
    assert_eq!(rebuilt.meetings, 1);
    assert_eq!(rebuilt.skipped[0].path, second);

    let refusal = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert!(refusal.preview_confirmation.is_none(), "{refusal:?}");
    assert!(
        refusal
            .pending
            .unwrap()
            .items
            .iter()
            .any(|item| item.path == duplicate && item.reason == Doubt::DuplicateMeeting)
    );
    assert_eq!(
        confirm_r58_plan(&fx, &plan).unwrap_err().code(),
        crate::confirmation::CHANGED_CODE
    );
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(report.state, DeleteState::CleanupPending);
    assert!(first.is_file() && second.is_file());
    assert_eq!(fx.lib.write(|tx| Index::rebuild(tx)).unwrap().meetings, 1);
}

#[test]
fn r58_metadata_only_legacy_job_is_not_retained_audio() {
    let fx = Fx::new();
    let mut m = meeting("m-005804", Handling::Copy, "audio.m4a");
    m.recording.as_mut().unwrap().state = RecordingState::Deleted;
    let id = fx.enqueue("enrich", m.id.as_str(), serde_json::json!({}));
    fx.finish_job(&id);
    let job_dir = fx.queue().job_dir(&id);
    fx.save(&m);
    forget_ledgers(&fx);
    fx.lib.write(|_| Ok(())).unwrap();

    let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
    assert_eq!(
        left(&plan),
        vec![(job_dir.clone(), cleanup::Left::LegacyJob)]
    );
    assert!(plan.legacy_recording_kept.is_none());
    let report = confirm_r58_plan(&fx, &plan).unwrap();
    assert_eq!(report.state, DeleteState::Deleted);
    assert_eq!(report.left_in_place, plan.left_in_place);
    assert!(job_dir.join(crate::queue::JOB_JSON).is_file());
}

fn confirm_r58_plan(fx: &Fx, plan: &DeleteReport) -> Result<DeleteReport> {
    delete_meeting_with_actions(
        &fx.lib,
        &fx.probe,
        &fx.opts(),
        &plan.meeting_id,
        Some(plan.preview_confirmation.as_deref().unwrap()),
        DeleteActionChoice::default(),
        || Ok(()),
    )
}

#[test]
fn r58_diagnostics_distinguish_retained_legacy_audio_from_unpublished_meetings() {
    let fx = Fx::new();
    let old = meeting("m-005805", Handling::Copy, "audio.m4a");
    fx.save(&old);
    let retained = fx.dir(&old.id);
    let audio = retained.join("audio.m4a");
    fs::write(&audio, b"synthetic older recording").unwrap();
    forget_ledgers(&fx);

    let unfinished = mid("m-005806");
    let unpublished = retained.with_file_name("unfinished-005806");
    fs::create_dir(&unpublished).unwrap();
    fs::write(
        unpublished.join("audio.m4a"),
        b"synthetic unpublished recording",
    )
    .unwrap();
    let report = delete_meeting(&fx.lib, &fx.probe, &fx.opts(), &old.id).unwrap();
    assert_eq!(report.state, DeleteState::Deleted);
    assert!(audio.is_file());
    assert_eq!(
        diagnose(&fx.lib, &fx.data_dir(), &fx.probe)
            .unwrap()
            .unpublished_meetings,
        vec![unfinished.clone()]
    );

    fs::write(&audio, b"synthetic replacement recording").unwrap();
    assert!(
        diagnose(&fx.lib, &fx.data_dir(), &fx.probe)
            .unwrap()
            .unpublished_meetings
            .contains(&old.id)
    );
    fs::remove_file(audio).unwrap();
    assert_eq!(
        diagnose(&fx.lib, &fx.data_dir(), &fx.probe)
            .unwrap()
            .unpublished_meetings,
        vec![unfinished]
    );
}

#[test]
fn p3a_session_meetings_batch_mixed_journal_and_damaged_candidates_with_counters() {
    use chrono::TimeZone as _;

    let fx = Fx::new();
    let started_ok = chrono::Utc
        .with_ymd_and_hms(2026, 4, 15, 10, 30, 0)
        .unwrap();
    let started_damaged = chrono::Utc
        .with_ymd_and_hms(2026, 4, 15, 10, 31, 0)
        .unwrap();
    let session_ok = "s-20260415-103000-aaaa";
    let session_damaged = "s-20260415-103100-bbbb";
    let session_gone = "s-20260415-103000-cccc";

    // Write valid journal manifests for session_ok (10:30) and session_damaged (10:31)
    // in the same month so partition_point + take_while isolates the damaged minute.
    let lib_canon = fx.lib.root().canonicalize().unwrap();
    for (sid, started) in [(session_ok, started_ok), (session_damaged, started_damaged)] {
        let jdir = fx.journal_root().join(sid);
        fs::create_dir_all(&jdir).unwrap();
        let manifest = serde_json::json!({
            "version": 1,
            "session_id": sid,
            "started_at": started.to_rfc3339(),
            "meta": {
                "library_root": lib_canon,
            },
        });
        fs::write(
            jdir.join("session.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    // Create a valid meeting linked to session_ok in minute 10:30.
    let mut m_ok = meeting("m-009901", Handling::Copy, "audio.m4a");
    m_ok.started_at = started_ok.fixed_offset();
    m_ok.source = crate::schema::Source::Recording;
    m_ok.source_id = Some(format!("recording:{session_ok}"));
    fx.save(&m_ok);

    // Create a damaged meeting folder in minute 10:31 of the same month.
    let month_dir = fx.lib.root().join("2026").join("04");
    let damaged_dir = month_dir.join("2026-04-15-1031-damaged");
    fs::create_dir_all(&damaged_dir).unwrap();
    fs::write(damaged_dir.join("meeting.json"), b"{ not valid json").unwrap();

    // Create a journal-less published meeting for session_gone via session ledger
    // in the same month so the library has 1 month directory total and
    // month_listings_count() <= 1 proves TolerantMeetingLookup is reused!
    let mut m_gone = meeting("m-009902", Handling::Copy, "audio.m4a");
    m_gone.started_at = started_ok.fixed_offset();
    m_gone.source = crate::schema::Source::Recording;
    m_gone.source_id = Some(format!("recording:{session_gone}"));
    m_gone.processing.status = crate::schema::ProcessingStatus::Done;
    fx.save(&m_gone);
    let gone_dir = fx.journal_root().join(session_gone);
    let id = fx.enqueue(
        crate::queue::RECORD_FINAL_KIND,
        session_gone,
        serde_json::json!({
            "session_id": session_gone,
            "journal_dir": gone_dir,
        }),
    );
    fs::write(
        fx.queue().job_dir(&id).join(RECORD_MEETING_ID_FILE),
        m_gone.id.as_str(),
    )
    .unwrap();

    crate::library::reset_read_counters();
    let batch = session_meetings_batch(
        &fx.lib,
        &fx.journal_root(),
        &[
            session_ok.to_owned(),
            session_damaged.to_owned(),
            session_gone.to_owned(),
        ],
    );
    assert!(
        crate::library::scan_meeting_folders_count() <= 1,
        "session_meetings_batch must scan meeting folders at most once"
    );
    assert!(
        crate::library::month_listings_count() <= 1,
        "month listing must happen at most once per month"
    );
    let ok_res = batch.get(session_ok).unwrap().as_ref().unwrap();
    assert_eq!(ok_res.len(), 1);
    assert_eq!(ok_res[0].id, m_ok.id);
    // session_damaged has no readable match and sees the damaged sibling error.
    assert!(batch.get(session_damaged).unwrap().is_err());
    // session_gone (journal manifest absent) resolves through the final job's recorded meeting.
    let gone_res = batch.get(session_gone).unwrap().as_ref().unwrap();
    assert_eq!(gone_res.len(), 1);
    assert_eq!(gone_res[0].id, m_gone.id);
}

#[cfg(unix)]
#[test]
fn p3a_tolerant_meeting_lookup_isolates_inaccessible_branch() {
    let fx = Fx::new();
    let m_good = meeting("m-009910", Handling::Copy, "audio.m4a");
    fx.save(&m_good);

    let blocked_month = fx.lib.root().join("2025").join("11");
    fs::create_dir_all(&blocked_month).unwrap();
    set_mode(&blocked_month, 0o000);

    let lookup = fx.lib.meeting_lookup_tolerant().unwrap();
    // Accessible meeting still resolves cleanly.
    assert_eq!(lookup.find(&m_good.id).unwrap().1.id, m_good.id);
    // Inaccessible month preserves its error (when not running as root).
    let blocked_res = lookup.month_names("2025", "11");
    // Restore permissions before asserting so tempdir cleanup always succeeds.
    set_mode(&blocked_month, 0o755);
    if unsafe { libc::geteuid() } != 0 {
        assert!(
            blocked_res.is_err(),
            "inaccessible month branch should preserve its read error"
        );
    }
}

#[test]
fn remember_delete_refusal_checked_rejects_under_writer_lock_without_mutating_pending() {
    let fx = Fx::new();
    let m = meeting("m-009911", Handling::Copy, "audio.m4a");
    fx.save(&m);
    let ledger_path =
        ledger::Store::library(fx.lib.root()).file(&ledger::Owner::Meeting(m.id.clone()));
    fs::write(&ledger_path, b"{ damaged ledger").unwrap();

    let target = cleanup::Target::Meeting(m.id.clone());
    assert!(
        cleanup::pending_entry(fx.lib.root(), &target)
            .unwrap()
            .is_none()
    );

    let err = remember_delete_refusal_checked(&fx.lib, &fx.probe, &fx.opts(), &m.id, || {
        Err(Error::InvalidInput("mismatched library".into()))
    })
    .expect_err("rejecting admission callback must fail under writer lock");
    assert_eq!(err.code(), "invalid_input");
    assert!(
        cleanup::pending_entry(fx.lib.root(), &target)
            .unwrap()
            .is_none(),
        "rejected admission must leave pending cleanup records unchanged"
    );
}

#[test]
fn a_copy_that_sorts_first_never_answers_for_a_recording_session() {
    let fx = Fx::new();
    fx.journal(SESSION);
    let mut meeting = recording("m-000001", ProcessingStatus::Provisional);
    meeting.title = Some("Older text".into());
    fx.save(&meeting);
    let dir = fx.dir(&meeting.id);
    let name = dir.file_name().unwrap().to_str().unwrap();
    let copy = dir.with_file_name(format!("{}-0-backup", &name[..15]));
    assert!(copy < dir);
    fs::create_dir(&copy).unwrap();
    let record = crate::paths::MEETING_JSON;
    fs::copy(dir.join(record), copy.join(record)).unwrap();
    // A save does not follow a link either, whatever its name says.
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        &copy,
        dir.with_file_name(format!("{}-0-backup-000001", &name[..15])),
    )
    .unwrap();
    meeting.title = Some("Current text".into());
    fx.save(&meeting);

    let (root, session) = (fx.journal_root(), SESSION.to_owned());
    let batch = session_meetings_batch(&fx.lib, &root, std::slice::from_ref(&session));
    let found = batch[&session].as_ref().unwrap();
    assert_eq!(found[0].title.as_deref(), Some("Current text"));
    let changed = apply_session_tags(&fx.lib, &root, SESSION, &["new".into()], &[]).unwrap();
    assert_eq!(changed, [meeting.id.clone()]);
    let saved = fx.lib.load_meeting(&meeting.id).unwrap();
    assert_eq!(saved.title.as_deref(), Some("Current text"));
    assert_eq!(saved.effective_tags(), ["new"]);
}

#[test]
fn a_delete_blocked_by_a_misplaced_voice_file_names_that_file_only() {
    let fx = Fx::new();
    let (m, person) = populated(&fx, Handling::Copy);
    let file = fx
        .lib
        .person_dir(&person)
        .join(crate::paths::VOICEPRINTS_JSON);
    let text = fs::read_to_string(&file).unwrap();
    for damaged in [
        text.replacen(person.as_str(), "p-b2b2b2", 1),
        "{ not json".to_owned(),
    ] {
        fs::write(&file, &damaged).unwrap();
        let plan = delete_plan(&fx.lib, &fx.probe, &fx.opts(), &m.id).unwrap();
        let items = plan.pending.unwrap().items;
        assert!(items.iter().any(|item| item.path == file), "{items:?}");
        assert!(
            items.iter().all(|item| item.path != fx.lib.people_dir()),
            "{items:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn discard_retry_handles_shifted_st_dev_on_live_sidecar_and_rejects_replaced_inode() {
    use crate::live_identity::sidecar_path;
    use std::os::unix::fs::MetadataExt as _;

    let setup = || {
        let fx = Fx::new();
        fx.journal(SESSION);
        clear_live_mic_turn(&fx);
        fx.lib
            .write(|tx| replace_discard_intent(tx, &fx.journal_root(), SESSION, false))
            .unwrap();

        // Simulate APFS reboot st_dev shift persisted before the pending entry was recorded.
        let intent_path = discard_intent_path(&fx.journal_root(), SESSION).unwrap();
        let mut intent: serde_json::Value = crate::fsutil::read_json(&intent_path).unwrap();
        let dev = intent["live_sidecar"][0][0].as_u64().unwrap() ^ 1;
        intent["live_sidecar"][0][0] = serde_json::json!(dev);
        let bytes = serde_json::to_vec(&intent).unwrap();
        write_discard_fence(&fx.journal_root(), SESSION, &digest_discard(&bytes)).unwrap();
        crate::fsutil::write_atomic_with_mode(&intent_path, &bytes, Some(0o600)).unwrap();

        let manifest_path = fx.journal_root().join(SESSION).join(SESSION_MANIFEST);
        let mut manifest: serde_json::Value = crate::fsutil::read_json(&manifest_path).unwrap();
        let fid = manifest["mic"]["chunks"][0]["file_id"].as_str().unwrap();
        let (cdev, cino) = fid.split_once('-').unwrap();
        let cshifted = u64::from_str_radix(cdev, 16).unwrap() ^ 1;
        manifest["mic"]["chunks"][0]["file_id"] = serde_json::json!(format!("{cshifted:x}-{cino}"));
        crate::fsutil::write_json_atomic(&manifest_path, &manifest).unwrap();

        let first = discard_session(
            &fx.lib,
            &fx.probe,
            &fx.opts(),
            SESSION,
            CaptureOwnership::Agent { live: true },
        )
        .unwrap();
        assert!(first.pending.is_some());

        let sidecar = sidecar_path(fx.lib.root(), SESSION).unwrap();
        (fx, sidecar)
    };

    // Positive: shifted st_dev removes both journal and live sidecar cleanly.
    let (fx, sidecar) = setup();
    let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(retry.complete, "{retry:?}");
    assert!(retry.left_in_place.is_empty(), "{retry:?}");
    assert!(!sidecar.exists());
    assert!(!fx.journal_root().join(SESSION).exists());

    // Negative: live sidecar replaced with identical bytes (new st_ino) stays Left::Changed.
    let (fx, sidecar) = setup();
    let bytes = fs::read(&sidecar).unwrap();
    let old_hold = fs::File::open(&sidecar).unwrap();
    let old_ino = old_hold.metadata().unwrap().ino();
    let replacement = sidecar.with_extension("replacement");
    fs::write(&replacement, &bytes).unwrap();
    fs::rename(&replacement, &sidecar).unwrap();
    assert_ne!(fs::metadata(&sidecar).unwrap().ino(), old_ino);
    drop(old_hold);

    let retry = discard_session(&fx.lib, &fx.probe, &fx.opts(), SESSION, AGENT_IDLE).unwrap();
    assert!(retry.complete, "{retry:?}");
    assert_eq!(
        retry.left_in_place,
        [cleanup::LeftItem {
            path: sidecar.clone(),
            reason: cleanup::Left::Changed,
        }]
    );
    assert_eq!(fs::read(&sidecar).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn journal_root_symlink_is_refused_and_temp_confirmation_binds_inode() {
    let fx = Fx::new();
    let outside = tempfile::tempdir().unwrap();
    let foreign_session = outside.path().join("s-outside");
    fs::create_dir_all(&foreign_session).unwrap();
    let foreign_tmp = foreign_session.join(".session.json.tmp-999999-1");
    fs::write(&foreign_tmp, b"stale").unwrap();
    // Point `<data_dir>/journal` at `outside` via symlink.
    fs::create_dir_all(fx.data_dir()).unwrap();
    let jroot = fx.journal_root();
    let _ = fs::remove_dir_all(&jroot);
    std::os::unix::fs::symlink(outside.path(), &jroot).unwrap();

    let sweep = sweep_orphan_temps(&fx.lib, &fx.data_dir(), &fx.probe).unwrap();
    assert_eq!(sweep, 0);
    assert!(
        foreign_tmp.is_file(),
        "symlinked journal root must not be crossed"
    );

    // Confirmation record of OrphanTemp must change when inode swaps with same path/len/mtime.
    let real_file = fx.lib.root().join(".meeting.json.tmp-999999-1");
    fs::write(&real_file, b"abcd").unwrap();
    let id1 = cleanup::FileIdentity::from_file(&fs::File::open(&real_file).unwrap()).unwrap();
    let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let t1 = OrphanTemp {
        path: real_file.clone(),
        modified: fixed_time,
        len: 4,
        identity: Some(id1),
    };
    let swapped = fx.lib.root().join(".swap-tmp");
    fs::write(&swapped, b"abcd").unwrap();
    fs::rename(&swapped, &real_file).unwrap();
    let id2 = cleanup::FileIdentity::from_file(&fs::File::open(&real_file).unwrap()).unwrap();
    assert_ne!(id1, id2);
    let t2 = OrphanTemp {
        path: real_file,
        modified: fixed_time,
        len: 4,
        identity: Some(id2),
    };
    assert_ne!(
        crate::confirmation::digest(&t1.confirmation_record()).unwrap(),
        crate::confirmation::digest(&t2.confirmation_record()).unwrap()
    );
}

#[test]
fn journal_only_discard_removes_adopted_partial_journal_and_clears_job_recovery() {
    let fx = Fx::new();
    let session = "s-20261230-010203-aaaa";
    let journal = fx.journal_in(session, "recording", 999_999, JOURNAL_START);
    let meeting_id = fx.lib.new_meeting_id().unwrap();
    let job_id = crate::queue::JobId::for_key(crate::queue::RECORD_FINAL_KIND, session);
    let audio_bytes = b"synthetic-saved-partial-aac";

    let meeting_audio = fx
        .lib
        .write(|tx| {
            let mut m = Meeting::new(
                meeting_id.clone(),
                crate::schema::Source::Recording,
                crate::schema::now(),
            );
            m.source_id = Some(format!("recording:{session}"));
            m.processing.status = ProcessingStatus::Done;
            let dir = tx.create_meeting_dir(&m)?;
            let audio = dir.join("audio.m4a");
            fs::write(&audio, audio_bytes)?;
            m.recording = Some(crate::schema::Recording {
                state: crate::schema::RecordingState::Available,
                handling: crate::schema::Handling::Copy,
                path: PathBuf::from("audio.m4a"),
                original_path: None,
                sha256: crate::schema::sha256_hex(audio_bytes),
                bytes: audio_bytes.len() as u64,
                source_sha256: None,
                sources: Vec::new(),
                retention_override: None,
                delete_after: None,
            });
            let lib_store = ledger::Store::library(tx.root());
            lib_store.relocate_meeting(&meeting_id, &dir)?;
            lib_store.record_mark(
                &ledger::Owner::Meeting(meeting_id.clone()),
                &audio,
                ledger::Kind::Recording,
                ledger::full_bytes_mark(audio_bytes),
            )?;
            lib_store.adopt(session, &meeting_id)?;
            ledger::Store::journal(&fx.journal_root(), tx.root()).adopt(session, &meeting_id)?;
            tx.save_recovered_meeting(&m, dir)?;

            let q = crate::queue::Queue::open(tx.root())?;
            q.enqueue(
                tx,
                crate::queue::RECORD_FINAL_KIND,
                session,
                serde_json::json!({
                    "session_id": session,
                    "journal_dir": journal,
                }),
            )?;
            Ok(audio)
        })
        .unwrap();

    let q = crate::queue::Queue::open(fx.lib.root()).unwrap();
    let lease = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
    lease
        .commit(&fx.lib, crate::queue::JobState::Done, |tx, _| {
            lease.set_partial_rescue_saved_token_in(tx, Some("tok-1".into()))?;
            lease.record_recovery_state_in(
                tx,
                &[cleanup::LeftItem {
                    path: journal.clone(),
                    reason: cleanup::Left::UnverifiedChunk,
                }],
                false,
            )?;
            replace_discard_intent(tx, &fx.journal_root(), session, true)
        })
        .unwrap();
    lease.release(&fx.lib).unwrap();

    let report = discard_session(&fx.lib, &fx.probe, &fx.opts(), session, AGENT_IDLE).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(report.left_in_place.is_empty(), "{report:?}");
    assert!(!journal.exists(), "adopted partial journal must be removed");
    assert_eq!(
        fs::read(&meeting_audio).unwrap(),
        audio_bytes,
        "saved partial meeting audio must stay untouched"
    );
    let job = crate::queue::Queue::open(fx.lib.root())
        .unwrap()
        .get(&job_id)
        .unwrap();
    assert!(
        job.recording_recovery.is_empty(),
        "discarded journal recovery reference must be cleared: {:?}",
        job.recording_recovery
    );
    assert!(job.partial_rescue_saved_token.is_none());
}
