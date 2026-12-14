use broscribe_platform::watch::{ChangeDebouncer, LibraryChangeFilter, RawChange};
use broscribe_platform::{ChangeCallback, LibraryWatcher, Result, WatchHandle};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;

#[derive(Default)]
pub struct LinuxLibraryWatcher;
struct LinuxWatchHandle {
    watcher: Option<RecommendedWatcher>,
    debouncer: Option<ChangeDebouncer>,
}
impl LinuxWatchHandle {
    fn shutdown(&mut self) {
        self.watcher.take();
        if let Some(debouncer) = self.debouncer.take() {
            debouncer.shutdown();
        }
    }
}
impl Drop for LinuxWatchHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
impl WatchHandle for LinuxWatchHandle {
    fn stop(mut self: Box<Self>) {
        self.shutdown();
    }
}
impl LibraryWatcher for LinuxLibraryWatcher {
    fn watch(&self, root: &Path, on_change: ChangeCallback) -> Result<Box<dyn WatchHandle>> {
        let debouncer = ChangeDebouncer::spawn(LibraryChangeFilter::new(root), on_change)?;
        let sender = debouncer.sender();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
                Ok(event) if event.need_rescan() => {
                    let _ = sender.send(RawChange::Rescan);
                }
                Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => {}
                Ok(event) => {
                    for path in event.paths {
                        let _ = sender.send(RawChange::Path(path));
                    }
                }
                Err(_) => {
                    let _ = sender.send(RawChange::Rescan);
                }
            })
            .map_err(|e| crate::platform_error("creating inotify library watch", e))?;
        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(|e| crate::platform_error("watching library", e))?;
        Ok(Box::new(LinuxWatchHandle {
            watcher: Some(watcher),
            debouncer: Some(debouncer),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn reads_of_watched_config_and_models_emit_no_callbacks_while_writes_do() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config_path = root.join("config.toml");
        let verified_dir = root.join("models").join("parakeet-tdt-0.6b-v3");
        let verified_path = verified_dir.join(".verified");
        std::fs::create_dir_all(&verified_dir).unwrap();
        std::fs::write(&config_path, "revision = 1\n").unwrap();
        std::fs::write(&verified_path, "{\"schema_version\":1}").unwrap();

        let (tx, rx) = mpsc::channel();
        let watcher = LinuxLibraryWatcher;
        let handle = watcher
            .watch(
                root,
                Box::new(move |paths| {
                    let _ = tx.send(paths);
                }),
            )
            .unwrap();

        // Repeated reads (open/close) must not trigger a self-sustaining reload loop.
        for _ in 0..5 {
            let _ = std::fs::read_to_string(&config_path).unwrap();
            let _ = std::fs::read_to_string(&verified_path).unwrap();
        }
        assert!(
            rx.recv_timeout(Duration::from_millis(900)).is_err(),
            "reading watched files must not emit change callbacks"
        );

        // A real write must emit a bounded callback.
        std::fs::write(&config_path, "revision = 2\n").unwrap();
        let batch = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("writing config.toml must emit a change callback");
        assert!(
            batch.iter().any(|p| p.ends_with("config.toml")),
            "{batch:?}"
        );

        handle.stop();
    }
}
