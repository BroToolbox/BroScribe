//! Unix process-tree containment through process groups (Windows uses the
//! platform crate's Job Object control directly).

use std::process::{Child, Command};

use broscribe_platform::{Error, ProcessTreeControl, ProcessTreeHandle, Result};
use broscribe_platform_unix::process_group;

pub(crate) struct GroupTreeControl;

impl ProcessTreeControl for GroupTreeControl {
    fn prepare(&self, command: &mut Command) -> Result<()> {
        process_group::prepare_group(command);
        Ok(())
    }

    fn attach(&self, child: &Child) -> Result<Box<dyn ProcessTreeHandle>> {
        Ok(Box::new(GroupTree { leader: child.id() }))
    }
}

struct GroupTree {
    leader: u32,
}

impl ProcessTreeHandle for GroupTree {
    fn leader_exited(&mut self, _child: &mut Child) -> Result<bool> {
        process_group::leader_exited(self.leader)
            .map_err(|e| Error::io("checking a contained child process", e))
    }

    fn kill_tree(&mut self, _child: &mut Child) -> Result<()> {
        process_group::kill_group(self.leader)
            .map_err(|e| Error::io("stopping a contained process group", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::{TreeExit, wait_tree};
    use std::io::Read as _;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// Ensures the process group is torn down and `child` is reaped if the test
    /// unwinds before `wait_tree` runs; once `wait_tree` reaps `child`, the
    /// guard disarms so no numeric PID is ever signaled after reaping.
    struct TreeCleanup<'a> {
        tree: Option<&'a mut dyn ProcessTreeHandle>,
        child: Option<&'a mut Child>,
    }

    impl Drop for TreeCleanup<'_> {
        fn drop(&mut self) {
            if let (Some(tree), Some(child)) = (self.tree.take(), self.child.take()) {
                let _ = tree.kill_tree(child);
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn descendants_end_with_the_tree_on_exit_timeout_and_cancel() {
        for (case, leader_waits, cancel) in [
            ("exit", false, false),
            ("timeout", true, false),
            ("cancel", true, true),
        ] {
            let (mut alive_rx, alive_tx) = std::io::pipe().unwrap();
            // The grandchild inherits stdout (the pipe write-end) and blocks
            // until its process group is killed. Printing 'R' after spawning
            // the background sleep signals readiness; the OS closes all FDs of
            // the grandchild before it enters zombie state, so EOF on `alive_rx`
            // is immediate even when PID 1 does not reap orphans.
            let script = format!(
                "sleep 30 & printf 'R\\n' && {}",
                if leader_waits { "sleep 30" } else { "exit 0" }
            );
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::from(alive_tx))
                .stderr(Stdio::null());
            let control = GroupTreeControl;
            control.prepare(&mut command).unwrap();
            let mut child = command.spawn().unwrap();
            // Drop `command` so the parent closes its copy of the pipe write-end.
            drop(command);
            let mut tree = control.attach(&child).unwrap();

            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (eof_tx, eof_rx) = std::sync::mpsc::channel();
            let watcher = std::thread::spawn(move || -> std::io::Result<()> {
                let mut byte = [0u8; 1];
                let ready = alive_rx.read_exact(&mut byte).map(|()| byte[0]);
                let ready_ok = ready.is_ok();
                let _ = ready_tx.send(ready);
                if !ready_ok {
                    return Ok(());
                }
                let mut sink = [0u8; 64];
                loop {
                    match alive_rx.read(&mut sink) {
                        Ok(0) => {
                            let _ = eof_tx.send(());
                            return Ok(());
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
            });

            {
                let mut guard = TreeCleanup {
                    tree: Some(tree.as_mut()),
                    child: Some(&mut child),
                };
                let ready = ready_rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap_or_else(|_| panic!("{case}: grandchild never signaled ready"))
                    .unwrap_or_else(|e| panic!("{case}: reading ready byte failed: {e}"));
                assert_eq!(ready, b'R', "{case}: unexpected readiness marker");
                assert!(
                    matches!(eof_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
                    "{case}: grandchild closed its pipe before tree teardown"
                );
                // `wait_tree` kills the process group and reaps `child`.
                let (tree_ref, child_ref) =
                    (guard.tree.take().unwrap(), guard.child.take().unwrap());
                let flag = std::sync::atomic::AtomicBool::new(cancel);
                let deadline = Instant::now()
                    + Duration::from_millis(if case == "timeout" { 100 } else { 5_000 });
                let exit = wait_tree(tree_ref, child_ref, Some(deadline), Some(&flag)).unwrap();
                match case {
                    "exit" => assert!(
                        matches!(exit, TreeExit::Exited(s) if s.success()),
                        "{exit:?}"
                    ),
                    "timeout" => assert_eq!(exit, TreeExit::TimedOut),
                    _ => assert_eq!(exit, TreeExit::Cancelled),
                }
            }

            match eof_rx.recv_timeout(Duration::from_secs(10)) {
                Ok(()) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    panic!("{case}: a descendant outlived its tree");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    watcher
                        .join()
                        .unwrap()
                        .unwrap_or_else(|e| panic!("{case}: reading alive pipe failed: {e}"));
                    panic!("{case}: watcher exited without signaling EOF");
                }
            }
            watcher
                .join()
                .unwrap()
                .unwrap_or_else(|e| panic!("{case}: reading alive pipe failed: {e}"));
        }
    }
}
