//! Speaking-indicator and presence intervals from meeting-app UIs:
//! hysteresis builder, UI-lag calibration, behavioural self-exclusion,
//! interval-to-cluster voting, sole-visible presence fallback, and
//! deterministic person resolution (design §6.4, §9).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use broscribe_core::config::UiSpeakerNaming;
use broscribe_core::names::{clean_ui_speaker_name, fold_search_text, folded_name, has_self_tag};
use broscribe_core::schema::{
    Assignment, AutoNameSource, Participant, Person, Speaker, Suggestion, Voiceprint,
    VoiceprintKind,
};
use broscribe_core::{MeetingId, PersonId, SpeakerId};

use crate::alignment::{RangeEmbeddings, Setup, Track};
use crate::{
    ActiveSpeakerEvent, ActivityMethod, ActivitySignal, RosterMember, SpeakerActivityEvent,
};

/// Hysteresis hold for `speaking` and `active` intervals (seconds). Exceeds
/// `ReaderHost::HEARTBEAT_S` (1.5 s, ~2.0 s effective on a 1 Hz tick) plus
/// scheduling jitter so continuous unchanged speech on a quiet observed window
/// never fragments.
const HOLD_SPEAKING_S: f64 = 3.0;
/// Hysteresis hold for `present` intervals (seconds).
const HOLD_PRESENT_S: f64 = 4.5;
/// Coarse checkpoint spacing for emitting open speaking/active interval updates
/// (seconds), keeping crash durability without per-tick journal churn.
const SPEAKING_CHECKPOINT_S: f64 = 4.0;
/// Coarse checkpoint spacing for emitting open presence interval updates
/// (seconds), bounded so short calls still persist presence before stop.
const PRESENT_CHECKPOINT_S: f64 = 10.0;
/// Minimum cumulative readable presence before publishing a participant's
/// presence intervals (seconds).
pub const ROSTER_MIN_CREDIT_S: f64 = 2.0;
/// Prefix identifying anonymous/generic remote occupants tracked solely to
/// prevent false sole-visible presence inferences.
const ANONYMOUS_OCCUPANT_PREFIX: &str = "\0anon:";
/// Elapsed seconds with remote roster visibility and zero speaking/active cues
/// before raising a selector-health warning.
const SILENT_SELECTOR_WARN_S: f64 = 180.0;

/// Maximum ingested speaking/active intervals per session.
const MAX_ACTIVITY_INTERVALS: usize = 20_000;
/// Maximum ingested presence intervals per session.
const MAX_PRESENCE_INTERVALS: usize = 20_000;
/// Maximum duration of a single interval (12 hours).
const MAX_INTERVAL_DURATION_S: f64 = 12.0 * 3600.0;

/// Padding applied around UI speaking/active intervals before lag subtraction.
const PAD_BEFORE_S: f64 = 0.3;
const PAD_AFTER_S: f64 = 1.0;

/// Minimum total UI speaking/active duration required to run lag calibration.
const LAG_MIN_UI_S: f64 = 60.0;
/// Candidate UI display-lag shifts tested during calibration (seconds).
const LAG_SHIFTS: [f64; 11] = [-0.5, -0.25, 0.0, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// Voting thresholds for interval-to-cluster naming.
const VOTE_MIN_EVIDENCE_S: f64 = 8.0;
const VOTE_MIN_DOMINANCE: f64 = 0.80;
const VOTE_MIN_LEAD_S: f64 = 2.0;
const VOTE_LEAD_RATIO: f64 = 0.50;

/// Behavioural self-exclusion thresholds (UI speaker overlapping local mic).
const SELF_MIC_MIN_OVERLAP_S: f64 = 3.0;
const SELF_MIC_RATIO: f64 = 2.0;
/// Minimum remote speech share required for a cluster to be eligible.
const MIN_REMOTE_SPEECH_FRACTION: f64 = 0.50;

const SELF_PRONOUNS: &[&str] = &["you", "me", "voce", "eu", "vous", "moi", "ich"];

/// One participant observed in a single readable UI snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SampleParticipant {
    pub display_name: String,
    pub is_self: bool,
    pub speaking: bool,
    pub active: bool,
    pub muted: bool,
    /// Only true when a missing accessibility label was actually filled by OCR.
    pub ocr_name: bool,
    /// A visual badge supplied the cue when accessibility did not.
    pub visual_speaking: bool,
}

#[derive(Default)]
struct ObservedParticipant {
    display_name: String,
    is_self: bool,
    muted: bool,
    present: BTreeSet<ActivityMethod>,
    speaking: BTreeSet<ActivityMethod>,
    active: BTreeSet<ActivityMethod>,
}

#[derive(Clone, Debug)]
struct OpenInterval {
    display_name: String,
    methods: BTreeSet<ActivityMethod>,
    is_self: bool,
    start_s: f64,
    last_seen_s: f64,
    last_emitted_end_s: Option<f64>,
}

/// Converts periodic UI snapshots into hysteresis-smoothed
/// [`SpeakerActivityEvent`] intervals on the recording clock.
#[derive(Default)]
pub struct IntervalBuilder {
    open: BTreeMap<(ActivitySignal, String), OpenInterval>,
    roster_credit_s: HashMap<String, f64>,
    last_readable_s: Option<f64>,
    first_remote_roster_s: Option<f64>,
    saw_remote_activity: bool,
    silent_warning: bool,
}

impl IntervalBuilder {
    /// Canonical participant key: NFKC + accent/case-folded display name.
    pub fn participant_key(name: &str) -> String {
        fold_search_text(name)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn hold_for(signal: ActivitySignal) -> f64 {
        match signal {
            ActivitySignal::Speaking | ActivitySignal::Active => HOLD_SPEAKING_S,
            ActivitySignal::Present => HOLD_PRESENT_S,
        }
    }

    fn checkpoint_for(signal: ActivitySignal) -> f64 {
        match signal {
            ActivitySignal::Speaking | ActivitySignal::Active => SPEAKING_CHECKPOINT_S,
            ActivitySignal::Present => PRESENT_CHECKPOINT_S,
        }
    }

    /// Names currently open with a `Speaking` or `Active` signal (for live
    /// diagnostic probes so open intervals do not flap between checkpoints).
    pub fn current_speaking_and_active(&self) -> (Vec<String>, Vec<String>) {
        let mut speaking = Vec::new();
        let mut active = Vec::new();
        for ((signal, key), iv) in &self.open {
            if key.starts_with(ANONYMOUS_OCCUPANT_PREFIX) {
                continue;
            }
            match signal {
                ActivitySignal::Speaking => {
                    if !speaking.contains(&iv.display_name) {
                        speaking.push(iv.display_name.clone());
                    }
                }
                ActivitySignal::Active => {
                    if !active.contains(&iv.display_name) {
                        active.push(iv.display_name.clone());
                    }
                }
                ActivitySignal::Present => {}
            }
        }
        speaking.sort();
        active.sort();
        (speaking, active)
    }

    /// True once remote participants have been seen on the roster for at least
    /// `SILENT_SELECTOR_WARN_S` without any speaking/active indicator.
    pub fn silent_selector_warning(&self) -> bool {
        self.silent_warning
    }

    pub(crate) fn observe_remote_roster(&mut self, observed_s: f64) {
        if observed_s.is_finite() && observed_s >= 0.0 && !self.saw_remote_activity {
            let first = *self.first_remote_roster_s.get_or_insert(observed_s);
            if observed_s - first >= SILENT_SELECTOR_WARN_S {
                self.silent_warning = true;
            }
        }
    }

    /// Whether any interval is currently open in the builder.
    pub fn has_open(&self) -> bool {
        !self.open.is_empty()
    }

    /// Drops open intervals without emitting so an authority or self-alias
    /// transition cannot carry a previous library's `is_self` flag forward via
    /// `interval.is_self |= is_self` on continuous speech.
    pub fn clear_open_intervals(&mut self) {
        self.open.clear();
    }

    /// Processes one snapshot at `observed_s` (recording timeline seconds)
    /// assuming a complete roster and zero extra unnamed remote tiles.
    pub fn observe(
        &mut self,
        observed_s: f64,
        available: bool,
        participants: &[SampleParticipant],
    ) -> Vec<SpeakerActivityEvent> {
        self.observe_with_occupants(observed_s, available, true, participants, 0)
    }

    /// Processes one snapshot at `observed_s`. `whole_roster` must be true for
    /// `Present` intervals to open/advance (truncated trees never assert
    /// complete presence). `anonymous_remote_count` counts unnamed or generic
    /// remote tiles so sole-visible presence never fires while another person
    /// is on screen.
    pub fn observe_with_occupants(
        &mut self,
        observed_s: f64,
        available: bool,
        whole_roster: bool,
        participants: &[SampleParticipant],
        anonymous_remote_count: usize,
    ) -> Vec<SpeakerActivityEvent> {
        if !observed_s.is_finite() || observed_s < 0.0 {
            return Vec::new();
        }
        if !available {
            return self.close_all();
        }
        let gap = self
            .last_readable_s
            .map(|prev| (observed_s - prev).max(0.0))
            .unwrap_or(1.0);
        self.last_readable_s = Some(observed_s);

        // Deduplicate by canonical participant key within the snapshot,
        // combining flags additively and suppressing speaking/active when muted.
        // Generic/rejected non-self names still count as anonymous remote
        // occupants so sole-visible presence never fires erroneously.
        let mut by_key: BTreeMap<String, ObservedParticipant> = BTreeMap::new();
        let mut anon_remote = anonymous_remote_count;
        for p in participants {
            let explicit_self = p.is_self || has_self_tag(&p.display_name);
            let Some(clean) = clean_ui_speaker_name(&p.display_name) else {
                if !explicit_self && !p.display_name.trim().is_empty() {
                    anon_remote += 1;
                }
                continue;
            };
            let key = Self::participant_key(&clean);
            if key.is_empty() {
                continue;
            }
            let entry = by_key.entry(key).or_insert_with(|| ObservedParticipant {
                display_name: clean,
                ..Default::default()
            });
            entry.is_self |= explicit_self;
            entry.muted |= p.muted;
            let label = if p.ocr_name {
                ActivityMethod::OcrName
            } else {
                ActivityMethod::Accessibility
            };
            entry.present.extend([label, ActivityMethod::Accessibility]);
            if p.speaking {
                let cue = if p.visual_speaking {
                    ActivityMethod::VisualIndicator
                } else {
                    ActivityMethod::Accessibility
                };
                entry.speaking.extend([label, cue]);
            }
            if p.active {
                entry.active.extend([label, ActivityMethod::Accessibility]);
            }
        }

        // Update roster credit and silent-selector health metric. Each newly
        // seen participant starts at 0.0 s credit on its first frame so a
        // 1-frame flicker never crosses `ROSTER_MIN_CREDIT_S` regardless of
        // snapshot cadence.
        let mut has_remote_present = anon_remote > 0;
        for (key, p) in &by_key {
            if whole_roster {
                match self.roster_credit_s.get_mut(key) {
                    Some(credit) => *credit += gap.min(HOLD_PRESENT_S),
                    None => {
                        self.roster_credit_s.insert(key.clone(), 0.0);
                    }
                }
            }
            if !p.is_self {
                has_remote_present = true;
                if !p.muted && (!p.speaking.is_empty() || !p.active.is_empty()) {
                    self.saw_remote_activity = true;
                    self.silent_warning = false;
                }
            }
        }
        let anon_keys: Vec<(String, bool)> = if whole_roster {
            (0..anon_remote.min(8))
                .map(|i| {
                    let key = format!("{ANONYMOUS_OCCUPANT_PREFIX}{i}");
                    let credit_val = match self.roster_credit_s.get_mut(&key) {
                        Some(credit) => {
                            *credit += gap.min(HOLD_PRESENT_S);
                            *credit
                        }
                        None => {
                            self.roster_credit_s.insert(key.clone(), 0.0);
                            0.0
                        }
                    };
                    (key, credit_val >= ROSTER_MIN_CREDIT_S)
                })
                .collect()
        } else {
            Vec::new()
        };
        if has_remote_present {
            self.observe_remote_roster(observed_s);
        }

        let mut seen_signals: HashSet<(ActivitySignal, String)> = HashSet::new();
        let mut events = Vec::new();
        let open = &mut self.open;
        let credits = &self.roster_credit_s;

        // Helper to open, split after long gap, or extend an interval,
        // emitting on opening, coarse checkpoints or a new method within
        // an already published interval.
        let mut touch = |signal: ActivitySignal,
                         key: String,
                         display_name: &str,
                         is_self: bool,
                         credited: bool,
                         methods: &BTreeSet<ActivityMethod>| {
            let id = (signal, key.clone());
            seen_signals.insert(id.clone());
            let hold = Self::hold_for(signal);
            let checkpoint = Self::checkpoint_for(signal);
            // If the interval went unseen longer than `hold` (e.g. long snapshot
            // gap), close the old interval first instead of stretching it.
            if open
                .get(&id)
                .is_some_and(|iv| (observed_s - iv.last_seen_s) > hold)
                && let Some(old) = open.remove(&id)
                && let Some(ev) = Self::finalize_interval_with(credits, signal, key.clone(), old)
            {
                events.push(ev);
            }
            let interval = open.entry(id).or_insert_with(|| OpenInterval {
                display_name: display_name.to_owned(),
                methods: BTreeSet::new(),
                is_self,
                start_s: observed_s,
                last_seen_s: observed_s,
                last_emitted_end_s: None,
            });
            let learned_self = is_self && !interval.is_self;
            interval.is_self |= is_self;
            let previous_methods = interval.methods.len();
            interval.methods.extend(methods);
            interval.last_seen_s = interval.last_seen_s.max(observed_s);
            let end_s = interval.last_seen_s.max(interval.start_s + 0.5 * hold);
            let due = match interval.last_emitted_end_s {
                None => credited,
                // Stop and pause may drop the reader without a closing sample.
                // Publish new self evidence immediately, along with any new
                // methods for time already on disk.
                Some(prev) => {
                    credited
                        && (learned_self
                            || (end_s - prev) >= checkpoint
                            || (end_s <= prev && interval.methods.len() > previous_methods))
                }
            };
            if due {
                interval.last_emitted_end_s = Some(end_s);
                events.push(SpeakerActivityEvent {
                    participant_key: key,
                    display_name: interval.display_name.clone(),
                    methods: interval.methods.clone(),
                    is_self: interval.is_self,
                    signal,
                    start_s: interval.start_s,
                    end_s,
                });
            }
        };

        for (key, p) in &by_key {
            if whole_roster {
                let credited = credits.get(key).copied().unwrap_or(0.0) >= ROSTER_MIN_CREDIT_S;
                touch(
                    ActivitySignal::Present,
                    key.clone(),
                    &p.display_name,
                    p.is_self,
                    credited,
                    &p.present,
                );
            }
            if !p.speaking.is_empty() && !p.muted {
                touch(
                    ActivitySignal::Speaking,
                    key.clone(),
                    &p.display_name,
                    p.is_self,
                    true,
                    &p.speaking,
                );
            }
            if !p.active.is_empty() && !p.muted {
                touch(
                    ActivitySignal::Active,
                    key.clone(),
                    &p.display_name,
                    p.is_self,
                    true,
                    &p.active,
                );
            }
        }
        // Record anonymous remote occupants on complete snapshots so
        // `sole_visible_intervals` sees them as co-occupants.
        for (key, credited) in anon_keys {
            touch(
                ActivitySignal::Present,
                key,
                "",
                false,
                credited,
                &BTreeSet::new(),
            );
        }

        // Close intervals that have gone unseen longer than their hold window.
        // If `whole_roster` is false (truncated snapshot), close open `Present`
        // intervals so truncated trees never carry stale presence forward.
        let to_close: Vec<(ActivitySignal, String)> = self
            .open
            .iter()
            .filter(|(id, iv)| {
                (!whole_roster && id.0 == ActivitySignal::Present)
                    || (!seen_signals.contains(*id)
                        && (observed_s - iv.last_seen_s) > Self::hold_for(id.0))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in to_close {
            if let Some(iv) = self.open.remove(&id)
                && let Some(ev) = self.finalize_interval(id.0, id.1, iv)
            {
                events.push(ev);
            }
        }

        events
    }

    /// Closes all currently open intervals (e.g. reader stop or unavailable read).
    pub fn close_all(&mut self) -> Vec<SpeakerActivityEvent> {
        let open = std::mem::take(&mut self.open);
        open.into_iter()
            .filter_map(|((signal, key), iv)| self.finalize_interval(signal, key, iv))
            .collect()
    }

    fn finalize_interval(
        &self,
        signal: ActivitySignal,
        key: String,
        iv: OpenInterval,
    ) -> Option<SpeakerActivityEvent> {
        Self::finalize_interval_with(&self.roster_credit_s, signal, key, iv)
    }

    fn finalize_interval_with(
        roster_credit_s: &HashMap<String, f64>,
        signal: ActivitySignal,
        key: String,
        iv: OpenInterval,
    ) -> Option<SpeakerActivityEvent> {
        if signal == ActivitySignal::Present
            && roster_credit_s.get(&key).copied().unwrap_or(0.0) < ROSTER_MIN_CREDIT_S
        {
            return None;
        }
        let hold = Self::hold_for(signal);
        let end_s = iv.last_seen_s.max(iv.start_s + 0.5 * hold);
        if iv.last_emitted_end_s.is_some_and(|prev| end_s <= prev) {
            return None;
        }
        Some(SpeakerActivityEvent {
            participant_key: key,
            display_name: iv.display_name,
            methods: iv.methods,
            is_self: iv.is_self,
            signal,
            start_s: iv.start_s,
            end_s,
        })
    }
}

/// One diarized speech turn on a track.
#[derive(Clone, Debug)]
pub struct SpeakerTurn {
    pub speaker_id: SpeakerId,
    pub track: Track,
    pub start_s: f64,
    pub end_s: f64,
}

/// How an activity naming was decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivitySource {
    /// Direct speaking or active-speaker UI interval overlap.
    SpeakingIndicator,
    /// Sole other remote participant visible on screen when no speaking cue existed.
    SoleVisiblePresence,
}

/// One diarized speaker named by UI speaking-activity alignment.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivityNaming {
    pub speaker_id: SpeakerId,
    pub name: String,
    pub source: ActivitySource,
    /// Only signals that intersected this speaker, and the methods behind them.
    pub cues: BTreeMap<ActivitySignal, BTreeSet<ActivityMethod>>,
    /// Total overlapping seconds with the winning participant.
    pub overlap_s: f64,
    /// Share of all overlapping UI seconds (`winner / total`, in `0.0..=1.0`).
    pub dominance: f64,
    /// Exact remote speech ranges of this cluster that overlapped the winner.
    pub ranges: Vec<[f64; 2]>,
}

/// Full output of [`ActivityAligner::align`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityAlignment {
    /// Calibrated UI display lag subtracted from UI timestamps (seconds).
    pub calibrated_lag_s: f64,
    /// Participant keys classified as the local user (explicit or behavioural).
    pub self_keys: BTreeSet<String>,
    /// Decided speaker namings.
    pub namings: Vec<ActivityNaming>,
}

#[derive(Clone, Debug)]
struct StoredInterval {
    methods: BTreeSet<ActivityMethod>,
    participant_key: String,
    start_s: f64,
    end_s: f64,
}

fn adjusted_activity(start: f64, end: f64, lag: f64) -> (f64, f64) {
    (
        (start - PAD_BEFORE_S - lag).max(0.0),
        (end + PAD_AFTER_S - lag).max(0.0),
    )
}

/// Aligns UI speaking/active/presence intervals with diarized speaker turns.
#[derive(Default)]
pub struct ActivityAligner {
    /// Permanent first-seen display name per participant key.
    display_names: BTreeMap<String, String>,
    /// Explicit `is_self` flags per participant key.
    explicit_self: BTreeSet<String>,
    /// Deduplicated speaking/active intervals keyed by `(signal, key, start_ms)`.
    activity: BTreeMap<(ActivitySignal, String, i64), StoredInterval>,
    /// Deduplicated presence intervals keyed by `(key, start_ms)`.
    presence: BTreeMap<(String, i64), StoredInterval>,
}

impl ActivityAligner {
    pub fn is_empty(&self) -> bool {
        self.activity.is_empty() && self.presence.is_empty()
    }

    /// Ingests one [`SpeakerActivityEvent`], validating timestamps, caps, and
    /// extending open-interval updates in place.
    pub fn ingest(&mut self, mut event: SpeakerActivityEvent) {
        if !event.start_s.is_finite()
            || !event.end_s.is_finite()
            || event.start_s < 0.0
            || event.end_s <= event.start_s
            || (event.end_s - event.start_s) > MAX_INTERVAL_DURATION_S
        {
            return;
        }
        if event.methods.is_empty() {
            event.methods.insert(ActivityMethod::Unknown);
        }
        // Anonymous remote occupant presence markers keep co-occupant counts
        // honest without ever entering `display_names` or naming anyone.
        if event.signal == ActivitySignal::Present
            && event.participant_key.starts_with(ANONYMOUS_OCCUPANT_PREFIX)
        {
            let start_ms = (event.start_s * 1000.0).round() as i64;
            let id = (event.participant_key.clone(), start_ms);
            if let Some(existing) = self.presence.get_mut(&id) {
                existing.end_s = existing.end_s.max(event.end_s);
                existing.methods.extend(event.methods);
                return;
            }
            if self.presence.len() < MAX_PRESENCE_INTERVALS {
                self.presence.insert(
                    id,
                    StoredInterval {
                        methods: event.methods,
                        participant_key: event.participant_key,
                        start_s: event.start_s,
                        end_s: event.end_s,
                    },
                );
            }
            return;
        }
        let explicit_self = event.is_self || has_self_tag(&event.display_name);
        let Some(clean_name) = clean_ui_speaker_name(&event.display_name) else {
            // A generic non-self presence entry (e.g. "Guest 1") still occupies
            // the call so another participant is not treated as sole visible.
            if event.signal == ActivitySignal::Present
                && !explicit_self
                && !event.display_name.trim().is_empty()
            {
                let anon_key = format!(
                    "{ANONYMOUS_OCCUPANT_PREFIX}{}",
                    IntervalBuilder::participant_key(&event.display_name)
                );
                let start_ms = (event.start_s * 1000.0).round() as i64;
                let id = (anon_key.clone(), start_ms);
                if let Some(existing) = self.presence.get_mut(&id) {
                    existing.end_s = existing.end_s.max(event.end_s);
                    existing.methods.extend(event.methods);
                } else if self.presence.len() < MAX_PRESENCE_INTERVALS {
                    self.presence.insert(
                        id,
                        StoredInterval {
                            methods: event.methods,
                            participant_key: anon_key,
                            start_s: event.start_s,
                            end_s: event.end_s,
                        },
                    );
                }
            }
            return;
        };
        let key = if event.participant_key.trim().is_empty() {
            IntervalBuilder::participant_key(&clean_name)
        } else {
            IntervalBuilder::participant_key(&event.participant_key)
        };
        if key.is_empty() {
            return;
        }
        let start_ms = (event.start_s * 1000.0).round() as i64;
        if explicit_self {
            self.explicit_self.insert(key.clone());
        }
        match event.signal {
            ActivitySignal::Speaking | ActivitySignal::Active => {
                let id = (event.signal, key.clone(), start_ms);
                if let Some(existing) = self.activity.get_mut(&id) {
                    existing.end_s = existing.end_s.max(event.end_s);
                    existing.methods.extend(event.methods);
                    return;
                }
                if self.activity.len() >= MAX_ACTIVITY_INTERVALS {
                    return;
                }
                self.display_names.entry(key.clone()).or_insert(clean_name);
                self.activity.insert(
                    id,
                    StoredInterval {
                        methods: event.methods,
                        participant_key: key,
                        start_s: event.start_s,
                        end_s: event.end_s,
                    },
                );
            }
            ActivitySignal::Present => {
                let id = (key.clone(), start_ms);
                if let Some(existing) = self.presence.get_mut(&id) {
                    existing.end_s = existing.end_s.max(event.end_s);
                    existing.methods.extend(event.methods);
                    return;
                }
                if self.presence.len() >= MAX_PRESENCE_INTERVALS {
                    return;
                }
                self.display_names.entry(key.clone()).or_insert(clean_name);
                self.presence.insert(
                    id,
                    StoredInterval {
                        methods: event.methods,
                        participant_key: key,
                        start_s: event.start_s,
                        end_s: event.end_s,
                    },
                );
            }
        }
    }

    /// Converts a legacy point-in-time [`ActiveSpeakerEvent`] into a short
    /// `Active` interval so existing recordings/journals also benefit.
    pub fn ingest_legacy_active(&mut self, event: &ActiveSpeakerEvent) {
        if !event.observed_s.is_finite() || event.observed_s < 0.0 {
            return;
        }
        self.ingest(SpeakerActivityEvent {
            methods: Default::default(),
            participant_key: IntervalBuilder::participant_key(&event.speaker_name),
            display_name: event.speaker_name.clone(),
            is_self: false,
            signal: ActivitySignal::Active,
            start_s: event.observed_s,
            end_s: event.observed_s + 1.5,
        });
    }

    /// Restrict provenance to the winning participant and the actual agreed
    /// ranges. Presence is unshifted, as in the sole-visible vote.
    fn cues_for(
        &self,
        key: &str,
        agreed: &[(f64, f64)],
        source: ActivitySource,
        lag: f64,
    ) -> BTreeMap<ActivitySignal, BTreeSet<ActivityMethod>> {
        let mut cues = BTreeMap::<_, BTreeSet<_>>::new();
        let mut include = |signal, iv: &StoredInterval, (start, end): (f64, f64)| {
            let i = agreed.partition_point(|&(_, b)| b <= start);
            if end > start && agreed.get(i).is_some_and(|&(a, _)| a < end) {
                cues.entry(signal).or_default().extend(&iv.methods);
            }
        };
        match source {
            ActivitySource::SpeakingIndicator => {
                for signal in [ActivitySignal::Speaking, ActivitySignal::Active] {
                    let id = |time| (signal, key.to_owned(), time);
                    for (_, iv) in self.activity.range(id(i64::MIN)..=id(i64::MAX)) {
                        include(signal, iv, adjusted_activity(iv.start_s, iv.end_s, lag));
                    }
                }
            }
            ActivitySource::SoleVisiblePresence => {
                let id = |time| (key.to_owned(), time);
                for (_, iv) in self.presence.range(id(i64::MIN)..=id(i64::MAX)) {
                    include(ActivitySignal::Present, iv, (iv.start_s, iv.end_s));
                }
            }
        }
        cues
    }

    /// Aligns ingested UI intervals against diarized `turns`.
    pub fn align(
        &self,
        turns: &[SpeakerTurn],
        setup: Setup,
        self_names: &[String],
    ) -> ActivityAlignment {
        if self.is_empty() || turns.is_empty() {
            return ActivityAlignment::default();
        }

        // 1. Merge local mic turns into one self-speech timeline.
        let mic_speech = merge_intervals(
            turns
                .iter()
                .filter(|t| t.track == Track::Mic && t.end_s > t.start_s)
                .map(|t| (t.start_s, t.end_s))
                .collect(),
        );

        // 2. Build remote speech per eligible cluster (subtracting mic speech
        //    on system track so self-bleed doesn't confuse remote votes).
        let mut raw_by_speaker: BTreeMap<SpeakerId, (Track, Vec<(f64, f64)>)> = BTreeMap::new();
        for t in turns {
            if !t.start_s.is_finite() || !t.end_s.is_finite() || t.end_s <= t.start_s {
                continue;
            }
            let eligible =
                t.track == Track::System || matches!(setup, Setup::HybridRoom | Setup::InPerson);
            if !eligible {
                continue;
            }
            raw_by_speaker
                .entry(t.speaker_id)
                .or_insert_with(|| (t.track, Vec::new()))
                .1
                .push((t.start_s, t.end_s));
        }

        let mut cluster_remote: BTreeMap<SpeakerId, Vec<(f64, f64)>> = BTreeMap::new();
        let mut all_remote_raw: Vec<(f64, f64)> = Vec::new();
        for (speaker_id, (track, intervals)) in raw_by_speaker {
            let merged = merge_intervals(intervals);
            let total_s = total_duration(&merged);
            if total_s <= 0.0 {
                continue;
            }
            let remote = if track == Track::System {
                subtract_intervals(&merged, &mic_speech)
            } else {
                merged
            };
            let remote_s = total_duration(&remote);
            if remote_s / total_s < MIN_REMOTE_SPEECH_FRACTION {
                continue;
            }
            all_remote_raw.extend(remote.iter().copied());
            cluster_remote.insert(speaker_id, remote);
        }
        let all_remote = merge_intervals(all_remote_raw);

        // 3. Identify known self participants BEFORE lag calibration so local
        //    self-tile activity does not bias remote lag estimation.
        let folded_self_names: HashSet<String> = self_names
            .iter()
            .map(|n| IntervalBuilder::participant_key(n))
            .filter(|k| !k.is_empty())
            .collect();
        let mut self_keys: BTreeSet<String> = self.explicit_self.clone();
        for (key, display) in &self.display_names {
            let folded = IntervalBuilder::participant_key(display);
            if folded_self_names.contains(key)
                || folded_self_names.contains(&folded)
                || SELF_PRONOUNS.contains(&key.as_str())
                || SELF_PRONOUNS.contains(&folded.as_str())
            {
                self_keys.insert(key.clone());
            }
        }

        // 4. Group raw speaking/active intervals by participant; calibrate UI
        //    lag over remote (non-known-self) UI activity.
        let mut raw_activity_by_key: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
        let mut union_ui_raw: Vec<(f64, f64)> = Vec::new();
        for iv in self.activity.values() {
            raw_activity_by_key
                .entry(iv.participant_key.as_str())
                .or_default()
                .push((iv.start_s, iv.end_s));
            if !self_keys.contains(&iv.participant_key) {
                union_ui_raw.push((iv.start_s, iv.end_s));
            }
        }
        let union_ui = merge_intervals(union_ui_raw);
        let union_ui_s = total_duration(&union_ui);

        let calibrated_lag_s = if union_ui_s >= LAG_MIN_UI_S && !all_remote.is_empty() {
            calibrate_lag(&union_ui, &all_remote)
        } else {
            0.0
        };

        // 5. Pad and lag-shift each participant's speaking/active intervals.
        let padded_activity: BTreeMap<&str, Vec<(f64, f64)>> = raw_activity_by_key
            .iter()
            .map(|(k, ivs)| {
                let shifted = ivs
                    .iter()
                    .filter_map(|&(a, b)| {
                        let (start, end) = adjusted_activity(a, b, calibrated_lag_s);
                        (end > start).then_some((start, end))
                    })
                    .collect();
                (*k, merge_intervals(shifted))
            })
            .collect();

        // 6. Behavioural self exclusion: UI participant whose speaking overlaps
        //    the local mic track >= 3 s and >= 2x its remote overlap.
        if !mic_speech.is_empty() {
            for key in self.display_names.keys() {
                if self_keys.contains(key) {
                    continue;
                }
                if let Some(ui) = padded_activity.get(key.as_str()) {
                    let mic_ov = overlap_duration(ui, &mic_speech);
                    let rem_ov = overlap_duration(ui, &all_remote);
                    if mic_ov >= SELF_MIC_MIN_OVERLAP_S && mic_ov >= SELF_MIC_RATIO * rem_ov {
                        self_keys.insert(key.clone());
                    }
                }
            }
        }

        // 7. Primary vote per eligible cluster over speaking/active intervals.
        let mut namings = Vec::new();
        let mut decided_speakers = BTreeSet::new();

        for (&speaker_id, remote) in &cluster_remote {
            let mut scores: Vec<(&str, f64)> = padded_activity
                .iter()
                .filter(|(k, _)| !self_keys.contains(**k))
                .filter_map(|(k, ui)| {
                    let ov = overlap_duration(remote, ui);
                    (ov > 0.0).then_some((*k, ov))
                })
                .collect();
            if let Some((winner_key, winner_s, dominance)) = select_winner(&mut scores) {
                decided_speakers.insert(speaker_id);
                if let Some(display_name) = self
                    .display_names
                    .get(winner_key)
                    .and_then(|n| clean_ui_speaker_name(n))
                {
                    let agreed = intersect_intervals(remote, &padded_activity[winner_key]);
                    let source = ActivitySource::SpeakingIndicator;
                    namings.push(ActivityNaming {
                        speaker_id,
                        name: display_name,
                        source,
                        cues: self.cues_for(winner_key, &agreed, source, calibrated_lag_s),
                        overlap_s: winner_s,
                        dominance,
                        ranges: agreed.into_iter().map(Into::into).collect(),
                    });
                }
            }
        }

        // 8. Presence fallback ("sole other remote participant visible"):
        //    only for participants that never emitted speaking/active intervals,
        //    never naming anonymous occupants, and requiring exclusivity (at
        //    most one undecided cluster may match a given participant so a
        //    spotlight/single-tile multi-speaker call never collapses all
        //    remote voices onto one person). Skip entirely when every remote
        //    cluster was already decided by speaking/active intervals.
        if decided_speakers.len() < cluster_remote.len() {
            let mut presence_by_key: BTreeMap<&str, Vec<(f64, f64)>> = BTreeMap::new();
            for iv in self.presence.values() {
                if !self_keys.contains(&iv.participant_key) {
                    presence_by_key
                        .entry(iv.participant_key.as_str())
                        .or_default()
                        .push((iv.start_s, iv.end_s));
                }
            }
            let sole_visible = sole_visible_intervals(&presence_by_key, &raw_activity_by_key);
            if !sole_visible.is_empty() {
                let mut candidates_by_key: BTreeMap<&str, Vec<ActivityNaming>> = BTreeMap::new();
                for (&speaker_id, remote) in &cluster_remote {
                    if decided_speakers.contains(&speaker_id) {
                        continue;
                    }
                    let mut scores: Vec<(&str, f64)> = sole_visible
                        .iter()
                        .filter(|(k, _)| !k.starts_with(ANONYMOUS_OCCUPANT_PREFIX))
                        .filter_map(|(k, ivs)| {
                            let ov = overlap_duration(remote, ivs);
                            (ov > 0.0).then_some((*k, ov))
                        })
                        .collect();
                    if let Some((winner_key, winner_s, dominance)) = select_winner(&mut scores)
                        && let Some(display_name) = self
                            .display_names
                            .get(winner_key)
                            .and_then(|n| clean_ui_speaker_name(n))
                    {
                        let agreed = intersect_intervals(remote, &sole_visible[winner_key]);
                        let source = ActivitySource::SoleVisiblePresence;
                        candidates_by_key
                            .entry(winner_key)
                            .or_default()
                            .push(ActivityNaming {
                                speaker_id,
                                name: display_name,
                                source,
                                cues: self.cues_for(winner_key, &agreed, source, calibrated_lag_s),
                                overlap_s: winner_s,
                                dominance,
                                ranges: agreed.into_iter().map(Into::into).collect(),
                            });
                    }
                }
                for (_, mut list) in candidates_by_key {
                    if list.len() == 1 {
                        namings.push(list.remove(0));
                    }
                }
            }
        }

        ActivityAlignment {
            calibrated_lag_s,
            self_keys,
            namings,
        }
    }
}

fn select_winner<'a>(scores: &mut [(&'a str, f64)]) -> Option<(&'a str, f64, f64)> {
    if scores.is_empty() {
        return None;
    }
    scores.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
    let total: f64 = scores.iter().map(|(_, s)| *s).sum();
    if total <= 0.0 {
        return None;
    }
    let (winner, top) = scores[0];
    let second = scores.get(1).map_or(0.0, |(_, s)| *s);
    let dominance = top / total;
    let required_lead = VOTE_MIN_LEAD_S.max(VOTE_LEAD_RATIO * second);
    if top < VOTE_MIN_EVIDENCE_S || dominance < VOTE_MIN_DOMINANCE || (top - second) < required_lead
    {
        return None;
    }
    Some((winner, top, dominance))
}

fn calibrate_lag(union_ui: &[(f64, f64)], all_remote: &[(f64, f64)]) -> f64 {
    let zero_score = overlap_duration(union_ui, all_remote);
    let mut best_shift = 0.0;
    let mut best_score = zero_score;
    for shift in LAG_SHIFTS {
        if shift == 0.0 {
            continue;
        }
        let shifted = merge_intervals(
            union_ui
                .iter()
                .map(|&(a, b)| ((a - shift).max(0.0), (b - shift).max(0.0)))
                .collect(),
        );
        let s = overlap_duration(&shifted, all_remote);
        if s > best_score {
            best_score = s;
            best_shift = shift;
        }
    }
    let margin = 1.0_f64.max(0.02 * zero_score);
    if best_shift != 0.0 && best_score >= zero_score + margin {
        best_shift
    } else {
        0.0
    }
}

/// Computes periods where **exactly one** remote participant is present,
/// restricted to participants that never emitted `Speaking` or `Active` cues.
fn sole_visible_intervals<'a>(
    presence_by_key: &BTreeMap<&'a str, Vec<(f64, f64)>>,
    raw_activity_by_key: &BTreeMap<&'a str, Vec<(f64, f64)>>,
) -> BTreeMap<&'a str, Vec<(f64, f64)>> {
    // Sweep-line events: (time, is_start, key). End events sort before starts
    // at identical timestamps so back-to-back segments don't spuriously overlap.
    let mut events: Vec<(f64, u8, &'a str)> = Vec::new();
    for (&key, raw) in presence_by_key {
        for (a, b) in merge_intervals(raw.clone()) {
            events.push((a, 1, key));
            events.push((b, 0, key));
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));

    let mut active: BTreeSet<&'a str> = BTreeSet::new();
    let mut out: BTreeMap<&'a str, Vec<(f64, f64)>> = BTreeMap::new();
    let mut prev_t: Option<f64> = None;

    for (t, kind, key) in events {
        if let Some(prev) = prev_t
            && t > prev
            && active.len() == 1
        {
            let sole = *active.iter().next().expect("len == 1");
            if !raw_activity_by_key.contains_key(sole) {
                out.entry(sole).or_default().push((prev, t));
            }
        }
        if kind == 1 {
            active.insert(key);
        } else {
            active.remove(key);
        }
        prev_t = Some(t);
    }

    for ivs in out.values_mut() {
        *ivs = merge_intervals(std::mem::take(ivs));
    }
    out
}

pub(crate) fn merge_intervals(mut intervals: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    intervals.retain(|&(a, b)| a.is_finite() && b.is_finite() && b > a);
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(intervals.len());
    for (a, b) in intervals {
        if let Some(last) = merged.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
        } else {
            merged.push((a, b));
        }
    }
    merged
}

fn total_duration(merged: &[(f64, f64)]) -> f64 {
    merged.iter().map(|(a, b)| (b - a).max(0.0)).sum()
}

fn intersect_intervals(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if end > start {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn overlap_duration(a: &[(f64, f64)], b: &[(f64, f64)]) -> f64 {
    let mut total = 0.0;
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if end > start {
            total += end - start;
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

fn subtract_intervals(base: &[(f64, f64)], remove: &[(f64, f64)]) -> Vec<(f64, f64)> {
    if remove.is_empty() {
        return base.to_vec();
    }
    let mut out = Vec::new();
    let mut j = 0;
    for &(start, end) in base {
        let mut cursor = start;
        while j < remove.len() && remove[j].1 <= start {
            j += 1;
        }
        let mut k = j;
        while k < remove.len() && remove[k].0 < end {
            if remove[k].0 > cursor {
                out.push((cursor, remove[k].0.min(end)));
            }
            cursor = cursor.max(remove[k].1);
            if cursor >= end {
                break;
            }
            k += 1;
        }
        if cursor < end {
            out.push((cursor, end));
        }
    }
    out
}

fn normalize_local_part(text: &str) -> String {
    fold_search_text(text)
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Deterministic person resolution for UI activity names (no LLM):
/// 1. Exact folded name or alias in `people` (must be unique).
/// 2. Exact roster e-mail match against `people[].emails` (must be unique).
/// 3. Exact e-mail local-part match against `people[].emails` or calendar
///    attendee e-mails (must be unique; never merges on partial names).
pub fn match_person_deterministic<'a>(
    name: &str,
    people: &'a [Person],
    roster: &[RosterMember],
    participants: &[Participant],
) -> Option<&'a Person> {
    let unique = |items: Vec<&'a Person>| (items.len() == 1).then(|| items[0]);
    let folded = folded_name(name);
    if folded.is_empty() {
        return None;
    }

    // 1. Exact normalized name or alias.
    let exact: Vec<_> = people
        .iter()
        .filter(|p| {
            !p.is_self
                && (folded_name(&p.name) == folded
                    || p.aliases.iter().any(|a| folded_name(a) == folded))
        })
        .collect();
    if !exact.is_empty() {
        return unique(exact);
    }

    // 2. Roster e-mail join.
    let roster_emails: Vec<&str> = roster
        .iter()
        .filter(|r| !r.is_self && folded_name(&r.name) == folded)
        .filter_map(|r| r.email.as_deref())
        .collect();
    if !roster_emails.is_empty() {
        let by_email: Vec<_> = people
            .iter()
            .filter(|p| {
                !p.is_self
                    && p.emails
                        .iter()
                        .any(|e| roster_emails.iter().any(|re| re.eq_ignore_ascii_case(e)))
            })
            .collect();
        if !by_email.is_empty() {
            return unique(by_email);
        }
    }

    // 3. Unique e-mail local-part match (e.g. "j.smith" or "jsmith" ↔
    //    "j.smith@example.invalid").
    let key = normalize_local_part(name);
    if key.len() < 3 {
        return None;
    }
    let email_matches_key = |email: &str| {
        email
            .split_once('@')
            .is_some_and(|(local, _)| normalize_local_part(local) == key)
    };
    let mut by_local: Vec<&'a Person> = people
        .iter()
        .filter(|p| !p.is_self && p.emails.iter().any(|e| email_matches_key(e)))
        .collect();
    if by_local.is_empty() {
        // Also check calendar/roster participants linked to a person.
        let mut seen = BTreeSet::new();
        for part in participants {
            if let Some(email) = part.email.as_deref()
                && email_matches_key(email)
                && let Some(pid) = part.person_id.as_ref()
                && seen.insert(pid)
                && let Some(person) = people.iter().find(|p| !p.is_self && p.id == *pid)
            {
                by_local.push(person);
            }
        }
    }
    unique(by_local)
}

/// Applies an [`ActivityNaming`] to `speaker` according to the user's
/// [`UiSpeakerNaming`] setting. Never overrides confirmed names or remembered
/// rejections.
pub fn apply_activity_naming(
    speaker: &mut Speaker,
    person: &Person,
    naming: &ActivityNaming,
    mode: UiSpeakerNaming,
) -> bool {
    // Presence-only fallback stays suggestion-only so a spotlight/pinned call
    // layout never auto-names or enrolls voiceprints without speaking proof.
    let effective_mode = match (mode, naming.source) {
        (UiSpeakerNaming::Off, _) => UiSpeakerNaming::Off,
        (_, ActivitySource::SoleVisiblePresence) => UiSpeakerNaming::Suggest,
        (other, _) => other,
    };
    let blocked_by_existing = match effective_mode {
        UiSpeakerNaming::Off => true,
        // Never overwrite Confirmed or Auto (Voice, Captions, Microphone, or
        // earlier UiActivity); strong speaking cues in Auto mode may upgrade a
        // mere weak-voice Suggestion to Auto.
        UiSpeakerNaming::Auto => {
            matches!(speaker.assignment, Assignment::Confirmed | Assignment::Auto)
        }
        UiSpeakerNaming::Suggest => speaker.assignment != Assignment::None,
    };
    if speaker.id != naming.speaker_id
        || blocked_by_existing
        || speaker.rejected_person_ids.contains(&person.id)
    {
        return false;
    }
    match effective_mode {
        UiSpeakerNaming::Off => false,
        UiSpeakerNaming::Auto => {
            speaker.person_id = Some(person.id.clone());
            speaker.assignment = Assignment::Auto;
            speaker.auto_source = Some(AutoNameSource::UiActivity);
            speaker.score = None;
            speaker.suggestion = None;
            true
        }
        UiSpeakerNaming::Suggest => {
            speaker.person_id = None;
            speaker.assignment = Assignment::Suggested;
            speaker.auto_source = Some(AutoNameSource::UiActivity);
            speaker.score = None;
            speaker.suggestion = Some(Suggestion {
                person_id: person.id.clone(),
                score: naming.dominance as f32,
            });
            true
        }
    }
}

/// Clean speech ranges of `speaker` that agreed with `naming`.
pub fn agreed_clean_ranges(speaker: &Speaker, naming: &ActivityNaming) -> Vec<[f32; 2]> {
    // Only the voiceprint path uses f32. Navigation needs the exact f64
    // start, otherwise rounding down can select the preceding line.
    let ranges: Vec<_> = naming
        .ranges
        .iter()
        .map(|&[a, b]| [a as f32, b as f32])
        .collect();
    crate::alignment::intersect_clean_ranges(speaker, &ranges, false)
}

/// Enrolls a weak [`VoiceprintKind::UiActivity`] sample for an accepted
/// automatic naming. Never enrolls for `Suggested` or unaccepted speakers.
pub fn activity_voiceprint(
    speaker: &Speaker,
    person: &PersonId,
    meeting: &MeetingId,
    speaker_namespace: &str,
    naming: &ActivityNaming,
    embeddings: &RangeEmbeddings,
) -> Option<Voiceprint> {
    crate::alignment::enroll_reader_voiceprint(
        speaker,
        person,
        meeting,
        speaker_namespace,
        agreed_clean_ranges(speaker, naming),
        VoiceprintKind::UiActivity,
        embeddings,
    )
}

/// Promotes weak [`VoiceprintKind::UiActivity`] samples under the same
/// second-meeting relative hint-agreement gate as captions.
pub fn promote_activity(
    prints: &mut [Voiceprint],
    model: &str,
    between: &[Vec<f32>],
    user_confirmed: bool,
) -> broscribe_core::Result<usize> {
    crate::alignment::promote_reader_voiceprints(
        prints,
        model,
        VoiceprintKind::UiActivity,
        between,
        user_confirmed,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid(n: u32) -> SpeakerId {
        SpeakerId::new(n).unwrap()
    }

    fn turn(speaker: u32, track: Track, start_s: f64, end_s: f64) -> SpeakerTurn {
        SpeakerTurn {
            speaker_id: sid(speaker),
            track,
            start_s,
            end_s,
        }
    }

    fn ev(
        name: &str,
        signal: ActivitySignal,
        start_s: f64,
        end_s: f64,
        is_self: bool,
    ) -> SpeakerActivityEvent {
        SpeakerActivityEvent {
            methods: Default::default(),
            participant_key: IntervalBuilder::participant_key(name),
            display_name: name.into(),
            is_self,
            signal,
            start_s,
            end_s,
        }
    }

    #[test]
    fn self_evidence_updates_a_published_interval_before_the_next_checkpoint() {
        let mut builder = IntervalBuilder::default();
        let mut participant = SampleParticipant {
            display_name: "Alex Example".into(),
            speaking: true,
            ..Default::default()
        };
        let first = builder.observe(0.0, true, std::slice::from_ref(&participant));
        participant.is_self = true;
        let update = builder.observe(1.0, true, std::slice::from_ref(&participant));
        assert_eq!(update.len(), 1);
        assert!(update[0].is_self);
        assert_eq!(update[0].signal, ActivitySignal::Speaking);
        assert_eq!(update[0].end_s, first[0].end_s);
        assert!(builder.observe(1.5, true, &[participant]).is_empty());
        assert!(builder.close_all().is_empty());
    }

    #[test]
    fn hysteresis_holds_short_gaps_suppresses_muted_and_warns_when_silent() {
        let mut builder = IntervalBuilder::default();
        let speaking = |muted| {
            vec![SampleParticipant {
                display_name: "Ana Silva (External)".into(),
                is_self: false,
                speaking: true,
                muted,
                ..Default::default()
            }]
        };
        let idle = vec![SampleParticipant {
            display_name: "Ana Silva".into(),
            is_self: false,
            ..Default::default()
        }];

        // Starts speaking at t=1.0; brief dropout at t=1.4 (< 0.6s hold) keeps
        // the same interval open when she resumes at t=1.5.
        let e1 = builder.observe(1.0, true, &speaking(false));
        assert!(
            e1.iter()
                .any(|e| e.signal == ActivitySignal::Speaking && e.start_s == 1.0)
        );
        // Presence not yet credited (< 2.0 s).
        assert!(!e1.iter().any(|e| e.signal == ActivitySignal::Present));

        let _ = builder.observe(1.4, true, &idle);
        let e2 = builder.observe(1.5, true, &speaking(false));
        // Still inside the same open interval (no checkpoint due yet until +5s).
        assert!(e2.iter().all(|e| e.signal != ActivitySignal::Speaking));
        // Continuous 2.05s heartbeat ticks keep the same interval open and emit
        // a checkpoint once past +4s.
        for t in [3.05, 5.1] {
            let _ = builder.observe(t, true, &speaking(false));
        }
        let e_ckpt = builder.observe(7.15, true, &speaking(false));
        let spk = e_ckpt
            .iter()
            .find(|e| e.signal == ActivitySignal::Speaking)
            .unwrap();
        assert_eq!(
            spk.start_s, 1.0,
            "2.05s heartbeat stays within one interval"
        );
        assert!(spk.end_s >= 7.15);

        // A long snapshot gap (> HOLD_SPEAKING_S = 3.0s) splits into a new interval.
        let e_split = builder.observe(12.0, true, &speaking(false));
        assert!(
            e_split
                .iter()
                .any(|e| e.signal == ActivitySignal::Speaking && e.start_s == 12.0)
        );

        // Muted participant never emits Speaking.
        let e_muted = builder.observe(13.0, true, &speaking(true));
        assert!(!e_muted.iter().any(|e| e.signal == ActivitySignal::Speaking));
        // By t=6.5, roster credit >= 2.0s so presence was already emitted.
        assert!(
            builder
                .roster_credit_s
                .get("ana silva")
                .copied()
                .unwrap_or(0.0)
                >= ROSTER_MIN_CREDIT_S
        );

        // Unavailable snapshot closes open intervals cleanly.
        let _ = builder.observe(14.0, false, &[]);
        assert!(builder.open.is_empty());

        // A method can change within the minimum hold without moving
        // the end. A stop may follow immediately, without a closing sample.
        let mut visual = speaking(false);
        visual[0].visual_speaking = true;
        let _ = builder.observe(16., true, &visual);
        visual[0].ocr_name = true;
        let changed = builder.observe(17., true, &visual);
        assert!(changed.iter().any(|e| {
            e.signal == ActivitySignal::Speaking
                && e.start_s == 16.
                && e.end_s == 17.5
                && e.methods
                    == [
                        ActivityMethod::Accessibility,
                        ActivityMethod::OcrName,
                        ActivityMethod::VisualIndicator,
                    ]
                    .into()
        }));

        // Separate builder with roster only for 185s triggers silent warning.
        let mut silent = IntervalBuilder::default();
        let _ = silent.observe(0.0, true, &idle);
        assert!(!silent.silent_selector_warning());
        let _ = silent.observe(185.0, true, &idle);
        assert!(silent.silent_selector_warning());
    }

    #[test]
    fn aligner_votes_with_dominance_lead_and_rejects_generic_names() {
        let mut aligner = ActivityAligner::default();
        // Open interval updates with same start_s collapse into one interval.
        aligner.ingest(ev(
            "Daria Solis",
            ActivitySignal::Speaking,
            10.0,
            15.0,
            false,
        ));
        aligner.ingest(ev(
            "Daria Solis",
            ActivitySignal::Speaking,
            10.0,
            22.0,
            false,
        ));
        // Runner-up only overlaps 1s (< 20%).
        aligner.ingest(ev("Niko Lind", ActivitySignal::Speaking, 21.0, 22.0, false));
        // Generic name overlapping speaker 2 must never name it.
        aligner.ingest(ev("iPhone", ActivitySignal::Speaking, 30.0, 45.0, false));

        let turns = [
            turn(1, Track::System, 10.0, 22.0),
            turn(2, Track::System, 30.0, 45.0),
        ];
        let res = aligner.align(&turns, Setup::Headphones, &[]);
        assert_eq!(res.namings.len(), 1);
        assert_eq!(res.namings[0].speaker_id, sid(1));
        assert_eq!(res.namings[0].name, "Daria Solis");
        assert_eq!(res.namings[0].source, ActivitySource::SpeakingIndicator);
        assert!(res.namings[0].dominance >= 0.80);
    }

    #[test]
    fn aligner_calibrates_ui_lag_and_excludes_behavioural_self() {
        let mut aligner = ActivityAligner::default();
        // 70 seconds of remote speech from speaker 1, UI delayed by +1.5s.
        for i in 0..7 {
            let start = 10.0 + (i as f64) * 15.0;
            let mut cue = ev(
                "Marco Costa",
                ActivitySignal::Speaking,
                start + 1.5,
                start + 11.5,
                false,
            );
            cue.methods.insert(ActivityMethod::Accessibility);
            aligner.ingest(cue);
        }
        // The same participant had a visual highlight outside the agreed speech.
        let mut unrelated = ev("Marco Costa", ActivitySignal::Active, 140.0, 141.0, false);
        unrelated.methods.insert(ActivityMethod::VisualIndicator);
        aligner.ingest(unrelated);
        // Local user's UI tile (without is_self flag!) overlaps mic speech for 12s.
        aligner.ingest(ev(
            "Local Host",
            ActivitySignal::Speaking,
            120.0,
            132.0,
            false,
        ));

        let mut turns = Vec::new();
        for i in 0..7 {
            let start = 10.0 + (i as f64) * 15.0;
            turns.push(turn(1, Track::System, start, start + 10.0));
        }
        turns.push(turn(9, Track::Mic, 120.0, 132.0));

        let res = aligner.align(&turns, Setup::Headphones, &[]);
        assert_eq!(res.calibrated_lag_s, 1.5);
        let naming = &res.namings[0];
        assert_eq!(naming.ranges.len(), 7);
        assert_eq!(naming.ranges[0], [10., 20.]);
        assert_eq!(naming.ranges[6], [100., 110.]);
        assert_eq!(naming.overlap_s, 70.);
        assert_eq!(
            naming.cues,
            BTreeMap::from([(
                ActivitySignal::Speaking,
                BTreeSet::from([ActivityMethod::Accessibility])
            )])
        );
        assert!(res.self_keys.contains("local host"));
        assert_eq!(res.namings.len(), 1);
        assert_eq!(res.namings[0].name, "Marco Costa");
    }

    #[test]
    fn presence_fallback_names_sole_visible_remote_participant() {
        let mut aligner = ActivityAligner::default();
        // Self is always present; Elena is the sole remote participant present
        // from 0..20s and never emits a speaking indicator.
        aligner.ingest(ev("Me", ActivitySignal::Present, 0.0, 20.0, true));
        aligner.ingest(ev("Elena Vance", ActivitySignal::Present, 0.0, 20.0, false));

        let turns = [turn(1, Track::System, 2.0, 15.0)];
        let res = aligner.align(&turns, Setup::Headphones, &[]);
        assert_eq!(res.namings.len(), 1);
        assert_eq!(res.namings[0].name, "Elena Vance");
        assert_eq!(res.namings[0].source, ActivitySource::SoleVisiblePresence);
        assert_eq!(res.namings[0].ranges, [[2., 15.]]);
        assert_eq!(
            res.namings[0].cues,
            BTreeMap::from([(
                ActivitySignal::Present,
                BTreeSet::from([ActivityMethod::Unknown])
            )])
        );

        // Two distinct remote speakers overlapping one sole-visible participant
        // must NOT both get named as Elena (exclusivity guard).
        let multi_turns = [
            turn(1, Track::System, 1.0, 10.0),
            turn(2, Track::System, 10.5, 19.5),
        ];
        assert!(
            aligner
                .align(&multi_turns, Setup::Headphones, &[])
                .namings
                .is_empty()
        );

        // A generic remote co-occupant ("Guest 1") blocks sole-visible fallback.
        let mut with_guest = ActivityAligner::default();
        with_guest.ingest(ev("April West", ActivitySignal::Present, 0.0, 20.0, false));
        with_guest.ingest(ev("Guest 1", ActivitySignal::Present, 0.0, 20.0, false));
        assert!(
            with_guest
                .align(&turns, Setup::Headphones, &[])
                .namings
                .is_empty()
        );
    }

    #[test]
    fn deterministic_matcher_uses_name_alias_email_and_local_part_without_partial_merges() {
        let p = Person {
            aliases: vec!["Daria".into()],
            emails: vec!["d.solis@example.invalid".into()],
            ..Person::new(PersonId::parse("p-abcdef").unwrap(), "Daria Solis")
        };
        assert_eq!(
            match_person_deterministic("d.solis", std::slice::from_ref(&p), &[], &[])
                .unwrap()
                .id,
            p.id
        );
        assert_eq!(
            match_person_deterministic("dsolis", std::slice::from_ref(&p), &[], &[])
                .unwrap()
                .id,
            p.id
        );
        // Partial first name not in aliases never matches.
        let p2 = Person::new(PersonId::parse("p-123456").unwrap(), "Marco Costa");
        assert!(match_person_deterministic("Marco", &[p2], &[], &[]).is_none());
    }

    #[test]
    fn apply_activity_naming_respects_user_setting_modes() {
        let person = Person::new(PersonId::parse("p-abcdef").unwrap(), "Daria Solis");
        let naming = ActivityNaming {
            speaker_id: sid(1),
            name: "Daria Solis".into(),
            source: ActivitySource::SpeakingIndicator,
            cues: BTreeMap::new(),
            overlap_s: 12.0,
            dominance: 0.95,
            ranges: vec![[0.0, 12.0]],
        };

        let mut off = Speaker::new(sid(1), "system");
        assert!(!apply_activity_naming(
            &mut off,
            &person,
            &naming,
            UiSpeakerNaming::Off
        ));
        assert_eq!(off.assignment, Assignment::None);

        let mut suggested = Speaker::new(sid(1), "system");
        assert!(apply_activity_naming(
            &mut suggested,
            &person,
            &naming,
            UiSpeakerNaming::Suggest
        ));
        assert_eq!(suggested.assignment, Assignment::Suggested);
        assert_eq!(suggested.auto_source, Some(AutoNameSource::UiActivity));
        assert_eq!(suggested.suggestion.as_ref().unwrap().person_id, person.id);

        let mut auto = Speaker::new(sid(1), "system");
        assert!(apply_activity_naming(
            &mut auto,
            &person,
            &naming,
            UiSpeakerNaming::Auto
        ));
        assert_eq!(auto.assignment, Assignment::Auto);
        assert_eq!(auto.person_id, Some(person.id.clone()));
        assert_eq!(auto.auto_source, Some(AutoNameSource::UiActivity));

        // Without verified clean centroid ranges, `agreed_clean_ranges` returns
        // empty so overlapping/unverified speech never enrolls a voiceprint.
        let mut unverified_speaker = Speaker::new(sid(1), "system");
        unverified_speaker.centroid = Some(broscribe_core::schema::Centroid::new(
            "test-embed",
            &[1.0, 0.0],
            1,
        ));
        assert!(agreed_clean_ranges(&unverified_speaker, &naming).is_empty());
    }
}
