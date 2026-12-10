//! Process-tree containment through Job Objects: the child starts suspended,
//! joins a kill-on-close job before running any code, and every process it
//! starts inherits the job.
use crate::native::OwnedHandle;
use broscribe_platform::{Error, ProcessTreeControl, ProcessTreeHandle, Result};
use std::{
    os::windows::{io::AsRawHandle, process::CommandExt},
    process::{Child, Command},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread,
                THREAD_SUSPEND_RESUME, WaitForSingleObject,
            },
        },
    },
    core::PCWSTR,
};

/// Exit code of processes ended by [`ProcessTreeHandle::kill_tree`].
const KILLED: u32 = 1;

pub struct WinProcessTreeControl;

impl ProcessTreeControl for WinProcessTreeControl {
    /// Sets the creation flags to `CREATE_SUSPENDED | CREATE_NO_WINDOW`;
    /// callers must not change creation flags afterwards.
    fn prepare(&self, command: &mut Command) -> Result<()> {
        command.creation_flags(CREATE_SUSPENDED.0 | CREATE_NO_WINDOW.0);
        Ok(())
    }

    fn attach(&self, child: &Child) -> Result<Box<dyn ProcessTreeHandle>> {
        let job = create_job()?;
        let process = HANDLE(child.as_raw_handle());
        unsafe { AssignProcessToJobObject(job.0, process) }
            .map_err(|e| crate::error("assigning a child to its job", e))?;
        if let Err(error) = resume(child.id()) {
            let _ = unsafe { TerminateJobObject(job.0, KILLED) };
            return Err(error);
        }
        Ok(Box::new(JobTree { job }))
    }
}

fn create_job() -> Result<OwnedHandle> {
    let job = OwnedHandle(
        unsafe { CreateJobObjectW(None, PCWSTR::null()) }
            .map_err(|e| crate::error("creating a process job", e))?,
    );
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|e| crate::error("configuring a process job", e))?;
    Ok(job)
}

/// Resumes the suspended primary thread of process `pid`.
fn resume(pid: u32) -> Result<()> {
    let snapshot = OwnedHandle(
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }
            .map_err(|e| crate::error("listing child threads", e))?,
    );
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut resumed = 0;
    let mut next = unsafe { Thread32First(snapshot.0, &mut entry) };
    while next.is_ok() {
        if entry.th32OwnerProcessID == pid {
            let thread = OwnedHandle(
                unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID) }
                    .map_err(|e| crate::error("opening a child thread", e))?,
            );
            if unsafe { ResumeThread(thread.0) } == u32::MAX {
                return Err(crate::error(
                    "resuming a child thread",
                    std::io::Error::last_os_error(),
                ));
            }
            resumed += 1;
        }
        next = unsafe { Thread32Next(snapshot.0, &mut entry) };
    }
    if resumed == 0 {
        return Err(Error::Internal(
            "the suspended child process has no thread to resume".into(),
        ));
    }
    Ok(())
}

/// Closing the job (drop) kills whatever is left of the tree.
struct JobTree {
    job: OwnedHandle,
}

impl ProcessTreeHandle for JobTree {
    fn leader_exited(&mut self, child: &mut Child) -> Result<bool> {
        match unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(crate::error(
                "checking a child process",
                std::io::Error::last_os_error(),
            )),
        }
    }

    fn kill_tree(&mut self, _child: &mut Child) -> Result<()> {
        unsafe { TerminateJobObject(self.job.0, KILLED) }
            .map_err(|e| crate::error("terminating a process job", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::{TreeExit, wait_tree};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const JOB_PID_FILE_ENV: &str = "BROSCRIBE_TEST_JOB_PID_FILE";
    const JOB_DETACHED_ENV: &str = "BROSCRIBE_TEST_JOB_DETACHED";
    const JOB_GRANDCHILD_ENV: &str = "BROSCRIBE_TEST_JOB_GRANDCHILD";
    const JOB_READY_FILE_ENV: &str = "BROSCRIBE_TEST_JOB_READY_FILE";

    #[test]
    #[ignore = "helper process for job tests"]
    fn job_grandchild_helper() {
        if std::env::var_os(JOB_GRANDCHILD_ENV).is_none() {
            return;
        }
        if let Some(ready_file) = std::env::var_os(JOB_READY_FILE_ENV) {
            let ready_path = std::path::PathBuf::from(ready_file);
            let tmp_file = ready_path.with_extension("ready.tmp");
            std::fs::write(&tmp_file, b"ready").unwrap();
            std::fs::rename(&tmp_file, &ready_path).unwrap();
        }
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    #[ignore = "helper process for job tests"]
    // Intentionally leaves `grandchild` running when `detached == true` so the
    // parent test verifies the Job Object kills surviving descendants on exit.
    #[allow(clippy::zombie_processes)]
    fn job_leader_helper() {
        let Some(pid_file) = std::env::var_os(JOB_PID_FILE_ENV).map(std::path::PathBuf::from)
        else {
            return;
        };
        let detached = std::env::var_os(JOB_DETACHED_ENV).is_some_and(|v| v == "1");
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "job::tests::job_grandchild_helper", "--ignored"])
            .env(JOB_GRANDCHILD_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ready_file) = std::env::var_os(JOB_READY_FILE_ENV) {
            cmd.env(JOB_READY_FILE_ENV, ready_file);
        }
        let grandchild = cmd.spawn().unwrap();
        let tmp_file = pid_file.with_extension("pid.tmp");
        std::fs::write(&tmp_file, grandchild.id().to_string()).unwrap();
        std::fs::rename(&tmp_file, &pid_file).unwrap();
        if !detached {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn the_job_kills_descendants_on_timeout_and_after_normal_exit() {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

        let tmp = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        for detached in [false, true] {
            let pid_file = tmp.path().join(format!("grandchild-{detached}.pid"));
            let ready_file = tmp.path().join(format!("grandchild-{detached}.ready"));
            let mut command = Command::new(&exe);
            command
                .args(["--exact", "job::tests::job_leader_helper", "--ignored"])
                .env(JOB_PID_FILE_ENV, &pid_file)
                .env(JOB_READY_FILE_ENV, &ready_file)
                .env(JOB_DETACHED_ENV, if detached { "1" } else { "0" })
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let control = WinProcessTreeControl;
            control.prepare(&mut command).unwrap();
            let mut child = command.spawn().unwrap();
            let mut tree = control.attach(&child).unwrap();

            let until = Instant::now() + Duration::from_secs(10);
            while !pid_file.exists() || !ready_file.exists() {
                assert!(
                    Instant::now() < until,
                    "grandchild pid/ready files did not appear (detached={detached})"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // Open a SYNCHRONIZE handle before killing or dropping the job so
            // Windows cannot recycle `grandchild_pid` before we observe exit.
            let grandchild = OwnedHandle(
                unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, grandchild_pid) }
                    .expect("open grandchild process before ending job"),
            );
            assert_eq!(
                unsafe { WaitForSingleObject(grandchild.0, 0) },
                WAIT_TIMEOUT,
                "grandchild already exited before job teardown"
            );

            let deadline =
                Instant::now() + Duration::from_millis(if detached { 5_000 } else { 150 });
            let exit = wait_tree(tree.as_mut(), &mut child, Some(deadline), None).unwrap();
            if detached {
                assert!(
                    matches!(exit, TreeExit::Exited(status) if status.success()),
                    "{exit:?}"
                );
            } else {
                assert_eq!(exit, TreeExit::TimedOut);
            }
            drop(tree);
            assert_eq!(
                unsafe { WaitForSingleObject(grandchild.0, 5_000) },
                WAIT_OBJECT_0,
                "a descendant outlived its job"
            );
        }
    }
}
