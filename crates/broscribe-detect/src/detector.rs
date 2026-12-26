//! The poller the daemon drives (about once per second): reads mic users and
//! windows through the platform traits and feeds the state machine.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant, SystemTime};

use broscribe_platform::{MicUsageMonitor, MicUser, Result, WindowInfo, WindowInspector};

use crate::browser;
use crate::machine::{
    Answer, DetectEvent, DetectState, DetectionMachine, OpenDetection, PolicyChoice, PolicySample,
    Rearm,
};
use crate::observe::{Sighting, observe};
use crate::rules::{DetectRules, Policy, PolicyOverrides};

/// Time source, so tests can drive the detector with a fake clock. Both
/// readings come from the same source, so a consumer can compare them to
/// notice sleep, missed polls and wall-clock adjustments.
pub trait Clock: Send + Sync {
    /// Monotonic time.
    fn now(&self) -> Instant;
    /// Host wall-clock time (`SystemTime`, which readers also stamp with).
    fn wall(&self) -> SystemTime;
}

/// One reading of a [`Clock`]: monotonic and wall time together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockReading {
    pub mono: Instant,
    pub wall: SystemTime,
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// What one successful poll saw: per-app sightings (absent apps missing)
/// and when, by the detector's clock.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    pub at: ClockReading,
    /// When the mic users were read, before inspecting windows.
    mic_sampled_at: Instant,
    pub sightings: BTreeMap<String, Sighting>,
}

/// Meeting detection for the daemon. Call [`poll`](Self::poll) every
/// [`POLL_INTERVAL`](Self::POLL_INTERVAL) and act on the returned events.
pub struct Detector {
    rules: DetectRules,
    policies: PolicyOverrides,
    machine: DetectionMachine,
    mic: Box<dyn MicUsageMonitor>,
    windows: Box<dyn WindowInspector>,
    clock: Box<dyn Clock>,
    meeting_app_on_mic: bool,
    /// Apps whose windows are read on every poll even when no detection is
    /// open (a recording bound to them watches for its call's end).
    watched: BTreeSet<String>,
    /// The browsers on the mic, and those told about with when each last held it.
    browsers: Vec<(&'static str, MicUser)>,
    told: BTreeMap<&'static str, Instant>,
    /// The windows the last poll read, if it did, for [`Self::browser_call`].
    seen_windows: Option<Vec<WindowInfo>>,
    /// The last successful poll; cleared by a failed one.
    last: Option<Observation>,
}

impl Detector {
    pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

    pub fn new(
        rules: DetectRules,
        mic: Box<dyn MicUsageMonitor>,
        windows: Box<dyn WindowInspector>,
        clock: Box<dyn Clock>,
    ) -> Self {
        Self {
            rules,
            policies: PolicyOverrides::new(),
            machine: DetectionMachine::new(),
            mic,
            windows,
            clock,
            meeting_app_on_mic: false,
            watched: BTreeSet::new(),
            browsers: Vec::new(),
            told: BTreeMap::new(),
            seen_windows: None,
            last: None,
        }
    }

    pub fn rules(&self) -> &DetectRules {
        &self.rules
    }

    /// The loaded app policy before any window evidence or occurrence cap.
    pub fn configured_policy(&self, app: &str) -> Option<Policy> {
        let rule = self.rules.app(app)?;
        Some(self.policies.get(app).copied().unwrap_or(rule.policy))
    }

    /// Replaces the rules (e.g. after the user edited `detect.toml`); state
    /// of apps that remain is kept, and removed `Asking` states expire.
    #[must_use]
    pub fn set_rules(&mut self, rules: DetectRules) -> Vec<DetectEvent> {
        self.rules = rules;
        self.machine.prune_removed(&self.rules)
    }

    /// Per-app policies from settings (`broscribe detect policy`). Open
    /// detections whose policy changed are reclassified (see
    /// [`DetectionMachine::reclassify`]), except `recording`'s, whose
    /// recording runs; act on the returned events as on [`poll`](Self::poll)'s.
    ///
    /// `config_unreadable`: `policies` is the fail-safe cap for a `config.toml`
    /// that does not load, which also holds explicit occurrence choices at `ask`.
    #[must_use]
    pub fn set_policies(
        &mut self,
        policies: PolicyOverrides,
        recording: Option<&str>,
        config_unreadable: bool,
    ) -> Vec<DetectEvent> {
        self.policies = policies;
        self.machine.set_config_unreadable(config_unreadable);
        self.machine
            .reclassify(&self.rules, &self.policies, |app| Some(app) != recording)
    }

    pub fn config_unreadable(&self) -> bool {
        self.machine.config_unreadable()
    }

    pub fn state(&self, app_id: &str) -> DetectState {
        self.machine.state(app_id)
    }

    /// Whether `app_id` is currently latched quiet for an ongoing mic hold.
    pub fn is_off_held(&self, app_id: &str) -> bool {
        self.machine.is_off_held(app_id)
    }

    /// Why a quiet microphone hold may start recording on a later poll.
    pub fn pending_rearm(&self, app_id: &str) -> Option<&Rearm> {
        self.machine.pending_rearm(app_id)
    }

    /// Apply a saved policy to a uniquely matched, still-latched hold.
    pub fn update_off_held(
        &mut self,
        app_id: &str,
        occurrence: &[String],
        choice: Option<PolicyChoice>,
    ) {
        self.machine.update_off_held(app_id, occurrence, choice);
    }

    /// Apps whose meeting is detected or asked about.
    pub fn open_detections(&self) -> Vec<OpenDetection> {
        self.machine.open_detections()
    }

    /// Whether a rule-matched meeting app held the mic at the last poll,
    /// whatever its policy or detection state.
    pub fn meeting_app_on_mic(&self) -> bool {
        self.meeting_app_on_mic
    }

    /// A reading of the detector's clock (also used to time reader
    /// evidence, so polls and observations share one clock).
    pub fn reading(&self) -> ClockReading {
        ClockReading {
            mono: self.clock.now(),
            wall: self.clock.wall(),
        }
    }

    /// Apps whose windows every poll reads, whatever their detection state.
    pub fn set_watched(&mut self, apps: impl IntoIterator<Item = String>) {
        self.watched = apps.into_iter().collect();
    }

    /// The last successful poll's observation (`None` after a failed one).
    pub fn last_observation(&self) -> Option<&Observation> {
        self.last.as_ref()
    }

    /// [`Self::last_observation`] while its microphone reading is recent
    /// enough to act on between polls.
    pub fn recent_observation(&self) -> Option<&Observation> {
        self.last.as_ref().filter(|last| {
            self.clock
                .now()
                .saturating_duration_since(last.mic_sampled_at)
                <= Self::POLL_INTERVAL * 3
        })
    }

    /// `app_id`'s sighting at the last successful poll (absent when it
    /// neither held the mic nor showed a window); `None` without a poll or
    /// for an app the rules do not know.
    pub fn sighting(&self, app_id: &str) -> Option<Sighting> {
        let rule = self.rules.app(app_id)?;
        let last = self.last.as_ref()?;
        Some(
            last.sightings
                .get(app_id)
                .cloned()
                .unwrap_or_else(|| Sighting::absent(rule)),
        )
    }

    /// Apps that, at the last successful poll, held the mic with a rule
    /// that does not rule them out: `(app_id, display name)`, by ID.
    pub fn candidates(&self) -> Vec<(String, String)> {
        let Some(last) = self.last.as_ref() else {
            return Vec::new();
        };
        last.sightings
            .iter()
            .filter(|(_, s)| s.should_start())
            .filter_map(|(id, _)| self.rules.app(id).map(|r| (r.id.clone(), r.name.clone())))
            .collect()
    }

    /// One observation: mic users always; windows only when a meeting app
    /// holds the mic, a detection is open (to confirm its end) or an app is
    /// watched. A failure clears the last observation.
    pub fn poll(&mut self) -> Result<Vec<DetectEvent>> {
        self.poll_with_event_policy(|_, _, _| Some((PolicyChoice::Cap(Policy::Auto), Vec::new())))
    }

    /// Non-blocking fast path when no apps are open or watched and the mic
    /// monitor has a fresh non-blocking idle cache hit. Returns `None` when a
    /// blocking [`poll_with_event_policy`](Self::poll_with_event_policy) is
    /// required.
    pub fn try_poll_idle(&mut self) -> Option<Result<Vec<DetectEvent>>> {
        if self.machine.has_open_apps() || !self.watched.is_empty() {
            return None;
        }
        let users = match self.mic.try_mic_users_nonblocking()? {
            Ok(users) if users.is_empty() => users,
            Ok(_) => return None,
            Err(error) => {
                self.last = None;
                return Some(Err(error));
            }
        };
        debug_assert!(users.is_empty());
        let mic_sampled_at = self.clock.now();
        self.hold_browsers(mic_sampled_at, &users);
        self.meeting_app_on_mic = false;
        let sightings = BTreeMap::new();
        let at = self.reading();
        let events = self.machine.step_with_event_policy(
            at.mono,
            &self.rules,
            &self.policies,
            &sightings,
            |_, _| None,
        );
        self.last = Some(Observation {
            at,
            mic_sampled_at,
            sightings,
        });
        Some(Ok(events))
    }

    /// Resolve the calendar's say on a new meeting when an app holds the mic
    /// with a matching rule, with the IDs of any occurrence linked at that time.
    /// Both remain with the detection through policy reloads. It is asked again with the
    /// sample of a quiet hold when the app's rule rearms that; `None`: nothing new.
    pub fn poll_with_event_policy(
        &mut self,
        mut event_policy: impl FnMut(
            &str,
            ClockReading,
            Option<&PolicySample>,
        ) -> Option<(PolicyChoice, Vec<String>)>,
    ) -> Result<Vec<DetectEvent>> {
        self.last = None;
        let users = self.mic.mic_users()?;
        let mic_sampled_at = self.clock.now();
        self.hold_browsers(mic_sampled_at, &users);
        let any_app_on_mic = users.iter().any(|u| {
            self.rules
                .resolve_app_bundle(u)
                .is_some_and(|b| self.rules.app_for_bundle(&b).is_some())
        });
        self.meeting_app_on_mic = any_app_on_mic;
        let read = any_app_on_mic || self.machine.has_open_apps() || !self.watched.is_empty();
        let windows = if read {
            match self.windows.windows() {
                Ok(windows) => windows,
                // Wayland and other explicitly unavailable inspectors still
                // permit mic/app detection with the rule's unknown-title cap.
                Err(broscribe_platform::Error::Unsupported(_)) => Vec::new(),
                Err(error) => return Err(error),
            }
        } else {
            Vec::new()
        };
        let sightings = observe(&self.rules, &users, &windows);
        self.seen_windows = read.then_some(windows);
        let at = self.reading();
        let events = self.machine.step_with_event_policy(
            at.mono,
            &self.rules,
            &self.policies,
            &sightings,
            |app, known| {
                let (choice, occurrence_ids) = event_policy(app, at, known)?;
                Some(PolicySample {
                    choice,
                    occurrence_ids,
                    detected_at: at.wall,
                })
            },
        );
        self.last = Some(Observation {
            at,
            mic_sampled_at,
            sightings,
        });
        Ok(events)
    }

    /// Follows the browsers on the microphone. One is forgotten only once it is
    /// off it for the release debounce, never while it is on it.
    fn hold_browsers(&mut self, now: Instant, users: &[MicUser]) {
        let browser = |user: &MicUser| Some((browser::browser(&self.rules, user)?, user.clone()));
        self.browsers = users.iter().filter_map(browser).collect();
        for (name, _) in &self.browsers {
            self.told.entry(name).and_modify(|held| *held = now);
        }
        let debounce = self.rules.timing().mic_release_debounce;
        let since = |held: Instant| now.saturating_duration_since(held);
        self.told
            .retain(|_, held| *held == now || since(*held) < debounce);
    }

    /// The call to tell the user about after a poll, as its app and the name of
    /// the browser: once while that browser holds the microphone. Detection
    /// never sees any of it. A window read of its own, which `on` allows, may fail.
    pub fn browser_call(
        &mut self,
        recording: bool,
        on: impl FnOnce() -> bool,
    ) -> Option<(&'static str, &'static str)> {
        let seen = self.seen_windows.take();
        let now = self.last.as_ref()?.mic_sampled_at;
        self.browsers
            .retain(|(name, _)| !self.told.contains_key(name));
        // The `meet` rule keeps its calls. A recording bound to a call uses nothing up.
        let meet = self.machine.state("meet") != DetectState::Idle || self.is_off_held("meet");
        if meet || !self.watched.is_empty() {
            return None;
        }
        // Any other recording may be of their call: they count as told, unread.
        if recording {
            let told = self.browsers.iter().map(|(name, _)| (*name, now));
            self.told.extend(told);
        }
        if recording || self.browsers.is_empty() || !on() {
            return None;
        }
        let windows = match seen {
            Some(windows) => windows,
            None => self.windows.windows().ok()?,
        };
        let wanted = |app: &str| self.configured_policy(app) != Some(Policy::Off);
        let call = self.browsers.iter().find_map(|(name, user)| {
            Some((browser::call((name, user), &windows, wanted)?, *name))
        })?;
        self.told.insert(call.1, now);
        Some(call)
    }

    /// See [`DetectionMachine::resample`].
    pub fn resample(
        &mut self,
        judged: impl Fn(&str) -> bool,
        answers: impl Fn(&str, &[String]) -> bool,
        read: impl Fn(&str, &PolicySample) -> Option<(PolicyChoice, Vec<String>)>,
    ) -> Vec<DetectEvent> {
        self.machine.resample(&judged, answers, read);
        self.machine.reclassify(&self.rules, &self.policies, judged)
    }

    /// The open calls as [`resample`](Self::resample) would leave them now, to show them. The
    /// calls themselves only learn the IDs of copies that have joined their meeting.
    pub fn outlook(
        &mut self,
        judged: impl Fn(&str) -> bool,
        read: impl Fn(&str, &PolicySample) -> Option<(PolicyChoice, Vec<String>)>,
    ) -> Vec<OpenDetection> {
        let learn = |app: &str, call: &PolicySample| {
            let known = !call.occurrence_ids.is_empty();
            let (_, ids) = known.then(|| read(app, call))??;
            Some((call.choice, ids))
        };
        self.machine.resample(&judged, |_, _| false, learn);
        let mut machine = self.machine.clone();
        machine.resample(&judged, |_, _| false, read);
        machine.reclassify(&self.rules, &self.policies, judged);
        machine.open_detections()
    }

    /// The user's Record / Ignore answer for `app_id`.
    pub fn answer(&mut self, app_id: &str, answer: Answer) -> Vec<DetectEvent> {
        self.machine.answer(app_id, answer)
    }

    /// A reminder can start a recording while another browser tab is
    /// visible. Stop must cover that mic hold even with no matching title.
    pub fn dismiss(&mut self, app_id: &str) {
        let mic_held = self
            .recent_observation()
            .and_then(|last| last.sightings.get(app_id))
            .is_some_and(|s| s.mic_held);
        self.machine.dismiss_with_mic(app_id, mic_held);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use broscribe_platform::fakes::{FakeMicUsageMonitor, FakeWindowInspector};
    use broscribe_platform::{MicUser, WindowInfo};

    use super::*;
    use crate::FakeClock;
    use crate::machine::EndReason;

    struct SharedMic(Arc<FakeMicUsageMonitor>);

    impl MicUsageMonitor for SharedMic {
        fn mic_users(&self) -> Result<Vec<MicUser>> {
            self.0.mic_users()
        }
    }

    struct SharedClock(Arc<FakeClock>);

    impl Clock for SharedClock {
        fn now(&self) -> Instant {
            self.0.now()
        }

        fn wall(&self) -> SystemTime {
            self.0.wall()
        }
    }

    struct UnavailableWindows(bool);

    impl WindowInspector for UnavailableWindows {
        fn windows(&self) -> Result<Vec<WindowInfo>> {
            if self.0 {
                Err(broscribe_platform::Error::Unsupported("Wayland".into()))
            } else {
                Err(broscribe_platform::Error::Internal(
                    "inspection failed".into(),
                ))
            }
        }
    }

    #[test]
    fn unsupported_windows_preserve_detection_and_release() {
        let mic = Arc::new(FakeMicUsageMonitor::default());
        let clock = Arc::new(FakeClock::new());
        let mut detector = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(SharedMic(mic.clone())),
            Box::new(UnavailableWindows(true)),
            Box::new(SharedClock(clock.clone())),
        );
        mic.set(vec![MicUser {
            pid: 7,
            bundle_id: Some("chrome".into()),
            ..Default::default()
        }]);
        assert!(matches!(
            &detector.poll().unwrap()[..],
            [DetectEvent::AskUser { app_id, title: None, .. }] if app_id == "meet"
        ));
        detector.answer("meet", Answer::Record);
        mic.set(Vec::new());
        detector.poll().unwrap();
        clock.advance(Duration::from_secs(21));
        assert!(matches!(
            &detector.poll().unwrap()[..],
            [DetectEvent::MeetingEnded { app_id, .. }] if app_id == "meet"
        ));
    }

    #[test]
    fn operational_window_errors_are_not_suppressed() {
        let mic = FakeMicUsageMonitor::default();
        mic.set(vec![MicUser {
            pid: 7,
            bundle_id: Some("us.zoom.xos".into()),
            ..Default::default()
        }]);
        let mut detector = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(mic),
            Box::new(UnavailableWindows(false)),
            Box::new(FakeClock::new()),
        );
        assert!(matches!(
            detector.poll(),
            Err(broscribe_platform::Error::Internal(_))
        ));
    }

    #[test]
    fn stop_while_another_tab_is_visible_only_mutes_a_held_mic() {
        for held in [true, false] {
            let mic = Arc::new(FakeMicUsageMonitor::default());
            let browser = MicUser {
                pid: 7,
                bundle_id: Some("com.google.Chrome".into()),
                ..Default::default()
            };
            let tab = |title: &str| {
                Box::new(FakeWindowInspector {
                    windows: vec![WindowInfo {
                        pid: 7,
                        app: "Browser".into(),
                        bundle_id: browser.bundle_id.clone(),
                        title: Some(title.into()),
                    }],
                })
            };
            let mut detector = Detector::new(
                DetectRules::builtin().unwrap(),
                Box::new(SharedMic(mic.clone())),
                tab("Inbox"),
                Box::new(FakeClock::new()),
            );
            if held {
                mic.set(vec![browser.clone()]);
            }
            assert!(detector.poll().unwrap().is_empty());
            assert_eq!(detector.state("meet"), DetectState::Idle);
            detector.dismiss("meet");
            // Returning to Meet after Stop is not a new call on the same hold.
            mic.set(vec![browser.clone()]);
            detector.windows = tab("Meet - Sync");
            let events = detector.poll().unwrap();
            assert_eq!(events.is_empty(), held);
        }
    }

    #[test]
    fn slow_window_inspection_does_not_refresh_mic_evidence_for_stop() {
        struct SlowWindows(Arc<FakeClock>);

        impl WindowInspector for SlowWindows {
            fn windows(&self) -> Result<Vec<WindowInfo>> {
                self.0.advance(Detector::POLL_INTERVAL * 4);
                Ok(vec![WindowInfo {
                    pid: 7,
                    app: "Browser".into(),
                    bundle_id: Some("com.google.Chrome".into()),
                    title: Some("Inbox".into()),
                }])
            }
        }

        let clock = Arc::new(FakeClock::new());
        let mic = FakeMicUsageMonitor::new(vec![MicUser {
            pid: 7,
            bundle_id: Some("com.google.Chrome".into()),
            ..Default::default()
        }]);
        let mut detector = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(mic),
            Box::new(SlowWindows(clock.clone())),
            Box::new(SharedClock(clock.clone())),
        );
        assert!(detector.poll().unwrap().is_empty());
        assert_eq!(detector.last_observation().unwrap().at.mono, clock.now());
        detector.dismiss("meet");
        assert_eq!(detector.state("meet"), DetectState::Idle);
    }

    #[test]
    fn zoom_meeting_through_fakes() {
        let mic = Arc::new(FakeMicUsageMonitor::default());
        let clock = Arc::new(FakeClock::new());
        let windows = FakeWindowInspector {
            windows: vec![WindowInfo {
                pid: 7,
                app: "Zoom".into(),
                bundle_id: Some("us.zoom.xos".into()),
                title: None,
            }],
        };
        let mut detector = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(SharedMic(mic.clone())),
            Box::new(windows),
            Box::new(SharedClock(clock.clone())),
        );
        assert!(detector.poll().unwrap().is_empty());

        mic.set(vec![MicUser {
            pid: 8,
            bundle_id: Some("us.zoom.CptHost".into()),
            responsible_pid: Some(7),
            responsible_bundle_id: Some("us.zoom.xos".into()),
        }]);
        let events = detector.poll().unwrap();
        assert!(matches!(
            &events[..],
            [DetectEvent::MeetingDetected { app_id, .. }] if app_id == "zoom"
        ));

        mic.set(Vec::new());
        let mut ended = Vec::new();
        for _ in 0..70 {
            clock.advance(Detector::POLL_INTERVAL);
            ended.extend(detector.poll().unwrap());
        }
        // The Zoom window stays, so the end waits for the 60 s confirmation.
        assert_eq!(
            ended,
            [DetectEvent::MeetingEnded {
                app_id: "zoom".into(),
                reason: EndReason::ConfirmationTimeout
            }]
        );
        assert_eq!(detector.state("zoom"), DetectState::Cooldown);
    }

    /// A recording bound to an app keeps its windows read after the
    /// detection left `Active`; candidates are the apps on the mic now, and
    /// a failed poll leaves no observation to act on.
    #[test]
    fn watched_apps_candidates_and_failed_polls() {
        let mic = Arc::new(FakeMicUsageMonitor::default());
        let zoom_window = WindowInfo {
            pid: 7,
            app: "Zoom".into(),
            bundle_id: Some("us.zoom.xos".into()),
            title: None,
        };
        let mut detector = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(SharedMic(mic.clone())),
            Box::new(FakeWindowInspector {
                windows: vec![zoom_window],
            }),
            Box::new(FakeClock::new()),
        );
        assert!(detector.last_observation().is_none());
        detector.poll().unwrap();
        // Nothing holds the mic and nothing is open: windows were not read.
        assert!(!detector.sighting("zoom").unwrap().has_windows);
        assert!(detector.candidates().is_empty());
        detector.set_watched(["zoom".to_owned()]);
        detector.poll().unwrap();
        assert!(detector.sighting("zoom").unwrap().has_windows);
        mic.set(vec![MicUser {
            pid: 7,
            bundle_id: Some("us.zoom.xos".into()),
            ..Default::default()
        }]);
        detector.poll().unwrap();
        assert_eq!(
            detector
                .candidates()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            ["zoom"]
        );
        assert!(detector.sighting("no-such-app").is_none());

        let mut failing = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(SharedMic(mic)),
            Box::new(UnavailableWindows(false)),
            Box::new(FakeClock::new()),
        );
        assert!(failing.poll().is_err());
        assert!(failing.last_observation().is_none());
        assert!(failing.candidates().is_empty());
    }

    #[test]
    fn fake_clock_moves_wall_and_monotonic_time_together_unless_shifted() {
        let clock = FakeClock::new();
        let (mono, wall) = (clock.now(), clock.wall());
        clock.advance(Duration::from_secs(3));
        assert_eq!(clock.now() - mono, Duration::from_secs(3));
        assert_eq!(
            clock.wall().duration_since(wall).unwrap(),
            Duration::from_secs(3)
        );
        clock.shift_wall(Duration::from_secs(60), false);
        assert_eq!(clock.now() - mono, Duration::from_secs(3));
        assert!(clock.wall() < wall);
    }

    #[test]
    fn try_poll_idle_handles_cached_idle_and_defers_when_watched_or_uncached() {
        struct CachedIdleMic {
            cached_idle: Arc<std::sync::atomic::AtomicBool>,
            blocking_calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl MicUsageMonitor for CachedIdleMic {
            fn mic_users(&self) -> Result<Vec<MicUser>> {
                self.blocking_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }
            fn try_mic_users_nonblocking(&self) -> Option<Result<Vec<MicUser>>> {
                self.cached_idle
                    .load(std::sync::atomic::Ordering::SeqCst)
                    .then(|| Ok(Vec::new()))
            }
        }

        let cached_idle = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let blocking_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut detector = Detector::new(
            DetectRules::builtin().unwrap(),
            Box::new(CachedIdleMic {
                cached_idle: cached_idle.clone(),
                blocking_calls: blocking_calls.clone(),
            }),
            Box::new(UnavailableWindows(false)),
            Box::new(FakeClock::new()),
        );
        // Idle cache hit avoids blocking mic_users() and records observation.
        let events = detector.try_poll_idle().expect("idle hit").unwrap();
        assert!(events.is_empty());
        assert_eq!(blocking_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(detector.last_observation().is_some());
        assert!(!detector.meeting_app_on_mic());

        // Watched app defers to blocking poll.
        detector.set_watched(["zoom".to_owned()]);
        assert!(detector.try_poll_idle().is_none());
        detector.set_watched(std::iter::empty::<String>());

        // Cache miss defers to blocking poll.
        cached_idle.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(detector.try_poll_idle().is_none());
    }

    const CHROME: (u32, &str) = (20, "com.google.Chrome");
    const FIREFOX: (u32, &str) = (40, "org.mozilla.firefox");

    /// One poll `secs` after the last one, with these microphone users and windows.
    fn browser_call(
        (detector, clock): &mut (Detector, Arc<FakeClock>),
        secs: u64,
        held: &[(u32, &str)],
        windows: &[((u32, &str), &str)],
    ) -> Option<(&'static str, &'static str)> {
        clock.advance(Duration::from_secs(secs));
        let user = |&(pid, id): &(u32, &str)| MicUser {
            // A browser records through a helper process.
            pid: pid + 1,
            bundle_id: Some(id.into()),
            responsible_pid: Some(pid),
            responsible_bundle_id: Some(id.into()),
        };
        detector.mic = Box::new(FakeMicUsageMonitor::new(held.iter().map(user).collect()));
        let window = |&((pid, id), title): &((u32, &str), &str)| WindowInfo {
            pid,
            app: "App".into(),
            bundle_id: Some(id.into()),
            title: (!title.is_empty()).then(|| title.into()),
        };
        detector.windows = Box::new(FakeWindowInspector {
            windows: windows.iter().map(window).collect(),
        });
        detector.poll().unwrap();
        detector.browser_call(false, || true)
    }

    fn browser_detector(rules: &str, policies: &[(&str, Policy)]) -> (Detector, Arc<FakeClock>) {
        let clock = Arc::new(FakeClock::new());
        let mut table = DetectRules::builtin().unwrap();
        table.apply_override(rules, "test").unwrap();
        let mut detector = Detector::new(
            table,
            Box::new(FakeMicUsageMonitor::default()),
            Box::new(FakeWindowInspector::default()),
            Box::new(SharedClock(clock.clone())),
        );
        let policies = policies.iter().map(|(app, p)| (app.to_string(), *p));
        let _ = detector.set_policies(policies.collect(), None, false);
        (detector, clock)
    }

    #[test]
    fn a_call_in_a_browser_is_named_only_for_its_own_window_and_when_no_rule_has_it() {
        const OWN: &str = "[[apps]]\nid = 'own'\nname = 'Own'\npolicy = 'off'\n\
                           bundle_ids = ['org.mozilla.firefox', 'com.google.Chrome']";
        let teams = "Sync | Microsoft Teams - Google Chrome";
        let off = &[("teams", Policy::Off)][..];
        let other_firefox = (50, FIREFOX.1);
        for (held, windows, policies, rules, expected) in [
            (
                CHROME,
                vec![(CHROME, teams)],
                &[][..],
                "",
                Some(("teams", "Google Chrome")),
            ),
            (
                CHROME,
                vec![(CHROME, "Zoom Meeting")],
                &[],
                "",
                Some(("zoom", "Google Chrome")),
            ),
            (
                CHROME,
                vec![(CHROME, "Webex")],
                &[],
                "",
                Some(("webex", "Google Chrome")),
            ),
            (
                CHROME,
                vec![(CHROME, "Huddle - Slack")],
                &[],
                "",
                Some(("slack", "Google Chrome")),
            ),
            (
                FIREFOX,
                vec![(FIREFOX, "Meet - Sync")],
                &[],
                "",
                Some(("meet", "Firefox")),
            ),
            // The browser's window by its program, when none has its process.
            (
                CHROME,
                vec![((9, CHROME.1), teams)],
                &[],
                "",
                Some(("teams", "Google Chrome")),
            ),
            // Not a call, or not readable.
            (CHROME, vec![(CHROME, "Zoom lens review")], &[], "", None),
            (CHROME, vec![(CHROME, "")], &[], "", None),
            // Another browser's window, or another process of the same one.
            (FIREFOX, vec![(CHROME, teams)], &[], "", None),
            (
                CHROME,
                vec![(FIREFOX, teams), (CHROME, "Inbox")],
                &[],
                "",
                None,
            ),
            (
                FIREFOX,
                vec![(other_firefox, teams), (FIREFOX, "Inbox")],
                &[],
                "",
                None,
            ),
            // Meet is its own rule's, also when that is off, and next to another title.
            (CHROME, vec![(CHROME, "Meet - Sync")], &[], "", None),
            (
                CHROME,
                vec![(CHROME, teams), (CHROME, "Meet - Sync")],
                &[("meet", Policy::Off)],
                "",
                None,
            ),
            // The desktop app is off: only another app's window counts.
            (CHROME, vec![(CHROME, teams)], off, "", None),
            (
                CHROME,
                vec![(CHROME, teams), (CHROME, "Zoom Meeting")],
                off,
                "",
                Some(("zoom", "Google Chrome")),
            ),
            // A rule of the user's own has the browser.
            (FIREFOX, vec![(FIREFOX, teams)], &[], OWN, None),
            (CHROME, vec![(CHROME, teams)], &[], OWN, None),
        ] {
            let mut detector = browser_detector(rules, policies);
            let call = browser_call(&mut detector, 0, &[held], &windows);
            assert_eq!(call, expected, "{windows:?} {policies:?}");
        }
    }

    /// A rule of the user's own counts for the program as detection resolves it.
    #[test]
    fn a_users_own_rule_keeps_its_browser_under_every_name() {
        let helper = "[[helpers]]\nprefix = 'org.mozilla.firefox'\nparent = 'private'\n\
                      [[apps]]\nid = 'own'\nname = 'Own'\npolicy = 'off'\nbundle_ids = ['private']";
        let raw = &helper.replace("['private']", "['org.mozilla.firefox']");
        // Flatpak: the system names the program, its parent the executable.
        let alias = "[[apps]]\nid = 'own'\nname = 'Own'\npolicy = 'off'\nbundle_ids = ['firefox']";
        for (rules, responsible, expected) in [
            (helper, FIREFOX.1, None),
            (raw, FIREFOX.1, None),
            (alias, "firefox", None),
            ("", "firefox", Some("Firefox")),
            // Started from a terminal, it is still the browser.
            ("", "com.apple.Terminal", Some("Firefox")),
        ] {
            let user = MicUser {
                pid: FIREFOX.0,
                bundle_id: Some(FIREFOX.1.into()),
                responsible_pid: Some(1),
                responsible_bundle_id: Some(responsible.into()),
            };
            let (detector, _) = browser_detector(rules, &[]);
            let browser = browser::browser(&detector.rules, &user);
            assert_eq!(browser, expected, "{rules} {responsible}");
        }
    }

    #[test]
    fn a_call_in_a_browser_is_named_once_per_microphone_hold() {
        let (teams, zoom) = ("Sync | Microsoft Teams", "Zoom Meeting");
        let mut detector = browser_detector("", &[]);
        let mut poll = |secs, held: &[_], windows: &[_], watched: &[&str]| {
            detector
                .0
                .set_watched(watched.iter().map(|app| app.to_string()));
            browser_call(&mut detector, secs, held, windows)
        };
        // A recording bound to another call leaves it for later.
        assert_eq!(poll(0, &[CHROME], &[(CHROME, teams)], &["discord"]), None);
        let first = Some(("teams", "Google Chrome"));
        assert_eq!(poll(1, &[CHROME], &[(CHROME, teams)], &[]), first);
        // Whatever it shows next, also across a short release.
        assert_eq!(poll(1, &[CHROME], &[(CHROME, zoom)], &[]), None);
        assert_eq!(poll(19, &[], &[(CHROME, zoom)], &[]), None);
        assert_eq!(poll(0, &[CHROME], &[(CHROME, zoom)], &[]), None);
        // Another browser has a microphone hold of its own.
        let both = [(CHROME, zoom), (FIREFOX, teams)];
        let second = Some(("teams", "Firefox"));
        assert_eq!(poll(1, &[CHROME, FIREFOX], &both, &[]), second);
        assert_eq!(poll(1, &[CHROME, FIREFOX], &both, &[]), None);
        // A poll that comes late has seen no release.
        assert_eq!(poll(60, &[CHROME], &both, &[]), None);
        // 20 seconds off the microphone end the hold.
        assert_eq!(poll(20, &[], &both, &[]), None);
        let again = Some(("zoom", "Google Chrome"));
        assert_eq!(poll(0, &[CHROME], &[(CHROME, zoom)], &[]), again);
    }

    #[test]
    fn a_browser_on_the_microphone_is_never_forgotten_and_one_off_it_always_is() {
        struct Idle;
        impl MicUsageMonitor for Idle {
            fn mic_users(&self) -> Result<Vec<MicUser>> {
                Ok(Vec::new())
            }
            fn try_mic_users_nonblocking(&self) -> Option<Result<Vec<MicUser>>> {
                Some(self.mic_users())
            }
        }
        let windows = [(FIREFOX, "Zoom Meeting")];
        let call = Some(("zoom", "Firefox"));
        // Without a debounce too, it is told about once.
        let mut held = browser_detector("[timing]\nmic_release_debounce_s = 0", &[]);
        assert_eq!(browser_call(&mut held, 1, &[FIREFOX], &windows), call);
        for _ in 0..3 {
            assert_eq!(browser_call(&mut held, 1, &[FIREFOX], &windows), None);
        }
        // A release that only the idle fast path sees ends the hold as well.
        let mut idle = browser_detector("", &[]);
        assert_eq!(browser_call(&mut idle, 1, &[FIREFOX], &windows), call);
        idle.0.mic = Box::new(Idle);
        for _ in 0..21 {
            idle.1.advance(Duration::from_secs(1));
            idle.0.try_poll_idle().unwrap().unwrap();
        }
        assert_eq!(browser_call(&mut idle, 1, &[FIREFOX], &windows), call);
    }

    /// The notice reads windows by itself when detection does not, and a
    /// failure there costs only the notice.
    #[test]
    fn a_failed_window_read_for_a_browser_leaves_native_detection_alone() {
        const ZOOM: (u32, &str) = (7, "us.zoom.xos");
        let user = |(pid, id): (u32, &str)| MicUser {
            pid,
            bundle_id: Some(id.into()),
            ..Default::default()
        };
        let mic = Arc::new(FakeMicUsageMonitor::new(vec![user(ZOOM)]));
        let (mut detector, clock) = browser_detector("", &[]);
        detector.mic = Box::new(SharedMic(mic.clone()));
        assert_eq!(detector.poll().unwrap().len(), 1);
        detector.dismiss("zoom");
        mic.set(vec![user(FIREFOX)]);
        detector.windows = Box::new(UnavailableWindows(false));
        for _ in 0..55 {
            clock.advance(Duration::from_secs(1));
            assert!(detector.poll().unwrap().is_empty());
            assert_eq!(detector.browser_call(false, || true), None);
        }
        // Zoom's release and cooldown were seen, so its next call is detected.
        mic.set(vec![user(ZOOM), user(FIREFOX)]);
        detector.windows = Box::new(FakeWindowInspector::default());
        assert!(matches!(
            &detector.poll().unwrap()[..],
            [DetectEvent::MeetingDetected { app_id, .. }] if app_id == "zoom"
        ));
    }

    #[test]
    fn windows_are_read_for_a_browser_only_when_needed_and_once() {
        struct Counted(Arc<std::sync::atomic::AtomicUsize>);
        impl WindowInspector for Counted {
            fn windows(&self) -> Result<Vec<WindowInfo>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }
        }
        let zoom = (7, "us.zoom.xos");
        let on_firefox = [(FIREFOX, "Zoom Meeting")];
        for (held, recording, on, reads, told) in [
            // Switched off, or during a recording, whose browser counts as told.
            (&[FIREFOX][..], false, false, 0, false),
            (&[FIREFOX], true, true, 0, true),
            // A read of its own, or the one of detection, also when it was empty.
            (&[FIREFOX], false, true, 1, false),
            (&[zoom, FIREFOX], false, true, 1, false),
        ] {
            let mut calls = browser_detector("", &[("zoom", Policy::Off)]);
            let count = Arc::default();
            let user = |&(pid, id): &(u32, &str)| MicUser {
                pid,
                bundle_id: Some(id.into()),
                ..Default::default()
            };
            calls.0.mic = Box::new(FakeMicUsageMonitor::new(held.iter().map(user).collect()));
            calls.0.windows = Box::new(Counted(Arc::clone(&count)));
            calls.0.poll().unwrap();
            assert_eq!(calls.0.browser_call(recording, || on), None);
            let read = count.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(read, reads, "{held:?} {recording} {on}");
            let _ = calls.0.set_policies(PolicyOverrides::new(), None, false);
            let later = browser_call(&mut calls, 1, &[FIREFOX], &on_firefox);
            assert_eq!(later.is_none(), told, "{held:?} {recording} {on}");
        }
    }

    #[test]
    fn removing_custom_rule_expires_its_asking_state() {
        let custom_toml = r#"
[[apps]]
id = "custom-call"
name = "Custom Call"
bundle_ids = ["com.example.customcall"]
policy = "ask"
"#;
        let mut with_custom = DetectRules::builtin().unwrap();
        with_custom
            .apply_override(custom_toml, "detect.toml")
            .unwrap();
        let clock = FakeClock::new();
        let mut detector = Detector::new(
            with_custom,
            Box::new(FakeMicUsageMonitor::new(vec![MicUser {
                pid: 77,
                bundle_id: Some("com.example.customcall".into()),
                responsible_pid: Some(77),
                responsible_bundle_id: Some("com.example.customcall".into()),
            }])),
            Box::new(FakeWindowInspector::default()),
            Box::new(clock),
        );
        let events = detector.poll().unwrap();
        assert!(matches!(
            events.as_slice(),
            [DetectEvent::AskUser { app_id, .. }] if app_id == "custom-call"
        ));
        assert_eq!(detector.state("custom-call"), DetectState::Asking);

        let expired = detector.set_rules(DetectRules::builtin().unwrap());
        assert_eq!(
            expired,
            vec![DetectEvent::AskExpired {
                app_id: "custom-call".into()
            }]
        );
        assert_eq!(detector.state("custom-call"), DetectState::Idle);
    }
}
