//! The detection state machine (plan M4 §5), pure: time comes in as an
//! [`Instant`] on every call.
//!
//! Per meeting app:
//! - **start** at once when the app holds the mic and its rule matches —
//!   `auto` emits [`DetectEvent::MeetingDetected`], `ask` emits
//!   [`DetectEvent::AskUser`] and waits for [`DetectionMachine::answer`],
//!   `off` does nothing;
//! - **end** after the mic stayed released for the debounce (20 s) *and* the
//!   end is confirmed: the rule no longer matches, or the confirmation time
//!   (60 s since the release) passed;
//! - **cooldown** (30 s) before the same app can start again.
//!
//! Re-acquiring the mic before an end is confirmed keeps the meeting going.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::observe::{Sighting, TitleState};
use crate::rules::{AppRule, DetectRules, Policy, PolicyOverrides, Timing};

/// Why a meeting ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// Mic released past the debounce and the rule stopped matching.
    RuleNoLongerMatches,
    /// Mic released for the whole confirmation time.
    ConfirmationTimeout,
}

/// What the detector tells the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DetectEvent {
    /// Record this meeting (policy `auto`, or `ask` answered with Record).
    MeetingDetected {
        app_id: String,
        app_name: String,
        bundle_id: Option<String>,
        /// The matching window title, when titles are readable.
        title: Option<String>,
        /// `auto`, or `ask` when the user accepted.
        policy: Policy,
    },
    /// Show Record / Ignore for this meeting.
    AskUser {
        app_id: String,
        app_name: String,
        bundle_id: Option<String>,
        title: Option<String>,
        generation: u64,
    },
    /// The meeting asked about ended before an answer; withdraw the prompt.
    AskExpired { app_id: String },
    /// A detection ended. The recording evaluates its own stop conditions.
    MeetingEnded { app_id: String, reason: EndReason },
}

/// The user's answer to [`DetectEvent::AskUser`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Record,
    Ignore,
}

/// Per-app state, for status displays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectState {
    Idle,
    /// Waiting for Record / Ignore.
    Asking,
    /// A meeting is detected (recording).
    Active,
    /// Silenced by Ignore, Stop or an event exclusion until the app releases the mic.
    Ignored,
    /// Just ended; no new detection for this app until the cooldown passes.
    Cooldown,
}

#[derive(Clone, Debug)]
struct Pending {
    app_name: String,
    bundle_id: Option<String>,
    title: Option<String>,
    /// The policy this state was reached under: `auto` for a detected
    /// start, `ask` for a prompt or a start the user accepted.
    policy: Policy,
    /// Titles were unreadable at detection, so the rule's cap applies.
    titles_unknown: bool,
    sample: Option<PolicySample>,
}

/// A policy change awaiting validation against the next qualifying sighting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rearm {
    AppRule,
    /// Every event ID of the occurrence.
    Occurrence(Vec<String>),
}

#[derive(Clone, Debug)]
enum AppState {
    Idle,
    /// Only the app rule silenced this hold. A rule change can rearm it.
    /// The calendar is sampled just once per hold. Reports `Idle` publicly.
    OffHeld {
        released_at: Option<Instant>,
        sample: Option<PolicySample>,
        // A pending occurrence takes priority without consuming a rule change.
        rule_raised: bool,
        rearm: Option<Rearm>,
    },
    Asking {
        released_at: Option<Instant>,
        pending: Pending,
        /// Monotonic generation of this prompt, incremented on every transition into `Asking`.
        generation: u64,
    },
    Active {
        released_at: Option<Instant>,
        /// What the start event carried, to start it again after another
        /// app's recording ends.
        pending: Pending,
    },
    Ignored {
        released_at: Option<Instant>,
    },
    Cooldown {
        until: Instant,
    },
}

impl AppState {
    fn public(&self) -> DetectState {
        match self {
            AppState::Idle | AppState::OffHeld { .. } => DetectState::Idle,
            AppState::Asking { .. } => DetectState::Asking,
            AppState::Active { .. } => DetectState::Active,
            AppState::Ignored { .. } => DetectState::Ignored,
            AppState::Cooldown { .. } => DetectState::Cooldown,
        }
    }
}

/// Tracks the release of the mic: `None` while held, else how long ago it
/// was released (the first release time is kept across polls).
fn released_for(
    released_at: &mut Option<Instant>,
    mic_held: bool,
    now: Instant,
) -> Option<Duration> {
    if mic_held {
        *released_at = None;
        return None;
    }
    let since = *released_at.get_or_insert(now);
    Some(now.saturating_duration_since(since))
}

/// The per-app policies in force.
#[derive(Clone, Copy)]
struct Policies<'a> {
    overrides: &'a PolicyOverrides,
    /// `config.toml` does not load, so `overrides` is only a fail-safe cap.
    config_unreadable: bool,
}

/// The policy an app may use now. A calendar choice sampled at detection
/// either lowers the app's rule ([`PolicyChoice::Cap`]) or replaces it
/// ([`PolicyChoice::Override`]). Unreadable window titles still cap the result
/// at the rule's `policy_without_titles`, and an unreadable `config.toml`
/// keeps even an explicit choice at `ask`.
fn effective_policy(
    rule: &AppRule,
    policies: Policies<'_>,
    titles_unknown: bool,
    sample: Option<&PolicySample>,
) -> Policy {
    let configured = policies
        .overrides
        .get(&rule.id)
        .copied()
        .unwrap_or(rule.policy);
    let policy = match sample.map(|s| s.choice) {
        None => configured,
        Some(PolicyChoice::Cap(cap)) => configured.min(cap),
        Some(PolicyChoice::IncompleteCalendar) => configured.min(Policy::Ask),
        Some(PolicyChoice::Override(choice)) if policies.config_unreadable => {
            choice.min(Policy::Ask)
        }
        Some(PolicyChoice::Override(choice)) => choice,
    };
    if titles_unknown {
        policy.min(rule.unreadable_title_cap().unwrap_or(policy))
    } else {
        policy
    }
}

/// An app whose meeting is detected (`Active`) or asked about (`Asking`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDetection {
    pub app_id: String,
    pub state: DetectState,
    pub title: Option<String>,
    pub policy: Policy,
    pub sample: Option<PolicySample>,
    /// Generation of the open `Asking` prompt (`None` when `Active`).
    pub generation: Option<u64>,
}

/// What a linked calendar occurrence says about the app's rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyChoice {
    /// At most this policy: the app's rule decides below it.
    Cap(Policy),
    /// The calendar could hide an exclusion. Cap at Ask and defer rearm validation.
    IncompleteCalendar,
    /// The user's explicit choice for this occurrence, above or below the app's rule.
    Override(Policy),
}

impl PolicyChoice {
    /// The same, but it never starts a recording by itself.
    pub fn at_most_ask(self) -> Self {
        match self {
            Self::Cap(Policy::Auto) => Self::Cap(Policy::Ask),
            Self::Override(Policy::Auto) => Self::Override(Policy::Ask),
            other => other,
        }
    }
}

/// The occurrence association and its policy choice when the mic was detected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicySample {
    pub choice: PolicyChoice,
    /// Every event ID of the linked occurrence; empty without one.
    pub occurrence_ids: Vec<String>,
    pub detected_at: SystemTime,
}

/// Whether two ID lists name one occurrence. A calendar source that appears or goes
/// away during a call changes its list, but leaves one ID to recognise it by.
pub fn same_occurrence(a: &[String], b: &[String]) -> bool {
    a.iter().any(|id| b.contains(id))
}

#[derive(Clone, Debug, Default)]
pub struct DetectionMachine {
    states: HashMap<String, AppState>,
    /// `config.toml` does not load, so the app policies are only a fail-safe cap.
    config_unreadable: bool,
    /// Monotonic counter issuing a distinct generation for every `Asking` prompt.
    next_ask_generation: u64,
}

impl DetectionMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the per-app policies come from the fail-safe cap because
    /// `config.toml` does not load. Set before applying the policies.
    pub fn set_config_unreadable(&mut self, unreadable: bool) {
        self.config_unreadable = unreadable;
    }

    pub fn config_unreadable(&self) -> bool {
        self.config_unreadable
    }

    /// The state of one app (`Idle` for apps never seen).
    pub fn state(&self, app_id: &str) -> DetectState {
        self.states
            .get(app_id)
            .map_or(DetectState::Idle, AppState::public)
    }

    /// The generation of `app_id`'s open `Asking` prompt, or `None` when not
    /// asking. Advances on every transition into `Asking` so a delayed answer
    /// for an earlier call cannot act on a newer prompt.
    pub fn asking_generation(&self, app_id: &str) -> Option<u64> {
        match self.states.get(app_id) {
            Some(AppState::Asking { generation, .. }) => Some(*generation),
            _ => None,
        }
    }

    /// Whether `app_id` is currently latched quiet for an ongoing mic hold.
    pub fn is_off_held(&self, app_id: &str) -> bool {
        matches!(self.states.get(app_id), Some(AppState::OffHeld { .. }))
    }

    /// Why a quiet microphone hold may start recording on a later poll.
    pub fn pending_rearm(&self, app_id: &str) -> Option<&Rearm> {
        match self.states.get(app_id) {
            Some(AppState::OffHeld { rearm, .. }) => rearm.as_ref(),
            _ => None,
        }
    }

    /// Apply a saved policy to a uniquely matched, still-latched hold.
    pub fn update_off_held(
        &mut self,
        app_id: &str,
        occurrence: &[String],
        choice: Option<PolicyChoice>,
    ) {
        let Some(state) = self.states.get_mut(app_id) else {
            return;
        };
        let AppState::OffHeld {
            released_at,
            sample,
            rule_raised,
            rearm,
        } = state
        else {
            return;
        };
        // A later calendar window must not take over a call already associated
        // with another occurrence. An early join can still have no ID.
        if sample.as_ref().is_some_and(|s| {
            !s.occurrence_ids.is_empty() && !same_occurrence(&s.occurrence_ids, occurrence)
        }) {
            return;
        }
        match choice {
            Some(PolicyChoice::Cap(Policy::Off) | PolicyChoice::Override(Policy::Off)) => {
                *state = AppState::Ignored {
                    released_at: *released_at,
                };
            }
            Some(PolicyChoice::Override(_)) => {
                *rearm = Some(Rearm::Occurrence(occurrence.to_vec()))
            }
            _ if matches!(rearm, Some(Rearm::Occurrence(ids)) if same_occurrence(ids, occurrence)) =>
            {
                *rearm = rule_raised.then_some(Rearm::AppRule);
            }
            _ => {}
        }
    }

    /// Whether any app is in `Asking` or `Active` (the poller then keeps
    /// reading windows to track titles and confirm ends). `Ignored` only
    /// checks `sighting.mic_held`, so it does not require 1 Hz OS window
    /// enumeration during its 20 s release debounce.
    pub fn has_open_apps(&self) -> bool {
        self.states
            .values()
            .any(|s| matches!(s, AppState::Asking { .. } | AppState::Active { .. }))
    }

    /// Apps in `Active` or `Asking`, by ID. While a recording runs the
    /// daemon leaves them be; once it stops it starts the active ones and
    /// asks about the asking ones (back-to-back meetings).
    pub fn open_detections(&self) -> Vec<OpenDetection> {
        let mut open: Vec<_> = self
            .states
            .iter()
            .filter_map(|(app_id, state)| match state {
                AppState::Active { pending, .. } => Some(OpenDetection {
                    app_id: app_id.clone(),
                    state: state.public(),
                    title: pending.title.clone(),
                    policy: pending.policy,
                    sample: pending.sample.clone(),
                    generation: None,
                }),
                AppState::Asking {
                    pending,
                    generation,
                    ..
                } => Some(OpenDetection {
                    app_id: app_id.clone(),
                    state: state.public(),
                    title: pending.title.clone(),
                    policy: pending.policy,
                    sample: pending.sample.clone(),
                    generation: Some(*generation),
                }),
                _ => None,
            })
            .collect();
        open.sort_by(|a, b| a.app_id.cmp(&b.app_id));
        open
    }

    /// Advances every app of `rules` with one poll's sightings (apps missing
    /// from `sightings` are absent).
    pub fn step(
        &mut self,
        now: Instant,
        rules: &DetectRules,
        overrides: &PolicyOverrides,
        sightings: &BTreeMap<String, Sighting>,
    ) -> Vec<DetectEvent> {
        self.step_with_event_policy(now, rules, overrides, sightings, |_, _| None)
    }

    pub(crate) fn step_with_event_policy(
        &mut self,
        now: Instant,
        rules: &DetectRules,
        overrides: &PolicyOverrides,
        sightings: &BTreeMap<String, Sighting>,
        mut event_policy: impl FnMut(&str, Option<&PolicySample>) -> Option<PolicySample>,
    ) -> Vec<DetectEvent> {
        let timing = rules.timing();
        let policies = Policies {
            overrides,
            config_unreadable: self.config_unreadable,
        };
        let mut events = Vec::new();
        for rule in rules.apps() {
            let absent;
            let sighting = match sightings.get(&rule.id) {
                Some(s) => s,
                None => {
                    absent = Sighting::absent(rule);
                    &absent
                }
            };
            let state = self.states.entry(rule.id.clone()).or_insert(AppState::Idle);
            if let Some(event) = advance(
                state,
                &mut self.next_ask_generation,
                now,
                timing,
                rule,
                policies,
                sighting,
                &mut event_policy,
            ) {
                events.push(event);
            }
        }
        // Apps removed from the rules table drop their state; any open Ask expires.
        events.extend(self.prune_removed(rules));
        events
    }

    /// Drops state for apps no longer in `rules` and emits [`DetectEvent::AskExpired`]
    /// for each removed `Asking` state.
    pub(crate) fn prune_removed(&mut self, rules: &DetectRules) -> Vec<DetectEvent> {
        let mut expired = Vec::new();
        self.states.retain(|id, state| {
            if rules.app(id).is_some() {
                return true;
            }
            if matches!(state, AppState::Asking { .. }) {
                expired.push(id.clone());
            }
            false
        });
        expired.sort();
        expired
            .into_iter()
            .map(|app_id| DetectEvent::AskExpired { app_id })
            .collect()
    }

    /// Applies changed policies to open detections, so a meeting deferred
    /// behind another's recording is admitted under the current policy:
    /// - `off`: `Active`/`Asking` → `Ignored` until the app releases the
    ///   mic (a shown prompt is withdrawn);
    /// - `ask`: an `auto`-detected `Active` → `Asking` ([`DetectEvent::AskUser`]);
    ///   a start the user accepted stays;
    /// - `auto`: `Asking` → `Active` (prompt withdrawn, [`DetectEvent::MeetingDetected`]).
    ///
    /// Only reclassifies apps selected by `judged`. The agent leaves the
    /// recording app's detection unchanged.
    pub fn reclassify(
        &mut self,
        rules: &DetectRules,
        overrides: &PolicyOverrides,
        judged: impl Fn(&str) -> bool,
    ) -> Vec<DetectEvent> {
        let mut ids: Vec<_> = self
            .states
            .keys()
            .filter(|id| judged(id))
            .cloned()
            .collect();
        ids.sort();
        let config_unreadable = self.config_unreadable;
        let mut events = Vec::new();
        for app_id in ids {
            let (Some(rule), Some(state)) = (rules.app(&app_id), self.states.get_mut(&app_id))
            else {
                continue;
            };
            let policies = Policies {
                overrides,
                config_unreadable,
            };
            if let AppState::OffHeld {
                sample,
                rule_raised,
                rearm,
                ..
            } = state
            {
                *rule_raised =
                    effective_policy(rule, policies, false, sample.as_ref()) != Policy::Off;
                if !matches!(rearm, Some(Rearm::Occurrence(_))) {
                    *rearm = rule_raised.then_some(Rearm::AppRule);
                }
                continue;
            }
            let asking = matches!(state, AppState::Asking { .. });
            let (AppState::Active {
                released_at,
                pending,
            }
            | AppState::Asking {
                released_at,
                pending,
                ..
            }) = state
            else {
                continue;
            };
            let released_at = *released_at;
            let mut pending = pending.clone();
            let policy = effective_policy(
                rule,
                policies,
                pending.titles_unknown,
                pending.sample.as_ref(),
            );
            *state = match (policy, asking, pending.policy) {
                (Policy::Off, ..) => {
                    if asking {
                        events.push(DetectEvent::AskExpired { app_id });
                    }
                    AppState::Ignored { released_at }
                }
                (Policy::Ask, false, Policy::Auto) => {
                    pending.policy = Policy::Ask;
                    let generation = next_ask_generation(&mut self.next_ask_generation);
                    events.push(DetectEvent::AskUser {
                        app_id,
                        app_name: pending.app_name.clone(),
                        bundle_id: pending.bundle_id.clone(),
                        title: pending.title.clone(),
                        generation,
                    });
                    AppState::Asking {
                        released_at,
                        pending,
                        generation,
                    }
                }
                (Policy::Auto, true, _) => {
                    pending.policy = Policy::Auto;
                    events.push(DetectEvent::AskExpired {
                        app_id: app_id.clone(),
                    });
                    events.push(DetectEvent::MeetingDetected {
                        app_id,
                        app_name: pending.app_name.clone(),
                        bundle_id: pending.bundle_id.clone(),
                        title: pending.title.clone(),
                        policy: Policy::Auto,
                    });
                    AppState::Active {
                        released_at,
                        pending,
                    }
                }
                _ => continue,
            };
        }
        events
    }

    /// Takes what the calendar says now (`read`) about the `judged` calls that wait to start
    /// or for an answer; a Record already answered stays. `None` leaves a call as it is.
    ///
    /// The calendar never starts a call that waits for an answer. Only the user does, by
    /// setting its meeting to Record automatically: `answers` tells whether a call of this
    /// app with these IDs just got that.
    pub fn resample(
        &mut self,
        judged: impl Fn(&str) -> bool,
        answers: impl Fn(&str, &[String]) -> bool,
        read: impl Fn(&str, &PolicySample) -> Option<(PolicyChoice, Vec<String>)>,
    ) {
        for (app, state) in &mut self.states {
            let (pending, asking) = match state {
                AppState::Active { pending, .. } if pending.policy == Policy::Auto => {
                    (pending, false)
                }
                AppState::Asking { pending, .. } => (pending, true),
                _ => continue,
            };
            let Some(sample) = pending.sample.as_mut().filter(|_| judged(app)) else {
                continue;
            };
            let Some((now, ids)) = read(app, sample) else {
                continue;
            };
            let choice = match now {
                // A doubt about a meeting that is known leaves what was decided.
                PolicyChoice::IncompleteCalendar if !sample.occurrence_ids.is_empty() => {
                    sample.choice
                }
                now if asking && now != sample.choice && !answers(app, &ids) => now.at_most_ask(),
                now => now,
            };
            (sample.choice, sample.occurrence_ids) = (choice, ids);
        }
    }

    /// The user's answer to an [`DetectEvent::AskUser`] for `app_id`.
    /// `Record` starts the meeting; `Ignore` mutes the app until it releases
    /// the mic. Answers for apps not asking are ignored.
    pub fn answer(&mut self, app_id: &str, answer: Answer) -> Vec<DetectEvent> {
        let Some(state) = self.states.get_mut(app_id) else {
            return Vec::new();
        };
        let AppState::Asking {
            released_at,
            pending,
            ..
        } = state
        else {
            return Vec::new();
        };
        let released_at = *released_at;
        match answer {
            Answer::Record => {
                let event = DetectEvent::MeetingDetected {
                    app_id: app_id.to_owned(),
                    app_name: pending.app_name.clone(),
                    bundle_id: pending.bundle_id.clone(),
                    title: pending.title.clone(),
                    policy: Policy::Ask,
                };
                *state = AppState::Active {
                    released_at,
                    pending: pending.clone(),
                };
                vec![event]
            }
            Answer::Ignore => {
                *state = AppState::Ignored { released_at };
                Vec::new()
            }
        }
    }

    /// Stop covers calls started from a reminder too, even if the app rule
    /// had silenced detection. Stay quiet until the app releases the mic.
    pub fn dismiss(&mut self, app_id: &str) {
        self.dismiss_with_mic(app_id, false);
    }

    pub(crate) fn dismiss_with_mic(&mut self, app_id: &str, mic_held: bool) {
        let Some(state) = self.states.get_mut(app_id) else {
            return;
        };
        // A reminder may also cover an idle app or one still cooling down.
        if mic_held
            || matches!(
                state,
                AppState::Active { .. } | AppState::Asking { .. } | AppState::OffHeld { .. }
            )
        {
            *state = AppState::Ignored { released_at: None };
        }
    }
}

fn next_ask_generation(counter: &mut u64) -> u64 {
    *counter = counter.checked_add(1).unwrap_or(1);
    *counter
}

#[allow(clippy::too_many_arguments)]
fn advance(
    state: &mut AppState,
    ask_generation: &mut u64,
    now: Instant,
    timing: Timing,
    rule: &AppRule,
    policies: Policies<'_>,
    sighting: &Sighting,
    event_policy: &mut impl FnMut(&str, Option<&PolicySample>) -> Option<PolicySample>,
) -> Option<DetectEvent> {
    if let AppState::Cooldown { until } = state {
        if now < *until {
            return None;
        }
        *state = AppState::Idle;
    }
    let cooldown = || AppState::Cooldown {
        until: now
            .checked_add(timing.cooldown)
            .or_else(|| now.checked_add(Timing::default().cooldown))
            .unwrap_or(now),
    };
    match state {
        AppState::Cooldown { .. } => None,
        AppState::Idle | AppState::OffHeld { .. } => {
            if let AppState::OffHeld { released_at, .. } = state
                && released_for(released_at, sighting.mic_held, now)
                    .is_some_and(|elapsed| elapsed >= timing.mic_release_debounce)
            {
                *state = AppState::Idle;
                return None;
            }
            let titles_unknown = sighting.title == TitleState::Unknown;
            // Defer calendar sampling and stay `Idle` while a temporary
            // unreadable-title cap independently prohibits detection, so a
            // subsequent matching title can evaluate this call normally.
            if !sighting.should_start()
                || (titles_unknown && rule.unreadable_title_cap() == Some(Policy::Off))
            {
                return None;
            }
            let sample = match state {
                AppState::OffHeld {
                    sample,
                    rule_raised,
                    rearm,
                    ..
                } => match rearm {
                    Some(Rearm::Occurrence(expected)) => {
                        let current = event_policy(&rule.id, None)?;
                        if current.choice == PolicyChoice::IncompleteCalendar {
                            return None;
                        }
                        let eligible = same_occurrence(&current.occurrence_ids, expected)
                            && matches!(current.choice, PolicyChoice::Override(_));
                        if !eligible {
                            *rearm = rule_raised.then_some(Rearm::AppRule);
                            return None;
                        }
                        Some(current)
                    }
                    Some(Rearm::AppRule) => {
                        // By what its meeting says now. A doubt lasts for the whole hold,
                        // and so does a meeting that nothing is known of any more.
                        let held = sample.clone();
                        let now = event_policy(&rule.id, held.as_ref());
                        let limit = |held: &PolicySample| held.choice == held.choice.at_most_ask();
                        let doubt = now.is_none() || held.as_ref().is_some_and(limit);
                        now.or(held).map(|mut sample| {
                            if doubt {
                                sample.choice = sample.choice.at_most_ask();
                            }
                            sample
                        })
                    }
                    None => return None,
                },
                // An explicit choice can lift an app that is off or asks.
                _ => event_policy(&rule.id, None),
            };
            let policy = effective_policy(rule, policies, titles_unknown, sample.as_ref());
            let pending = Pending {
                app_name: rule.name.clone(),
                bundle_id: sighting.bundle_id.clone(),
                title: sighting.matched_title().map(str::to_owned),
                policy,
                titles_unknown,
                sample,
            };
            match policy {
                Policy::Off => {
                    // Only app-level Off can rearm on a settings change. An
                    // event exclusion lasts for the entire microphone hold.
                    *state = match pending.sample.as_ref().map(|sample| sample.choice) {
                        Some(
                            PolicyChoice::Override(Policy::Off) | PolicyChoice::Cap(Policy::Off),
                        ) => AppState::Ignored { released_at: None },
                        _ => AppState::OffHeld {
                            released_at: None,
                            sample: pending.sample,
                            rule_raised: false,
                            rearm: None,
                        },
                    };
                    None
                }
                Policy::Auto => {
                    let event = DetectEvent::MeetingDetected {
                        app_id: rule.id.clone(),
                        app_name: pending.app_name.clone(),
                        bundle_id: pending.bundle_id.clone(),
                        title: pending.title.clone(),
                        policy: Policy::Auto,
                    };
                    *state = AppState::Active {
                        released_at: None,
                        pending,
                    };
                    Some(event)
                }
                Policy::Ask => {
                    let generation = next_ask_generation(ask_generation);
                    let event = DetectEvent::AskUser {
                        app_id: rule.id.clone(),
                        app_name: pending.app_name.clone(),
                        bundle_id: pending.bundle_id.clone(),
                        title: pending.title.clone(),
                        generation,
                    };
                    *state = AppState::Asking {
                        released_at: None,
                        pending,
                        generation,
                    };
                    Some(event)
                }
            }
        }
        AppState::Active { released_at, .. } => {
            let released = released_for(released_at, sighting.mic_held, now)?;
            if released < timing.mic_release_debounce {
                return None;
            }
            let reason = if !sighting.still_matches() {
                EndReason::RuleNoLongerMatches
            } else if released >= timing.end_confirmation {
                EndReason::ConfirmationTimeout
            } else {
                return None;
            };
            *state = cooldown();
            Some(DetectEvent::MeetingEnded {
                app_id: rule.id.clone(),
                reason,
            })
        }
        AppState::Asking { released_at, .. } => {
            let released = released_for(released_at, sighting.mic_held, now)?;
            if released < timing.mic_release_debounce {
                return None;
            }
            *state = cooldown();
            Some(DetectEvent::AskExpired {
                app_id: rule.id.clone(),
            })
        }
        AppState::Ignored { released_at } => {
            let released = released_for(released_at, sighting.mic_held, now)?;
            if released >= timing.mic_release_debounce {
                *state = cooldown();
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    struct Timeline {
        t0: Instant,
        rules: DetectRules,
        overrides: PolicyOverrides,
        machine: DetectionMachine,
    }

    impl Timeline {
        fn new() -> Self {
            Self {
                t0: Instant::now(),
                rules: DetectRules::builtin().unwrap(),
                overrides: PolicyOverrides::new(),
                machine: DetectionMachine::new(),
            }
        }

        /// A timeline where Discord is explicitly set to `ask` (its built-in
        /// default is `auto`).
        fn with_discord_ask() -> Self {
            let mut tl = Self::new();
            tl.overrides.insert("discord".into(), Policy::Ask);
            tl
        }

        /// One poll at `secs` with `app` in the given state (others absent).
        fn at(&mut self, secs: u64, app: &str, s: Option<Sighting>) -> Vec<DetectEvent> {
            let mut map = BTreeMap::new();
            if let Some(s) = s {
                map.insert(app.to_owned(), s);
            }
            self.machine.step(
                self.t0 + S * secs as u32,
                &self.rules,
                &self.overrides,
                &map,
            )
        }

        /// Polls every second over `from..=to` and returns all events with their time.
        fn run(
            &mut self,
            from: u64,
            to: u64,
            app: &str,
            s: impl Fn(u64) -> Option<Sighting>,
        ) -> Vec<(u64, DetectEvent)> {
            let mut out = Vec::new();
            for t in from..=to {
                for e in self.at(t, app, s(t)) {
                    out.push((t, e));
                }
            }
            out
        }
    }

    fn held(title: TitleState) -> Sighting {
        Sighting {
            mic_held: true,
            bundle_id: Some("com.example".into()),
            has_windows: true,
            title,
        }
    }

    fn released_with_window(title: TitleState) -> Sighting {
        Sighting {
            mic_held: false,
            ..held(title)
        }
    }

    fn ended(app: &str, reason: EndReason) -> DetectEvent {
        DetectEvent::MeetingEnded {
            app_id: app.into(),
            reason,
        }
    }

    fn is_detected(e: &DetectEvent, app: &str) -> bool {
        matches!(e, DetectEvent::MeetingDetected { app_id, .. } if app_id == app)
    }

    #[test]
    fn auto_start_then_end_by_confirmation_timeout() {
        let mut tl = Timeline::new();
        // Teams holds the mic 0..=99, then releases it with its window still open.
        let events = tl.run(0, 160, "teams", |t| {
            Some(if t < 100 {
                held(TitleState::NotRequired)
            } else {
                released_with_window(TitleState::NotRequired)
            })
        });
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].0, 0);
        assert!(is_detected(&events[0].1, "teams"));
        // Released at 100: the window keeps the rule matching, so the end
        // waits for the 60 s confirmation.
        assert_eq!(
            events[1],
            (160, ended("teams", EndReason::ConfirmationTimeout))
        );
        assert_eq!(tl.machine.state("teams"), DetectState::Cooldown);
        // The 30 s cooldown expires at 190; a released mic cannot restart it.
        assert!(
            tl.run(161, 200, "teams", |_| {
                Some(released_with_window(TitleState::NotRequired))
            })
            .is_empty()
        );
        assert_eq!(tl.machine.state("teams"), DetectState::Idle);
    }

    #[test]
    fn end_after_debounce_when_rule_stops_matching() {
        let mut tl = Timeline::new();
        // Zoom quits at 50 (no mic, no window).
        let events = tl.run(0, 120, "zoom", |t| {
            (t < 50).then(|| held(TitleState::NotRequired))
        });
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1],
            (70, ended("zoom", EndReason::RuleNoLongerMatches))
        );
    }

    #[test]
    fn short_mic_release_keeps_the_meeting() {
        let mut tl = Timeline::new();
        // Mute-like gaps of 15 s never reach the 20 s debounce.
        let events = tl.run(0, 300, "teams", |t| {
            (t % 40 < 25).then(|| held(TitleState::NotRequired))
        });
        assert_eq!(events.len(), 1);
        assert!(is_detected(&events[0].1, "teams"));
        assert_eq!(tl.machine.state("teams"), DetectState::Active);
    }

    #[test]
    fn cooldown_blocks_restart_for_30_s() {
        let mut tl = Timeline::new();
        // Mic 0..10, gone 10..80 → ends at 30 (no window), cooldown to 60.
        // Mic again from 40 on: the restart waits for the cooldown.
        let events = tl.run(0, 100, "teams", |t| {
            (!(10..40).contains(&t)).then(|| held(TitleState::NotRequired))
        });
        let times: Vec<u64> = events.iter().map(|(t, _)| *t).collect();
        assert_eq!(times, [0, 30, 60], "{events:?}");
        assert!(is_detected(&events[2].1, "teams"));
    }

    #[test]
    fn ask_then_record() {
        let mut tl = Timeline::with_discord_ask();
        let e = tl.at(0, "discord", Some(held(TitleState::NotRequired)));
        assert!(matches!(&e[..], [DetectEvent::AskUser { app_id, .. }] if app_id == "discord"));
        assert_eq!(tl.machine.state("discord"), DetectState::Asking);
        // No repeated prompt while waiting.
        assert!(
            tl.at(1, "discord", Some(held(TitleState::NotRequired)))
                .is_empty()
        );
        let e = tl.machine.answer("discord", Answer::Record);
        assert!(matches!(
            &e[..],
            [DetectEvent::MeetingDetected {
                policy: Policy::Ask,
                ..
            }]
        ));
        assert_eq!(tl.machine.state("discord"), DetectState::Active);
        // A second answer does nothing.
        assert!(tl.machine.answer("discord", Answer::Record).is_empty());
    }

    #[test]
    fn open_detections_list_active_and_asking_apps() {
        let mut tl = teams_and_discord_open();
        assert_eq!(
            tl.machine.open_detections(),
            [
                OpenDetection {
                    app_id: "discord".into(),
                    state: DetectState::Asking,
                    title: None,
                    policy: Policy::Ask,
                    sample: None,
                    generation: Some(1),
                },
                OpenDetection {
                    app_id: "teams".into(),
                    state: DetectState::Active,
                    title: None,
                    policy: Policy::Auto,
                    sample: None,
                    generation: None,
                },
            ]
        );
        tl.machine.dismiss("teams");
        assert_eq!(tl.machine.open_detections().len(), 1);
    }

    /// Teams (`auto`, Active) and Discord (`ask`, Asking) both on the mic.
    fn teams_and_discord_open() -> Timeline {
        let mut tl = Timeline::with_discord_ask();
        let mut map = BTreeMap::new();
        map.insert("teams".to_owned(), held(TitleState::NotRequired));
        map.insert("discord".to_owned(), held(TitleState::NotRequired));
        tl.machine.step(tl.t0, &tl.rules, &tl.overrides, &map);
        tl
    }

    fn reclassify(
        tl: &mut Timeline,
        policies: &[(&str, Policy)],
        keep: Option<&str>,
    ) -> Vec<DetectEvent> {
        tl.overrides = policies
            .iter()
            .map(|(a, p)| ((*a).to_owned(), *p))
            .collect();
        tl.machine
            .reclassify(&tl.rules, &tl.overrides, |app| Some(app) != keep)
    }

    #[test]
    fn reclassify_off_quiets_open_detections_until_release() {
        let mut tl = teams_and_discord_open();
        let events = reclassify(
            &mut tl,
            &[("teams", Policy::Off), ("discord", Policy::Off)],
            None,
        );
        assert_eq!(
            events,
            [DetectEvent::AskExpired {
                app_id: "discord".into()
            }]
        );
        assert_eq!(tl.machine.state("teams"), DetectState::Ignored);
        assert_eq!(tl.machine.state("discord"), DetectState::Ignored);
        assert!(tl.machine.open_detections().is_empty());
    }

    #[test]
    fn reclassify_ask_turns_an_auto_detection_into_a_prompt() {
        let mut tl = teams_and_discord_open();
        let events = reclassify(
            &mut tl,
            &[("teams", Policy::Ask), ("discord", Policy::Ask)],
            None,
        );
        assert!(matches!(
            &events[..],
            [DetectEvent::AskUser { app_id, .. }] if app_id == "teams"
        ));
        assert_eq!(tl.machine.state("teams"), DetectState::Asking);
        // Applying the same policies again changes nothing.
        let same = [("teams", Policy::Ask), ("discord", Policy::Ask)];
        assert!(reclassify(&mut tl, &same, None).is_empty());
        // A start the user accepted under `ask` stays.
        tl.machine.answer("discord", Answer::Record);
        assert!(reclassify(&mut tl, &same, None).is_empty());
        assert_eq!(tl.machine.state("discord"), DetectState::Active);
    }

    #[test]
    fn reclassify_auto_starts_an_asked_meeting() {
        let mut tl = teams_and_discord_open();
        let events = reclassify(&mut tl, &[("discord", Policy::Auto)], None);
        assert!(matches!(
            &events[..],
            [
                DetectEvent::AskExpired { app_id: expired },
                DetectEvent::MeetingDetected { app_id, policy: Policy::Auto, .. },
            ] if expired == "discord" && app_id == "discord"
        ));
        assert_eq!(tl.machine.state("discord"), DetectState::Active);
    }

    #[test]
    fn reclassify_leaves_unchanged_policies_and_the_recording_app() {
        let mut tl = teams_and_discord_open();
        assert!(reclassify(&mut tl, &[("discord", Policy::Ask)], None).is_empty());
        assert_eq!(tl.machine.state("teams"), DetectState::Active);
        assert_eq!(tl.machine.state("discord"), DetectState::Asking);
        // Teams is recording, so the filter excludes it even under an Off policy.
        let policies = [("teams", Policy::Off), ("discord", Policy::Ask)];
        assert!(reclassify(&mut tl, &policies, Some("teams")).is_empty());
        assert_eq!(tl.machine.state("teams"), DetectState::Active);
    }

    #[test]
    fn ask_ignored_stays_quiet_until_release_and_cooldown() {
        let mut tl = Timeline::with_discord_ask();
        assert_eq!(
            tl.at(0, "discord", Some(held(TitleState::NotRequired)))
                .len(),
            1
        );
        assert!(tl.machine.answer("discord", Answer::Ignore).is_empty());
        // Mic held until 100, released 100..140, held again from 140.
        let events = tl.run(1, 200, "discord", |t| {
            (!(100..140).contains(&t)).then(|| held(TitleState::NotRequired))
        });
        // Released 20 s at 120 → cooldown until 150 → asked again at 150.
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].0, 150);
        assert!(matches!(events[0].1, DetectEvent::AskUser { .. }));
    }

    #[test]
    fn unanswered_ask_expires() {
        let mut tl = Timeline::with_discord_ask();
        let events = tl.run(0, 60, "discord", |t| {
            (t < 10).then(|| held(TitleState::NotRequired))
        });
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1],
            (
                30,
                DetectEvent::AskExpired {
                    app_id: "discord".into()
                }
            )
        );
    }

    #[test]
    fn off_policy_never_fires() {
        let mut tl = Timeline::new();
        tl.overrides.insert("teams".into(), Policy::Off);
        assert!(
            tl.run(0, 100, "teams", |_| Some(held(TitleState::NotRequired)))
                .is_empty()
        );
        assert_eq!(tl.machine.state("teams"), DetectState::Idle);
    }

    #[test]
    fn meet_title_rules() {
        // Titles readable and matching → auto, with the title.
        let mut tl = Timeline::new();
        let e = tl.at(
            0,
            "meet",
            Some(held(TitleState::Matched("Meet - abc".into()))),
        );
        assert!(matches!(
            &e[..],
            [DetectEvent::MeetingDetected { title: Some(t), policy: Policy::Auto, .. }] if t == "Meet - abc"
        ));

        // Titles unreadable → capped at ask, even when the user chose auto.
        let mut tl = Timeline::new();
        tl.overrides.insert("meet".into(), Policy::Auto);
        let e = tl.at(0, "meet", Some(held(TitleState::Unknown)));
        assert!(matches!(&e[..], [DetectEvent::AskUser { title: None, .. }]));

        // Browser holds the mic on another site → nothing.
        let mut tl = Timeline::new();
        assert!(
            tl.run(0, 30, "meet", |_| Some(held(TitleState::NotMatched)))
                .is_empty()
        );
    }

    #[test]
    fn meet_ends_early_when_tab_closes() {
        let mut tl = Timeline::new();
        let events = tl.run(0, 120, "meet", |t| {
            Some(if t < 30 {
                held(TitleState::Matched("Meet - abc".into()))
            } else {
                // Browser window stays, title no longer Meet.
                released_with_window(TitleState::NotMatched)
            })
        });
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1],
            (50, ended("meet", EndReason::RuleNoLongerMatches))
        );
    }

    #[test]
    fn dismiss_mutes_until_release_even_after_a_rule_change() {
        // A reminder can start a recording for an app that joined early
        // and was still held silent by its app rule. Stop covers it too.
        for rule in [Policy::Auto, Policy::Ask, Policy::Off] {
            let (mut tl, _) = start_with("teams", rule, TitleState::NotRequired, None, false);
            tl.machine.dismiss("teams");
            assert!(reclassify(&mut tl, &[("teams", Policy::Auto)], None).is_empty());
            assert!(
                tl.run(1, 50, "teams", |_| Some(held(TitleState::NotRequired)))
                    .is_empty()
            );
            assert_eq!(tl.machine.state("teams"), DetectState::Ignored);
        }
    }

    #[test]
    fn events_serialize_tagged() {
        let e = DetectEvent::MeetingEnded {
            app_id: "teams".into(),
            reason: EndReason::ConfirmationTimeout,
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            json,
            r#"{"event":"meeting_ended","app_id":"teams","reason":"confirmation_timeout"}"#
        );
        assert_eq!(serde_json::from_str::<DetectEvent>(&json).unwrap(), e);
    }

    /// One poll that samples `choice` from the calendar, as the daemon does.
    fn start_with(
        app: &str,
        app_policy: Policy,
        title: TitleState,
        choice: Option<PolicyChoice>,
        config_unreadable: bool,
    ) -> (Timeline, Vec<DetectEvent>) {
        let mut tl = Timeline::new();
        tl.overrides.insert(app.into(), app_policy);
        tl.machine.set_config_unreadable(config_unreadable);
        let map = BTreeMap::from([(app.to_owned(), held(title))]);
        let events =
            tl.machine
                .step_with_event_policy(tl.t0, &tl.rules, &tl.overrides, &map, |_, _| {
                    choice.map(|choice| PolicySample {
                        choice,
                        occurrence_ids: match choice {
                            PolicyChoice::IncompleteCalendar => Vec::new(),
                            _ => vec!["synthetic-occurrence".into()],
                        },
                        detected_at: SystemTime::UNIX_EPOCH,
                    })
                });
        (tl, events)
    }

    #[test]
    fn explicit_override_replaces_the_app_rule_and_a_cap_only_lowers_it() {
        use PolicyChoice::{Cap, Override};
        for (app_policy, choice, expected) in [
            // Explicit choices go both ways.
            (Policy::Off, Override(Policy::Auto), DetectState::Active),
            (Policy::Ask, Override(Policy::Auto), DetectState::Active),
            (Policy::Off, Override(Policy::Ask), DetectState::Asking),
            (Policy::Auto, Override(Policy::Ask), DetectState::Asking),
            (Policy::Auto, Override(Policy::Off), DetectState::Ignored),
            (Policy::Off, Override(Policy::Off), DetectState::Ignored),
            // A legacy or fail-closed cap never lifts the app rule.
            (Policy::Off, Cap(Policy::Auto), DetectState::Idle),
            (Policy::Ask, Cap(Policy::Auto), DetectState::Asking),
            (Policy::Auto, Cap(Policy::Ask), DetectState::Asking),
            (Policy::Auto, Cap(Policy::Off), DetectState::Ignored),
        ] {
            let (tl, _) = start_with(
                "zoom",
                app_policy,
                TitleState::NotRequired,
                Some(choice),
                false,
            );
            assert_eq!(
                tl.machine.state("zoom"),
                expected,
                "app {app_policy:?}, calendar {choice:?}"
            );
        }
    }

    #[test]
    fn rules_for_unreadable_titles_and_config_still_cap_an_explicit_auto() {
        use PolicyChoice::Override;
        // Meet without readable titles stays at its `policy_without_titles`.
        for app_policy in [Policy::Off, Policy::Ask, Policy::Auto] {
            let (tl, events) = start_with(
                "meet",
                app_policy,
                TitleState::Unknown,
                Some(Override(Policy::Auto)),
                false,
            );
            assert_eq!(
                tl.machine.state("meet"),
                DetectState::Asking,
                "{app_policy:?}"
            );
            assert!(matches!(&events[..], [DetectEvent::AskUser { .. }]));
        }
        let (tl, _) = start_with(
            "meet",
            Policy::Off,
            TitleState::Matched("Meet - abc".into()),
            Some(Override(Policy::Auto)),
            false,
        );
        assert_eq!(tl.machine.state("meet"), DetectState::Active);
        // An unreadable `config.toml` holds an explicit auto at ask.
        let (tl, _) = start_with(
            "zoom",
            Policy::Ask,
            TitleState::NotRequired,
            Some(Override(Policy::Auto)),
            true,
        );
        assert_eq!(tl.machine.state("zoom"), DetectState::Asking);
        let (tl, _) = start_with(
            "zoom",
            Policy::Ask,
            TitleState::NotRequired,
            Some(Override(Policy::Off)),
            true,
        );
        assert_eq!(tl.machine.state("zoom"), DetectState::Ignored);
    }

    #[test]
    fn a_policy_reload_keeps_an_explicit_override_of_an_open_detection() {
        use PolicyChoice::Override;
        let (mut tl, _) = start_with(
            "zoom",
            Policy::Off,
            TitleState::NotRequired,
            Some(Override(Policy::Auto)),
            false,
        );
        assert_eq!(tl.machine.state("zoom"), DetectState::Active);
        // A policy reload keeps an explicit override above, then asks:
        // the occurrence choice decides.
        for app_policy in [Policy::Off, Policy::Ask] {
            assert!(reclassify(&mut tl, &[("zoom", app_policy)], None).is_empty());
            assert_eq!(tl.machine.state("zoom"), DetectState::Active);
        }
    }

    #[test]
    fn off_app_samples_calendar_once_per_hold_and_never_starts_at_window_edge() {
        use std::cell::Cell;
        let mut tl = Timeline::new();
        tl.overrides.insert("teams".into(), Policy::Off);
        let calls = Cell::new(0usize);
        let poll =
            |tl: &mut Timeline, secs: u64, mic: Option<Sighting>, choice: Option<PolicyChoice>| {
                let map = mic
                    .map(|s| BTreeMap::from([("teams".to_owned(), s)]))
                    .unwrap_or_default();
                tl.machine.step_with_event_policy(
                    tl.t0 + S * secs as u32,
                    &tl.rules,
                    &tl.overrides,
                    &map,
                    |_, _| {
                        calls.set(calls.get() + 1);
                        choice.map(|choice| PolicySample {
                            choice,
                            occurrence_ids: vec!["synthetic-occ".into()],
                            detected_at: SystemTime::UNIX_EPOCH,
                        })
                    },
                )
            };
        // First poll samples once; polls 2..10 stay Idle without re-sampling even
        // if an occurrence with explicit `Auto` enters its 5-min window mid-call.
        for secs in 0..10 {
            let choice = (secs >= 5).then_some(PolicyChoice::Override(Policy::Auto));
            let events = poll(&mut tl, secs, Some(held(TitleState::NotRequired)), choice);
            assert!(events.is_empty(), "sec {secs}: {events:?}");
            assert_eq!(tl.machine.state("teams"), DetectState::Idle);
        }
        assert_eq!(calls.get(), 1);
        assert!(!tl.machine.has_open_apps());

        // Releasing past debounce resets back to Idle, so a new call samples fresh
        // (and respects an explicit Override(Off) with one sample too).
        for secs in 10..=35 {
            assert!(poll(&mut tl, secs, None, None).is_empty());
        }
        let events = poll(
            &mut tl,
            36,
            Some(held(TitleState::NotRequired)),
            Some(PolicyChoice::Override(Policy::Off)),
        );
        assert!(events.is_empty());
        assert_eq!(calls.get(), 2);
        assert!(
            poll(
                &mut tl,
                37,
                Some(held(TitleState::NotRequired)),
                Some(PolicyChoice::Override(Policy::Auto)),
            )
            .is_empty()
        );
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn event_exclusion_outlives_app_reload_and_calendar_window() {
        for choice in [
            PolicyChoice::Override(Policy::Off),
            PolicyChoice::Cap(Policy::Off),
        ] {
            let (mut tl, events) = start_with(
                "zoom",
                Policy::Off,
                TitleState::NotRequired,
                Some(choice),
                false,
            );
            assert!(events.is_empty());
            assert!(reclassify(&mut tl, &[("zoom", Policy::Auto)], None).is_empty());
            // The occurrence has ended, but the same call still holds the mic.
            assert!(
                tl.at(3600, "zoom", Some(held(TitleState::NotRequired)))
                    .is_empty()
            );
            assert_eq!(tl.machine.state("zoom"), DetectState::Ignored);
        }
    }

    #[test]
    fn off_held_app_rearms_when_app_rule_upgrades_to_auto() {
        let (mut tl, initial) = start_with(
            "teams",
            Policy::Off,
            TitleState::NotRequired,
            Some(PolicyChoice::Cap(Policy::Auto)),
            false,
        );
        assert!(initial.is_empty());
        assert!(tl.machine.is_off_held("teams"));
        let map = BTreeMap::from([("teams".to_owned(), held(TitleState::NotRequired))]);
        assert!(reclassify(&mut tl, &[("teams", Policy::Auto)], Some("teams")).is_empty());
        assert!(
            tl.machine
                .step_with_event_policy(tl.t0, &tl.rules, &tl.overrides, &map, |_, _| {
                    panic!("settings leave the recording app's detection alone")
                })
                .is_empty()
        );
        // Upgrading the app rule lets the next qualifying poll detect it.
        assert!(reclassify(&mut tl, &[("teams", Policy::Auto)], None).is_empty());
        let events = tl.machine.step_with_event_policy(
            tl.t0 + S,
            &tl.rules,
            &tl.overrides,
            &map,
            |_, held| held.cloned(),
        );
        assert!(matches!(&events[..], [DetectEvent::MeetingDetected { .. }]));
    }

    #[test]
    fn off_held_cannot_borrow_a_later_occurrences_auto_override() {
        let (mut tl, _) = start_with(
            "teams",
            Policy::Off,
            TitleState::NotRequired,
            Some(PolicyChoice::Cap(Policy::Auto)),
            false,
        );
        tl.machine.update_off_held(
            "teams",
            &["next".into()],
            Some(PolicyChoice::Override(Policy::Auto)),
        );
        let sightings = BTreeMap::from([("teams".into(), held(TitleState::NotRequired))]);
        let events = tl.machine.step_with_event_policy(
            tl.t0 + S * 3600,
            &tl.rules,
            &tl.overrides,
            &sightings,
            |_, _| {
                Some(PolicySample {
                    choice: PolicyChoice::Override(Policy::Auto),
                    occurrence_ids: vec!["next".into()],
                    detected_at: SystemTime::UNIX_EPOCH + S * 3600,
                })
            },
        );
        assert!(events.is_empty());
        assert!(tl.machine.is_off_held("teams"));
    }

    #[test]
    fn off_held_clear_restores_a_pending_app_rule_in_either_order() {
        for rule_first in [true, false] {
            let (mut tl, _) = start_with(
                "teams",
                Policy::Off,
                TitleState::NotRequired,
                Some(PolicyChoice::Cap(Policy::Auto)),
                false,
            );
            if rule_first {
                assert!(reclassify(&mut tl, &[("teams", Policy::Ask)], None).is_empty());
            }
            tl.machine.update_off_held(
                "teams",
                &["synthetic-occurrence".into()],
                Some(PolicyChoice::Override(Policy::Auto)),
            );
            if !rule_first {
                assert!(reclassify(&mut tl, &[("teams", Policy::Ask)], None).is_empty());
            }
            tl.machine
                .update_off_held("teams", &["synthetic-occurrence".into()], None);
            assert_eq!(tl.machine.pending_rearm("teams"), Some(&Rearm::AppRule));
            let sightings = BTreeMap::from([("teams".into(), held(TitleState::NotRequired))]);
            let events = tl.machine.step_with_event_policy(
                tl.t0 + S,
                &tl.rules,
                &tl.overrides,
                &sightings,
                |_, held| held.cloned(),
            );
            assert!(matches!(&events[..], [DetectEvent::AskUser { .. }]));
        }
    }

    /// A doubt when the hold began lasts, also when its meeting is gone. The calendar can
    /// only tighten it.
    #[test]
    fn off_held_keeps_a_calendar_doubt_after_an_app_rule_upgrade() {
        use PolicyChoice::{Cap, IncompleteCalendar, Override};
        let (ask, doubt) = (Cap(Policy::Ask), IncompleteCalendar);
        for (held_under, now, asks) in [
            (ask, None, true),
            (doubt, None, true),
            (Cap(Policy::Auto), None, true),
            (ask, Some(Cap(Policy::Auto)), true),
            (doubt, Some(Override(Policy::Auto)), true),
            (ask, Some(Cap(Policy::Off)), false),
            (doubt, Some(Override(Policy::Off)), false),
        ] {
            let title = TitleState::NotRequired;
            let (mut tl, events) =
                start_with("zoom", Policy::Off, title.clone(), Some(held_under), false);
            assert!(events.is_empty());
            assert!(tl.machine.is_off_held("zoom"));
            assert!(reclassify(&mut tl, &[("zoom", Policy::Auto)], None).is_empty());

            let map = BTreeMap::from([("zoom".into(), held(title))]);
            let events = tl.machine.step_with_event_policy(
                tl.t0 + S * 3600,
                &tl.rules,
                &tl.overrides,
                &map,
                |_, held| {
                    let held = held.unwrap();
                    assert_eq!(held.choice, held_under);
                    now.map(|choice| PolicySample {
                        choice,
                        ..held.clone()
                    })
                },
            );
            let asked = matches!(&events[..], [DetectEvent::AskUser { .. }]);
            assert_eq!(asked, asks, "{held_under:?} {now:?}");
            assert_eq!(events.len(), usize::from(asks));
        }
    }

    #[test]
    fn stop_cancels_pending_occurrence_rearm() {
        let (mut tl, _) = start_with("zoom", Policy::Off, TitleState::NotRequired, None, false);
        tl.machine.update_off_held(
            "zoom",
            &["synthetic-occurrence".into()],
            Some(PolicyChoice::Override(Policy::Auto)),
        );
        tl.machine.dismiss("zoom");
        assert_eq!(tl.machine.state("zoom"), DetectState::Ignored);
        assert_eq!(tl.machine.pending_rearm("zoom"), None);
        let sightings = BTreeMap::from([("zoom".into(), held(TitleState::NotRequired))]);
        let events = tl.machine.step_with_event_policy(
            tl.t0 + S,
            &tl.rules,
            &tl.overrides,
            &sightings,
            |_, _| panic!("Stop must prevent sampling while the app holds the mic"),
        );
        assert!(events.is_empty());
    }

    #[test]
    fn off_held_survives_nonmatching_title_while_mic_remains_held() {
        use std::cell::Cell;
        let mut tl = Timeline::new();
        tl.overrides.insert("meet".into(), Policy::Off);
        let calls = Cell::new(0usize);
        let poll =
            |tl: &mut Timeline, secs: u64, title: TitleState, choice: Option<PolicyChoice>| {
                let map = BTreeMap::from([("meet".to_owned(), held(title))]);
                tl.machine.step_with_event_policy(
                    tl.t0 + S * secs as u32,
                    &tl.rules,
                    &tl.overrides,
                    &map,
                    |_, _| {
                        calls.set(calls.get() + 1);
                        choice.map(|choice| PolicySample {
                            choice,
                            occurrence_ids: vec!["synthetic-occ".into()],
                            detected_at: SystemTime::UNIX_EPOCH,
                        })
                    },
                )
            };
        assert!(poll(&mut tl, 0, TitleState::Matched("Meet - a".into()), None).is_empty());
        assert!(tl.machine.is_off_held("meet"));
        assert_eq!(calls.get(), 1);
        // Switching tabs while holding the mic for past debounce (> 20 s) must NOT rearm OffHeld.
        for secs in 1..=25 {
            assert!(poll(&mut tl, secs, TitleState::NotMatched, None).is_empty());
            assert!(tl.machine.is_off_held("meet"));
        }
        assert!(
            poll(
                &mut tl,
                26,
                TitleState::Matched("Meet - a".into()),
                Some(PolicyChoice::Override(Policy::Auto)),
            )
            .is_empty()
        );
        assert_eq!(calls.get(), 1);
        assert!(tl.machine.is_off_held("meet"));
    }

    #[test]
    fn explicit_auto_respects_the_implicit_title_cap_until_a_match() {
        for policy in ["ask", "off"] {
            let mut tl = Timeline::new();
            tl.rules
                .apply_override(
                    &format!(
                        r#"
[[apps]]
id = "teams"
name = "Teams"
bundle_ids = ["synthetic.teams"]
title_patterns = ["*sync*"]
policy = "{policy}"
"#
                    ),
                    "test",
                )
                .unwrap();
            let mut poll = |at, title| {
                let map = BTreeMap::from([("teams".to_owned(), held(title))]);
                tl.machine
                    .step_with_event_policy(at, &tl.rules, &tl.overrides, &map, |_, _| {
                        Some(PolicySample {
                            choice: PolicyChoice::Override(Policy::Auto),
                            occurrence_ids: vec!["synthetic-occurrence".into()],
                            detected_at: SystemTime::UNIX_EPOCH,
                        })
                    })
            };
            let events = poll(tl.t0, TitleState::Unknown);
            if policy == "ask" {
                assert!(matches!(&events[..], [DetectEvent::AskUser { .. }]));
            } else {
                assert!(events.is_empty());
                let events = poll(tl.t0 + S, TitleState::Matched("Team sync".into()));
                assert!(matches!(&events[..], [DetectEvent::MeetingDetected { .. }]));
            }
        }
    }

    #[test]
    fn unknown_title_with_policy_without_titles_off_evaluates_when_title_matches() {
        use std::cell::Cell;
        for app_policy in [Policy::Auto, Policy::Ask] {
            let mut tl = Timeline::new();
            tl.rules
                .apply_override(
                    r#"
[[apps]]
id = "slack"
name = "Slack huddle"
bundle_ids = ["com.tinyspeck.slackmacgap"]
title_patterns = ["*huddle*"]
policy = "auto"
policy_without_titles = "off"
"#,
                    "test",
                )
                .unwrap();
            tl.overrides.insert("slack".into(), app_policy);
            let calls = Cell::new(0usize);
            let poll = |tl: &mut Timeline, secs: u64, title: TitleState| {
                let map = BTreeMap::from([("slack".to_owned(), held(title))]);
                tl.machine.step_with_event_policy(
                    tl.t0 + S * secs as u32,
                    &tl.rules,
                    &tl.overrides,
                    &map,
                    |_, _| {
                        calls.set(calls.get() + 1);
                        None
                    },
                )
            };
            // While titles are unknown, stay Idle without latching OffHeld or sampling calendar.
            assert!(poll(&mut tl, 0, TitleState::Unknown).is_empty());
            assert!(!tl.machine.is_off_held("slack"));
            assert_eq!(calls.get(), 0);
            // Once a matching title arrives in the same mic hold, evaluate normally.
            let events = poll(&mut tl, 1, TitleState::Matched("Team huddle".into()));
            assert_eq!(calls.get(), 1);
            if app_policy == Policy::Auto {
                assert!(matches!(&events[..], [DetectEvent::MeetingDetected { .. }]));
            } else {
                assert!(matches!(&events[..], [DetectEvent::AskUser { .. }]));
            }
        }
    }

    #[test]
    fn has_open_apps_excludes_ignored_state() {
        let mut tl = Timeline::new();
        tl.overrides.insert("zoom".into(), Policy::Ask);
        let sighting = Sighting {
            mic_held: true,
            bundle_id: Some("us.zoom.xos".into()),
            has_windows: true,
            title: TitleState::NotRequired,
        };
        let map = BTreeMap::from([("zoom".to_owned(), sighting)]);
        let events = tl.machine.step(tl.t0, &tl.rules, &tl.overrides, &map);
        assert!(matches!(&events[..], [DetectEvent::AskUser { .. }]));
        assert!(
            tl.machine.has_open_apps(),
            "Asking requires window tracking"
        );
        tl.machine.answer("zoom", Answer::Ignore);
        assert_eq!(tl.machine.state("zoom"), DetectState::Ignored);
        assert!(
            !tl.machine.has_open_apps(),
            "Ignored only watches mic_held and must not force 1 Hz OS window reads"
        );
    }

    #[test]
    fn asking_generation_advances_on_each_prompt_and_clears_when_not_asking() {
        let mut tl = Timeline::new();
        tl.overrides.insert("zoom".into(), Policy::Ask);
        assert_eq!(tl.machine.asking_generation("zoom"), None);

        // Call 1 asks -> generation 1.
        let e1 = tl.at(0, "zoom", Some(held(TitleState::NotRequired)));
        assert!(matches!(&e1[..], [DetectEvent::AskUser { .. }]));
        let gen1 = tl.machine.asking_generation("zoom").expect("gen 1");

        // Call 1 ends after debounce -> AskExpired, generation clears.
        let _ = tl.at(10, "zoom", None);
        let exp = tl.at(30, "zoom", None);
        assert!(matches!(&exp[..], [DetectEvent::AskExpired { .. }]));
        assert_eq!(tl.machine.asking_generation("zoom"), None);

        // Cooldown passes -> Call 2 asks -> strictly distinct generation 2.
        let e2 = tl.at(65, "zoom", Some(held(TitleState::NotRequired)));
        assert!(matches!(&e2[..], [DetectEvent::AskUser { .. }]));
        let gen2 = tl.machine.asking_generation("zoom").expect("gen 2");
        assert_ne!(gen1, gen2);

        // Reclassify Asking -> Auto clears generation; Auto -> Ask issues generation 3.
        tl.overrides.insert("zoom".into(), Policy::Auto);
        let _ = tl.machine.reclassify(&tl.rules, &tl.overrides, |_| true);
        assert_eq!(tl.machine.asking_generation("zoom"), None);
        tl.overrides.insert("zoom".into(), Policy::Ask);
        let _ = tl.machine.reclassify(&tl.rules, &tl.overrides, |_| true);
        let gen3 = tl.machine.asking_generation("zoom").expect("gen 3");
        assert_ne!(gen2, gen3);
        assert_ne!(gen1, gen3);
    }
}
