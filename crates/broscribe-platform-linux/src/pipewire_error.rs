//! Pure-Rust rules for Linux audio capture and PipeWire proxy teardown.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// PipeWire's core proxy id (`PW_ID_CORE`).
pub(crate) const CORE_ID: u32 = 0;

/// Key of the sink monitor in the worker's monitor map; per-app monitors
/// are keyed by their target's node id.
pub(crate) const CLOCK_MONITOR: u32 = u32::MAX;

/// Stable target identifier passed to PipeWire's `target.object` property:
/// `object.serial` (preferred, monotonic per PipeWire server lifetime) or an
/// unambiguous `node.name` paired with the local registry addition generation
/// so consecutive generations of a serial-less player under the same numeric
/// node ID and name are still distinguished. Never a numeric global node ID,
/// which PipeWire reuses across streams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetIdentity {
    Serial(String),
    Name { name: String, generation: u64 },
}

impl TargetIdentity {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Serial(value) => value.as_str(),
            Self::Name { name, .. } => name.as_str(),
        }
    }
}

/// Chooses the `target.object` identity for playback node `id`: `object.serial`
/// if present and non-empty, else `node.name` (tagged with the node's monotonic
/// local registry `generation`) only when no other node in the graph shares
/// that name.
pub(crate) fn select_target_identity<'a>(
    id: u32,
    generation: u64,
    properties: &HashMap<String, String>,
    all_nodes: impl IntoIterator<Item = (u32, &'a HashMap<String, String>)>,
) -> Option<TargetIdentity> {
    if let Some(serial) = properties.get("object.serial").filter(|s| !s.is_empty()) {
        return Some(TargetIdentity::Serial(serial.clone()));
    }
    let name = properties.get("node.name").filter(|s| !s.is_empty())?;
    let unique = all_nodes.into_iter().all(|(other_id, other)| {
        other_id == id || other.get("node.name").map(String::as_str) != Some(name.as_str())
    });
    unique.then(|| TargetIdentity::Name {
        name: name.clone(),
        generation,
    })
}

/// Whether the graph node currently occupying a numeric ID still has the same
/// target identity as a previously attached monitor.
pub(crate) fn node_matches_target(
    target: &TargetIdentity,
    node: Option<(u64, &HashMap<String, String>)>,
) -> bool {
    let Some((node_generation, properties)) = node else {
        return false;
    };
    match target {
        TargetIdentity::Serial(serial) => {
            properties.get("object.serial").map(String::as_str) == Some(serial.as_str())
        }
        TargetIdentity::Name { name, generation } => {
            node_generation == *generation
                && properties.get("object.serial").is_none_or(String::is_empty)
                && properties.get("node.name").map(String::as_str) == Some(name.as_str())
        }
    }
}

/// Returns per-app monitor IDs that must be reaped during reconciliation:
/// targets that left/became excluded, AND monitors whose target ID was reused
/// for a replacement stream with a different identity.
pub(crate) fn stale_monitors<'a>(
    monitors: impl IntoIterator<Item = (u32, Option<&'a TargetIdentity>)>,
    targets: &HashMap<u32, TargetIdentity>,
) -> Vec<u32> {
    monitors
        .into_iter()
        .filter_map(|(id, target)| {
            (id != CLOCK_MONITOR && targets.get(&id) != target).then_some(id)
        })
        .collect()
}

/// Which failed monitors (`failed`, `(monitor_id, target_identity)`) are
/// reaped: per-app monitors whose original target generation left the graph
/// (`node.dont-reconnect` makes PipeWire destroy the monitor of an ended
/// stream). `Err` names the first failure that ends capture: the clock monitor,
/// or a per-app monitor whose original target generation is still present.
pub(crate) fn reaped_monitors(
    failed: &[(u32, Option<&TargetIdentity>)],
    target_present: impl Fn(u32, &TargetIdentity) -> bool,
) -> std::result::Result<Vec<u32>, u32> {
    failed
        .iter()
        .map(|&(id, target)| {
            if id == CLOCK_MONITOR || target.is_none_or(|t| target_present(id, t)) {
                Err(id)
            } else {
                Ok(id)
            }
        })
        .collect()
}

/// Startup readiness for system capture: requires the clock monitor to have
/// negotiated plus every per-app monitor whose matching target is Running
/// (`Some(true)`) or has not yet reported its state (`None`). Paused/corked
/// targets (`Some(false)`) keep their passive monitor registered without
/// blocking startup.
pub(crate) fn startup_ready<'a>(
    monitors: impl IntoIterator<Item = (u32, Option<&'a TargetIdentity>, bool)>,
    target_running: impl Fn(u32, &TargetIdentity) -> Option<Option<bool>>,
) -> bool {
    let mut clock_ready = false;
    for (id, target, negotiated) in monitors {
        if id == CLOCK_MONITOR {
            if !negotiated {
                return false;
            }
            clock_ready = true;
        } else if let Some(target) = target
            && target_running(id, target).is_some_and(|running| running != Some(false))
            && !negotiated
        {
            return false;
        }
    }
    clock_ready
}

/// Tracks monitors whose format is unnegotiated after initial startup
/// announcement: per-app monitors whose matching target is active (`Running`),
/// plus the clock monitor if PipeWire clears its format mid-recording.
/// Dormant/paused targets stay passive; entries clear on negotiation, pause,
/// removal, or target replacement, and persistent failure returns the expired
/// monitor ID once `timeout` elapses.
#[derive(Default)]
pub(crate) struct ActiveNegotiations {
    pending: HashMap<u32, (TargetIdentity, Instant)>,
    clock_deadline: Option<Instant>,
}

impl ActiveNegotiations {
    pub(crate) fn check<'a>(
        &mut self,
        monitors: impl IntoIterator<Item = (u32, Option<&'a TargetIdentity>, bool)>,
        target_running: impl Fn(u32, &TargetIdentity) -> Option<Option<bool>>,
        now: Instant,
        timeout: Duration,
    ) -> Option<u32> {
        let mut active = HashSet::new();
        let mut clock_unnegotiated = false;
        let mut expired: Option<u32> = None;
        for (id, target, negotiated) in monitors {
            if id == CLOCK_MONITOR {
                if !negotiated {
                    clock_unnegotiated = true;
                    let deadline = *self.clock_deadline.get_or_insert(now + timeout);
                    if now >= deadline {
                        expired = Some(expired.map_or(id, |prev| prev.min(id)));
                    }
                }
                continue;
            }
            if negotiated {
                continue;
            }
            let Some(target) = target else {
                continue;
            };
            if target_running(id, target) != Some(Some(true)) {
                continue;
            }
            active.insert(id);
            let deadline = match self.pending.get(&id) {
                Some((prev, deadline)) if prev == target => *deadline,
                _ => {
                    let deadline = now + timeout;
                    self.pending.insert(id, (target.clone(), deadline));
                    deadline
                }
            };
            if now >= deadline {
                expired = Some(expired.map_or(id, |prev| prev.min(id)));
            }
        }
        if !clock_unnegotiated {
            self.clock_deadline = None;
        }
        self.pending.retain(|id, _| active.contains(id));
        expired
    }
}

/// Result of handling a PipeWire `ParamType::Format` update parsed into a
/// fresh, zero-initialized `AudioInfoRaw` so omitted optional fields on a
/// replacement pod can never inherit stale values from an earlier format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormatUpdate {
    Valid,
    Cleared,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NegotiatedAudioFormat {
    pub(crate) parsed_ok: bool,
    pub(crate) rate: u32,
    pub(crate) channels: u32,
    pub(crate) is_f32le: bool,
}

pub(crate) fn classify_negotiated_format(
    format: Option<NegotiatedAudioFormat>,
    expected_rate: u32,
) -> FormatUpdate {
    let Some(format) = format else {
        return FormatUpdate::Cleared;
    };
    if format.parsed_ok && format.rate == expected_rate && format.channels == 1 && format.is_f32le {
        FormatUpdate::Valid
    } else {
        FormatUpdate::Invalid
    }
}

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

    #[test]
    fn startup_readiness_ignores_paused_streams_while_gating_on_clock_and_active_sources() {
        let live = TargetIdentity::Serial("101".into());
        let corked = TargetIdentity::Serial("102".into());
        let unknown = TargetIdentity::Serial("103".into());
        let states = |id: u32, target: &TargetIdentity| match (id, target) {
            (11, t) if t == &live => Some(Some(true)),
            (12, t) if t == &corked => Some(Some(false)),
            (13, t) if t == &unknown => Some(None),
            _ => None,
        };

        // Clock unnegotiated blocks startup even with no active per-app targets.
        assert!(!startup_ready(
            [(CLOCK_MONITOR, None, false), (12, Some(&corked), false)],
            states
        ));

        // Clock + active live stream unnegotiated blocks startup.
        assert!(!startup_ready(
            [
                (CLOCK_MONITOR, None, true),
                (11, Some(&live), false),
                (12, Some(&corked), false),
            ],
            states
        ));

        // Once clock + live stream negotiate, the corked stream does not block startup.
        assert!(startup_ready(
            [
                (CLOCK_MONITOR, None, true),
                (11, Some(&live), true),
                (12, Some(&corked), false),
            ],
            states
        ));

        // Unknown node state is treated conservatively until it reports paused or negotiates.
        assert!(!startup_ready(
            [(CLOCK_MONITOR, None, true), (13, Some(&unknown), false)],
            states
        ));
        assert!(startup_ready(
            [(CLOCK_MONITOR, None, true), (13, Some(&unknown), true)],
            states
        ));

        // When the corked stream later becomes active before announcement, it must negotiate.
        let resumed = |id: u32, target: &TargetIdentity| match (id, target) {
            (11, t) if t == &live => Some(Some(true)),
            (12, t) if t == &corked => Some(Some(true)),
            _ => None,
        };
        assert!(!startup_ready(
            [
                (CLOCK_MONITOR, None, true),
                (11, Some(&live), true),
                (12, Some(&corked), false),
            ],
            resumed
        ));
        assert!(startup_ready(
            [
                (CLOCK_MONITOR, None, true),
                (11, Some(&live), true),
                (12, Some(&corked), true),
            ],
            resumed
        ));
    }

    #[test]
    fn target_identity_and_node_id_reuse_reap_old_generation_without_dropping_track() {
        let props = |entries: &[(&str, &str)]| -> HashMap<String, String> {
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let n1 = props(&[("object.serial", "501"), ("node.name", "firefox")]);
        let n2 = props(&[("node.name", "unique-player")]);
        let n3 = props(&[("node.name", "dup-player")]);
        let n4 = props(&[("node.name", "dup-player")]);
        let n5 = props(&[]);
        let all: HashMap<u32, HashMap<String, String>> =
            HashMap::from([(10, n1), (11, n2), (12, n3), (13, n4), (14, n5)]);
        let refs = || all.iter().map(|(&id, p)| (id, p));

        assert_eq!(
            select_target_identity(10, 1, &all[&10], refs()),
            Some(TargetIdentity::Serial("501".into()))
        );
        assert_eq!(
            select_target_identity(11, 2, &all[&11], refs()),
            Some(TargetIdentity::Name {
                name: "unique-player".into(),
                generation: 2,
            })
        );
        // Ambiguous node.name or missing serial+name must fail explicitly (no global ID fallback).
        assert_eq!(select_target_identity(12, 3, &all[&12], refs()), None);
        assert_eq!(select_target_identity(14, 4, &all[&14], refs()), None);

        // Node ID 10 is reused by a new stream with serial 600 before reconciliation.
        let old_gen = TargetIdentity::Serial("501".into());
        let new_gen = TargetIdentity::Serial("600".into());
        let new_props = props(&[("object.serial", "600"), ("node.name", "zoom")]);
        assert!(!node_matches_target(&old_gen, Some((10, &new_props))));
        assert!(node_matches_target(&new_gen, Some((10, &new_props))));

        let targets = HashMap::from([(10, new_gen.clone())]);
        assert_eq!(
            stale_monitors([(CLOCK_MONITOR, None), (10, Some(&old_gen))], &targets),
            vec![10]
        );
        assert!(stale_monitors([(CLOCK_MONITOR, None), (10, Some(&new_gen))], &targets).is_empty());

        // Old monitor failing after ID 10 was reused is reaped rather than treated as live loss.
        let present = |id: u32, target: &TargetIdentity| {
            let current = (id == 10).then_some((10, &new_props));
            node_matches_target(target, current)
        };
        assert_eq!(
            reaped_monitors(&[(10, Some(&old_gen))], present),
            Ok(vec![10])
        );
        // Genuine failure of the active replacement generation still fails the track.
        assert_eq!(reaped_monitors(&[(10, Some(&new_gen))], present), Err(10));
        // Clock failure is always fatal.
        assert_eq!(
            reaped_monitors(&[(CLOCK_MONITOR, None)], present),
            Err(CLOCK_MONITOR)
        );

        // Serial-less fallback: a player reopening under the SAME numeric ID
        // and SAME `node.name` gets a new local registry generation, so the
        // old monitor is reaped cleanly instead of treated as live loss while
        // `target.object` still uses the verified `node.name`.
        let name_props = props(&[("node.name", "unique-player")]);
        let gen1 = select_target_identity(11, 20, &name_props, [(11, &name_props)]).unwrap();
        let gen2 = select_target_identity(11, 21, &name_props, [(11, &name_props)]).unwrap();
        assert_eq!(gen1.as_str(), "unique-player");
        assert_eq!(gen2.as_str(), "unique-player");
        assert_ne!(gen1, gen2);
        assert!(!node_matches_target(&gen1, Some((21, &name_props))));
        assert!(node_matches_target(&gen2, Some((21, &name_props))));
        let name_targets = HashMap::from([(11, gen2.clone())]);
        assert_eq!(
            stale_monitors([(CLOCK_MONITOR, None), (11, Some(&gen1))], &name_targets),
            vec![11]
        );
        let name_present = |id: u32, target: &TargetIdentity| {
            let current = (id == 11).then_some((21, &name_props));
            node_matches_target(target, current)
        };
        assert_eq!(
            reaped_monitors(&[(11, Some(&gen1))], name_present),
            Ok(vec![11])
        );
        assert_eq!(reaped_monitors(&[(11, Some(&gen2))], name_present), Err(11));
    }

    #[test]
    fn active_negotiations_bound_resumed_targets_and_clear_on_negotiate_pause_remove_or_replace() {
        let mut tracker = ActiveNegotiations::default();
        let t0 = Instant::now();
        let timeout = Duration::from_secs(5);
        let paused_id = TargetIdentity::Serial("201".into());
        let replaced_id = TargetIdentity::Serial("202".into());

        // Dormant paused monitor stays passive forever without arming a timeout.
        let paused = |id: u32, target: &TargetIdentity| {
            (id == 20 && target == &paused_id).then_some(Some(false))
        };
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), false)],
                paused,
                t0,
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), false)],
                paused,
                t0 + Duration::from_secs(60),
                timeout,
            ),
            None
        );

        // Once the paused source resumes to Running without negotiating, a
        // bounded deadline starts.
        let running = |id: u32, target: &TargetIdentity| {
            (id == 20 && target == &paused_id).then_some(Some(true))
        };
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), false)],
                running,
                t0,
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), false)],
                running,
                t0 + Duration::from_secs(4),
                timeout,
            ),
            None
        );
        // Pausing again clears the armed deadline so a later resume gets a fresh window.
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), false)],
                paused,
                t0 + Duration::from_secs(4),
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), false)],
                running,
                t0 + Duration::from_secs(6),
                timeout,
            ),
            None
        );
        // Negotiating before the fresh deadline clears it cleanly.
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (20, Some(&paused_id), true)],
                running,
                t0 + Duration::from_secs(10),
                timeout,
            ),
            None
        );

        // Target replacement resets the deadline for the new target identity.
        let t1 = t0 + Duration::from_secs(20);
        assert_eq!(
            tracker.check([(20, Some(&paused_id), false)], running, t1, timeout),
            None
        );
        let running_replaced = |id: u32, target: &TargetIdentity| {
            (id == 20 && target == &replaced_id).then_some(Some(true))
        };
        assert_eq!(
            tracker.check(
                [(20, Some(&replaced_id), false)],
                running_replaced,
                t1 + Duration::from_secs(4),
                timeout,
            ),
            None
        );
        // Removal clears the deadline too.
        assert_eq!(
            tracker.check(
                std::iter::empty::<(u32, Option<&TargetIdentity>, bool)>(),
                running_replaced,
                t1 + Duration::from_secs(6),
                timeout,
            ),
            None
        );

        // Persistent unnegotiated Running target expires once `timeout` elapses.
        let t2 = t1 + Duration::from_secs(10);
        assert_eq!(
            tracker.check([(20, Some(&paused_id), false)], running, t2, timeout),
            None
        );
        assert_eq!(
            tracker.check(
                [(20, Some(&paused_id), false)],
                running,
                t2 + timeout,
                timeout,
            ),
            Some(20)
        );
    }

    #[test]
    fn format_removal_on_suspension_rearms_deadline_on_resume_and_bounds_clock_loss() {
        let mut tracker = ActiveNegotiations::default();
        let t0 = Instant::now();
        let timeout = Duration::from_secs(5);
        let stream = TargetIdentity::Serial("301".into());
        let running = |id: u32, target: &TargetIdentity| {
            (id == 30 && target == &stream).then_some(Some(true))
        };
        let paused = |id: u32, target: &TargetIdentity| {
            (id == 30 && target == &stream).then_some(Some(false))
        };

        // 1. Negotiated active stream -> suspended (Format cleared to false while
        //    paused stays passive) -> resumed with a replacement format -> clears.
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), true)],
                running,
                t0,
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), false)],
                paused,
                t0 + Duration::from_secs(30),
                timeout,
            ),
            None
        );
        let t_resume = t0 + Duration::from_secs(40);
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), false)],
                running,
                t_resume,
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), true)],
                running,
                t_resume + Duration::from_secs(2),
                timeout,
            ),
            None
        );

        // 2. Format cleared again while paused -> resumed WITHOUT replacement
        //    format -> expires after `timeout`.
        let t_resume2 = t0 + Duration::from_secs(60);
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), false)],
                paused,
                t_resume2 - Duration::from_secs(10),
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), false)],
                running,
                t_resume2,
                timeout,
            ),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true), (30, Some(&stream), false)],
                running,
                t_resume2 + timeout,
                timeout,
            ),
            Some(30)
        );

        // 3. Clock monitor losing its format after startup arms a bounded deadline,
        //    clears on renegotiation, and expires if format never returns.
        let t_clock = t0 + Duration::from_secs(100);
        assert_eq!(
            tracker.check([(CLOCK_MONITOR, None, false)], paused, t_clock, timeout),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, true)],
                paused,
                t_clock + Duration::from_secs(3),
                timeout,
            ),
            None
        );
        let t_clock2 = t0 + Duration::from_secs(120);
        assert_eq!(
            tracker.check([(CLOCK_MONITOR, None, false)], paused, t_clock2, timeout),
            None
        );
        assert_eq!(
            tracker.check(
                [(CLOCK_MONITOR, None, false)],
                paused,
                t_clock2 + timeout,
                timeout,
            ),
            Some(CLOCK_MONITOR)
        );
    }

    #[test]
    fn format_renegotiation_rejects_incomplete_replacement_pods() {
        const RATE: u32 = 48_000;
        let valid = NegotiatedAudioFormat {
            parsed_ok: true,
            rate: RATE,
            channels: 1,
            is_f32le: true,
        };

        // 1. Valid initial format -> negotiated.
        assert_eq!(
            classify_negotiated_format(Some(valid), RATE),
            FormatUpdate::Valid
        );
        // 2. Suspension clears format (`None`) without marking audio invalid.
        assert_eq!(
            classify_negotiated_format(None, RATE),
            FormatUpdate::Cleared
        );
        // 3. Incomplete replacements parsed into a fresh zeroed `AudioInfoRaw`
        //    (omitting rate, channels, or format, or failing parse) must be
        //    rejected as invalid rather than inheriting prior valid fields.
        for incomplete in [
            NegotiatedAudioFormat { rate: 0, ..valid },
            NegotiatedAudioFormat {
                channels: 0,
                ..valid
            },
            NegotiatedAudioFormat {
                is_f32le: false,
                ..valid
            },
            NegotiatedAudioFormat {
                parsed_ok: false,
                ..valid
            },
        ] {
            assert_eq!(
                classify_negotiated_format(Some(incomplete), RATE),
                FormatUpdate::Invalid
            );
        }
        // 4. Complete replacement succeeds.
        assert_eq!(
            classify_negotiated_format(Some(valid), RATE),
            FormatUpdate::Valid
        );
    }
}
