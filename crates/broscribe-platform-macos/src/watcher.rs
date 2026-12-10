//! Library watcher on FSEvents (file-level events on a private serial
//! dispatch queue), filtered and debounced by
//! [`broscribe_platform::watch::ChangeDebouncer`].

use std::ffi::{CStr, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::mpsc::Sender;

use broscribe_platform::watch::{ChangeDebouncer, LibraryChangeFilter, RawChange};
use broscribe_platform::{ChangeCallback, Error, LibraryWatcher, Result, WatchHandle};
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2_core_foundation::{CFArray, CFString};
use objc2_core_services::{
    ConstFSEventStreamRef, FSEventStreamContext, FSEventStreamCreate, FSEventStreamEventFlags,
    FSEventStreamEventId, FSEventStreamInvalidate, FSEventStreamRef, FSEventStreamRelease,
    FSEventStreamSetDispatchQueue, FSEventStreamStart, FSEventStreamStop,
    kFSEventStreamCreateFlagFileEvents, kFSEventStreamCreateFlagNoDefer,
    kFSEventStreamEventFlagEventIdsWrapped, kFSEventStreamEventFlagKernelDropped,
    kFSEventStreamEventFlagMustScanSubDirs, kFSEventStreamEventFlagRootChanged,
    kFSEventStreamEventFlagUserDropped, kFSEventStreamEventIdSinceNow,
};

/// FSEvents' own coalescing; the debouncer adds the 500 ms quiet period.
const LATENCY_S: f64 = 0.1;

pub struct MacLibraryWatcher;

impl LibraryWatcher for MacLibraryWatcher {
    fn watch(&self, root: &Path, on_change: ChangeCallback) -> Result<Box<dyn WatchHandle>> {
        Ok(Box::new(Self::start(root, on_change)?))
    }
}

impl MacLibraryWatcher {
    fn start(root: &Path, on_change: ChangeCallback) -> Result<MacWatchHandle> {
        if !root.is_dir() {
            return Err(Error::NotFound(format!(
                "library folder {}",
                root.display()
            )));
        }
        let filter = LibraryChangeFilter::new(root);
        let watched = filter
            .canonical_root()
            .to_str()
            .ok_or_else(|| Error::InvalidInput(format!("non-UTF-8 path {}", root.display())))?
            .to_owned();
        let debouncer = ChangeDebouncer::spawn(filter, on_change)?;

        // Owned by the handle; freed after the stream is gone.
        let sender: *mut Sender<RawChange> = Box::into_raw(Box::new(debouncer.sender()));
        let mut context = FSEventStreamContext {
            version: 0,
            info: sender.cast::<c_void>(),
            retain: None,
            release: None,
            copyDescription: None,
        };
        let paths = CFArray::from_retained_objects(&[CFString::from_str(&watched)]);
        // SAFETY: the callback matches FSEventStreamCallback, `context` is
        // copied by FSEvents, and `info` stays valid until the stream is
        // invalidated and drained in `MacWatchHandle::finish`.
        let stream = unsafe {
            FSEventStreamCreate(
                None,
                Some(on_events),
                &mut context,
                AsRef::<CFArray>::as_ref(&*paths),
                kFSEventStreamEventIdSinceNow,
                LATENCY_S,
                kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagNoDefer,
            )
        };
        if stream.is_null() {
            // SAFETY: never handed to FSEvents.
            drop(unsafe { Box::from_raw(sender) });
            return Err(Error::Internal(format!(
                "FSEventStreamCreate failed for {watched}"
            )));
        }
        let queue = DispatchQueue::new("org.broscribe.library-watch", DispatchQueueAttr::SERIAL);
        let mut handle = MacWatchHandle {
            stream,
            queue,
            sender,
            debouncer: Some(debouncer),
            started: false,
        };
        // SAFETY: `stream` is valid; the queue outlives the stream (both
        // owned by the handle, the stream released first).
        unsafe { FSEventStreamSetDispatchQueue(stream, Some(&handle.queue)) };
        // SAFETY: as above. On failure `handle` drops and releases everything.
        if !unsafe { FSEventStreamStart(stream) } {
            return Err(Error::Internal(format!(
                "FSEventStreamStart failed for {watched}"
            )));
        }
        handle.started = true;
        Ok(handle)
    }
}

/// FSEvents callback, on the watch's dispatch queue.
unsafe extern "C-unwind" fn on_events(
    _stream: ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: NonNull<c_void>,
    flags: NonNull<FSEventStreamEventFlags>,
    _ids: NonNull<FSEventStreamEventId>,
) {
    // SAFETY: `info` is the `Sender` installed in `watch`, alive until the
    // stream has been invalidated and its queue drained.
    let sender = unsafe { &*info.cast::<Sender<RawChange>>() };
    // SAFETY: without kFSEventStreamCreateFlagUseCFTypes, `paths` is an array
    // of `count` C strings and `flags` an array of `count` flags.
    let (paths, flags) = unsafe {
        (
            std::slice::from_raw_parts(paths.as_ptr().cast::<*const c_char>(), count),
            std::slice::from_raw_parts(flags.as_ptr(), count),
        )
    };
    let rescan = kFSEventStreamEventFlagMustScanSubDirs
        | kFSEventStreamEventFlagUserDropped
        | kFSEventStreamEventFlagKernelDropped
        | kFSEventStreamEventFlagEventIdsWrapped
        | kFSEventStreamEventFlagRootChanged;
    for (&path, &flag) in paths.iter().zip(flags) {
        let change = if flag & rescan != 0 || path.is_null() {
            RawChange::Rescan
        } else {
            // SAFETY: a NUL-terminated path owned by FSEvents for this call.
            let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
            RawChange::Path(PathBuf::from(OsStr::from_bytes(bytes)))
        };
        // Fails only while the watch is shutting down.
        let _ = sender.send(change);
    }
}

struct MacWatchHandle {
    stream: FSEventStreamRef,
    queue: DispatchRetained<DispatchQueue>,
    sender: *mut Sender<RawChange>,
    debouncer: Option<ChangeDebouncer>,
    started: bool,
}

// SAFETY: the raw stream and sender pointers are only touched by `finish`,
// which serialises with the callback through the stream's serial queue.
unsafe impl Send for MacWatchHandle {}

impl MacWatchHandle {
    fn finish(&mut self) {
        if self.stream.is_null() {
            return;
        }
        // SAFETY: `stream` is valid until released here; Stop/Invalidate
        // prevent new callbacks, and the empty sync block drains any callback
        // already queued before the sender is freed.
        unsafe {
            if self.started {
                FSEventStreamStop(self.stream);
            }
            FSEventStreamInvalidate(self.stream);
            self.queue.exec_sync(|| {});
            FSEventStreamRelease(self.stream);
            drop(Box::from_raw(self.sender));
        }
        self.stream = std::ptr::null_mut();
        // Every sender is gone now, so the debouncer thread ends (without a
        // final callback).
        if let Some(debouncer) = self.debouncer.take() {
            debouncer.shutdown();
        }
    }
}

impl WatchHandle for MacWatchHandle {
    fn stop(mut self: Box<Self>) {
        self.finish();
    }
}

impl Drop for MacWatchHandle {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::CString;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    fn deliver_native_paths(sender: &Sender<RawChange>, root: &Path, paths: &[&str]) {
        let paths: Vec<_> = paths
            .iter()
            .map(|path| CString::new(root.join(path).as_os_str().as_bytes()).unwrap())
            .collect();
        let mut pointers: Vec<_> = paths.iter().map(|path| path.as_ptr()).collect();
        let mut flags: Vec<FSEventStreamEventFlags> = vec![0; paths.len()];
        let mut ids: Vec<FSEventStreamEventId> = vec![0; paths.len()];
        // SAFETY: Each C string and array stays alive through the callback.
        // The callback reads the sender and does not dereference the stream.
        unsafe {
            on_events(
                std::ptr::null(),
                std::ptr::from_ref(sender).cast_mut().cast(),
                paths.len(),
                NonNull::from(pointers.as_mut_slice()).cast(),
                NonNull::from(flags.as_mut_slice()).cast(),
                NonNull::from(ids.as_mut_slice()).cast(),
            );
        }
    }

    #[test]
    fn reports_job_records_separately_from_new_jobs_and_ignores_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let canonical_root = root.canonicalize().unwrap();
        let (tx, rx) = mpsc::channel();
        let debouncer = ChangeDebouncer::spawn_with(
            LibraryChangeFilter::new(root),
            Duration::from_millis(20),
            Duration::from_millis(200),
            Box::new(move |paths| tx.send(paths).unwrap()),
        )
        .unwrap();
        let sender = debouncer.sender();
        let expect = |events: &[&str], paths: &[&str]| {
            deliver_native_paths(&sender, &canonical_root, events);
            let expected: BTreeSet<_> = paths.iter().map(|path| root.join(path)).collect();
            let mut pending = expected.clone();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !pending.is_empty() {
                let batch = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|err| panic!("waiting for {pending:?}: {err}"));
                for path in batch {
                    assert!(expected.contains(&path), "unexpected change {path:?}");
                    pending.remove(&path);
                }
            }
        };
        expect(
            &[".lock", ".queue/j-new/job.json", ".queue/j-new"],
            &[".queue", ".queue/j-new/job.json"],
        );
        expect(
            &[
                ".lock",
                ".queue/j-existing/.job.json.tmp",
                ".queue/j-existing/job.json",
            ],
            &[".queue/j-existing/job.json"],
        );
        expect(&["2026/11/meeting/meeting.json"], &["2026/11/meeting"]);
        drop(sender);
        debouncer.shutdown();
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    fn expect_changes<const N: usize>(
        phase: &str,
        prepare: impl FnOnce(&Path),
        change: impl Fn(&Path, usize) -> [PathBuf; N],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path().join("fixture");
        std::fs::create_dir(&fixture).unwrap();
        prepare(&fixture);
        // Pre-watch writes may still reach FSEvents after the stream starts.
        // Stage under a sibling path so they cannot satisfy a test assertion.
        let root = dir.path().join("library");
        std::fs::rename(fixture, &root).unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = MacLibraryWatcher
            .watch(&root, Box::new(move |paths| tx.send(paths).unwrap()))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(120);
        let mut retry_at = Instant::now();
        let mut attempt = 0;
        let mut expected = [(); N].map(|()| BTreeSet::new());
        let mut seen = [false; N];
        let observe = |batch: Vec<PathBuf>,
                       expected: &[BTreeSet<PathBuf>; N],
                       seen: &mut [bool; N]| {
            for path in batch {
                if path == root {
                    // A native rescan provides no evidence about a specific path.
                    continue;
                }
                let kind = expected.iter().position(|paths| paths.contains(&path));
                let kind = kind.unwrap_or_else(|| panic!("{phase}: unexpected change {path:?}"));
                seen[kind] = true;
            }
        };
        while !seen.iter().all(|seen| *seen) {
            let now = Instant::now();
            assert!(
                now < deadline,
                "{phase}: timed out after {attempt} writes, received {seen:?}, expected {expected:?}"
            );
            // A successful stream start does not acknowledge the first write.
            // Give fseventsd time to catch up under load before adding new
            // writes. Fresh paths let us retry a creation the stream missed.
            if now >= retry_at {
                for (paths, path) in expected.iter_mut().zip(change(&root, attempt)) {
                    paths.insert(path);
                }
                attempt += 1;
                retry_at = Instant::now() + Duration::from_secs(5);
            }
            let wait = deadline
                .min(retry_at)
                .saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(batch) => observe(batch, &expected, &mut seen),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(err) => panic!("{phase}: watcher disconnected: {err}"),
            }
        }
        handle.stop();
        for batch in rx.try_iter() {
            observe(batch, &expected, &mut seen);
        }
        change(&root, attempt);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    #[ignore = "requires live FSEvents delivery from macOS"]
    fn native_stream_reports_library_changes() {
        expect_changes(
            "new job",
            |root| std::fs::create_dir(root.join(".queue")).unwrap(),
            |root, attempt| {
                std::fs::write(root.join(".lock"), b"new").unwrap();
                let queue = root.join(".queue");
                let job = queue.join(format!("j-{attempt}"));
                std::fs::create_dir(&job).unwrap();
                let record = job.join("job.json");
                std::fs::write(&record, b"{}").unwrap();
                [queue, record]
            },
        );
        expect_changes(
            "job heartbeat",
            |root| {
                let job = root.join(".queue/j-existing");
                std::fs::create_dir_all(&job).unwrap();
                std::fs::write(job.join("job.json"), b"{}").unwrap();
                std::fs::write(root.join(".lock"), b"initial").unwrap();
            },
            |root, attempt| {
                std::fs::write(root.join(".lock"), attempt.to_string()).unwrap();
                let record = root.join(".queue/j-existing/job.json");
                let staged = record.with_file_name(format!(".job.json.tmp-{attempt}"));
                std::fs::write(&staged, format!(r#"{{"heartbeat":{attempt}}}"#)).unwrap();
                std::fs::rename(staged, &record).unwrap();
                [record]
            },
        );
        expect_changes(
            "meeting write",
            |root| std::fs::create_dir_all(root.join("2026/11")).unwrap(),
            |root, attempt| {
                let meeting = root.join(format!("2026/11/2026-11-14-1000-sync-{attempt}"));
                std::fs::create_dir(&meeting).unwrap();
                std::fs::write(meeting.join("meeting.json"), b"{}").unwrap();
                [meeting]
            },
        );
    }

    #[test]
    fn missing_root_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            MacLibraryWatcher
                .watch(&dir.path().join("missing"), Box::new(|_| {}))
                .is_err()
        );
    }
}
