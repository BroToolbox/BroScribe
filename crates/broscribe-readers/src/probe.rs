//! Live diagnostic probe for meeting-app readers (`broscribe readers probe`).
//!
//! Samples an app's accessibility tree (and optional non-prompting visual/OCR
//! fallback) for a bounded duration, manages lease-based AX switches so every
//! switch enabled is restored on exit, and reports participant/speaking
//! transitions and latency statistics without writing meeting data to disk.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use broscribe_core::{Error, Result};
use broscribe_platform::{AppUiReader, AxLimits, VisualTileReader};
use serde::{Deserialize, Serialize};

use crate::rules::ReaderRule;
use crate::{ReaderEvent, RuleEngine};

/// Parameters for one [`run_probe_cancellable`] session.
#[derive(Clone, Debug)]
pub struct ProbeOptions {
    pub pid: u32,
    pub duration: Duration,
    pub interval: Duration,
    pub visual: bool,
    /// When true, temporarily enable the rule's AX switches
    /// (`AXManualAccessibility` / `AXEnhancedUserInterface`) if they are off
    /// and restore them on exit. Defaults to `false` (strictly read-only so
    /// a diagnostic probe cannot toggle switches under a running recording).
    pub enable_ax_switches: bool,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            pid: 0,
            duration: Duration::from_secs(10),
            interval: Duration::from_millis(250),
            visual: false,
            enable_ax_switches: false,
        }
    }
}

/// One observable state summary line emitted when the participant/speaking
/// view changes during a probe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeTransition {
    pub elapsed_s: f64,
    pub summary: String,
    pub speaking: Vec<String>,
    pub active: Vec<String>,
    pub roster_count: usize,
    pub visual_active: bool,
}

/// Aggregate result of [`run_probe_cancellable`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub rule_id: String,
    pub pid: u32,
    pub samples: usize,
    pub failed_samples: usize,
    pub truncated_samples: usize,
    pub mean_ms: f64,
    pub slowest_ms: f64,
    pub visual_permitted: bool,
    pub visual_samples: usize,
    pub silent_selector_warning: bool,
    pub transitions: Vec<ProbeTransition>,
}

/// RAII guard restoring any accessibility switch that the probe turned on.
struct SwitchGuard<'a> {
    reader: &'a dyn AppUiReader,
    pid: u32,
    restore_manual: bool,
    restore_enhanced: bool,
}

impl<'a> SwitchGuard<'a> {
    fn acquire(
        reader: &'a dyn AppUiReader,
        pid: u32,
        rule: &ReaderRule,
        cancelled: impl Fn() -> bool,
    ) -> Self {
        let mut restore_manual = false;
        if rule.manual_accessibility
            && matches!(reader.manual_accessibility(pid), Ok(Some(false)))
            && !cancelled()
            && reader.set_manual_accessibility(pid, true).is_ok()
            && matches!(reader.manual_accessibility(pid), Ok(Some(true)))
        {
            restore_manual = true;
        }
        let mut restore_enhanced = false;
        if rule.enhanced_user_interface
            && !cancelled()
            && matches!(reader.enhanced_user_interface(pid), Ok(Some(false)))
            && !cancelled()
            && reader.set_enhanced_user_interface(pid, true).is_ok()
            && matches!(reader.enhanced_user_interface(pid), Ok(Some(true)))
        {
            restore_enhanced = true;
        }
        Self {
            reader,
            pid,
            restore_manual,
            restore_enhanced,
        }
    }
}

impl Drop for SwitchGuard<'_> {
    fn drop(&mut self) {
        if self.restore_manual
            && matches!(self.reader.manual_accessibility(self.pid), Ok(Some(true)))
        {
            let _ = self.reader.set_manual_accessibility(self.pid, false);
        }
        if self.restore_enhanced
            && matches!(
                self.reader.enhanced_user_interface(self.pid),
                Ok(Some(true))
            )
        {
            let _ = self.reader.set_enhanced_user_interface(self.pid, false);
        }
    }
}

/// Runs a live diagnostic probe over `reader` (and optional `visual`) for
/// `options.duration`, calling `on_transition` whenever the observed view
/// changes. Stops cleanly when `cancel` becomes true so any
/// enabled AX switches are restored before returning.
pub fn run_probe_cancellable(
    reader: &dyn AppUiReader,
    visual: &dyn VisualTileReader,
    rule: ReaderRule,
    options: &ProbeOptions,
    cancel: Option<&AtomicBool>,
    mut on_transition: impl FnMut(&ProbeTransition),
) -> Result<ProbeReport> {
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if !cancelled() && !reader.is_trusted() {
        return Err(Error::Unsupported(
            "Accessibility permission is not granted; grant it in the app's setup assistant or the system's accessibility settings".into(),
        ));
    }
    let _switches = (options.enable_ax_switches && !cancelled())
        .then(|| SwitchGuard::acquire(reader, options.pid, &rule, cancelled));
    if cancelled() {
        return Ok(ProbeReport {
            rule_id: rule.id,
            pid: options.pid,
            ..Default::default()
        });
    }
    let scope = reader.scope(options.pid, rule.scope_policy());
    let rule_id = rule.id.clone();
    let allow_visual = options.visual && rule.visual_fallback;
    let visual_permitted = !cancelled() && visual.screen_capture_permitted();
    let mut engine = RuleEngine::new(rule);

    let start = Instant::now();
    let mut samples = 0usize;
    let mut failed_samples = 0usize;
    let mut truncated_samples = 0usize;
    let mut visual_samples = 0usize;
    let mut total_ms = 0.0f64;
    let mut slowest_ms = 0.0f64;
    let mut transitions: Vec<ProbeTransition> = Vec::new();
    let mut latest_roster_count = 0usize;

    while !cancelled() {
        let tick_start = Instant::now();
        let elapsed_s = tick_start.duration_since(start).as_secs_f64();
        samples += 1;

        match reader.snapshot_in(&scope, AxLimits::default()) {
            Ok(tree) => {
                if tree.truncated() {
                    truncated_samples += 1;
                }
                let extracted = engine.rule.extract(&tree);
                let mut visual_results = Vec::new();
                let mut visual_active = false;
                if allow_visual && visual_permitted {
                    let queries = extracted.visual_queries();
                    if !queries.is_empty() && !cancelled() {
                        let outcome = visual
                            .inspect_tiles(options.pid, &queries)
                            .unwrap_or_default();
                        visual_results = outcome.results;
                        visual_active = outcome.active;
                        if outcome.captured {
                            visual_samples += 1;
                        }
                    }
                }
                let events = engine.apply_with_visual(extracted, &visual_results, elapsed_s);
                for event in &events {
                    if let ReaderEvent::Roster(r) = event {
                        latest_roster_count = r.members.len();
                    }
                }
                let (speaking, active) = engine.current_speaking_and_active();
                if transitions.last().is_none_or(|last| {
                    last.speaking != speaking
                        || last.active != active
                        || last.roster_count != latest_roster_count
                        || last.visual_active != visual_active
                }) {
                    let mut parts = Vec::new();
                    for name in &speaking {
                        parts.push(format!("{name} [speaking]"));
                    }
                    for name in &active {
                        if !speaking.contains(name) {
                            parts.push(format!("{name} [active]"));
                        }
                    }
                    let summary = if parts.is_empty() {
                        format!("(quiet; roster={latest_roster_count})")
                    } else {
                        parts.join(" | ")
                    };
                    let transition = ProbeTransition {
                        elapsed_s,
                        summary,
                        speaking,
                        active,
                        roster_count: latest_roster_count,
                        visual_active,
                    };
                    on_transition(&transition);
                    transitions.push(transition);
                }
            }
            Err(_) => {
                failed_samples += 1;
                let _ = engine.close_intervals();
            }
        }

        let sample_ms = tick_start.elapsed().as_secs_f64() * 1000.0;
        total_ms += sample_ms;
        slowest_ms = slowest_ms.max(sample_ms);

        if start.elapsed() >= options.duration || cancelled() {
            break;
        }
        let remaining = options.duration.saturating_sub(start.elapsed());
        let mut sleep_for = options
            .interval
            .saturating_sub(tick_start.elapsed())
            .min(remaining);
        while !sleep_for.is_zero() && !cancelled() {
            let step = sleep_for.min(Duration::from_millis(50));
            std::thread::sleep(step);
            sleep_for = sleep_for.saturating_sub(step);
        }
    }

    let mean_ms = if samples > 0 {
        total_ms / (samples as f64)
    } else {
        0.0
    };

    Ok(ProbeReport {
        rule_id,
        pid: options.pid,
        samples,
        failed_samples,
        truncated_samples,
        mean_ms,
        slowest_ms,
        visual_permitted,
        visual_samples,
        silent_selector_warning: engine.silent_selector_warning()
            && (engine.has_ax_speaking_source() || (options.visual && visual_permitted)),
        transitions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::fakes::{FakeAppUiReader, FakeVisualTileReader};
    use broscribe_platform::{AxNode, AxRect, AxTree, VisualTileResult};

    #[test]
    fn probe_restores_ax_switches_and_reports_speaking_transitions() {
        let reader = FakeAppUiReader::default();
        reader.manual.lock().unwrap().insert(42, false);
        reader.enhanced.lock().unwrap().insert(42, false);
        let tile = AxNode {
            role: "AXGroup".into(),
            classes: vec!["participant-tile".into()],
            identifier: Some("tile-1".into()),
            frame: Some(AxRect {
                x: 10.0,
                y: 10.0,
                width: 240.0,
                height: 180.0,
            }),
            children: vec![AxNode {
                role: "AXStaticText".into(),
                value: Some("Ana Silva".into()),
                ..AxNode::new("AXStaticText")
            }],
            ..AxNode::new("AXGroup")
        };
        reader.set_tree(
            42,
            AxTree {
                root: AxNode {
                    children: vec![tile],
                    ..AxNode::new("AXApplication")
                },
                incomplete: Default::default(),
            },
        );
        let visual = FakeVisualTileReader {
            permitted: true,
            ..Default::default()
        };
        visual.set_results(
            42,
            vec![VisualTileResult {
                tile_id: "tile-1".into(),
                speaking: true,
                ocr_name: None,
            }],
        );
        let rule = ReaderRule::parse(
            r#"
id = "synthetic-meet"
bundle_ids = ["com.example.browser"]
verified = false
structural_verified = false
manual_accessibility = true
enhanced_user_interface = true
visual_fallback = true

[self_labels]
en = ["You"]
pt = ["Você"]

[roster]
items = 'AXGroup.participant-tile'
[roster.name]
selector = 'AXStaticText'
attribute = "value"

[tiles]
items = 'AXGroup.participant-tile'
[tiles.name]
selector = 'AXStaticText'
attribute = "value"
"#,
        )
        .unwrap();

        let opts = ProbeOptions {
            pid: 42,
            duration: Duration::from_secs(2),
            interval: Duration::from_millis(1),
            visual: true,
            enable_ax_switches: true,
        };
        let cancel = AtomicBool::new(true);
        let skipped =
            run_probe_cancellable(&reader, &visual, rule.clone(), &opts, Some(&cancel), |_| {
                panic!("already cancelled")
            })
            .unwrap();
        assert_eq!(skipped.samples, 0);
        assert!(reader.manual_calls.lock().unwrap().is_empty());
        assert!(reader.enhanced_calls.lock().unwrap().is_empty());
        assert!(visual.calls.lock().unwrap().is_empty());

        cancel.store(false, Ordering::Relaxed);
        let mut seen = Vec::new();
        let report = run_probe_cancellable(&reader, &visual, rule, &opts, Some(&cancel), |t| {
            seen.push(t.clone());
            if seen.len() == 1 {
                // Change only the roster while the same speaker continues.
                let mut trees = reader.trees.lock().unwrap();
                let children = &mut trees.get_mut(&42).unwrap().root.children;
                let mut second = children[0].clone();
                second.identifier = Some("tile-2".into());
                second.children[0].value = Some("Sam Example".into());
                children.push(second);
            } else {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap();
        assert_eq!(seen, report.transitions);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].summary, seen[1].summary);
        assert_eq!((seen[0].roster_count, seen[1].roster_count), (1, 2));
        assert!(report.visual_permitted);
        assert!(report.visual_samples >= 1);
        assert!(
            report
                .transitions
                .iter()
                .any(|t| t.speaking.contains(&"Ana Silva".to_owned()))
        );
        // Both AX switches were turned on for the probe and restored on exit.
        assert_eq!(
            *reader.manual_calls.lock().unwrap(),
            vec![(42, true), (42, false)]
        );
        assert_eq!(
            *reader.enhanced_calls.lock().unwrap(),
            vec![(42, true), (42, false)]
        );
    }
}
