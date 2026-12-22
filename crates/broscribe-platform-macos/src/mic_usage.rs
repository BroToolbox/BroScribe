//! Which processes hold a microphone: Core Audio process objects
//! (`kAudioHardwarePropertyProcessObjectList`, macOS 14.2+), filtered by
//! `kAudioProcessPropertyIsRunningInput`, with each helper mapped to the
//! process responsible for it.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use broscribe_platform::{Error, MicUsageMonitor, MicUser, Result};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_core_audio::{
    AudioObjectID, AudioObjectPropertyAddress, kAudioHardwarePropertyProcessObjectList,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioProcessPropertyBundleID,
    kAudioProcessPropertyIsRunningInput, kAudioProcessPropertyPID,
};

use crate::devices::{self, HalListeners};

/// Safety interval for full re-scans even when Core Audio HAL listeners report
/// no process-list or per-process input-state changes, guarding against
/// virtual/Bluetooth/aggregate audio drivers that miss or delay
/// `kAudioProcessPropertyIsRunningInput` callbacks (*verify* across built-in,
/// USB, AirPods, and aggregate devices on macOS 14.2+/15).
const IDLE_SAFETY_POLL: Duration = Duration::from_secs(5);

/// Monotonic generation bumped by Core Audio HAL listeners whenever the audio
/// process list or any observed process's `kAudioProcessPropertyIsRunningInput`
/// changes.
static MIC_USAGE_GENERATION: AtomicU64 = AtomicU64::new(1);

unsafe extern "C-unwind" fn mic_usage_property_changed(
    _object: AudioObjectID,
    _number_addresses: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    _client_data: *mut c_void,
) -> i32 {
    MIC_USAGE_GENERATION.fetch_add(1, Ordering::Release);
    0
}

struct UsageListeners {
    hal: HalListeners,
    processes: Vec<AudioObjectID>,
}

impl UsageListeners {
    fn install(processes: Vec<AudioObjectID>) -> Option<Self> {
        let system = kAudioObjectSystemObject as AudioObjectID;
        // Listen to the process list itself (catches new or exiting audio
        // processes) and to `kAudioProcessPropertyIsRunningInput` on every
        // currently listed process object (catches existing audio processes
        // opening the mic even while output audio is active on a duplex device).
        let targets = std::iter::once((system, kAudioHardwarePropertyProcessObjectList)).chain(
            processes
                .iter()
                .map(|&proc_obj| (proc_obj, kAudioProcessPropertyIsRunningInput)),
        );
        let hal = HalListeners::install(Some(mic_usage_property_changed), targets).ok()?;
        Some(Self { hal, processes })
    }

    fn matches(&self, processes: &[AudioObjectID]) -> bool {
        self.processes == processes
    }
}

#[derive(Default)]
struct IdleState {
    listeners: Option<UsageListeners>,
    /// Set only after a real scan succeeded with zero active mic users while
    /// listeners covering the exact `ProcessObjectList` and every process's
    /// `IsRunningInput` were already installed before the scan began.
    idle_at: Option<(u64, Instant)>,
}

pub struct MacMicUsageMonitor {
    idle: Mutex<IdleState>,
}

impl Default for MacMicUsageMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacMicUsageMonitor {
    pub fn new() -> Self {
        Self {
            idle: Mutex::new(IdleState::default()),
        }
    }

    fn is_idle_hit(guard: &IdleState, now: Instant) -> bool {
        guard.listeners.is_some()
            && guard.idle_at.is_some_and(|(idle_gen, checked_at)| {
                idle_gen == MIC_USAGE_GENERATION.load(Ordering::Acquire)
                    && now.saturating_duration_since(checked_at) < IDLE_SAFETY_POLL
            })
    }
}

impl MicUsageMonitor for MacMicUsageMonitor {
    fn try_mic_users_nonblocking(&self) -> Option<Result<Vec<MicUser>>> {
        let now = Instant::now();
        // Never block the caller (e.g. a single-threaded async reactor) if a
        // full scan is currently updating `self.idle`.
        let guard = self.idle.try_lock().ok()?;
        Self::is_idle_hit(&guard, now).then(|| Ok(Vec::new()))
    }

    fn mic_users(&self) -> Result<Vec<MicUser>> {
        let now = Instant::now();
        let prior_token = {
            let guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if Self::is_idle_hit(&guard, now) {
                return Ok(Vec::new());
            }
            guard.listeners.as_ref().map(|l| l.hal.token())
        };
        let gen_before = MIC_USAGE_GENERATION.load(Ordering::Acquire);

        let system = kAudioObjectSystemObject as AudioObjectID;
        let global = kAudioObjectPropertyScopeGlobal;
        let mut objects: Vec<AudioObjectID> =
            devices::array(system, kAudioHardwarePropertyProcessObjectList, global).map_err(
                |status| {
                    let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
                    guard.idle_at = None;
                    Error::Unsupported(format!(
                        "Core Audio process list (needs macOS 14.2+): OSStatus {status}"
                    ))
                },
            )?;
        let mut users = Vec::new();
        let mut any_running_input = false;
        let mut any_running_read_failed = false;
        autoreleasepool(|_| {
            for &object in &objects {
                // A process that exits between the list and this read just drops out,
                // but we refuse to cache idle on an incomplete read.
                let Ok(running) =
                    devices::value::<u32>(object, kAudioProcessPropertyIsRunningInput, global)
                else {
                    any_running_read_failed = true;
                    continue;
                };
                if running == 0 {
                    continue;
                }
                // Record active input immediately, before PID/bundle reads that
                // might fail transiently, so a running input can never produce
                // a false idle cache entry.
                any_running_input = true;
                let Ok(pid) =
                    devices::value::<libc::pid_t>(object, kAudioProcessPropertyPID, global)
                else {
                    continue;
                };
                let Ok(pid) = u32::try_from(pid) else {
                    continue;
                };
                let bundle_id = devices::string(object, kAudioProcessPropertyBundleID, global)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .or_else(|| bundle_id_for_pid(pid));
                let responsible_pid = responsible_pid(pid).filter(|&r| r != pid);
                let responsible_bundle_id = responsible_pid.and_then(bundle_id_for_pid);
                users.push(MicUser {
                    pid,
                    bundle_id,
                    responsible_pid,
                    responsible_bundle_id,
                });
            }
        });

        let mut old_listeners = None;
        if users.is_empty() && !any_running_input && !any_running_read_failed {
            objects.sort_unstable();
            let listeners_already_current = {
                let guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
                prior_token.is_some_and(|token| {
                    guard
                        .listeners
                        .as_ref()
                        .is_some_and(|l| l.hal.token() == token && l.matches(&objects))
                })
            };
            // Install/uninstall HAL listeners outside `self.idle` so nonblocking
            // callers never contend with Core Audio Mach IPC.
            let installed = if !listeners_already_current {
                UsageListeners::install(objects)
            } else {
                None
            };
            let gen_after = MIC_USAGE_GENERATION.load(Ordering::Acquire);
            let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if !listeners_already_current {
                old_listeners = std::mem::replace(&mut guard.listeners, installed);
            }
            if should_cache_idle(
                users.is_empty(),
                any_running_input,
                any_running_read_failed,
                listeners_already_current,
                gen_before,
                gen_after,
            ) {
                guard.idle_at = Some((gen_after, now));
            } else {
                guard.idle_at = None;
            }
        } else {
            let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            guard.idle_at = None;
        }
        drop(old_listeners);
        Ok(users)
    }
}

/// Only enter the idle cache when every process reported `IsRunningInput == 0`
/// (no active input, even if PID lookup failed; no failed running-state reads),
/// listeners covering this exact process set were already active before
/// `gen_before`, and no HAL callback fired during the scan.
fn should_cache_idle(
    users_empty: bool,
    any_running_input: bool,
    any_running_read_failed: bool,
    listeners_already_current: bool,
    gen_before: u64,
    gen_after: u64,
) -> bool {
    users_empty
        && !any_running_input
        && !any_running_read_failed
        && listeners_already_current
        && gen_after == gen_before
}

/// The bundle id of a running process registered with Launch Services.
pub(crate) fn bundle_id_for_pid(pid: u32) -> Option<String> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    let id = (*app.bundleIdentifier()?).to_string();
    (!id.is_empty()).then_some(id)
}

type ResponsibleFn = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

/// `responsibility_get_pid_responsible_for_pid` from libSystem, looked up at
/// run time (not in the public headers); `None` where it does not exist.
static RESPONSIBLE_FN: LazyLock<Option<ResponsibleFn>> = LazyLock::new(|| {
    // SAFETY: `dlsym` with `RTLD_DEFAULT` and a NUL-terminated name.
    let sym = unsafe {
        libc::dlsym(
            libc::RTLD_DEFAULT,
            c"responsibility_get_pid_responsible_for_pid".as_ptr(),
        )
    };
    if sym.is_null() {
        return None;
    }
    // SAFETY: the symbol has this C signature (pid in, pid out).
    Some(unsafe { std::mem::transmute::<*mut c_void, ResponsibleFn>(sym) })
});

/// The process responsible for `pid` (the app behind a helper or XPC
/// service); falls back to the parent process, ignoring `launchd`.
pub(crate) fn responsible_pid(pid: u32) -> Option<u32> {
    let raw = libc::pid_t::try_from(pid).ok()?;
    if let Some(f) = *RESPONSIBLE_FN {
        // SAFETY: plain C call on an integer.
        let r = unsafe { f(raw) };
        if r > 1 {
            return u32::try_from(r).ok();
        }
    }
    parent_pid(raw).filter(|&p| p > 1)
}

fn parent_pid(pid: libc::pid_t) -> Option<u32> {
    // SAFETY: an all-zero `proc_bsdinfo` is a valid out-parameter.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is writable and `size` is its size.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    (n == size).then_some(info.pbi_ppid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responsible_and_parent_lookups_run() {
        // The responsible answer depends on how tests are launched; only the
        // lookups themselves are checked.
        let _ = responsible_pid(std::process::id());
        let own = libc::pid_t::try_from(std::process::id()).unwrap();
        assert!(parent_pid(own).is_some());
    }

    #[test]
    fn running_input_with_failed_pid_lookup_cannot_cache_idle() {
        // `users_empty == true` because PID read/conversion failed, yet
        // `any_running_input == true` because `IsRunningInput != 0` was seen.
        assert!(!should_cache_idle(true, true, false, true, 7, 7));
        assert!(!should_cache_idle(true, false, true, true, 7, 7));
        assert!(!should_cache_idle(true, false, false, false, 7, 7));
        assert!(!should_cache_idle(true, false, false, true, 7, 8));
        assert!(should_cache_idle(true, false, false, true, 7, 7));
    }

    /// Prints counts only (no process names), per the privacy rules.
    #[test]
    #[ignore = "enumerates this Mac's audio processes"]
    fn real_mic_users_enumerate() {
        let users = MacMicUsageMonitor::new().mic_users().expect("process list");
        let with_bundle = users.iter().filter(|u| u.bundle_id.is_some()).count();
        let with_parent = users.iter().filter(|u| u.responsible_pid.is_some()).count();
        println!(
            "mic users: {}, with bundle id: {with_bundle}, with responsible app: {with_parent}",
            users.len()
        );
    }
}
