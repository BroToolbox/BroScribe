//! Pure-Rust rules for Linux audio capture and PipeWire proxy teardown.

use std::collections::{HashMap, HashSet};

/// PipeWire's core proxy id (`PW_ID_CORE`).
pub(crate) const CORE_ID: u32 = 0;

/// Records a PipeWire `core::error` unless it is `-ENOENT` or `-ESTALE`
/// (`gone`) on a proxy that is neither the core nor an already-bound graph
/// proxy: a pending `registry.bind` for a vanished global, or a dying-target
/// `Monitor` stream (whose own listener and `reaped_monitors` decide fate).
/// Core errors, bound-proxy errors (recorded output or mute target), and all
/// other error codes still end the connection or segment.
pub(crate) fn note_core_error(
    slot: &mut Option<String>,
    bound_proxies: &HashSet<u32>,
    id: u32,
    code: i32,
    message: &str,
    gone: [i32; 2],
) {
    let harmless = id != CORE_ID && !bound_proxies.contains(&id) && gone.contains(&code);
    if !harmless && slot.is_none() {
        *slot = Some(message.to_owned());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MicErrorKind {
    Xrun,
    DeviceChanged,
    Other,
}

/// Only a single missed graph cycle (`Xrun`) is recoverable; `DeviceChanged`
/// and all other microphone stream errors still end the segment.
pub(crate) fn mic_error_is_fatal(kind: MicErrorKind) -> bool {
    kind != MicErrorKind::Xrun
}

/// Delays dropping a `Graph` proxy after `global_remove` until `proxy.removed`
/// fires, so dropping an unbound proxy never sends `core.destroy` (which triggers
/// a fatal `-ENOENT` on `PW_ID_CORE`). Ready proxies drain outside `removed` so
/// a `ProxyListener` never drops itself while running.
pub(crate) struct ProxyRetirements<T> {
    next: u64,
    removed: HashSet<u64>,
    parked: HashMap<u64, T>,
    ready: Vec<T>,
}

impl<T> Default for ProxyRetirements<T> {
    fn default() -> Self {
        Self {
            next: 0,
            removed: HashSet::new(),
            parked: HashMap::new(),
            ready: Vec::new(),
        }
    }
}

impl<T> ProxyRetirements<T> {
    pub(crate) fn allocate(&mut self) -> u64 {
        let token = self.next;
        self.next += 1;
        token
    }

    pub(crate) fn retire(&mut self, token: u64, binding: T) -> Option<T> {
        if self.removed.remove(&token) {
            Some(binding)
        } else {
            self.parked.insert(token, binding);
            None
        }
    }

    pub(crate) fn on_removed(&mut self, token: u64) {
        if let Some(binding) = self.parked.remove(&token) {
            self.ready.push(binding);
        } else {
            self.removed.insert(token);
        }
    }

    pub(crate) fn take_ready(&mut self) -> Vec<T> {
        std::mem::take(&mut self.ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    const GONE: [i32; 2] = [-2, -116]; // -ENOENT, -ESTALE on Linux
    const ENOSPC: i32 = 28;
    const EPERM: i32 = 1;

    #[test]
    fn vanished_non_core_object_errors_are_ignored_while_core_bound_and_other_codes_fail() {
        let mut bound = HashSet::new();
        let mut error = None;
        note_core_error(&mut error, &bound, 9, GONE[0], "no global 40", GONE);
        note_core_error(&mut error, &bound, 10, GONE[1], "stale global 41", GONE);
        assert_eq!(error.as_deref(), None);

        // Identical codes on an already-bound graph proxy are fatal.
        bound.insert(9);
        for code in GONE {
            let mut bound_error = None;
            note_core_error(&mut bound_error, &bound, 9, code, "bound sink failed", GONE);
            assert_eq!(bound_error.as_deref(), Some("bound sink failed"));
        }

        // Errors on the core itself still count, even with ENOENT/ESTALE.
        for code in [GONE[0], GONE[1], -EPERM] {
            let mut core_error = None;
            note_core_error(&mut core_error, &bound, CORE_ID, code, "core failed", GONE);
            assert_eq!(core_error.as_deref(), Some("core failed"));
        }

        // Any other code on an unbound proxy counts, including boundary values.
        for code in [-ENOSPC, -EPERM, 0, -GONE[0], i32::MIN] {
            let mut other = None;
            note_core_error(&mut other, &bound, 2, code, "other failure", GONE);
            assert_eq!(other.as_deref(), Some("other failure"));
        }

        // Keep the first fatal error if more arrive before the loop drains.
        note_core_error(&mut error, &bound, 2, -ENOSPC, "first fatal", GONE);
        note_core_error(&mut error, &bound, CORE_ID, -EPERM, "second fatal", GONE);
        assert_eq!(error.as_deref(), Some("first fatal"));
    }

    #[test]
    fn mic_xrun_is_not_fatal_while_device_change_and_other_errors_are() {
        assert!(!mic_error_is_fatal(MicErrorKind::Xrun));
        assert!(mic_error_is_fatal(MicErrorKind::DeviceChanged));
        assert!(mic_error_is_fatal(MicErrorKind::Other));
    }

    #[test]
    fn proxy_retirement_waits_for_removed_before_dropping_unbound_proxies() {
        struct Tracked(Rc<Cell<usize>>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut retirements = ProxyRetirements::default();

        // Normal teardown: `removed` arrives before `global_remove` -> drop immediately.
        let normal = retirements.allocate();
        retirements.on_removed(normal);
        let immediate = retirements.retire(normal, Tracked(drops.clone()));
        assert!(immediate.is_some());
        drop(immediate);
        assert_eq!(drops.get(), 1);
        assert!(retirements.take_ready().is_empty());

        // Bind race: `global_remove` arrives before `removed` -> park, then drop on drain.
        let raced = retirements.allocate();
        assert!(retirements.retire(raced, Tracked(drops.clone())).is_none());
        assert_eq!(drops.get(), 1);
        retirements.on_removed(raced);
        assert_eq!(drops.get(), 1);
        let ready = retirements.take_ready();
        assert_eq!(ready.len(), 1);
        drop(ready);
        assert_eq!(drops.get(), 2);

        // Graph teardown drops both still-parked and ready bindings.
        let parked = retirements.allocate();
        let drained = retirements.allocate();
        assert!(retirements.retire(parked, Tracked(drops.clone())).is_none());
        assert!(
            retirements
                .retire(drained, Tracked(drops.clone()))
                .is_none()
        );
        retirements.on_removed(drained);
        drop(retirements);
        assert_eq!(drops.get(), 4);
    }
}
