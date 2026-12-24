//! Pure-Rust rules for Linux audio capture and PipeWire proxy teardown.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

/// PipeWire's core proxy id (`PW_ID_CORE`).
pub(crate) const CORE_ID: u32 = 0;

/// Only `Audio/Sink` proxies are tracked as bound: their `-ENOENT`/`-ESTALE`
/// errors stay fatal, while `Monitor` nodes (`Stream/Input/Audio`) stay
/// non-fatal so `Monitor`'s listener and `reaped_monitors` decide fate.
pub(crate) fn is_bound_sink_class(media_class: Option<&str>) -> bool {
    media_class == Some("Audio/Sink")
}

/// Ignores `-ENOENT`/`-ESTALE` (`gone`) on non-core, non-sink proxies (pending
/// vanished binds and dying-target monitors); records the first fatal error.
pub(crate) fn note_core_error(
    slot: &mut Option<String>,
    bound_sinks: &HashSet<u32>,
    id: u32,
    code: i32,
    message: &str,
    gone: [i32; 2],
) {
    let harmless = id != CORE_ID && !bound_sinks.contains(&id) && gone.contains(&code);
    if !harmless && slot.is_none() {
        *slot = Some(message.to_owned());
    }
}

/// Only a missed graph cycle (`Xrun`) is recoverable on the mic stream.
pub(crate) fn mic_error_is_fatal(is_xrun: bool) -> bool {
    !is_xrun
}

/// Parks retired `Graph` proxies until `proxy.removed` sets their flag, so
/// dropping an unbound proxy never sends `core.destroy` (`-ENOENT` on core).
pub(crate) struct RetiredProxies<T>(Vec<(Rc<Cell<bool>>, T)>);

impl<T> Default for RetiredProxies<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> RetiredProxies<T> {
    pub(crate) fn retire(&mut self, removed: Rc<Cell<bool>>, binding: T) -> Option<T> {
        if removed.get() {
            Some(binding)
        } else {
            self.0.push((removed, binding));
            None
        }
    }

    pub(crate) fn take_ready(&mut self) -> Vec<T> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i].0.get() {
                ready.push(self.0.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GONE: [i32; 2] = [-2, -116]; // -ENOENT, -ESTALE on Linux
    const ENOSPC: i32 = 28;
    const EPERM: i32 = 1;

    #[test]
    fn vanished_non_sink_errors_and_dying_monitors_are_ignored_while_core_sink_and_other_codes_fail()
     {
        assert!(is_bound_sink_class(Some("Audio/Sink")));
        assert!(!is_bound_sink_class(Some("Stream/Input/Audio")));
        assert!(!is_bound_sink_class(Some("Stream/Output/Audio")));
        assert!(!is_bound_sink_class(None));

        let mut bound_sinks = HashSet::new();
        if is_bound_sink_class(Some("Audio/Sink")) {
            bound_sinks.insert(9);
        }
        if is_bound_sink_class(Some("Stream/Input/Audio")) {
            bound_sinks.insert(16);
        }

        // Pending bind race plus both WirePlumber `-ENOENT` deliveries on a
        // dying-target monitor (stream proxy 15 and Graph's monitor proxy 16).
        let mut error = None;
        note_core_error(&mut error, &bound_sinks, 10, GONE[0], "no global 40", GONE);
        note_core_error(
            &mut error,
            &bound_sinks,
            11,
            GONE[1],
            "stale global 41",
            GONE,
        );
        note_core_error(
            &mut error,
            &bound_sinks,
            15,
            GONE[0],
            "target not found",
            GONE,
        );
        note_core_error(
            &mut error,
            &bound_sinks,
            16,
            GONE[0],
            "target not found",
            GONE,
        );
        assert_eq!(error.as_deref(), None);

        // Identical codes on an unrelated bound `Audio/Sink` proxy are fatal.
        for code in GONE {
            let mut sink_error = None;
            note_core_error(
                &mut sink_error,
                &bound_sinks,
                9,
                code,
                "bound sink failed",
                GONE,
            );
            assert_eq!(sink_error.as_deref(), Some("bound sink failed"));
        }

        // Errors on the core itself still count, even with ENOENT/ESTALE.
        for code in [GONE[0], GONE[1], -EPERM] {
            let mut core_error = None;
            note_core_error(
                &mut core_error,
                &bound_sinks,
                CORE_ID,
                code,
                "core failed",
                GONE,
            );
            assert_eq!(core_error.as_deref(), Some("core failed"));
        }

        // Any other code on a non-sink proxy counts, including boundary values.
        for code in [-ENOSPC, -EPERM, 0, -GONE[0], i32::MIN] {
            let mut other = None;
            note_core_error(&mut other, &bound_sinks, 16, code, "other failure", GONE);
            assert_eq!(other.as_deref(), Some("other failure"));
        }

        // Keep the first fatal error if more arrive before the loop drains.
        note_core_error(&mut error, &bound_sinks, 2, -ENOSPC, "first fatal", GONE);
        note_core_error(
            &mut error,
            &bound_sinks,
            CORE_ID,
            -EPERM,
            "second fatal",
            GONE,
        );
        assert_eq!(error.as_deref(), Some("first fatal"));
    }

    #[test]
    fn mic_xrun_is_not_fatal_while_other_errors_are() {
        assert!(!mic_error_is_fatal(true));
        assert!(mic_error_is_fatal(false));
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
        let mut retirements = RetiredProxies::default();

        // Normal teardown: `removed` arrives before `global_remove` -> drop immediately.
        let normal = Rc::new(Cell::new(true));
        let immediate = retirements.retire(normal, Tracked(drops.clone()));
        assert!(immediate.is_some());
        drop(immediate);
        assert_eq!(drops.get(), 1);
        assert!(retirements.take_ready().is_empty());

        // Bind race: `global_remove` arrives before `removed` -> park, then drop on drain.
        let raced = Rc::new(Cell::new(false));
        assert!(
            retirements
                .retire(raced.clone(), Tracked(drops.clone()))
                .is_none()
        );
        assert_eq!(drops.get(), 1);
        raced.set(true);
        assert_eq!(drops.get(), 1);
        let ready = retirements.take_ready();
        assert_eq!(ready.len(), 1);
        drop(ready);
        assert_eq!(drops.get(), 2);

        // Graph teardown drops both still-parked and ready bindings.
        let parked = Rc::new(Cell::new(false));
        let drained = Rc::new(Cell::new(false));
        assert!(retirements.retire(parked, Tracked(drops.clone())).is_none());
        assert!(
            retirements
                .retire(drained.clone(), Tracked(drops.clone()))
                .is_none()
        );
        drained.set(true);
        drop(retirements);
        assert_eq!(drops.get(), 4);
    }
}
