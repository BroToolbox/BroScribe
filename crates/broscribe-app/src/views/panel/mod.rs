//! Recording controls are IPC writes; closing this floating window never stops capture.
//!
//! - Every control (session buttons, language, title, participants, tags,
//!   notes, discard, retry, live decisions) keeps its own pending / done /
//!   failed status per recording (and per live row), shown beside it
//!   (`Status` / `Alert` roles) until the next action on that control for
//!   that recording; meters, other recordings, other rows and other events
//!   never clear it. A control waiting for the agent ignores a second
//!   submit for the same recording and never blocks another recording.
//! - Each request names the session it was made for. Its answer only
//!   changes drafts, the roster or tags while that session is still the one
//!   the control acts on: a result for an older session never touches a
//!   newer one. A new session clears the drafts and statuses of the
//!   previous one and resets the language to its own.
//! - A draft (note, tag, participant search) is cleared only after the
//!   agent accepted it, and only while it still holds exactly what was
//!   sent: text typed meanwhile stays. Enter submits; empty input is
//!   disabled.
//! - Participants are chosen with the shared [`PersonPicker`]: a registered
//!   person by ID, or a typed name through its explicit "Use typed name"
//!   (the agent creates a name-only person; no voice is learned). This
//!   confirms attendance only, never a voice.
//! - Tags are added literally from comma-separated input (`+tag` on the
//!   wire, so a typed `-x` adds `-x`) and removed with the chip's Remove.
//! - Titles and names reach the agent over IPC only, never a child's argv.
//!   Every recording (the active one and each stopped one not saved yet)
//!   has its own title field, renamed as itself.
//! - "Stop and save" queues the final pass; "Discard" asks first, says that
//!   capture continues until confirmed, and is offered for a stopped
//!   recording until it is saved. A stopped recording says whether it waits,
//!   is being processed, retries (with its countdown) or failed (with an
//!   explicit Retry); a saved one offers Open / Delete meeting and says how
//!   many live names await review in the meeting.
//! - The live transcript's model, the speaker analysis and the meeting
//!   reader report separately (loading, unavailable, degraded, turned off),
//!   with each track's capture, lost audio and the disk's headroom, and the
//!   low-disk warning before the protective stop. None of it ends capture.
//! - Live speaker turns (plan D) replace the track-only lines once they
//!   exist: the client keeps them from the authoritative `record.live`
//!   snapshot and `live_turn` upserts (never a lower revision), bounded like
//!   the agent's: the turns it published first go first (`record.live` lists
//!   them in that order), whatever their time, while rows show in time
//!   order. Name…, Confirm and Clear act on one row exactly as it was shown
//!   (revision, epoch, evidence); a row that changes, or leaves the preview,
//!   under an open picker closes it with nothing saved. A live name labels
//!   that line in the live transcript. Final processing can name the
//!   saved speaker and learn from agreeing live names.
//! - Only rows in view are rendered; the list measures each row once and
//!   again only when it changed, and meters or the clock never rebuild the
//!   rows. The clock ticks once a second only while something shown counts
//!   (recording, an automatic-stop or retry countdown) in a presented window.
//! - The live transcript follows the newest line while it is scrolled to
//!   the bottom. Scrolling up keeps the view where the user put it until
//!   they scroll back down; rows added or dropped elsewhere never move the
//!   rows in view. While a naming picker is open nothing scrolls by itself
//!   (the row, typed name and focus stay); closing it follows the newest
//!   line again only if the view did when it opened.
//! - Once the capture shown ends (the agent lists it as stopped or saved;
//!   a pending automatic stop is not an end) the panel closes, unless the
//!   user is still using it: a request in flight, an unsaved title, an open
//!   confirmation, a failure to read, a notification shown here. The final
//!   pass, notifications and recovery go on without it; the menu or a
//!   notification reopens it, and then it stays until the user closes it.
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::ui::kit::Button;
use crate::ui::kit::Input;
use broscribe_core::MeetingId;
use broscribe_core::names::folded_name;
use broscribe_ipc::live::{
    LiveAction, LiveAttributeOutcome, LiveAttributeParams, LiveIdentityState, LiveIdentityStatus,
    LiveSnapshot, LiveTurn, LiveTurnStatus, SuggestionSource, Track, UnresolvedReason,
};
use broscribe_ipc::protocol::{
    ParticipantAction, ReaderStatus, SavedRecording, StoppedRecording, StoppedRecordingState,
    WorkerProblem,
};
use broscribe_ipc::{
    AutoStopApp, AutoStopReason, AutoStopStatus, Call, CaptureWarning, DiskHealth, DiskLevel,
    Event, IpcError, JournalIssue, LiveSpeaker, PreviewState, RecordAutoStopParams, RecordingState,
    RecordingStatus, RequestId, TrackHealth, TrackState,
};
use broscribe_platform::overlay::{
    CaptureExclusion, OVERLAY_INSET, OverlayCapability, OverlayFocus, OverlayPlacement,
    OverlayPresence, OverlayRect, RecordingOverlay, right_center,
};
use broscribe_readers::{IncompleteReason, ManualAccessibility, ReaderHealth};
use gpui::StatefulInteractiveElement as _;
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{ActiveTheme as _, Disableable as _, Root};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, ExternalPaths, FollowMode,
    InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _, Pixels,
    Render, Role, SharedString, Stateful, StyleRefinement, Styled as _, Subscription,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowHandle, WindowKind, WindowOptions,
    div, px, size,
};
use serde_json::Value;

use crate::daemon::{DaemonClient, agent_error_text_in};
use crate::i18n::{self, Key, Locale};
use crate::jobs::failure_text;
use crate::launch::AgentStarter;
use crate::notify::NotificationHost;
use crate::state::{AppState, Route};
use crate::ui::format::{format_clock, spoken_position_in};
use crate::ui::kit;
use crate::ui::{text_line, timer_line};
use crate::views::delete_meeting::{DeleteEvent, DeleteMeetingPrompt};
use crate::views::meeting::typed_tags;
use crate::views::person_picker::{PersonChoice, PersonPicker, PersonPickerEvent};

/// The panel view: its controls, the live transcript list and rendering.
pub mod dock;
mod dock_view;
mod view;
pub(crate) use view::{DiscardItemIds, populate_discard_items};

#[derive(Clone, Debug, PartialEq)]
pub enum PreviewLine {
    Transcript {
        at_s: f64,
        speaker: LiveSpeaker,
        text: String,
    },
    Gap {
        from_s: f64,
        to_s: f64,
        track: Track,
    },
}
impl PreviewLine {
    fn at_s(&self) -> f64 {
        match self {
            Self::Transcript { at_s, .. } => *at_s,
            Self::Gap { from_s, .. } => *from_s,
        }
    }

    fn presentation_in(
        &self,
        locale: Locale,
    ) -> (String, &str, Option<&'static str>, &str, String) {
        match self {
            Self::Transcript {
                at_s,
                speaker,
                text,
            } => {
                let speaker = match speaker {
                    LiveSpeaker::Me => track_label_in(locale, Track::Mic),
                    LiveSpeaker::Others => track_label_in(locale, Track::System),
                    LiveSpeaker::Person { name, .. } => name.as_str(),
                };
                let spoken = i18n::fmt_in(
                    locale,
                    Key::PanelPreviewLine,
                    &[
                        ("speaker", speaker),
                        ("time", &spoken_position_in(locale, *at_s)),
                        ("text", text),
                    ],
                );
                (
                    format_clock(*at_s),
                    speaker,
                    Some(i18n::t_in(locale, Key::PanelPreview)),
                    text,
                    spoken,
                )
            }
            Self::Gap {
                from_s,
                to_s,
                track,
            } => {
                let gap = i18n::t_in(locale, Key::PanelGap);
                let track = track_label_in(locale, *track);
                let spoken = i18n::fmt_in(
                    locale,
                    Key::PanelGapRange,
                    &[
                        ("track", track),
                        ("start", &spoken_position_in(locale, *from_s)),
                        ("end", &spoken_position_in(locale, *to_s)),
                        ("gap", gap),
                    ],
                );
                (
                    format!("{}–{}", format_clock(*from_s), format_clock(*to_s)),
                    track,
                    None,
                    gap,
                    spoken,
                )
            }
        }
    }
}

/// Track-only preview lines kept (the preview is ephemeral; memory stays
/// bounded whatever the recording's length).
pub const PREVIEW_LINES_MAX: usize = 200;

/// Live turns kept: the agent's own bound (`LiveIdentitySettings::max_turns`).
/// The agent drops its oldest turns first, in the order it published them,
/// and the panel drops the same ones, so it never shows (or acts on) a row
/// the agent no longer has.
pub fn live_turns_max() -> usize {
    broscribe_ipc::live::LiveIdentitySettings::default().max_turns
}

/// What a capture warning is about: a later warning about the same thing
/// replaces the earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WarningSlot {
    Track(Track),
    Disk,
    Preview,
}

impl WarningSlot {
    fn of(warning: &CaptureWarning) -> Self {
        match warning {
            CaptureWarning::TrackDown { track, .. }
            | CaptureWarning::TrackResumed { track, .. } => Self::Track(*track),
            CaptureWarning::DiskLow { .. } => Self::Disk,
            CaptureWarning::PreviewUnavailable => Self::Preview,
        }
    }
}

fn legacy_failure(health: &broscribe_ipc::TrackHealth) -> bool {
    health.revision.is_none() && health.state != TrackState::Capturing
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrackCaptureState {
    Capturing,
    Restarting,
    Waiting,
    NoAccess,
    Unknown,
}

impl From<TrackState> for TrackCaptureState {
    fn from(state: TrackState) -> Self {
        match state {
            TrackState::Capturing => Self::Capturing,
            TrackState::Restarting => Self::Restarting,
            TrackState::Waiting => Self::Waiting,
        }
    }
}

pub(crate) struct TrackCapture<'a> {
    pub(crate) state: TrackCaptureState,
    dropped_frames: u64,
    resumed: Option<&'a CaptureWarning>,
}

#[derive(Default)]
pub struct PanelModel {
    detection_enabled: bool,
    pub recording: Option<RecordingState>,
    pub(crate) access: broscribe_ipc::CaptureAccess,
    /// Stopped recordings not saved yet (queued, processing, retrying,
    /// failed, or discarding).
    pub stopped: Vec<StoppedRecording>,
    /// Recordings this agent run saved as meetings, newest first.
    pub saved: Vec<SavedRecording>,
    /// Journals the agent's recovery could not bring back (or whose final
    /// job it could not queue): a damaged one is kept for repair, another
    /// is tried again by the agent's next sweep ([`save_failure`]).
    pub journal_issues: Vec<JournalIssue>,
    /// Whether the daemon currently reports a running background job.
    pub job_running: bool,
    /// The live preview's ASR worker (loading, ready, restarting, gone).
    pub preview: PreviewState,
    pub lines: VecDeque<PreviewLine>,
    /// How many lines were ever dropped from the front of `lines` (bounded,
    /// or cleared for a new session): `lines[i]` is line number
    /// `line_base + i` for as long as it is shown.
    line_base: u64,
    pub people: BTreeMap<String, String>,
    pub meters: [i16; 2],
    /// Live speaker turns of the active session, in time order; once any
    /// exist they replace the track-only transcript lines.
    pub turns: Vec<LiveTurn>,
    /// O(1) index from `turn_id` to its position in `turns`.
    turn_index: std::collections::HashMap<String, usize>,
    /// The turn IDs of `turns` in the order the agent first published
    /// them: its eviction order.
    arrivals: VecDeque<String>,
    pub identity: LiveIdentityState,
    /// Updates this subscriber missed (it read too slowly) since the last
    /// authoritative state.
    pub missed_updates: Option<u64>,
    /// The latest capture warnings of the active session, one per track,
    /// disk and preview feed.
    warnings: BTreeMap<WarningSlot, CaptureWarning>,
    /// Resume details that still need a fresh status read before they can be shown.
    pending_legacy_resumes: BTreeMap<WarningSlot, CaptureWarning>,
    last_meter: Option<Instant>,
    pending_meters: Option<[i16; 2]>,
    elapsed_anchor: Option<Instant>,
    /// A `record.live` snapshot is due (reconnect, lag, new session, stale
    /// decision).
    snapshot_wanted: bool,
    /// Turns changed since the snapshot in flight was requested, and whether
    /// each one is new since then.
    snapshot_pending: Option<BTreeMap<String, bool>>,
    /// Whether an identity event arrived during that request.
    snapshot_identity_event: bool,
    /// Bumped by every change except meters: the panel redoes its
    /// bookkeeping only when it moved.
    revision: u64,
    /// Bumped whenever the transcript's rows (turns or lines) change.
    rows_revision: u64,
    /// Bumped whenever any Speaking-now dock input from the daemon changes
    /// (session, turns, status, observed/expected rosters).
    dock_revision: u64,
}
impl PanelModel {
    /// Whole-dB display values suppress subpixel jitter; accepted changes ≤10 Hz.
    pub fn meters(&mut self, me: f32, others: f32, now: Instant) -> bool {
        let values = [me, others].map(|v| {
            if v.is_finite() {
                v.clamp(-120., 0.).round() as i16
            } else {
                -120
            }
        });
        if self
            .last_meter
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(100))
        {
            self.pending_meters = Some(values);
            return false;
        }
        self.pending_meters = None;
        self.last_meter = Some(now);
        if values == self.meters {
            return false;
        }
        self.meters = values;
        true
    }

    pub fn meter_flush_delay(&self, now: Instant) -> Option<Duration> {
        self.pending_meters?;
        Some(self.last_meter.map_or(Duration::ZERO, |last| {
            Duration::from_millis(100).saturating_sub(now.duration_since(last))
        }))
    }

    pub fn flush_meters(&mut self, now: Instant) -> bool {
        let Some(values) = self.pending_meters.take() else {
            return false;
        };
        self.meters(values[0] as f32, values[1] as f32, now)
    }

    /// Applies one event; `true` when anything shown changed. Meters never
    /// move [`Self::revision`] or the transcript's rows.
    pub fn apply(&mut self, event: &Event, now: Instant) -> bool {
        if let Event::Meters {
            me_dbfs,
            others_dbfs,
        } = event
        {
            return self.meters(*me_dbfs, *others_dbfs, now);
        }
        let changed = self.apply_content(event, now);
        if changed {
            self.revision += 1;
        }
        changed
    }

    fn apply_content(&mut self, event: &Event, now: Instant) -> bool {
        match event {
            Event::State(state) => {
                let mut recording = state.recording.clone();
                if let (Some(previous), Some(incoming)) = (&self.recording, &mut recording)
                    && previous.session_id == incoming.session_id
                {
                    // A concurrent state publish can arrive after a newer
                    // one. Journal marks only append or evict from the front.
                    if previous.marks.last().map(|mark| mark.number)
                        > incoming.marks.last().map(|mark| mark.number)
                    {
                        incoming.marks.clone_from(&previous.marks);
                    }
                    for old in &previous.health.tracks {
                        match incoming
                            .health
                            .tracks
                            .iter_mut()
                            .find(|h| h.track == old.track)
                        {
                            Some(health)
                                if old.revision > health.revision
                                    || (legacy_failure(old)
                                        && health.revision.is_none()
                                        && health.state == TrackState::Capturing) =>
                            {
                                // Hold legacy failure evidence until a fenced
                                // read confirms recovery, even across a resubscribe.
                                let dropped_frames = health.dropped_frames.max(old.dropped_frames);
                                health.clone_from(old);
                                health.dropped_frames = dropped_frames;
                            }
                            None if legacy_failure(old) => incoming.health.tracks.push(old.clone()),
                            _ => {}
                        }
                    }
                }
                if self.recording.as_ref().map(|r| &r.session_id)
                    != recording.as_ref().map(|r| &r.session_id)
                {
                    self.line_base += self.lines.len() as u64;
                    self.lines.clear();
                    self.people.clear();
                    self.turns.clear();
                    self.turn_index.clear();
                    self.arrivals.clear();
                    self.identity = LiveIdentityState::default();
                    self.warnings.clear();
                    self.pending_legacy_resumes.clear();
                    self.snapshot_pending = None;
                    self.snapshot_wanted = state.recording.is_some();
                    self.last_meter = None;
                    self.meters = [-120; 2];
                    self.pending_meters = None;
                    self.rows_revision += 1;
                    self.dock_revision += 1;
                } else if let Some((previous, incoming)) =
                    self.recording.as_ref().zip(recording.as_ref())
                {
                    if previous.health.track_pauses != incoming.health.track_pauses
                        || previous.marks != incoming.marks
                    {
                        self.rows_revision += 1;
                    }
                    if previous.status != incoming.status
                        || previous.observed_roster != incoming.observed_roster
                        || previous.expected_roster != incoming.expected_roster
                    {
                        self.dock_revision += 1;
                    }
                }
                // The authoritative state: whatever was missed is in it,
                // except live rows (the snapshot request brings those).
                let job_running = state.jobs.running.is_some();
                let mut changed = self.recording != recording
                    || self.access != state.access
                    || self.detection_enabled != state.detection_enabled
                    || self.preview != state.preview
                    || self.stopped != state.stopped
                    || self.saved != state.saved
                    || self.journal_issues != state.journal_issues
                    || self.job_running != job_running
                    || self.missed_updates.is_some();
                self.missed_updates = None;
                self.elapsed_anchor = Some(now);
                self.recording = recording;
                self.access = state.access;
                self.detection_enabled = state.detection_enabled;
                self.stopped = state.stopped.clone();
                self.saved = state.saved.clone();
                self.journal_issues = state.journal_issues.clone();
                self.job_running = job_running;
                self.preview = state.preview.clone();
                // A later track snapshot supersedes a warning even if the
                // client missed the track's recovery event.
                if let Some(recording) = &self.recording {
                    for health in &recording.health.tracks {
                        let slot = WarningSlot::Track(health.track);
                        if health.revision.is_some() {
                            self.pending_legacy_resumes.remove(&slot);
                        }
                        if self
                            .warnings
                            .get(&slot)
                            .is_some_and(|warning| health.revision > warning.track_revision())
                        {
                            self.warnings.remove(&slot);
                            changed = true;
                        }
                    }
                }
                // A disk warning stays until a snapshot reports the disk Ok,
                // so one that arrives after an Ok snapshot shows at once
                // (the agent sends the two in either order). Limit: nothing
                // orders a snapshot against the warning, so a stale Ok
                // snapshot arriving after the warning clears the alert
                // until a later Warning (or Low) snapshot shows it again.
                if self
                    .recording
                    .as_ref()
                    .and_then(|r| r.health.disk)
                    .is_some_and(|d| d.level == DiskLevel::Ok)
                {
                    self.warnings.remove(&WarningSlot::Disk);
                }
                changed
            }
            // Live-preview events name the recording that produced them: a
            // stopped one's late output never changes the shown recording.
            Event::Preview {
                session_id,
                preview,
            } => {
                if self.active_session() != Some(session_id.as_str()) {
                    return false;
                }
                let changed = self.preview != *preview;
                self.preview = preview.clone();
                changed
            }
            Event::CaptureWarning {
                session_id,
                warning,
            } => {
                if self.active_session() != Some(session_id.as_str()) {
                    return false;
                }
                let slot = WarningSlot::of(warning);
                if let WarningSlot::Track(track) = slot {
                    let revision = warning.track_revision();
                    let latest = self
                        .recording
                        .as_ref()
                        .and_then(|r| r.health.tracks.iter().find(|h| h.track == track))
                        .and_then(|h| h.revision)
                        .max(
                            self.warnings
                                .get(&slot)
                                .and_then(CaptureWarning::track_revision),
                        );
                    if revision < latest {
                        return false;
                    }
                    if matches!(warning, CaptureWarning::TrackResumed { revision: None, .. })
                        && self.legacy_track_failed(track)
                    {
                        self.pending_legacy_resumes.insert(slot, warning.clone());
                        return false;
                    }
                    self.pending_legacy_resumes.remove(&slot);
                }
                self.warnings.insert(slot, warning.clone()).as_ref() != Some(warning)
            }
            Event::LiveTranscript {
                session_id,
                segment,
            } => {
                if self.active_session() != Some(session_id.as_str()) {
                    return false;
                }
                if let LiveSpeaker::Person { person_id, name } = &segment.speaker {
                    self.people.insert(person_id.clone(), name.clone());
                }
                self.push(PreviewLine::Transcript {
                    at_s: segment.start_s,
                    speaker: segment.speaker.clone(),
                    text: segment.text.clone(),
                });
                true
            }
            Event::PreviewGap {
                session_id,
                track,
                from_s,
                to_s,
            } => {
                if self.active_session() != Some(session_id.as_str()) {
                    return false;
                }
                self.push(PreviewLine::Gap {
                    from_s: *from_s,
                    to_s: *to_s,
                    track: *track,
                });
                true
            }
            Event::Lagged { dropped } => {
                self.missed_updates = Some(self.missed_updates.unwrap_or(0) + dropped);
                self.job_running = false;
                self.want_snapshot();
                true
            }
            Event::LiveTurn(turn) => self.upsert_turn((**turn).clone()),
            Event::LiveIdentity {
                session_id,
                identity,
            } => {
                if self.active_session() != Some(session_id.as_str()) {
                    return false;
                }
                self.snapshot_identity_event |= self.snapshot_pending.is_some();
                let changed = self.identity != *identity;
                self.identity = identity.clone();
                changed
            }
            _ => false,
        }
    }

    /// The connection to the agent was lost: the rows stay as they were and
    /// the authoritative ones are fetched again on reconnect. Nothing is
    /// claimed about the preview meanwhile (the panel says the agent is
    /// disconnected).
    pub fn disconnected(&mut self) {
        let elapsed = self.elapsed_s(Instant::now());
        if let Some(recording) = &mut self.recording {
            recording.elapsed_s = elapsed;
        }
        self.elapsed_anchor = None;
        self.pending_meters = None;
        self.job_running = false;
        self.revision += 1;
    }

    /// Bumped by every change except meters.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Bumped whenever the transcript's rows change.
    pub fn rows_revision(&self) -> u64 {
        self.rows_revision
    }

    /// Bumped whenever any Speaking-now dock input from the daemon changes.
    pub fn dock_revision(&self) -> u64 {
        self.dock_revision
    }

    /// The latest capture warnings of the active session.
    pub fn capture_warnings(&self) -> impl Iterator<Item = &CaptureWarning> {
        self.warnings.values()
    }

    pub(crate) fn has_legacy_tracks(&self) -> bool {
        self.recording.as_ref().is_some_and(|recording| {
            recording
                .health
                .tracks
                .iter()
                .any(|health| health.revision.is_none())
        }) || self.warnings.values().any(|warning| {
            matches!(
                warning,
                CaptureWarning::TrackDown { revision: None, .. }
                    | CaptureWarning::TrackResumed { revision: None, .. }
            )
        })
    }

    pub(crate) fn has_legacy_track_failure(&self) -> bool {
        [Track::Mic, Track::System]
            .into_iter()
            .any(|track| self.legacy_track_failed(track))
    }

    fn legacy_track_failed(&self, track: Track) -> bool {
        self.recording.as_ref().is_some_and(|recording| {
            recording
                .health
                .tracks
                .iter()
                .any(|health| health.track == track && legacy_failure(health))
        }) || matches!(
            self.warnings.get(&WarningSlot::Track(track)),
            Some(CaptureWarning::TrackDown { revision: None, .. })
        )
    }

    pub(crate) fn legacy_recovery_hint(&self, state: &broscribe_ipc::DaemonState) -> bool {
        state.recording.as_ref().is_some_and(|recording| {
            self.active_session() == Some(&recording.session_id)
                && recording.health.tracks.iter().any(|health| {
                    health.revision.is_none()
                        && health.state == TrackState::Capturing
                        && self.legacy_track_failed(health.track)
                })
        })
    }

    /// The caller fenced this read against every newer piece of track evidence.
    /// Only take legacy track health. The stream still owns other state.
    pub(crate) fn reconcile_legacy_tracks(&mut self, state: broscribe_ipc::DaemonState) -> bool {
        let Some(recording) = state.recording else {
            return false;
        };
        if self.active_session() != Some(&recording.session_id) {
            return false;
        }
        let mut changed = false;
        for mut health in recording.health.tracks {
            let slot = WarningSlot::Track(health.track);
            if health.revision.is_some()
                || self
                    .warnings
                    .get(&slot)
                    .and_then(CaptureWarning::track_revision)
                    .is_some()
            {
                continue;
            }
            let tracks = &mut self
                .recording
                .as_mut()
                .expect("same recording")
                .health
                .tracks;
            let track = health.track;
            let recovered = health.state == TrackState::Capturing;
            if let Some(current) = tracks.iter_mut().find(|current| current.track == track) {
                if current.revision.is_some() {
                    continue;
                }
                health.dropped_frames = health.dropped_frames.max(current.dropped_frames);
                changed |= *current != health;
                *current = health;
            } else {
                tracks.push(health);
                changed = true;
            }
            if recovered {
                if let Some(warning) = self.pending_legacy_resumes.remove(&slot) {
                    self.warnings.insert(slot, warning);
                    changed = true;
                } else if matches!(
                    self.warnings.get(&slot),
                    Some(CaptureWarning::TrackDown { .. })
                ) {
                    self.warnings.remove(&slot);
                    changed = true;
                }
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    pub(crate) fn track_capture(
        &self,
        recording: &RecordingState,
        track: Track,
    ) -> TrackCapture<'_> {
        let health = recording.health.tracks.iter().find(|h| h.track == track);
        let warning = self.warnings.get(&WarningSlot::Track(track));
        let snapshot = health.map(|h| h.state);
        // A failure can reach the app before the health snapshot does.
        // Treat absent health as unknown unless a failure already arrived.
        let state = match (self.access.denied(track), snapshot, warning) {
            (true, _, _) => TrackCaptureState::NoAccess,
            (false, Some(TrackState::Capturing) | None, Some(CaptureWarning::TrackDown { .. })) => {
                TrackCaptureState::Waiting
            }
            (false, _, Some(w @ CaptureWarning::TrackResumed { .. }))
                if w.track_revision() > health.and_then(|h| h.revision) =>
            {
                TrackCaptureState::Capturing
            }
            (false, Some(state), _) => state.into(),
            (false, None, _) => TrackCaptureState::Unknown,
        };
        TrackCapture {
            state,
            dropped_frames: health.map_or(0, |h| h.dropped_frames),
            resumed: warning.filter(|w| {
                state == TrackCaptureState::Capturing
                    && matches!(w, CaptureWarning::TrackResumed { .. })
            }),
        }
    }

    fn push(&mut self, line: PreviewLine) {
        if self.lines.len() == PREVIEW_LINES_MAX {
            self.lines.pop_front();
            self.line_base += 1;
        }
        self.lines.push_back(line);
        self.rows_revision += 1;
    }

    /// The line numbered `key` (see `line_base`), while it is shown.
    pub fn line(&self, key: u64) -> Option<&PreviewLine> {
        let ix = usize::try_from(key.checked_sub(self.line_base)?).ok()?;
        self.lines.get(ix)
    }

    /// The shown lines with their stable numbers.
    pub fn numbered_lines(&self) -> impl Iterator<Item = (u64, &PreviewLine)> {
        (self.line_base..).zip(&self.lines)
    }

    /// `record.lang` for `session` as shown.
    pub fn language_action(session_id: &str, language: &str) -> Call {
        Call::RecordLanguage {
            session_id: session_id.to_owned(),
            language: language.trim().to_owned(),
        }
    }

    pub fn elapsed_s(&self, now: Instant) -> f64 {
        self.recording.as_ref().map_or(0., |recording| {
            recording.elapsed_s
                + if recording.status == RecordingStatus::Recording {
                    self.elapsed_anchor
                        .map_or(0., |anchor| now.duration_since(anchor).as_secs_f64())
                } else {
                    0.
                }
        })
    }

    pub fn active_session(&self) -> Option<&str> {
        self.recording.as_ref().map(|r| r.session_id.as_str())
    }

    /// Time since the last state snapshot arrived (countdowns shown from it).
    pub fn since_state(&self, now: Instant) -> Duration {
        self.elapsed_anchor.map_or(Duration::ZERO, |anchor| {
            now.saturating_duration_since(anchor)
        })
    }

    /// Whether `session` is the active recording or a stopped one not saved yet.
    pub fn knows_session(&self, session: &str) -> bool {
        self.active_session() == Some(session)
            || self.stopped.iter().any(|s| s.session_id == session)
    }

    /// The stopped, unsaved recording `session`.
    pub fn stopped_session(&self, session: &str) -> Option<&StoppedRecording> {
        self.stopped.iter().find(|s| s.session_id == session)
    }

    /// Every session a title editor renames, with its title: the active
    /// recording, then each stopped one not being discarded (oldest first).
    pub fn title_targets(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.recording
            .iter()
            .map(|r| (r.session_id.as_str(), r.title.as_deref()))
            .chain(
                self.stopped
                    .iter()
                    .filter(|s| s.state.is_pending_save())
                    .map(|s| (s.session_id.as_str(), s.title.as_deref())),
            )
    }

    /// Whether `session` can still be renamed, discarded or retried
    /// (recording, or stopped and not being discarded).
    pub fn discardable(&self, session: &str) -> bool {
        self.active_session() == Some(session)
            || self
                .stopped_session(session)
                .is_some_and(|s| s.state.is_pending_save())
    }

    /// Inserts or replaces a turn of the active session: a lower revision
    /// than the one held is a late update and is ignored. A new turn may
    /// push the oldest ones out, as the agent does.
    pub fn upsert_turn(&mut self, turn: LiveTurn) -> bool {
        if self.active_session() != Some(turn.session_id.as_str()) {
            return false;
        }
        if self.turn(&turn.turn_id).is_some() {
            return self.replace_turn(turn);
        }
        if let Some(pending) = &mut self.snapshot_pending {
            // The agent publishes a new turn at revision 1.
            pending.insert(turn.turn_id.clone(), turn.revision == 1);
        }
        self.arrivals.push_back(turn.turn_id.clone());
        let at = self
            .turns
            .partition_point(|t| (t.start_s, t.track) <= (turn.start_s, turn.track));
        self.turns.insert(at, turn);
        self.evict_turns();
        self.rebuild_turn_index();
        self.rows_revision += 1;
        self.dock_revision += 1;
        self.revision += 1;
        true
    }

    /// Replaces a turn still held (the answer to a decision on it); a turn
    /// already dropped is never brought back.
    pub fn replace_turn(&mut self, turn: LiveTurn) -> bool {
        if self.active_session() != Some(turn.session_id.as_str()) {
            return false;
        }
        let Some(&idx) = self.turn_index.get(&turn.turn_id) else {
            return false;
        };
        let Some(held) = self.turns.get_mut(idx) else {
            return false;
        };
        if held.revision > turn.revision || *held == turn {
            return false;
        }
        // An event or the answer to a naming: either is newer than the
        // snapshot in flight.
        if let Some(pending) = &mut self.snapshot_pending {
            pending.entry(turn.turn_id.clone()).or_insert(false);
        }
        *held = turn;
        self.rows_revision += 1;
        self.dock_revision += 1;
        self.revision += 1;
        true
    }

    fn rebuild_turn_index(&mut self) {
        self.turn_index.clear();
        self.turn_index.reserve(self.turns.len());
        for (i, t) in self.turns.iter().enumerate() {
            self.turn_index.insert(t.turn_id.clone(), i);
        }
    }

    /// Drops the oldest published turns beyond the agent's bound.
    fn evict_turns(&mut self) {
        let max = live_turns_max();
        if self.arrivals.len() <= max {
            return;
        }
        let mut gone = BTreeSet::new();
        while self.arrivals.len() > max {
            gone.extend(self.arrivals.pop_front());
        }
        self.turns.retain(|t| !gone.contains(&t.turn_id));
    }

    /// Asks for an authoritative `record.live` snapshot.
    pub fn want_snapshot(&mut self) {
        self.snapshot_wanted = self.recording.is_some();
    }

    /// The session whose snapshot should be requested now, if one is due
    /// and none is in flight.
    pub fn take_snapshot_request(&mut self) -> Option<String> {
        if !self.snapshot_wanted || self.snapshot_pending.is_some() {
            return None;
        }
        let session = self.active_session()?.to_owned();
        self.snapshot_wanted = false;
        self.snapshot_pending = Some(BTreeMap::new());
        self.snapshot_identity_event = false;
        Some(session)
    }

    /// Applies the answer to the snapshot request made for `session`
    /// (`None`: it failed). An answer for a session that is no longer active
    /// changes nothing. The snapshot replaces every row, except turns that
    /// changed after it was requested and have a higher revision than its
    /// copy, such as one the user just named; the agent's bound applies to
    /// the result.
    pub fn apply_snapshot(&mut self, session: &str, snapshot: Option<LiveSnapshot>) -> bool {
        if self.active_session() != Some(session) {
            return false;
        }
        let Some(pending) = self.snapshot_pending.take() else {
            return false;
        };
        let Some(snapshot) = snapshot.filter(|s| s.session_id == session) else {
            return false;
        };
        let mut turns = snapshot.turns;
        turns.retain(|t| t.session_id == snapshot.session_id);
        // The agent's own order (it publishes turns as their segments
        // close), then what arrived after the snapshot was requested.
        let mut arrivals: VecDeque<String> = turns.iter().map(|t| t.turn_id.clone()).collect();
        let held = std::mem::take(&mut self.turns);
        let held_order = std::mem::take(&mut self.arrivals);
        for id in held_order {
            let Some(&new) = pending.get(&id) else {
                continue;
            };
            let Some(held) = held.iter().find(|t| t.turn_id == id) else {
                continue;
            };
            match turns.iter_mut().find(|t| t.turn_id == id) {
                Some(t) if t.revision < held.revision => *t = held.clone(),
                None if new => {
                    turns.push(held.clone());
                    arrivals.push_back(id);
                }
                // The snapshot has it as new, or the agent dropped it.
                _ => {}
            }
        }
        turns.sort_by(|a, b| {
            (a.start_s, a.track)
                .partial_cmp(&(b.start_s, b.track))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.turns = turns;
        self.arrivals = arrivals;
        self.evict_turns();
        self.rebuild_turn_index();
        if !self.snapshot_identity_event || snapshot.identity.epoch > self.identity.epoch {
            self.identity = snapshot.identity;
        }
        self.rows_revision += 1;
        self.dock_revision += 1;
        self.revision += 1;
        true
    }

    pub fn turn(&self, turn_id: &str) -> Option<&LiveTurn> {
        let &idx = self.turn_index.get(turn_id)?;
        self.turns.get(idx)
    }

    /// Applies the answer to `record.auto_stop` for `session`: a newer
    /// snapshot of the binding wins over it.
    pub fn apply_auto_stop(&mut self, session: &str, answer: AutoStopStatus) -> bool {
        let Some(recording) = self.recording.as_mut().filter(|r| r.session_id == session) else {
            return false;
        };
        if recording
            .auto_stop
            .as_ref()
            .is_some_and(|held| held.generation > answer.generation)
        {
            return false;
        }
        recording.auto_stop = Some(answer);
        self.revision += 1;
        true
    }
}

/// A command on the whole recording; [`SessionCommand::call`] names the
/// session the panel shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCommand {
    Stop,
    Pause,
    Resume,
    ProcessNow,
}

impl SessionCommand {
    pub fn call(self, session_id: String) -> Call {
        match self {
            Self::Stop => Call::RecordStop { session_id },
            Self::Pause => Call::RecordPause { session_id },
            Self::Resume => Call::RecordResume { session_id },
            Self::ProcessNow => Call::RecordProcessNow { session_id },
        }
    }
}

// ---- controls (pure, tested) ----

/// A group of panel controls with one status line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Control {
    Start,
    /// Pause / Resume, Stop and save, Process now.
    Session,
    Language,
    /// Rename one recording (active, or stopped and not saved yet).
    Title,
    /// Confirm a participant (picker).
    Participant,
    /// Remove a confirmed participant.
    Roster,
    Note,
    Tag,
    Discard,
    /// Run a stopped recording's failed processing again.
    Retry,
    /// Resolve a legacy journal with no library identity.
    ResolveJournal,
    /// A decision on one live turn (name, confirm, clear).
    Live,
    /// Automatic stop: turn on/off, link a call, Keep recording.
    AutoStop,
}

impl Control {
    /// Controls of one recording that outlive the capture: they act on a
    /// stopped recording too, and their result belongs to that recording
    /// wherever it is listed.
    fn per_recording(self) -> bool {
        matches!(
            self,
            Self::Session | Self::Title | Self::Discard | Self::Retry | Self::ResolveJournal
        )
    }
}

/// What one status belongs to: a control, the recording it acted on and,
/// for a live decision, the turn. A result never shows for, or is cleared
/// by, another recording or turn.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ControlKey {
    control: Control,
    session: Option<String>,
    turn: Option<String>,
}

impl ControlKey {
    fn new(control: Control, session: Option<&str>) -> Self {
        Self {
            control,
            session: session.map(str::to_owned),
            turn: None,
        }
    }

    fn live(session: &str, turn: &str) -> Self {
        Self {
            control: Control::Live,
            session: Some(session.to_owned()),
            turn: Some(turn.to_owned()),
        }
    }
}

/// A saved meeting a status can open, or offer to delete.
#[derive(Clone, Debug, PartialEq)]
pub struct MeetingLink {
    pub meeting_id: String,
    pub offer_delete: bool,
}

/// Keep responses independent of the display language. User-supplied names
/// and diagnostic details are never translated.
#[derive(Clone, Debug, PartialEq)]
pub enum ControlText {
    Label(Key),
    Speaker(Key, Option<String>),
    Attendance(Key, String),
    AutoStop(String),
    Mark(Key, String),
    Language(String, f64),
    Agent(IpcError),
    Start(IpcError, bool),
    Deleted(Box<crate::views::delete_meeting::DeletedText>),
}

impl From<Key> for ControlText {
    fn from(key: Key) -> Self {
        Self::Label(key)
    }
}

impl ControlText {
    pub fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Label(key) => i18n::t_in(locale, *key).into(),
            Self::Speaker(key, name) => i18n::fmt_in(
                locale,
                *key,
                &[(
                    "name",
                    name.as_deref()
                        .unwrap_or_else(|| i18n::t_in(locale, Key::PanelPerson)),
                )],
            ),
            Self::Attendance(key, label) => i18n::fmt_in(locale, *key, &[("label", label)]),
            Self::AutoStop(app) => i18n::fmt_in(locale, Key::PanelStopOn, &[("app", app)]),
            Self::Mark(key, time) => i18n::fmt_in(locale, *key, &[("time", time)]),
            Self::Language(code, at) => i18n::fmt_in(
                locale,
                Key::RecordLanguageSet,
                &[
                    ("name", &crate::ui::format::language_name_in(locale, code)),
                    ("position", &spoken_position_in(locale, *at)),
                ],
            ),
            Self::Agent(error) => control_error_in(locale, error),
            Self::Start(error, setup) => {
                crate::daemon::start_refusal(error, *setup).words_in(locale)
            }
            Self::Deleted(text) => text.text_in(locale),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ControlStatus {
    Pending,
    Done {
        text: ControlText,
        meeting: Option<MeetingLink>,
    },
    MeetingDeleted {
        text: ControlText,
        details: String,
        folder: Option<std::path::PathBuf>,
    },
    Failed(ControlText),
}

impl ControlStatus {
    fn done(text: impl Into<ControlText>) -> Self {
        Self::Done {
            text: text.into(),
            meeting: None,
        }
    }
}

struct ControlState {
    status: ControlStatus,
    generation: u64,
}

/// A registered person in the confirmed roster.
#[derive(Clone, Debug, PartialEq)]
pub struct RosterPerson {
    pub name: String,
    pub emails: Vec<String>,
}

/// WRT-04. The agent's partial-outcome message contains a person ID and an
/// inner refusal code. Give the user the recovery step without either value.
pub fn control_error_in(locale: Locale, error: &IpcError) -> String {
    let key = match error.code.as_str() {
        "stale_session" => Key::FeedbackAgentStaleSession,
        "stale_turn" | "stale_revision" | "stale_evidence" => Key::FeedbackAgentStaleTurn,
        "partial_outcome" => Key::FeedbackAgentPartialOutcome,
        "stale_binding" => Key::FeedbackAgentStaleBinding,
        "not_found" => Key::FeedbackAgentPersonMissing,
        "not_retryable" => Key::FeedbackAgentNotRetryable,
        _ => return agent_error_text_in(locale, error),
    };
    i18n::t_in(locale, key).to_owned()
}

#[cfg(test)]
pub fn control_error(error: &IpcError) -> String {
    control_error_in(Locale::EnUs, error)
}

/// The speaker label of a live turn's track.
pub fn track_label_in(locale: Locale, track: Track) -> &'static str {
    i18n::t_in(
        locale,
        match track {
            Track::Mic => Key::ActionsMe,
            Track::System => Key::MeterOthers,
        },
    )
}

/// The short status on the row. Evidence belongs on a separate caption.
pub fn turn_badge_in(locale: Locale, turn: &LiveTurn) -> String {
    let (key, name) = match turn.status {
        LiveTurnStatus::Named => (Key::PanelNamedByYou, turn.named.as_ref()),
        LiveTurnStatus::Suggested => (
            Key::ReviewSuggested,
            turn.suggestion.as_ref().map(|s| &s.person),
        ),
        LiveTurnStatus::Voice => {
            return turn.voice.map_or_else(
                || i18n::t_in(locale, Key::PeopleSectionVoice).to_owned(),
                |number| crate::ui::format::voice_number_in(locale, number),
            );
        }
        LiveTurnStatus::Unresolved => (Key::AboutUnresolved, None),
        LiveTurnStatus::Preview => (Key::PanelPreview, None),
    };
    let label = i18n::t_in(locale, key);
    name.map_or_else(
        || label.to_owned(),
        |person| format!("{label} · {}", person.name),
    )
}

fn turn_qualifier_in(locale: Locale, turn: &LiveTurn) -> Option<String> {
    let mut parts = Vec::new();
    match turn.status {
        LiveTurnStatus::Suggested => {
            parts.extend(
                turn.voice
                    .map(|number| crate::ui::format::voice_number_in(locale, number)),
            );
            if let Some(s) = &turn.suggestion {
                if s.source == SuggestionSource::Session {
                    parts.push(i18n::t_in(locale, Key::PanelFromSession).into());
                }
                if s.uncalibrated {
                    parts.push(i18n::t_in(locale, Key::PanelUncalibrated).into());
                }
            }
        }
        LiveTurnStatus::Unresolved => parts.push(
            i18n::t_in(
                locale,
                match turn.unresolved {
                    Some(UnresolvedReason::Mixed) => Key::PanelMixed,
                    Some(UnresolvedReason::Overlap) => Key::PanelOverlap,
                    Some(UnresolvedReason::Unsupported) | None => Key::PanelUnclear,
                },
            )
            .into(),
        ),
        _ => {}
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Accessible name for one live row.
fn spoken_turn_line_in(locale: Locale, turn: &LiveTurn) -> String {
    let mut speaker = turn_badge_in(locale, turn);
    if let Some(qualifier) = turn_qualifier_in(locale, turn) {
        speaker.push_str(" · ");
        speaker.push_str(&qualifier);
    }
    i18n::fmt_in(
        locale,
        Key::PanelSpokenLine,
        &[
            ("time", &spoken_position_in(locale, turn.start_s)),
            ("track", track_label_in(locale, turn.track)),
            ("speaker", &speaker),
            ("text", &turn.text),
        ],
    )
}

/// The row as the user saw it when acting on it: what
/// `record.live_attribute` must name so a changed row is refused.
#[derive(Clone, Debug, PartialEq)]
pub struct ShownTurn {
    pub session_id: String,
    pub turn_id: String,
    pub revision: u64,
    pub epoch: u64,
    pub evidence: String,
    pub start_s: f64,
    pub end_s: f64,
    pub track: Track,
    status: LiveTurnStatus,
    suggested_person: Option<String>,
    named_person: Option<String>,
}

impl ShownTurn {
    pub fn of(turn: &LiveTurn) -> Self {
        Self {
            session_id: turn.session_id.clone(),
            turn_id: turn.turn_id.clone(),
            revision: turn.revision,
            epoch: turn.epoch,
            evidence: turn.evidence.clone(),
            start_s: turn.start_s,
            end_s: turn.end_s,
            track: turn.track,
            status: turn.status,
            suggested_person: turn
                .suggestion
                .as_ref()
                .map(|suggestion| suggestion.person.person_id.clone()),
            named_person: turn.named.as_ref().map(|person| person.person_id.clone()),
        }
    }

    /// The frame's identity for controls that must drop an in-progress
    /// press when the turn or decision changes.
    fn element_version(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};

        let mut hash = std::hash::DefaultHasher::new();
        (
            &self.session_id,
            &self.turn_id,
            self.revision,
            self.epoch,
            &self.evidence,
            self.start_s.to_bits(),
            self.end_s.to_bits(),
            self.track as u8,
            self.status as u8,
            &self.suggested_person,
            &self.named_person,
        )
            .hash(&mut hash);
        hash.finish()
    }

    /// `record.live_attribute` for this exact row.
    pub fn call(&self, action: LiveAction, person_ref: Option<String>) -> Call {
        Call::RecordLiveAttribute(LiveAttributeParams {
            session_id: self.session_id.clone(),
            request_id: RequestId::random(),
            turn_id: self.turn_id.clone(),
            revision: self.revision,
            epoch: self.epoch,
            evidence: self.evidence.clone(),
            action,
            person_ref,
        })
    }
}

/// The status of an answered live decision.
pub fn live_outcome(outcome: &LiveAttributeOutcome, action: LiveAction) -> ControlStatus {
    let key = match action {
        LiveAction::Name if outcome.created_person_id.is_some() => Key::PanelNamedNew,
        LiveAction::Name => Key::PanelNamed,
        LiveAction::Confirm => Key::PanelConfirmed,
        LiveAction::Clear => return ControlStatus::done(Key::PanelCleared),
    };
    ControlStatus::done(ControlText::Speaker(
        key,
        outcome.turn.named.as_ref().map(|p| p.name.clone()),
    ))
}

/// Why a live worker (preview or speaker analysis) is not running.
pub fn worker_problem_in(locale: Locale, problem: WorkerProblem) -> &'static str {
    i18n::t_in(
        locale,
        match problem {
            WorkerProblem::StartFailed => Key::PanelWorkerStart,
            WorkerProblem::Exited => Key::PanelWorkerExited,
            WorkerProblem::Silent => Key::PanelWorkerSilent,
            WorkerProblem::Stalled => Key::PanelWorkerStalled,
            WorkerProblem::LoadTimeout => Key::PanelWorkerTimeout,
            WorkerProblem::InvalidSettings => Key::PanelWorkerSettings,
            WorkerProblem::ModelMissing => Key::PanelWorkerMissing,
        },
    )
}

fn worker_notice_in(locale: Locale, key: Key, reason: WorkerProblem) -> String {
    i18n::fmt_in(
        locale,
        key,
        &[("reason", worker_problem_in(locale, reason))],
    )
}

/// What live speaker analysis is doing, independently of transcription.
pub fn identity_notice_in(locale: Locale, identity: &LiveIdentityState) -> Option<String> {
    Some(match &identity.status {
        LiveIdentityStatus::Idle | LiveIdentityStatus::Ready => return None,
        LiveIdentityStatus::Disabled => i18n::t_in(locale, Key::PanelSpeakerOff).into(),
        LiveIdentityStatus::Loading { .. } => i18n::t_in(locale, Key::PanelSpeakerLoading).into(),
        LiveIdentityStatus::Behind => i18n::t_in(locale, Key::PanelSpeakerBehind).into(),
        LiveIdentityStatus::Restarting { reason } => {
            worker_notice_in(locale, Key::PanelSpeakerRestart, *reason)
        }
        LiveIdentityStatus::Unavailable { reason } => {
            worker_notice_in(locale, Key::PanelSpeakerUnavailable, *reason)
        }
    })
}

/// The preview worker can fail independently of recording.
pub fn preview_notice_in(locale: Locale, preview: &PreviewState) -> Option<String> {
    Some(match preview {
        PreviewState::Ready { .. } => return None,
        PreviewState::Off => i18n::t_in(locale, Key::PanelTranscriptOff).into(),
        PreviewState::Loading { .. } => i18n::t_in(locale, Key::PanelTranscriptLoading).into(),
        PreviewState::Restarting { reason, .. } => {
            worker_notice_in(locale, Key::PanelTranscriptRestart, *reason)
        }
        PreviewState::Unavailable { reason } => {
            worker_notice_in(locale, Key::PanelTranscriptUnavailable, *reason)
        }
    })
}

/// What the recording's meeting reader is doing, when it matters: automatic
/// stop relies on the microphone alone while it can't read the call. A
/// degraded reader says why, from the diagnostics of its latest batch
/// (`health`, never call evidence).
pub fn reader_notice_in(
    locale: Locale,
    reader: Option<&ReaderStatus>,
    health: Option<&ReaderHealth>,
    app_name: Option<&str>,
) -> Option<String> {
    use broscribe_readers::ReaderStartRefusal;

    let cause = match reader? {
        ReaderStatus::Reading | ReaderStatus::Paused => return None,
        ReaderStatus::Starting => {
            return Some(i18n::t_in(locale, Key::PanelReaderConnecting).into());
        }
        ReaderStatus::Refused { refusal } => Some(match refusal {
            ReaderStartRefusal::Untrusted => Key::PanelReaderUntrusted,
            ReaderStartRefusal::NoRule => Key::PanelReaderUnsupported,
            ReaderStartRefusal::Prepare
            | ReaderStartRefusal::Attach
            | ReaderStartRefusal::Observe => Key::PanelReaderFailed,
        }),
        ReaderStatus::Unavailable => None,
        ReaderStatus::Degraded { .. } => {
            health
                .and_then(|health| health.incomplete)
                .map(|reason| match reason {
                    IncompleteReason::IdentityCap
                    | IncompleteReason::NodeCap
                    | IncompleteReason::DepthCap => Key::PanelReaderCapacity,
                    IncompleteReason::TimeBudget | IncompleteReason::Transient => {
                        Key::PanelReaderSlow
                    }
                    IncompleteReason::Clipped | IncompleteReason::ReadFailed => {
                        Key::PanelReaderPartial
                    }
                    IncompleteReason::Failed => Key::PanelReaderFailed,
                    IncompleteReason::NoCallRule => Key::PanelReaderUnsupported,
                })
        }
    };
    let window = app_name.map_or_else(
        || i18n::t_in(locale, Key::PanelReaderWindow).to_owned(),
        |app| i18n::fmt_in(locale, Key::PanelReaderApp, &[("app", app)]),
    );
    let mut notice = i18n::fmt_in(locale, Key::PanelReaderNotice, &[("window", &window)]);
    if let Some(cause) = cause {
        notice.push(' ');
        notice.push_str(i18n::t_in(locale, cause));
    }
    if health.is_some_and(|health| health.manual_accessibility == ManualAccessibility::Failed) {
        notice.push(' ');
        notice.push_str(i18n::t_in(locale, Key::PanelReaderManual));
    }
    Some(notice)
}

fn pause_track(pause: &broscribe_core::schema::TrackPause) -> Option<Track> {
    use broscribe_core::schema::TrackRole;
    match pause.track {
        TrackRole::Mic => Some(Track::Mic),
        TrackRole::System => Some(Track::System),
        TrackRole::Mixed | TrackRole::Participant => None,
    }
}

fn track_capture_text_in(locale: Locale, track: Track, state: TrackCaptureState) -> (String, bool) {
    let name = i18n::t_in(
        locale,
        match track {
            Track::Mic => Key::PanelTrackMic,
            Track::System => Key::PanelTrackSystem,
        },
    );
    let key = match state {
        TrackCaptureState::Capturing | TrackCaptureState::NoAccess => {
            let recording = state == TrackCaptureState::Capturing;
            let state = i18n::t_in(
                locale,
                if recording {
                    Key::MeterRecording
                } else {
                    Key::MeterNoAccess
                },
            );
            return (
                i18n::fmt_in(
                    locale,
                    Key::MeterStatus,
                    &[("track", name), ("state", state)],
                ),
                !recording,
            );
        }
        TrackCaptureState::Restarting => Key::PanelTrackRestarting,
        TrackCaptureState::Waiting => Key::PanelTrackWaiting,
        TrackCaptureState::Unknown => Key::PanelTrackUnknown,
    };
    (i18n::fmt_in(locale, key, &[("track", name)]), true)
}

/// Live alert text in `locale` when the journal disk changes to `Warning` or
/// `Low`; `None` while `Ok`.
pub(crate) fn disk_alert_text_in(
    locale: crate::i18n::Locale,
    level: DiskLevel,
) -> Option<&'static str> {
    let key = match level {
        DiskLevel::Ok => return None,
        DiskLevel::Warning => crate::i18n::Key::RecordDiskWarning,
        DiskLevel::Low => crate::i18n::Key::RecordDiskLow,
    };
    Some(crate::i18n::t_in(locale, key))
}

/// Live alert text when the journal disk changes to `Warning` or `Low`; `None`
/// while `Ok`. Free bytes and headroom stay in [`disk_space_text_in`] (`Role::Label`)
/// so the alert announces only when the level changes (ACC-18).
pub fn disk_alert_text(level: DiskLevel) -> Option<&'static str> {
    disk_alert_text_in(crate::i18n::Locale::EnUs, level)
}

/// Non-live disk free-space and headroom label (`Role::Label`, ACC-18).
pub fn disk_space_text_in(locale: Locale, disk: &DiskHealth) -> String {
    disk_space_words(locale, disk, crate::ui::format::estimate_in)
}

fn spoken_disk_space_in(locale: Locale, disk: &DiskHealth) -> String {
    disk_space_words(locale, disk, crate::ui::format::spoken_estimate_in)
}

fn disk_space_words(
    locale: Locale,
    disk: &DiskHealth,
    estimate: impl Fn(Locale, f64) -> String,
) -> String {
    let free = crate::ui::format::bytes_in(locale, disk.free_bytes);
    let key = match disk.level {
        DiskLevel::Ok => Key::PanelDiskOk,
        DiskLevel::Warning => Key::PanelDiskWarning,
        DiskLevel::Low => return i18n::fmt_in(locale, Key::PanelDiskLow, &[("free", &free)]),
    };
    i18n::fmt_in(
        locale,
        key,
        &[
            ("free", &free),
            ("left", &estimate(locale, disk.headroom_s)),
        ],
    )
}

/// Stable live region. Only the separate non-live count changes (ACC-18).
pub fn missed_updates_notice_in(locale: Locale) -> &'static str {
    i18n::t_in(locale, Key::PanelMissed)
}

pub fn missed_updates_count_in(locale: Locale, dropped: u64) -> String {
    i18n::plural_in(locale, i18n::PluralKey::PanelMissedCount, dropped)
}

/// The disk alert announces the level. Its thresholds are non-live.
fn disk_stop_text_in(
    locale: Locale,
    stop_below_bytes: u64,
    stop_below_s: f64,
    format_duration: impl Fn(Locale, f64) -> String,
) -> String {
    i18n::fmt_in(
        locale,
        Key::PanelDiskStop,
        &[
            (
                "free",
                &crate::ui::format::bytes_in(locale, stop_below_bytes),
            ),
            ("left", &format_duration(locale, stop_below_s)),
        ],
    )
}

/// Seconds remaining until the next automatic retry attempt.
pub fn retry_countdown_remaining(retry_in_s: u64, since_state: Duration) -> u64 {
    retry_in_s.saturating_sub(since_state.as_secs())
}

/// One track's capture health; `true` with it when it needs attention.
pub fn track_health_in(locale: Locale, health: &TrackHealth) -> (String, bool) {
    let (mut text, attention) = track_capture_text_in(locale, health.track, health.state.into());
    if health.dropped_frames > 0 {
        text.push_str(" · ");
        text.push_str(&i18n::plural_in(
            locale,
            i18n::PluralKey::PanelLiveDroppedFrames,
            health.dropped_frames,
        ));
    }
    (text, attention || health.dropped_frames > 0)
}

/// The journal disk's headroom; also signals a warning or protective stop.
pub fn disk_health_in(locale: Locale, disk: &DiskHealth) -> (String, bool) {
    let free = crate::ui::format::bytes_in(locale, disk.free_bytes);
    let words = match disk.level {
        DiskLevel::Ok => return (disk_space_text_in(locale, disk), false),
        DiskLevel::Warning => i18n::fmt_in(
            locale,
            Key::PanelDiskWarningDetail,
            &[
                ("free", &free),
                (
                    "left",
                    &crate::ui::format::estimate_in(locale, disk.headroom_s),
                ),
            ],
        ),
        DiskLevel::Low => i18n::fmt_in(locale, Key::PanelDiskLowDetail, &[("free", &free)]),
    };
    (words, true)
}

/// A problem the capture survived, as it was reported.
pub fn capture_warning_text_in(locale: Locale, warning: &CaptureWarning) -> String {
    use crate::ui::format::{bytes_in, length_in};
    match warning {
        CaptureWarning::TrackDown { track, .. } => {
            track_capture_text_in(locale, *track, TrackCaptureState::Waiting).0
        }
        CaptureWarning::TrackResumed { track, gap_s, .. } => i18n::fmt_in(
            locale,
            match track {
                Track::Mic => Key::PanelCaptureMic,
                Track::System => Key::PanelCaptureSystem,
            },
            &[("gap", &length_in(locale, *gap_s))],
        ),
        CaptureWarning::DiskLow {
            free_bytes,
            headroom_s,
            stop_below_bytes,
            stop_below_s,
        } => i18n::fmt_in(
            locale,
            Key::PanelDiskThresholds,
            &[
                ("free", &bytes_in(locale, *free_bytes)),
                ("left", &length_in(locale, *headroom_s)),
                ("size", &bytes_in(locale, *stop_below_bytes)),
                ("time", &length_in(locale, *stop_below_s)),
            ],
        ),
        CaptureWarning::PreviewUnavailable => {
            i18n::t_in(locale, Key::PanelCaptureUnavailable).into()
        }
    }
}

/// How a stopped recording that couldn't be saved is told, and what it
/// offers (WRT-04): the agent's state for it and its journal issue, if any,
/// tell an automatic retry, a manual one, a library-blocked journal and a
/// recording kept for repair apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveFailure {
    /// The agent tries again by itself: the next attempt of its final job
    /// (`attempts` spent), or its next recovery sweep (`attempts` 0).
    Automatic { attempts: u32 },
    /// Failed for good: only the user's Retry runs it again.
    Manual,
    /// Its journal is damaged: kept untouched for repair, never retried
    /// (the agent refuses `record.retry`).
    Repair,
    /// The journal cannot be queued in this library: it names no library and
    /// can only be discarded (`unknown == true`), or it belongs to another
    /// library (`false`). Never retried automatically.
    LibraryBlocked { unknown: bool },
}

/// Whether `state` is the daemon's brief pre-enqueue recovery
/// placeholder (`Retrying { attempts: 0, error: None }`), which projects as
/// queued/waiting rather than an automatic failure retry or countdown.
pub fn is_recovery_placeholder(state: &StoppedRecordingState) -> bool {
    matches!(
        state,
        StoppedRecordingState::Retrying {
            attempts: 0,
            error: None,
            ..
        }
    )
}

/// The [`SaveFailure`] of a stopped recording in `state` with the agent's
/// journal `issue` for it; `None` while it is queued, saving, waiting in a
/// pre-enqueue recovery placeholder, or discarded.
pub fn save_failure(
    state: &StoppedRecordingState,
    issue: Option<&JournalIssue>,
) -> Option<SaveFailure> {
    match (state, issue) {
        (
            StoppedRecordingState::Failed { .. } | StoppedRecordingState::Retrying { .. },
            Some(i),
        ) if i.corrupt => Some(SaveFailure::Repair),
        (
            StoppedRecordingState::Failed { .. } | StoppedRecordingState::Retrying { .. },
            Some(i),
        ) if broscribe_ipc::recording_words::journal_library_issue(&i.code).is_some() => {
            Some(SaveFailure::LibraryBlocked {
                unknown: i.code == broscribe_ipc::recording_words::JOURNAL_LIBRARY_UNKNOWN,
            })
        }
        (
            StoppedRecordingState::Retrying {
                attempts: 0,
                error: None,
                ..
            },
            None,
        ) => None,
        (StoppedRecordingState::Retrying { attempts, .. }, _) => Some(SaveFailure::Automatic {
            attempts: *attempts,
        }),
        (StoppedRecordingState::Failed { .. }, Some(_)) => {
            Some(SaveFailure::Automatic { attempts: 0 })
        }
        (StoppedRecordingState::Failed { .. }, None) => Some(SaveFailure::Manual),
        _ => None,
    }
}

pub(super) use broscribe_ipc::recording_words::conflicting_folders;

/// Translate the closed set of path-free causes returned by the IPC crate.
/// Only the IPC parser sees the stored diagnostic. New causes need an
/// explicit translation here before they appear in another language.
pub(crate) fn stopped_cause_in(locale: Locale, error: Option<&str>) -> Option<&'static str> {
    let cause = broscribe_ipc::recording_words::transcription_cause(error)?;
    stopped_cause_key(cause)
        .map(|key| i18n::t_in(locale, key))
        .or_else(|| (locale == Locale::EnUs).then_some(cause))
}

/// The shared IPC and Activity parsers return the same fixed English causes.
pub(crate) fn stopped_cause_key(cause: &str) -> Option<Key> {
    use broscribe_core::{activity, publication};
    use broscribe_ipc::recording_words;
    Some(match cause {
        recording_words::RECORDING_FOLDER_CONFLICT => Key::FeedbackAgentFolderConflict,
        recording_words::RECORDING_REFERENCE_UNMATCHED => Key::FeedbackAgentRestoreReference,
        activity::FINAL_SAVE_AUDIO_MISSING => Key::FeedbackAgentRestoreAudio,
        activity::FINAL_SAVE_UNRECORDED => Key::FeedbackAgentRestoreRecords,
        "The saved meeting could not be verified. Restore it and try again." => {
            Key::FeedbackAgentRestoreMeeting
        }
        "The saved meeting.md could not be verified. Check the meeting folder and try again." => {
            Key::FeedbackAgentVerifyMarkdown
        }
        "The search index still needs repair. Choose Repair index in Library and try again." => {
            Key::FeedbackAgentRepairIndex
        }
        "The saved recording could not be verified. Check the meeting folder and try again." => {
            Key::FeedbackAgentVerifyRecording
        }
        "The background worker stopped unexpectedly." => Key::FeedbackCauseWorker,
        "Every attempt stopped unexpectedly." => Key::FeedbackGenerationExhausted,
        "The job was interrupted before it finished." => Key::FeedbackAgentInterrupted,
        publication::PROVIDER_APPROVAL_CHANGED => Key::FeedbackCauseProviderChanged,
        publication::SEARCH_APPROVAL_CHANGED => Key::FeedbackCauseSearchChanged,
        "The provider isn't turned on." => Key::FeedbackCauseConsent,
        "A speech model it needs isn't installed." => Key::FeedbackAgentModelMissing,
        "Its saved data couldn't be read." => Key::FeedbackAgentUnreadable,
        "A speech model on this computer couldn't finish." => Key::FeedbackAgentInference,
        "BroScribe is busy with the library." => Key::FeedbackAgentLibraryBusy,
        "Another BroScribe process took over this work." => Key::FeedbackCauseLease,
        "BroScribe Agent isn't running." => Key::AgentStatusStopped,
        "You need to sign in again." => Key::FeedbackCauseReauth,
        "It isn't set up yet." => Key::FeedbackCauseUnconfigured,
        "This isn't supported here." => Key::FeedbackCauseUnsupported,
        "The import manifest couldn't be read." => Key::FeedbackCauseManifest,
        "Part of the recording is missing." => Key::FeedbackAgentMissingPart,
        "BroScribe isn't allowed to open a required file." => Key::FeedbackAgentPermission,
        "BroScribe couldn't read or write a file." => Key::FeedbackCauseFile,
        _ => return None,
    })
}

/// Preserve the English panel's explicit folder conflict guidance locally.
/// Shared and translated causes never include paths from stored messages.
fn local_stopped_cause_in(locale: Locale, error: Option<&str>) -> Cow<'static, str> {
    if locale == Locale::EnUs
        && let Some(paths) = conflicting_folders(error)
    {
        let folders = paths
            .lines()
            .map(|path| format!("“{path}”"))
            .collect::<Vec<_>>()
            .join(", ");
        return Cow::Owned(i18n::fmt_in(
            locale,
            Key::ActivityDaemonFolderConflict,
            &[("folders", &folders)],
        ));
    }
    Cow::Borrowed(stopped_cause_in(locale, error).unwrap_or_default())
}

/// Localized Tier B guidance for a recording journal blocked by library
/// ownership (`unknown == true` for a legacy journal; `false` for another
/// library's journal). Never implies automatic retries.
pub fn library_blocked_text_in(unknown: bool, locale: crate::i18n::Locale) -> &'static str {
    let key = if unknown {
        crate::i18n::Key::RecordJournalLibraryUnknown
    } else {
        crate::i18n::Key::RecordJournalLibraryMismatch
    };
    crate::i18n::t_in(locale, key)
}

/// Only the final-save verifier knows whether the capture was retained.
/// Use its allowlisted instruction before considering generic I/O causes.
pub(crate) fn final_save_text_in(locale: Locale, prefix: &str, recovery: &str) -> String {
    use broscribe_core::activity;
    let key = match prefix {
        activity::FINAL_SAVE_KEPT_CAPTURE => Key::FeedbackAgentCaptureKept,
        activity::FINAL_SAVE_MISSING_CAPTURE => Key::FeedbackAgentCaptureMissing,
        _ => Key::FeedbackAgentCaptureUnknown,
    };
    let instruction = stopped_cause_key(recovery).unwrap_or(Key::FeedbackAgentVerifyRecording);
    failure_text(i18n::t_in(locale, key), i18n::t_in(locale, instruction), "")
}

/// Keep the failure line independent of countdown ticks (ACC-18). A final
/// save can fail after publication, so only its own recovery status can say
/// whether the original capture was kept.
pub fn save_failure_text_in(failure: SaveFailure, error: Option<&str>, locale: Locale) -> String {
    use broscribe_core::activity;
    let failed = i18n::t_in(locale, Key::ActivityDaemonFailedWords);
    match failure {
        SaveFailure::LibraryBlocked { unknown } => {
            return library_blocked_text_in(unknown, locale).to_owned();
        }
        SaveFailure::Repair => {
            return failure_text(failed, i18n::t_in(locale, Key::FeedbackAgentRepair), "");
        }
        _ => {}
    }
    if let Some((prefix, recovery)) = activity::final_save_recovery(error) {
        return final_save_text_in(locale, prefix, recovery);
    }
    let cause = local_stopped_cause_in(locale, error);
    if let SaveFailure::Automatic { attempts } = failure {
        let prefix = if attempts == 0 {
            Cow::Borrowed(failed)
        } else {
            Cow::Owned(i18n::fmt_in(
                locale,
                Key::FeedbackAgentSaveAttempt,
                &[("attempts", &attempts.to_string())],
            ))
        };
        return failure_text(
            &prefix,
            &cause,
            i18n::t_in(locale, Key::FeedbackAgentAutoRetry),
        );
    }
    failure_text(
        failed,
        &cause,
        i18n::t_in(locale, Key::FeedbackAgentManualRetry),
    )
}

/// English variant of [`save_failure_text_in`].
pub fn save_failure_text(failure: SaveFailure, error: Option<&str>) -> String {
    save_failure_text_in(failure, error, crate::i18n::Locale::EnUs)
}

/// Localized summary of what a stopped, unsaved recording is doing (RT24):
/// queued, processing, waiting in a pre-enqueue placeholder, retrying,
/// failed (only an explicit Retry runs it again), or discarding.
pub fn stopped_summary_in(
    state: &StoppedRecordingState,
    job_running: bool,
    capture_active: bool,
    locale: crate::i18n::Locale,
) -> String {
    use crate::i18n::{self, Key, PluralKey};
    match state {
        StoppedRecordingState::Queued { ahead } => {
            match crate::views::activity::stopped_tasks_ahead(
                *ahead,
                None,
                job_running,
                capture_active,
            ) {
                Some(0) => i18n::t_in(locale, Key::ActivityQueuedNext).to_owned(),
                Some(n) => i18n::plural_in(locale, PluralKey::ActivityQueuedAhead, n as u64),
                None => i18n::t_in(locale, Key::RecordSavingQueued).to_owned(),
            }
        }
        StoppedRecordingState::Running { fraction } => fraction
            .and_then(|value| crate::ui::format::progress_percent_in(locale, value))
            .map_or_else(
                || i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).to_owned(),
                |percent| {
                    i18n::fmt_in(
                        locale,
                        Key::RecordSavingTranscribingPercent,
                        &[("percent", &percent)],
                    )
                },
            ),
        StoppedRecordingState::Retrying {
            attempts: 0,
            error: None,
            ..
        } => i18n::t_in(locale, Key::ActivityDaemonWaitingToSave).to_owned(),
        StoppedRecordingState::Retrying { .. } => {
            i18n::t_in(locale, Key::RecordSavingRetryingEllipsis).to_owned()
        }
        StoppedRecordingState::Failed { error } => {
            let error = error.as_deref();
            if broscribe_core::activity::final_save_recovery(error).is_some() {
                i18n::t_in(locale, Key::FeedbackAgentSaveAttention).into()
            } else if broscribe_ipc::recording_words::recording_save_conflict(error).is_some() {
                i18n::t_in(locale, Key::RecordSavingFailed).into()
            } else {
                i18n::t_in(locale, Key::RecordSavingCouldntTranscribe).to_owned()
            }
        }
        StoppedRecordingState::Discarding { .. } => {
            i18n::t_in(locale, Key::RecordSavingDiscardingEllipsis).to_owned()
        }
    }
}

/// English summary of what a stopped, unsaved recording is doing (RT24).
pub fn stopped_summary(
    state: &StoppedRecordingState,
    job_running: bool,
    capture_active: bool,
) -> String {
    stopped_summary_in(
        state,
        job_running,
        capture_active,
        crate::i18n::Locale::EnUs,
    )
}

// ---- automatic stop (plan H) ----

/// `record.auto_stop` for `session` as shown: fenced by the shown binding
/// generation. `app_id` links a fresh call (only with `enabled`); `None`
/// keeps the binding.
pub fn auto_stop_call(
    session_id: &str,
    shown: &AutoStopStatus,
    enabled: bool,
    app_id: Option<String>,
) -> Call {
    Call::RecordAutoStop(RecordAutoStopParams {
        session_id: session_id.to_owned(),
        request_id: RequestId::random(),
        expected_generation: shown.generation,
        enabled,
        app_id,
    })
}

/// What a pending automatic stop says about why: a reader-confirmed end
/// is told apart from the microphone-release fallback.
pub fn auto_stop_reason_in(
    locale: Locale,
    reason: AutoStopReason,
    app: Option<&AutoStopApp>,
) -> String {
    let app = app.map_or_else(
        || i18n::t_in(locale, Key::PanelStopApp),
        |a| a.app_name.as_str(),
    );
    let key = match reason {
        AutoStopReason::CallEnded => Key::PanelStopEnded,
        AutoStopReason::MicReleasedRuleChanged => Key::PanelStopChanged,
        AutoStopReason::MicReleasedTimeout => Key::PanelStopTimeout,
    };
    i18n::fmt_in(locale, key, &[("app", app)])
}

/// The auto-stop status line, honest about what it relies on.
pub fn auto_stop_summary_in(locale: Locale, status: Option<&AutoStopStatus>) -> String {
    let key = match status {
        None => Key::PanelStopOutdated,
        Some(status) if status.app.is_none() => Key::PanelStopUnlinked,
        Some(status) if status.reader_available => Key::PanelStopBoth,
        Some(_) => Key::PanelStopMic,
    };
    i18n::t_in(locale, key).into()
}

/// The countdown shown for a pending stop: the agent's remaining grace less
/// the time since that state arrived. Display only: the agent decides.
pub fn auto_stop_remaining(remaining_s: u64, since_state: Duration) -> u64 {
    remaining_s.saturating_sub(since_state.as_secs())
}

/// The status of an answered `record.auto_stop`.
pub fn auto_stop_outcome(status: &AutoStopStatus) -> ControlStatus {
    match (&status.app, status.enabled) {
        (Some(app), true) => ControlStatus::done(ControlText::AutoStop(app.app_name.clone())),
        _ => ControlStatus::done(Key::PanelStopOff),
    }
}

/// `record.tag` adding the comma-separated tags of `input` literally;
/// `None` when nothing was typed.
pub fn tag_call(session_id: &str, input: &str) -> Option<Call> {
    let tags = typed_tags(input);
    (!tags.is_empty()).then(|| Call::RecordTag {
        tags: tags.into_iter().map(|t| format!("+{t}")).collect(),
        session_id: session_id.to_owned(),
    })
}

/// `record.tag` removing exactly `tag`.
pub fn remove_tag_call(session_id: &str, tag: &str) -> Call {
    Call::RecordTag {
        tags: vec![format!("-{tag}")],
        session_id: session_id.to_owned(),
    }
}

/// The status of an answered participant confirmation for `label`.
pub fn participant_outcome(value: &Value, label: &str) -> ControlStatus {
    let text = |key| ControlText::Attendance(key, label.to_owned());
    match value["status"].as_str() {
        // The agent's message ends in the refusal's code: never shown.
        Some("partial") => ControlStatus::Failed(text(Key::FeedbackAgentPartialAttendance)),
        Some("removed") => ControlStatus::done(text(Key::PanelAttendanceRemoved)),
        _ if value["created"] == true => ControlStatus::done(text(Key::PanelAttendanceCreated)),
        _ => ControlStatus::done(text(Key::PanelAttendanceConfirmed)),
    }
}

/// The status of an answered `record.title`.
pub fn title_outcome(value: &Value) -> ControlStatus {
    match (value["status"].as_str(), value["meeting_id"].as_str()) {
        (Some("already_published"), Some(meeting_id)) => ControlStatus::Done {
            text: Key::PanelRenameMeeting.into(),
            meeting: Some(MeetingLink {
                meeting_id: meeting_id.to_owned(),
                offer_delete: false,
            }),
        },
        _ => ControlStatus::done(Key::PanelTitleSaved),
    }
}

/// The status of an answered `record.discard`.
pub(super) fn legacy_discard_status(value: &Value) -> ControlStatus {
    let text = value["message"]
        .as_str()
        .unwrap_or(broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE)
        .to_owned();
    let folder = value["folder"].as_str().map(std::path::PathBuf::from);
    let details = folder.as_ref().map_or_else(
        || text.clone(),
        |path| {
            format!(
                "{} — {}",
                path.display(),
                broscribe_core::cleanup::Left::LegacyAudio.words()
            )
        },
    );
    ControlStatus::MeetingDeleted {
        text: Key::ActivityFeedbackLegacyLeftInPlace.into(),
        details,
        folder,
    }
}

pub fn discard_outcome(value: &Value) -> ControlStatus {
    match (value["status"].as_str(), value["meeting_id"].as_str()) {
        (Some("already_saved"), Some(meeting_id)) => ControlStatus::Done {
            text: Key::PanelAlreadySaved.into(),
            meeting: Some(MeetingLink {
                meeting_id: meeting_id.to_owned(),
                offer_delete: true,
            }),
        },
        (Some("left_in_place"), _) => legacy_discard_status(value),
        _ if value["cleanup"] == "pending" => ControlStatus::done(Key::PanelDiscardPending),
        _ => ControlStatus::done(Key::PanelDiscarded),
    }
}

/// Whether an observed roster member is one of the confirmed people (same
/// email, or the same name under case/accent folding).
pub fn observed_confirmed(
    member: &broscribe_readers::RosterMember,
    confirmed: &BTreeMap<String, RosterPerson>,
) -> bool {
    let name = folded_name(&member.name);
    confirmed.values().any(|person| {
        member
            .email
            .as_deref()
            .is_some_and(|email| person.emails.iter().any(|e| e.eq_ignore_ascii_case(email)))
            || (!name.is_empty() && folded_name(&person.name) == name)
    })
}

// ---- view ----

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum RecordingPanelTab {
    #[default]
    Transcript,
    Details,
}

pub struct RecordingPanel {
    tab: RecordingPanelTab,
    compact: bool,
    temporarily_expanded: bool,
    compact_height: Option<Pixels>,
    expanded_height: Pixels,
    compact_focus: gpui::FocusHandle,
    compact_meters: Entity<view::CompactLiveMeters>,
    details_scroll: gpui::ScrollHandle,
    header_scroll: gpui::ScrollHandle,
    live_scroll: gpui::ScrollHandle,
    other_recordings_anchor: gpui::ScrollAnchor,
    notice_anchor: gpui::ScrollAnchor,
    first_control: gpui::FocusHandle,
    details_focus: gpui::FocusHandle,
    details_back_focus: gpui::FocusHandle,
    last_shown_session: Option<String>,
    urgent_control: gpui::FocusHandle,
    following_visible: bool,
    start_refusal: Option<crate::daemon::StartRefusal>,
    stop_reason_dismissed: Option<String>,
    notice_target: Option<String>,
    notice_focus: gpui::FocusHandle,
    consent_dismissed: Option<String>,
    daemon: Entity<DaemonClient>,
    notifications: Entity<NotificationHost>,
    /// The app's one "Start recording agent" request (shared with the menu).
    agent: Entity<AgentStarter>,
    state: Entity<AppState>,
    preferred_languages: Vec<String>,
    /// One title editor per recording it renames: the active one and each
    /// stopped one not saved yet, so every recording is renamed as itself.
    titles: BTreeMap<String, TitleEditor>,
    drafts: view::DraftInputs,
    picker: Option<(Entity<PersonPicker>, Subscription)>,
    roster_open: bool,
    dock_attendance: Option<crate::ui::naming_popover::NamingPopover>,
    dock_add_focus: gpui::FocusHandle,
    roster_focus: gpui::FocusHandle,
    confirmed: BTreeMap<String, RosterPerson>,
    /// A live person chip chosen to fix: replaced by the next confirmation.
    selected_person: Option<String>,
    roster_key: (Option<String>, Vec<String>),
    consent_reminder: bool,
    controls: BTreeMap<ControlKey, ControlState>,
    generation: u64,
    /// The active session last seen.
    session_key: Option<String>,
    /// Tags of the active session: the latest snapshot or tag answer.
    tags: Option<(String, Vec<String>)>,
    snapshot_tags: Option<(String, Vec<String>)>,
    /// Revision of the displayed tags. Both snapshots and accepted replies
    /// advance it when they change the list.
    tag_snapshots: u64,
    /// The session whose "Discard" confirmation is open.
    discard_confirm: Option<String>,
    discard_modal: bool,
    /// The recording's More menu while it is open, and where its button is.
    more_menu: Option<crate::ui::kit::RowPopup>,
    more_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    more_focus: gpui::FocusHandle,
    delete: Option<(Entity<DeleteMeetingPrompt>, Subscription)>,
    library_match: Option<view::LibraryMatch>,
    library_match_revision: u64,
    library_recheck: Option<gpui::Task<()>>,
    library_recheck_pending: bool,
    /// Whether the app's in-process local worker currently runs a job on the
    /// open library (observed from `AppState` on value change so queued
    /// stopped summaries reflect local work even with zero daemon events).
    local_worker_job_running: bool,
    /// The people picker open on one live row, frozen to the row as shown.
    live_naming: Option<LiveNaming>,
    /// The "Speaking now" dock: the turn it names (the one being spoken,
    /// or an older one chosen with *Who's this?*).
    dock_target: dock::DockTarget,
    /// The order people were first listed in, for the dock's session: the
    /// number keys keep pointing at the same person.
    dock_order: (Option<String>, Vec<dock::DockSlot>),
    /// Registered people for the dock, and the people revision they were
    /// read at (or are being read at).
    dock_known: Rc<Vec<dock::KnownPerson>>,
    dock_known_generation: u64,
    dock_known_revision: Option<u64>,
    dock_view_cache: Option<(dock_view::DockViewKey, Rc<dock_view::DockView>)>,
    dock_focus: gpui::FocusHandle,
    /// The live row of the latest live decision or picker outcome.
    live_status_turn: Option<String>,
    live_name_undo: Option<(ShownTurn, Option<String>)>,
    live_batch: VecDeque<(ShownTurn, String)>,
    /// Bumped whenever a live row's status changes.
    live_revision: u64,
    /// The live transcript (USR03). It follows the newest line while the
    /// view is at the bottom; scrolling up leaves the view where the user
    /// put it until they scroll back down; rows added or dropped elsewhere
    /// never move the rows in view.
    transcript: ListState,
    transcript_focus: gpui::FocusHandle,
    transcript_page: std::rc::Rc<std::cell::Cell<gpui::Pixels>>,
    transcript_selected: Option<RowKey>,
    reveal_transcript_selection: bool,
    transcript_menu: Option<(Option<String>, crate::ui::kit::RowPopup)>,
    /// The cached view that draws `transcript` (it draws again only when the
    /// transcript changed, never for meters or the clock).
    transcript_view: Entity<view::TranscriptView>,
    /// The rows `transcript` holds, in order.
    transcript_rows: Vec<TranscriptRow>,
    /// What `transcript_rows` was built from (rows revision, the row with
    /// the open picker, live statuses): frames that change none of them
    /// (meters, the clock) never rebuild the rows.
    transcript_key: Option<(u64, Option<String>, u64)>,
    /// While a naming picker is open nothing scrolls by itself: whether the
    /// transcript followed the newest line when the picker opened. Closing
    /// the picker restores that.
    naming_followed: Option<bool>,
    /// The capture this panel showed has ended (USR02): the panel closes once
    /// the agent lists it as stopped or saved and the user is not using the
    /// panel. A new recording, or the user asking for the panel, keeps it.
    capture_ended: Option<EndedCapture>,
    keep_after_capture: bool,
    watching_stop: Option<String>,
    /// Live names of each saved recording's meeting still awaiting the
    /// user's review (partial, conflicting or unmapped decisions), read from
    /// the published meeting off the UI thread; by meeting ID.
    live_reviews: BTreeMap<String, LiveReviews>,
    live_review_revision: Option<(u64, u64)>,
    /// The model revision the panel's bookkeeping last followed.
    seen_revision: Option<u64>,
    /// Whether the window is presented: nothing ticks while it is not.
    visible: bool,
    /// Native overlay state (observers) of this panel; dropped with it.
    _overlay: Option<Box<dyn OverlayPresence>>,
    platform_overlay: Option<Rc<dyn RecordingOverlay>>,
    exclusion_setting: bool,
    exclusion_applied: Option<bool>,
    exclusion_pending: bool,
    exclusion_error: Option<view::ExclusionError>,
    /// Why this window is not the always-on-top overlay, when it failed.
    overlay_warning: bool,
    /// That this platform has no persistent overlay (informational).
    overlay_note: bool,
    menu_refusal: Option<crate::i18n::Key>,
    /// Set when this panel is the main window's Live view (D13) rather than
    /// the recording controls window: it never closes or resizes a window.
    live: Option<view::live::LiveSurface>,
    _subscriptions: Vec<Subscription>,
    /// The once-a-second redraw, only while something shown counts (the
    /// recording clock, an automatic-stop or retry countdown) and the
    /// window is presented.
    ticker: Option<gpui::Task<()>>,
    /// How often the panel was drawn.
    #[cfg(test)]
    renders: usize,
}

/// A participant action belongs to a recording in the library shown with it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AttendanceTarget {
    session: String,
    library_revision: Option<u64>,
}

struct AttendanceDraft {
    picker: gpui::EntityId,
    query: String,
    replaced: Option<String>,
}

/// The title editor of one recording.
struct TitleEditor {
    input: Entity<InputState>,
    revealed: bool,
    return_to_more: bool,
    rename_focus: gpui::FocusHandle,
    discard_focus: gpui::FocusHandle,
    /// The agent's title last written into `input`: a draft that differs
    /// is the user's, and a new title never replaces it.
    seen: Option<String>,
    _subscription: Subscription,
}

/// The live decisions of a saved meeting that need the user's review.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LiveReviews {
    /// Being read.
    Reading,
    /// Read: this many need review.
    Published {
        review_count: usize,
        named: Vec<String>,
        learned: Vec<String>,
    },
    /// The meeting could not be read: nothing is claimed.
    Unknown,
}

/// What a saved recording says about its live names left for review, when
/// any are.
pub fn live_review_notice_in(locale: Locale, count: usize) -> Option<String> {
    (count != 0).then(|| i18n::plural_in(locale, i18n::PluralKey::PanelReviewCount, count as u64))
}

/// "Name…" on a live row.
struct LiveNaming {
    shown: ShownTurn,
    library_revision: Option<u64>,
    picker: Entity<PersonPicker>,
    popover: crate::ui::naming_popover::NamingPopover,
    reveal_after_layout: std::cell::Cell<bool>,
    _subscription: Subscription,
}

/// A capture that ended while the panel showed it.
struct EndedCapture {
    session: String,
    /// The control generation when it ended: a control used after that is
    /// the user working in the panel.
    generation: u64,
}

/// What the transcript list knows a row by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RowKey {
    Turn(String),
    /// A track-only line, by its stable number ([`PanelModel::line`]).
    Line(u64),
    Mark(u64),
    TrackPause(usize),
}

/// One row of the live transcript as the list last measured it: a kept row
/// whose revision, open picker or status changed is measured again.
#[derive(Clone, Debug, PartialEq)]
struct TranscriptRow {
    key: RowKey,
    revision: u64,
    naming: bool,
    selected: bool,
    status: Option<ControlStatus>,
}

impl TranscriptRow {
    fn plain(key: RowKey) -> Self {
        Self {
            key,
            revision: 0,
            naming: false,
            selected: false,
            status: None,
        }
    }
}

/// Height of the live transcript list.
const TRANSCRIPT_OVERDRAW: f32 = 260.;

/// Tells `list` how its rows `old` became `new`, matching rows by key: runs
/// of dropped and added rows are spliced, so the scroll position stays on
/// the rows that remain, and a kept row that looks different is measured
/// again in place. A dropped row is never stood in for by another one.
fn sync_rows(list: &ListState, old: &[TranscriptRow], new: &[TranscriptRow]) {
    let at: std::collections::HashMap<&RowKey, usize> =
        new.iter().enumerate().map(|(j, r)| (&r.key, j)).collect();
    // Old rows still present, in an order both lists agree on.
    let mut kept: Vec<(usize, usize)> = Vec::new();
    for (i, row) in old.iter().enumerate() {
        if let Some(&j) = at.get(&row.key)
            && kept.last().is_none_or(|&(_, last)| j > last)
        {
            kept.push((i, j));
        }
    }
    // From the end, so the old positions still to splice stay valid.
    let mut end = (old.len(), new.len());
    let mut added = Vec::new();
    for &(i, j) in kept.iter().rev() {
        added.extend(splice_run(list, (i + 1, j + 1), end));
        end = (i, j);
    }
    added.extend(splice_run(list, (0, 0), end));
    // Rows added out of view are measured on the next layout too (the list
    // measures every row): the scroll extent always reaches the real last
    // row, so scrolling to the bottom finds it and follows again.
    for range in added {
        list.remeasure_items(range);
    }
    for &(i, j) in &kept {
        if old[i] != new[j] {
            list.remeasure_items(j..j + 1);
        }
    }
}

/// Replaces the old rows `start.0..end.0` with the new `start.1..end.1`;
/// the added rows' range in the new list, if any.
fn splice_run(
    list: &ListState,
    start: (usize, usize),
    end: (usize, usize),
) -> Option<std::ops::Range<usize>> {
    if start != end {
        list.splice(start.0..end.0, end.1 - start.1);
    }
    (end.1 > start.1).then_some(start.1..end.1)
}

/// Why the panel is being shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelReason {
    /// A new recording session or a notification fallback.
    Automatic,
    /// The user asked via the status item or a notification. The macOS
    /// nonactivating panel comes forward without becoming key.
    Explicit,
    /// The Show recording controls command asks for keyboard focus.
    Command,
}

/// How a new panel window is created: a nonactivating panel is GPUI's
/// `PopUp` (an `NSPanel` with the nonactivating style, which only exists at
/// construction), created hidden and unfocused so the platform shows it
/// without activating BroScribe. Elsewhere an ordinary floating window, shown
/// without focus; undecorated popups are never used as a stand-in.
pub fn panel_window_kind(capability: OverlayCapability) -> (WindowKind, bool, bool) {
    match capability {
        OverlayCapability::NonactivatingPanel => (WindowKind::PopUp, false, false),
        OverlayCapability::DecoratedTopmost => (WindowKind::Floating, false, false),
        OverlayCapability::Standard => (WindowKind::Floating, true, false),
    }
}

/// What showing an already open panel does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExistingPresentation {
    /// Bring it to the front without activating BroScribe.
    OrderFrontRegardless,
    /// Activate the app and the window (the user asked; nothing else can
    /// raise it on this platform).
    Activate,
    /// Leave it where it is.
    Leave,
}

pub fn existing_presentation(
    capability: OverlayCapability,
    reason: PanelReason,
) -> ExistingPresentation {
    match (capability, reason) {
        (_, PanelReason::Command) => ExistingPresentation::Activate,
        (OverlayCapability::NonactivatingPanel, _) => ExistingPresentation::OrderFrontRegardless,
        (OverlayCapability::DecoratedTopmost, PanelReason::Automatic) => {
            ExistingPresentation::OrderFrontRegardless
        }
        (OverlayCapability::DecoratedTopmost, PanelReason::Explicit) => {
            ExistingPresentation::Activate
        }
        (OverlayCapability::Standard, PanelReason::Explicit) => ExistingPresentation::Activate,
        (OverlayCapability::Standard, PanelReason::Automatic) => ExistingPresentation::Leave,
    }
}

fn focus_from_command(window: &mut Window, reason: PanelReason, panel: WeakEntity<RecordingPanel>) {
    if reason == PanelReason::Command {
        window.on_next_frame(move |window, cx| {
            if window.focused(cx).is_none() {
                panel
                    .update(cx, |panel, cx| {
                        if panel.has_urgent_action(cx) {
                            panel.urgent_control.focus(window, cx);
                        } else if panel.daemon.read(cx).connected
                            || crate::launch::AgentStartStatus::unavailable(
                                panel.daemon.read(cx),
                                panel.agent.read(cx).status(),
                            )
                            .is_some_and(|status| status.recovery().is_some())
                        {
                            panel.first_control.focus(window, cx);
                        } else {
                            window.focus_next(cx);
                        }
                    })
                    .ok();
            }
        });
    }
}

fn focus_panel(
    window: &mut Window,
    mode: OverlayCapability,
    overlay: &dyn RecordingOverlay,
    reason: PanelReason,
    panel: WeakEntity<RecordingPanel>,
) {
    if reason == PanelReason::Automatic
        || reason == PanelReason::Explicit
            && overlay.capability() == OverlayCapability::NonactivatingPanel
    {
        return;
    }
    let adapter: &dyn RecordingOverlay = if mode == overlay.capability() {
        overlay
    } else {
        &broscribe_platform::overlay::StandardOverlay
    };
    let focus = adapter.focus_for_user_request(&*window);
    match focus {
        Ok(OverlayFocus::Native) => focus_from_command(window, reason, panel),
        Ok(OverlayFocus::ActivateWindow) => {
            window.activate_window();
            focus_from_command(window, PanelReason::Command, panel);
        }
        Ok(OverlayFocus::Ignored) => {}
        Err(error) => tracing::warn!(code = error.code(), "focusing recording controls"),
    }
}

fn return_overlay_focus(overlay: &dyn RecordingOverlay, window: &Window) -> bool {
    overlay.return_user_focus(window).unwrap_or_else(|error| {
        tracing::warn!(
            code = error.code(),
            "returning focus from recording controls"
        );
        false
    })
}

/// The panel's content size.
const PANEL_SIZE: (f32, f32) = (420., 712.);

fn panel_size(
    reading: broscribe_core::config::ReadingSize,
    display_width: Option<f32>,
) -> (f32, f32) {
    let width = PANEL_SIZE.0 * reading.scale();
    let width = display_width.map_or(width, |display| width.min(display / 2.));
    (width.max(crate::ui_state::PANEL_MIN.0), PANEL_SIZE.1)
}

/// Where a floating (non-overlay) panel opens: the right edge of the primary
/// display's visible area, vertically centred. A nonactivating panel is
/// placed natively instead (screen under the pointer, complete frame).
fn overlay_rect(bounds: Bounds<gpui::Pixels>) -> OverlayRect {
    OverlayRect::new(
        bounds.origin.x.to_f64(),
        bounds.origin.y.to_f64(),
        bounds.size.width.to_f64(),
        bounds.size.height.to_f64(),
    )
}

fn standard_bounds(
    dimensions: (f32, f32),
    overlay: &dyn RecordingOverlay,
    main: Option<Bounds<gpui::Pixels>>,
    cx: &App,
) -> Bounds<gpui::Pixels> {
    let content = size(px(dimensions.0), px(dimensions.1));
    let Some(display) = cx.primary_display() else {
        return Bounds::centered(None, content, cx);
    };
    let visible = overlay_rect(display.visible_bounds());
    let default = right_center(
        visible,
        f64::from(dimensions.0),
        f64::from(dimensions.1),
        OVERLAY_INSET,
    );
    let r = overlay.default_frame(
        visible,
        default,
        main.map(overlay_rect),
        f64::from(crate::ui_state::PANEL_MIN.0),
    );
    Bounds::new(
        gpui::point(px(r.x as f32), px(r.y as f32)),
        size(px(r.width as f32), px(r.height as f32)),
    )
}

/// The open recording panel and how it was actually presented (an overlay
/// that failed leaves an ordinary window behind).
/// The panel is held weakly: closing the window drops the panel and, with
/// it, its native overlay state (observers) and subscriptions.
#[derive(Clone)]
pub struct PanelWindow {
    pub handle: WindowHandle<Root>,
    pub panel: WeakEntity<RecordingPanel>,
    pub mode: OverlayCapability,
}

impl PanelWindow {
    pub fn reopen_reason(&self, cx: &App) -> Option<PanelReason> {
        let panel = self.panel.upgrade()?;
        Some(if panel.read(cx).keep_after_capture {
            PanelReason::Explicit
        } else {
            PanelReason::Automatic
        })
    }

    pub fn show_menu_refusal(&self, reason: crate::i18n::Key, cx: &mut App) -> bool {
        self.panel
            .update(cx, |panel, cx| {
                panel.menu_refusal = Some(reason);
                cx.notify();
            })
            .is_ok()
    }

    pub fn focus_note(&self, session: &str, cx: &mut App) {
        let _ = self.handle.update(cx, |_, window, cx| {
            let _ = self
                .panel
                .update(cx, |panel, cx| panel.focus_note(session, window, cx));
        });
    }

    pub fn show_failed_recording(&self, session: &str, cx: &mut App) -> bool {
        self.handle
            .update(cx, |_, window, cx| {
                self.panel
                    .update(cx, |panel, cx| {
                        panel.show_failed_recording(session, window, cx)
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    pub fn show_recording_session(&self, session: &str, cx: &mut App) {
        let _ = self.handle.update(cx, |_, window, cx| {
            let _ = self.panel.update(cx, |panel, cx| {
                panel.show_recording_session(session, window, cx);
            });
        });
    }
}

struct OpenRecordingPanel(WeakEntity<RecordingPanel>);

impl gpui::Global for OpenRecordingPanel {}

/// Whether the Recording controls window or a Live view holds drafts.
pub(crate) fn has_unsaved_edits(cx: &App) -> bool {
    cx.try_global::<OpenRecordingPanel>()
        .and_then(|open| open.0.upgrade())
        .is_some_and(|panel| panel.read(cx).has_unsaved_edits(cx))
        || view::live::live_panels(cx)
            .iter()
            .any(|(_, panel)| panel.read(cx).has_unsaved_edits(cx))
}

/// Resolves any drafts in the Recording controls window, then in the main
/// windows' Live views, before app Quit.
pub fn prepare_to_quit(on_resolved: fn(&mut App), cx: &mut App) -> bool {
    prepare_panel_windows_to_quit(on_resolved, cx) && prepare_live_views_to_quit(on_resolved, cx)
}

/// A Live view with drafts asks, in its own window, whether to discard them.
fn prepare_live_views_to_quit(on_resolved: fn(&mut App), cx: &mut App) -> bool {
    use gpui::component::WindowExt as _;

    view::live::live_panels(cx)
        .into_iter()
        .all(|(handle, panel)| {
            if !panel.read(cx).has_unsaved_edits(cx) {
                return true;
            }
            handle
                .update(cx, |_, window, cx| {
                    cx.activate(true);
                    window.activate_window();
                    if !window.has_active_dialog(cx) {
                        let target = panel.downgrade();
                        panel.update(cx, |view, cx| {
                            view.confirm_draft_close(
                                Key::PanelDiscardEdits,
                                window,
                                cx,
                                move |window, cx| {
                                    let _ = target.update(cx, |view, cx| {
                                        view.discard_unsaved_edits(window, cx)
                                    });
                                    cx.defer(on_resolved);
                                },
                            );
                        });
                    }
                    false
                })
                .unwrap_or(true)
        })
}

fn prepare_panel_windows_to_quit(on_resolved: fn(&mut App), cx: &mut App) -> bool {
    use gpui::component::WindowExt as _;

    cx.windows().into_iter().all(|handle| {
        handle
            .update(cx, |root, window, cx| {
                let Ok(root) = root.downcast::<Root>() else {
                    return true;
                };
                let Ok(panel) = root.read(cx).view().clone().downcast::<RecordingPanel>() else {
                    return true;
                };
                // A Live view is asked below, in its own window.
                if panel.read(cx).live.is_some() {
                    return true;
                }
                if !panel.read(cx).has_unsaved_edits(cx) {
                    if window.has_active_dialog(cx) {
                        window.dispatch_action(Box::new(gpui::component::dialog::Cancel), cx);
                        cx.defer(move |cx| {
                            if handle
                                .update(cx, |_, window, cx| !window.has_active_dialog(cx))
                                .unwrap_or(true)
                            {
                                on_resolved(cx);
                            }
                        });
                        return false;
                    }
                    return true;
                }
                panel.update(cx, |view, cx| {
                    cx.activate(true);
                    window.activate_window();
                    if !window.has_active_dialog(cx) {
                        let panel = panel.downgrade();
                        view.confirm_draft_close(
                            Key::PanelDiscardEdits,
                            window,
                            cx,
                            move |window, cx| {
                                let _ = panel
                                    .update(cx, |view, cx| view.discard_unsaved_edits(window, cx));
                                cx.defer(on_resolved);
                            },
                        );
                    }
                    false
                })
            })
            .unwrap_or(true)
    })
}

fn warn_in_panel(panel: &WeakEntity<RecordingPanel>, cx: &mut App) {
    panel
        .update(cx, |panel, cx| {
            panel.overlay_warning = true;
            cx.notify();
        })
        .ok();
}

/// The app's own notice when the overlay is unavailable (one id: a repeat
/// replaces nothing until the user dismisses it).
pub const OVERLAY_NOTICE_ID: &str = "recording-overlay-unavailable";

/// A durable notice: kept until the user dismisses it; clicking it opens the
/// recording controls (a deliberate action).
fn post_overlay_notice(notifications: &Entity<NotificationHost>, cx: &mut App) {
    notifications.update(cx, |host, cx| host.post_overlay(cx));
}

/// The recording controls window's title: in the native title bar and,
/// where the window system leaves decorations to the app, in the bar
/// BroScribe draws ([`crate::ui::chrome::framed_panel`]).
fn window_title_in(locale: Locale) -> &'static str {
    i18n::t_in(locale, Key::LibraryWaitingControls)
}

/// Minimum height of the compact floating pill window (`64 px` at Standard;
/// expanded controls keep the 360×440 minimum in `PANEL_MIN`).
const COMPACT_MIN_HEIGHT: f32 = 64.;

/// Where and how a panel window of `mode` opens, and how the overlay then
/// places it.
fn panel_window_options(
    mode: OverlayCapability,
    reading: broscribe_core::config::ReadingSize,
    overlay: &dyn RecordingOverlay,
    main: Option<Bounds<gpui::Pixels>>,
    cx: &App,
) -> (WindowOptions, OverlayPlacement) {
    let (kind, show, focus) = panel_window_kind(mode);
    let dimensions = panel_size(
        reading,
        cx.primary_display()
            .map(|display| display.visible_bounds().size.width.to_f64() as f32),
    );
    let (bounds, display_id, placement) = match crate::ui_state::panel_bounds(cx) {
        Some((bounds, display)) => (bounds, Some(display), OverlayPlacement::AsOpened),
        None => {
            let bounds = match mode {
                // Placed natively before it is first shown.
                OverlayCapability::NonactivatingPanel => {
                    Bounds::centered(None, size(px(dimensions.0), px(dimensions.1)), cx)
                }
                OverlayCapability::Standard | OverlayCapability::DecoratedTopmost => {
                    standard_bounds(dimensions, overlay, main, cx)
                }
            };
            (bounds, None, OverlayPlacement::RightEdge)
        }
    };
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id,
        window_min_size: Some(size(
            px(crate::ui_state::PANEL_MIN.0),
            px(COMPACT_MIN_HEIGHT),
        )),
        kind,
        show,
        focus,
        is_minimizable: false,
        titlebar: Some(TitlebarOptions {
            title: Some(crate::ui::windows::title(window_title_in(i18n::locale(cx))).into()),
            ..Default::default()
        }),
        ..crate::ui::assets::window_options(cx)
    };
    (options, placement)
}

/// Opens one panel window of `mode`; a nonactivating panel is created hidden
/// and unfocused, an ordinary one shown without focus. It opens at the frame
/// it was last left at on the display it opens on, when that display is
/// present and the frame still fits it (PNL-56, [`crate::ui_state::panel_bounds`]);
/// otherwise at today's place. The returned placement tells the overlay
/// which. Expanded controls keep the 360×440 minimum (SHL-11).
#[allow(clippy::too_many_arguments)]
fn open_panel(
    mode: OverlayCapability,
    overlay: &Rc<dyn RecordingOverlay>,
    main: Option<Bounds<gpui::Pixels>>,
    daemon: &Entity<DaemonClient>,
    notifications: &Entity<NotificationHost>,
    state: &Entity<AppState>,
    agent: &Entity<AgentStarter>,
    cx: &mut App,
) -> Option<(WindowHandle<Root>, Entity<RecordingPanel>, OverlayPlacement)> {
    let daemon = daemon.clone();
    let notifications = notifications.clone();
    let state = state.clone();
    let agent = agent.clone();
    let (options, placement) = panel_window_options(
        mode,
        state.read(cx).config().appearance.reading_size,
        overlay.as_ref(),
        main,
        cx,
    );
    let overlay = overlay.clone();
    let mut created = None;
    let opened = cx.open_window_sync(options, |window, cx| {
        crate::ui::theme::follow_appearance(window, cx);
        let view = cx.new(|cx| {
            // Its frame on each display, written once it stops moving.
            cx.observe_window_bounds(window, |panel: &mut RecordingPanel, window, cx| {
                if !panel.compact_layout()
                    && panel.compact_height.is_none()
                    && window.viewport_size().height >= px(crate::ui_state::PANEL_MIN.1)
                {
                    crate::ui_state::remember_panel(window, cx);
                }
            })
            .detach();
            let mut panel = RecordingPanel::new(daemon, notifications, state, agent, window, cx);
            panel.set_platform_overlay(overlay.clone(), window, cx);
            panel
        });
        let closing = view.downgrade();
        let approved = Rc::new(Cell::new(false));
        crate::ui::windows::register_close_guard(window, cx, move |window, cx| {
            closing
                .update(cx, |panel, cx| {
                    if !approved.replace(false) && panel.has_unsaved_edits(cx) {
                        let approved = approved.clone();
                        panel.confirm_draft_close(
                            Key::PanelDiscardClose,
                            window,
                            cx,
                            move |window, cx| {
                                approved.set(true);
                                crate::ui::windows::close_window_checked(window, cx);
                                approved.set(false);
                            },
                        );
                        return false;
                    }
                    if panel._overlay.is_some() {
                        return_overlay_focus(overlay.as_ref(), window);
                    }
                    true
                })
                .unwrap_or(true)
        });
        created = Some(view.clone());
        cx.new(|cx| Root::new(view, window, cx))
    });
    match (opened, created) {
        (Ok(handle), Some(view)) => {
            cx.set_global(OpenRecordingPanel(view.downgrade()));
            Some((handle, view, placement))
        }
        (Ok(_), None) => None,
        (Err(error), _) => {
            tracing::error!(%error, "opening recording panel");
            None
        }
    }
}

/// The layout the recording panel is shown in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelLayout {
    /// The layout it already has (or opens with).
    #[default]
    Keep,
    /// The compact pill (the Live view's Compact).
    Compact,
    /// The full controls (the Live view's Floating controls).
    Full,
}

/// Shows the recording panel, creating it when needed, in `layout`.
#[allow(clippy::too_many_arguments)]
pub fn show(
    window: &mut Option<PanelWindow>,
    overlay: &Rc<dyn RecordingOverlay>,
    reason: PanelReason,
    layout: PanelLayout,
    main: Option<Bounds<gpui::Pixels>>,
    daemon: &Entity<DaemonClient>,
    notifications: &Entity<NotificationHost>,
    state: &Entity<AppState>,
    agent: &Entity<AgentStarter>,
    cx: &mut App,
) {
    present(
        window,
        overlay,
        reason,
        main,
        daemon,
        notifications,
        state,
        agent,
        cx,
    );
    let compact = match layout {
        PanelLayout::Keep => return,
        PanelLayout::Compact => true,
        PanelLayout::Full => false,
    };
    if let Some(open) = window.as_ref() {
        let panel = open.panel.clone();
        open.handle
            .update(cx, |_, window, cx| {
                panel
                    .update(cx, |panel, cx| panel.set_compact(compact, window, cx))
                    .ok();
            })
            .ok();
    }
}

/// Presents the recording panel, creating it when needed. Where the platform
/// has a nonactivating panel, nothing here activates BroScribe. When the
/// overlay fails, it fails closed: the still-hidden popup is closed unseen,
/// an ordinary window takes its place (focused only when the user asked),
/// and the panel and a durable notice say why. Closing the panel never stops
/// capture.
#[allow(clippy::too_many_arguments)]
fn present(
    window: &mut Option<PanelWindow>,
    overlay: &Rc<dyn RecordingOverlay>,
    reason: PanelReason,
    main: Option<Bounds<gpui::Pixels>>,
    daemon: &Entity<DaemonClient>,
    notifications: &Entity<NotificationHost>,
    state: &Entity<AppState>,
    agent: &Entity<AgentStarter>,
    cx: &mut App,
) {
    if let Some(open) = window.clone() {
        let shown = open.handle.update(cx, |_, window, _| {
            match existing_presentation(open.mode, reason) {
                ExistingPresentation::OrderFrontRegardless => overlay
                    .present_existing(&*window)
                    .inspect_err(|e| {
                        tracing::warn!(code = e.code(), "presenting the recording panel");
                    })
                    .is_err(),
                ExistingPresentation::Activate => {
                    focus_panel(
                        window,
                        open.mode,
                        overlay.as_ref(),
                        reason,
                        open.panel.clone(),
                    );
                    false
                }
                ExistingPresentation::Leave => {
                    if let Err(error) = overlay.present_standard(&*window) {
                        tracing::warn!(
                            code = error.code(),
                            "presenting floating recording controls"
                        );
                    }
                    false
                }
            }
        });
        match shown {
            Ok(failure) => {
                // Left where it is (still the configured panel); never
                // activated as a substitute.
                if failure {
                    warn_in_panel(&open.panel, cx);
                    post_overlay_notice(notifications, cx);
                }
                // The user asked for it: it stays open even after the
                // capture it showed ended.
                if reason != PanelReason::Automatic {
                    open.panel.update(cx, |panel, _| panel.keep_open()).ok();
                }
                return;
            }
            // Closed by the user: open a new one below.
            Err(_) => *window = None,
        }
    }
    let capability = overlay.capability();
    let Some((handle, view, placement)) = open_panel(
        capability,
        overlay,
        main,
        daemon,
        notifications,
        state,
        agent,
        cx,
    ) else {
        return;
    };
    if reason != PanelReason::Automatic {
        view.update(cx, |panel, _| panel.keep_open());
    }
    if capability == OverlayCapability::Standard {
        // The persistent overlay is unavailable here: said in the panel.
        view.update(cx, |panel, cx| {
            panel.overlay_note = true;
            cx.notify();
        });
        if reason != PanelReason::Automatic {
            handle
                .update(cx, |_, window, _| {
                    focus_panel(
                        window,
                        capability,
                        overlay.as_ref(),
                        reason,
                        view.downgrade(),
                    );
                })
                .ok();
        }
        *window = Some(PanelWindow {
            handle,
            panel: view.downgrade(),
            mode: capability,
        });
        return;
    }
    let overlay = overlay.clone();
    let presented = handle.update(cx, |_, window, _| overlay.present_new(&*window, placement));
    match presented {
        // The presence lives (and its observer stays) exactly as long as
        // the panel.
        Ok(Ok(presence)) => {
            view.update(cx, |panel, _| panel._overlay = Some(presence));
            if reason != PanelReason::Automatic {
                handle
                    .update(cx, |_, window, _| {
                        focus_panel(
                            window,
                            capability,
                            overlay.as_ref(),
                            reason,
                            view.downgrade(),
                        );
                    })
                    .ok();
            }
            *window = Some(PanelWindow {
                handle,
                panel: view.downgrade(),
                mode: capability,
            });
            return;
        }
        Ok(Err(e)) => {
            tracing::warn!(code = e.code(), "recording overlay unavailable");
        }
        Err(_) => {
            tracing::warn!("recording overlay unavailable: the window closed");
        }
    };
    // The popup was never shown nor reconfigured: close it unseen.
    let _ = gpui::AnyWindowHandle::from(handle).update(cx, |_, window, cx| {
        crate::ui::windows::close_window_checked(window, cx);
    });
    drop(view);
    let fallback = open_panel(
        OverlayCapability::Standard,
        &overlay,
        main,
        daemon,
        notifications,
        state,
        agent,
        cx,
    );
    if let Some((fallback, panel, _)) = fallback {
        if reason != PanelReason::Automatic {
            panel.update(cx, |panel, _| panel.keep_open());
        }
        let panel = panel.downgrade();
        warn_in_panel(&panel, cx);
        // Only the user's own request may focus the ordinary window.
        if reason != PanelReason::Automatic {
            fallback
                .update(cx, |_, window, _| {
                    focus_panel(
                        window,
                        OverlayCapability::Standard,
                        overlay.as_ref(),
                        reason,
                        panel.clone(),
                    );
                })
                .ok();
        }
        *window = Some(PanelWindow {
            handle: fallback,
            panel,
            mode: OverlayCapability::Standard,
        });
    }
    post_overlay_notice(notifications, cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use broscribe_platform::fakes::FakeNotifier;
    use gpui::{TestAppContext, WindowHandle};
    use serde_json::json;

    use crate::daemon::{EventStream, Transport};
    use crate::views::person_picker::fixtures::{self, Synthetic};

    mod live_view;

    #[test]
    fn meters_throttle_to_ten_hz_and_ignore_unchanged_values() {
        let mut panel = PanelModel::default();
        let now = Instant::now();
        assert!(panel.meters(-12., -20., now));
        assert!(!panel.meters(-1., -2., now + Duration::from_millis(99)));
        assert_eq!(panel.meters, [-12, -20]);
        assert!(panel.meters(-1., -2., now + Duration::from_millis(100)));
        assert!(!panel.meters(-1.1, -2.1, now + Duration::from_millis(200)));
    }
    #[test]
    fn trailing_meter_sample_is_coalesced_not_lost() {
        let mut panel = PanelModel::default();
        let now = Instant::now();
        assert!(panel.meters(-10., -20., now));
        assert!(!panel.meters(-120., -120., now + Duration::from_millis(99)));
        assert_eq!(
            panel.meter_flush_delay(now + Duration::from_millis(99)),
            Some(Duration::from_millis(1))
        );
        assert!(panel.flush_meters(now + Duration::from_millis(100)));
        assert_eq!(panel.meters, [-120, -120]);
        assert!(!panel.flush_meters(now + Duration::from_millis(200)));
    }
    #[test]
    fn language_picker_uses_timestamped_daemon_span_action() {
        assert_eq!(
            PanelModel::language_action("s1", " pt-BR "),
            Call::RecordLanguage {
                session_id: "s1".into(),
                language: "pt-BR".into()
            }
        );
    }
    #[test]
    fn preview_gap_is_visible_and_does_not_imply_recording_loss() {
        let mut panel = PanelModel::default();
        panel.apply(&recording("s1"), Instant::now());
        assert!(panel.apply(
            &Event::PreviewGap {
                session_id: "s1".into(),
                track: broscribe_ipc::Track::System,
                from_s: 3.,
                to_s: 8.
            },
            Instant::now()
        ));
        let (time, track, ..) = panel.lines[0].presentation_in(Locale::EnUs);
        assert_eq!((time.as_str(), track), ("0:03–0:08", "Others"));
    }

    #[test]
    fn preview_translates_track_labels_but_keeps_saved_names_and_words_verbatim() {
        for (speaker, track) in [
            (LiveSpeaker::Me, Some(Track::Mic)),
            (LiveSpeaker::Others, Some(Track::System)),
            (
                LiveSpeaker::Person {
                    person_id: "synthetic".into(),
                    name: "Me".into(),
                },
                None,
            ),
        ] {
            let line = PreviewLine::Transcript {
                at_s: 1.,
                speaker,
                text: "Synthetic words".into(),
            };
            for locale in Locale::ALL {
                let (_, name, _, words, spoken) = line.presentation_in(locale);
                let expected = track.map_or("Me", |t| track_label_in(locale, t));
                assert_eq!(name, expected);
                assert_eq!(words, "Synthetic words");
                assert!(spoken.contains(expected) && spoken.contains(words));
            }
        }
    }

    #[test]
    fn af_drafts_late_snapshot_keeps_the_live_identity_event() {
        let now = Instant::now();
        let mut panel = PanelModel::default();
        panel.apply(&recording("s1"), now);
        assert_eq!(panel.take_snapshot_request().as_deref(), Some("s1"));
        let ready = LiveIdentityState {
            status: LiveIdentityStatus::Ready,
            epoch: 1,
        };
        panel.apply(
            &Event::LiveIdentity {
                session_id: "s1".into(),
                identity: ready.clone(),
            },
            now,
        );
        let loading = LiveIdentityState {
            status: LiveIdentityStatus::Loading { elapsed_ms: 0 },
            epoch: 1,
        };
        let snapshot = LiveSnapshot {
            session_id: "s1".into(),
            track_pauses: vec![],
            identity: loading.clone(),
            evidence: String::new(),
            turns: vec![],
        };
        assert!(panel.apply_snapshot("s1", Some(snapshot.clone())));
        assert_eq!(panel.identity, ready);
        panel.want_snapshot();
        panel.take_snapshot_request();
        assert!(panel.apply_snapshot("s1", Some(snapshot)));
        assert_eq!(panel.identity, loading);
    }

    /// A stopped recording's supervisors may still publish after the next
    /// one started: the panel showing the new one never takes that late
    /// transcript, gap, preview or identity state as its own, and still
    /// shows the new recording's own.
    #[test]
    fn a_stopped_recordings_late_live_events_never_change_the_shown_recording() {
        let now = Instant::now();
        let mut panel = PanelModel::default();
        panel.apply(&recording("s-a"), now);
        panel.apply(&recording("s-b"), now);
        let ready = broscribe_ipc::PreviewState::Ready {
            model: "synthetic".into(),
        };
        assert!(panel.apply(
            &Event::Preview {
                session_id: "s-b".into(),
                preview: ready.clone(),
            },
            now
        ));
        let identity = |status| LiveIdentityState { status, epoch: 1 };
        assert!(panel.apply(
            &Event::LiveIdentity {
                session_id: "s-b".into(),
                identity: identity(broscribe_ipc::live::LiveIdentityStatus::Ready),
            },
            now
        ));
        let (revision, rows) = (panel.revision(), panel.rows_revision());
        let segment = |text: &str| broscribe_ipc::LiveSegment {
            track: broscribe_ipc::Track::Mic,
            start_s: 1.,
            end_s: 2.,
            text: text.into(),
            speaker: LiveSpeaker::Me,
            words: Vec::new(),
        };
        for late in [
            Event::LiveTranscript {
                session_id: "s-a".into(),
                segment: segment("late synthetic words"),
            },
            Event::PreviewGap {
                session_id: "s-a".into(),
                track: broscribe_ipc::Track::System,
                from_s: 3.,
                to_s: 8.,
            },
            Event::Preview {
                session_id: "s-a".into(),
                preview: broscribe_ipc::PreviewState::Off,
            },
            Event::LiveIdentity {
                session_id: "s-a".into(),
                identity: identity(broscribe_ipc::live::LiveIdentityStatus::Idle),
            },
        ] {
            assert!(!panel.apply(&late, now), "{late:?}");
        }
        assert_eq!((panel.revision(), panel.rows_revision()), (revision, rows));
        assert!(panel.lines.is_empty());
        assert_eq!(panel.preview, ready);
        assert_eq!(
            panel.identity,
            identity(broscribe_ipc::live::LiveIdentityStatus::Ready)
        );
        // The shown recording's own transcript and `idle` still arrive.
        assert!(panel.apply(
            &Event::LiveTranscript {
                session_id: "s-b".into(),
                segment: segment("own synthetic words"),
            },
            now
        ));
        assert_eq!(panel.lines.len(), 1);
        assert!(panel.apply(
            &Event::LiveIdentity {
                session_id: "s-b".into(),
                identity: identity(broscribe_ipc::live::LiveIdentityStatus::Idle),
            },
            now
        ));
    }

    fn member(name: &str, email: Option<&str>) -> broscribe_readers::RosterMember {
        broscribe_readers::RosterMember {
            name: name.into(),
            email: email.map(str::to_owned),
            is_self: false,
        }
    }

    #[test]
    fn observed_roster_matches_confirmed_attendance_by_email_or_name() {
        let attendee = member("Synthetic Attendee", Some("attendee@example.com"));
        let mut confirmed = BTreeMap::new();
        assert!(!observed_confirmed(&attendee, &confirmed));
        confirmed.insert(
            "p-1".to_owned(),
            RosterPerson {
                name: "Someone Else".into(),
                emails: vec!["ATTENDEE@example.com".into()],
            },
        );
        assert!(observed_confirmed(&attendee, &confirmed), "by email");
        let by_name = member("Sýnthetic Áttendee", None);
        confirmed.insert(
            "p-2".to_owned(),
            RosterPerson {
                name: "synthetic attendee".into(),
                emails: Vec::new(),
            },
        );
        assert!(observed_confirmed(&by_name, &confirmed), "by folded name");
    }

    #[test]
    fn tag_input_adds_literally_and_removal_is_explicit() {
        assert_eq!(tag_call("s1", " , "), None);
        assert_eq!(
            tag_call("s1", "alpha, -literal ,alpha,, +plus"),
            Some(Call::RecordTag {
                tags: vec!["+alpha".into(), "+-literal".into(), "++plus".into()],
                session_id: "s1".into(),
            })
        );
        assert_eq!(
            remove_tag_call("s1", "-literal"),
            Call::RecordTag {
                tags: vec!["--literal".into()],
                session_id: "s1".into(),
            }
        );
    }

    #[test]
    fn localized_agent_feedback_keeps_recovery_without_diagnostic_values() {
        use broscribe_core::activity;
        use broscribe_ipc::recording_words::RECORDING_FOLDER_CONFLICT;

        let conflict = format!("{RECORDING_FOLDER_CONFLICT}\n/synthetic/private/folder");
        let missing = format!(
            "{} {}",
            activity::FINAL_SAVE_MISSING_CAPTURE,
            activity::FINAL_SAVE_AUDIO_MISSING
        );
        for locale in [Locale::PtBr, Locale::FrFr] {
            for (code, key) in [
                ("stale_session", Key::FeedbackAgentStaleSession),
                ("stale_turn", Key::FeedbackAgentStaleTurn),
                ("partial_outcome", Key::FeedbackAgentPartialOutcome),
                ("stale_binding", Key::FeedbackAgentStaleBinding),
                ("not_retryable", Key::FeedbackAgentNotRetryable),
            ] {
                let refusal = IpcError::new(code, "opaque /synthetic/private");
                let text = control_error_in(locale, &refusal);
                assert_eq!(text, i18n::t_in(locale, key));
                assert_ne!(text, control_error(&refusal));
            }
            let automatic = save_failure_text_in(
                SaveFailure::Automatic { attempts: 2 },
                Some("model missing: /synthetic/private"),
                locale,
            );
            assert!(automatic.contains('2'));
            assert!(automatic.contains(i18n::t_in(locale, Key::FeedbackAgentModelMissing)));
            assert!(automatic.ends_with(i18n::t_in(locale, Key::FeedbackAgentAutoRetry)));
            assert!(!automatic.contains("private"));

            let manual = save_failure_text_in(SaveFailure::Manual, Some(&conflict), locale);
            assert!(manual.contains(i18n::t_in(locale, Key::FeedbackAgentFolderConflict)));
            assert!(manual.ends_with(i18n::t_in(locale, Key::FeedbackAgentManualRetry)));
            assert!(!manual.contains("private"));
            let repair = save_failure_text_in(SaveFailure::Repair, Some(&conflict), locale);
            assert!(repair.ends_with(i18n::t_in(locale, Key::FeedbackAgentRepair)));
            assert!(!repair.contains("private"));

            let opaque = format!(
                "{} Verify failed (os error 13)",
                activity::FINAL_SAVE_KEPT_CAPTURE
            );
            let advice = save_failure_text_in(SaveFailure::Manual, Some(&opaque), locale);
            assert!(advice.starts_with(i18n::t_in(locale, Key::FeedbackAgentCaptureKept)));
            assert!(advice.ends_with(i18n::t_in(locale, Key::FeedbackAgentVerifyRecording)));
            let recovery = save_failure_text_in(SaveFailure::Manual, Some(&missing), locale);
            assert!(recovery.starts_with(i18n::t_in(locale, Key::FeedbackAgentCaptureMissing)));
            assert!(recovery.ends_with(i18n::t_in(locale, Key::FeedbackAgentRestoreAudio)));
            assert!(!recovery.contains(i18n::t_in(locale, Key::FeedbackAgentKept)));
            assert_eq!(
                stopped_cause_in(locale, Some("opaque /synthetic/private")),
                None
            );
        }
    }

    #[test]
    fn answers_become_explicit_statuses() {
        assert!(
            control_error(&IpcError::new("stale_session", "x")).contains("nothing was changed")
        );
        // WRT-04: an unknown refusal shows the agent's words, never its code.
        assert_eq!(
            control_error(&IpcError::new(
                "invalid_input",
                "plain failure (with words)"
            )),
            "Plain failure (with words)."
        );
        let ControlStatus::Done {
            text,
            meeting: None,
        } = participant_outcome(
            &json!({"status": "confirmed", "person_id": "p-1", "created": true}),
            "Synthetic Newcomer",
        )
        else {
            panic!("expected attendance confirmation")
        };
        assert_eq!(
            text.text_in(Locale::EnUs),
            "Added Synthetic Newcomer as a new person (name only, no voice) and confirmed attendance."
        );
        let ControlStatus::Failed(partial) = participant_outcome(
            &json!({"status": "partial", "person_id": "p-1", "created": true,
                    "attendance": false, "message": "journal busy"}),
            "Synthetic Newcomer",
        ) else {
            panic!("partial is a failure");
        };
        assert_eq!(
            partial.text_in(Locale::EnUs),
            "Synthetic Newcomer was added as a new person, but attendance wasn't confirmed. \
             Choose them again to retry."
        );
        // WRT-04: the code the agent's message carries stays out.
        let partial = control_error(&IpcError::new(
            "partial_outcome",
            "person p-1 was created, but the live turn was not attributed (stale_turn)",
        ));
        assert_eq!(
            partial,
            "A new name-only person was created, but this line's name wasn't saved. Choose \
             them again to retry."
        );
        assert_eq!(
            title_outcome(&json!({"status": "already_published", "meeting_id": "m-1"})),
            ControlStatus::Done {
                text: Key::PanelRenameMeeting.into(),
                meeting: Some(MeetingLink {
                    meeting_id: "m-1".into(),
                    offer_delete: false
                }),
            }
        );
        let ControlStatus::Done { meeting, .. } =
            discard_outcome(&json!({"status": "already_saved", "meeting_id": "m-2"}))
        else {
            panic!("already saved is answered");
        };
        assert!(meeting.unwrap().offer_delete);
        let ControlStatus::MeetingDeleted {
            text,
            details,
            folder,
        } = discard_outcome(&json!({
            "status": "left_in_place",
            "message": broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE,
            "folder": "/synthetic/journals/s-old"
        }))
        else {
            panic!("legacy left_in_place must show folder and details");
        };
        assert_eq!(
            text.text_in(Locale::EnUs),
            broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
        );
        assert_eq!(
            folder,
            Some(std::path::PathBuf::from("/synthetic/journals/s-old"))
        );
        assert!(details.contains("/synthetic/journals/s-old"));
    }

    // ---- the panel through the real IPC seam, with a fake agent ----

    type Reply = Box<dyn FnMut(&Call) -> Result<Value, IpcError> + Send>;

    /// The agent's refusal written as its log line, "message (code)".
    fn refusal(text: &str) -> IpcError {
        let (message, code) = text
            .strip_suffix(')')
            .and_then(|inner| inner.rsplit_once(" ("))
            .expect("\"message (code)\"");
        IpcError::new(code, message)
    }

    /// The agent's side of the transport: records every call and answers it.
    struct FakeAgent {
        calls: Mutex<Vec<Call>>,
        reply: Mutex<Reply>,
    }
    impl FakeAgent {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply: Mutex::new(Box::new(|_| Ok(json!({})))),
            })
        }
        fn answer(&self, reply: impl FnMut(&Call) -> Result<Value, IpcError> + Send + 'static) {
            *self.reply.lock().unwrap() = Box::new(reply);
        }
        /// Every call but the `record.live` snapshots the client fetches on
        /// its own (see [`Self::snapshots`]).
        fn calls(&self) -> Vec<Call> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| !matches!(c, Call::RecordLive { .. }))
                .cloned()
                .collect()
        }
        /// Sessions of the `record.live` snapshots requested so far.
        fn snapshots(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter_map(|c| match c {
                    Call::RecordLive { session_id } => Some(session_id.clone()),
                    _ => None,
                })
                .collect()
        }
    }
    impl Transport for FakeAgent {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            Err(IpcError::new("unused", "events are delivered by the test"))
        }
        fn call(&self, call: Call) -> Result<Value, IpcError> {
            self.calls.lock().unwrap().push(call.clone());
            (self.reply.lock().unwrap())(&call)
        }
    }

    fn daemon_state(recording: Option<&str>, stopped: Value, saved: Value) -> Event {
        let recording = recording.map(|session| {
            json!({
                "session_id": session,
                "status": "recording",
                "started_at": "2026-11-14T10:00:00Z",
                "elapsed_s": 1.0,
                "language": null,
                "app": "teams",
                "title": format!("Synthetic {session}"),
                "setup": null,
                "participants": [],
                "observed_roster": [],
                "tags": ["kept"],
                "health": healthy()
            })
        });
        let state = serde_json::from_value(json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": "",
            "recording": recording,
            "stopped": stopped,
            "saved": saved,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" },
            "pending_notifications": []
        }))
        .unwrap();
        Event::State(Box::new(state))
    }

    /// Both tracks capturing, nothing lost, disk not measured yet.
    fn healthy() -> Value {
        json!({ "tracks": [
            { "track": "mic", "state": "capturing", "dropped_frames": 0, "failures": 0 },
            { "track": "system", "state": "capturing", "dropped_frames": 0, "failures": 0 }
        ] })
    }

    /// A stopped recording's state as the agent sends it.
    fn processing() -> Value {
        json!({ "phase": "running" })
    }

    fn recording(session: &str) -> Event {
        daemon_state(Some(session), json!([]), json!([]))
    }

    struct Harness {
        window: WindowHandle<RecordingPanel>,
        daemon: Entity<DaemonClient>,
        notifications: Entity<NotificationHost>,
        agent: Arc<FakeAgent>,
        state: Entity<AppState>,
        starter: Entity<AgentStarter>,
        _s: Synthetic,
        _dir: tempfile::TempDir,
    }

    impl Harness {
        fn new(cx: &mut TestAppContext) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (state, _lib, s) = fixtures::state(cx, dir.path());
            let agent = FakeAgent::new();
            let transport: Arc<dyn Transport> = agent.clone();
            let daemon = cx.update(|cx| DaemonClient::detached(transport, cx));
            let notifications = cx.update(|cx| {
                NotificationHost::attach(
                    daemon.clone(),
                    Box::new(FakeNotifier::default()),
                    dir.path().join("data"),
                    cx,
                )
            });
            let starter = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
            let window = Self::open(cx, &daemon, &notifications, &state, &starter);
            Self {
                window,
                daemon,
                notifications,
                agent,
                state,
                starter,
                _s: s,
                _dir: dir,
            }
        }

        fn open(
            cx: &mut TestAppContext,
            daemon: &Entity<DaemonClient>,
            notifications: &Entity<NotificationHost>,
            state: &Entity<AppState>,
            starter: &Entity<AgentStarter>,
        ) -> WindowHandle<RecordingPanel> {
            let window = cx.add_window({
                let (daemon, notifications, state, starter) = (
                    daemon.clone(),
                    notifications.clone(),
                    state.clone(),
                    starter.clone(),
                );
                move |window, cx| {
                    RecordingPanel::new(daemon, notifications, state, starter, window, cx)
                }
            });
            cx.run_until_parked();
            window
        }

        /// The panel as the app opens it, under gpui-component's Root, for
        /// the Tab-through harness. The plain test window closes first.
        fn rooted<'a>(
            &self,
            cx: &'a mut TestAppContext,
            reading: broscribe_core::config::ReadingSize,
        ) -> (Entity<RecordingPanel>, &'a mut gpui::VisualTestContext) {
            self.window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
            let (width, height) = panel_size(reading, Some(1440.));
            let (daemon, notifications, state, starter) = (
                self.daemon.clone(),
                self.notifications.clone(),
                self.state.clone(),
                self.starter.clone(),
            );
            let (panel, visual) = crate::ui::kit::root_window(cx, width, height, |window, cx| {
                cx.new(|cx| RecordingPanel::new(daemon, notifications, state, starter, window, cx))
            });
            crate::ui::kit::use_text_size(visual, reading);
            (panel, visual)
        }

        /// Whether the panel window is still open.
        fn open_now(&self, cx: &mut TestAppContext) -> bool {
            self.window.update(cx, |_, _, _| ()).is_ok()
        }

        /// The user opens the panel again (menu Open): a new panel.
        fn reopen(&mut self, cx: &mut TestAppContext) {
            assert!(!self.open_now(cx), "the previous panel closed");
            self.window = Self::open(
                cx,
                &self.daemon,
                &self.notifications,
                &self.state,
                &self.starter,
            );
        }

        fn event(&self, cx: &mut TestAppContext, mut event: Event) {
            if let Event::State(state) = &mut event
                && state.library.is_empty()
            {
                state.library = self
                    .state
                    .read_with(cx, |state, _| state.library().root().display().to_string());
            }
            self.daemon.update(cx, |d, cx| d.received(event, cx));
            cx.run_until_parked();
        }

        fn event_on_open_library(&self, cx: &mut TestAppContext, event: Event) {
            let library = self.state.read_with(cx, |state, _| state.library().clone());
            self.event(cx, on_library(event, &library));
        }

        fn act(
            &self,
            cx: &mut TestAppContext,
            f: impl FnOnce(&mut RecordingPanel, &mut Window, &mut Context<RecordingPanel>),
        ) {
            self.window
                .update(cx, |view, window, cx| f(view, window, cx))
                .unwrap();
            cx.run_until_parked();
        }

        fn status(&self, cx: &mut TestAppContext, control: Control) -> Option<ControlStatus> {
            self.window
                .update(cx, |view, _, cx| view.shown_status(control, cx).cloned())
                .unwrap()
        }

        fn type_into(
            &self,
            cx: &mut TestAppContext,
            input: impl Fn(&RecordingPanel) -> Entity<InputState>,
            text: &str,
        ) {
            let text = text.to_owned();
            self.act(cx, move |view, window, cx| {
                input(view).update(cx, |i, cx| i.set_value(text, window, cx))
            });
        }

        fn value(
            &self,
            cx: &mut TestAppContext,
            input: impl Fn(&RecordingPanel) -> Entity<InputState>,
        ) -> String {
            self.window
                .update(cx, |view, _, cx| input(view).read(cx).value().to_string())
                .unwrap()
        }
    }

    #[gpui::test]
    fn meter_events_never_clear_a_command_error(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.agent
            .answer(|_| Err(refusal("capture device busy (busy)")));
        // A menu command's failure is the agent-level error.
        h.daemon.update(cx, |d, cx| {
            d.send(
                Call::RecordStop {
                    session_id: "s1".into(),
                },
                cx,
            )
        });
        cx.run_until_parked();
        // A panel control's failure stays beside the control.
        h.act(cx, |view, window, cx| {
            view.session_action("s1", SessionCommand::Pause, window, cx)
        });
        for _ in 0..30 {
            h.event(
                cx,
                Event::Meters {
                    me_dbfs: -20.,
                    others_dbfs: -30.,
                },
            );
        }
        h.event(cx, recording("s1"));
        assert_eq!(
            h.daemon.read_with(cx, |d, _| d.error_in(Locale::EnUs)),
            Some("Capture device busy.".into())
        );
        assert!(
            matches!(h.status(cx, Control::Session),Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs) == "Capture device busy.")
        );
        // Only a reconnection, or a later successful command, clears it.
        h.daemon.update(cx, |d, cx| d.lost(None, cx));
        h.event(cx, recording("s1"));
        assert_eq!(
            h.daemon.read_with(cx, |d, _| d.error_in(Locale::EnUs)),
            None
        );
        assert!(matches!(
            h.status(cx, Control::Session),
            Some(ControlStatus::Failed(_))
        ));
    }

    #[gpui::test]
    fn typed_participant_is_created_by_the_agent_and_the_draft_clears_on_success(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.act(cx, |view, window, cx| {
            view.open_roster(&view.attendance_target("s1", cx), None, "", window, cx)
        });
        let picker = h
            .window
            .update(cx, |v, _, _| v.picker.as_ref().unwrap().0.clone())
            .unwrap();
        h.act(cx, |_, window, cx| {
            picker.update(cx, |p, cx| p.set_query("Synthetic Newcomer", window, cx))
        });
        // An ambiguous name is refused: the draft stays for a fix.
        h.agent
            .answer(|_| Err(refusal("several people are called that (invalid_input)")));
        h.act(cx, |_, _, cx| picker.update(cx, |p, cx| p.use_typed(cx)));
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordParticipant { session_id, person_ref, action: ParticipantAction::Confirm, .. }]
                if session_id == "s1" && person_ref == "Synthetic Newcomer"
        ));
        assert!(matches!(
            h.status(cx, Control::Participant),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs) == "Several people are called that."
        ));
        assert_ne!(
            picker.read_with(cx, |p, _| p.typed()),
            crate::views::person_picker::TypedName::Empty
        );
        // Accepted: a name-only person, attendance only, the draft cleared.
        h.agent.answer(|_| {
            Ok(json!({"status": "confirmed", "person_id": "p-synthetic", "created": true}))
        });
        h.act(cx, |_, _, cx| picker.update(cx, |p, cx| p.use_typed(cx)));
        assert!(matches!(
            h.status(cx, Control::Participant),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs).contains("name only, no voice")
        ));
        assert_eq!(
            picker.read_with(cx, |p, _| p.typed()),
            crate::views::person_picker::TypedName::Empty
        );
        let confirmed = h
            .window
            .update(cx, |v, _, _| v.confirmed.contains_key("p-synthetic"))
            .unwrap();
        assert!(confirmed);
        // A partial outcome says attendance was not recorded.
        h.agent.answer(|_| {
            Ok(
                json!({"status": "partial", "person_id": "p-other", "created": true,
                      "attendance": false, "message": "journal write failed"}),
            )
        });
        h.act(cx, |_, window, cx| {
            picker.update(cx, |p, cx| p.set_query("Synthetic Other", window, cx))
        });
        h.act(cx, |_, _, cx| picker.update(cx, |p, cx| p.use_typed(cx)));
        assert!(matches!(
            h.status(cx, Control::Participant),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("attendance wasn't confirmed")
                && !text.text_in(Locale::EnUs).contains("journal write failed")
        ));
        assert!(
            !h.window
                .update(cx, |v, _, _| v.confirmed.contains_key("p-other"))
                .unwrap()
        );
    }

    #[gpui::test]
    fn a_stale_session_answer_never_touches_a_newer_session(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.agent.answer(|_| Ok(json!({"tags": ["late"]})));
        h.type_into(cx, |v| v.drafts.tag.clone(), "late");
        // Submitted for s1; s2 replaces it before the answer is applied.
        h.window
            .update(cx, |view, window, cx| view.submit_tags("s1", window, cx))
            .unwrap();
        h.daemon.update(cx, |d, cx| d.received(recording("s2"), cx));
        cx.run_until_parked();
        assert_eq!(h.status(cx, Control::Tag), None);
        let tags = h.window.update(cx, |v, _, cx| v.shown_tags(cx)).unwrap();
        assert_eq!(tags, ["kept"], "s2 shows its own snapshot");
        assert_eq!(h.value(cx, |v| v.drafts.tag.clone()), "");
        // The agent refuses a stale target explicitly.
        h.agent
            .answer(|_| Err(refusal("session s1 is not active (stale_session)")));
        h.type_into(cx, |v| v.drafts.note.clone(), "Synthetic note");
        h.act(cx, |view, window, cx| view.submit_note("s2", window, cx));
        assert!(matches!(
            h.status(cx, Control::Note),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("nothing was changed")
        ));
        assert_eq!(h.value(cx, |v| v.drafts.note.clone()), "Synthetic note");
    }

    #[gpui::test]
    fn tags_show_as_chips_and_are_added_and_removed_literally(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        // Empty input sends nothing.
        h.type_into(cx, |v| v.drafts.tag.clone(), " , ");
        h.act(cx, |view, window, cx| view.submit_tags("s1", window, cx));
        assert!(h.agent.calls().is_empty());
        h.agent
            .answer(|_| Ok(json!({"tags": ["kept", "alpha", "-literal"]})));
        h.type_into(cx, |v| v.drafts.tag.clone(), "alpha, -literal");
        h.act(cx, |view, window, cx| view.submit_tags("s1", window, cx));
        assert_eq!(
            h.agent.calls(),
            [Call::RecordTag {
                tags: vec!["+alpha".into(), "+-literal".into()],
                session_id: "s1".into(),
            }]
        );
        assert_eq!(h.value(cx, |v| v.drafts.tag.clone()), "");
        let tags = h.window.update(cx, |v, _, cx| v.shown_tags(cx)).unwrap();
        assert_eq!(tags, ["kept", "alpha", "-literal"]);
        h.agent.answer(|_| Ok(json!({"tags": ["kept", "alpha"]})));
        h.act(cx, |view, window, cx| {
            view.remove_tag("s1", "-literal", view.tag_snapshots, window, cx)
        });
        assert_eq!(
            h.agent.calls()[1],
            Call::RecordTag {
                tags: vec!["--literal".into()],
                session_id: "s1".into(),
            }
        );
        let tags = h.window.update(cx, |v, _, cx| v.shown_tags(cx)).unwrap();
        assert_eq!(tags, ["kept", "alpha"]);
    }

    /// The title field of recording `session`.
    fn title_of(session: &'static str) -> impl Fn(&RecordingPanel) -> Entity<InputState> {
        move |v| v.title_input(session).expect("a title editor")
    }

    fn stopped_entry(session: &str, title: Option<&str>) -> Value {
        json!({ "session_id": session, "title": title, "tags": [],
                "stopped_at": "2026-11-14T11:00:00Z", "state": processing() })
    }

    #[gpui::test]
    fn r27_recording_controls_focus_the_waiting_session(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.state
            .update(cx, |state, cx| state.attach_daemon(h.daemon.clone(), cx));
        h.event_on_open_library(
            cx,
            daemon_state(
                Some("s2"),
                json!([stopped_entry("s1", Some("Synthetic meeting"))]),
                json!([]),
            ),
        );
        h.act(cx, |view, window, cx| {
            view.show_recording_session("s1", window, cx);
        });
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        crate::ui::kit::dialog_gate::draw(&mut visual);
        visual.update(|window, cx| window.simulate_next_frame(cx));
        h.act(cx, |view, window, _| {
            assert_eq!(view.notice_target.as_deref(), Some("s1"));
            assert_eq!(view.tab, RecordingPanelTab::Details);
            assert!(view.titles["s1"].rename_focus.is_focused(window));
        });
        h.event_on_open_library(cx, recording("s2"));
        h.act(cx, |view, window, cx| {
            view.show_recording_session("s1", window, cx);
            assert!(view.notice_target.is_none());
            assert_eq!(view.tab, RecordingPanelTab::Details);
            view.show_recording_session("s2", window, cx);
            assert_eq!(view.tab, RecordingPanelTab::Transcript);
        });
    }

    #[gpui::test]
    fn r36_layout_scrolls_recording_details_past_the_active_start_time(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;
        use broscribe_core::config::ReadingSize;

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        let mut earlier = stopped_entry("s-earlier", Some("Synthetic earlier recording to finish"));
        earlier["state"] = json!({"phase": "failed", "error": "Synthetic failure"});
        let mut event = daemon_state(Some("s-active"), json!([earlier]), json!([]));
        if let Event::State(state) = &mut event {
            state.recording.as_mut().unwrap().title = Some("Telescope loan agreement".into());
        }
        h.event(cx, event);
        let (panel, visual) = h.rooted(cx, ReadingSize::Largest);
        crate::ui::kit::resize(visual, 728., 716.);
        let scroll = panel.update(visual, |panel, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
            panel.details_scroll.clone()
        });
        draw(visual);
        let facts = visual.debug_bounds("panel-recording-facts").unwrap();
        let viewport = scroll.bounds();
        assert!(
            facts.top() >= viewport.top() && facts.bottom() <= viewport.bottom(),
            "{facts:?} outside {viewport:?}"
        );
        for id in ["other-recording-visor", "recording-visor"] {
            let card = visual.debug_bounds(id).unwrap();
            assert!(
                card.top() >= viewport.top() && card.bottom() <= viewport.bottom(),
                "{id}: {card:?}"
            );
        }
        visual.update(|window, _| {
            scroll.set_offset(gpui::point(Pixels::ZERO, -scroll.max_offset().y));
            window.refresh();
        });
        draw(visual);
        let card = visual.debug_bounds("stopped-s-earlier").unwrap();
        assert!(scroll.offset().y < Pixels::ZERO);
        assert_eq!(
            visual.debug_bounds("panel-recording-facts").unwrap().top(),
            facts.top() + scroll.offset().y
        );
        assert!(
            card.top() >= viewport.top() && card.bottom() <= viewport.bottom(),
            "{card:?} outside {viewport:?}"
        );
        crate::ui::kit::assert_tab_region(
            visual,
            "Recording Details with a stopped recording at Largest",
            "recording-details-scroll",
            &["Pause", "Stop and save", "Discard"],
        );
    }

    #[gpui::test]
    fn titles_follow_the_session_and_link_a_published_meeting(cx: &mut TestAppContext) {
        let mut h = Harness::new(cx);
        h.event_on_open_library(cx, recording("s1"));
        assert_eq!(h.value(cx, title_of("s1")), "Synthetic s1");
        h.agent.answer(|call| match call {
            Call::RecordTitle { title, .. } => Ok(json!({
                "status": "saved", "session_id": "s1", "title": title
            })),
            _ => Ok(json!({})),
        });
        h.type_into(cx, title_of("s1"), "  Synthetic renamed  ");
        h.act(cx, |view, window, cx| view.submit_title("s1", window, cx));
        let Call::RecordTitle {
            session_id, title, ..
        } = &h.agent.calls()[0]
        else {
            panic!("a title call");
        };
        assert_eq!(
            (session_id.as_str(), title.as_str()),
            ("s1", "Synthetic renamed")
        );
        assert!(matches!(
            h.status(cx, Control::Title),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs).starts_with("Title saved")
        ));
        // Stopped, still processing. Nothing unsaved is left in the panel
        // (its title was saved), so it closes with the capture.
        h.event_on_open_library(
            cx,
            daemon_state(
                None,
                json!([stopped_entry("s1", Some("Synthetic renamed"))]),
                json!([]),
            ),
        );
        assert!(!h.open_now(cx));
        // Reopened, its editor renames that stopped session.
        h.reopen(cx);
        assert_eq!(h.value(cx, title_of("s1")).trim(), "Synthetic renamed");
        h.agent
            .answer(|_| Ok(json!({"status": "already_published", "meeting_id": "m-synthetic"})));
        h.type_into(cx, title_of("s1"), "Synthetic final");
        h.act(cx, |view, window, cx| view.submit_title("s1", window, cx));
        assert!(matches!(
            &h.agent.calls()[1],
            Call::RecordTitle { session_id, .. } if session_id == "s1"
        ));
        assert!(matches!(
            h.status(cx, Control::Title),
            Some(ControlStatus::Done { meeting: Some(MeetingLink { meeting_id, .. }), .. })
                if meeting_id == "m-synthetic"
        ));
        // Nothing to rename once it has neither an active nor a stopped session.
        h.event(cx, daemon_state(None, json!([]), json!([])));
        h.act(cx, |view, window, cx| view.submit_title("s1", window, cx));
        assert_eq!(h.agent.calls().len(), 2);
    }

    #[gpui::test]
    fn every_stopped_recording_is_renamed_as_itself(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s3"));
        h.event(
            cx,
            daemon_state(
                Some("s3"),
                json!([
                    stopped_entry("s1", Some("Synthetic one")),
                    stopped_entry("s2", None)
                ]),
                json!([]),
            ),
        );
        // Each recording has its own field, with its own title.
        assert_eq!(h.value(cx, title_of("s1")), "Synthetic one");
        assert_eq!(h.value(cx, title_of("s2")), "");
        assert_eq!(h.value(cx, title_of("s3")), "Synthetic s3");
        h.agent.answer(|call| match call {
            Call::RecordTitle {
                session_id, title, ..
            } => Ok(json!({ "status": "saved", "session_id": session_id, "title": title })),
            _ => Ok(json!({})),
        });
        h.type_into(cx, title_of("s2"), "Synthetic two");
        h.type_into(cx, title_of("s1"), "Synthetic one, edited");
        h.act(cx, |view, window, cx| view.submit_title("s2", window, cx));
        let calls = h.agent.calls();
        assert!(matches!(
            &calls[..],
            [Call::RecordTitle { session_id, title, .. }]
                if session_id == "s2" && title == "Synthetic two"
        ));
        let status = |h: &Harness, cx: &mut TestAppContext, session: &'static str| {
            h.window
                .update(cx, |v, _, _| {
                    v.session_status(Control::Title, session).cloned()
                })
                .unwrap()
        };
        assert!(matches!(
            status(&h, cx, "s2"),
            Some(ControlStatus::Done { .. })
        ));
        assert_eq!(status(&h, cx, "s1"), None, "another recording's result");
        // s1's unsaved draft is untouched by s2's rename and by a state that
        // still carries s1's old title.
        h.event(
            cx,
            daemon_state(
                Some("s3"),
                json!([
                    stopped_entry("s1", Some("Synthetic one")),
                    stopped_entry("s2", Some("Synthetic two"))
                ]),
                json!([]),
            ),
        );
        assert_eq!(h.value(cx, title_of("s1")), "Synthetic one, edited");
        assert_eq!(h.value(cx, title_of("s2")), "Synthetic two");
    }

    #[gpui::test]
    fn discard_asks_first_and_never_reaches_a_newer_session(cx: &mut TestAppContext) {
        let mut h = Harness::new(cx);
        h.event(cx, recording("s1"));
        // Cancel changes nothing.
        h.act(cx, |view, _, cx| view.open_discard("s1".into(), cx));
        h.act(cx, |view, _, cx| view.cancel_discard(cx));
        assert!(h.agent.calls().is_empty());
        // A confirmation opened for s1 closes when s2 replaces it.
        h.act(cx, |view, _, cx| view.open_discard("s1".into(), cx));
        h.event_on_open_library(cx, recording("s2"));
        assert_eq!(
            h.window
                .update(cx, |v, _, _| v.discard_target().map(str::to_owned))
                .unwrap(),
            None
        );
        h.act(cx, |view, window, cx| view.confirm_discard(window, cx));
        assert!(h.agent.calls().is_empty());
        // Confirmed for s2: exactly that session; the answer may be "saved".
        h.agent
            .answer(|_| Ok(json!({"status": "already_saved", "meeting_id": "m-synthetic"})));
        h.act(cx, |view, _, cx| view.open_discard("s2".into(), cx));
        h.act(cx, |view, window, cx| view.confirm_discard(window, cx));
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordDiscard { session_id, .. }] if session_id == "s2"
        ));
        assert!(matches!(
            h.status(cx, Control::Discard),
            Some(ControlStatus::Done {
                meeting: Some(MeetingLink {
                    offer_delete: true,
                    ..
                }),
                ..
            })
        ));
        // A stopped, unsaved recording can still be discarded, from the
        // panel opened again (it closed with the capture of s2).
        h.event(
            cx,
            daemon_state(
                None,
                json!([stopped_entry("s3", None)]),
                json!([{ "session_id": "s2", "meeting_id": "m-synthetic", "title": null,
                         "saved_at": "2026-11-14T11:00:00Z" }]),
            ),
        );
        h.reopen(cx);
        h.agent.answer(|_| {
            Ok(json!({"status": "discarded", "session_id": "s3", "cleanup": "pending"}))
        });
        h.act(cx, |view, _, cx| view.open_discard("s3".into(), cx));
        h.act(cx, |view, window, cx| view.confirm_discard(window, cx));
        assert!(matches!(
            h.status(cx, Control::Discard),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs).contains("removed in the background")
        ));
        // A discarding session cannot be discarded again.
        h.event(
            cx,
            daemon_state(
                None,
                json!([{ "session_id": "s3", "title": null, "tags": [],
                         "stopped_at": "2026-11-14T11:00:00Z",
                         "state": { "phase": "discarding" } }]),
                json!([]),
            ),
        );
        h.act(cx, |view, _, cx| view.open_discard("s3".into(), cx));
        assert_eq!(
            h.window
                .update(cx, |v, _, _| v.discard_target().map(str::to_owned))
                .unwrap(),
            None
        );
    }

    #[gpui::test]
    fn discard_dialog_keeps_the_panel_and_returns_focus_to_the_recording(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{Expected, cancel_both_ways, click};

        let h = Harness::new(cx);
        h.event(
            cx,
            daemon_state(
                None,
                json!([stopped_entry("synthetic-stopped", None)]),
                json!([]),
            ),
        );
        let window = cx.add_window(|window, cx| {
            let panel = cx.new(|cx| {
                RecordingPanel::new(
                    h.daemon.clone(),
                    h.notifications.clone(),
                    h.state.clone(),
                    h.starter.clone(),
                    window,
                    cx,
                )
            });
            gpui::component::Root::new(panel, window, cx)
        });
        cx.run_until_parked();
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        cancel_both_ways(
            vcx,
            "discard-synthetic-stopped",
            Expected {
                title: "Discard this recording?",
                cancel_id: "discard-cancel",
                action_id: "discard-confirm",
                action: "Discard recording",
                lines: &[
                    ("discard-voice-samples", "Voice samples from this recording"),
                    ("discard-audio", "The audio"),
                    (
                        "discard-disclosure",
                        "The live transcript and any draft transcript",
                    ),
                    (
                        "discard-people",
                        "People you confirmed as participants, including ones added by name",
                    ),
                ],
                headings: &["What goes", "What stays"],
            },
            |vcx| {
                click(vcx, "discard-synthetic-stopped", Role::Button);
                vcx.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find("discard-cancel")), ("Button", "Cancel"));
                    assert_eq!(
                        tree.read(tree.find("discard-processing")),
                        ("Alert", "Its processing is canceled.")
                    );
                });
            },
        );
        use gpui::component::WindowExt as _;
        click(vcx, "discard-synthetic-stopped", Role::Button);
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        struct QuitResumed;
        impl gpui::Global for QuitResumed {}
        assert!(!cx.update(|cx| prepare_to_quit(|cx| cx.set_global(QuitResumed), cx)));
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(cx.update(|cx| cx.has_global::<QuitResumed>()));
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn r58_stopped_discard_explains_frozen_audio(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;

        let h = Harness::new(cx);
        let mut stopped = stopped_entry("synthetic-stopped", None);
        stopped["frozen_journal_folder"] = json!("/synthetic/journal/synthetic-stopped");
        h.event(cx, daemon_state(None, json!([stopped]), json!([])));
        let (_, vcx) = h.rooted(cx, broscribe_core::config::ReadingSize::Largest);
        click(vcx, "discard-synthetic-stopped", Role::Button);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("discard-frozen-audio")).1,
                "The old audio stays on disk in /synthetic/journal/synthetic-stopped."
            );
        });
        // Even the longest translated action fits the minimum panel width.
        vcx.simulate_resize(size(px(360.), px(440.)));
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.run_until_parked();
            let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
            assert_eq!(
                tree.read(tree.find("discard-confirm")),
                ("Button", i18n::t_in(locale, Key::ActivityDiscardConfirm))
            );
            let action = vcx.debug_bounds("discard-confirm").unwrap();
            assert!(
                action.left() >= px(0.) && action.right() <= px(360.),
                "{action:?}"
            );
        }
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn library_journal_actions_confirm_the_exact_session(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;
        use broscribe_ipc::recording_words::{JOURNAL_LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN};
        use gpui::component::WindowExt as _;

        let h = Harness::new(cx);
        let Event::State(mut state) = daemon_state(None, json!([]), json!([])) else {
            unreachable!()
        };
        let library_root = h
            .state
            .read_with(cx, |state, _| state.library().root().to_path_buf());
        let library_root = library_root.canonicalize().unwrap();
        state.library = library_root.to_string_lossy().into_owned();
        state.journal_issues = [
            ("s-legacy", JOURNAL_LIBRARY_UNKNOWN),
            ("s-foreign", JOURNAL_LIBRARY_MISMATCH),
        ]
        .map(|(session_id, code)| JournalIssue {
            session_id: session_id.into(),
            code: code.into(),
            corrupt: false,
        })
        .to_vec();
        let snapshot = Event::State(state);
        h.event(cx, snapshot.clone());
        let window = cx.add_window(|window, cx| {
            let panel = cx.new(|cx| {
                RecordingPanel::new(
                    h.daemon.clone(),
                    h.notifications.clone(),
                    h.state.clone(),
                    h.starter.clone(),
                    window,
                    cx,
                )
            });
            gpui::component::Root::new(panel, window, cx)
        });
        cx.run_until_parked();
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let legacy = tree.read(tree.find("journal-issue-s-legacy")).1;
            let foreign = tree.read(tree.find("journal-issue-s-foreign")).1;
            assert!(
                legacy.contains("before BroScribe tracked its library"),
                "{legacy}"
            );
            assert!(foreign.contains("belongs to another library"), "{foreign}");
        });
        vcx.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        vcx.run_until_parked();
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        let discard = tree
            .read(tree.find("legacy-journal-discard-s-legacy"))
            .1
            .to_owned();
        click(vcx, "legacy-journal-discard-s-legacy", Role::Button);
        let dialog = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            dialog.read(dialog.find("legacy-journal-confirm")).1,
            discard
        );
        assert!(h.agent.calls().is_empty());
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(h.agent.calls().is_empty());
        vcx.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        vcx.run_until_parked();

        // The same root after reconnection is a new library match.
        click(vcx, "legacy-journal-discard-s-legacy", Role::Button);
        h.daemon.update(vcx, |daemon, cx| daemon.lost(None, cx));
        vcx.run_until_parked();
        h.event(vcx, snapshot);
        click(vcx, "legacy-journal-confirm", Role::Button);
        assert!(h.agent.calls().is_empty(), "old confirmation expired");

        click(vcx, "legacy-journal-discard-s-legacy", Role::Button);
        click(vcx, "legacy-journal-confirm", Role::Button);
        assert!(matches!(&h.agent.calls()[..], [Call::RecordResolveJournal {
            session_id, library_root: target, confirmed: true, ..
        }] if session_id == "s-legacy" && target == &library_root));
        h.event(
            cx,
            daemon_state(None, json!([stopped_entry("s-legacy", None)]), json!([])),
        );
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let status = tree.find("status-resolvejournal-s-legacy-");
            assert_eq!(tree.read(status).1, "Recording journal discard requested.");
            assert!(
                tree.subtree(tree.find("stopped-s-legacy"))
                    .contains(&status)
            );
        });
    }

    #[gpui::test]
    fn r26_discard_waiting_and_active_recording_fit_in_details(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let h = Harness::new(cx);
        let session = "s-synthetic";
        let mut entry = stopped_entry(session, None);
        entry["state"] = json!({"phase": "discarding"});
        entry["title"] = json!("Synthetic observatory rehearsal");
        live_agent(&h, |_| Ok(json!({})));
        h.event(
            cx,
            daemon_state(Some("s-active"), json!([entry]), json!([])),
        );
        let (panel, visual) = h.rooted(cx, broscribe_core::config::ReadingSize::Largest);
        let lib = h
            .state
            .read_with(visual, |state, _| state.library().clone());
        lib.write(|tx| {
            cleanup::put_pending(
                tx,
                &PendingEntry {
                    target: Target::Session(session.into()),
                    title: None,
                    items: vec![PendingItem {
                        path: h._dir.path().join(session),
                        reason: Doubt::Waiting,
                    }],
                    advice: "Choose Try again to finish discarding this recording.".into(),
                    at: broscribe_core::schema::now(),
                    profile: None,
                    origin_profile: None,
                    dismissed_at: None,
                    identity: Default::default(),
                    capture_files: None,
                    delete_now: false,
                    untouched: false,
                    preview_only: false,
                },
            )
        })
        .unwrap();
        h.state
            .update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        panel.update(visual, |panel, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("stopped-state-s-synthetic")).1,
                "Discard waiting for retry"
            );
        });
        let active = visual.debug_bounds("recording-visor").unwrap();
        let details = visual.debug_bounds("recording-panel-page").unwrap();
        assert!(
            active.bottom() <= details.top(),
            "{active:?} is clipped by {details:?}"
        );
    }

    #[gpui::test]
    fn r14_discarded_recording_shows_the_cleanup_recovery(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        let h = Harness::new(cx);
        let session = "s-synthetic";
        let message = "job record .queue/j-synthetic/job.json could not be read, and whether it \
                       belongs to recording s-synthetic cannot be told; nothing was changed. Fix \
                       access to it, or move its folder aside whole with `broscribe queue prune \
                       --quarantine-invalid --yes`, and try again.";
        let mut entry = stopped_entry(session, None);
        entry["state"] = json!({"phase": "discarding", "inspection_error": message});
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        h.event(&mut visual, daemon_state(None, json!([entry]), json!([])));
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let (_, words) = tree.read(tree.find("stopped-state-s-synthetic"));
            assert!(words.contains(".queue/j-synthetic/job.json"), "{words}");
            assert!(
                words.contains("belongs to recording s-synthetic"),
                "{words}"
            );
            assert!(
                words.contains("broscribe queue prune --quarantine-invalid --yes"),
                "{words}"
            );
        });
    }

    #[gpui::test]
    fn a_discard_belongs_to_its_recording_and_never_blocks_the_next(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(
            cx,
            daemon_state(Some("s2"), json!([stopped_entry("s1", None)]), json!([])),
        );
        h.agent.answer(|call| match call {
            Call::RecordDiscard { session_id, .. } if session_id == "s1" => {
                Ok(json!({"status": "discarded", "session_id": "s1", "cleanup": "complete"}))
            }
            Call::RecordDiscard { session_id, .. } => Err(refusal(&format!(
                "{session_id} could not be discarded: disk busy (busy)"
            ))),
            _ => Ok(json!({})),
        });
        // Discarding the stopped s1 is in flight (nothing has run yet) …
        h.window
            .update(cx, |view, window, cx| {
                view.open_discard("s1".into(), cx);
                view.confirm_discard(window, cx);
            })
            .unwrap();
        let status = |h: &Harness, cx: &mut TestAppContext, session: &'static str| {
            h.window
                .update(cx, |v, _, _| {
                    v.session_status(Control::Discard, session).cloned()
                })
                .unwrap()
        };
        assert_eq!(status(&h, cx, "s1"), Some(ControlStatus::Pending));
        // … and the active s2 can still be discarded on its own.
        let target = h
            .window
            .update(cx, |view, _, cx| {
                view.open_discard("s2".into(), cx);
                view.discard_target().map(str::to_owned)
            })
            .unwrap();
        assert_eq!(target.as_deref(), Some("s2"));
        h.act(cx, |view, window, cx| view.confirm_discard(window, cx));
        assert!(matches!(
            status(&h, cx, "s1"),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs) == "Recording discarded. Nothing was saved."
        ));
        assert!(matches!(
            status(&h, cx, "s2"),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("disk busy")
        ));
        // A later success on s1 never clears s2's failure.
        assert!(matches!(
            h.status(cx, Control::Discard),
            Some(ControlStatus::Failed(_))
        ));
    }

    #[gpui::test]
    fn closing_the_panel_never_stops_capture(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn the_panel_title_wraps_inside_the_minimum_width_at_largest(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        let (width, height) = crate::ui_state::PANEL_MIN;
        visual.simulate_resize(size(px(width), px(height)));
        // This harness has no component Root to map Text size to the rem,
        // so set the Largest (200 %) rem directly.
        visual.update(|window, _| window.set_rem_size(px(32.)));
        crate::ui::kit::dialog_gate::draw(&mut visual);
        visual.update(|window, _| {
            let title = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == "recording-controls-title")
                })
                .expect("the panel title was laid out")
                .bounds();
            assert!(title.right() <= window.viewport_size().width, "{title:?}");
        });
    }

    #[gpui::test]
    fn narrow_recording_controls_keep_transcript_and_visor_in_view(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("synthetic"));
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        visual.simulate_resize(size(px(459.), px(712.)));
        set_largest_text(&mut visual);
        crate::ui::kit::dialog_gate::draw(&mut visual);
        let viewport = visual.debug_bounds("live-page-scroll").unwrap();
        let visor = visual.debug_bounds("recording-visor").unwrap();
        assert_inside(visor, viewport);
        assert!(
            visor.right() <= viewport.right() - gpui::component::scroll::Scrollbar::width(),
            "visor {visor:?} encroaches on the scrollbar in {viewport:?}"
        );
        reveal_short_panel(&h, &mut visual, "panel-title-row");
        assert_inside(visual.debug_bounds("panel-title-row").unwrap(), viewport);
        reveal_short_panel(&h, &mut visual, "live-transcript");
        let transcript = visual.debug_bounds("live-transcript").unwrap();
        assert_inside(transcript, viewport);
        assert_inside(
            visual.debug_bounds("live-transcript-status").unwrap(),
            transcript,
        );
    }

    fn set_largest_text(visual: &mut gpui::VisualTestContext) {
        // This harness mounts the panel without the theme's component Root.
        visual.update(|window, _| window.set_rem_size(Pixels::from(32.)));
    }

    fn assert_inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) {
        assert!(
            inner.left() >= outer.left()
                && inner.right() <= outer.right()
                && inner.top() >= outer.top()
                && inner.bottom() <= outer.bottom(),
            "{inner:?} extends past {outer:?}"
        );
    }

    fn reveal_short_panel(
        h: &Harness,
        visual: &mut gpui::VisualTestContext,
        selector: &'static str,
    ) {
        let section = visual.debug_bounds(selector).expect(selector);
        let viewport = visual.debug_bounds("live-page-scroll").unwrap();
        let offset = viewport.top() - section.top();
        h.act(visual, |panel, _, cx| {
            let scroll = &panel.live_scroll;
            scroll.set_offset(gpui::point(Pixels::ZERO, scroll.offset().y + offset));
            cx.notify();
        });
        crate::ui::kit::dialog_gate::draw(visual);
    }

    #[gpui::test]
    fn largest_default_recording_panel_keeps_note_bookmark_and_helper_readable(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::config::ReadingSize;
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(
            cx,
            recording_with("s1", |recording| recording.status = RecordingStatus::Paused),
        );
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        set_largest_text(&mut visual);
        // The default overlay on the 1440 × 900 capture display is 720 × 712.
        let (width, height) = panel_size(ReadingSize::Largest, Some(1440.));
        visual.simulate_resize(size(Pixels::from(width), Pixels::from(height)));
        crate::ui::kit::dialog_gate::draw(&mut visual);
        let viewport = visual.debug_bounds("live-page-scroll").unwrap();
        visual.simulate_event(gpui::ScrollEvent {
            position: gpui::point(viewport.left() + Pixels::from(2.), viewport.center().y),
            delta: gpui::ScrollDelta::Pixels(gpui::point(Pixels::ZERO, -viewport.size.height * 4.)),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        crate::ui::kit::dialog_gate::draw(&mut visual);
        let helper = visual.debug_bounds("live-explanation").unwrap();
        assert!(helper.size.height >= Pixels::from(64.), "{helper:?}");
        assert_inside(helper, viewport);
        let footer = visual.debug_bounds("panel-recording-footer").unwrap();
        assert_inside(footer, viewport);
        assert!(helper.bottom() <= footer.top());
        for id in ["panel-note-field", "panel-bookmark"] {
            let bounds = visual.debug_bounds(id).expect(id);
            assert_inside(bounds, footer);
            assert!(bounds.size.height >= Pixels::from(64.), "{id}: {bounds:?}");
        }
    }

    #[gpui::test]
    fn recording_visor_keeps_state_and_time_on_one_line(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(
            cx,
            recording_with("s1", |recording| recording.elapsed_s = 4516.),
        );
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        for reading_size in [ReadingSize::Standard, ReadingSize::Largest] {
            visual.update(|window, _| {
                window.set_rem_size(Pixels::from(16.) * reading_size.scale());
            });
            let (width, height) = panel_size(reading_size, Some(1440.));
            visual.simulate_resize(size(Pixels::from(width), Pixels::from(height)));
            crate::ui::kit::dialog_gate::draw(&mut visual);
            let state = visual.debug_bounds("visor-state").unwrap();
            let time = visual.debug_bounds("visor-elapsed").unwrap();
            let visor = visual.debug_bounds("recording-visor").unwrap();
            assert_eq!(
                state.top(),
                time.top(),
                "{reading_size:?}: {state:?}, {time:?}"
            );
            assert!(state.right() < time.left());
            assert_inside(time, visor);
        }
    }

    fn r11_tab_in_both_directions_reveals_each_roster_card(
        cx: &mut TestAppContext,
        reading_size: broscribe_core::config::ReadingSize,
    ) {
        use crate::ui::kit::dialog_gate::draw;

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(
            cx,
            recording_with("s1", |recording| {
                recording.observed_roster = (1..=24)
                    .map(|n| member(&format!("Attendee {n:02}"), None))
                    .collect();
            }),
        );
        h.event(
            cx,
            live_event(live_turn("system-16000", 3, "voice", json!({"voice": 2}))),
        );
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        visual.update(|window, _| {
            window.set_rem_size(Pixels::from(16.) * reading_size.scale());
        });
        let (width, height) = panel_size(reading_size, Some(1440.));
        visual.simulate_resize(size(Pixels::from(width), Pixels::from(height)));
        draw(&mut visual);
        for backwards in [false, true] {
            let mut visited = Vec::new();
            // Room for the whole cycle: the cards and every other stop
            // (since round 14 overflowing notices are one too).
            for _ in 0..80 {
                visual.update(|window, cx| {
                    if backwards {
                        window.focus_prev(cx);
                    } else {
                        window.focus_next(cx);
                    }
                });
                draw(&mut visual);
                let snapshot = visual.update(|window, _| {
                    gpui::base::test_support::snapshots(window)
                        .into_iter()
                        .find(|node| {
                            node.focused() == Some(true)
                                && node
                                    .path()
                                    .last()
                                    .is_some_and(|id| id.to_string().starts_with("dock-person-"))
                        })
                });
                if let Some(node) = snapshot {
                    let viewport = visual.debug_bounds("live-page-scroll").unwrap();
                    let (ix, (_, card)) = [
                        ("dock-person-0", "dock-person-card-0"),
                        ("dock-person-1", "dock-person-card-1"),
                        ("dock-person-2", "dock-person-card-2"),
                        ("dock-person-3", "dock-person-card-3"),
                        ("dock-person-4", "dock-person-card-4"),
                        ("dock-person-5", "dock-person-card-5"),
                        ("dock-person-6", "dock-person-card-6"),
                        ("dock-person-7", "dock-person-card-7"),
                        ("dock-person-8", "dock-person-card-8"),
                        ("dock-person-9", "dock-person-card-9"),
                        ("dock-person-10", "dock-person-card-10"),
                        ("dock-person-11", "dock-person-card-11"),
                        ("dock-person-12", "dock-person-card-12"),
                        ("dock-person-13", "dock-person-card-13"),
                        ("dock-person-14", "dock-person-card-14"),
                        ("dock-person-15", "dock-person-card-15"),
                        ("dock-person-16", "dock-person-card-16"),
                        ("dock-person-17", "dock-person-card-17"),
                        ("dock-person-18", "dock-person-card-18"),
                        ("dock-person-19", "dock-person-card-19"),
                        ("dock-person-20", "dock-person-card-20"),
                        ("dock-person-21", "dock-person-card-21"),
                        ("dock-person-22", "dock-person-card-22"),
                        ("dock-person-23", "dock-person-card-23"),
                    ]
                    .into_iter()
                    .enumerate()
                    .find(|(_, (button, _))| visual.debug_bounds(button) == Some(node.bounds()))
                    .unwrap();
                    let card = visual.debug_bounds(card).unwrap();
                    assert!(
                        card.top() >= viewport.top() && card.bottom() <= viewport.bottom(),
                        "{reading_size:?}, reverse {backwards}, card {ix}: {card:?}, viewport {viewport:?}"
                    );
                    if visited.contains(&ix) {
                        break;
                    }
                    visited.push(ix);
                }
            }
            assert_eq!(
                visited.len(),
                24,
                "{reading_size:?}, reverse {backwards}: {visited:?}"
            );
            assert!(
                visited.windows(2).all(|pair| if backwards {
                    pair[0] == 0 || pair[1] + 1 == pair[0]
                } else {
                    pair[0] == 23 || pair[1] == pair[0] + 1
                }),
                "{reading_size:?}, reverse {backwards}: {visited:?}"
            );
        }
    }

    #[gpui::test]
    fn r11_tab_in_both_directions_reveals_each_roster_card_at_standard(cx: &mut TestAppContext) {
        r11_tab_in_both_directions_reveals_each_roster_card(
            cx,
            broscribe_core::config::ReadingSize::Standard,
        );
    }

    #[gpui::test]
    fn r11_tab_in_both_directions_reveals_each_roster_card_at_largest(cx: &mut TestAppContext) {
        r11_tab_in_both_directions_reveals_each_roster_card(
            cx,
            broscribe_core::config::ReadingSize::Largest,
        );
    }

    #[gpui::test]
    fn integ15_details_tab_reveals_recording_controls(cx: &mut TestAppContext) {
        use crate::ui::kit;
        use broscribe_core::config::ReadingSize;

        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            let h = Harness::new(cx);
            live_agent(&h, |_| Ok(json!({})));
            h.event(cx, recording_with("s1", |_| {}));
            let (panel, visual) = h.rooted(cx, reading);
            panel.update(visual, |panel, cx| {
                panel.tab = RecordingPanelTab::Details;
                panel.exclusion_applied = Some(false);
                cx.notify();
            });
            kit::assert_tab_regions(
                visual,
                &format!("Recording Details at {reading:?}"),
                &["recording-panel-page", "panel-header-scroll"],
                &[
                    "Back to transcript",
                    "Add participant…",
                    "Hide this window from screen sharing",
                    "Pause",
                    "Stop and save",
                ],
            );
        }
    }

    /// Round 13: every other scroll area of the recording panel at both
    /// sizes: the live page with a long roster, the live transcript rows,
    /// the naming dock, the transcript notices (text only), the empty live
    /// transcript (text only), the idle list of stopped recordings with its
    /// attention box, and the compact panel, which scrolls as a whole.
    fn r13_recording_panel_scroll_areas_tab_reveal_their_controls(
        cx: &mut TestAppContext,
        reading: broscribe_core::config::ReadingSize,
    ) {
        use crate::ui::kit;

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        // Enough attendees to overflow the page; the r11 roster test
        // walks all 24.
        h.event(
            cx,
            recording_with("s1", |recording| {
                recording.observed_roster = (1..=8)
                    .map(|n| member(&format!("Attendee {n:02}"), None))
                    .collect();
            }),
        );
        h.event(
            cx,
            live_event(live_turn("system-16000", 3, "voice", json!({"voice": 2}))),
        );
        let (panel, visual) = h.rooted(cx, reading);
        let context = format!("Live page at {reading:?}");
        kit::assert_tab_region(visual, &context, "live-page-scroll", &[]);
        // The transcript card is one Tab stop; its rows move with arrows.
        kit::assert_owned_region(
            visual,
            &context,
            "live-transcript-rows",
            "Live transcript",
            &["end"],
            &["home"],
        );
        kit::assert_text_region(
            visual,
            &context,
            "panel-transcript-notices",
            "Transcript notices",
        );
        panel.update_in(visual, |view, window, cx| {
            act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx)
        });
        // The dock anchors the naming popover, whose panel holds the
        // controls; the dock itself holds none and does not scroll.
        kit::assert_tab_region(visual, &context, "live-naming", &["Cancel naming"]);

        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::RecordLive { session_id } => Ok(json!({
                "session_id": session_id,
                "identity": { "status": { "state": "ready" }, "epoch": 1 },
                "evidence": "ev1",
                "turns": []
            })),
            _ => Ok(json!({})),
        });
        h.event(cx, recording_with("s1", |_| {}));
        let (_, visual) = h.rooted(cx, reading);
        let context = format!("Empty live transcript at {reading:?}");
        kit::assert_text_region(
            visual,
            &context,
            "live-transcript-empty-scroll",
            "Live transcript status",
        );

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        let stopped = (1..=8)
            .map(|n| {
                let mut entry = stopped_entry(&format!("s{n}"), Some(&format!("Synthetic {n}")));
                entry["stop_reason"] = json!("disk_low");
                entry
            })
            .collect::<Vec<_>>();
        h.event(cx, daemon_state(None, json!(stopped), json!([])));
        let (_, visual) = h.rooted(cx, reading);
        let context = format!("Idle panel at {reading:?}");
        kit::assert_tab_regions(
            visual,
            &context,
            &["panel-idle-body", "panel-attention"],
            &[],
        );

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording_with("s1", |_| {}));
        let (panel, visual) = h.rooted(cx, reading);
        panel.update(visual, |view, cx| {
            view.compact = true;
            cx.notify();
        });
        visual.simulate_resize(size(Pixels::from(360.), Pixels::from(240.)));
        let context = format!("Compact panel at {reading:?}");
        kit::assert_tab_region(visual, &context, "recording-panel", &["Pause"]);
    }

    #[gpui::test]
    fn r13_recording_panel_scroll_areas_tab_reveal_their_controls_at_standard(
        cx: &mut TestAppContext,
    ) {
        r13_recording_panel_scroll_areas_tab_reveal_their_controls(
            cx,
            broscribe_core::config::ReadingSize::Standard,
        );
    }

    #[gpui::test]
    fn r13_recording_panel_scroll_areas_tab_reveal_their_controls_at_largest(
        cx: &mut TestAppContext,
    ) {
        r13_recording_panel_scroll_areas_tab_reveal_their_controls(
            cx,
            broscribe_core::config::ReadingSize::Largest,
        );
    }

    #[gpui::test]
    fn integ15_details_scrollbar_thumbs_reach_the_bottom(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;
        use broscribe_core::config::ReadingSize;

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording_with("s1", |_| {}));
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        h.window
            .update(&mut visual, |panel, window, cx| {
                panel.tab = RecordingPanelTab::Details;
                gpui::component::Theme::set_scrollbar_mode(
                    gpui::component::scroll::ScrollbarMode::Always,
                    cx,
                );
                window.set_rem_size(Pixels::from(16.) * ReadingSize::Largest.scale());
                cx.notify();
            })
            .unwrap();
        let (width, height) = panel_size(ReadingSize::Largest, Some(1440.));
        visual.simulate_resize(size(Pixels::from(width), Pixels::from(height)));
        draw(&mut visual);
        let handles = h
            .window
            .update(&mut visual, |panel, _, _| {
                [panel.header_scroll.clone(), panel.details_scroll.clone()]
            })
            .unwrap();
        for scroll in handles {
            let max = scroll.max_offset().y;
            assert!(
                max > Pixels::ZERO,
                "fixture did not overflow: {:?}",
                scroll.bounds()
            );
            visual.update(|window, _| {
                scroll.set_offset(gpui::point(Pixels::ZERO, -max));
                window.refresh();
            });
            draw(&mut visual);
            assert_eq!(scroll.offset().y, -scroll.max_offset().y);
            visual.update(|window, cx| {
                let viewport = scroll.bounds().scale(window.scale_factor());
                let thumb_color: gpui::Background = cx.theme().tokens.scrollbar_thumb.into();
                let tolerance = Pixels::from(4.).scale(window.scale_factor());
                assert!(
                    window.painted_quads().into_iter().any(|quad| {
                        quad.background == thumb_color
                            && quad.bounds.size.height > quad.bounds.size.width
                            && quad.bounds.right() >= viewport.right() - tolerance * 3.
                            && quad.bounds.top() >= viewport.top()
                            && (viewport.bottom() - quad.bounds.bottom()).0.abs() <= tolerance.0
                            && quad.content_mask.bounds.bottom() >= quad.bounds.bottom()
                    }),
                    "scrollbar thumb must reach the bottom of {viewport:?}"
                );
            });
        }
    }

    #[gpui::test]
    fn large_recording_roster_scrolls_to_the_last_attendee(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;
        use broscribe_core::config::ReadingSize;

        for reading_size in [ReadingSize::Standard, ReadingSize::Largest] {
            let h = Harness::new(cx);
            live_agent(&h, |_| Ok(json!({})));
            h.event(
                cx,
                recording_with("s1", |recording| {
                    recording.observed_roster = (1..=24)
                        .map(|n| broscribe_readers::RosterMember {
                            name: format!("Attendee {n:02}"),
                            email: None,
                            is_self: false,
                        })
                        .collect();
                }),
            );
            let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
            visual.update(|window, cx| {
                gpui::component::Theme::set_scrollbar_mode(
                    gpui::component::scroll::ScrollbarMode::Always,
                    cx,
                );
                window.set_rem_size(Pixels::from(16.) * reading_size.scale());
            });
            let (width, height) = panel_size(reading_size, Some(1440.));
            visual.simulate_resize(size(Pixels::from(width), Pixels::from(height)));
            draw(&mut visual);
            let footer = visual.debug_bounds("panel-recording-footer").unwrap();
            let viewport = visual.debug_bounds("live-page-scroll").unwrap();
            let last = "dock-person-card-23";
            assert!(visual.debug_bounds(last).unwrap().bottom() > viewport.bottom());

            let hit = gpui::point(
                viewport.left() + Pixels::from(2.),
                viewport.bottom() - Pixels::from(3.),
            );
            visual.simulate_event(gpui::ScrollEvent {
                position: hit,
                delta: gpui::ScrollDelta::Pixels(gpui::point(Pixels::ZERO, -Pixels::from(5000.))),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            draw(&mut visual);
            let card = visual.debug_bounds(last).unwrap();
            let scrolled_footer = visual.debug_bounds("panel-recording-footer").unwrap();
            assert!(
                card.bottom() <= scrolled_footer.top(),
                "{reading_size:?}: {card:?}, {scrolled_footer:?}"
            );
            assert_inside(card, viewport);
            match reading_size {
                ReadingSize::Standard => assert_eq!(scrolled_footer, footer),
                ReadingSize::Largest => assert_inside(scrolled_footer, viewport),
                _ => unreachable!(),
            }
            visual.update(|window, cx| {
                let viewport = viewport.scale(window.scale_factor());
                let thumb_color: gpui::Background = cx.theme().tokens.scrollbar_thumb.into();
                let (thumb, visible) = crate::ui::kit::painted_boxes(window, thumb_color)
                    .into_iter()
                    .find(|(bounds, _)| {
                        bounds.right() >= viewport.right() - Pixels::from(12.).scale(window.scale_factor())
                            && bounds.size.height > bounds.size.width
                    })
                    .expect("recording scrollbar thumb");
                let lower_edge_gap = viewport.bottom() - thumb.bottom();
                let tolerance = Pixels::from(4.).scale(window.scale_factor());
                assert!(
                    lower_edge_gap.0.abs() <= tolerance.0
                        && visible.bottom() >= thumb.bottom(),
                    "{reading_size:?}: thumb {thumb:?} clipped to {visible:?} must reach the bottom of {viewport:?}"
                );
            });
        }
    }

    #[gpui::test]
    fn recording_roster_places_each_person_and_keycap_within_the_dock(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(
            cx,
            recording_with("s1", |recording| {
                recording.status = RecordingStatus::Paused;
                recording.observed_roster = [
                    "Alexandrine Littlefoot",
                    "Iris Example",
                    "Mango Cedar",
                    "Rowan Plum",
                ]
                .map(|name| broscribe_readers::RosterMember {
                    name: name.into(),
                    email: None,
                    is_self: false,
                })
                .into();
            }),
        );
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        for reading_size in [ReadingSize::Standard, ReadingSize::Largest] {
            visual
                .update(|window, _| window.set_rem_size(Pixels::from(16.) * reading_size.scale()));
            // The overlay uses its default size on the 1440 × 900 capture display.
            let (width, height) = panel_size(reading_size, Some(1440.));
            visual.simulate_resize(size(Pixels::from(width), Pixels::from(height)));
            crate::ui::kit::dialog_gate::draw(&mut visual);
            if reading_size == ReadingSize::Largest {
                reveal_short_panel(&h, &mut visual, "speaking-dock");
            }
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let status = tree
                .nodes
                .iter()
                .find(|node| {
                    node.element_id
                        .as_deref()
                        .is_some_and(|id| id.starts_with("dock-actions-"))
                })
                .expect("recording roster exposes a status button");
            let status_id = status.element_id.as_deref().unwrap();
            let status = tree.assert_button_label(status_id, "not heard yet");
            let person = status.description.strip_prefix("Actions for ").unwrap();
            assert!(status.name.ends_with(person));
            let roster = visual.debug_bounds("dock-people").unwrap();
            let dock = visual.debug_bounds("speaking-dock").unwrap();
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                tree.all("dock-hint").is_empty(),
                "paused keycaps are visual only"
            );
            let first_person = tree
                .nodes
                .iter()
                .find(|node| {
                    node.role == "Button" && node.name.starts_with("Alexandrine Littlefoot")
                })
                .expect("paused person card");
            assert!(!first_person.name.contains("Key 1"));
            assert_inside(roster, dock);
            let mut cards = Vec::new();
            for (card, name, key) in [
                ("dock-person-card-0", "dock-person-0", "dock-person-key-0"),
                ("dock-person-card-1", "dock-person-1", "dock-person-key-1"),
                ("dock-person-card-2", "dock-person-2", "dock-person-key-2"),
                ("dock-person-card-3", "dock-person-3", "dock-person-key-3"),
            ] {
                let card = visual.debug_bounds(card).expect(card);
                let name = visual.debug_bounds(name).expect(name);
                let key = visual.debug_bounds(key).expect(key);
                assert_inside(card, roster);
                assert_inside(name, card);
                assert_inside(key, name);
                assert!(
                    key.left() - name.left() <= Pixels::from(16.) * reading_size.scale() / 2.,
                    "roster header is left-aligned: {key:?}, {name:?}"
                );
                assert!(cards.iter().all(|other| !card.intersects(other)));
                cards.push(card);
            }
            if reading_size == ReadingSize::Standard {
                assert_eq!(cards[0].top(), cards[2].top());
                assert!(cards[2].bottom() <= cards[3].top());
                crate::ui::kit::dialog_gate::click(&mut visual, status_id, Role::Button);
                let menu = visual.update(crate::ui::a11y_tree::draw_and_read);
                for (command, detail) in [
                    (
                        "Name the active line",
                        "Nothing is being said while paused.",
                    ),
                    (
                        "Confirm attendance",
                        "Confirming attendance doesn’t teach a voice.",
                    ),
                ] {
                    assert!(menu.nodes.iter().any(|node| {
                        node.role == "MenuItem"
                            && node.name == command
                            && node.description == detail
                    }));
                }
                // Stored menu items use the language at opening. Retire that menu
                // without acting on the person or losing the trigger's focus.
                visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
                visual.run_until_parked();
                let relabeled = visual.update(crate::ui::a11y_tree::draw_and_read);
                assert!(!relabeled.nodes.iter().any(|node| node.role == "MenuItem"));
                // Enter on the restored trigger opens the same person's menu.
                crate::ui::transient_editors::check::press(&mut visual, "enter");
                visual.run_until_parked();
                let menu = visual.update(crate::ui::a11y_tree::draw_and_read);
                assert!(
                    menu.nodes
                        .iter()
                        .any(|node| node.role == "Menu" && node.name.ends_with(person))
                );
                assert!(menu.nodes.iter().any(|node| node.role == "MenuItem"
                    && node.name == i18n::t_in(Locale::FrFr, Key::PanelDockNameActive)));
                visual.simulate_keystrokes("escape");
                visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
            } else {
                assert!(
                    cards
                        .windows(2)
                        .all(|pair| pair[0].bottom() <= pair[1].top())
                );
            }
        }
    }

    #[gpui::test]
    fn compact_panel_is_temporary_and_keeps_the_header_attention_and_transcript_state(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let mut h = Harness::new(cx);
        let data = h
            .state
            .read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut event = recording("synthetic");
        let Event::State(snapshot) = &mut event else {
            panic!("a state snapshot")
        };
        snapshot.recording.as_mut().unwrap().health.disk = Some(DiskHealth {
            level: DiskLevel::Low,
            free_bytes: 100_000_000,
            headroom_s: 45.,
        });
        h.event_on_open_library(cx, event);
        h.event(
            cx,
            Event::Notification(broscribe_ipc::NotificationRequest {
                notice: None,
                id: "final-m-000123".into(),
                title: "Final transcript ready".into(),
                body: "A synthetic meeting is ready.".into(),
                actions: Vec::new(),
                meeting_id: Some("m-000123".into()),
            }),
        );

        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        let a11y =
            |vcx: &mut gpui::VisualTestContext| vcx.update(crate::ui::a11y_tree::draw_and_read);
        vcx.simulate_resize(size(px(420.), px(712.)));
        draw(vcx);
        let before = a11y(vcx);
        before.find("live-transcript");
        before.find("panel-attention");
        let transcript = h
            .window
            .update(vcx, |panel, _, _| panel.transcript_view.clone())
            .unwrap();

        click(vcx, "recording-more-button", Role::Button);
        click(vcx, "panel-compact", Role::MenuItem);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        assert!(
            !broscribe_core::config::Config::load(&data)
                .unwrap()
                .panel
                .compact
        );
        let after = a11y(vcx);
        assert!(after.all("live-transcript").is_empty());
        assert!(after.all("panel-title-row").is_empty());
        after.find("panel-bookmark");
        after.find("panel-pause");
        after.find("recording-visor");
        after.assert_heading("panel-attention-heading", 2);
        assert_eq!(
            after.read(after.find("prompt-final-m-000123-open")),
            ("Button", "Open meeting A synthetic meeting is ready.")
        );
        h.window
            .update(vcx, |panel, window, _| {
                assert!(window.bounds().size.height < px(crate::ui_state::PANEL_MIN.1));
                assert_eq!(panel.transcript_view, transcript);
                assert!(panel.compact_focus.is_focused(window));
                assert!(panel.following_visible);
            })
            .unwrap();

        click(vcx, "panel-compact", Role::Button);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        a11y(vcx).find("live-transcript");
        h.window
            .update(vcx, |panel, window, _| {
                assert_eq!(window.bounds().size.height, px(712.));
                assert_eq!(panel.transcript_view, transcript);
                assert!(panel.more_focus.is_focused(window));
            })
            .unwrap();

        // A legacy persisted value cannot start a new window in compact mode.
        h.state.update(cx, |state, cx| {
            let (config, ()) = broscribe_core::config::Config::update(&data, |config| {
                config.panel.compact = true;
                Ok(())
            })
            .unwrap();
            state.set_config(config, cx);
        });
        h.act(cx, |_, window, _| window.remove_window());
        assert!(h.agent.calls().is_empty());
        h.reopen(cx);
        h.act(cx, |panel, _, _| assert!(!panel.compact_layout()));
    }

    // ---- the bar under client-side decorations (SHL-03) ----

    /// macOS, Windows and a server-decorated Linux window keep the native
    /// title bar; the panel adds nothing of its own.
    #[gpui::test]
    fn server_side_decorations_add_no_bar_to_the_panel(cx: &mut TestAppContext) {
        use crate::ui::chrome::testing::{chrome, title_heading};

        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        chrome(h.window.into(), cx).assert_none();
        assert_eq!(title_heading(h.window, cx), None);
    }

    /// Where the compositor leaves decorations to the app the panel draws
    /// its own first row: the title and Close, never minimise or maximise
    /// (design §4), and nothing in it takes focus when the panel opens.
    #[gpui::test]
    fn client_side_decorations_give_the_panel_its_title_and_close_only(cx: &mut TestAppContext) {
        use crate::ui::chrome::PANEL_CLOSE_LABEL;
        use crate::ui::chrome::testing::{chrome, report_client_decorations, title_heading};

        let server = Harness::new(cx);
        server.event(cx, recording("s1"));
        let focused_without = chrome(server.window.into(), cx).focused;

        report_client_decorations(cx);
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let shown = chrome(h.window.into(), cx);
        shown.assert_first();
        assert_eq!(shown.control_labels(), [PANEL_CLOSE_LABEL]);
        assert_eq!(PANEL_CLOSE_LABEL, "Close recording controls");
        assert_eq!(
            shown.focused, focused_without,
            "the bar changed what the panel focuses on open"
        );
        assert_eq!(
            title_heading(h.window, cx).as_deref(),
            Some(window_title_in(Locale::EnUs))
        );
    }

    #[gpui::test]
    fn closing_from_the_panels_own_bar_never_stops_capture(cx: &mut TestAppContext) {
        use crate::ui::chrome::PANEL_CLOSE_LABEL;
        use crate::ui::chrome::testing::{chrome, report_client_decorations};

        report_client_decorations(cx);
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let close = chrome(h.window.into(), cx)
            .control(PANEL_CLOSE_LABEL)
            .bounds;
        gpui::VisualTestContext::from_window(h.window.into(), cx)
            .simulate_click(close.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(!h.open_now(cx), "Close left the panel open");
        assert!(
            h.agent.calls().is_empty(),
            "closing sent {:?}",
            h.agent.calls()
        );
    }

    // ---- live speaker turns (plan D) ----

    fn live_turn(id: &str, revision: u64, status: &str, extra: Value) -> Value {
        let (track, from) = id.split_once('-').unwrap();
        let from: u64 = from.parse().unwrap();
        let mut turn = json!({
            "session_id": "s1",
            "turn_id": id,
            "revision": revision,
            "epoch": 1,
            "track": track,
            "from_sample": from,
            "to_sample": from + 32_000,
            "start_s": from as f64 / 16_000.0,
            "end_s": from as f64 / 16_000.0 + 2.0,
            "text": format!("synthetic words r{revision}"),
            "status": status,
            "evidence": "ev1"
        });
        turn.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        turn
    }

    fn suggested(revision: u64) -> Value {
        live_turn(
            "system-16000",
            revision,
            "suggested",
            json!({ "voice": 2, "suggestion": {
                "person": { "person_id": "p-ana", "name": "Synthetic Ana" },
                "source": "session" } }),
        )
    }

    fn named_me(revision: u64) -> Value {
        live_turn(
            "mic-0",
            revision,
            "named",
            json!({ "named": { "person_id": "p-me", "name": "Synthetic Me" } }),
        )
    }

    fn live_event(turn: Value) -> Event {
        Event::LiveTurn(Box::new(serde_json::from_value(turn).unwrap()))
    }

    /// Answers `record.live` with the two synthetic rows; anything else
    /// with `other`.
    fn live_agent(
        h: &Harness,
        mut other: impl FnMut(&Call) -> Result<Value, IpcError> + Send + 'static,
    ) {
        h.agent.answer(move |call| match call {
            Call::RecordLive { session_id } => Ok(json!({
                "session_id": session_id,
                "identity": { "status": { "state": "ready" }, "epoch": 1 },
                "evidence": "ev1",
                "turns": [suggested(2), named_me(1)]
            })),
            call => other(call),
        });
    }

    fn turns(h: &Harness, cx: &mut TestAppContext) -> Vec<LiveTurn> {
        h.daemon.read_with(cx, |d, _| d.panel.turns.clone())
    }

    /// An uncalibrated suggestion (the opt-in closest stored voice) says so
    /// on the row and in the row's accessible label; a thresholded one
    /// does not. Nothing is named or confirmed by showing it.
    #[gpui::test]
    fn an_uncalibrated_suggestion_says_so_visibly_and_accessibly(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        h.event(
            cx,
            live_event(live_turn(
                "mic-32000",
                1,
                "suggested",
                json!({ "voice": 1, "suggestion": {
                    "person": { "person_id": "p-me", "name": "Synthetic Me" },
                    "source": "library", "uncalibrated": true } }),
            )),
        );
        let rows = turns(&h, cx);
        let row = |id: &str| rows.iter().find(|t| t.turn_id == id).unwrap().clone();
        let (uncalibrated, calibrated) = (row("mic-32000"), row("system-16000"));
        assert!(uncalibrated.suggestion.as_ref().unwrap().uncalibrated);
        assert_eq!(uncalibrated.status, LiveTurnStatus::Suggested);
        h.window
            .update(cx, |view, window, cx| {
                for (turn, flagged) in [(&uncalibrated, true), (&calibrated, false)] {
                    let element = view.transcript_row_frame(
                        SharedString::from(format!("live-turn-{}", turn.turn_id)),
                        &TranscriptRow::plain(RowKey::Turn(turn.turn_id.clone())),
                        spoken_turn_line_in(Locale::EnUs, turn),
                        window,
                        cx,
                    );
                    let (id, role, label) =
                        crate::ui::a11y_name(&element).expect("an accessible row");
                    assert_eq!(id, format!("live-turn-{}", turn.turn_id));
                    assert_eq!(role, Role::ListItem);
                    assert_eq!(label, spoken_turn_line_in(Locale::EnUs, turn));
                    assert_eq!(
                        label.contains("closest voice · not reliable yet"),
                        flagged,
                        "{label}"
                    );
                }
            })
            .unwrap();
        assert!(
            h.agent
                .calls()
                .iter()
                .all(|c| !matches!(c, Call::RecordLiveAttribute(_)))
        );
    }

    /// The shared agent start's progress and failure reach assistive
    /// technology as their own messages: a Status while it runs, an Alert
    /// when it fails; nothing when idle.
    #[gpui::test]
    fn agent_start_states_are_announced_with_their_message(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let notice = |h: &Harness, cx: &mut TestAppContext| {
            h.window
                .update(cx, |view, _, cx| {
                    view.agent_start_notice(cx)
                        .map(|n| crate::ui::a11y_name(&n).expect("an accessible notice"))
                })
                .unwrap()
        };
        assert_eq!(
            notice(&h, cx),
            Some((
                "agent-start".into(),
                Role::Status,
                "Connecting to BroScribe Agent…".into()
            ))
        );
        h.starter
            .update(cx, |starter, cx| assert!(starter.start(cx)));
        let message = |h: &Harness, cx: &mut TestAppContext| {
            h.starter
                .read_with(cx, |s, _| s.status().message().unwrap())
        };
        assert_eq!(
            notice(&h, cx),
            Some(("agent-start".into(), Role::Status, message(&h, cx)))
        );
        // The harness's CLI does not exist: the start fails.
        cx.run_until_parked();
        assert!(h.starter.read_with(cx, |s, _| s.status().is_failure()));
        assert_eq!(
            notice(&h, cx),
            Some(("agent-start".into(), Role::Alert, message(&h, cx)))
        );
    }

    #[gpui::test]
    fn live_rows_follow_the_snapshot_and_newer_revisions(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        assert_eq!(h.agent.snapshots(), ["s1"]);
        let rows = turns(&h, cx);
        assert_eq!(
            rows.iter().map(|t| t.turn_id.as_str()).collect::<Vec<_>>(),
            ["mic-0", "system-16000"],
            "time order"
        );
        assert_eq!(
            spoken_turn_line_in(Locale::EnUs, &rows[0]),
            "0 seconds · Me · Named by you · Synthetic Me: synthetic words r1"
        );
        assert_eq!(
            turn_badge_in(Locale::EnUs, &rows[1]),
            "Suggested · Synthetic Ana"
        );
        assert_eq!(
            turn_qualifier_in(Locale::EnUs, &rows[1]).as_deref(),
            Some("Voice 2 · from this recording")
        );
        // A late, older revision is ignored; a newer one replaces the row.
        h.event(cx, live_event(suggested(1)));
        assert_eq!(turns(&h, cx)[1].revision, 2);
        h.event(
            cx,
            live_event(live_turn("system-16000", 3, "voice", json!({ "voice": 2 }))),
        );
        assert_eq!(turn_badge_in(Locale::EnUs, &turns(&h, cx)[1]), "Voice 2");
        // Unresolved rows say why; unavailable analysis says what is shown.
        let mixed: LiveTurn = serde_json::from_value(live_turn(
            "system-48000",
            1,
            "unresolved",
            json!({ "unresolved": "mixed" }),
        ))
        .unwrap();
        assert_eq!(turn_badge_in(Locale::EnUs, &mixed), "Unresolved");
        assert_eq!(
            turn_qualifier_in(Locale::EnUs, &mixed).as_deref(),
            Some("more than one voice")
        );
        assert!(
            identity_notice_in(
                Locale::EnUs,
                &LiveIdentityState {
                    status: LiveIdentityStatus::Unavailable {
                        reason: WorkerProblem::Exited
                    },
                    epoch: 1,
                }
            )
            .unwrap()
            .contains("Me / Others only")
        );
        // A lag asks for the authoritative rows again.
        h.event(cx, Event::Lagged { dropped: 4 });
        assert_eq!(h.agent.snapshots(), ["s1", "s1"]);
        assert_eq!(
            turns(&h, cx)[1].revision,
            2,
            "the snapshot is authoritative"
        );
        // Another session never shows these rows.
        h.event(cx, recording("s2"));
        assert!(turns(&h, cx).iter().all(|t| t.session_id != "s1"));
    }

    /// Two independent catalogs in which the same ID denotes different people.
    fn copied_person(h: &Harness, cx: &mut TestAppContext) -> (broscribe_core::Library, String) {
        let open = h.state.read_with(cx, |state, _| state.library().clone());
        let person = open.load_person(&h._s.jose).unwrap();
        let other = broscribe_core::Library::open(h._dir.path().join("other-library")).unwrap();
        other
            .write(|tx| {
                let mut other_person = person.clone();
                other_person.name = "Synthetic Other Person".into();
                tx.save_person(&other_person)?;
                broscribe_core::index::Index::rebuild(tx)?;
                Ok(())
            })
            .unwrap();
        assert_ne!(other.load_person(&person.id).unwrap().name, person.name);
        (other, person.name)
    }

    fn on_library(mut event: Event, library: &broscribe_core::Library) -> Event {
        let Event::State(state) = &mut event else {
            panic!("a state snapshot");
        };
        state.library = library.root().display().to_string();
        event
    }

    #[gpui::test]
    fn dock_click_and_digit_require_the_library_used_to_resolve_the_chip(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        let h = Harness::new(cx);
        let (other, open_name) = copied_person(&h, cx);
        live_agent(&h, |_| Ok(json!({})));
        let snapshot = recording_with("s1", |recording| {
            recording.observed_roster = vec![member("Synthetic Caller", Some("jp@example.com"))];
        });
        let foreign = on_library(snapshot.clone(), &other);
        h.event(cx, snapshot.clone());
        let (pick, keys) = h
            .window
            .update(cx, |view, window, cx| {
                let dock = view.dock_view(cx).unwrap();
                let chip = &dock.chips[0].person;
                assert_eq!(chip.name, open_name);
                assert_eq!(chip.person_id.as_deref(), Some(h._s.jose.as_str()));
                let turn = dock.target.as_ref().unwrap();
                let pick = dock_view::DockPick {
                    library_revision: view.library_link_revision(cx).unwrap(),
                    person: chip.identity(),
                    shown: ShownTurn::of(turn),
                    decision: dock::tap(chip, turn).unwrap(),
                };
                let keys = view.speaking_dock(false, false, window, cx).unwrap().keys;
                (pick, keys)
            })
            .unwrap();

        h.event(cx, foreign);
        h.act(cx, |view, window, cx| {
            let dock = view.dock_view(cx).unwrap();
            assert!(dock.chips.iter().all(|chip| chip.person.name != open_name));
            assert!(
                dock.chips
                    .iter()
                    .all(|chip| { chip.person.person_id.as_deref() != Some(h._s.jose.as_str()) })
            );
            view.dock_pick(pick.clone(), window, cx);
            view.open_dock_attendance(&view.attendance_target("s1", cx), window, cx);
            assert!(view.dock_attendance.is_none());
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(520.), px(900.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("dock-library")).1,
            i18n::t_in(Locale::EnUs, Key::PanelLibraryUnavailable)
        );
        click(vcx, "dock-someone-new", Role::Button);
        assert!(h.agent.calls().is_empty());

        h.event(vcx, snapshot);
        h.act(vcx, |view, window, cx| {
            view.dock_pick(pick, window, cx);
            let event = gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse("1").unwrap(),
                is_held: false,
                prefer_character_input: false,
            };
            assert!(view.dock_key(&keys, &event, window, cx));
        });
        assert!(
            h.agent.calls().is_empty(),
            "old clicks and shortcuts expired"
        );
        let focus = h
            .window
            .update(vcx, |view, _, _| view.transcript_focus.clone())
            .unwrap();
        vcx.update(|window, cx| focus.focus(window, cx));
        vcx.update(a11y_tree::draw_and_read);
        vcx.simulate_keystrokes("1");
        vcx.run_until_parked();
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordLiveAttribute(p)]
                if p.action == LiveAction::Name && p.person_ref.as_deref() == Some(h._s.jose.as_str())
        ));
    }

    #[gpui::test]
    fn live_naming_and_attendance_picks_expire_on_a_library_change(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        let h = Harness::new(cx);
        let (other, open_name) = copied_person(&h, cx);
        live_agent(&h, |call| match call {
            Call::RecordParticipant { person_ref, .. } => {
                Ok(json!({"status": "confirmed", "person_id": person_ref}))
            }
            _ => Ok(json!({})),
        });
        let snapshot = recording("s1");
        let foreign = on_library(snapshot.clone(), &other);
        for naming in [true, false] {
            h.event(cx, snapshot.clone());
            h.act(cx, |view, window, cx| {
                if naming {
                    act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx);
                } else {
                    view.open_dock_attendance(&view.attendance_target("s1", cx), window, cx);
                }
            });
            let old = h
                .window
                .update(cx, |view, _, _| {
                    if naming {
                        view.live_picker().unwrap().clone()
                    } else {
                        view.picker.as_ref().unwrap().0.clone()
                    }
                })
                .unwrap();
            h.act(cx, |_, window, cx| {
                old.update(cx, |picker, cx| picker.set_query(&open_name, window, cx));
            });
            assert_eq!(
                old.read_with(cx, |picker, _| picker
                    .candidates()
                    .next()
                    .unwrap()
                    .id
                    .clone()),
                h._s.jose
            );

            h.event(cx, foreign.clone());
            h.act(cx, |view, window, cx| {
                assert!(view.live_picker().is_none());
                assert!(view.dock_attendance.is_none());
                assert!(!view.roster_open);
                act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx);
                view.open_roster(
                    &view.attendance_target("s1", cx),
                    None,
                    &open_name,
                    window,
                    cx,
                );
                assert!(view.live_picker().is_none());
                assert!(!view.roster_open);
                old.update(cx, |picker, cx| picker.pick(0, cx));
            });
            cx.update_window(h.window.into(), |_, window, cx| {
                assert!(
                    a11y_tree::draw_and_read(window, cx)
                        .all("live-name-system-16000")
                        .is_empty()
                );
            })
            .unwrap();

            h.event(cx, snapshot.clone());
            h.act(cx, |view, window, cx| {
                if naming {
                    act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx);
                } else {
                    view.open_dock_attendance(&view.attendance_target("s1", cx), window, cx);
                }
                old.update(cx, |picker, cx| picker.pick(0, cx));
            });
            assert!(
                h.agent.calls().is_empty(),
                "an old picker cannot reuse a fresh match"
            );
            h.act(cx, |view, window, cx| {
                if naming {
                    view.cancel_live_naming(window, cx);
                } else {
                    let fresh = view.picker.as_ref().unwrap().0.clone();
                    assert_ne!(fresh, old);
                    fresh.update(cx, |picker, cx| picker.set_query(&open_name, window, cx));
                }
            });
        }
        let fresh = h
            .window
            .update(cx, |view, _, _| view.picker.as_ref().unwrap().0.clone())
            .unwrap();
        h.act(cx, |_, _, cx| {
            fresh.update(cx, |picker, cx| picker.pick(0, cx))
        });
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordParticipant { person_ref, action: ParticipantAction::Confirm, .. }]
                if person_ref == h._s.jose.as_str()
        ));

        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx);
            let fresh = view.live_picker().unwrap().clone();
            fresh.update(cx, |picker, cx| picker.set_query(&open_name, window, cx));
        });
        let fresh = h
            .window
            .update(cx, |view, _, _| view.live_picker().unwrap().clone())
            .unwrap();
        h.act(cx, |_, _, cx| {
            fresh.update(cx, |picker, cx| picker.pick(0, cx))
        });
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordLiveAttribute(p))
                if p.action == LiveAction::Name && p.person_ref.as_deref() == Some(h._s.jose.as_str())
        ));
    }

    #[gpui::test]
    fn attendance_removal_and_delayed_replacement_require_the_original_library_match(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        let (other, open_name) = copied_person(&h, cx);
        let snapshot = recording_with("s1", |recording| {
            recording.participants = vec![h._s.jose.to_string()];
        });
        let foreign = on_library(snapshot.clone(), &other);
        h.event(cx, snapshot.clone());
        let target = h
            .window
            .update(cx, |view, _, cx| {
                assert_eq!(view.confirmed[h._s.jose.as_str()].name, open_name);
                view.attendance_target("s1", cx)
            })
            .unwrap();
        h.event(cx, foreign.clone());
        h.act(cx, |view, window, cx| {
            assert!(view.confirmed.is_empty());
            view.submit_attendance(
                &target,
                (h._s.jose.to_string(), open_name.clone()),
                None,
                window,
                cx,
            );
            view.remove_participant(&target, h._s.jose.as_str(), window, cx);
        });
        h.event(cx, snapshot.clone());
        h.act(cx, |view, window, cx| {
            view.remove_participant(&target, h._s.jose.as_str(), window, cx);
        });
        assert!(
            h.agent.calls().is_empty(),
            "the displayed Remove action expired"
        );
        let replacement = h._s.ana.to_string();
        h.agent
            .answer(move |_| Ok(json!({"status": "confirmed", "person_id": replacement})));
        h.window
            .update(cx, |view, window, cx| {
                view.open_roster(
                    &view.attendance_target("s1", cx),
                    Some(h._s.jose.to_string()),
                    &open_name,
                    window,
                    cx,
                );
                view.confirm_participant(
                    &view.attendance_target("s1", cx),
                    PersonChoice::Existing(h._s.ana.clone()),
                    window,
                    cx,
                );
                h.daemon
                    .update(cx, |daemon, cx| daemon.received(foreign, cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordParticipant {
                action: ParticipantAction::Confirm,
                ..
            }]
        ));
        h.act(cx, |view, _, _| assert!(view.confirmed.is_empty()));
    }

    #[gpui::test]
    fn changing_libraries_cancels_the_remaining_dock_suggestions(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let (other, _) = copied_person(&h, cx);
        live_agent(&h, |call| match call {
            Call::RecordLiveAttribute(p) => Ok(json!({
                "decision": 1,
                "turn": live_turn(&p.turn_id, p.revision + 1, "named", json!({
                    "voice": 2, "named": { "person_id": "p-ana", "name": "Synthetic Ana" }
                })),
            })),
            _ => Ok(json!({})),
        });
        let snapshot = recording("s1");
        h.event(cx, snapshot.clone());
        let mut second = live_turn("system-48000", 2, "suggested", json!({ "voice": 2 }));
        second["suggestion"] = suggested(2)["suggestion"].clone();
        h.event(cx, live_event(second));
        let batch: VecDeque<_> = turns(&h, cx)
            .iter()
            .filter(|turn| turn.status == LiveTurnStatus::Suggested)
            .map(|turn| (ShownTurn::of(turn), "p-ana".to_owned()))
            .collect();
        assert_eq!(batch.len(), 2);
        let revision = h
            .window
            .update(cx, |view, window, cx| {
                let revision = view.library_link_revision(cx);
                view.accept_live_batch(batch.clone(), revision, window, cx);
                h.daemon.update(cx, |daemon, cx| {
                    daemon.received(on_library(snapshot.clone(), &other), cx)
                });
                revision
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordLiveAttribute(p)] if p.turn_id == "system-16000")
        );
        h.event(cx, snapshot);
        h.act(cx, |view, window, cx| {
            view.accept_live_batch(batch, revision, window, cx)
        });
        assert_eq!(h.agent.calls().len(), 1, "the old menu expired");
    }

    /// The "Speaking now" dock: the people of the call (meeting app,
    /// calendar, live names) as chips; 1–4 confirm or name the turn being
    /// spoken; *Who's this?* retargets it until *Back to speaking now*; a
    /// turn from the microphone is never named.
    #[gpui::test]
    fn the_speaking_now_dock_names_the_turn_being_spoken(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;
        let h = Harness::new(cx);
        live_agent(&h, |call| match call {
            Call::RecordLiveAttribute(p) => {
                let (id, name) = match p.person_ref.as_deref() {
                    Some("p-ana") => ("p-ana", "Synthetic Ana"),
                    _ => ("p-noor", "Noor Example"),
                };
                Ok(json!({
                    "decision": 1,
                    "turn": live_turn(&p.turn_id, p.revision + 1, "named", json!({
                        "voice": 2, "named": { "person_id": id, "name": name } })),
                }))
            }
            _ => Ok(json!({})),
        });
        let member = |name: &str, email: Option<&str>| broscribe_readers::RosterMember {
            name: name.into(),
            email: email.map(Into::into),
            is_self: false,
        };
        h.event(
            cx,
            recording_with("s1", |r| {
                r.observed_roster = vec![
                    member("Synthetic Ana", None),
                    member("Noor Example", Some("noor@example.test")),
                ];
                // The same Noor from the calendar is one chip; Ben is expected.
                r.expected_roster = vec![
                    member("Noor Example", Some("noor@example.test")),
                    member("Ben Example", Some("ben@example.test")),
                ];
            }),
        );
        let dock = |h: &Harness, cx: &mut TestAppContext| {
            h.window
                .update(cx, |view, _, cx| {
                    let view = view.dock_view(cx).unwrap();
                    (
                        view.target.as_ref().map(|t| t.turn_id.clone()),
                        view.retargeted,
                        view.chips
                            .iter()
                            .map(|c| (c.person.name.clone(), c.state.words_in(Locale::EnUs)))
                            .collect::<Vec<_>>(),
                    )
                })
                .unwrap()
        };
        let (target, retargeted, chips) = dock(&h, cx);
        assert_eq!(target.as_deref(), Some("system-16000"));
        assert!(!retargeted);
        assert_eq!(
            chips,
            [
                ("Synthetic Ana".to_owned(), "tap to accept".to_owned()),
                ("Noor Example".to_owned(), "not heard yet".to_owned()),
                ("Ben Example".to_owned(), "not heard yet".to_owned()),
            ]
        );
        let mut vcx = VisualTestContext::from_window(h.window.into(), cx);
        assert!(
            vcx.debug_bounds("speaking-dock").is_some(),
            "the dock is shown"
        );
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("dock-hint")).1,
                "1–3 name the line being spoken"
            );
        });
        let focus = h
            .window
            .update(&mut vcx, |view, _, _| view.transcript_focus.clone())
            .unwrap();
        vcx.update(|window, cx| focus.focus(window, cx));
        // 1: Ana's chip confirms the suggestion on the turn being spoken.
        vcx.simulate_keystrokes("1");
        vcx.run_until_parked();
        let calls = h.agent.calls();
        let [Call::RecordLiveAttribute(confirm)] = &calls[..] else {
            panic!("{calls:?}");
        };
        assert_eq!(
            (
                confirm.action,
                confirm.turn_id.as_str(),
                confirm.person_ref.as_deref()
            ),
            (LiveAction::Confirm, "system-16000", Some("p-ana"))
        );
        // 2: Noor (not registered) is named by name, never by an e-mail the
        // agent doesn't know; never a reject.
        vcx.simulate_keystrokes("2");
        vcx.run_until_parked();
        assert!(matches!(
            &h.agent.calls()[1],
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Name
                && p.person_ref.as_deref() == Some("Noor Example")
                && p.revision == 3
        ));
        // 5 is no person's key.
        vcx.simulate_keystrokes("5");
        vcx.run_until_parked();
        assert_eq!(h.agent.calls().len(), 2);
        let (_, _, chips) = dock(&h, cx);
        assert_eq!(chips[1].1, "named · 1 turn");

        let assert_name_block = |vcx: &mut VisualTestContext, reason: &str| {
            let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
            let actions = tree
                .nodes
                .iter()
                .find(|node| node.description == "Actions for Noor Example")
                .unwrap()
                .element_id
                .clone()
                .unwrap();
            crate::ui::kit::dialog_gate::click(vcx, &actions, Role::Button);
            let menu = vcx.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                menu.nodes
                    .iter()
                    .any(|node| node.name == "Name the active line" && node.description == reason)
            );
            vcx.simulate_keystrokes("escape");
        };
        assert_name_block(&mut vcx, "The current turn already has this name.");

        // Who's this? on an older turn retargets the dock until Back.
        h.event(
            cx,
            live_event(live_turn("system-8000", 1, "voice", json!({ "voice": 3 }))),
        );
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "system-8000", LiveAction::Name, window, cx)
        });
        let (target, retargeted, _) = dock(&h, cx);
        assert_eq!((target.as_deref(), retargeted), (Some("system-8000"), true));
        h.act(cx, |view, window, cx| view.dock_back(window, cx));
        let (target, retargeted, _) = dock(&h, cx);
        assert_eq!(
            (target.as_deref(), retargeted),
            (Some("system-16000"), false)
        );
        assert!(
            h.window
                .update(cx, |view, _, _| view.live_naming.is_none())
                .unwrap()
        );
        // With its picker open, a chip names that older turn and closes it;
        // a click from an earlier recording names nothing.
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "system-8000", LiveAction::Name, window, cx)
        });
        h.act(cx, |view, window, cx| {
            let mut shown = ShownTurn::of(view.model(cx).turn("system-8000").unwrap());
            shown.session_id = "s0".into();
            view.dock_pick(
                dock_view::DockPick {
                    library_revision: view.library_link_revision(cx).unwrap(),
                    person: "ben@example.test/".into(),
                    shown,
                    decision: (LiveAction::Name, "Ben Example".into()),
                },
                window,
                cx,
            )
        });
        assert_eq!(h.agent.calls().len(), 2);
        h.act(cx, |view, window, cx| {
            let shown = ShownTurn::of(view.model(cx).turn("system-8000").unwrap());
            view.dock_pick(
                dock_view::DockPick {
                    library_revision: view.library_link_revision(cx).unwrap(),
                    person: "ben@example.test/".into(),
                    shown,
                    decision: (LiveAction::Name, "Ben Example".into()),
                },
                window,
                cx,
            )
        });
        assert!(matches!(
            &h.agent.calls()[2],
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Name
                && p.turn_id == "system-8000"
                && p.person_ref.as_deref() == Some("Ben Example")
        ));
        let (target, retargeted, _) = dock(&h, cx);
        assert_eq!(
            (target.as_deref(), retargeted),
            (Some("system-16000"), false)
        );
        assert!(
            h.window
                .update(cx, |view, _, _| view.live_naming.is_none())
                .unwrap()
        );

        // Your microphone speaking: nothing to name.
        h.event(
            cx,
            live_event(live_turn("mic-64000", 1, "preview", json!({}))),
        );
        let mut vcx = VisualTestContext::from_window(h.window.into(), cx);
        vcx.update(|window, cx| focus.focus(window, cx));
        assert_name_block(
            &mut vcx,
            "This turn is from your microphone, so it’s you. Nothing to name.",
        );
        vcx.update(|window, cx| focus.focus(window, cx));
        vcx.simulate_keystrokes("3");
        vcx.run_until_parked();
        assert_eq!(h.agent.calls().len(), 3, "{:?}", h.agent.calls());
        h.event(
            &mut vcx,
            recording_with("s1", |recording| {
                recording.participants = vec![h._s.ana.to_string()];
            }),
        );
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        let actions = tree
            .nodes
            .iter()
            .find(|node| node.description == "Actions for Ana Silva")
            .unwrap()
            .element_id
            .as_deref()
            .unwrap();
        crate::ui::kit::dialog_gate::click(&mut vcx, actions, Role::Button);
        let menu = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert!(menu.nodes.iter().any(|node| {
            node.name == "Remove attendance"
                && node.description
                    == "Removes attendance for this recording. Names on transcript lines stay."
        }));
    }

    /// A chip pressed on one turn and released after another started names
    /// nobody; a whole click on the new turn names that turn.
    #[gpui::test]
    fn a_dock_press_names_only_the_turn_it_started_on(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;
        let h = Harness::new(cx);
        live_agent(&h, |_| Err(refusal("not answered in this test (internal)")));
        h.event(
            cx,
            recording_with("s1", |r| {
                r.observed_roster = vec![broscribe_readers::RosterMember {
                    name: "Iris Example".into(),
                    email: None,
                    is_self: false,
                }];
            }),
        );
        let mut vcx = VisualTestContext::from_window(h.window.into(), cx);
        let chip = vcx
            .debug_bounds("dock-person-0")
            .expect("the first chip is shown");
        vcx.simulate_mouse_down(chip.center(), gpui::MouseButton::Left, Default::default());
        h.event(
            &mut vcx,
            live_event(live_turn("system-48000", 1, "voice", json!({ "voice": 4 }))),
        );
        vcx.run_until_parked();
        vcx.simulate_mouse_up(chip.center(), gpui::MouseButton::Left, Default::default());
        vcx.run_until_parked();
        assert!(h.agent.calls().is_empty(), "{:?}", h.agent.calls());
        let chip = vcx.debug_bounds("dock-person-0").unwrap();
        vcx.simulate_click(chip.center(), Default::default());
        vcx.run_until_parked();
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordLiveAttribute(p)] if p.turn_id == "system-48000"
                && p.person_ref.as_deref() == Some("Iris Example")
        ));
    }

    #[gpui::test]
    fn a_dock_press_cannot_confirm_a_revised_turn(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;

        let h = Harness::new(cx);
        live_agent(&h, |_| Err(refusal("not answered in this test (internal)")));
        h.event(
            cx,
            recording_with("s1", |recording| {
                recording.observed_roster = vec![broscribe_readers::RosterMember {
                    name: "Synthetic Ana".into(),
                    email: None,
                    is_self: false,
                }];
            }),
        );
        h.event(cx, live_event(suggested(3)));
        let vcx = &mut VisualTestContext::from_window(h.window.into(), cx);
        let chip = vcx.debug_bounds("dock-person-0").unwrap().center();
        vcx.simulate_mouse_down(chip, gpui::MouseButton::Left, Default::default());
        h.event(
            vcx,
            live_event(live_turn(
                "system-16000",
                4,
                "voice",
                json!({ "voice": 2, "evidence": "ev2" }),
            )),
        );
        vcx.simulate_mouse_up(chip, gpui::MouseButton::Left, Default::default());
        vcx.run_until_parked();
        assert!(h.agent.calls().is_empty(), "{:?}", h.agent.calls());

        // An explicit activation of the old handler is also refused.
        h.act(vcx, |view, window, cx| {
            let displayed = serde_json::from_value(suggested(3)).unwrap();
            let shown = ShownTurn::of(&displayed);
            view.dock_pick(
                dock_view::DockPick {
                    library_revision: view.library_link_revision(cx).unwrap(),
                    person: "p-ana".into(),
                    shown,
                    decision: (LiveAction::Confirm, "p-ana".into()),
                },
                window,
                cx,
            );
            assert!(matches!(
                view.live_status("s1", "system-16000"),
                Some(ControlStatus::Failed(_))
            ));
        });
        assert!(h.agent.calls().is_empty());

        h.event(vcx, live_event(suggested(5)));
        let chip = vcx.debug_bounds("dock-person-0").unwrap().center();
        vcx.simulate_click(chip, Default::default());
        vcx.run_until_parked();
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordLiveAttribute(p)] if p.action == LiveAction::Confirm && p.revision == 5
        ));
    }

    #[gpui::test]
    fn live_shortcuts_cannot_act_on_a_revision_they_did_not_display(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        live_agent(&h, |_| Err(refusal("not answered in this test (internal)")));
        h.event(cx, recording("s1"));
        h.event(cx, live_event(suggested(3)));
        let (old_revision, old_dock) = h
            .window
            .update(cx, |view, window, cx| {
                let revision = (
                    view.model(cx).rows_revision(),
                    view.library_link_revision(cx),
                );
                let shortcuts = view.speaking_dock(false, false, window, cx).unwrap().keys;
                (revision, shortcuts)
            })
            .unwrap();
        h.event(cx, live_event(suggested(4)));
        h.act(cx, |view, window, cx| {
            view.transcript_focus.focus(window, cx);
            for name in ["1", "enter"] {
                let event = gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse(name).unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                };
                view.transcript_key_down(old_revision, &old_dock, &event, window, cx);
            }
        });
        assert!(h.agent.calls().is_empty());

        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_keystrokes("end enter");
        vcx.run_until_parked();
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordLiveAttribute(p)] if p.action == LiveAction::Confirm && p.revision == 4
        ));
    }

    #[gpui::test]
    fn live_row_actions_expire_even_when_the_same_turn_returns_after_a_library_switch(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        let (other, _) = copied_person(&h, cx);
        live_agent(&h, |_| Err(refusal("synthetic refusal (internal)")));
        h.event(cx, recording("s1"));
        h.event(cx, live_event(suggested(3)));
        let (shown, revision) = h
            .window
            .update(cx, |view, _, cx| {
                (
                    ShownTurn::of(view.model(cx).turn("system-16000").unwrap()),
                    view.library_link_revision(cx),
                )
            })
            .unwrap();

        h.event(cx, on_library(recording("s1"), &other));
        h.event(cx, recording("s1"));
        h.event(cx, live_event(suggested(3)));
        h.act(cx, |view, window, cx| {
            assert_eq!(
                ShownTurn::of(view.model(cx).turn(&shown.turn_id).unwrap()),
                shown
            );
            for action in [LiveAction::Name, LiveAction::Confirm, LiveAction::Clear] {
                view.run_shown_live_action(&shown, revision, action, window, cx);
            }
            assert!(view.live_naming.is_none());
        });
        assert!(h.agent.calls().is_empty());
        h.act(cx, |view, window, cx| {
            view.run_shown_live_action(
                &shown,
                view.library_link_revision(cx),
                LiveAction::Confirm,
                window,
                cx,
            );
        });
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordLiveAttribute(p)]
            if p.session_id == "s1" && p.revision == 3 && p.person_ref.as_deref() == Some("p-ana"))
        );
    }

    #[gpui::test]
    fn a_transcript_button_press_does_not_carry_to_a_revised_line(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;

        let h = Harness::new(cx);
        live_agent(&h, |_| Err(refusal("not answered in this test (internal)")));
        h.event(cx, recording("s1"));
        h.event(cx, live_event(suggested(3)));
        let vcx = &mut VisualTestContext::from_window(h.window.into(), cx);
        crate::ui::kit::dialog_gate::draw(vcx);
        let accept = vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node
                            .path()
                            .last()
                            .is_some_and(|id| id.to_string() == "live-confirm-system-16000")
                })
                .unwrap()
                .bounds()
                .center()
        });
        vcx.simulate_mouse_down(accept, gpui::MouseButton::Left, Default::default());
        h.event(vcx, live_event(suggested(4)));
        crate::ui::kit::dialog_gate::draw(vcx);
        vcx.simulate_mouse_up(accept, gpui::MouseButton::Left, Default::default());
        vcx.run_until_parked();
        assert!(h.agent.calls().is_empty());
        crate::ui::kit::dialog_gate::click(vcx, "live-confirm-system-16000", Role::Button);
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordLiveAttribute(p)] if p.action == LiveAction::Confirm && p.revision == 4
        ));
    }

    #[gpui::test]
    fn add_someone_opens_attendance_even_before_the_first_live_line(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(460.), px(900.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        let add = tree.assert_button_label("dock-someone-new", "Add someone…");
        assert_eq!(add.description, "Add someone to this call");
        click(vcx, "dock-someone-new", Role::Button);
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("dock-add-heading")).1,
            "Add someone to this call"
        );
        assert!(tree.all("live-naming-dock").is_empty());
        vcx.simulate_keystrokes("escape");
        h.window
            .update(vcx, |panel, window, _| {
                assert!(panel.dock_attendance.is_none());
                assert!(panel.dock_add_focus.is_focused(window));
            })
            .unwrap();
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn accepting_suggestions_uses_each_displayed_turn_and_stops_at_a_changed_line(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        live_agent(&h, |call| match call {
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Confirm => Ok(json!({
                "decision": 1,
                "turn": live_turn(&p.turn_id, p.revision + 1, "named", json!({
                    "voice": 2,
                    "named": { "person_id": "p-ana", "name": "Synthetic Ana" }
                })),
            })),
            _ => Err(refusal("synthetic refusal (internal)")),
        });
        h.event(cx, recording("s1"));
        for (id, sample) in [("system-48000", 48000), ("system-96000", 96000)] {
            let mut turn = suggested(2);
            turn["turn_id"] = json!(id);
            turn["from_sample"] = json!(sample);
            turn["to_sample"] = json!(sample + 32000);
            turn["start_s"] = json!(sample as f64 / 16000.);
            turn["end_s"] = json!(sample as f64 / 16000. + 2.);
            h.event(cx, live_event(turn));
        }
        let batch = turns(&h, cx)
            .iter()
            .filter(|turn| turn.status == LiveTurnStatus::Suggested)
            .map(|turn| (ShownTurn::of(turn), "p-ana".to_owned()))
            .collect();
        h.event(
            cx,
            live_event(live_turn("system-96000", 3, "voice", json!({"voice": 2}))),
        );
        h.act(cx, |panel, window, cx| {
            panel.accept_live_batch(batch, panel.library_link_revision(cx), window, cx)
        });
        let calls = h.agent.calls();
        let [
            Call::RecordLiveAttribute(first),
            Call::RecordLiveAttribute(second),
        ] = &calls[..]
        else {
            panic!("expected two fenced decisions, got {calls:?}");
        };
        assert_eq!(
            (first.turn_id.as_str(), first.revision),
            ("system-16000", 2)
        );
        assert_eq!(
            (second.turn_id.as_str(), second.revision),
            ("system-48000", 2)
        );
        assert!(matches!(
            h.status(cx, Control::Live),
            Some(ControlStatus::Failed(words)) if words.text_in(Locale::EnUs).contains("A suggested line changed")
        ));
    }

    #[gpui::test]
    fn live_decisions_name_only_the_row_as_shown(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        live_agent(&h, |call| match call {
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Confirm => Ok(json!({
                "decision": 1,
                "turn": live_turn("system-16000", 3, "named", json!({
                    "voice": 2,
                    "named": { "person_id": "p-ana", "name": "Synthetic Ana" } })),
            })),
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Clear => Ok(json!({
                "decision": 2,
                "turn": live_turn("mic-0", 2, "preview", json!({})),
            })),
            _ => Err(refusal("the row changed (stale_revision)")),
        });
        h.event(cx, recording("s1"));

        // Confirm sends the suggestion for exactly the row as shown.
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "system-16000", LiveAction::Confirm, window, cx)
        });
        let calls = h.agent.calls();
        let [Call::RecordLiveAttribute(confirm)] = &calls[..] else {
            panic!("{calls:?}");
        };
        assert_eq!(
            (
                confirm.session_id.as_str(),
                confirm.turn_id.as_str(),
                confirm.revision,
                confirm.epoch,
                confirm.evidence.as_str(),
                confirm.person_ref.as_deref()
            ),
            ("s1", "system-16000", 2, 1, "ev1", Some("p-ana"))
        );
        assert!(matches!(
            h.status(cx, Control::Live),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs) == "Confirmed Synthetic Ana for this line. Agreeing names can teach BroScribe their voice after the meeting."
        ));
        assert_eq!(turns(&h, cx)[1].status, LiveTurnStatus::Named);
        // Clear works only on a named row and sends no person.
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "mic-0", LiveAction::Clear, window, cx)
        });
        assert!(matches!(
            &h.agent.calls()[1],
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Clear && p.person_ref.is_none() && p.revision == 1
        ));
        assert_eq!(turns(&h, cx)[0].status, LiveTurnStatus::Preview);
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "mic-0", LiveAction::Clear, window, cx)
        });
        assert_eq!(h.agent.calls().len(), 2, "nothing to clear");

        // A picker on a row that changes closes without naming anyone.
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx)
        });
        h.event(
            cx,
            live_event(live_turn("system-16000", 4, "voice", json!({ "voice": 2 }))),
        );
        assert!(
            h.window
                .update(cx, |v, _, _| v.live_picker().is_none())
                .unwrap()
        );
        assert!(matches!(
            h.status(cx, Control::Live),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("changed while you were choosing")
        ));
        assert_eq!(h.agent.calls().len(), 2);

        // A typed new name goes with the revision the picker opened on; a
        // refusal refreshes the rows and saves nothing.
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "system-16000", LiveAction::Name, window, cx)
        });
        let picker = h
            .window
            .update(cx, |v, _, _| v.live_picker().cloned())
            .unwrap()
            .unwrap();
        h.act(cx, |_, window, cx| {
            picker.update(cx, |p, cx| p.set_query("Synthetic Newcomer", window, cx))
        });
        let snapshots = h.agent.snapshots().len();
        h.act(cx, |_, _, cx| picker.update(cx, |p, cx| p.use_typed(cx)));
        assert!(matches!(
            &h.agent.calls()[2],
            Call::RecordLiveAttribute(p) if p.action == LiveAction::Name
                && p.person_ref.as_deref() == Some("Synthetic Newcomer")
                && p.revision == 4
        ));
        assert!(matches!(
            h.status(cx, Control::Live),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("nothing was changed")
        ));
        assert_eq!(h.agent.snapshots().len(), snapshots + 1);
    }

    #[gpui::test]
    fn failed_live_name_undo_can_retry_only_the_same_revision(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};

        let named = |revision, id, name| {
            live_turn(
                "system-16000",
                revision,
                "named",
                json!({ "voice": 2, "named": { "person_id": id, "name": name } }),
            )
        };
        for changed in [false, true] {
            let h = Harness::new(cx);
            let mut refused = false;
            live_agent(&h, move |call| match call {
                Call::RecordLiveAttribute(p) if p.person_ref.as_deref() == Some("p-ben") => {
                    Ok(json!({ "decision": 1, "turn": named(4, "p-ben", "Synthetic Ben") }))
                }
                Call::RecordLiveAttribute(p) if p.person_ref.as_deref() == Some("p-ana") => {
                    if !std::mem::replace(&mut refused, true) {
                        Err(refusal("temporarily unable to save (internal)"))
                    } else {
                        Ok(json!({ "decision": 2, "turn": named(5, "p-ana", "Synthetic Ana") }))
                    }
                }
                _ => panic!("unexpected call {call:?}"),
            });
            h.event(cx, recording("s1"));
            h.event(cx, live_event(named(3, "p-ana", "Synthetic Ana")));
            h.act(cx, |view, window, cx| {
                let shown = ShownTurn::of(view.model(cx).turn("system-16000").unwrap());
                view.live_decision(shown, LiveAction::Name, Some("p-ben".into()), window, cx);
            });

            let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
            visual.simulate_resize(gpui::size(gpui::px(520.), gpui::px(900.)));
            draw(&mut visual);
            let row = visual.debug_bounds("live-turn-system-16000").unwrap();
            // Enter the row first so its hover actions are already laid out.
            visual.simulate_mouse_move(row.center(), None, gpui::Modifiers::none());
            click(&mut visual, "live-naming-undo", Role::Button);
            assert_eq!(h.agent.calls().len(), 2, "the Undo reached the agent");
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.nodes[tree.find("status-live-s1-system-16000")].role,
                    "Alert"
                );
                let undo = tree.assert_button_label("live-naming-undo", "Retry undo");
                assert_eq!(undo.description, "Undo this line's name");
            });
            assert_eq!(
                turn_badge_in(Locale::EnUs, &turns(&h, cx)[1]),
                "Named by you · Synthetic Ben"
            );

            let expected_undos = if changed {
                h.event(cx, live_event(named(5, "p-ben", "Synthetic Ben")));
                1
            } else {
                click(&mut visual, "live-naming-undo", Role::Button);
                assert_eq!(
                    turn_badge_in(Locale::EnUs, &turns(&h, cx)[1]),
                    "Named by you · Synthetic Ana"
                );
                2
            };
            draw(&mut visual);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("live-naming-undo").is_empty());
            });
            let calls = h.agent.calls();
            let undos = &calls[1..];
            assert_eq!(undos.len(), expected_undos);
            for call in undos {
                assert!(matches!(
                    call,
                    Call::RecordLiveAttribute(p) if p.action == LiveAction::Name
                        && p.person_ref.as_deref() == Some("p-ana") && p.revision == 4
                        && p.turn_id == "system-16000" && p.session_id == "s1"
                ));
            }
            assert!(
                h.window
                    .update(cx, |view, _, _| view.live_name_undo.is_none())
                    .unwrap()
            );
        }
    }

    #[gpui::test]
    fn confirming_a_listed_participant_keeps_their_catalog_details(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let ana = h._s.ana.as_str().to_owned();
        // Ana is already confirmed (loaded from the library with her email)
        // and also observed in the meeting app's roster by email.
        let Event::State(mut state) = recording("s1") else {
            unreachable!()
        };
        let recording = state.recording.as_mut().unwrap();
        recording.participants = vec![ana.clone()];
        recording.observed_roster = vec![
            serde_json::from_value(json!({
                "name": "Ana S.", "email": "ana@example.com", "is_self": false
            }))
            .unwrap(),
        ];
        h.event(cx, Event::State(state));
        let observed_confirmed_now = |h: &Harness, cx: &mut TestAppContext| {
            h.window
                .update(cx, |view, _, cx| {
                    let member = &view.model(cx).recording.as_ref().unwrap().observed_roster[0];
                    observed_confirmed(member, &view.confirmed)
                })
                .unwrap()
        };
        assert!(observed_confirmed_now(&h, cx), "matched by email");
        // Confirming her again (the agent answers as for any confirmation)
        // must not replace what the roster knows about her.
        let answer = ana.clone();
        h.agent.answer(move |_| {
            Ok(json!({ "status": "confirmed", "person_id": answer.clone(), "created": false }))
        });
        let id = h._s.ana.clone();
        h.act(cx, |view, window, cx| {
            view.open_roster(&view.attendance_target("s1", cx), None, "", window, cx);
            view.confirm_participant(
                &view.attendance_target("s1", cx),
                PersonChoice::Existing(id),
                window,
                cx,
            )
        });
        assert!(matches!(
            h.status(cx, Control::Participant),
            Some(ControlStatus::Done { .. })
        ));
        assert!(observed_confirmed_now(&h, cx), "still matched by email");
    }

    // ---- automatic stop (plan H) ----

    fn act_on_live_turn(
        view: &mut RecordingPanel,
        turn_id: &str,
        action: LiveAction,
        window: &mut Window,
        cx: &mut Context<RecordingPanel>,
    ) {
        if let Some(turn) = view.model(cx).turn(turn_id) {
            view.run_shown_live_action(
                &ShownTurn::of(turn),
                view.library_link_revision(cx),
                action,
                window,
                cx,
            );
        }
    }

    fn set_current_auto_stop(
        view: &mut RecordingPanel,
        enabled: bool,
        app_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<RecordingPanel>,
    ) {
        let Some(recording) = view.model(cx).recording.as_ref() else {
            return;
        };
        if let Some(status) = &recording.auto_stop {
            view.set_auto_stop(
                &(recording.session_id.clone(), status.clone()),
                enabled,
                app_id,
                window,
                cx,
            );
        }
    }

    fn recording_auto(session: &str, auto_stop: Value) -> Event {
        let Event::State(mut state) = recording(session) else {
            unreachable!()
        };
        state.recording.as_mut().unwrap().auto_stop =
            Some(serde_json::from_value(auto_stop).unwrap());
        Event::State(state)
    }

    fn teams() -> Value {
        json!({ "app_id": "teams", "app_name": "Synthetic Teams" })
    }

    fn pending_stop(generation: u64) -> Value {
        json!({
            "enabled": true, "app": teams(), "generation": generation,
            "reader_available": true,
            "pending": { "reason": "call_ended", "remaining_s": 10 },
            "candidates": []
        })
    }

    fn auto_stop(h: &Harness, cx: &mut TestAppContext) -> Option<AutoStopStatus> {
        h.daemon.read_with(cx, |d, _| {
            d.panel.recording.as_ref().and_then(|r| r.auto_stop.clone())
        })
    }

    #[test]
    fn countdown_never_becomes_negative_when_state_updates_are_delayed() {
        assert_eq!(auto_stop_remaining(10, Duration::from_millis(3_900)), 7);
        assert_eq!(auto_stop_remaining(10, Duration::from_secs(40)), 0);
    }

    #[gpui::test]
    fn recording_action_region_paints_one_primary_through_the_stop_grace(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        for (event, expected) in [
            (recording("synthetic"), "panel-stop"),
            (
                recording_with("synthetic", |recording| {
                    recording.status = RecordingStatus::Paused
                }),
                "panel-pause",
            ),
            (
                recording_auto("synthetic", pending_stop(1)),
                "auto-stop-keep",
            ),
            (recording("synthetic"), "panel-stop"),
        ] {
            h.event(cx, event);
            let actions = cx
                .update_window(h.window.into(), |_, window, cx| {
                    let mut primary = crate::ui::kit::painted_primary_actions(window, cx);
                    let inverse: gpui::Background =
                        crate::ui::brand::brand(cx).visor_foreground.into();
                    let quads = window.painted_quads();
                    let scale = window.scale_factor();
                    primary.extend(
                        gpui::base::test_support::snapshots(window)
                            .iter()
                            .filter(|node| node.role() == Some(Role::Button))
                            .filter(|node| {
                                let bounds = node.bounds().scale(scale);
                                quads
                                    .iter()
                                    .any(|quad| quad.bounds == bounds && quad.background == inverse)
                            })
                            .filter_map(|node| node.path().last().map(ToString::to_string)),
                    );
                    primary
                })
                .unwrap();
            assert_eq!(actions, [expected]);
        }
    }

    #[gpui::test]
    fn automatic_stop_keeps_the_countdown_and_keep_recording_in_view_at_largest(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        h.event(cx, recording_auto("synthetic", pending_stop(1)));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        set_largest_text(vcx);
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            for (width, height) in [(420., 712.), (360., 440.)] {
                vcx.simulate_resize(size(px(width), px(height)));
                vcx.run_until_parked();
                let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
                for id in ["auto-stop-keep", "auto-stop-countdown"] {
                    assert_eq!(tree.all(id).len(), 1);
                    assert_inside(
                        vcx.debug_bounds(id).expect(id),
                        Bounds::new(
                            gpui::Point::default(),
                            vcx.update(|window, _| window.viewport_size()),
                        ),
                    );
                }
            }
        }
    }

    #[gpui::test]
    fn keep_recording_cancels_the_pending_stop_for_this_session(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording_auto("s1", pending_stop(3)));
        h.agent.answer(|call| match call {
            Call::RecordAutoStop(p) => Ok(json!({
                "enabled": p.enabled, "app": teams(), "generation": 4,
                "reader_available": true, "pending": null, "candidates": []
            })),
            _ => Ok(json!({})),
        });
        h.act(cx, |view, window, cx| {
            set_current_auto_stop(view, false, None, window, cx)
        });
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordAutoStop(p)] if p.session_id == "s1" && p.expected_generation == 3
                && !p.enabled && p.app_id.is_none()
        ));
        assert!(matches!(
            h.status(cx, Control::AutoStop),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs).contains("off for this recording")
        ));
        let shown = auto_stop(&h, cx).unwrap();
        assert_eq!(
            (shown.enabled, shown.generation, shown.pending),
            (false, 4, None)
        );
        // A later explicit enable sends the new generation.
        h.act(cx, |view, window, cx| {
            set_current_auto_stop(view, true, None, window, cx)
        });
        assert!(matches!(
            &h.agent.calls()[1],
            Call::RecordAutoStop(p) if p.expected_generation == 4 && p.enabled
        ));
    }

    #[gpui::test]
    fn auto_stop_refusals_and_stale_sessions_change_nothing(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording_auto("s1", pending_stop(3)));
        h.agent
            .answer(|_| Err(refusal("the binding changed (stale_binding)")));
        h.act(cx, |view, window, cx| {
            set_current_auto_stop(view, false, None, window, cx)
        });
        assert!(matches!(
            h.status(cx, Control::AutoStop),
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("changed meanwhile")
        ));
        assert_eq!(auto_stop(&h, cx).unwrap().generation, 3, "nothing changed");
        // Details has a switch as well as Keep recording. Report the refusal once.
        h.act(cx, |panel, _, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        tree.find("auto-stop-switch");
        assert_eq!(tree.all("status-autostop-s1-").len(), 1);
        // An answer for s1 arriving after s2 replaced it never touches s2.
        h.agent.answer(|_| {
            Ok(json!({
                "enabled": false, "app": teams(), "generation": 9,
                "reader_available": true, "pending": null, "candidates": []
            }))
        });
        h.window
            .update(cx, |view, window, cx| {
                set_current_auto_stop(view, false, None, window, cx)
            })
            .unwrap();
        h.daemon.update(cx, |d, cx| {
            d.received(recording_auto("s2", pending_stop(1)), cx)
        });
        cx.run_until_parked();
        assert_eq!(h.status(cx, Control::AutoStop), None);
        let s2 = auto_stop(&h, cx).unwrap();
        assert_eq!((s2.generation, s2.pending.is_some()), (1, true));
    }

    #[gpui::test]
    fn unbound_recordings_link_only_by_choice_and_older_agents_offer_nothing(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        h.event(
            cx,
            recording_auto(
                "s1",
                json!({
                    "enabled": false, "app": null, "generation": 5,
                    "reader_available": false, "pending": null, "candidates": [teams()]
                }),
            ),
        );
        h.agent.answer(|_| {
            Ok(json!({
                "enabled": true, "app": teams(), "generation": 6,
                "reader_available": false, "pending": null, "candidates": []
            }))
        });
        h.act(cx, |view, window, cx| {
            set_current_auto_stop(view, true, Some("teams".into()), window, cx)
        });
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordAutoStop(p)] if p.expected_generation == 5 && p.enabled
                && p.app_id.as_deref() == Some("teams")
        ));
        assert!(matches!(
            h.status(cx, Control::AutoStop),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs).contains("Synthetic Teams call ends")
        ));
        // An agent whose state has no automatic stop: nothing to send.
        h.event(cx, recording("s2"));
        assert_eq!(auto_stop(&h, cx), None);
        h.act(cx, |view, window, cx| {
            set_current_auto_stop(view, true, None, window, cx)
        });
        assert_eq!(h.agent.calls().len(), 1);
    }

    #[gpui::test]
    fn obsolete_auto_stop_controls_never_rebind_to_a_new_snapshot(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let candidate = |generation, present| {
            json!({
                "enabled": false, "app": null, "generation": generation,
                "reader_available": false, "pending": null,
                "candidates": if present { vec![teams()] } else { vec![] }
            })
        };
        let shown = (
            "s1".into(),
            serde_json::from_value(candidate(3, true)).unwrap(),
        );
        h.event(cx, recording_auto("s1", candidate(3, false)));
        h.act(cx, |view, window, cx| {
            view.set_auto_stop(&shown, true, Some("teams".into()), window, cx);
        });
        h.event(cx, recording_auto("s1", candidate(4, true)));
        h.act(cx, |view, window, cx| {
            view.set_auto_stop(&shown, true, Some("teams".into()), window, cx);
        });
        let pending = (
            "s1".into(),
            serde_json::from_value(pending_stop(4)).unwrap(),
        );
        h.event(cx, recording_auto("s1", candidate(4, true)));
        h.act(cx, |view, window, cx| {
            view.set_auto_stop(&pending, false, None, window, cx)
        });
        assert!(h.agent.calls().is_empty());
        h.act(cx, |view, window, cx| {
            set_current_auto_stop(view, true, Some("teams".into()), window, cx);
        });
        assert!(matches!(&h.agent.calls()[..], [Call::RecordAutoStop(p)]
            if p.session_id == "s1" && p.expected_generation == 4));
    }

    #[gpui::test]
    fn automatic_stop_switch_names_the_call_and_can_cancel_during_grace(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        let h = Harness::new(cx);
        h.agent.answer(|_| Ok(json!({"enabled": false, "app": teams(), "generation": 4, "reader_available": false, "pending": null, "candidates": []})));
        h.event(cx, recording_auto("s1", pending_stop(3)));
        h.act(cx, |panel, _, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(1500.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        tree.assert_heading("panel-attention-heading", 2);
        assert_eq!(
            tree.read(tree.find("auto-stop-switch")),
            ("Switch", "Save when the Synthetic Teams call ends")
        );
        assert_eq!(
            tree.read(tree.find("auto-stop-summary")),
            ("Label", "Watches the call window and the microphone.")
        );
        click(vcx, "auto-stop-switch", Role::Switch);
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordAutoStop(params)] if params.session_id == "s1" && params.expected_generation == 3 && !params.enabled)
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("auto-stop-summary")),
            (
                "Label",
                "Watches the microphone only (the call window can’t be read)."
            )
        );
        h.event(vcx, recording("s1"));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert!(tree.all("auto-stop-switch").is_empty());
        assert_eq!(
            tree.read(tree.find("auto-stop-summary")),
            ("Status", "Automatic stop needs a newer BroScribe Agent.")
        );
    }

    // ---- the panel as a nonactivating overlay (plan G) ----

    #[test]
    fn only_a_nonactivating_panel_becomes_a_hidden_popup() {
        assert_eq!(
            panel_window_kind(OverlayCapability::NonactivatingPanel),
            (WindowKind::PopUp, false, false)
        );
        assert_eq!(
            panel_window_kind(OverlayCapability::Standard),
            (WindowKind::Floating, true, false)
        );
        for reason in [PanelReason::Automatic, PanelReason::Explicit] {
            assert_eq!(
                existing_presentation(OverlayCapability::NonactivatingPanel, reason),
                ExistingPresentation::OrderFrontRegardless
            );
        }
        assert_eq!(
            existing_presentation(OverlayCapability::Standard, PanelReason::Automatic),
            ExistingPresentation::Leave
        );
        assert_eq!(
            existing_presentation(OverlayCapability::Standard, PanelReason::Explicit),
            ExistingPresentation::Activate
        );
    }

    struct Shown {
        panel: Option<PanelWindow>,
        overlay: Rc<dyn RecordingOverlay>,
        daemon: Entity<DaemonClient>,
        notifications: Entity<NotificationHost>,
        state: Entity<AppState>,
        starter: Entity<AgentStarter>,
        agent: Arc<FakeAgent>,
        _dir: tempfile::TempDir,
    }

    impl Shown {
        fn new(cx: &mut TestAppContext, overlay: Rc<dyn RecordingOverlay>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (state, _lib, _s) = fixtures::state(cx, dir.path());
            let agent = FakeAgent::new();
            let transport: Arc<dyn Transport> = agent.clone();
            let daemon = cx.update(|cx| DaemonClient::detached(transport, cx));
            let notifications = cx.update(|cx| {
                NotificationHost::attach(
                    daemon.clone(),
                    Box::new(FakeNotifier::default()),
                    dir.path().join("data"),
                    cx,
                )
            });
            let starter = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
            Self {
                panel: None,
                overlay,
                daemon,
                notifications,
                state,
                starter,
                agent,
                _dir: dir,
            }
        }

        fn show(&mut self, cx: &mut TestAppContext, reason: PanelReason) {
            cx.update(|cx| {
                show(
                    &mut self.panel,
                    &self.overlay,
                    reason,
                    PanelLayout::Keep,
                    None,
                    &self.daemon,
                    &self.notifications,
                    &self.state,
                    &self.starter,
                    cx,
                )
            });
            cx.run_until_parked();
        }

        fn handle(&self) -> WindowHandle<Root> {
            self.panel.as_ref().unwrap().handle
        }

        fn mode(&self) -> OverlayCapability {
            self.panel.as_ref().unwrap().mode
        }

        fn close(&mut self, cx: &mut TestAppContext) {
            self.handle()
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
        }

        /// The window BroScribe activated, if any.
        fn active(&self, cx: &mut TestAppContext) -> Option<gpui::AnyWindowHandle> {
            cx.update(|cx| cx.active_window())
        }

        fn panel(&self) -> Entity<RecordingPanel> {
            self.panel
                .as_ref()
                .unwrap()
                .panel
                .upgrade()
                .expect("the open panel is alive")
        }

        /// Whether the panel last shown still exists (closing drops it).
        fn panel_alive(&self) -> bool {
            self.panel.as_ref().unwrap().panel.upgrade().is_some()
        }

        fn warning(&self, cx: &mut TestAppContext) -> Option<String> {
            self.panel().read_with(cx, |panel, cx| {
                panel
                    .overlay_warning
                    .then(|| i18n::t(Key::NotifyOverlayBody, cx).to_owned())
            })
        }

        fn note(&self, cx: &mut TestAppContext) -> Option<String> {
            self.panel().read_with(cx, |panel, cx| {
                panel
                    .overlay_note
                    .then(|| i18n::t(Key::NotifyOverlayStandard, cx).to_owned())
            })
        }

        fn noticed(&self, cx: &mut TestAppContext) -> bool {
            self.notifications
                .read_with(cx, |host, _| host.fallbacks.contains_key(OVERLAY_NOTICE_ID))
        }
    }

    #[gpui::test]
    fn every_presentation_of_the_overlay_panel_avoids_activation(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        // A new recording: created hidden, presented by the overlay.
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(fake.calls(), [OverlayCall::PresentNew]);
        let first = shown.handle();
        // Menu Open and the next new session reuse it, still nonactivating.
        shown.show(cx, PanelReason::Explicit);
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(
            fake.calls(),
            [
                OverlayCall::PresentNew,
                OverlayCall::PresentExisting,
                OverlayCall::PresentExisting
            ]
        );
        assert_eq!(shown.handle(), first);
        assert_eq!(shown.active(cx), None, "nothing was activated");
        assert_eq!(shown.warning(cx), None);
        assert_eq!(shown.note(cx), None, "the overlay is available here");
        // Closing the panel drops it, releases its native state and stops
        // nothing, although the shell still remembers the closed window.
        shown.close(cx);
        assert!(!shown.panel_alive());
        assert_eq!(fake.calls().last(), Some(&OverlayCall::Released));
        assert!(
            shown.agent.calls().is_empty(),
            "closing never stops capture"
        );
        // The next presentation creates a new panel.
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(fake.calls().last(), Some(&OverlayCall::PresentNew));
        assert_ne!(shown.handle(), first);
        assert_eq!(shown.active(cx), None);
    }

    #[gpui::test]
    fn r21_file_close_returns_recording_overlay_focus(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};

        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        cx.update(|cx| {
            crate::menu::install_app_menu(
                Some(&shown.state),
                |_, _| panic!("the File menu should target the key Recording controls"),
                cx,
            );
        });
        shown.show(cx, PanelReason::Command);
        shown
            .handle()
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let file = cx
                .get_menus()
                .unwrap()
                .into_iter()
                .find(|menu| menu.name == "File")
                .expect("File menu");
            let close = file.items.into_iter().find_map(|item| match item {
                gpui::OwnedMenuItem::Action {
                    name,
                    action,
                    disabled: false,
                    ..
                } if name == "Close" => Some(action),
                _ => None,
            });
            cx.dispatch_action(close.expect("Close is enabled for the key panel").as_ref());
        });
        cx.run_until_parked();
        assert!(!shown.panel_alive());
        assert!(
            fake.calls()
                .ends_with(&[OverlayCall::ReturnUserFocus, OverlayCall::Released])
        );
        assert!(shown.agent.calls().is_empty());
    }

    #[gpui::test]
    fn af_drafts_panel_close_asks_before_discarding_an_unsent_note(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};

        for mode in [
            OverlayCapability::Standard,
            OverlayCapability::NonactivatingPanel,
        ] {
            let overlay = Rc::new(FakeRecordingOverlay::new(mode));
            let mut shown = Shown::new(cx, overlay.clone());
            shown
                .daemon
                .update(cx, |daemon, cx| daemon.received(recording("s1"), cx));
            shown.show(cx, PanelReason::Command);
            let mut visual = gpui::VisualTestContext::from_window(shown.handle().into(), cx);
            let panel = shown.panel();
            visual.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.drafts.note.update(cx, |input, cx| {
                        input.set_value("Synthetic note", window, cx);
                    });
                });
            });
            assert!(
                !visual.simulate_close(),
                "{mode:?} must ask about the draft"
            );
            crate::ui::kit::dialog_gate::draw(&mut visual);
            visual.simulate_keystrokes("escape");
            assert_eq!(
                panel.read_with(&visual, |panel, cx| panel
                    .drafts
                    .note
                    .read(cx)
                    .value()
                    .to_string()),
                "Synthetic note"
            );
            visual.update(crate::ui::windows::close_window_checked);
            crate::ui::kit::dialog_gate::draw(&mut visual);
            let discard = visual.debug_bounds("panel-close-discard").unwrap().center();
            visual.simulate_click(discard, gpui::Modifiers::none());
            assert!(!cx.windows().contains(&shown.handle().into()));
            if mode == OverlayCapability::NonactivatingPanel {
                assert!(overlay.calls().contains(&OverlayCall::ReturnUserFocus));
            }
            assert!(shown.agent.calls().is_empty());
        }
    }

    #[gpui::test]
    fn r24_native_close_cancels_standard_and_fallback_recording_dialogs(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeRecordingOverlay;
        use std::sync::atomic::Ordering;

        for mode in [
            OverlayCapability::Standard,
            OverlayCapability::NonactivatingPanel,
        ] {
            let fake = Rc::new(FakeRecordingOverlay::new(mode));
            fake.fail_new.store(true, Ordering::SeqCst);
            let mut shown = Shown::new(cx, fake);
            shown.show(cx, PanelReason::Command);
            assert_eq!(shown.mode(), OverlayCapability::Standard);
            crate::ui::windows::assert_native_close_cancels_dialog(shown.handle().into(), cx);
            shown.close(cx);
            assert!(shown.agent.calls().is_empty());
        }
    }

    #[gpui::test]
    fn a_failed_overlay_closes_the_hidden_popup_and_falls_back_without_focus(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};
        use std::sync::atomic::Ordering;
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        fake.fail_new.store(true, Ordering::SeqCst);
        let mut shown = Shown::new(cx, fake.clone());
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(fake.calls(), [OverlayCall::PresentNew]);
        // The unconfigured popup is gone; one ordinary window replaces it.
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(cx.windows(), [gpui::AnyWindowHandle::from(shown.handle())]);
        assert_eq!(shown.mode(), OverlayCapability::Standard);
        // Unfocused, and the failure is said, durably, in two places.
        assert_eq!(shown.active(cx), None);
        assert!(shown.warning(cx).is_some_and(|w| w
            == "Other apps can cover the recording controls, because they can't be kept on top. Recording isn't affected."));
        assert!(shown.noticed(cx));
        // Later automatic presentations still never focus it; the
        // overlay is not asked again for this ordinary window.
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(shown.active(cx), None);
        assert_eq!(fake.calls(), [OverlayCall::PresentNew]);
        // The user's own request may.
        shown.show(cx, PanelReason::Command);
        assert_eq!(
            shown.active(cx),
            Some(gpui::AnyWindowHandle::from(shown.handle()))
        );
        assert!(shown.agent.calls().is_empty());
    }

    #[gpui::test]
    fn an_explicit_request_may_focus_the_fallback_window(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeRecordingOverlay;
        use std::sync::atomic::Ordering;
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        fake.fail_new.store(true, Ordering::SeqCst);
        let mut shown = Shown::new(cx, fake.clone());
        shown.show(cx, PanelReason::Command);
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(shown.mode(), OverlayCapability::Standard);
        assert_eq!(
            shown.active(cx),
            Some(gpui::AnyWindowHandle::from(shown.handle()))
        );
        assert!(shown.warning(cx).is_some());
        assert!(shown.noticed(cx));
    }

    #[gpui::test]
    fn a_failed_reshow_warns_and_never_activates(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};
        use std::sync::atomic::Ordering;
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        shown.show(cx, PanelReason::Automatic);
        let first = shown.handle();
        fake.fail_existing.store(true, Ordering::SeqCst);
        shown.show(cx, PanelReason::Automatic);
        shown.show(cx, PanelReason::Explicit);
        assert_eq!(
            fake.calls(),
            [
                OverlayCall::PresentNew,
                OverlayCall::PresentExisting,
                OverlayCall::PresentExisting
            ]
        );
        // The configured panel stays; nothing is activated in its place.
        assert_eq!(shown.handle(), first);
        assert_eq!(shown.mode(), OverlayCapability::NonactivatingPanel);
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(shown.active(cx), None);
        assert!(shown.warning(cx).is_some());
        assert!(shown.noticed(cx));
    }

    #[gpui::test]
    fn standard_platforms_keep_a_floating_window_and_activate_only_on_request(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeRecordingOverlay;
        let fake = Rc::new(FakeRecordingOverlay::new(OverlayCapability::Standard));
        let mut shown = Shown::new(cx, fake.clone());
        shown.show(cx, PanelReason::Automatic);
        let first = shown.handle();
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(
            shown.active(cx),
            None,
            "automatic presentations never focus"
        );
        shown.show(cx, PanelReason::Explicit);
        assert_eq!(shown.handle(), first);
        assert_eq!(shown.active(cx), Some(gpui::AnyWindowHandle::from(first)));
        assert!(
            fake.calls().is_empty(),
            "the unsupported overlay is never asked to present"
        );
        assert_eq!(shown.warning(cx), None, "nothing failed: no warning");
        assert_eq!(
            shown.note(cx).as_deref(),
            Some(i18n::t_in(Locale::EnUs, Key::NotifyOverlayStandard)),
            "the unavailable overlay is said in the panel"
        );
    }

    #[gpui::test]
    fn decorated_topmost_presentation_preserves_focus_until_the_user_requests_it(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};
        assert_eq!(
            panel_window_kind(OverlayCapability::DecoratedTopmost),
            (WindowKind::Floating, false, false)
        );
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::DecoratedTopmost,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        let other = cx.add_window(|_, _| gpui::Empty);
        other
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        shown.show(cx, PanelReason::Automatic);
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(shown.active(cx), Some(other.into()));
        assert_eq!(
            fake.calls(),
            [OverlayCall::PresentNew, OverlayCall::PresentExisting]
        );
        shown.show(cx, PanelReason::Command);
        assert_eq!(shown.active(cx), Some(shown.handle().into()));
    }

    #[gpui::test]
    fn only_the_apps_own_command_requests_native_panel_focus_and_escape_returns_it(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        deliver(&shown.daemon, cx, recording("s1"));
        shown.show(cx, PanelReason::Automatic);
        shown.show(cx, PanelReason::Explicit);
        assert_eq!(
            fake.calls(),
            [OverlayCall::PresentNew, OverlayCall::PresentExisting]
        );
        shown.show(cx, PanelReason::Command);
        assert_eq!(fake.calls().last(), Some(&OverlayCall::FocusForUserRequest));
        let vcx = &mut gpui::VisualTestContext::from_window(shown.handle().into(), cx);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        let panel = shown.panel();
        assert!(vcx.update(|window, cx| panel.read(cx).first_control.is_focused(window)));
        vcx.simulate_keystrokes("escape");
        assert_eq!(fake.calls().last(), Some(&OverlayCall::ReturnUserFocus));
        assert!(shown.panel_alive());
        assert!(shown.agent.calls().is_empty());
    }

    #[gpui::test]
    fn show_controls_on_a_saved_compact_pill_focuses_start(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeRecordingOverlay;
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        deliver(&shown.daemon, cx, saved("s1"));
        shown.show(cx, PanelReason::Automatic);
        let panel = shown.panel();
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                panel.compact = true;
                cx.notify();
            })
        });
        shown.show(cx, PanelReason::Command);
        let vcx = &mut gpui::VisualTestContext::from_window(shown.handle().into(), cx);
        for _ in 0..3 {
            vcx.update(|window, cx| window.simulate_next_frame(cx));
            vcx.run_until_parked();
        }
        assert!(vcx.update(|window, cx| panel.read(cx).first_control.is_focused(window)));
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.all("panel-start").len(),
            1,
            "Start stays beside the saved recording"
        );
        assert_eq!(
            tree.read(tree.find("visor-library-unavailable")),
            ("Label", "Meeting unavailable in this library")
        );
    }

    #[gpui::test]
    fn screen_sharing_switch_follows_applied_state_and_saves_the_choice(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        use broscribe_platform::fakes::{FakeRecordingOverlay, OverlayCall};
        use std::sync::atomic::Ordering;
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::DecoratedTopmost,
        ));
        fake.capture_exclusion.store(true, Ordering::SeqCst);
        let mut shown = Shown::new(cx, fake.clone());
        deliver(&shown.daemon, cx, recording("s1"));
        shown.show(cx, PanelReason::Automatic);
        let vcx = &mut gpui::VisualTestContext::from_window(shown.handle().into(), cx);
        vcx.simulate_resize(size(px(480.), px(1600.)));
        shown.panel().update(vcx, |panel, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("hide-from-sharing")),
            ("Switch", "Hide this window from screen sharing")
        );
        click(vcx, "hide-from-sharing", Role::Switch);
        assert_eq!(
            fake.calls(),
            [
                OverlayCall::PresentNew,
                OverlayCall::SetCaptureExcluded(true)
            ]
        );
        let paths = shown.state.read_with(vcx, |state, _| state.paths().clone());
        assert!(
            broscribe_core::config::Config::load(&paths.data_dir)
                .unwrap()
                .app
                .hide_controls_from_screen_sharing
        );
        fake.fail_capture_exclusion.store(true, Ordering::SeqCst);
        click(vcx, "hide-from-sharing", Role::Switch);
        assert_eq!(
            fake.calls().last(),
            Some(&OverlayCall::SetCaptureExcluded(false))
        );
        assert_eq!(
            shown
                .panel()
                .read_with(vcx, |panel, _| panel.exclusion_applied),
            Some(true)
        );
        assert!(
            !vcx.update(a11y_tree::draw_and_read)
                .all("capture-exclusion-error")
                .is_empty()
        );
        fake.fail_capture_exclusion.store(false, Ordering::SeqCst);
        shown.close(cx);
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(
            &fake.calls()[fake.calls().len() - 2..],
            &[
                OverlayCall::SetCaptureExcluded(true),
                OverlayCall::PresentNew
            ]
        );

        let unsupported = Rc::new(FakeRecordingOverlay::new(OverlayCapability::Standard));
        let mut shown = Shown::new(cx, unsupported.clone());
        deliver(&shown.daemon, cx, recording("s2"));
        shown.show(cx, PanelReason::Automatic);
        shown.panel().update(cx, |panel, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let mut visual = gpui::VisualTestContext::from_window(shown.handle().into(), cx);
        let [width, height] = [800., 900.].map(gpui::Pixels::from);
        visual.simulate_resize(gpui::size(width, height));
        let tree = visual.update(|window, cx| {
            let size = broscribe_core::config::ReadingSize::Largest;
            crate::ui::apply_reading_size(size, cx);
            window.set_rem_size(gpui::Pixels::from(16.) * size.scale());
            window.refresh();
            a11y_tree::draw_and_read(window, cx)
        });
        let note = visual.debug_bounds("capture-exclusion").unwrap();
        let heading = visual.debug_bounds("panel-capture-heading").unwrap();
        assert_eq!(note.size.height, gpui::Pixels::from(32.));
        assert!(note.size.height < heading.size.height);
        assert!(tree.all("hide-from-sharing").is_empty());
        assert_eq!(
            tree.read(tree.find("capture-exclusion")),
            (
                "Status",
                "This system can’t hide windows from screen sharing."
            )
        );
        assert!(unsupported.calls().is_empty());
    }

    #[gpui::test]
    fn floating_panel_uses_the_linux_placement_policy_when_the_strip_fits(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeRecordingOverlay;
        use std::sync::atomic::Ordering;
        let overlay = FakeRecordingOverlay::new(OverlayCapability::Standard);
        overlay.beside_main_window.store(true, Ordering::SeqCst);
        cx.update(|cx| {
            let visible = cx.primary_display().unwrap().visible_bounds();
            let inset = px(OVERLAY_INSET as f32);
            let right = visible.right() - inset;
            let old = standard_bounds(PANEL_SIZE, &overlay, None, cx);
            let main = |available| {
                Bounds::new(
                    visible.origin,
                    size(
                        visible.size.width - inset - px(available),
                        visible.size.height,
                    ),
                )
            };
            let placed = standard_bounds(PANEL_SIZE, &overlay, Some(main(380.)), cx);
            assert_eq!(placed.left(), main(380.).right());
            assert_eq!(placed.right(), right);
            assert_eq!(placed.size.width, px(380.));
            assert_eq!(
                standard_bounds(PANEL_SIZE, &overlay, Some(main(280.)), cx),
                old
            );
        });
    }

    // ---- remembered frame (PNL-56) and Dock presence (SHL-15) ----

    /// The test display's key, as the window state file stores it.
    fn display_key(cx: &mut TestAppContext) -> String {
        cx.update(|cx| crate::ui_state::displays(cx)[0].0.key.clone())
    }

    fn panel_bounds(shown: &Shown, cx: &mut TestAppContext) -> gpui::Bounds<gpui::Pixels> {
        shown
            .handle()
            .update(cx, |_, window, _| window.bounds())
            .unwrap()
    }

    #[gpui::test]
    fn the_recording_controls_return_to_their_frame_on_a_present_display(cx: &mut TestAppContext) {
        use crate::ui_state::{FILE_NAME, Frame, UiState};
        use broscribe_platform::fakes::FakeRecordingOverlay;

        let data = tempfile::tempdir().unwrap();
        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake.clone());
        cx.update(|cx| crate::ui_state::install(data.path(), cx));
        // Nothing remembered: today's placement. The native minimum leaves
        // room for compact mode and the expanded view enforces its own floor.
        let (options, placement) = cx.update(|cx| {
            panel_window_options(
                OverlayCapability::NonactivatingPanel,
                Default::default(),
                shown.overlay.as_ref(),
                None,
                cx,
            )
        });
        assert_eq!(placement, OverlayPlacement::RightEdge);
        assert_eq!(
            options.window_min_size,
            Some(size(px(360.), px(COMPACT_MIN_HEIGHT)))
        );
        assert!(!options.is_minimizable);
        assert_eq!(options.display_id, None);
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(fake.placements(), [OverlayPlacement::RightEdge]);

        // The user resizes it; once it settles, its frame is written for
        // this display.
        let left = panel_bounds(&shown, cx).origin;
        cx.simulate_window_resize(shown.handle().into(), size(px(480.), px(720.)));
        cx.run_until_parked();
        let path = data.path().join(FILE_NAME);
        assert!(!path.exists(), "not while it may still move");
        cx.executor().advance_clock(crate::ui_state::PANEL_SETTLE);
        cx.run_until_parked();
        let key = display_key(cx);
        let saved = UiState::load(&path).recording_controls;
        let expected = Frame::new(f32::from(left.x), f32::from(left.y), 480., 720.);
        assert_eq!(saved.frames.get(&key), Some(&expected));
        assert_eq!(saved.last_display.as_deref(), Some(key.as_str()));

        // Closed and shown again: where it was left, placed as opened.
        shown.close(cx);
        shown.show(cx, PanelReason::Automatic);
        assert_eq!(
            fake.placements(),
            [OverlayPlacement::RightEdge, OverlayPlacement::AsOpened]
        );
        assert_eq!(panel_bounds(&shown, cx), expected.bounds());
        assert_eq!(shown.active(cx), None, "still never focused");
        assert!(shown.agent.calls().is_empty(), "nothing reached the agent");
        shown.close(cx);

        // Next launch: its frame is for a display that is gone, or barely
        // on this one. Today's placement then.
        for frames in [
            r#"{"uuid:synthetic-gone":{"x":100,"y":100,"width":420,"height":680}}"#.to_owned(),
            format!(r#"{{"{key}":{{"x":1821,"y":100,"width":420,"height":680}}}}"#),
        ] {
            std::fs::write(
                &path,
                format!(r#"{{"recording_controls":{{"frames":{frames}}}}}"#),
            )
            .unwrap();
            cx.update(|cx| crate::ui_state::install(data.path(), cx));
            shown.show(cx, PanelReason::Automatic);
            assert_eq!(fake.placements().last(), Some(&OverlayPlacement::RightEdge));
            shown.close(cx);
        }

        // Elsewhere the floating window opens there too, at least 360×440
        // and at most half the display's width.
        std::fs::write(
            &path,
            format!(
                r#"{{"recording_controls":{{"frames":{{"{key}":{{"x":200,"y":100,"width":200,"height":1500}}}}}}}}"#
            ),
        )
        .unwrap();
        cx.update(|cx| crate::ui_state::install(data.path(), cx));
        let standard = Rc::new(FakeRecordingOverlay::new(OverlayCapability::Standard));
        let mut floating = Shown::new(cx, standard);
        floating.show(cx, PanelReason::Automatic);
        assert_eq!(
            panel_bounds(&floating, cx),
            Frame::new(200., 100., 360., 1080.).bounds()
        );
    }

    #[gpui::test]
    fn an_accessory_launch_is_in_the_dock_only_while_a_regular_window_is_open(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::ActivationPolicy::{Accessory, Regular};
        use broscribe_platform::about::FakeAboutReader;
        use broscribe_platform::fakes::{
            ActivationCall, FakeActivation, FakeMicCapture, FakeRecordingOverlay, FakeSystemInfo,
        };

        let fake = Rc::new(FakeRecordingOverlay::new(
            OverlayCapability::NonactivatingPanel,
        ));
        let mut shown = Shown::new(cx, fake);
        shown.state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config
                .setup
                .completed_steps
                .push(crate::views::setup::ASSISTANT_DONE.into());
            state.set_config(config, cx);
        });
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let activation = Rc::new(FakeActivation::new());
        // The agent's launch for a notification: no Dock icon.
        cx.update(|cx| crate::ui::windows::install_presence(true, false, activation.clone(), cx));
        assert_eq!(activation.calls(), [ActivationCall::Policy(Accessory)]);
        activation.clear();

        // The recording controls, shown automatically or on request, never
        // change it.
        shown.show(cx, PanelReason::Automatic);
        shown.show(cx, PanelReason::Explicit);
        assert!(activation.calls().is_empty());

        // The main window, opened on purpose: Regular before activation.
        let mut main = None;
        cx.update(|cx| crate::ui::show_main_window(&mut main, &shown.state, &deps, cx));
        assert!(main.is_some());
        assert_eq!(
            activation.calls(),
            [ActivationCall::Policy(Regular), ActivationCall::Activate]
        );
        // About as well: already Regular, it only activates.
        activation.clear();
        let about = cx
            .update(|cx| {
                crate::ui::windows::activate_for_regular_window(cx);
                crate::views::about::open_about_window(
                    Arc::new(FakeAboutReader::failing("synthetic")),
                    None,
                    None,
                    cx,
                )
            })
            .unwrap();
        assert_eq!(activation.calls(), [ActivationCall::Activate]);
        activation.clear();

        // Closing the controls or one of two regular windows changes nothing.
        shown.close(cx);
        main.unwrap()
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(activation.calls().is_empty());
        // The last regular window closes: back to accessory.
        about
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(activation.calls(), [ActivationCall::Policy(Accessory)]);
        activation.clear();
        // The controls still open as before, without changing it.
        shown.show(cx, PanelReason::Explicit);
        assert!(activation.calls().is_empty());

        // A launch by the user stays Regular when its windows close.
        let normal = Rc::new(FakeActivation::new());
        cx.update(|cx| crate::ui::windows::install_presence(false, false, normal.clone(), cx));
        let mut main = None;
        cx.update(|cx| crate::ui::show_main_window(&mut main, &shown.state, &deps, cx));
        main.unwrap()
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(normal.calls(), [ActivationCall::Activate]);
    }

    // ---- tag answers vs snapshots (RT02) ----

    fn recording_tags(session: &str, tags: &[&str]) -> Event {
        let Event::State(mut state) = recording(session) else {
            unreachable!()
        };
        state.recording.as_mut().unwrap().tags = tags.iter().map(|t| (*t).to_owned()).collect();
        Event::State(state)
    }

    #[gpui::test]
    fn a_late_tag_answer_never_replaces_a_newer_tag_snapshot(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.agent.answer(|_| Ok(json!({"tags": ["kept", "alpha"]})));
        h.type_into(cx, |v| v.drafts.tag.clone(), "alpha");
        // Sent; before its answer is applied, a snapshot already carries a
        // later change (beta, added elsewhere after alpha).
        h.window
            .update(cx, |view, window, cx| view.submit_tags("s1", window, cx))
            .unwrap();
        h.daemon.update(cx, |d, cx| {
            d.received(recording_tags("s1", &["kept", "alpha", "beta"]), cx)
        });
        cx.run_until_parked();
        assert!(matches!(
            h.status(cx, Control::Tag),
            Some(ControlStatus::Done { .. })
        ));
        assert_eq!(
            h.value(cx, |v| v.drafts.tag.clone()),
            "",
            "the accepted draft clears"
        );
        let tags = h.window.update(cx, |v, _, cx| v.shown_tags(cx)).unwrap();
        assert_eq!(tags, ["kept", "alpha", "beta"], "the newer snapshot stays");
        // With no newer snapshot, the answer shows at once.
        h.agent
            .answer(|_| Ok(json!({"tags": ["kept", "alpha", "beta", "gamma"]})));
        h.type_into(cx, |v| v.drafts.tag.clone(), "gamma");
        h.act(cx, |view, window, cx| view.submit_tags("s1", window, cx));
        let tags = h.window.update(cx, |v, _, cx| v.shown_tags(cx)).unwrap();
        assert_eq!(tags, ["kept", "alpha", "beta", "gamma"]);
    }

    // ---- the panel after the capture ends (USR02) ----

    fn stopped(session: &str) -> Event {
        daemon_state(
            None,
            json!([stopped_entry(
                session,
                Some(&format!("Synthetic {session}"))
            )]),
            json!([]),
        )
    }

    fn saved(session: &str) -> Event {
        daemon_state(
            None,
            json!([]),
            json!([{ "session_id": session, "meeting_id": "m-synthetic", "title": null,
                     "saved_at": "2026-11-14T11:00:00Z" }]),
        )
    }

    fn deliver(daemon: &Entity<DaemonClient>, cx: &mut TestAppContext, event: Event) {
        daemon.update(cx, |d, cx| d.received(event, cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_panel_closes_when_capture_ends_never_on_a_warning_or_for_a_newer_recording(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeRecordingOverlay;
        let fake = Rc::new(FakeRecordingOverlay::new(OverlayCapability::Standard));
        let mut shown = Shown::new(cx, fake);
        deliver(&shown.daemon, cx, recording("s1"));
        shown.show(cx, PanelReason::Automatic);
        // A pending automatic stop only warns: capture goes on, so does the
        // panel.
        deliver(&shown.daemon, cx, recording_auto("s1", pending_stop(3)));
        assert!(shown.panel_alive());
        // A lost connection, or a state without the recording that does not
        // list it as stopped or saved, is not known to be an end.
        shown.daemon.update(cx, |d, cx| d.lost(None, cx));
        deliver(&shown.daemon, cx, daemon_state(None, json!([]), json!([])));
        assert!(shown.panel_alive());
        // Listed as stopped: capture ended. The panel closes; the final pass
        // is the agent's, and closing sent nothing.
        deliver(&shown.daemon, cx, stopped("s1"));
        assert!(!shown.panel_alive());
        assert!(shown.agent.calls().is_empty());
        // Asked for again (menu Open), it shows that recording and stays,
        // also once it is saved.
        shown.show(cx, PanelReason::Explicit);
        assert!(shown.panel_alive());
        deliver(&shown.daemon, cx, saved("s1"));
        assert!(shown.panel_alive());
        shown.close(cx);

        // "Stop and save" for s2 is still in flight when s2 ends and s3
        // starts: its late answer never closes the panel of s3.
        deliver(&shown.daemon, cx, recording("s2"));
        shown.show(cx, PanelReason::Automatic);
        let panel = shown.panel();
        shown
            .handle()
            .update(cx, |_, window, cx| {
                panel.update(cx, |p, cx| {
                    p.session_action("s2", SessionCommand::Stop, window, cx)
                })
            })
            .unwrap();
        shown
            .daemon
            .update(cx, |d, cx| d.received(stopped("s2"), cx));
        shown
            .daemon
            .update(cx, |d, cx| d.received(recording("s3"), cx));
        cx.run_until_parked();
        assert!(shown.panel_alive());
        assert!(matches!(
            &shown.agent.calls()[..],
            [Call::RecordStop { session_id }] if session_id == "s2"
        ));
        assert_eq!(
            panel.read_with(cx, |p, cx| p.model(cx).active_session().map(str::to_owned)),
            Some("s3".to_owned())
        );
        // s3 ends: the old answer is no use of the panel, so it closes.
        drop(panel);
        deliver(&shown.daemon, cx, stopped("s3"));
        assert!(!shown.panel_alive());
    }

    #[gpui::test]
    fn an_ended_capture_keeps_the_panel_only_while_the_user_is_using_it(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        // A title typed, not saved, when the capture ends: the panel and the
        // draft stay.
        h.type_into(cx, title_of("s1"), "Synthetic retitled");
        h.event(cx, stopped("s1"));
        assert!(h.open_now(cx));
        assert_eq!(h.value(cx, title_of("s1")), "Synthetic retitled");
        // Saved after the end: the user works here, the result stays.
        h.agent.answer(|call| match call {
            Call::RecordTitle { title, .. } => Ok(json!({
                "status": "saved", "session_id": "s1", "title": title
            })),
            _ => Ok(json!({})),
        });
        h.act(cx, |view, window, cx| view.submit_title("s1", window, cx));
        assert!(h.open_now(cx));
        assert!(matches!(
            h.status(cx, Control::Title),
            Some(ControlStatus::Done { text, .. }) if text.text_in(Locale::EnUs).starts_with("Title saved")
        ));
        // The next recording reuses the panel. A "Discard" confirmation
        // open when it ends keeps it; cancelling it, with nothing else left,
        // closes it.
        h.event(cx, recording("s2"));
        h.act(cx, |view, _, cx| view.open_discard("s2".into(), cx));
        h.event(cx, stopped("s2"));
        assert!(h.open_now(cx));
        assert_eq!(
            h.window
                .update(cx, |v, _, _| v.discard_target().map(str::to_owned))
                .unwrap()
                .as_deref(),
            Some("s2")
        );
        h.act(cx, |view, _, cx| view.cancel_discard(cx));
        assert!(!h.open_now(cx));
        assert!(
            h.agent
                .calls()
                .iter()
                .all(|c| !matches!(c, Call::RecordStop { .. } | Call::RecordDiscard { .. })),
            "closing stops and discards nothing"
        );
    }

    #[gpui::test]
    fn unsent_note_tag_and_participant_drafts_each_hold_an_ended_panel_open(
        cx: &mut TestAppContext,
    ) {
        for draft in ["note", "tag", "participant"] {
            let h = Harness::new(cx);
            h.event(cx, recording("s1"));
            h.act(cx, |panel, window, cx| match draft {
                "note" => panel.drafts.note.update(cx, |input, cx| {
                    input.set_value("Synthetic note", window, cx)
                }),
                "tag" => panel
                    .drafts
                    .tag
                    .update(cx, |input, cx| input.set_value("synthetic", window, cx)),
                _ => panel.open_roster(
                    &panel.attendance_target("s1", cx),
                    None,
                    "Synthetic Person",
                    window,
                    cx,
                ),
            });
            h.event(cx, stopped("s1"));
            assert!(h.open_now(cx), "{draft}");
            h.act(cx, RecordingPanel::clear_unsent_drafts);
            assert!(!h.open_now(cx), "{draft}");
            assert!(h.agent.calls().is_empty());
        }
    }

    #[gpui::test]
    fn participant_rows_expose_a_separate_remove_and_open_the_picker_on_demand(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::RecordParticipant {
                action: ParticipantAction::Remove,
                ..
            } => Ok(json!({"status": "removed"})),
            _ => Ok(json!({})),
        });
        h.event(
            cx,
            recording_with("s1", |recording| {
                recording.observed_roster = vec![member("Synthetic Seen", None)];
            }),
        );
        h.act(cx, |panel, _, cx| {
            panel.confirmed.insert(
                "p-1".into(),
                RosterPerson {
                    name: "Synthetic Confirmed".into(),
                    emails: vec![],
                },
            );
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        h.daemon.update(cx, |daemon, cx| {
            daemon
                .panel
                .people
                .insert("p-live".into(), "Synthetic Live".into());
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(1600.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        let list = tree.find("panel-people");
        assert_eq!(tree.read(list), ("List", "Recording participants"));
        assert_eq!(
            tree.read(tree.find("remove-p-1")),
            ("Button", "Remove Synthetic Confirmed from participants")
        );
        assert!(tree.all("person-picker").is_empty());
        let rows = tree.subtree(list);
        for (role, text) in [
            ("Label", "Synthetic Confirmed"),
            ("Status", "attended"),
            ("Label", "seen in the call · not confirmed"),
            ("Label", "named live · not confirmed"),
        ] {
            assert!(
                rows.iter().any(|&ix| tree.read(ix) == (role, text)),
                "{text}"
            );
        }
        click(vcx, "confirm-observed-person-0", Role::Button);
        assert!(h.agent.calls().is_empty());
        assert!(
            h.window
                .update(vcx, |panel, window, cx| {
                    let picker = panel.picker.as_ref().unwrap().0.read(cx);
                    picker.query() == "Synthetic Seen" && picker.search_focused(window, cx)
                })
                .unwrap()
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        let heading = tree.find("add-participant-title");
        let picker = tree.find("person-picker");
        assert_eq!(tree.nodes[heading].parent, tree.nodes[picker].parent);
        assert_eq!(tree.read(picker), ("Group", "Add a participant"));
        vcx.simulate_keystrokes("escape");
        assert!(
            vcx.update(a11y_tree::draw_and_read)
                .all("person-picker")
                .is_empty()
        );
        click(vcx, "remove-p-1", Role::Button);
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordParticipant { session_id, action: ParticipantAction::Remove, .. }] if session_id == "s1")
        );
    }

    #[gpui::test]
    fn participant_remove_is_disabled_while_a_roster_request_is_pending(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        let h = Harness::new(cx);
        let id = h._s.jose.to_string();
        h.event(
            cx,
            recording_with("s1", |recording| {
                recording.participants = vec![id.clone()];
            }),
        );
        h.act(cx, |panel, _, cx| {
            assert!(panel.library_link_revision(cx).is_some());
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(1600.)));
        let button = format!("remove-{id}");
        let clickable = |vcx: &mut gpui::VisualTestContext| {
            let tree = vcx.update(a11y_tree::draw_and_read);
            tree.nodes[tree.find(&button)]
                .actions
                .iter()
                .any(|action| action == "Click")
        };
        assert!(clickable(vcx));
        let key = ControlKey::new(Control::Roster, Some("s1"));
        h.act(vcx, |panel, _, cx| {
            panel.controls.insert(
                key.clone(),
                ControlState {
                    status: ControlStatus::Pending,
                    generation: panel.generation,
                },
            );
            cx.notify();
        });
        assert!(!clickable(vcx));
        h.act(vcx, |panel, _, cx| {
            panel.controls.remove(&key);
            cx.notify();
        });
        assert!(clickable(vcx));
    }

    /// Deliver the new model and finish the click against the old painted frame
    /// in one update. Returning from the update lets GPUI render the new model.
    fn change_recording_during_panel_click(
        h: &Harness,
        vcx: &mut gpui::VisualTestContext,
        id: &str,
        event: Event,
    ) {
        use gpui::{MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput};

        crate::ui::kit::dialog_gate::draw(vcx);
        let position = vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing button {id}"))
                .bounds()
                .center()
        });
        let library = h.state.read_with(vcx, |state, _| state.library().clone());
        vcx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    position,
                    modifiers: Default::default(),
                    button: MouseButton::Left,
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            h.daemon.update(cx, |daemon, cx| {
                daemon.received(on_library(event, &library), cx)
            });
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    position,
                    modifiers: Default::default(),
                    button: MouseButton::Left,
                    click_count: 1,
                }),
                cx,
            );
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn a_participant_remove_click_cannot_reach_the_next_recording(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;

        let h = Harness::new(cx);
        let person_id = h._s.jose.to_string();
        let recording_with_jose = |session| {
            recording_with(session, |recording| {
                recording.participants = vec![person_id.clone()];
            })
        };
        h.agent.answer(|_| Ok(json!({"status": "removed"})));
        h.event(cx, recording_with_jose("s1"));
        h.act(cx, |panel, _, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(1600.)));
        let remove = format!("remove-{person_id}");

        change_recording_during_panel_click(&h, vcx, &remove, recording_with_jose("s2"));
        assert!(h.agent.calls().is_empty(), "{:?}", h.agent.calls());

        h.act(vcx, |panel, _, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        click(vcx, &remove, Role::Button);
        assert!(matches!(&h.agent.calls()[..], [Call::RecordParticipant {
            session_id, person_ref, action: ParticipantAction::Remove, ..
        }] if session_id == "s2" && person_ref == &person_id));
    }

    #[gpui::test]
    fn stale_panel_buttons_cannot_act_on_a_replacement_recording(cx: &mut TestAppContext) {
        for (id, tab) in [
            ("panel-tag", RecordingPanelTab::Details),
            ("panel-bookmark", RecordingPanelTab::Transcript),
            ("panel-stop", RecordingPanelTab::Transcript),
            ("auto-stop-keep", RecordingPanelTab::Transcript),
        ] {
            let h = Harness::new(cx);
            h.event(cx, recording_auto("s1", pending_stop(3)));
            h.act(cx, |panel, _, cx| {
                panel.tab = tab;
                cx.notify();
            });
            h.type_into(cx, |panel| panel.drafts.tag.clone(), "synthetic");
            let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
            vcx.simulate_resize(size(px(420.), px(1600.)));

            change_recording_during_panel_click(&h, vcx, id, recording_auto("s2", pending_stop(3)));
            assert!(h.agent.calls().is_empty(), "{id}: {:?}", h.agent.calls());
        }
    }

    #[gpui::test]
    fn tag_removal_expires_when_its_tag_list_changes(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording_tags("s1", &["kept", "synthetic"]));
        h.act(cx, |panel, _, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(1600.)));
        change_recording_during_panel_click(
            &h,
            vcx,
            "panel-tag-remove-synthetic",
            recording_tags("s1", &["kept"]),
        );
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn old_attendance_and_draft_inputs_cannot_submit_for_the_next_recording(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (old_picker, old_note, old_tag) = h
            .window
            .update(cx, |view, window, cx| {
                let target = view.attendance_target("s1", cx);
                view.open_roster(&target, None, "Synthetic old", window, cx);
                (
                    view.picker.as_ref().unwrap().0.clone(),
                    view.drafts.note.clone(),
                    view.drafts.tag.clone(),
                )
            })
            .unwrap();
        cx.run_until_parked();
        h.event(cx, recording("s2"));
        h.type_into(cx, |view| view.drafts.note.clone(), "Synthetic new note");
        h.type_into(cx, |view| view.drafts.tag.clone(), "synthetic-new");
        h.act(cx, |view, window, cx| {
            view.open_dock_attendance(&view.attendance_target("s2", cx), window, cx);
            let fresh_picker = &view.picker.as_ref().unwrap().0;
            assert_ne!(fresh_picker, &old_picker);
            assert_ne!(view.drafts.note, old_note);
            assert_ne!(view.drafts.tag, old_tag);
            fresh_picker.update(cx, |picker, cx| {
                picker.set_query("Synthetic new", window, cx)
            });
            old_picker.update(cx, |picker, cx| picker.use_typed(cx));
            for old in [&old_note, &old_tag] {
                old.update(cx, |_, cx| {
                    cx.emit(InputEvent::PressEnter {
                        secondary: false,
                        shift: false,
                    })
                });
            }
        });
        assert!(h.agent.calls().is_empty(), "{:?}", h.agent.calls());
        assert_eq!(
            h.value(cx, |view| view.drafts.note.clone()),
            "Synthetic new note"
        );
        assert_eq!(h.value(cx, |view| view.drafts.tag.clone()), "synthetic-new");
    }

    #[gpui::test]
    fn stale_language_picker_cannot_change_a_newer_language_or_recording(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let language =
            |session, code: &str| recording_with(session, |r| r.language = Some(code.into()));
        h.event(cx, language("s1", "en"));
        h.event(cx, language("s1", "fr"));
        h.act(cx, |view, window, cx| {
            view.set_language("s1", "en", "de", window, cx)
        });
        h.event(cx, language("s2", "en"));
        h.act(cx, |view, window, cx| {
            view.set_language("s1", "en", "de", window, cx)
        });
        assert!(h.agent.calls().is_empty());
        h.act(cx, |view, window, cx| {
            view.set_language("s2", "en", "de", window, cx)
        });
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordLanguage { session_id, .. }]
            if session_id == "s2")
        );
    }

    fn recording_with_marks(session: &str, marks: Value) -> Event {
        let mut snapshot = serde_json::to_value(recording(session)).unwrap();
        snapshot["recording"]["marks"] = marks;
        serde_json::from_value(snapshot).unwrap()
    }

    #[gpui::test]
    fn journaled_marks_appear_live_and_after_reopening(cx: &mut TestAppContext) {
        let mut h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let mark =
            json!({"number": 1, "at_s": 2., "kind": "note", "text": "Synthetic external note"});
        let snapshot = recording_with_marks("s1", json!([mark]));
        h.event(cx, snapshot.clone());
        h.event(cx, snapshot);
        // An older same-session snapshot must not hide an acknowledged mark.
        h.event(cx, recording("s1"));
        let count = |h: &Harness, cx: &mut TestAppContext| {
            let visual = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
            visual.simulate_resize(size(420_u32.into(), 900_u32.into()));
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .nodes
                .iter()
                .filter(|node| node.name == "Note at 2 seconds: Synthetic external note")
                .count()
        };
        let open = count(&h, cx);
        h.act(cx, |_, window, _| window.remove_window());
        h.reopen(cx);
        assert_eq!((open, count(&h, cx)), (1, 1));
        h.event(cx, recording("s2"));
        assert_eq!(count(&h, cx), 0);
    }

    #[gpui::test]
    fn note_enter_and_bookmark_click_use_the_agent_timestamp(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        use gpui::Focusable as _;
        let h = Harness::new(cx);
        h.agent.answer(|_| Ok(json!({"at_s": 763})));
        h.event(cx, recording("s1"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(850.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role == "TextInput" && node.name == "Note")
        );
        assert!(tree.all("panel-note").is_empty());
        h.type_into(vcx, |panel| panel.drafts.note.clone(), "Synthetic note");
        h.act(vcx, |panel, window, cx| {
            panel
                .drafts
                .note
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx)
        });
        vcx.simulate_keystrokes("enter");
        assert_eq!(
            h.status(vcx, Control::Note),
            Some(ControlStatus::done(ControlText::Mark(
                Key::PanelNoteAdded,
                "12:43".into()
            )))
        );
        h.type_into(vcx, |panel| panel.drafts.note.clone(), "Synthetic mark");
        click(vcx, "panel-bookmark", Role::Button);
        let Some(ControlStatus::Done {
            text,
            meeting: None,
        }) = h.status(vcx, Control::Note)
        else {
            panic!("expected bookmark confirmation");
        };
        for locale in Locale::ALL {
            assert_eq!(
                text.text_in(locale),
                i18n::fmt_in(locale, Key::PanelBookmarkAdded, &[("time", "12:43")])
            );
        }
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordNote { session_id, text }, Call::RecordBookmark { session_id: mark_session, label: Some(mark) }] if session_id == "s1" && mark_session == "s1" && text == "Synthetic note" && mark == "Synthetic mark")
        );
    }

    #[gpui::test]
    fn add_note_shortcut_expands_recording_and_the_saved_timeline_shows_its_stamp(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::Note;
        use gpui::Focusable as _;
        let h = Harness::new(cx);
        let library = h.state.read_with(cx, |state, _| state.library().clone());
        let saved_id = h._s.meeting.clone();
        let mut journal_notes = Vec::new();
        h.agent.answer({
            let saved_id = saved_id.clone();
            move |call| match call {
                Call::RecordNote { session_id, text } => {
                    assert_eq!(session_id, "s1");
                    journal_notes.push(Note {
                        at_s: 2.,
                        text: text.clone(),
                    });
                    Ok(json!({ "session_id": session_id, "at_s": 2 }))
                }
                Call::RecordStop { session_id } => {
                    assert_eq!(session_id, "s1");
                    let mut meeting = library.load_meeting(&saved_id).unwrap();
                    meeting.notes = std::mem::take(&mut journal_notes);
                    library.write(|tx| tx.save_meeting(&meeting)).unwrap();
                    Ok(json!({ "session_id": session_id }))
                }
                _ => Ok(json!({})),
            }
        });
        h.event(
            cx,
            recording_with("s1", |recording| recording.status = RecordingStatus::Paused),
        );
        h.event(
            cx,
            Event::Preview {
                session_id: "s1".into(),
                preview: PreviewState::Off,
            },
        );
        h.act(cx, |view, _, cx| {
            view.compact = true;
            cx.notify();
        });
        let panel = h.window;
        h.state
            .update(cx, |state, cx| state.attach_daemon(h.daemon.clone(), cx));
        cx.update(|cx| {
            crate::menu::install_app_menu(
                Some(&h.state),
                move |command, cx| {
                    if let crate::menu::AppCommand::Record(crate::menu::RecordingCommand::Note(
                        target,
                    )) = command
                    {
                        panel
                            .update(cx, |view, window, cx| {
                                view.focus_note(&target.session_id, window, cx)
                            })
                            .unwrap();
                    }
                },
                cx,
            )
        });
        let visual = &mut gpui::VisualTestContext::from_window(panel.into(), cx);
        visual.simulate_resize(size(420_u32.into(), 900_u32.into()));
        visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.simulate_keystrokes("secondary-shift-n");
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.update(crate::ui::a11y_tree::draw_and_read);
        panel
            .update(visual, |view, window, cx| {
                assert!(!view.compact_layout());
                assert!(
                    view.drafts
                        .note
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
            })
            .unwrap();
        h.type_into(
            visual,
            |view| view.drafts.note.clone(),
            "Confirm the synthetic schedule",
        );
        visual.simulate_keystrokes("enter");
        h.event(visual, recording_with_marks("s1", json!([
            {"number": 1, "at_s": 2., "kind": "note", "text": "Confirm the synthetic schedule"}
        ])));
        let live = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            live.nodes
                .iter()
                .filter(|node| node.name == "Note at 2 seconds: Confirm the synthetic schedule")
                .count()
                == 1
        );
        crate::ui::kit::dialog_gate::click(visual, "panel-stop", Role::Button);
        assert!(
            h.agent
                .calls()
                .iter()
                .any(|call| matches!(call, Call::RecordStop { .. }))
        );

        h.state
            .update(visual, |state, cx| state.open_meeting(saved_id.clone(), cx));
        let app = h.state.clone();
        let meeting = visual.add_window(move |window, cx| {
            crate::views::meeting::MeetingView::new(app, saved_id, window, cx)
        });
        visual.run_until_parked();
        let saved = gpui::VisualTestContext::from_window(meeting.into(), visual)
            .update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            saved.read(saved.find("about-timeline")).1,
            "Bookmarks and notes · 1 note"
        );
        for marker in ["about-marker-0", "marker-0"] {
            assert_eq!(
                saved.read(saved.find(marker)),
                ("Note", "Note · 2 seconds · Confirm the synthetic schedule")
            );
        }
    }

    // ---- the live transcript list (USR03) ----

    #[gpui::test]
    fn language_changes_preserve_the_live_picker_focus_query_and_recording_drafts(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        h.type_into(cx, |v| v.drafts.note.clone(), "Synthetic note");
        h.type_into(cx, |v| v.drafts.tag.clone(), "Synthetic tag");
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(820.)));
        h.act(vcx, |panel, window, cx| {
            act_on_live_turn(panel, "system-16000", LiveAction::Name, window, cx);
        });
        h.act(vcx, |panel, window, cx| {
            panel.live_picker().unwrap().update(cx, |picker, cx| {
                picker.set_query("Synthetic query", window, cx)
            });
        });
        let calls = h.agent.calls().len();
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            vcx.run_until_parked();
            let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
            let name = i18n::fmt_in(
                locale,
                Key::PanelLiveNameSpeaker,
                &[
                    ("time", "0:01"),
                    ("track", track_label_in(locale, Track::System)),
                ],
            );
            assert_eq!(tree.read(tree.find("live-naming-title")).1, name);
            assert_eq!(tree.read(tree.find("person-picker")).1, name);
            assert_eq!(
                tree.read(tree.find("live-line-scope")).1,
                crate::ui::naming_popover::live_scope_in(locale)
            );
            h.act(vcx, |panel, window, cx| {
                let picker = panel.live_picker().unwrap().read(cx);
                assert_eq!(picker.query(), "Synthetic query");
                assert!(picker.search_focused(window, cx));
            });
            assert_eq!(
                vcx.window_title(),
                Some(crate::ui::windows::title(window_title_in(locale)))
            );
            assert_eq!(h.value(vcx, |v| v.drafts.note.clone()), "Synthetic note");
            assert_eq!(h.value(vcx, |v| v.drafts.tag.clone()), "Synthetic tag");
            assert_eq!(h.agent.calls().len(), calls);
        }
    }

    #[gpui::test]
    fn live_transcript_keyboard_actions_and_picker_have_independent_accessible_names(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::a11y_tree;
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(820.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        for (id, label, description) in [
            (
                "live-clear-mic-0",
                "Clear",
                "Remove your name from the line at 0 seconds",
            ),
            (
                "live-confirm-system-16000",
                "Accept",
                "Accept Synthetic Ana for the line at 1 second",
            ),
            (
                "live-name-system-16000",
                "Name…",
                "Name the speaker of the line at 1 second",
            ),
        ] {
            assert_eq!(tree.assert_button_label(id, label).description, description);
        }
        assert_eq!(
            tree.read(tree.find("live-explanation")),
            ("Label", i18n::t_in(Locale::EnUs, Key::PanelLiveExplanation))
        );
        h.act(vcx, |panel, window, cx| {
            panel.transcript_focus.focus(window, cx)
        });
        vcx.simulate_keystrokes("home down");
        let selected = |vcx: &mut gpui::VisualTestContext| {
            h.window
                .update(vcx, |panel, _, _| panel.transcript_selected.clone())
                .unwrap()
        };
        assert_eq!(selected(vcx), Some(RowKey::Turn("system-16000".into())));
        vcx.simulate_keystrokes("up");
        assert_eq!(selected(vcx), Some(RowKey::Turn("mic-0".into())));
        vcx.simulate_keystrokes("end");
        assert_eq!(selected(vcx), Some(RowKey::Turn("system-16000".into())));
        vcx.simulate_keystrokes("shift-f10");
        assert!(
            h.window
                .update(vcx, |panel, _, _| panel.transcript_menu.is_some())
                .unwrap()
        );
        vcx.simulate_keystrokes("escape");
        assert!(
            h.window
                .update(vcx, |panel, window, _| panel
                    .transcript_focus
                    .is_focused(window))
                .unwrap()
        );
        vcx.simulate_keystrokes("n");
        let tree = vcx.update(a11y_tree::draw_and_read);
        let heading = tree.find("live-naming-title");
        let picker = tree.find("person-picker");
        assert_eq!(tree.nodes[heading].parent, tree.nodes[picker].parent);
        assert_eq!(
            tree.read(heading),
            ("Heading", "Name the speaker at 0:01 (Others)")
        );
        assert_eq!(
            tree.read(picker),
            ("Group", "Name the speaker at 0:01 (Others)")
        );
        assert_eq!(
            tree.read(tree.find("live-line-scope")),
            (
                "Note",
                crate::ui::naming_popover::live_scope_in(Locale::EnUs)
            )
        );
        assert_eq!(
            tree.read(tree.find("live-naming-accept")),
            ("Button", "Accept Synthetic Ana")
        );
        assert_eq!(
            vcx.debug_bounds("kit-popover-panel").unwrap().bottom(),
            px(812.)
        );
        vcx.simulate_keystrokes("escape");
        assert!(
            h.window
                .update(vcx, |panel, window, _| panel.live_naming.is_none()
                    && panel.transcript_focus.is_focused(window))
                .unwrap()
        );
        vcx.update(|window, cx| window.focus_next(cx));
        // Notices whose text overflows are one stop of their own (round 14):
        // Tab passes it, then leaves the card.
        let on_notices = |vcx: &mut gpui::VisualTestContext| {
            vcx.update(|window, _| {
                let tree: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap_or_default())
                        .unwrap_or_default();
                tree["gpui_focus"]
                    .as_str()
                    .and_then(|node| tree["nodes"][node]["aria"]["label"].as_str())
                    == Some("Transcript notices")
            })
        };
        vcx.update(|window, _| window.activate_a11y_for_tests());
        crate::ui::kit::dialog_gate::draw(vcx);
        if on_notices(vcx) {
            vcx.update(|window, cx| window.focus_next(cx));
        }
        assert!(
            h.window
                .update(vcx, |panel, window, cx| !panel
                    .transcript_focus
                    .contains_focused(window, cx))
                .unwrap()
        );
    }

    #[gpui::test]
    fn live_transcript_unresolved_action_uses_its_visible_question(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        h.event(
            cx,
            live_event(live_turn("system-16000", 3, "unresolved", json!({}))),
        );
        let visual = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        visual.simulate_resize(size(420_u32.into(), 820_u32.into()));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let name = tree.assert_button_label("live-name-system-16000", "Who’s this?");
        assert_eq!(name.name, "Who’s this? 0:01");
        assert_eq!(name.description, "Name the speaker of the line at 1 second");
    }

    #[gpui::test]
    fn live_transcript_renders_empty_preview_and_accepted_marks_in_time_order(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::a11y_tree;
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::RecordNote { .. } => Ok(json!({"at_s": 5})),
            Call::RecordBookmark { .. } => Ok(json!({"at_s": 2})),
            _ => Ok(json!({})),
        });
        h.event(cx, recording("s1"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(900.)));
        h.event(
            vcx,
            Event::Preview {
                session_id: "s1".into(),
                preview: PreviewState::Off,
            },
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("live-transcript-empty")),
            (
                "Status",
                "Live transcript is off for this recording. The full transcript is made after the meeting."
            )
        );
        h.event(
            vcx,
            Event::PreviewGap {
                session_id: "s1".into(),
                track: Track::System,
                from_s: 3.,
                to_s: 4.,
            },
        );
        h.type_into(vcx, |panel| panel.drafts.note.clone(), "Synthetic recap");
        h.act(vcx, |panel, window, cx| panel.submit_note("s1", window, cx));
        h.act(vcx, |panel, window, cx| panel.bookmark("s1", window, cx));
        h.event(
            vcx,
            recording_with_marks(
                "s1",
                json!([
                    {"number": 1, "at_s": 5., "kind": "note", "text": "Synthetic recap"},
                    {"number": 2, "at_s": 2., "kind": "bookmark", "text": ""}
                ]),
            ),
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        let transcript = tree.subtree(tree.find("live-transcript"));
        let rows: Vec<_> = transcript
            .into_iter()
            .filter_map(|ix| {
                (tree.nodes[ix].role == "ListItem").then_some(tree.nodes[ix].name.as_str())
            })
            .collect();
        assert_eq!(
            rows,
            [
                "Bookmark at 2 seconds",
                "Others from 3 seconds to 4 seconds. Not shown live. The recording has this part.",
                "Note at 5 seconds: Synthetic recap"
            ]
        );
        h.event(vcx, recording("s2"));
        assert!(
            vcx.update(a11y_tree::draw_and_read)
                .all("live-mark-1")
                .is_empty()
        );
    }

    #[gpui::test]
    fn live_transcript_badge_fits_at_largest_text_in_a_narrow_panel(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.update(|_, cx| {
            crate::ui::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx)
        });
        vcx.simulate_resize(size(px(360.), px(900.)));
        let name = "Synthetic Longname ".repeat(12);
        h.event(vcx, live_event(live_turn("mic-0", 1, "suggested", json!({"voice": 2, "suggestion": {
            "person": {"person_id": "p1", "name": name}, "source": "session", "uncalibrated": true
        }}))));
        let row = vcx.debug_bounds("live-turn-mic-0").unwrap();
        let badge = vcx.debug_bounds("live-row-badge").unwrap();
        assert!(row.left() <= badge.left() && badge.right() <= row.right());
    }

    #[test]
    fn transcript_rows_keep_the_view_on_the_same_row_when_others_come_and_go() {
        use gpui::ListOffset;
        let turn = |id: &str, revision: u64| TranscriptRow {
            key: RowKey::Turn(id.into()),
            revision,
            naming: false,
            selected: false,
            status: None,
        };
        let list = ListState::new(0, ListAlignment::Top, px(100.));
        let rows: Vec<_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|id| turn(id, 1))
            .collect();
        sync_rows(&list, &[], &rows);
        assert_eq!(list.item_count(), 5);
        list.scroll_to(ListOffset {
            item_ix: 2,
            offset_in_item: px(7.),
        });
        // The two oldest dropped, one row inserted after "c", two added at
        // the end, and "c" itself revised.
        let next = vec![
            turn("c", 2),
            turn("x", 1),
            turn("d", 1),
            turn("e", 1),
            turn("f", 1),
            turn("g", 1),
        ];
        sync_rows(&list, &rows, &next);
        assert_eq!(list.item_count(), 6);
        assert_eq!(
            list.logical_scroll_top(),
            ListOffset {
                item_ix: 0,
                offset_in_item: px(7.)
            },
            "still on c, at the same place"
        );
        // The row at the top dropped: the view starts at the row after it.
        sync_rows(&list, &next, &next[1..]);
        assert_eq!(list.item_count(), 5);
        assert_eq!(
            list.logical_scroll_top(),
            ListOffset {
                item_ix: 0,
                offset_in_item: px(0.)
            }
        );
    }

    /// Whether the top of the row with debug selector `row` (`live-turn-…`)
    /// is inside the transcript's view.
    fn in_view(cx: &mut gpui::VisualTestContext, row: &'static str) -> bool {
        let list = cx
            .debug_bounds("live-transcript")
            .expect("the transcript is shown");
        cx.debug_bounds(row)
            .is_some_and(|row| row.top() >= list.top() && row.top() < list.bottom())
    }

    #[gpui::test]
    fn both_panel_viewports_mount_scrollbars_and_dragging_resumes_follow_at_the_end(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Modifiers, MouseButton, VisualTestContext, point};
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let vcx = &mut VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(610.)));
        for number in 0..30 {
            h.event(
                vcx,
                live_event(live_turn(
                    &format!("mic-{}", number * 16000),
                    1,
                    "preview",
                    json!({}),
                )),
            );
        }
        let list = h
            .window
            .update(vcx, |panel, _, _| panel.transcript.clone())
            .unwrap();
        assert!(vcx.debug_bounds("scrollbar-overlay").is_some());
        assert!(list.max_offset_for_scrollbar().y > px(0.));
        let bar = list.viewport_bounds();
        let track = gpui::component::scroll::Scrollbar::width();
        let viewport = vcx.debug_bounds("live-transcript-viewport").unwrap();
        let row = vcx.debug_bounds("live-turn-mic-464000").unwrap();
        assert!(
            row.right() <= viewport.right() - track,
            "transcript row {row:?} encroaches on the scrollbar in {viewport:?}"
        );
        let viewport = vcx.debug_bounds("live-page-scroll").unwrap();
        let header = vcx.debug_bounds("panel-upper").unwrap();
        assert!(
            header.right() <= viewport.right() - track,
            "the recording header {header:?} encroaches on the page scrollbar in {viewport:?}"
        );
        let x = bar.right() - px(7.);
        let thumb = point(x, bar.bottom() - px(9.));
        let center = point(x, bar.center().y);
        vcx.simulate_mouse_move(thumb, None, Modifiers::none());
        vcx.simulate_mouse_down(thumb, MouseButton::Left, Modifiers::none());
        assert!(list.is_scrollbar_dragging());
        vcx.simulate_mouse_move(center, MouseButton::Left, Modifiers::none());
        assert!(!list.is_following_tail());
        // The follow footer must not shrink the scrollbar mid-drag.
        crate::ui::kit::dialog_gate::draw(vcx);
        assert_eq!(list.viewport_bounds().size, bar.size);
        let end = point(x, bar.bottom() + track);
        vcx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        crate::ui::kit::dialog_gate::draw(vcx);
        let following_before_release = list.is_following_tail();
        vcx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        assert!(!list.is_scrollbar_dragging());
        assert!(
            list.is_following_tail(),
            "release at {end:?}, followed before release: {following_before_release}, viewport: {:?}, offset: {:?}, max: {:?}",
            list.viewport_bounds(),
            list.scroll_px_offset_for_scrollbar(),
            list.max_offset_for_scrollbar()
        );
        h.act(vcx, |panel, _, cx| {
            panel.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        assert!(
            vcx.debug_bounds("scrollbar-overlay").is_some(),
            "Details scrollbar"
        );
        let viewport = vcx.debug_bounds("recording-panel-page").unwrap();
        let heading = vcx.debug_bounds("panel-details-heading").unwrap();
        assert!(
            heading.right() <= viewport.right() - track,
            "recording details {heading:?} encroach on the scrollbar in {viewport:?}"
        );
    }

    #[gpui::test]
    fn jump_to_latest_sits_below_the_revealed_keyboard_row_at_largest(cx: &mut TestAppContext) {
        check_live_row_and_jump_at_largest(cx, true);
    }

    #[gpui::test]
    fn r18_live_line_menu_leaves_jump_to_latest_unobstructed(cx: &mut TestAppContext) {
        check_live_row_and_jump_at_largest(cx, false);
    }

    #[gpui::test]
    fn largest_recording_window_paints_the_entire_live_row_outline(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;
        use broscribe_core::config::{ReadingSize, ThemeChoice};

        for theme in [ThemeChoice::Light, ThemeChoice::Dark] {
            let h = Harness::new(cx);
            live_agent(&h, |_| Ok(json!({})));
            h.event(cx, recording("s1"));
            for n in 2..=6 {
                h.event(
                    cx,
                    live_event(live_turn(
                        &format!("system-{}", n * 16_000),
                        1,
                        "suggested",
                        json!({
                            "voice": 1,
                            "suggestion": {
                                "person": {"person_id": "p1", "name": "Synthetic Ana"},
                                "source": "session"
                            },
                            "text": "Could you send the revised report before the rehearsal?"
                        }),
                    )),
                );
            }
            h.event(
                cx,
                live_event(live_turn(
                    "mic-112000",
                    1,
                    "preview",
                    json!({"text": "Yes, the crew will send the updated instructions tomorrow."}),
                )),
            );
            let (panel, visual) = h.rooted(cx, ReadingSize::Largest);
            visual.update(|window, cx| {
                crate::ui::theme::apply_theme_choice(theme, cx);
                assert_eq!(window.viewport_size(), size(720_u32.into(), 712_u32.into()));
                assert_eq!(window.rem_size(), 32_u32.into());
            });
            panel.update_in(visual, |panel, window, cx| {
                panel.transcript_focus.focus(window, cx);
            });
            draw(visual);

            for (keys, row_id) in [
                ("end up", "live-turn-system-96000"),
                ("up up", "live-turn-system-64000"),
                ("home", "live-turn-mic-0"),
                ("end", "live-turn-mic-112000"),
            ] {
                visual.simulate_keystrokes(keys);
                draw(visual);
                assert_live_row_outline(visual, theme, row_id);
            }

            visual.simulate_keystrokes("up");
            draw(visual);
            let viewport = visual.debug_bounds("live-transcript-viewport").unwrap();
            visual.simulate_keystrokes("shift-f10");
            draw(visual);
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| { node.role == "Menu" && node.name.starts_with("Line at ") })
            );
            assert!(tree.all("live-show-latest").is_empty());
            assert_eq!(
                visual.debug_bounds("live-transcript-viewport"),
                Some(viewport)
            );
            assert_inside(
                visual.debug_bounds("kit-menu").unwrap(),
                visual.debug_bounds("recording-panel").unwrap(),
            );
            visual.simulate_keystrokes("escape");
            draw(visual);
            assert_eq!(
                visual
                    .debug_bounds("live-transcript-viewport")
                    .unwrap()
                    .size,
                viewport.size
            );
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(!tree.all("live-show-latest").is_empty());
            assert_live_row_outline(visual, theme, "live-turn-system-96000");
        }
    }

    fn assert_live_row_outline(
        visual: &mut gpui::VisualTestContext,
        theme: broscribe_core::config::ThemeChoice,
        row_id: &'static str,
    ) {
        let row = visual.debug_bounds(row_id).expect(row_id);
        visual.update(|window, cx| {
            let row = row.scale(window.scale_factor());
            let colour = cx.theme().list_active_border;
            // GPUI splits a transparent border into bands. Their combined
            // masks show which edges actually make it to the renderer.
            let shown = window
                .painted_quads()
                .into_iter()
                .filter(|quad| {
                    quad.bounds == row
                        && quad.border_color == colour
                        && quad.border_widths.top.0 > 0.
                        && quad.background.as_solid().is_some_and(|fill| fill.a == 0.)
                })
                .map(|quad| quad.bounds.intersect(&quad.content_mask.bounds))
                .reduce(|shown, band| shown.union(&band))
                .unwrap_or_else(|| panic!("{theme:?}: no outline for {row_id} at {row:?}"));
            assert_eq!(shown, row, "{theme:?}: {row_id} outline is clipped",);
        });
    }

    #[gpui::test]
    fn largest_recording_window_reveals_note_below_the_entire_roster(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::draw;
        use broscribe_core::config::{ReadingSize, ThemeChoice};
        use gpui::Focusable as _;

        for theme in [ThemeChoice::Light, ThemeChoice::Dark] {
            let h = Harness::new(cx);
            live_agent(&h, |_| Ok(json!({})));
            h.event(
                cx,
                recording_with("s1", |recording| {
                    recording.observed_roster =
                        ["Synthetic Pat", "Synthetic Quinn", "Synthetic Ray"]
                            .map(|name| member(name, None))
                            .into();
                }),
            );
            let (panel, visual) = h.rooted(cx, ReadingSize::Largest);
            visual.update(|_, cx| crate::ui::theme::apply_theme_choice(theme, cx));
            panel.update_in(visual, |panel, window, cx| {
                panel.focus_note("s1", window, cx);
            });
            visual.update(|window, cx| window.simulate_next_frame(cx));
            draw(visual);
            panel.update_in(visual, |panel, window, cx| {
                assert!(
                    panel
                        .drafts
                        .note
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
            let viewport = visual.debug_bounds("live-page-scroll").unwrap();
            let footer = visual.debug_bounds("panel-recording-footer").unwrap();
            assert_inside(footer, viewport);
            for id in [
                "dock-person-card-0",
                "dock-person-card-1",
                "dock-person-card-2",
            ] {
                let card = visual.debug_bounds(id).expect(id);
                assert_inside(card, viewport);
                assert!(
                    card.bottom() <= footer.top(),
                    "{card:?} overlaps {footer:?}"
                );
            }
            for id in ["panel-note-field", "panel-bookmark"] {
                assert_inside(visual.debug_bounds(id).expect(id), footer);
            }
        }
    }

    fn check_live_row_and_jump_at_largest(cx: &mut TestAppContext, check_ring: bool) {
        use crate::ui::kit::dialog_gate::draw;

        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        let visual = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        crate::ui::kit::resize(visual, 1440., 900.);
        set_largest_text(visual);
        for n in 2..12 {
            h.event(visual, live_event(live_turn(
                &format!("mic-{}", n * 16_000), 1, "suggested",
                json!({
                    "voice": 2, "suggestion": {
                        "person": {"person_id": "p1", "name": "Synthetic Ana"}, "source": "session"
                    },
                    "text": "This synthetic transcript line should wrap inside the recording panel."
                }),
            )));
        }
        let assert_clear = |visual: &mut gpui::VisualTestContext| {
            let viewport = visual.debug_bounds("live-transcript-viewport").unwrap();
            let row = visual.debug_bounds("live-turn-mic-128000").unwrap();
            let jump = visual
                .debug_bounds("live-jump-footer")
                .expect("Jump to latest while reading an earlier row");
            // A wrapped line can be taller than a short panel's viewport.
            // In that case the line should occupy the entire viewport.
            let visible = row.bottom().min(viewport.bottom()) - row.top().max(viewport.top());
            let inset = crate::ui::kit::RING_OUTSET;
            if check_ring && row.size.height + inset * 2. <= viewport.size.height {
                assert!(row.top() >= viewport.top() + inset);
                assert!(
                    row.bottom() + inset <= viewport.bottom(),
                    "the focused row needs ring clearance from the viewport bottom: {row:?} in {viewport:?}"
                );
            } else {
                assert!(visible >= row.size.height.min(viewport.size.height) - inset * 2.);
            }
            assert!(
                viewport.bottom() <= jump.top(),
                "{viewport:?} overlaps {jump:?}"
            );
        };
        for (width, height) in [(1440., 900.), (720., 712.)] {
            crate::ui::kit::resize(visual, width, height);
            draw(visual);
            h.act(visual, |panel, window, cx| {
                panel.transcript_focus.focus(window, cx)
            });
            visual.simulate_keystrokes("end up up up up");
            draw(visual);
            visual.simulate_keystrokes("down");
            draw(visual);
            reveal_short_panel(&h, visual, "live-transcript");
            assert_clear(visual);
            visual.simulate_keystrokes("shift-f10");
            draw(visual);
            assert!(
                h.window
                    .update(visual, |panel, _, _| panel.transcript_menu.is_some())
                    .unwrap()
            );
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            if !tree.all("live-show-latest").is_empty() {
                let menu = visual.debug_bounds("kit-menu").unwrap();
                let jump = visual.update(|window, _| {
                    gpui::base::test_support::snapshots(window)
                        .into_iter()
                        .find(|node| node.label() == Some("Jump to latest"))
                        .unwrap()
                        .bounds()
                });
                assert!(
                    !menu.intersects(&jump),
                    "{menu:?} covers Jump to latest {jump:?}"
                );
            }
            visual.simulate_keystrokes("escape");
            draw(visual);
            assert_clear(visual);
            if !check_ring {
                let row = visual.debug_bounds("live-turn-mic-128000").unwrap();
                let viewport = visual.debug_bounds("live-transcript-viewport").unwrap();
                let point = row.intersect(&viewport).center();
                visual.simulate_mouse_down(point, gpui::MouseButton::Right, Default::default());
                visual.simulate_mouse_up(point, gpui::MouseButton::Right, Default::default());
                let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "Menu" && node.name.starts_with("Line at "))
                );
                assert!(tree.all("live-show-latest").is_empty());
                visual.simulate_keystrokes("escape");
                let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
                assert!(!tree.all("live-show-latest").is_empty());
            }
        }
    }

    #[gpui::test]
    fn live_transcript_follows_new_lines_and_holds_still_for_reading_and_naming(
        cx: &mut TestAppContext,
    ) {
        use crate::views::person_picker::TypedName;
        use gpui::{ScrollDelta, ScrollEvent, VisualTestContext, point};
        let h = Harness::new(cx);
        live_agent(&h, |_| Err(refusal("synthetic refusal (stale_revision)")));
        h.event(cx, recording("s1"));
        let mut vcx = VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(900.)));
        let id = |n: u64| format!("mic-{}", 64_000 * (n + 1));
        let line = |n: u64| live_turn(&id(n), 1, "preview", json!({}));
        for n in 0..40 {
            h.event(&mut vcx, live_event(line(n)));
        }
        let list = h
            .window
            .update(&mut vcx, |v, _, _| v.transcript.clone())
            .unwrap();
        // The newest line is in view, and each new one comes into view.
        assert!(list.is_following_tail());
        assert!(in_view(&mut vcx, "live-turn-mic-2560000"));
        assert!(!in_view(&mut vcx, "live-turn-mic-64000"));
        h.event(&mut vcx, live_event(line(40)));
        assert!(in_view(&mut vcx, "live-turn-mic-2624000"));

        // Scrolled up to read earlier lines: new lines never move the view.
        let center = vcx.debug_bounds("live-transcript").unwrap().center();
        let wheel = |dy: f32| ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
            ..Default::default()
        };
        vcx.simulate_event(wheel(300.));
        assert!(!list.is_following_tail());
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("live-show-latest")),
            ("Button", "Jump to latest")
        );
        let reading = list.logical_scroll_top();
        for n in 41..45 {
            h.event(&mut vcx, live_event(line(n)));
        }
        assert_eq!(list.logical_scroll_top(), reading);
        assert!(!in_view(&mut vcx, "live-turn-mic-2880000"));
        // Back at the bottom, it follows again.
        crate::ui::kit::dialog_gate::click(&mut vcx, "live-show-latest", Role::Button);
        h.event(&mut vcx, live_event(line(45)));
        assert!(list.is_following_tail());
        assert!(in_view(&mut vcx, "live-turn-mic-2944000"));

        // Naming a line in view: nothing scrolls while the picker is open,
        // and the row, the typed name and the focus stay.
        let named = id(44);
        assert!(in_view(&mut vcx, "live-turn-mic-2880000"));
        h.act(&mut vcx, |view, window, cx| {
            act_on_live_turn(view, &named, LiveAction::Name, window, cx)
        });
        let picker = h
            .window
            .update(&mut vcx, |v, _, _| v.live_picker().cloned())
            .unwrap()
            .expect("the picker is open");
        h.act(&mut vcx, |_, window, cx| {
            picker.update(cx, |p, cx| p.set_query("Synthetic Newcomer", window, cx))
        });
        assert!(!list.is_following_tail());
        let held = list.logical_scroll_top();
        for n in 46..50 {
            h.event(&mut vcx, live_event(line(n)));
        }
        assert_eq!(list.logical_scroll_top(), held);
        assert!(in_view(&mut vcx, "live-turn-mic-2880000"));
        assert!(!in_view(&mut vcx, "live-turn-mic-3200000"));
        let still_open = |vcx: &mut VisualTestContext| {
            h.window
                .update(vcx, |v, window, cx| {
                    let open = v.live_picker().expect("the picker stays open");
                    assert_eq!(open, &picker);
                    assert_eq!(
                        open.read(cx).typed(),
                        TypedName::Offer("Synthetic Newcomer".into())
                    );
                    assert!(open.read(cx).search_focused(window, cx));
                })
                .unwrap()
        };
        still_open(&mut vcx);

        // Rows dropped above (a fresh snapshot without the oldest lines)
        // keep the row at the top and the picker's row: a name still goes to
        // exactly the line it was opened on.
        let top = |vcx: &mut VisualTestContext| {
            h.window
                .update(vcx, |v, _, _| {
                    v.transcript_rows[v.transcript.logical_scroll_top().item_ix]
                        .key
                        .clone()
                })
                .unwrap()
        };
        let first_shown = top(&mut vcx);
        let first_index = (0..50)
            .find(|index| first_shown == RowKey::Turn(id(*index)))
            .unwrap();
        let drop_before = first_index.min(10);
        assert!(
            drop_before > 0,
            "the fixture must drop rows above the visible anchor"
        );
        let survivors: Vec<Value> = (drop_before..50).map(&line).collect();
        h.agent.answer(move |call| match call {
            Call::RecordLive { session_id } => Ok(json!({
                "session_id": session_id,
                "identity": { "status": { "state": "ready" }, "epoch": 1 },
                "evidence": "ev1",
                "turns": survivors.clone()
            })),
            _ => Err(refusal("synthetic refusal (stale_revision)")),
        });
        h.event(&mut vcx, Event::Lagged { dropped: 1 });
        assert_eq!(
            turns(&h, &mut vcx).first().map(|t| t.turn_id.clone()),
            Some(id(drop_before)),
            "the oldest rows are gone"
        );
        assert_eq!(top(&mut vcx), first_shown, "the same row stays at the top");
        assert!(in_view(&mut vcx, "live-turn-mic-2880000"));
        still_open(&mut vcx);
        h.act(&mut vcx, |_, _, cx| {
            picker.update(cx, |p, cx| p.use_typed(cx))
        });
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordLiveAttribute(p))
                if p.turn_id == named && p.person_ref.as_deref() == Some("Synthetic Newcomer")
        ));
        // The picker closed; it was following when it opened, so it follows
        // again.
        assert!(list.is_following_tail());
        h.event(&mut vcx, live_event(line(50)));
        assert!(in_view(&mut vcx, "live-turn-mic-3264000"));

        // A picker opened while reading earlier lines: closing it leaves the
        // view where it was.
        vcx.simulate_event(wheel(300.));
        let reading = list.logical_scroll_top();
        let RowKey::Turn(row) = top(&mut vcx) else {
            panic!("a live row at the top");
        };
        h.act(&mut vcx, |view, window, cx| {
            act_on_live_turn(view, &row, LiveAction::Name, window, cx)
        });
        h.act(&mut vcx, |view, window, cx| {
            view.cancel_live_naming(window, cx)
        });
        assert!(!list.is_following_tail());
        assert_eq!(list.logical_scroll_top(), reading);
    }

    // ---- drafts, sessions, bounded rows, health and saving states ----

    fn recording_with(session: &str, change: impl FnOnce(&mut RecordingState)) -> Event {
        let Event::State(mut state) = recording(session) else {
            unreachable!()
        };
        change(state.recording.as_mut().unwrap());
        Event::State(state)
    }

    #[gpui::test]
    fn drafts_typed_while_a_request_is_in_flight_survive_its_answer(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.agent.answer(|call| match call {
            Call::RecordTag { .. } => Ok(json!({"session_id": "s1", "tags": ["kept", "alpha"]})),
            _ => Ok(json!({})),
        });
        // The note is sent; the user goes on typing before the answer.
        h.type_into(cx, |v| v.drafts.note.clone(), "Synthetic first note");
        h.window
            .update(cx, |view, window, cx| {
                view.submit_note("s1", window, cx);
                view.drafts.note.update(cx, |input, cx| {
                    input.set_value("Synthetic second note", window, cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert!(matches!(
            h.status(cx, Control::Note),
            Some(ControlStatus::Done { .. })
        ));
        assert_eq!(
            h.value(cx, |v| v.drafts.note.clone()),
            "Synthetic second note"
        );
        // The same for tags.
        h.type_into(cx, |v| v.drafts.tag.clone(), "alpha");
        h.window
            .update(cx, |view, window, cx| {
                view.submit_tags("s1", window, cx);
                view.drafts
                    .tag
                    .update(cx, |input, cx| input.set_value("beta", window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(h.value(cx, |v| v.drafts.tag.clone()), "beta");
        let tags = h.window.update(cx, |v, _, cx| v.shown_tags(cx)).unwrap();
        assert_eq!(tags, ["kept", "alpha"]);
        // A draft left exactly as sent is cleared once accepted.
        h.act(cx, |view, window, cx| view.submit_note("s1", window, cx));
        assert_eq!(h.value(cx, |v| v.drafts.note.clone()), "");
    }

    #[gpui::test]
    fn a_new_recording_resets_its_language_and_drafts(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(
            cx,
            recording_with("s1", |r| r.language = Some("pt-BR".into())),
        );
        let language = |cx: &mut TestAppContext| {
            h.window
                .update(cx, |panel, _, cx| panel.shown_language(cx).to_owned())
                .unwrap()
        };
        assert_eq!(language(cx), "pt-BR");
        h.event(cx, recording_with("s1", |r| r.language = Some("es".into())));
        assert_eq!(language(cx), "es");
        h.type_into(cx, |v| v.drafts.note.clone(), "Synthetic note");
        h.type_into(cx, |v| v.drafts.tag.clone(), "synthetic-tag");
        // The next recording starts from its own language and empty drafts.
        h.event(cx, recording_with("s2", |r| r.language = Some("en".into())));
        assert_eq!(language(cx), "en");
        assert_eq!(h.value(cx, |v| v.drafts.note.clone()), "");
        assert_eq!(h.value(cx, |v| v.drafts.tag.clone()), "");
        // Untouched, the field follows a change made elsewhere.
        h.event(cx, recording_with("s2", |r| r.language = Some("de".into())));
        assert_eq!(language(cx), "de");
    }

    #[test]
    fn meters_never_move_the_transcript_and_dropped_rows_never_return() {
        let mut model = PanelModel::default();
        let now = Instant::now();
        model.apply(&recording("s1"), now);
        let before = (model.revision(), model.rows_revision());
        for ms in [0, 50, 120] {
            model.apply(
                &Event::Meters {
                    me_dbfs: -10. - ms as f32 / 10.,
                    others_dbfs: -20.,
                },
                now + Duration::from_millis(ms),
            );
        }
        model.flush_meters(now + Duration::from_millis(400));
        assert_eq!((model.revision(), model.rows_revision()), before);
        // The agent keeps its newest turns only, and so does the panel.
        let turn = |n: usize| -> LiveTurn {
            serde_json::from_value(live_turn(
                &format!("mic-{}", 16_000 * (n + 1)),
                1,
                "preview",
                json!({}),
            ))
            .unwrap()
        };
        let max = live_turns_max();
        for n in 0..=max {
            assert!(model.upsert_turn(turn(n)));
        }
        assert_eq!(model.turns.len(), max);
        assert!(model.turn(&turn(0).turn_id).is_none());
        assert_eq!(model.turns[0].turn_id, turn(1).turn_id);
        // A late answer about the dropped row never brings it back.
        let mut late = turn(0);
        late.revision = 5;
        assert!(!model.replace_turn(late));
        assert!(model.turn(&turn(0).turn_id).is_none());
        // Capture warnings belong to the recording they were sent for.
        let disk_low = CaptureWarning::DiskLow {
            free_bytes: 900_000_000,
            headroom_s: 1_800.,
            stop_below_bytes: 500_000_000,
            stop_below_s: 600.,
        };
        assert!(!model.apply(
            &Event::CaptureWarning {
                session_id: "s0".into(),
                warning: disk_low.clone(),
            },
            now
        ));
        assert!(model.apply(
            &Event::CaptureWarning {
                session_id: "s1".into(),
                warning: disk_low.clone(),
            },
            now
        ));
        assert_eq!(model.capture_warnings().collect::<Vec<_>>(), [&disk_low]);
        // A state whose disk is fine again ends the disk warning.
        model.apply(
            &recording_with("s1", |r| {
                r.health.disk = Some(DiskHealth {
                    free_bytes: 50_000_000_000,
                    headroom_s: 90_000.,
                    level: DiskLevel::Ok,
                })
            }),
            now,
        );
        assert_eq!(model.capture_warnings().count(), 0);
    }

    /// The answer to a naming can overtake a snapshot asked for before it.
    #[test]
    fn a_late_snapshot_keeps_a_name_just_given() {
        let turn = |id: &str, revision: u64| -> LiveTurn {
            serde_json::from_value(live_turn(id, revision, "preview", json!({}))).unwrap()
        };
        // What happens while a snapshot is on its way, then the rows after it.
        let answer = |model: &mut PanelModel, news: Vec<LiveTurn>, turns: Vec<LiveTurn>| {
            model.want_snapshot();
            model.take_snapshot_request().unwrap();
            for turn in news {
                assert!(model.replace_turn(turn.clone()) || model.upsert_turn(turn));
            }
            let snapshot = LiveSnapshot {
                session_id: "s1".into(),
                track_pauses: vec![],
                identity: LiveIdentityState {
                    status: LiveIdentityStatus::Ready,
                    epoch: 1,
                },
                evidence: String::new(),
                turns,
            };
            model.apply_snapshot("s1", Some(snapshot));
            let rows = model.turns.iter();
            rows.map(|t| (t.turn_id.clone(), t.revision))
                .collect::<Vec<_>>()
        };
        let row = |id: &str, revision: u64| (id.to_owned(), revision);
        let mut model = PanelModel::default();
        model.apply(&recording("s1"), Instant::now());
        assert_eq!(
            answer(
                &mut model,
                vec![turn("mic-0", 2), turn("mic-32000", 1)],
                vec![turn("mic-16000", 1)]
            ),
            [row("mic-16000", 1), row("mic-32000", 1)],
            "an old row the agent dropped before this panel had any, and a new one"
        );
        model.upsert_turn(turn("mic-0", 1));
        for (named, snapshot, rows, why) in [
            (
                2,
                vec![turn("mic-0", 1), turn("mic-16000", 1)],
                vec![row("mic-0", 2), row("mic-16000", 1)],
                "the name is newer than the snapshot",
            ),
            (
                3,
                vec![turn("mic-0", 4), turn("mic-16000", 1)],
                vec![row("mic-0", 4), row("mic-16000", 1)],
                "the snapshot is newer than the name",
            ),
            (
                5,
                vec![turn("mic-16000", 1)],
                vec![row("mic-16000", 1)],
                "the agent dropped the row",
            ),
        ] {
            let named = vec![turn("mic-0", named)];
            assert_eq!(answer(&mut model, named, snapshot), rows, "{why}");
        }
    }

    #[gpui::test]
    fn a_naming_picker_on_a_row_that_leaves_the_preview_closes_without_naming(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::RecordLive { session_id } => Ok(json!({
                "session_id": session_id,
                "identity": { "status": { "state": "ready" }, "epoch": 1 },
                "evidence": "ev1",
                "turns": []
            })),
            _ => Err(refusal("synthetic refusal (stale_turn)")),
        });
        h.event(cx, recording("s1"));
        let id = |n: usize| format!("mic-{}", 64_000 * (n + 1));
        let max = live_turns_max();
        for n in 0..max {
            h.daemon.update(cx, |d, cx| {
                d.received(live_event(live_turn(&id(n), 1, "preview", json!({}))), cx)
            });
        }
        cx.run_until_parked();
        let oldest = id(0);
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, &oldest, LiveAction::Name, window, cx)
        });
        assert!(
            h.window
                .update(cx, |v, _, _| v.live_picker().is_some())
                .unwrap()
        );
        // One more line: the agent drops its oldest, the panel too.
        h.event(cx, live_event(live_turn(&id(max), 1, "preview", json!({}))));
        assert_eq!(turns(&h, cx).len(), max);
        assert!(
            h.window
                .update(cx, |v, _, _| v.live_picker().is_none())
                .unwrap()
        );
        let (gone, neighbour) = h
            .window
            .update(cx, |v, _, _| {
                (
                    v.live_status("s1", &id(0)).cloned(),
                    v.live_status("s1", &id(1)).cloned(),
                )
            })
            .unwrap();
        assert!(matches!(
            gone,
            Some(ControlStatus::Failed(text)) if text.text_in(Locale::EnUs).contains("left the live preview")
        ));
        assert_eq!(neighbour, None, "never shown on another row");
        assert!(
            h.agent
                .calls()
                .iter()
                .all(|c| !matches!(c, Call::RecordLiveAttribute(_))),
            "nothing was named"
        );
    }

    /// The two tracks close their lines independently, so the agent
    /// publishes them out of time order, and `record.live` lists them in
    /// that order: the order the agent drops them in at its bound. After a
    /// resync the panel drops exactly the line the agent drops, still shows
    /// time order, and a picker on the earliest line (which the agent keeps)
    /// stays open and names that line as shown.
    #[gpui::test]
    fn after_a_resync_the_panel_drops_what_the_agent_drops(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let max = live_turns_max();
        assert_eq!(max, 200);
        // Each system line is published before the mic line that started
        // 10 s earlier (the longer mic speech closed later).
        let id = |k: usize| {
            let pair = (k / 2) as u64 * 20 * 16_000;
            if k.is_multiple_of(2) {
                format!("system-{}", pair + 160_000)
            } else {
                format!("mic-{pair}")
            }
        };
        let published: Vec<Value> = (0..max)
            .map(|k| live_turn(&id(k), 1, "preview", json!({})))
            .collect();
        h.agent.answer(move |call| match call {
            Call::RecordLive { session_id } => Ok(json!({
                "session_id": session_id,
                "identity": { "status": { "state": "ready" }, "epoch": 1 },
                "evidence": "ev1",
                "turns": published.clone(),
            })),
            _ => Err(refusal("synthetic refusal (stale_turn)")),
        });
        // This fixture represents a current agent. Track reconciliation
        // for legacy agents has its own tests.
        h.event(
            cx,
            recording_with("s1", |recording| {
                for track in &mut recording.health.tracks {
                    track.revision = Some(0);
                }
            }),
        );
        h.event(cx, Event::Lagged { dropped: 3 });
        assert_eq!(h.agent.snapshots(), ["s1", "s1"]);
        let shown = turns(&h, cx);
        assert_eq!(shown.len(), max);
        assert_eq!(
            [shown[0].turn_id.as_str(), shown[1].turn_id.as_str()],
            ["mic-0", "system-160000"],
            "shown in time order"
        );
        h.act(cx, |view, window, cx| {
            act_on_live_turn(view, "mic-0", LiveAction::Name, window, cx)
        });

        // The next line: the agent drops its first publication, the system
        // line at 10 s, and keeps the mic line at 0 s.
        h.event(cx, live_event(live_turn(&id(max), 1, "preview", json!({}))));
        let shown = turns(&h, cx);
        let mut held: Vec<&str> = shown.iter().map(|t| t.turn_id.as_str()).collect();
        held.sort_unstable();
        let agent: Vec<String> = (1..=max).map(id).collect();
        let mut agent: Vec<&str> = agent.iter().map(String::as_str).collect();
        agent.sort_unstable();
        assert_eq!(held, agent);
        assert_eq!(shown[0].turn_id, "mic-0");
        assert!(shown.iter().all(|t| t.turn_id != "system-160000"));
        assert!(
            h.window
                .update(cx, |v, _, _| v.live_picker().is_some())
                .unwrap(),
            "the kept line's picker stays open"
        );
        assert_eq!(
            h.window
                .update(cx, |v, _, _| v.live_status("s1", "mic-0").cloned())
                .unwrap(),
            None
        );
        let picker = h
            .window
            .update(cx, |v, _, _| v.live_picker().cloned())
            .unwrap()
            .unwrap();
        h.act(cx, |_, window, cx| {
            picker.update(cx, |p, cx| p.set_query("Synthetic Newcomer", window, cx))
        });
        h.act(cx, |_, _, cx| picker.update(cx, |p, cx| p.use_typed(cx)));
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordLiveAttribute(p)] if p.action == LiveAction::Name
                && (p.session_id.as_str(), p.turn_id.as_str(), p.revision, p.epoch, p.evidence.as_str())
                    == ("s1", "mic-0", 1, 1, "ev1")
                && p.person_ref.as_deref() == Some("Synthetic Newcomer")
        ));
    }

    #[test]
    fn recording_health_and_saving_states_are_told_apart() {
        let loading = PreviewState::Loading {
            model: Some("synthetic-asr".into()),
            elapsed_ms: 12_400,
        };
        let loading = preview_notice_in(Locale::EnUs, &loading).unwrap();
        assert!(loading.contains("Loading the live transcription model"));
        assert!(!loading.contains("synthetic-asr") && !loading.contains("12"));
        assert_eq!(
            preview_notice_in(
                Locale::EnUs,
                &PreviewState::Ready {
                    model: "synthetic-asr".into()
                }
            ),
            None
        );
        let gone = preview_notice_in(
            Locale::EnUs,
            &PreviewState::Unavailable {
                reason: WorkerProblem::LoadTimeout,
            },
        )
        .unwrap();
        assert!(gone.contains("took too long to load") && gone.contains("Recording is unaffected"));
        let off = identity_notice_in(
            Locale::EnUs,
            &LiveIdentityState {
                status: LiveIdentityStatus::Disabled,
                epoch: 0,
            },
        )
        .unwrap();
        assert!(off.contains("off in Settings") && off.contains("live transcript go on"));
        // Skipped audio can be a changed chunk, which the meeting loses too.
        for locale in Locale::ALL {
            let status = LiveIdentityStatus::Behind;
            let behind = identity_notice_in(locale, &LiveIdentityState { status, epoch: 1 });
            let behind = behind.unwrap();
            for promise in ["ecording", "nregistrement", "ravação"] {
                assert!(!behind.contains(promise), "{behind}");
            }
        }
        assert!(
            reader_notice_in(
                Locale::EnUs,
                Some(&ReaderStatus::Degraded {
                    reason: broscribe_ipc::ReaderDegraded::Silent
                }),
                None,
                Some("Zoom")
            )
            .unwrap()
            .contains("can't read the Zoom window, so automatic stop uses the microphone only")
        );
        assert_eq!(reader_notice_in(Locale::EnUs, None, None, None), None);
        assert_eq!(
            reader_notice_in(Locale::EnUs, Some(&ReaderStatus::Reading), None, None),
            None
        );

        // The latest batch's diagnostics tell the causes of an unusable
        // call state apart; a whole, healthy batch adds nothing.
        let unusable = ReaderStatus::Degraded {
            reason: broscribe_ipc::ReaderDegraded::UnusableCallState,
        };
        let with = |health: ReaderHealth| {
            reader_notice_in(Locale::EnUs, Some(&unusable), Some(&health), None).unwrap()
        };
        let plain = reader_notice_in(Locale::EnUs, Some(&unusable), None, None).unwrap();
        assert_eq!(with(ReaderHealth::default()), plain);
        let capped = with(ReaderHealth {
            incomplete: Some(IncompleteReason::NodeCap),
            ..ReaderHealth::default()
        });
        let transient = with(ReaderHealth {
            incomplete: Some(IncompleteReason::Transient),
            consecutive_failures: 3,
            retry_after_s: Some(30.),
            ..ReaderHealth::default()
        });
        let manual = with(ReaderHealth {
            manual_accessibility: ManualAccessibility::Failed,
            ..ReaderHealth::default()
        });
        let distinct: BTreeSet<&String> = [&plain, &capped, &transient, &manual].into();
        assert_eq!(distinct.len(), 4, "{distinct:?}");
        assert!(
            transient.ends_with("The app is slow to answer. BroScribe keeps trying."),
            "{transient}"
        );
        // Diagnostics never turn a working or paused reader into a notice.
        let failing = ReaderHealth {
            incomplete: Some(IncompleteReason::Failed),
            ..ReaderHealth::default()
        };
        assert_eq!(
            reader_notice_in(
                Locale::EnUs,
                Some(&ReaderStatus::Reading),
                Some(&failing),
                None
            ),
            None
        );
        assert_ne!(
            preview_notice_in(
                Locale::EnUs,
                &PreviewState::Unavailable {
                    reason: WorkerProblem::ModelMissing
                }
            ),
            preview_notice_in(
                Locale::EnUs,
                &PreviewState::Unavailable {
                    reason: WorkerProblem::LoadTimeout
                }
            )
        );

        let (track, attention) = track_health_in(
            Locale::EnUs,
            &TrackHealth {
                track: Track::Mic,
                state: TrackState::Waiting,
                revision: None,
                dropped_frames: 480,
                failures: 2,
                last_error: Some("synthetic device unplugged".into()),
                retry_in_s: Some(4.),
            },
        );
        assert!(attention);
        assert!(track.contains("Trying again.") && track.contains("480 audio frames"));
        assert!(
            track.contains("lost its device. Trying again") && !track.contains("unplugged"),
            "{track}"
        );
        assert!(!track_health_in(Locale::EnUs, &TrackHealth::capturing(Track::System)).1);
        let (disk, attention) = disk_health_in(
            Locale::EnUs,
            &DiskHealth {
                free_bytes: 2_500_000_000,
                headroom_s: 5_400.,
                level: DiskLevel::Warning,
            },
        );
        assert!(attention);
        assert!(disk.contains("about 1 h 30 min") && disk.contains("before the disk fills"));

        let retrying = stopped_summary(
            &StoppedRecordingState::Retrying {
                attempts: 2,
                retry_in_s: 30,
                error: Some("worker crashed".into()),
            },
            false,
            false,
        );
        // The job's error is the pipeline's text for the log: an unknown
        // one is left out, never shown (WRT-04).
        assert_eq!(retrying, "Retrying…");
        assert_eq!(
            stopped_summary(
                &StoppedRecordingState::Retrying {
                    attempts: 0,
                    retry_in_s: 30,
                    error: None,
                },
                false,
                false,
            ),
            "Waiting to save"
        );
        assert_eq!(
            stopped_summary(&StoppedRecordingState::Failed { error: None }, false, false),
            "Couldn't transcribe"
        );
        assert_eq!(
            stopped_summary(&StoppedRecordingState::Queued { ahead: 0 }, false, false),
            "Starts next"
        );
        assert_eq!(
            stopped_summary(&StoppedRecordingState::Queued { ahead: 0 }, true, false),
            "Starts when 1 task finishes"
        );
        assert_eq!(
            stopped_summary(&StoppedRecordingState::Queued { ahead: 0 }, false, true),
            "Queued"
        );
        assert_eq!(
            stopped_summary(&StoppedRecordingState::Queued { ahead: 3 }, false, false),
            "Starts when 3 tasks finish"
        );
        assert!(
            stopped_summary(
                &StoppedRecordingState::Running {
                    fraction: Some(0.42)
                },
                false,
                false,
            )
            .contains("· 42%")
        );
        assert!(
            !stopped_summary(
                &StoppedRecordingState::Running { fraction: None },
                false,
                false,
            )
            .contains('%'),
            "no invented progress"
        );
        assert_eq!(live_review_notice_in(Locale::EnUs, 0), None);
        assert_eq!(
            live_review_notice_in(Locale::EnUs, 2).as_deref(),
            Some("Open the meeting to check 2 names you gave while recording.")
        );
    }

    #[gpui::test]
    fn only_a_failed_save_is_retried_and_only_by_choice(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let with_state = |state: Value| {
            daemon_state(
                None,
                json!([{ "session_id": "s1", "title": null, "tags": [],
                         "stopped_at": "2026-11-14T11:00:00Z", "state": state }]),
                json!([]),
            )
        };
        h.event(
            cx,
            with_state(json!({ "phase": "failed", "error": "worker crashed" })),
        );
        h.agent
            .answer(|_| Ok(json!({ "session_id": "s1", "job_id": "j-synthetic" })));
        h.act(cx, |view, window, cx| view.retry("s1".into(), window, cx));
        assert!(matches!(
            &h.agent.calls()[..],
            [Call::RecordRetry { session_id, .. }] if session_id == "s1"
        ));
        assert!(matches!(
            h.window
                .update(cx, |v, _, _| v
                    .session_status(Control::Retry, "s1")
                    .cloned())
                .unwrap(),
            Some(ControlStatus::Done { .. })
        ));
        // Running again: nothing to retry.
        h.event(cx, with_state(processing()));
        h.act(cx, |view, window, cx| view.retry("s1".into(), window, cx));
        assert_eq!(h.agent.calls().len(), 1);
    }

    /// WRT-04: a stopped recording that couldn't be saved says which of
    /// three it is, with its cause in words and never a code: an automatic
    /// retry (its attempt and countdown, no Retry), a manual one (Retry),
    /// and a damaged journal kept for repair (no Retry; the agent refuses
    /// it).
    #[gpui::test]
    fn a_failed_save_says_whether_it_retries_waits_for_retry_or_is_kept_for_repair(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        let with = |state: Value, issues: Value| {
            let Event::State(mut daemon) = daemon_state(
                None,
                json!([{ "session_id": "s1", "title": "Synthetic sync", "tags": [],
                         "stopped_at": "2026-11-14T11:00:00Z", "state": state }]),
                json!([]),
            ) else {
                unreachable!()
            };
            daemon.journal_issues = serde_json::from_value(issues).unwrap();
            Event::State(daemon)
        };
        let shown = |h: &Harness, cx: &mut TestAppContext| {
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            let named = h
                .window
                .update(cx, |view, window, cx| {
                    crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
                .unwrap();
            let find = |id: &str| {
                named
                    .iter()
                    .find(|(named, ..)| named == id)
                    .map(|(_, role, text)| (*role, text.clone()))
            };
            let retry = gpui::VisualTestContext::from_window(h.window.into(), cx)
                .debug_bounds("retry-s1")
                .is_some();
            (
                find("stopped-state-s1")
                    .or_else(|| find("stopped-state-s1-attempt-0"))
                    .or_else(|| find("stopped-state-s1-attempt-2")),
                find("retry-countdown-s1"),
                retry,
            )
        };

        // The agent tries again itself: attempt and countdown, no Retry.
        h.event(
            cx,
            with(
                json!({ "phase": "retrying", "attempts": 2, "retry_in_s": 30,
                        "error": "model missing: synthetic-asr" }),
                json!([]),
            ),
        );
        let (status, countdown, retry) = shown(&h, cx);
        assert_eq!(
            status,
            Some((
                Role::Status,
                "Couldn't transcribe. A speech model it needs isn't installed.".to_owned()
            ))
        );
        assert!(countdown.is_some_and(|(_, text)| text == "30 seconds"));
        assert!(!retry, "an automatic retry offers no Retry");

        // A journal the agent's next sweep recovers again (an issue that
        // may pass): its code is never shown.
        h.event(
            cx,
            with(
                json!({ "phase": "retrying", "attempts": 0, "retry_in_s": 60, "error": "io" }),
                json!([{ "session_id": "s1", "code": "io", "corrupt": false }]),
            ),
        );
        let (status, _, retry) = shown(&h, cx);
        let (_, text) = status.unwrap();
        assert_eq!(
            text,
            "Couldn't transcribe. BroScribe couldn't read or write a file."
        );
        assert!(
            !text.contains("io.") && !text.contains("attempt 0"),
            "{text}"
        );
        assert!(!retry);

        // Failed for good: Retry, which the agent is asked for.
        h.event(
            cx,
            with(
                json!({ "phase": "failed",
                        "error": "/synthetic/journal/s1/mic.wav: Input/output error (os error 5)" }),
                json!([]),
            ),
        );
        let (status, countdown, retry) = shown(&h, cx);
        assert_eq!(
            status,
            Some((Role::Alert, "Couldn't transcribe".to_owned()))
        );
        assert_eq!(countdown, None);
        assert!(retry, "a manual retry offers Retry");
        h.agent
            .answer(|_| Ok(json!({ "session_id": "s1", "job_id": "j-synthetic" })));
        h.act(cx, |view, window, cx| view.retry("s1".into(), window, cx));
        assert_eq!(h.agent.calls().len(), 1);

        // A damaged journal: kept for repair, no Retry, nothing asked.
        h.event(
            cx,
            with(
                json!({ "phase": "failed", "error": "schema" }),
                json!([{ "session_id": "s1", "code": "schema", "corrupt": true }]),
            ),
        );
        let (status, _, retry) = shown(&h, cx);
        let (role, text) = status.unwrap();
        assert_eq!(role, Role::Alert);
        assert_eq!(
            text,
            "Couldn't save the recording. Its files are damaged, so trying \
             again can't help. They're kept as they are for repair. Discard them only if you \
             don't need this recording."
        );
        assert!(!retry, "a journal kept for repair offers no Retry");
        h.act(cx, |view, window, cx| view.retry("s1".into(), window, cx));
        assert_eq!(
            h.agent.calls().len(),
            1,
            "nothing asks the agent to retry it"
        );
    }

    #[gpui::test]
    fn the_clock_ticks_only_while_something_counts(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let ticking = |h: &Harness, cx: &mut TestAppContext| {
            h.window.update(cx, |v, _, _| v.ticking()).unwrap()
        };
        assert!(!ticking(&h, cx), "idle");
        h.event(cx, recording("s1"));
        assert!(ticking(&h, cx), "recording");
        h.event(
            cx,
            recording_with("s1", |r| r.status = RecordingStatus::Paused),
        );
        assert!(!ticking(&h, cx), "paused");
        // An unsaved title keeps the panel open once the capture ends.
        h.type_into(cx, title_of("s1"), "Synthetic draft");
        h.event(
            cx,
            daemon_state(
                None,
                json!([{ "session_id": "s1", "title": null, "tags": [],
                         "stopped_at": "2026-11-14T11:00:00Z",
                         "state": { "phase": "retrying", "attempts": 1, "retry_in_s": 30 } }]),
                json!([]),
            ),
        );
        assert!(ticking(&h, cx), "a retry countdown");
        h.event(
            cx,
            daemon_state(None, json!([stopped_entry("s1", None)]), json!([])),
        );
        assert!(!ticking(&h, cx), "saving, nothing counts");
    }

    /// The active page uses the available height, including at the minimum size.
    #[gpui::test]
    fn a_short_panel_keeps_a_usable_live_viewport(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(
            cx,
            recording_with("s1", |r| {
                r.reader = Some(ReaderStatus::Refused {
                    refusal: broscribe_readers::ReaderStartRefusal::Untrusted,
                });
                r.health.tracks = [Track::Mic, Track::System]
                    .map(TrackHealth::capturing)
                    .into();
            }),
        );
        h.event(
            cx,
            live_event(live_turn("mic-160000", 1, "preview", json!({}))),
        );
        let mut vcx = VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(712.)));
        let transcript = vcx
            .debug_bounds("live-transcript")
            .expect("live transcript");
        let header = vcx.debug_bounds("panel-upper").expect("header");
        let footer = vcx
            .debug_bounds("panel-recording-footer")
            .expect("recording footer");
        assert!(header.bottom() <= transcript.top());
        assert!(transcript.size.height >= px(48.) && transcript.bottom() <= footer.top());
        let scroll = vcx
            .debug_bounds("live-page-scroll")
            .expect("default page viewport");
        assert_inside(transcript, scroll);

        let (width, height) = crate::ui_state::PANEL_MIN;
        vcx.simulate_resize(size(px(width), px(height)));
        reveal_short_panel(&h, &mut vcx, "live-transcript");
        let transcript = vcx
            .debug_bounds("live-transcript")
            .expect("live transcript at minimum size");
        let scroll = vcx
            .debug_bounds("live-page-scroll")
            .expect("short page viewport");
        assert!(transcript.size.height >= px(48.));
        assert_inside(transcript, scroll);

        set_largest_text(&mut vcx);
        vcx.simulate_resize(size(px(840.), px(712.)));
        reveal_short_panel(&h, &mut vcx, "live-transcript");
        let transcript = vcx
            .debug_bounds("live-transcript")
            .expect("large text live transcript");
        let scroll = vcx
            .debug_bounds("live-page-scroll")
            .expect("large text scroll viewport");
        assert!(transcript.size.height >= px(72.));
        assert_inside(transcript, scroll);
    }

    #[test]
    fn default_panel_width_follows_all_reading_sizes() {
        use broscribe_core::config::ReadingSize;
        let widths = ReadingSize::ALL.map(|reading| panel_size(reading, Some(2000.)).0);
        assert_eq!(widths, [367.5, 420., 525., 630., 840.]);
        assert_eq!(panel_size(ReadingSize::Largest, Some(1000.)), (500., 712.));
        assert_eq!(
            panel_size(ReadingSize::Small, Some(640.)).0,
            crate::ui_state::PANEL_MIN.0
        );
    }

    /// Round 16, self-attack (overflow More menus): the recording's More
    /// was a column of buttons (each a Tab stop, no name for the menu, its
    /// line a bare border). It is the kit's menu, named for its button,
    /// counted from 0 with a separator; Tab closes it on its button.
    #[gpui::test]
    fn recording_more_leaves_the_caption_visible_at_largest(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let h = Harness::new(cx);
        let mut active = recording("synthetic");
        if let Event::State(state) = &mut active {
            state.recording.as_mut().unwrap().title = Some("Synthetic telescope handoff".into());
        }
        h.event(cx, active);
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(720_u32.into(), 712_u32.into()));
        crate::ui::kit::use_text_size(vcx, broscribe_core::config::ReadingSize::Largest);
        draw(vcx);
        let caption = vcx.debug_bounds("panel-recording-facts").unwrap();
        click(vcx, "recording-more-button", Role::Button);
        draw(vcx);
        let menu = vcx.debug_bounds("kit-menu").expect("recording More menu");
        assert!(
            !menu.intersects(&caption),
            "menu at {menu:?} covers caption at {caption:?}"
        );
        crate::ui::kit::assert_menu_scrollbar_is_painted(vcx);
    }

    #[gpui::test]
    fn r16_recording_more_is_a_named_kit_menu(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let h = Harness::new(cx);
        h.event(cx, recording("synthetic"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(712.)));
        draw(vcx);
        click(vcx, "recording-more-button", Role::Button);
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.assert_menu("More recording actions"),
            [
                "Details",
                "Compact view",
                "Rename",
                "Process now",
                "About this window",
                "Discard"
            ]
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.role == "Splitter")
                .count(),
            1
        );
        vcx.simulate_keystrokes("tab");
        let focus = h
            .window
            .update(vcx, |panel, _, _| panel.more_focus.clone())
            .unwrap();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.nodes.iter().any(|node| node.role == "Menu"));
            assert!(
                focus.is_focused(window),
                "Tab closes the menu on its button"
            );
        });
    }

    #[gpui::test]
    fn recording_about_scrolls_and_escapes_to_more(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;
        use gpui::component::WindowExt as _;
        let h = Harness::new(cx);
        h.event(cx, recording("synthetic"));
        let (panel, visual) = kit::root_window(cx, 720., 712., |window, cx| {
            cx.new(|cx| {
                RecordingPanel::new(
                    h.daemon.clone(),
                    h.notifications.clone(),
                    h.state.clone(),
                    h.starter.clone(),
                    window,
                    cx,
                )
            })
        });
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        click(visual, "recording-more-button", Role::Button);
        visual.simulate_keystrokes("end up enter");
        visual.run_until_parked();
        assert!(kit::assert_text_region(
            visual,
            "About recording controls",
            "recording-about-body",
            "Recording controls help",
        ));
        let help = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(help.nodes.iter().any(|node| {
            node.name.contains("Show recording window")
                || node.description.contains("Show recording window")
        }));
        assert!(
            help.nodes
                .iter()
                .any(|node| node.name.contains("End") && node.name.contains("latest"))
        );
        assert!(help.nodes.iter().any(|node| {
            node.name.contains("Name the Speaking now line")
                || node.description.contains("Name the Speaking now line")
        }));
        visual.update(|_, cx| crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx));
        let help = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(help.read(help.find("close")), ("Button", "Fermer"));
        assert_eq!(
            help.read(help.find("recording-about-close")),
            ("Button", "Fermer")
        );
        let opener = panel.read_with(visual, |panel, _| panel.more_focus.clone());
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            assert!(opener.is_focused(window));
        });
    }

    #[gpui::test]
    fn active_panel_sections_follow_the_control_row_and_reset_for_the_next_session(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use gpui::Focusable as _;
        let h = Harness::new(cx);
        h.event(cx, recording("synthetic"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(712.)));
        draw(vcx);
        let tree =
            |vcx: &mut gpui::VisualTestContext| vcx.update(crate::ui::a11y_tree::draw_and_read);
        let initial = tree(vcx);
        initial.find("recording-visor");
        initial.find("panel-title-row");
        initial.find("panel-recording-footer");
        assert_eq!(
            initial.read(initial.find("panel-upper")),
            ("Group", "Recording")
        );
        assert!(initial.all("panel-attention").is_empty());
        assert!(initial.all("panel-details-heading").is_empty());
        h.window
            .update(vcx, |view, _, cx| {
                view.overlay_note = true;
                cx.notify();
            })
            .unwrap();
        assert!(tree(vcx).all("overlay-note").is_empty());
        let root = initial.find("recording-panel");
        let controls: Vec<_> = initial
            .subtree(root)
            .into_iter()
            .filter_map(|ix| {
                let node = &initial.nodes[ix];
                (node.role == "Button"
                    && [
                        "Pause",
                        "Bookmark",
                        "More recording actions",
                        "Stop and save",
                    ]
                    .contains(&node.name.as_str()))
                .then_some(node.name.as_str())
            })
            .collect();
        assert_eq!(
            controls,
            [
                "Pause",
                "Stop and save",
                "More recording actions",
                "Bookmark"
            ]
        );
        click(vcx, "recording-more-button", Role::Button);
        let more = tree(vcx);
        assert_eq!(more.read(more.find("panel-rename")), ("MenuItem", "Rename"));
        assert_eq!(
            more.read(more.find("panel-process")),
            ("MenuItem", "Process now")
        );
        // The kit menu says what Process now does under the command and
        // as its description.
        assert_eq!(
            more.nodes[more.find("panel-process")].description,
            "Make a draft transcript of what's recorded so far. Recording continues."
        );
        assert_eq!(
            more.read(more.find("panel-discard")),
            ("MenuItem", "Discard")
        );
        click(vcx, "panel-details", Role::MenuItem);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        draw(vcx);
        let details = tree(vcx);
        assert!(details.all("live-transcript").is_empty());
        assert_eq!(
            details.read(details.find("overlay-note")),
            (
                "Status",
                i18n::t_in(Locale::EnUs, Key::NotifyOverlayStandard)
            )
        );
        assert!(
            details
                .subtree(details.find("recording-panel-page-synthetic-false"))
                .contains(&details.find("overlay-note"))
        );
        let sections = [
            "panel-language-heading",
            "panel-people-heading",
            "panel-tags-heading",
            "panel-auto-stop-heading",
            "panel-capture-heading",
            "panel-other-heading",
        ];
        let headings: Vec<_> = details
            .subtree(details.find("recording-panel-page-synthetic-false"))
            .into_iter()
            .filter_map(|ix| details.nodes[ix].element_id.as_deref())
            .filter(|id| sections.contains(id))
            .collect();
        assert_eq!(headings, sections);
        for section in sections {
            details.assert_heading(section, 3);
        }
        details.assert_heading("panel-details-heading", 2);
        h.act(vcx, |panel, window, cx| {
            panel.drafts.tag.read(cx).focus_handle(cx).focus(window, cx);
            assert!(panel.details_focus.contains_focused(window, cx));
            assert!(!panel.details_back_focus.is_focused(window));
        });
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        assert!(!tree(vcx).all("live-transcript").is_empty());
        h.window
            .update(vcx, |panel, window, _| {
                assert!(panel.more_focus.is_focused(window));
            })
            .unwrap();
        click(vcx, "recording-more-button", Role::Button);
        click(vcx, "panel-rename", Role::MenuItem);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        draw(vcx);
        vcx.update(|window, cx| {
            let panel = window.root::<RecordingPanel>().unwrap().unwrap();
            let input = panel.read(cx).title_input("synthetic").unwrap();
            assert!(input.read(cx).focus_handle(cx).is_focused(window));
            input.update(cx, |input, cx| {
                input.set_value("Synthetic draft", window, cx)
            });
        });
        draw(vcx);
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        h.window
            .update(vcx, |view, window, cx| {
                let editor = &view.titles["synthetic"];
                assert!(!editor.revealed);
                assert_eq!(
                    editor.input.read(cx).value().as_str(),
                    editor.seen.as_deref().unwrap_or("")
                );
                assert!(view.more_focus.is_focused(window));
            })
            .unwrap();
        assert!(h.agent.calls().is_empty());
        h.daemon
            .update(vcx, |daemon, cx| daemon.received(recording("next"), cx));
        vcx.run_until_parked();
        assert!(!tree(vcx).all("live-transcript").is_empty());
    }

    #[gpui::test]
    fn stopped_rename_reveals_and_edits_only_its_own_row(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use gpui::Focusable as _;
        let h = Harness::new(cx);
        h.event(
            cx,
            daemon_state(
                None,
                json!([
                    stopped_entry("first", Some("Synthetic first")),
                    stopped_entry("second", Some("Synthetic second")),
                ]),
                json!([]),
            ),
        );
        h.agent.answer(|_| Ok(json!({"status": "saved"})));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(480.), px(900.)));
        draw(vcx);
        assert!(
            !h.window
                .update(vcx, |view, _, _| view.titles["second"].revealed)
                .unwrap()
        );
        click(vcx, "rename-second", Role::Button);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        draw(vcx);
        vcx.simulate_keystrokes("escape");
        draw(vcx);
        h.window
            .update(vcx, |view, window, _| {
                let editor = &view.titles["second"];
                assert!(!editor.revealed);
                assert!(editor.rename_focus.is_focused(window));
            })
            .unwrap();
        click(vcx, "rename-second", Role::Button);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        draw(vcx);
        h.window
            .update(vcx, |view, window, cx| {
                let editor = &view.titles["second"];
                assert!(editor.revealed && !view.titles["first"].revealed);
                assert!(editor.input.read(cx).focus_handle(cx).is_focused(window));
                editor.input.update(cx, |input, cx| {
                    input.set_value("Synthetic renamed", window, cx)
                });
            })
            .unwrap();
        click(vcx, "panel-title-second", Role::Button);
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordTitle { session_id, title, .. }]
            if session_id == "second" && title == "Synthetic renamed")
        );
    }

    #[gpui::test]
    fn explicit_panel_focus_prioritizes_grace_then_pause_without_activating_automatically(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        for (event, urgent) in [
            (recording("synthetic"), false),
            (recording_auto("synthetic", pending_stop(1)), true),
        ] {
            h.event(cx, event);
            let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
            let expected = h
                .window
                .update(vcx, |panel, window, cx| {
                    window.blur(cx);
                    focus_from_command(window, PanelReason::Automatic, cx.weak_entity());
                    if urgent {
                        panel.urgent_control.clone()
                    } else {
                        panel.first_control.clone()
                    }
                })
                .unwrap();
            crate::ui::kit::dialog_gate::draw(vcx);
            vcx.update(|window, cx| assert!(window.focused(cx).is_none()));
            h.window
                .update(vcx, |_, window, cx| {
                    focus_from_command(window, PanelReason::Command, cx.weak_entity())
                })
                .unwrap();
            vcx.update(|window, cx| window.simulate_next_frame(cx));
            crate::ui::kit::dialog_gate::draw(vcx);
            vcx.update(|window, _| assert!(expected.is_focused(window)));
        }
    }

    /// UI34: a meter flush redraws the panel (its levels) but reuses the
    /// drawn transcript. A new or revised line redraws it, while typing in
    /// the naming popover changes only the picker.
    #[gpui::test]
    fn meters_redraw_the_panel_but_never_the_transcript(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;
        let h = Harness::new(cx);
        live_agent(&h, |_| Ok(json!({})));
        h.event(cx, recording("s1"));
        let mut vcx = VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(2000.)));
        let counts = |vcx: &mut VisualTestContext| {
            h.window
                .update(vcx, |v, _, cx| v.render_counts(cx))
                .unwrap()
        };
        let meters = h.daemon.read_with(&vcx, |d, _| d.meters().clone());
        let (panel, transcript) = counts(&mut vcx);
        assert!(transcript > 0, "the transcript was drawn");
        h.event(
            &mut vcx,
            Event::Meters {
                me_dbfs: -20.,
                others_dbfs: -30.,
            },
        );
        assert_eq!(meters.read_with(&vcx, |m, _| m.levels()), [-20, -30]);
        let after_meters = counts(&mut vcx);
        assert!(after_meters.0 > panel, "the levels were drawn");
        assert_eq!(after_meters.1, transcript, "the transcript was reused");

        // A new line draws the transcript again.
        h.event(
            &mut vcx,
            live_event(live_turn("mic-160000", 1, "preview", json!({}))),
        );
        let after_line = counts(&mut vcx);
        assert!(after_line.1 > after_meters.1);

        // The naming layer is outside the cached transcript.
        h.act(&mut vcx, |view, window, cx| {
            act_on_live_turn(view, "mic-160000", LiveAction::Name, window, cx)
        });
        let picker = h
            .window
            .update(&mut vcx, |v, _, _| v.live_picker().cloned())
            .unwrap()
            .expect("the picker is open");
        let opened = counts(&mut vcx);
        h.act(&mut vcx, |_, window, cx| {
            picker.update(cx, |p, cx| p.set_query("Synthetic", window, cx))
        });
        let typed = counts(&mut vcx);
        assert_eq!(typed.1, opened.1);

        // Meters still never redraw it, picker open or not.
        std::thread::sleep(Duration::from_millis(110));
        h.event(
            &mut vcx,
            Event::Meters {
                me_dbfs: -10.,
                others_dbfs: -40.,
            },
        );
        assert_eq!(meters.read_with(&vcx, |m, _| m.levels()), [-10, -40]);
        let last = counts(&mut vcx);
        assert!(last.0 > typed.0);
        assert_eq!(last.1, typed.1);
    }

    #[gpui::test]
    fn the_panel_names_idle_active_paused_and_stopped_text(cx: &mut TestAppContext) {
        let mut harness = Harness::new(cx);
        let named = |harness: &Harness, cx: &mut TestAppContext| {
            harness
                .window
                .update(cx, |view, window, cx| {
                    crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
                .unwrap()
        };
        let assert_line = |lines: &[(String, Role, String)], id, role, text| {
            assert!(
                lines.iter().any(|(actual_id, actual_role, actual_text)| {
                    actual_id == id && *actual_role == role && actual_text == text
                }),
                "missing {id}: {lines:?}"
            );
        };

        cx.update_window(harness.window.into(), |_, window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx)
                .assert_title("recording-controls-title");
        })
        .unwrap();
        assert_line(
            &named(&harness, cx),
            "visor-state",
            Role::Status,
            "Connecting…",
        );
        harness.event(cx, daemon_state(None, json!([]), json!([])));
        assert_line(
            &named(&harness, cx),
            "visor-state",
            Role::Status,
            "Not recording",
        );

        harness.event(
            cx,
            recording_with("s1", |recording| {
                recording.app = Some("Synthetic call".into());
            }),
        );
        let active = named(&harness, cx);
        assert_line(
            &active,
            "visor-context",
            Role::Label,
            "Me and Others are being recorded",
        );
        assert_line(&active, "visor-state", Role::Status, "Recording");
        assert!(active.iter().any(|(id, role, word)| id == "visor-elapsed"
            && *role == Role::Timer
            && word.contains("second")));

        harness.event(
            cx,
            recording_with("s1", |recording| {
                recording.status = RecordingStatus::Paused;
            }),
        );
        assert_line(&named(&harness, cx), "visor-state", Role::Status, "Paused");
        harness.event(cx, stopped("s1"));
        harness.reopen(cx);
        assert_line(
            &named(&harness, cx),
            "visor-state",
            Role::Status,
            "Transcribing…",
        );
        let mut queued = stopped_entry("s1", None);
        queued["state"] = json!({"phase": "queued", "ahead": 0});
        harness.event(cx, daemon_state(None, json!([queued]), json!([])));
        assert_line(
            &named(&harness, cx),
            "visor-state",
            Role::Status,
            "Starts next",
        );
        harness.event_on_open_library(cx, saved("s1"));
        assert!(
            named(&harness, cx)
                .iter()
                .any(|(id, role, words)| id == "saved-recording-label-s1"
                    && *role == Role::Label
                    && words == "Untitled meeting")
        );
        assert_line(&named(&harness, cx), "visor-state", Role::Status, "Saved");
        harness.act(cx, |view, _, cx| {
            view.live_reviews.insert(
                "m-synthetic".into(),
                LiveReviews::Published {
                    review_count: 2,
                    named: Vec::new(),
                    learned: Vec::new(),
                },
            );
            cx.notify();
        });
        let tree = cx
            .update_window(harness.window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert_eq!(tree.read(tree.find("saved-state-s1")), ("Status", "Saved"));
        assert_eq!(
            tree.read(tree.find("live-review-s1")),
            ("Status", "2 names to review")
        );
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Saved · 2 names to review")
        );
        harness.act(cx, |view, _, cx| {
            view.compact = true;
            cx.notify();
        });
        let compact = cx
            .update_window(harness.window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert_eq!(
            compact.read(compact.find("visor-state")),
            ("Status", "Saved · 2 names to review"),
            "the compact pill says what needs review too"
        );
        harness.act(cx, |view, _, cx| {
            view.compact = false;
            cx.notify();
        });
        for (id, words) in [
            ("visor-open", "Open meeting Untitled meeting"),
            ("open-meeting-m-synthetic", "Open meeting Untitled meeting"),
            (
                "delete-meeting-m-synthetic",
                "Delete meeting Untitled meeting",
            ),
        ] {
            assert_eq!(tree.read(tree.find(id)), ("Button", words));
        }
    }

    #[gpui::test]
    fn saved_recording_does_not_link_to_a_copy_with_the_same_meeting_id(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;
        use gpui::component::WindowExt as _;

        let h = Harness::new(cx);
        let open = h.state.read_with(cx, |state, _| state.library().clone());
        let other = broscribe_core::Library::open(h._dir.path().join("original")).unwrap();
        let id = h._s.meeting.clone();
        let mut meeting = open.load_meeting(&id).unwrap();
        let open_title = meeting.title.clone();
        meeting.title = Some("Synthetic original".into());
        other
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let state_for = |library: &broscribe_core::Library| {
            let Event::State(mut state) = daemon_state(
                None,
                json!([]),
                json!([{ "session_id": "s1", "meeting_id": id.as_str(),
                         "title": meeting.title, "saved_at": "2026-11-14T11:00:00Z" }]),
            ) else {
                unreachable!()
            };
            state.library = library.root().display().to_string();
            Event::State(state)
        };
        h.event(cx, state_for(&other));
        h.act(cx, |view, window, cx| {
            assert!(view.live_reviews.is_empty());
            view.open_meeting(id.as_str(), window, cx);
            view.open_delete(id.as_str(), meeting.title.clone(), window, cx);
            assert!(view.delete.is_none());
            assert_eq!(view.state.read(cx).route(), &crate::state::Route::Today);
        });

        h.event(cx, state_for(&open));
        let mut panel = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                RecordingPanel::new(
                    h.daemon.clone(),
                    h.notifications.clone(),
                    h.state.clone(),
                    h.starter.clone(),
                    window,
                    cx,
                )
            });
            panel = Some(view.clone());
            Root::new(view, window, cx)
        });
        let panel = panel.unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            panel.update(cx, |view, cx| {
                assert!(view.live_reviews.contains_key(id.as_str()));
                view.open_delete(id.as_str(), meeting.title.clone(), window, cx);
                assert!(view.delete.is_some());
                assert!(window.has_active_dialog(cx));
            });
        })
        .unwrap();

        // Only the reported library changes; the saved rows are identical.
        h.event(cx, state_for(&other));
        cx.update_window(window.into(), |_, window, cx| {
            assert!(panel.read(cx).delete.is_none());
            assert!(!window.has_active_dialog(cx));
        })
        .unwrap();
        h.act(cx, |view, _, _| {
            assert!(view.live_reviews.is_empty());
        });
        cx.update_window(h.window.into(), |_, window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            for label in ["visor-context", "saved-recording-label-s1"] {
                assert_eq!(
                    tree.read(tree.find(label)),
                    ("Label", "Meeting unavailable in this library")
                );
            }
            for action in [
                "visor-open".to_owned(),
                format!("open-meeting-{id}"),
                format!("delete-meeting-{id}"),
            ] {
                assert!(tree.all(&action).is_empty());
            }
        })
        .unwrap();
        assert_eq!(open.load_meeting(&id).unwrap().title, open_title);
        assert_eq!(other.load_meeting(&id).unwrap().title, meeting.title);
    }

    #[gpui::test]
    fn panel_meeting_notification_rechecks_the_library_and_the_answer(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;

        let h = Harness::new(cx);
        let id = h._s.meeting.as_str();
        let notice = broscribe_ipc::NotificationRequest {
            notice: Some(broscribe_ipc::NoticeKind::FinalTranscript {
                title: Some("Atlas".into()),
                speakers: 1,
            }),
            id: format!("meeting-ready-{id}"),
            title: "Final transcript ready".into(),
            body: "A synthetic meeting is ready.".into(),
            actions: Vec::new(),
            meeting_id: Some(id.to_owned()),
        };
        let mut same_state = daemon_state(None, json!([]), json!([]));
        let Event::State(state) = &mut same_state else {
            unreachable!();
        };
        state.pending_notifications.push(notice.clone());
        state.library = "/synthetic/library".into();
        h.event(cx, same_state.clone());
        cx.update_window(h.window.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all(&format!("prompt-{}-open", notice.id)).is_empty());
            assert_eq!(
                tree.read(tree.find(&format!("prompt-{}-body", notice.id))),
                ("Label", "Meeting unavailable in this library.")
            );
        })
        .unwrap();
        h.act(cx, |view, window, cx| {
            view.open_notification_meeting(&notice.id, id, window, cx);
        });
        assert!(h.agent.calls().is_empty());

        h.event_on_open_library(cx, same_state);
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        let open = format!("prompt-{}-open", notice.id);
        for locale in [i18n::Locale::FrFr, i18n::Locale::PtBr, i18n::Locale::EnUs] {
            vcx.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let body = tree
                    .read(tree.find(&format!("prompt-{}-body", notice.id)))
                    .1;
                assert_eq!(
                    body,
                    i18n::fmt_plural_in(
                        locale,
                        i18n::PluralKey::NotifyFinalSome,
                        1,
                        &[("title", "Atlas")]
                    )
                );
                assert_eq!(
                    tree.read(tree.find(&open)).1,
                    i18n::fmt_in(
                        locale,
                        Key::ActivityActionOpenMeetingA11y,
                        &[("title", "Atlas")]
                    )
                );
            });
        }
        h.agent
            .answer(|_| Ok(json!({ "meeting_id": "m-unexpected" })));
        click(vcx, &open, Role::Button);
        h.act(vcx, |view, _, cx| {
            assert_eq!(view.state.read(cx).route(), &crate::state::Route::Today);
        });
        let returned = id.to_owned();
        h.agent
            .answer(move |_| Ok(json!({ "meeting_id": returned })));
        click(vcx, &open, Role::Button);
        h.act(vcx, |view, _, cx| {
            assert_eq!(
                view.state.read(cx).route(),
                &crate::state::Route::meeting(h._s.meeting.clone())
            );
        });
    }

    #[gpui::test]
    fn a_local_generation_notice_opens_without_an_agent_library_match(cx: &mut TestAppContext) {
        use crate::notify::NotificationEvent;
        use crate::ui::kit::dialog_gate::click;
        use std::cell::RefCell;

        let h = Harness::new(cx);
        let Event::State(mut state) = daemon_state(None, json!([]), json!([])) else {
            unreachable!()
        };
        state.library = "/synthetic/library".into();
        h.event(cx, Event::State(state));
        let meeting = h._s.meeting.to_string();
        let id = format!("generation-{meeting}-summary");
        let opened = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let opened = opened.clone();
            cx.subscribe(&h.notifications, move |_, event: &NotificationEvent, _| {
                if let NotificationEvent::OpenMeeting(id) = event {
                    opened.borrow_mut().push(id.clone());
                }
            })
            .detach();
        });
        h.notifications.update(cx, |host, cx| {
            host.post_local(
                broscribe_ipc::NotificationRequest {
                    notice: None,
                    id: id.clone(),
                    title: "Summary ready".into(),
                    body: "A synthetic summary is ready.".into(),
                    actions: Vec::new(),
                    meeting_id: Some(meeting.clone()),
                },
                cx,
            );
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        click(vcx, &format!("prompt-{id}-open"), Role::Button);
        assert_eq!(*opened.borrow(), [meeting]);
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn foreign_recording_replies_never_become_local_links(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let id = h._s.meeting.clone();
        h.agent.answer(move |call| match call {
            Call::RecordTitle { .. } => {
                Ok(json!({ "status": "already_published", "meeting_id": id.as_str() }))
            }
            Call::RecordDiscard { .. } => {
                Ok(json!({ "status": "already_saved", "meeting_id": id.as_str() }))
            }
            _ => Ok(json!({})),
        });
        let Event::State(mut state) = recording("s1") else {
            unreachable!()
        };
        state.library = "/synthetic/library".into();
        h.event(cx, Event::State(state));
        h.type_into(cx, title_of("s1"), "Synthetic title");
        h.act(cx, |view, window, cx| view.submit_title("s1", window, cx));
        h.act(cx, |view, _, cx| view.open_discard("s1".into(), cx));
        h.act(cx, |view, window, cx| view.confirm_discard(window, cx));
        h.event_on_open_library(cx, recording("s1"));
        for control in [Control::Title, Control::Discard] {
            assert!(matches!(
                h.status(cx, control),
                Some(ControlStatus::Done { meeting: None, text })
                    if text.text_in(Locale::EnUs).contains("unavailable in this library")
            ));
        }
    }

    #[gpui::test]
    fn stop_visors_follow_the_displayed_session_when_an_earlier_job_finishes(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        let h = Harness::new(cx);
        h.agent.answer(|_| Ok(json!({})));
        h.event(cx, recording("s1"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(440.), px(820.)));
        click(vcx, "panel-stop", Role::Button);
        assert!(
            matches!(&h.agent.calls()[..], [Call::RecordStop { session_id }] if session_id == "s1")
        );
        let earlier = json!([{
            "session_id": "s0", "meeting_id": "m-earlier", "title": "Earlier recording",
            "saved_at": "2026-11-14T11:01:00Z"
        }]);
        let mut queued = stopped_entry("s1", Some("The meeting being saved"));
        queued["state"] = json!({"phase": "queued", "ahead": 0});
        h.event(
            vcx,
            daemon_state(None, json!([queued.clone()]), earlier.clone()),
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "The meeting being saved"
        );
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Starts next")
        );
        let mut running = queued;
        running["state"] = json!({"phase": "running", "fraction": 0.42});
        h.event(vcx, daemon_state(None, json!([running]), earlier));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Transcribing")
        );
        assert_eq!(tree.read(tree.find("visor-progress")).1, "42%");
        h.event_on_open_library(vcx, saved("s1"));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("visor-state")), ("Status", "Saved"));
        assert_eq!(
            tree.read(tree.find("visor-open")),
            ("Button", "Open meeting Untitled meeting")
        );
    }

    #[gpui::test]
    fn compact_pill_live_status_stays_stable(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        h.act(cx, |panel, _, cx| {
            panel.compact = true;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(160.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("visor-state")), ("Status", "Recording"));
        let h = Harness::new(cx);
        let mut entry = stopped_entry("s1", Some("Synthetic"));
        entry["state"] = json!({"phase": "running", "fraction": 0.42});
        h.event(cx, daemon_state(None, json!([entry.clone()]), json!([])));
        h.act(cx, |panel, _, cx| {
            panel.compact = true;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(420.), px(160.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Transcribing")
        );
        assert_eq!(tree.read(tree.find("visor-progress")), ("Label", "42%"));
        entry["state"] = json!({"phase": "retrying", "attempts": 1, "retry_in_s": 30});
        h.event(vcx, daemon_state(None, json!([entry]), json!([])));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Retrying in")
        );
        assert_eq!(tree.read(tree.find("visor-retry-countdown")).0, "Timer");
    }

    #[gpui::test]
    fn idle_recording_controls_explain_the_update_hold(cx: &mut TestAppContext) {
        use crate::views::update::{UpdateNotices, parse_status};
        let h = Harness::new(cx);
        h.event(cx, daemon_state(None, json!([]), json!([])));
        let held = parse_status(
            &json!({"update": {"state":"idle"}, "agent":{"install":{"fence":4,"durable":true}}}),
        );
        cx.update(|cx| {
            UpdateNotices::global(cx).update(cx, |notices, cx| notices.set_update_state(&held, cx))
        });
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        visual.simulate_resize(size(px(480.), px(712.)));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("panel-update-hold")),
            (
                "Status",
                crate::i18n::t_in(
                    crate::i18n::Locale::EnUs,
                    crate::i18n::Key::RecordUpdateHeld
                )
            )
        );
        assert_eq!(
            tree.read(tree.find("panel-open-updates")),
            ("Button", "Open update settings")
        );
        crate::ui::kit::dialog_gate::click(&mut visual, "panel-start", Role::Button);
        assert!(h.agent.calls().is_empty());
    }

    #[gpui::test]
    fn idle_start_refusal_stays_with_start_and_reconnect_preserves_the_recording_draft(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let h = Harness::new(cx);
        h.event(cx, daemon_state(None, json!([]), json!([])));
        h.agent
            .answer(|_| Err(IpcError::new(IpcError::DISK_LOW, "synthetic raw error")));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(480.), px(712.)));
        click(vcx, "panel-start", Role::Button);
        assert!(matches!(&h.agent.calls()[..], [Call::RecordStart(_)]));
        let tree =
            |vcx: &mut gpui::VisualTestContext| vcx.update(crate::ui::a11y_tree::draw_and_read);
        let refused = tree(vcx);
        assert_eq!(
            refused.read(refused.find("panel-start-recovery")),
            ("Button", "Open Storage settings")
        );
        assert!(refused.nodes.iter().any(|n| n.role == "Alert"
            && n.name.contains("500 MB")
            && !n.name.contains("synthetic raw")));
        for (locale, amount) in [(Locale::PtBr, "500 MB"), (Locale::FrFr, "500\u{00a0}Mo")] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            let localized = tree(vcx);
            assert!(localized.nodes.iter().any(|n| {
                n.role == "Alert"
                    && n.name
                        .starts_with(i18n::t_in(locale, Key::RecordErrorStart))
                    && n.name.contains(amount)
                    && !n.name.contains("synthetic raw")
            }));
        }
        vcx.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        live_agent(&h, |_| Ok(json!({})));
        let active = || {
            recording_with("s1", |recording| {
                recording.elapsed_s = 763.;
                recording.title = Some("Synthetic sync".into());
                recording.app = Some("Synthetic call".into());
            })
        };
        h.daemon.update(vcx, |d, cx| d.received(active(), cx));
        vcx.run_until_parked();
        let shown = tree(vcx);
        let visor = shown.subtree(shown.find("recording-visor"));
        let words: Vec<_> = visor
            .into_iter()
            .filter_map(|ix| {
                let node = &shown.nodes[ix];
                node.element_id
                    .as_deref()
                    .filter(|id| ["visor-state", "visor-elapsed", "visor-context"].contains(id))
            })
            .collect();
        assert_eq!(words, ["visor-state", "visor-elapsed", "visor-context"]);
        assert_eq!(
            shown.read(shown.find("visor-context")).1,
            "Me and Others are being recorded"
        );
        assert_eq!(
            shown.read(shown.find("panel-edit-title")).1,
            "Rename meeting: Synthetic sync"
        );
        h.window
            .update(vcx, |view, window, cx| {
                view.drafts.note.update(cx, |input, cx| {
                    input.set_value("Synthetic draft", window, cx)
                });
            })
            .unwrap();
        h.daemon.update(vcx, |d, cx| d.lost(None, cx));
        vcx.run_until_parked();
        draw(vcx);
        let disconnected = tree(vcx);
        assert_eq!(
            disconnected.read(disconnected.find("visor-state")),
            ("Status", "Not connected")
        );
        assert_eq!(
            disconnected.read(disconnected.find("visor-context")).1,
            "Last known: recording · 12:43"
        );
        assert!(disconnected.all("visor-elapsed").is_empty());
        assert_eq!(
            disconnected.read(disconnected.find("meter-me")).1,
            "Me: not connected"
        );
        assert_eq!(
            disconnected.read(disconnected.find("meter-others")).1,
            "Others: not connected"
        );
        let calls = h.agent.calls().len();
        click(vcx, "panel-pause", Role::Button);
        assert_eq!(h.agent.calls().len(), calls);
        assert!(!h.window.update(vcx, |view, _, _| view.ticking()).unwrap());
        h.daemon.update(vcx, |d, cx| d.received(active(), cx));
        vcx.run_until_parked();
        assert_eq!(tree(vcx).read(tree(vcx).find("visor-state")).1, "Recording");
        h.window
            .update(vcx, |view, _, cx| {
                assert_eq!(
                    view.drafts.note.read(cx).value().as_ref(),
                    "Synthetic draft"
                )
            })
            .unwrap();
    }

    #[gpui::test]
    fn consent_and_early_stop_dismissals_are_session_bound_and_settings_are_actionable(
        cx: &mut TestAppContext,
    ) {
        use crate::state::{AppEvent, SettingsPage};
        use crate::ui::kit::dialog_gate::{click, draw};
        let h = Harness::new(cx);
        let events = Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&h.state, move |_, event: &AppEvent, _| {
                events.borrow_mut().push(event.clone())
            })
        });
        h.event(cx, recording("s1"));
        h.act(cx, |view, _, cx| {
            view.consent_reminder = true;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(500.), px(900.)));
        let tree =
            |vcx: &mut gpui::VisualTestContext| vcx.update(crate::ui::a11y_tree::draw_and_read);
        click(vcx, "consent-settings", Role::Link);
        assert!(
            events
                .borrow()
                .contains(&AppEvent::OpenSettings(Some(SettingsPage::Recording)))
        );
        click(vcx, "consent-reminder-dismiss", Role::Button);
        assert!(tree(vcx).all("consent-reminder").is_empty());
        h.daemon
            .update(vcx, |d, cx| d.received(recording("s2"), cx));
        vcx.run_until_parked();
        assert!(!tree(vcx).all("consent-reminder").is_empty());
        let mut stopped = stopped_entry("s1", None);
        stopped["stop_reason"] = json!("disk_low");
        h.daemon.update(vcx, |d, cx| {
            d.received(daemon_state(Some("s2"), json!([stopped]), json!([])), cx)
        });
        vcx.run_until_parked();
        let current = tree(vcx);
        assert_eq!(
            current.read(current.find("stop-reason-attention-s1")),
            (
                "Alert",
                broscribe_ipc::recording_words::stop_reason_text("disk_low")
            )
        );
        click(vcx, "stop-settings-attention-s1", Role::Button);
        assert!(
            events
                .borrow()
                .contains(&AppEvent::OpenSettings(Some(SettingsPage::Storage)))
        );
        click(vcx, "stop-dismiss-attention-s1", Role::Button);
        let current = tree(vcx);
        assert!(current.all("stop-reason-attention-s1").is_empty());
        h.window
            .update(vcx, |view, _, cx| {
                view.tab = RecordingPanelTab::Details;
                cx.notify();
            })
            .unwrap();
        draw(vcx);
        let details = tree(vcx);
        assert_eq!(
            details.read(details.find("stop-reason-row-s1")).1,
            broscribe_ipc::recording_words::stop_reason_text("disk_low")
        );
    }

    #[gpui::test]
    fn auto_stop_alert_stays_constant_while_timer_counts_and_announces_once(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::{install_announcer, spoken_log};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let draw = |h: &Harness, cx: &mut TestAppContext| {
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
        };
        let auto_stop_event = |remaining_s: Option<u64>| {
            let mut ev = recording("s1");
            if let Event::State(state) = &mut ev
                && let Some(rec) = state.recording.as_mut()
            {
                rec.auto_stop = Some(AutoStopStatus {
                    enabled: true,
                    app: Some(AutoStopApp {
                        app_id: "zoom".into(),
                        app_name: "Zoom".into(),
                    }),
                    generation: 1,
                    reader_available: true,
                    pending: remaining_s.map(|r| broscribe_ipc::protocol::AutoStopPending {
                        reason: AutoStopReason::CallEnded,
                        remaining_s: r,
                    }),
                    candidates: Vec::new(),
                });
            }
            ev
        };

        // Initial active recording (no pending auto-stop).
        h.event(cx, auto_stop_event(None));
        draw(&h, cx);
        announcer.clear();

        // Pending auto-stop starts at 10 s: Alert announces once.
        h.event(cx, auto_stop_event(Some(10)));
        draw(&h, cx);
        let named_10 = h
            .window
            .update(cx, |view, window, cx| {
                spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
            .unwrap();
        let alert_10 = named_10
            .iter()
            .find(|(id, _, _)| id == "auto-stop-pending")
            .cloned()
            .expect("auto-stop alert rendered");
        let timer_10 = named_10
            .iter()
            .find(|(id, _, _)| id == "auto-stop-countdown")
            .cloned()
            .expect("auto-stop countdown timer rendered");
        assert_eq!(alert_10.1, Role::Alert);
        assert_eq!(
            alert_10.2,
            "Zoom shows the call has ended. Saving automatically unless you keep recording."
        );
        assert_eq!(timer_10.1, Role::Timer);
        assert_eq!(timer_10.2, "10 seconds");
        assert_eq!(
            announcer.take(),
            vec![(alert_10.2.clone(), AnnouncementPriority::High)]
        );

        // Countdown ticks to 8 s and meters update: Alert label stays
        // identical, Timer value updates to "8 seconds", and nothing repeats.
        h.event(cx, auto_stop_event(Some(8)));
        h.event(
            cx,
            Event::Meters {
                me_dbfs: -22.0,
                others_dbfs: -31.0,
            },
        );
        draw(&h, cx);
        let named_8 = h
            .window
            .update(cx, |view, window, cx| {
                spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
            .unwrap();
        let alert_8 = named_8
            .iter()
            .find(|(id, _, _)| id == "auto-stop-pending")
            .cloned()
            .expect("auto-stop alert rendered");
        let timer_8 = named_8
            .iter()
            .find(|(id, _, _)| id == "auto-stop-countdown")
            .cloned()
            .expect("auto-stop countdown timer rendered");
        assert_eq!(alert_8, alert_10);
        assert_eq!(timer_8.1, Role::Timer);
        assert_eq!(timer_8.2, "8 seconds");
        assert!(
            announcer.take().is_empty(),
            "countdown and meter updates must not re-announce the auto-stop alert"
        );
    }

    #[gpui::test]
    fn retry_status_changes_only_with_attempt_while_countdown_timer_ticks(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::{install_announcer, spoken_log};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let retrying_event = |attempts: u32, retry_in_s: u64, error: &str| {
            daemon_state(
                None,
                json!([{
                    "session_id": "s1",
                    "title": "Synthetic sync",
                    "tags": [],
                    "stopped_at": "2026-11-14T11:00:00Z",
                    "state": {
                        "phase": "retrying",
                        "attempts": attempts,
                        "retry_in_s": retry_in_s,
                        "error": error
                    }
                }]),
                json!([]),
            )
        };

        let draw = |h: &Harness, cx: &mut TestAppContext| {
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
        };

        // Initial idle baseline.
        h.event(cx, daemon_state(None, json!([]), json!([])));
        draw(&h, cx);
        announcer.clear();

        // Attempt 1 with 12 s countdown: Status announces once.
        h.event(cx, retrying_event(1, 12, "worker crashed"));
        draw(&h, cx);
        let named_a1_12 = h
            .window
            .update(cx, |view, window, cx| {
                spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
            .unwrap();
        let status_a1_12 = named_a1_12
            .iter()
            .find(|(id, _, _)| id == "stopped-state-s1-attempt-1")
            .cloned()
            .expect("retry status rendered");
        let timer_a1_12 = named_a1_12
            .iter()
            .find(|(id, _, _)| id == "retry-countdown-s1")
            .cloned()
            .expect("retry countdown timer rendered");
        assert_eq!(status_a1_12.1, Role::Status);
        assert_eq!(
            status_a1_12.2,
            "Couldn't transcribe. The background worker stopped unexpectedly."
        );
        assert_eq!(timer_a1_12.1, Role::Timer);
        assert_eq!(timer_a1_12.2, "12 seconds");
        assert_eq!(
            announcer
                .take()
                .into_iter()
                .filter(|(words, _)| words.starts_with("Couldn't"))
                .collect::<Vec<_>>(),
            vec![(status_a1_12.2.clone(), AnnouncementPriority::Medium)]
        );

        // Countdown ticks to 8 s on the same attempt: Status stays identical,
        // Timer updates, no new announcement.
        h.event(cx, retrying_event(1, 8, "worker crashed"));
        draw(&h, cx);
        let named_a1_8 = h
            .window
            .update(cx, |view, window, cx| {
                spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
            .unwrap();
        let status_a1_8 = named_a1_8
            .iter()
            .find(|(id, _, _)| id == "stopped-state-s1-attempt-1")
            .cloned()
            .expect("retry status rendered");
        let timer_a1_8 = named_a1_8
            .iter()
            .find(|(id, _, _)| id == "retry-countdown-s1")
            .cloned()
            .expect("retry countdown timer rendered");
        assert_eq!(status_a1_8, status_a1_12);
        assert_eq!(timer_a1_8.1, Role::Timer);
        assert_eq!(timer_a1_8.2, "8 seconds");
        assert!(
            announcer.take().is_empty(),
            "countdown tick must not re-announce the retry status"
        );

        // Attempt 2 fails: Status changes and announces once.
        h.event(cx, retrying_event(2, 20, "worker crashed"));
        draw(&h, cx);
        let named_a2 = h
            .window
            .update(cx, |view, window, cx| {
                spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
            .unwrap();
        let status_a2 = named_a2
            .iter()
            .find(|(id, _, _)| id == "stopped-state-s1-attempt-2")
            .cloned()
            .expect("retry status rendered");
        assert_eq!(
            status_a2.2,
            "Couldn't transcribe. The background worker stopped unexpectedly."
        );
        assert_eq!(
            announcer.take(),
            vec![(status_a2.2, AnnouncementPriority::Medium)]
        );
    }

    #[gpui::test]
    fn track_frames_and_disk_bytes_do_not_spam_live_announcements(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::install_announcer;

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let with_health = |dropped: u64, free_bytes: u64, disk_level: DiskLevel| {
            let mut ev = recording("s1");
            if let Event::State(state) = &mut ev
                && let Some(rec) = state.recording.as_mut()
            {
                rec.health.tracks = vec![TrackHealth {
                    dropped_frames: dropped,
                    ..TrackHealth::capturing(Track::Mic)
                }];
                rec.health.disk = Some(DiskHealth {
                    free_bytes,
                    headroom_s: 5400.0,
                    level: disk_level,
                });
            }
            ev
        };

        let draw = |h: &Harness, cx: &mut TestAppContext| {
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
        };

        // Baseline: Ok disk, 0 dropped frames.
        h.event(cx, with_health(0, 10_000_000_000, DiskLevel::Ok));
        draw(&h, cx);
        announcer.clear();

        // Dropped frames increment and disk free space ticks down while still Ok:
        // neither is live, so zero announcements.
        h.event(cx, with_health(120, 9_500_000_000, DiskLevel::Ok));
        draw(&h, cx);
        assert!(announcer.take().is_empty());

        // Disk transitions to Warning: Alert announces once.
        h.event(cx, with_health(240, 2_500_000_000, DiskLevel::Warning));
        draw(&h, cx);
        assert_eq!(
            announcer.take(),
            vec![(
                disk_alert_text(DiskLevel::Warning).unwrap().to_owned(),
                AnnouncementPriority::High,
            )]
        );

        // Disk free space ticks further while still Warning: no repeat alert.
        h.event(cx, with_health(360, 2_300_000_000, DiskLevel::Warning));
        draw(&h, cx);
        assert!(announcer.take().is_empty());

        // Disk transitions to Low: Alert announces once.
        h.event(cx, with_health(360, 400_000_000, DiskLevel::Low));
        draw(&h, cx);
        assert_eq!(
            announcer.take(),
            vec![(
                disk_alert_text(DiskLevel::Low).unwrap().to_owned(),
                AnnouncementPriority::High,
            )]
        );
    }

    #[gpui::test]
    fn track_pause_ranges_keep_their_row_when_closed_and_clear_for_a_new_session(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::a11y_tree;
        use broscribe_core::schema::{TrackPause, TrackRole};
        let h = Harness::new(cx);
        let state = |end| {
            recording_with("s1", |recording| {
                recording.health.track_pauses = vec![TrackPause {
                    track: TrackRole::System,
                    from_s: 30.,
                    to_s: end,
                }];
            })
        };
        h.event(cx, state(None));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(440.), px(820.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("live-track-pause-0")),
            ("ListItem", "Others paused at 30 seconds"),
        );
        h.event(vcx, state(Some(35.)));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("live-track-pause-0")),
            ("ListItem", "Others paused from 30 seconds to 35 seconds"),
        );
        h.event(vcx, recording("s2"));
        assert!(
            vcx.update(a11y_tree::draw_and_read)
                .all("live-track-pause-0")
                .is_empty()
        );
    }

    #[gpui::test]
    fn track_warning_updates_visor_notice_and_meter_before_snapshot(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;
        let h = Harness::new(cx);
        let visual = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        visual.simulate_resize(size(Pixels::from(450.), Pixels::from(900.)));
        let earlier = recording_with("s1", |recording| {
            recording.health.tracks[1].revision = Some(0);
        });
        h.event(visual, earlier.clone());
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "Me and Others are being recorded"
        );
        let track_down = Event::CaptureWarning {
            session_id: "s1".into(),
            warning: CaptureWarning::TrackDown {
                track: Track::System,
                error: "Synthetic disconnected device".into(),
                retry_in_s: 2.,
                revision: Some(1),
            },
        };
        h.event(visual, track_down.clone());
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("track-problem-1")).1,
            "Others · retrying audio device. Show track details"
        );
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "Me is being recorded · Others has a problem"
        );
        assert_eq!(
            tree.read(tree.find("meter-others")),
            ("Meter", "Others: retrying")
        );

        h.event(visual, earlier.clone());
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "Me is being recorded · Others has a problem",
            "a snapshot sampled before TrackDown cannot establish recovery"
        );

        h.event(visual, Event::Lagged { dropped: 1 });
        h.event(
            visual,
            recording_with("s1", |recording| {
                recording.health.tracks[1].revision = Some(3);
            }),
        );
        // A late warning for the earlier failure must not undo the snapshot.
        h.event(visual, track_down);
        // Nor can an older snapshot reopen the same failure.
        h.event(
            visual,
            recording_with("s1", |recording| {
                recording.health.tracks[1].state = TrackState::Restarting;
                recording.health.tracks[1].revision = Some(2);
            }),
        );
        let tree = visual.update(a11y_tree::draw_and_read);
        assert!(tree.all("track-problem-1").is_empty());
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "Me and Others are being recorded"
        );

        let down = recording_with("s1", |recording| {
            recording.health.tracks[1].state = TrackState::Waiting;
            recording.health.tracks[1].revision = Some(4);
        });
        h.event(visual, down.clone());
        // A current resumed event works even before its snapshot.
        h.event(
            visual,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::TrackResumed {
                    track: Track::System,
                    gap_s: 2.,
                    revision: Some(6),
                },
            },
        );
        h.event(visual, down);
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "Me and Others are being recorded"
        );
        assert_eq!(
            tree.read(tree.find("track-problem-1")).1,
            "Others · audio is back. Show track details"
        );

        h.event(
            visual,
            recording_with("s2", |recording| {
                recording
                    .health
                    .tracks
                    .retain(|health| health.track == Track::Mic);
            }),
        );
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-context")).1,
            "Me is being recorded · Others has a problem"
        );
        assert_eq!(
            tree.read(tree.find("track-problem-1")).1,
            "Others · capture status unavailable. Show track details"
        );
        assert_eq!(
            tree.read(tree.find("meter-others")),
            ("Meter", "Others: capture status unavailable")
        );
    }

    #[gpui::test]
    fn r11_legacy_track_recovery_requires_a_fresh_same_session_read(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        let h = Harness::new(cx);
        let earlier = recording("s1");
        let Event::State(state) = &earlier else {
            unreachable!()
        };
        let healthy = serde_json::to_value(state).unwrap();
        let other = serde_json::to_value(match recording("s2") {
            Event::State(state) => state,
            _ => unreachable!(),
        })
        .unwrap();
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        let visor = |visual: &mut gpui::VisualTestContext| {
            let tree = visual.update(a11y_tree::draw_and_read);
            tree.read(tree.find("visor-context")).1.to_owned()
        };
        let failed = "Me is being recorded · Others has a problem";
        let track_down = |error: &str| Event::CaptureWarning {
            session_id: "s1".into(),
            warning: CaptureWarning::TrackDown {
                track: Track::System,
                error: error.into(),
                retry_in_s: 2.,
                revision: None,
            },
        };
        h.event(&mut visual, earlier.clone());
        h.event(&mut visual, track_down("Synthetic disconnected device"));
        assert_eq!(visor(&mut visual), failed);
        live_agent(&h, move |call| match call {
            Call::Status => Ok(other.clone()),
            _ => Ok(json!({})),
        });
        h.event(&mut visual, earlier.clone());
        assert_eq!(
            visor(&mut visual),
            failed,
            "unsolicited or other-session state"
        );
        let mut stale = Some(healthy.clone());
        live_agent(&h, move |call| match call {
            Call::Status => Ok(stale.take().unwrap_or_else(|| json!({}))),
            _ => Ok(json!({})),
        });
        h.daemon.update(&mut visual, |daemon, cx| {
            daemon.received(earlier.clone(), cx);
            daemon.received(track_down("Synthetic device failed again"), cx);
        });
        visual.run_until_parked();
        assert_eq!(
            visor(&mut visual),
            failed,
            "a read issued before the latest warning"
        );
        live_agent(&h, move |call| match call {
            Call::Status => Ok(healthy.clone()),
            _ => Ok(json!({})),
        });
        h.event(&mut visual, Event::Lagged { dropped: 1 });
        h.event(&mut visual, earlier);
        assert_eq!(visor(&mut visual), "Me and Others are being recorded");
        assert!(
            h.agent
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Status))
        );
    }

    #[gpui::test]
    fn r14_legacy_resume_retries_one_failed_status_without_another_event(cx: &mut TestAppContext) {
        use std::time::Duration;

        let h = Harness::new(cx);
        let earlier = recording("s1");
        let Event::State(state) = &earlier else {
            unreachable!()
        };
        let healthy = serde_json::to_value(state).unwrap();
        h.event(cx, earlier);
        h.event(
            cx,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::TrackDown {
                    track: Track::System,
                    error: "Synthetic disconnected device".into(),
                    retry_in_s: 2.,
                    revision: None,
                },
            },
        );
        let mut first = true;
        h.agent.answer(move |call| match call {
            Call::Status if std::mem::take(&mut first) => {
                Err(IpcError::new("unavailable", "synthetic status failure"))
            }
            Call::Status => Ok(healthy.clone()),
            _ => Ok(json!({})),
        });
        h.event(
            cx,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::TrackResumed {
                    track: Track::System,
                    gap_s: 7.,
                    revision: None,
                },
            },
        );
        let reads = || {
            h.agent
                .calls()
                .iter()
                .filter(|call| matches!(call, Call::Status))
                .count()
        };
        assert_eq!(reads(), 1);
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(reads(), 2);
        h.daemon.read_with(cx, |daemon, _| {
            let model = &daemon.panel;
            let record = model.recording.as_ref().unwrap();
            let capture = model.track_capture(record, Track::System);
            assert!(capture.state == TrackCaptureState::Capturing);
            assert!(capture.resumed.is_some());
        });
    }

    #[gpui::test]
    fn legacy_gap_is_shown_only_after_a_fresh_same_session_recovery(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let earlier = recording("s1");
        let Event::State(state) = &earlier else {
            unreachable!()
        };
        let healthy = serde_json::to_value(state).unwrap();
        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        h.event(&mut visual, earlier);
        h.event(
            &mut visual,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::TrackDown {
                    track: Track::System,
                    error: "Synthetic device failure".into(),
                    retry_in_s: 2.,
                    revision: None,
                },
            },
        );
        live_agent(&h, move |call| match call {
            Call::Status => Ok(healthy.clone()),
            _ => Ok(json!({})),
        });
        h.daemon.update(&mut visual, |daemon, cx| {
            daemon.received(
                Event::CaptureWarning {
                    session_id: "s1".into(),
                    warning: CaptureWarning::TrackResumed {
                        track: Track::System,
                        gap_s: 7.,
                        revision: None,
                    },
                },
                cx,
            );
            let model = &daemon.panel;
            let capture = model.track_capture(model.recording.as_ref().unwrap(), Track::System);
            assert!(capture.state == TrackCaptureState::Waiting);
            assert!(capture.resumed.is_none());
        });
        visual.run_until_parked();
        h.daemon.read_with(&visual, |daemon, _| {
            let model = &daemon.panel;
            let recording = model.recording.as_ref().unwrap();
            let capture = model.track_capture(recording, Track::System);
            assert!(capture.state == TrackCaptureState::Capturing);
            assert_eq!(
                capture
                    .resumed
                    .map(|warning| capture_warning_text_in(Locale::EnUs, warning))
                    .as_deref(),
                Some("System audio is back. The 7 s gap is kept as silence."),
            );
            assert!(model.track_capture(recording, Track::Mic).resumed.is_none());
        });
    }

    #[gpui::test]
    fn r12_stale_legacy_status_cannot_clear_a_post_lag_track_failure(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        let h = Harness::new(cx);
        let healthy = recording("s1");
        let retrying = recording_with("s1", |recording| {
            let system = &mut recording.health.tracks[1];
            system.state = TrackState::Waiting;
            system.failures = 2;
            system.dropped_frames = 480;
        });
        let status = |event: &Event| match event {
            Event::State(state) => serde_json::to_value(state).unwrap(),
            _ => unreachable!(),
        };
        let stale_reply = status(&healthy);
        let retrying_reply = status(&retrying);
        let mut first_reply = Some(stale_reply);
        live_agent(&h, move |call| match call {
            Call::Status => Ok(first_reply.take().unwrap_or_else(|| retrying_reply.clone())),
            _ => Ok(json!({})),
        });
        h.event(cx, healthy.clone());
        h.event(
            cx,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::TrackDown {
                    track: Track::System,
                    error: "Synthetic disconnected device".into(),
                    retry_in_s: 2.,
                    revision: None,
                },
            },
        );
        h.daemon.update(cx, |daemon, cx| {
            daemon.received(healthy.clone(), cx);
            daemon.received(Event::Lagged { dropped: 2 }, cx);
            daemon.received(retrying, cx);
        });
        cx.run_until_parked();

        let mut visual = gpui::VisualTestContext::from_window(h.window.into(), cx);
        let visor = |visual: &mut gpui::VisualTestContext| {
            let tree = visual.update(a11y_tree::draw_and_read);
            tree.read(tree.find("visor-context")).1.to_owned()
        };
        assert_eq!(
            visor(&mut visual),
            "Me is being recorded · Others has a problem"
        );
        h.daemon.read_with(&visual, |daemon, _| {
            let health = &daemon.panel.recording.as_ref().unwrap().health.tracks[1];
            assert_eq!(health.failures, 2);
            assert_eq!(health.dropped_frames, 480);
        });
        assert_eq!(
            h.agent
                .calls()
                .iter()
                .filter(|call| matches!(call, Call::Status))
                .count(),
            2,
            "ordinarily one request in flight, then a fresh read after the snapshot"
        );

        let recovered = status(&healthy);
        live_agent(&h, move |call| match call {
            Call::Status => Ok(recovered.clone()),
            _ => Ok(json!({})),
        });
        h.event(&mut visual, healthy);
        assert_eq!(visor(&mut visual), "Me and Others are being recorded");
    }

    #[gpui::test]
    fn separate_meter_names_report_sound_pause_retry_and_denied_access(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, kit::dialog_gate::click};
        use broscribe_ipc::CapturePermission;
        let h = Harness::new(cx);
        let with_access = |mut event: Event, permission| {
            let Event::State(state) = &mut event else {
                unreachable!()
            };
            state.access.microphone = permission;
            event
        };
        let denied = with_access(recording("s1"), CapturePermission::Denied);
        h.event(cx, denied);
        h.event(
            cx,
            Event::Meters {
                me_dbfs: -20.,
                others_dbfs: -26.,
            },
        );
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(450.), px(900.)));
        let mut events = Vec::new();
        let state = h
            .window
            .update(vcx, |panel, _, _| panel.state.clone())
            .unwrap();
        let received = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let _subscription = vcx.update(|_, cx| {
            let received = received.clone();
            cx.subscribe(&state, move |_, event: &crate::state::AppEvent, _| {
                received.borrow_mut().push(event.clone())
            })
        });
        for (locale, group, me, others) in [
            (
                Locale::PtBr,
                "Níveis de áudio",
                "Eu: sem acesso",
                "Outros: gravando, com som",
            ),
            (
                Locale::FrFr,
                "Niveaux audio",
                "Moi : accès refusé",
                "Autres : enregistrement en cours, son détecté",
            ),
            (
                Locale::EnUs,
                "Audio levels",
                "Me: no access",
                "Others: recording, sound",
            ),
        ] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = vcx.update(a11y_tree::draw_and_read);
            assert_eq!(tree.read(tree.find("audio-levels")), ("Group", group));
            assert_eq!(tree.read(tree.find("meter-me")), ("Meter", me));
            assert_eq!(tree.read(tree.find("meter-others")), ("Meter", others));
        }
        vcx.update(|window, cx| {
            crate::ui::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx);
            window.draw(cx).clear(cx);
        });
        click(vcx, "track-problem-0", Role::Button);
        for (locale, expected) in [
            (
                Locale::PtBr,
                "O BroScribe Agent não pode usar o microfone, então a faixa “Eu” está gravando silêncio.",
            ),
            (
                Locale::FrFr,
                "BroScribe Agent ne peut pas utiliser le micro, donc la piste « Moi » enregistre du silence.",
            ),
            (
                Locale::EnUs,
                "BroScribe Agent can't use the microphone, so the “Me” track is recording silence.",
            ),
        ] {
            vcx.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = vcx.update(a11y_tree::draw_and_read);
            assert_eq!(
                tree.read(tree.find("capture-access-0")),
                ("Alert", expected)
            );
            let message = vcx.debug_bounds("capture-access-message").unwrap();
            let width = vcx.update(|window, _| window.viewport_size().width);
            assert!(
                message.left() >= px(0.) && message.right() <= width,
                "Track warning clipped ({locale:?})"
            );
        }
        click(vcx, "open-capture-privacy-0", Role::Button);
        events.append(&mut received.borrow_mut());
        assert_eq!(events, [crate::state::AppEvent::OpenMicrophonePrivacy]);
        vcx.simulate_keystrokes("escape");
        h.event(
            vcx,
            with_access(
                recording_with("s1", |recording| {
                    recording.health.tracks = vec![
                        TrackHealth::capturing(Track::Mic),
                        TrackHealth {
                            state: TrackState::Waiting,
                            failures: 1,
                            ..TrackHealth::capturing(Track::System)
                        },
                    ];
                }),
                CapturePermission::Granted,
            ),
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert!(tree.all("capture-access-0").is_empty());
        assert_eq!(
            tree.read(tree.find("meter-me")),
            ("Meter", "Me: recording, sound")
        );
        assert_eq!(
            tree.read(tree.find("meter-others")),
            ("Meter", "Others: retrying")
        );
        h.event(
            vcx,
            recording_with("s1", |recording| recording.status = RecordingStatus::Paused),
        );
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("meter-me")), ("Meter", "Me: paused"));
        assert_eq!(
            tree.read(tree.find("meter-others")),
            ("Meter", "Others: paused")
        );
    }

    /// The agent's sequence: the health reports Warning, then the one-off
    /// low-disk warning arrives, then the headroom changes, then the disk
    /// is Low. The latest health always shows (its numbers non-live), the
    /// warning adds no second alert, and Low still says the recording is
    /// stopping.
    #[gpui::test]
    fn a_low_disk_warning_never_hides_later_disk_health(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::{install_announcer, spoken_log};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let disk = |free_bytes: u64, headroom_s: f64, level: DiskLevel| DiskHealth {
            free_bytes,
            headroom_s,
            level,
        };
        let with_disk = |disk: DiskHealth| recording_with("s1", |r| r.health.disk = Some(disk));
        let step = |h: &Harness, cx: &mut TestAppContext, event: Event| {
            h.event(cx, event);
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            let named = h
                .window
                .update(cx, |view, window, cx| {
                    spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
                .unwrap();
            let disk_nodes: Vec<(String, Role, String)> = named
                .into_iter()
                .filter(|(id, _, _)| id.starts_with("disk-") || id.starts_with("capture-warning"))
                .collect();
            (disk_nodes, announcer.take())
        };
        let warning_alert = disk_alert_text(DiskLevel::Warning).unwrap().to_owned();
        let low_alert = disk_alert_text(DiskLevel::Low).unwrap().to_owned();
        let node = |id: &str, role: Role, text: &str| (id.to_owned(), role, text.to_owned());

        step(
            &h,
            cx,
            with_disk(disk(40_000_000_000, 90_000., DiskLevel::Ok)),
        );
        // 1. The health reports Warning: one alert.
        let warned = disk(2_500_000_000, 3_000., DiskLevel::Warning);
        let (nodes, spoken) = step(&h, cx, with_disk(warned));
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &warning_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &warned)
                ),
            ]
        );
        assert_eq!(
            spoken,
            [(warning_alert.clone(), AnnouncementPriority::High)]
        );

        // 2. The agent's warning: its thresholds join as a label, no alert.
        let (nodes, spoken) = step(
            &h,
            cx,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::DiskLow {
                    free_bytes: 2_500_000_000,
                    headroom_s: 3_000.,
                    stop_below_bytes: 500_000_000,
                    stop_below_s: 600.,
                },
            },
        );
        let stop = disk_stop_text_in(
            Locale::EnUs,
            500_000_000,
            600.,
            crate::ui::format::spoken_length_in,
        );
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &warning_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &warned)
                ),
                node("disk-stop-0", Role::Label, &stop),
            ]
        );
        assert!(spoken.is_empty(), "one warning, one alert: {spoken:?}");

        // 3. The headroom changes: the label follows, nothing is spoken.
        let lower = disk(1_200_000_000, 1_400., DiskLevel::Warning);
        let (nodes, spoken) = step(&h, cx, with_disk(lower));
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &warning_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &lower)
                ),
                node("disk-stop-0", Role::Label, &stop),
            ]
        );
        assert!(spoken.is_empty(), "{spoken:?}");

        // 4. Low: the stopping alert speaks once.
        let low = disk(400_000_000, 200., DiskLevel::Low);
        let (nodes, spoken) = step(&h, cx, with_disk(low));
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &low_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &low)
                ),
            ]
        );
        assert_eq!(spoken, [(low_alert, AnnouncementPriority::High)]);
    }

    /// The other order: the agent's one-off warning arrives while the last
    /// health still says Ok. It shows at once as the Warning alert, with
    /// its own numbers; the Warning health that follows keeps that node and
    /// its words; Low replaces them; a recovered Ok removes the alert.
    /// Exactly one Warning and one Low announcement, none for the numbers.
    #[gpui::test]
    fn a_low_disk_warning_before_its_health_speaks_once(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::{install_announcer, spoken_log};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let disk = |free_bytes: u64, headroom_s: f64, level: DiskLevel| DiskHealth {
            free_bytes,
            headroom_s,
            level,
        };
        let with_disk = |disk: DiskHealth| recording_with("s1", |r| r.health.disk = Some(disk));
        let step = |h: &Harness, cx: &mut TestAppContext, event: Event| {
            h.event(cx, event);
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            let named = h
                .window
                .update(cx, |view, window, cx| {
                    spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
                .unwrap();
            let disk_nodes: Vec<(String, Role, String)> = named
                .into_iter()
                .filter(|(id, _, _)| id.starts_with("disk-") || id.starts_with("capture-warning"))
                .collect();
            (disk_nodes, announcer.take())
        };
        let warning_alert = disk_alert_text(DiskLevel::Warning).unwrap().to_owned();
        let low_alert = disk_alert_text(DiskLevel::Low).unwrap().to_owned();
        let node = |id: &str, role: Role, text: &str| (id.to_owned(), role, text.to_owned());
        let mut spoken_all = Vec::new();

        // Ok: the numbers only, nothing spoken.
        let ok = disk(40_000_000_000, 90_000., DiskLevel::Ok);
        h.event(cx, with_disk(ok));
        h.act(cx, |view, _, cx| {
            view.tab = RecordingPanelTab::Details;
            cx.notify();
        });
        let (nodes, spoken) = step(&h, cx, with_disk(ok));
        assert_eq!(
            nodes,
            [node(
                "disk-health-0",
                Role::Label,
                &spoken_disk_space_in(Locale::EnUs, &ok)
            )]
        );
        assert!(spoken.iter().all(|(text, _)| !text.contains("Disk")));

        // 1. The agent's warning while the health still says Ok: the
        // Warning alert at once, the warning's own numbers, its thresholds.
        let (nodes, spoken) = step(
            &h,
            cx,
            Event::CaptureWarning {
                session_id: "s1".into(),
                warning: CaptureWarning::DiskLow {
                    free_bytes: 2_500_000_000,
                    headroom_s: 3_000.,
                    stop_below_bytes: 500_000_000,
                    stop_below_s: 600.,
                },
            },
        );
        let stop = disk_stop_text_in(
            Locale::EnUs,
            500_000_000,
            600.,
            crate::ui::format::spoken_length_in,
        );
        let warned = disk(2_500_000_000, 3_000., DiskLevel::Warning);
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &warning_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &warned)
                ),
                node("disk-stop-0", Role::Label, &stop),
            ]
        );
        spoken_all.extend(spoken);

        // 2. The Warning health follows: same node, same words; the numbers
        // are the health's now.
        let health = disk(2_400_000_000, 2_900., DiskLevel::Warning);
        let (nodes, spoken) = step(&h, cx, with_disk(health));
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &warning_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &health)
                ),
                node("disk-stop-0", Role::Label, &stop),
            ]
        );
        assert!(spoken.is_empty(), "one warning, one alert: {spoken:?}");

        // 3. Low: the stopping alert.
        let low = disk(400_000_000, 200., DiskLevel::Low);
        let (nodes, spoken) = step(&h, cx, with_disk(low));
        assert_eq!(
            nodes,
            [
                node("disk-health-alert-0", Role::Alert, &low_alert),
                node(
                    "disk-health-0",
                    Role::Label,
                    &spoken_disk_space_in(Locale::EnUs, &low)
                ),
            ]
        );
        spoken_all.extend(spoken);

        // 4. Recovered: the alert and the warning are gone.
        let recovered = disk(30_000_000_000, 80_000., DiskLevel::Ok);
        let (nodes, spoken) = step(&h, cx, with_disk(recovered));
        assert_eq!(
            nodes,
            [node(
                "disk-health-0",
                Role::Label,
                &spoken_disk_space_in(Locale::EnUs, &recovered)
            )]
        );
        assert!(spoken.is_empty(), "{spoken:?}");

        assert_eq!(
            spoken_all,
            [
                (warning_alert, AnnouncementPriority::High),
                (low_alert, AnnouncementPriority::High),
            ]
        );
    }

    /// Missed live updates: the live notice keeps its words while the
    /// count beside it grows.
    #[gpui::test]
    fn missed_updates_speak_once_while_their_count_grows(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::{install_announcer, spoken_log};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let step = |h: &Harness, cx: &mut TestAppContext, event: Event| {
            h.event(cx, event);
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            let named = h
                .window
                .update(cx, |view, window, cx| {
                    spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
                .unwrap();
            let nodes: Vec<(String, Role, String)> = named
                .into_iter()
                .filter(|(id, _, _)| id.starts_with("live-missed"))
                .collect();
            (nodes, announcer.take())
        };
        step(&h, cx, recording("s1"));
        let notice = missed_updates_notice_in(Locale::EnUs).to_owned();
        let expected = |count: &str| {
            vec![
                ("live-missed".to_owned(), Role::Status, notice.clone()),
                (
                    "live-missed-count".to_owned(),
                    Role::Label,
                    count.to_owned(),
                ),
            ]
        };

        let (nodes, spoken) = step(&h, cx, Event::Lagged { dropped: 3 });
        assert_eq!(nodes, expected("3 updates missed"));
        assert_eq!(spoken, [(notice.clone(), AnnouncementPriority::Medium)]);
        let (nodes, spoken) = step(&h, cx, Event::Lagged { dropped: 9 });
        assert_eq!(nodes, expected("12 updates missed"));
        assert!(spoken.is_empty(), "{spoken:?}");
    }

    /// While a model loads, its live notice keeps the same words and only
    /// elapsed values in worker updates do not turn into frozen counters.
    #[gpui::test]
    fn model_loading_notices_stay_put_without_frozen_counters(cx: &mut TestAppContext) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::{install_announcer, spoken_log};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.run_until_parked();
        announcer.clear();
        let loading = |h: &Harness, cx: &mut TestAppContext, elapsed_ms: u64| {
            h.event(
                cx,
                Event::Preview {
                    session_id: "s1".into(),
                    preview: broscribe_ipc::PreviewState::Loading {
                        model: Some("synthetic-asr".into()),
                        elapsed_ms,
                    },
                },
            );
            h.event(
                cx,
                Event::LiveIdentity {
                    session_id: "s1".into(),
                    identity: LiveIdentityState {
                        status: LiveIdentityStatus::Loading { elapsed_ms },
                        epoch: 1,
                    },
                },
            );
            cx.update_window(h.window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            let named = h
                .window
                .update(cx, |view, window, cx| {
                    spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
                .unwrap();
            let nodes: Vec<(String, Role, String)> = named
                .into_iter()
                .filter(|(id, _, _)| {
                    id.starts_with("live-preview") || id.starts_with("live-identity")
                })
                .collect();
            (nodes, announcer.take())
        };
        let preview = preview_notice_in(
            Locale::EnUs,
            &broscribe_ipc::PreviewState::Loading {
                model: Some("synthetic-asr".into()),
                elapsed_ms: 0,
            },
        )
        .unwrap();
        let identity = identity_notice_in(
            Locale::EnUs,
            &LiveIdentityState {
                status: LiveIdentityStatus::Loading { elapsed_ms: 0 },
                epoch: 1,
            },
        )
        .unwrap();
        let expected = || {
            vec![
                ("live-identity".to_owned(), Role::Status, identity.clone()),
                ("live-preview".to_owned(), Role::Status, preview.clone()),
            ]
        };

        let (nodes, spoken) = loading(&h, cx, 3_200);
        assert_eq!(nodes, expected());
        assert_eq!(
            spoken,
            [
                (preview.clone(), AnnouncementPriority::Medium),
                (identity.clone(), AnnouncementPriority::Medium),
            ]
        );
        let (nodes, spoken) = loading(&h, cx, 9_800);
        assert_eq!(nodes, expected());
        assert!(spoken.is_empty(), "{spoken:?}");
    }

    #[gpui::test]
    fn compact_pill_shrinks_below_legacy_floor_grows_for_attention_fits_largest_and_restores_height(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};

        let h = Harness::new(cx);
        h.event(cx, recording("synthetic"));
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(360.), px(712.)));
        draw(vcx);

        click(vcx, "recording-more-button", Role::Button);
        click(vcx, "panel-compact", Role::MenuItem);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();

        let bare_height = h
            .window
            .update(vcx, |panel, window, _| {
                assert!(panel.compact_layout());
                window.bounds().size.height
            })
            .unwrap();
        assert!(
            bare_height >= px(COMPACT_MIN_HEIGHT) && bare_height < px(160.),
            "compact pill should fit below 160 px (got {bare_height:?})"
        );
        let a11y = vcx.update(crate::ui::a11y_tree::draw_and_read);
        a11y.find("compact-meter-me");
        a11y.find("compact-meter-others");

        // Attention cards grow the compact window beneath the pill.
        h.event(
            vcx,
            Event::Notification(broscribe_ipc::NotificationRequest {
                notice: None,
                id: "final-m-000123".into(),
                title: "Final transcript ready".into(),
                body: "A synthetic meeting is ready.".into(),
                actions: Vec::new(),
                meeting_id: Some("m-000123".into()),
            }),
        );
        draw(vcx);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        tree.find("panel-attention");
        vcx.run_until_parked();
        let with_attention = h
            .window
            .update(vcx, |_, window, _| window.bounds().size.height)
            .unwrap();
        assert!(
            with_attention > bare_height,
            "attention card should grow compact window ({with_attention:?} <= {bare_height:?})"
        );
        draw(vcx);
        let standard_viewport = vcx.update(|window, _| {
            gpui::Bounds::new(gpui::point(px(0.), px(0.)), window.viewport_size())
        });
        let attention_standard = vcx
            .debug_bounds("panel-attention")
            .expect("panel-attention");
        assert!(
            attention_standard.right() <= standard_viewport.right()
                && attention_standard.bottom() <= standard_viewport.bottom(),
            "panel-attention clipped at Standard in {standard_viewport:?}: {attention_standard:?}"
        );

        // At Largest text, compact controls wrap inside the viewport width and auto-grow height.
        set_largest_text(vcx);
        draw(vcx);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        draw(vcx);
        let viewport = vcx.update(|window, _| {
            gpui::Bounds::new(gpui::point(px(0.), px(0.)), window.viewport_size())
        });
        assert!(
            viewport.size.height > with_attention,
            "compact window should grow toward expanded cap at Largest ({:?} <= {with_attention:?})",
            viewport.size.height
        );
        for selector in [
            "recording-visor",
            "compact-audio-levels",
            "visor-elapsed",
            "panel-controls",
            "panel-bookmark",
            "panel-pause",
        ] {
            let bounds = vcx.debug_bounds(selector).expect(selector);
            assert!(
                bounds.right() <= viewport.right() && bounds.bottom() <= viewport.bottom(),
                "{selector} clipped at Largest in {viewport:?}: {bounds:?}"
            );
        }
        let attention_largest = vcx
            .debug_bounds("panel-attention")
            .expect("panel-attention");
        assert!(
            attention_largest.right() <= viewport.right(),
            "panel-attention overflowed horizontally at Largest in {viewport:?}: {attention_largest:?}"
        );

        // Expanding back restores expanded_height.
        click(vcx, "panel-compact", Role::Button);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        h.window
            .update(vcx, |panel, window, _| {
                assert!(!panel.compact_layout());
                assert_eq!(window.bounds().size.height, px(712.));
            })
            .unwrap();
    }

    #[gpui::test]
    fn compact_grace_countdown_keeps_recording_inline_without_duplicate_attention_card(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::ui::install_announcer;
        use crate::ui::kit::dialog_gate::{click, draw};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let h = Harness::new(cx);
        let auto_stop_at = |remaining_s: Option<u64>| {
            recording_auto(
                "s1",
                json!({
                    "enabled": true, "app": teams(), "generation": 4,
                    "reader_available": true,
                    "pending": remaining_s.map(|r| json!({ "reason": "call_ended", "remaining_s": r })),
                    "candidates": []
                }),
            )
        };
        h.event(cx, auto_stop_at(None));
        h.act(cx, |panel, _, cx| {
            panel.compact = true;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(360.), px(120.)));
        draw(vcx);
        announcer.clear();

        h.event(vcx, auto_stop_at(Some(10)));
        draw(vcx);

        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("panel-attention").is_empty());
        let countdown = tree.read(tree.find("auto-stop-countdown"));
        assert_eq!(countdown.0, "Timer");
        assert!(countdown.1.contains("Saving in"), "{countdown:?}");
        for id in ["panel-stop", "panel-pause", "panel-bookmark"] {
            assert_eq!(tree.all(id).len(), 1, "{id} stays during grace");
        }
        let alert = tree.read(tree.find("auto-stop-pending"));
        assert_eq!(
            alert,
            (
                "Alert",
                "Synthetic Teams shows the call has ended. Saving automatically unless you keep recording."
            )
        );
        assert_eq!(tree.all("auto-stop-keep").len(), 1);
        assert_eq!(
            announcer.take(),
            vec![(
                "Synthetic Teams shows the call has ended. Saving automatically unless you keep recording.".to_owned(),
                AnnouncementPriority::High
            )]
        );

        // Countdown ticks update only the timer without repeating the alert.
        h.event(vcx, auto_stop_at(Some(8)));
        draw(vcx);
        assert!(announcer.take().is_empty());

        // Refused Keep recording surfaces feedback in compact mode.
        h.agent
            .answer(|_| Err(refusal("the binding changed (stale_binding)")));
        click(vcx, "auto-stop-keep", Role::Button);
        draw(vcx);
        let err_tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        let status = err_tree.read(err_tree.find("status-autostop-s1-"));
        assert_eq!(status.0, "Alert");
        assert!(status.1.contains("changed meanwhile"), "{status:?}");

        h.agent.answer(|call| match call {
            Call::RecordAutoStop(p) => Ok(json!({
                "enabled": p.enabled, "app": teams(), "generation": 4,
                "reader_available": true, "pending": null, "candidates": []
            })),
            _ => Ok(json!({})),
        });
        click(vcx, "auto-stop-keep", Role::Button);
        assert!(matches!(
            &h.agent.calls()[..],
            [
                Call::RecordAutoStop(first),
                Call::RecordAutoStop(second)
            ] if first.session_id == "s1" && !first.enabled && second.session_id == "s1" && !second.enabled
        ));
    }

    #[gpui::test]
    fn compact_idle_surfaces_start_refusal_retry_error_and_wraps_at_420_largest(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};

        let h = Harness::new(cx);
        h.event(cx, daemon_state(None, json!([]), json!([])));
        h.act(cx, |panel, _, cx| {
            panel.compact = true;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(360.), px(240.)));
        draw(vcx);

        // Refused Start recording surfaces status + recovery action in compact Needs attention.
        h.agent
            .answer(|_| Err(IpcError::new(IpcError::DISK_LOW, "synthetic raw error")));
        click(vcx, "panel-start", Role::Button);
        draw(vcx);
        let refused = vcx.update(crate::ui::a11y_tree::draw_and_read);
        refused.find("panel-attention");
        assert_eq!(
            refused.read(refused.find("panel-start-recovery")),
            ("Button", "Open Storage settings")
        );
        assert!(
            refused
                .nodes
                .iter()
                .any(|n| n.role == "Alert" && n.name.contains("500 MB"))
        );

        // Failed Try again surfaces Control::Retry feedback in compact Needs attention.
        let mut failed_entry = stopped_entry("s-failed", Some("Synthetic session"));
        failed_entry["state"] = json!({ "phase": "failed", "error": "worker crashed" });
        h.event(vcx, daemon_state(None, json!([failed_entry]), json!([])));
        h.agent
            .answer(|_| Err(IpcError::new("not_retryable", "already saved")));
        draw(vcx);
        click(vcx, "visor-retry", Role::Button);
        draw(vcx);
        let retry_tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        retry_tree.find("panel-attention");
        let retry_err = retry_tree.read(retry_tree.find("status-retry-s-failed-"));
        assert_eq!(retry_err.0, "Alert");
        assert!(
            retry_err.1.contains("not waiting for a retry"),
            "{retry_err:?}"
        );

        // Clear status errors cleanly before Largest width wrapping checks, then check 360 px Failed.
        h.act(cx, |panel, _, cx| {
            panel.controls.clear();
            panel.start_refusal = None;
            cx.notify();
        });
        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        set_largest_text(vcx);
        vcx.simulate_resize(size(px(360.), px(712.)));
        draw(vcx);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        draw(vcx);
        let idle_viewport = vcx.update(|window, _| {
            gpui::Bounds::new(gpui::point(px(0.), px(0.)), window.viewport_size())
        });
        let label_bounds = vcx.debug_bounds("visor-state").expect("visor-state");
        assert!(
            label_bounds.size.width >= px(100.) && label_bounds.right() <= idle_viewport.right(),
            "compact Failed label squashed at 360px Largest: {label_bounds:?}"
        );

        // Default 420 px width at 200% Largest keeps compact meters, elapsed time, and controls unclipped.
        h.event(vcx, recording("s-active"));
        vcx.simulate_resize(size(px(420.), px(712.)));
        draw(vcx);
        vcx.update(|window, cx| window.simulate_next_frame(cx));
        vcx.run_until_parked();
        draw(vcx);
        let wide_viewport = vcx.update(|window, _| {
            gpui::Bounds::new(gpui::point(px(0.), px(0.)), window.viewport_size())
        });
        for selector in [
            "recording-visor",
            "compact-audio-levels",
            "visor-elapsed",
            "panel-controls",
            "panel-bookmark",
            "panel-pause",
        ] {
            let bounds = vcx.debug_bounds(selector).expect(selector);
            assert!(
                bounds.right() <= wide_viewport.right()
                    && bounds.bottom() <= wide_viewport.bottom(),
                "{selector} clipped at 420px Largest in {wide_viewport:?}: {bounds:?}"
            );
        }
        let meters = vcx
            .debug_bounds("compact-audio-levels")
            .expect("compact-audio-levels");
        assert!(
            meters.size.width >= px(120.),
            "compact meters squashed at 420px Largest: {meters:?}"
        );
    }

    #[gpui::test]
    fn selected_live_transcript_row_uses_accessible_metadata_colour_in_dark_theme(
        cx: &mut TestAppContext,
    ) {
        use gpui::Rgba;
        use gpui::component::{Theme, ThemeMode};

        cx.update(|cx| {
            crate::ui::theme::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
        });
        cx.update(|cx| {
            let expected = crate::ui::kit::row_metadata_colour(true, cx);
            assert_eq!(expected, cx.theme().foreground);
            assert_ne!(expected, cx.theme().muted_foreground);

            let mut time_el = RecordingPanel::transcript_time("12:48".into(), true, cx);
            assert_eq!(time_el.style().text.color, Some(expected));
            let mut unselected_time = RecordingPanel::transcript_time("12:48".into(), false, cx);
            assert_eq!(
                unselected_time.style().text.color,
                Some(cx.theme().muted_foreground)
            );

            // Verify AA contrast of selected metadata ink on the dark selected row fill.
            let lum = |c: gpui::Hsla| {
                let rgb: Rgba = c.into();
                let lin = [rgb.r, rgb.g, rgb.b].map(|ch| {
                    let v = f64::from(ch);
                    if v <= 0.040_45 {
                        v / 12.92
                    } else {
                        ((v + 0.055) / 1.055).powf(2.4)
                    }
                });
                0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2]
            };
            let (a, b) = (lum(expected), lum(cx.theme().list_active));
            let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
            assert!(
                ratio >= 4.5,
                "dark selected transcript metadata contrast is {ratio:.2}:1"
            );
        });
    }

    #[test]
    fn p3c_save_failure_library_blocked_and_placeholder_table() {
        use broscribe_ipc::recording_words::{JOURNAL_LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN};

        let unknown_issue = JournalIssue {
            session_id: "s-unknown".into(),
            code: JOURNAL_LIBRARY_UNKNOWN.into(),
            corrupt: false,
        };
        let mismatch_issue = JournalIssue {
            session_id: "s-mismatch".into(),
            code: JOURNAL_LIBRARY_MISMATCH.into(),
            corrupt: false,
        };
        let retrying_zero = StoppedRecordingState::Retrying {
            attempts: 0,
            retry_in_s: 30,
            error: Some(JOURNAL_LIBRARY_UNKNOWN.into()),
        };
        assert_eq!(
            save_failure(&retrying_zero, Some(&unknown_issue)),
            Some(SaveFailure::LibraryBlocked { unknown: true })
        );
        assert_eq!(
            save_failure(
                &StoppedRecordingState::Failed {
                    error: Some(JOURNAL_LIBRARY_MISMATCH.into())
                },
                Some(&mismatch_issue)
            ),
            Some(SaveFailure::LibraryBlocked { unknown: false })
        );

        let unknown_text = save_failure_text(
            SaveFailure::LibraryBlocked { unknown: true },
            Some("could not save final transcript"),
        );
        assert!(unknown_text.contains("before BroScribe tracked its library"));
        assert!(!unknown_text.contains("tries again automatically"));
        let mismatch_text = save_failure_text(
            SaveFailure::LibraryBlocked { unknown: false },
            Some("could not save final transcript"),
        );
        assert!(mismatch_text.contains("another library"));
        assert!(!mismatch_text.contains("tries again automatically"));

        let placeholder = StoppedRecordingState::Retrying {
            attempts: 0,
            retry_in_s: 15,
            error: None,
        };
        assert!(is_recovery_placeholder(&placeholder));
        assert_eq!(save_failure(&placeholder, None), None);
        assert_eq!(
            stopped_summary(&placeholder, false, false),
            "Waiting to save"
        );

        // PanelModel.job_running tracks state.jobs.running and clears on Lagged/disconnected.
        let mut model = PanelModel::default();
        let now = Instant::now();
        let mut state_with_job = daemon_state(None, json!([]), json!([]));
        if let Event::State(ref mut s) = state_with_job {
            s.jobs.running = Some(broscribe_ipc::JobProgress {
                job_id: "j-1".into(),
                kind: "record_final".into(),
                meeting_id: None,
                phase: "transcribing".into(),
                fraction: Some(0.5),
                message: None,
                failure_attempt: None,
            });
        }
        assert!(model.apply(&state_with_job, now));
        assert!(model.job_running);
        assert!(model.apply(&Event::Lagged { dropped: 2 }, now));
        assert!(!model.job_running);
        assert!(model.apply(&state_with_job, now));
        assert!(model.job_running);
        model.disconnected();
        assert!(!model.job_running);
    }

    #[gpui::test]
    fn p3c_panel_library_blocked_placeholder_no_tick_and_local_worker_observer(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::a11y_tree;
        use broscribe_ipc::recording_words::{JOURNAL_LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN};

        let h = Harness::new(cx);
        let mut vcx = gpui::VisualTestContext::from_window(h.window.into(), cx);

        // 1. Tier B LibraryBlocked (both unknown and mismatch) never shows "Retrying"
        //    or "tries again automatically", and never starts the 1 Hz countdown ticker.
        for (code, expected_detail) in [
            (
                JOURNAL_LIBRARY_UNKNOWN,
                "before BroScribe tracked its library",
            ),
            (JOURNAL_LIBRARY_MISMATCH, "another library"),
        ] {
            let mut blocked = stopped_entry("s-blocked", Some("Blocked meeting"));
            blocked["state"] = json!({
                "phase": "retrying",
                "attempts": 0,
                "retry_in_s": 45,
                "error": code,
            });
            let mut ev = daemon_state(None, json!([blocked]), json!([]));
            if let Event::State(ref mut s) = ev {
                s.journal_issues.push(JournalIssue {
                    session_id: "s-blocked".into(),
                    code: code.into(),
                    corrupt: false,
                });
            }
            h.event_on_open_library(&mut vcx, ev);
            h.act(&mut vcx, |view, _, _| {
                assert!(
                    !view.ticking(),
                    "Tier B LibraryBlocked ({code}) must never start 1 Hz ticker"
                );
            });
            // Idle expanded visor + stopped_rows.
            let tree = vcx.update(a11y_tree::draw_and_read);
            assert_eq!(
                tree.read(tree.find("visor-state")),
                ("Status", "Needs attention")
            );
            assert!(
                tree.all("visor-retry-countdown").is_empty(),
                "Tier B must not render a retry countdown in idle visor"
            );
            let stopped_words = tree.read(tree.find("stopped-state-s-blocked")).1;
            assert!(
                stopped_words.contains(expected_detail)
                    && !stopped_words.contains("tries again automatically"),
                "stopped_rows must render LibraryBlocked detail without auto-retry: {stopped_words}"
            );
            // Compact idle visor also shows Needs attention without countdown.
            h.act(&mut vcx, |view, _, cx| {
                view.compact = true;
                cx.notify();
            });
            let compact_tree = vcx.update(a11y_tree::draw_and_read);
            assert_eq!(
                compact_tree.read(compact_tree.find("visor-state")),
                ("Status", "Needs attention")
            );
            assert!(compact_tree.all("visor-retry-countdown").is_empty());
            h.act(&mut vcx, |view, _, cx| {
                view.compact = false;
                cx.notify();
            });
        }

        // 2. Recovery placeholder Retrying { attempts: 0, error: None } shows
        //    "Waiting to save" (never "Retrying") and never starts the 1 Hz ticker.
        let mut placeholder = stopped_entry("s-ph", Some("Recovered meeting"));
        placeholder["state"] = json!({
            "phase": "retrying",
            "attempts": 0,
            "retry_in_s": 10,
            "error": null,
        });
        h.event_on_open_library(
            &mut vcx,
            daemon_state(None, json!([placeholder]), json!([])),
        );
        h.act(&mut vcx, |view, _, _| {
            assert!(
                !view.ticking(),
                "recovery placeholder must never start 1 Hz ticker"
            );
        });
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Waiting to save")
        );
        assert!(tree.all("visor-retry-countdown").is_empty());
        assert_eq!(
            tree.read(tree.find("stopped-state-s-ph")),
            ("Status", "Waiting to save")
        );

        // 3. Active capture + saving_stack also shows Needs attention for Tier B.
        let mut active_with_blocked = stopped_entry("s-blocked2", Some("Earlier recording"));
        active_with_blocked["state"] = json!({
            "phase": "retrying",
            "attempts": 0,
            "retry_in_s": 45,
            "error": JOURNAL_LIBRARY_UNKNOWN,
        });
        let mut ev = daemon_state(Some("s-live"), json!([active_with_blocked]), json!([]));
        if let Event::State(ref mut s) = ev {
            s.journal_issues.push(JournalIssue {
                session_id: "s-blocked2".into(),
                code: JOURNAL_LIBRARY_UNKNOWN.into(),
                corrupt: false,
            });
        }
        h.event_on_open_library(&mut vcx, ev);
        let active_tree = vcx.update(a11y_tree::draw_and_read);
        assert!(
            active_tree.nodes.iter().any(|node| {
                node.element_id.as_deref() == Some("other-recording-visor-text")
                    && node.name.contains("Needs attention")
                    && node.name.contains("Earlier recording")
                    && !node.name.contains("Retrying")
            }) || active_tree.nodes.iter().any(|node| {
                node.name.contains("Needs attention")
                    && node.name.contains("Earlier recording")
                    && !node.name.contains("Retrying")
            }),
            "saving_stack must show Needs attention for Tier B: {:?}",
            active_tree
                .nodes
                .iter()
                .map(|n| (&n.element_id, &n.role, &n.name))
                .collect::<Vec<_>>()
        );

        // 4. Local-worker observer updates queued stopped summary with ZERO daemon events.
        let mut queued = stopped_entry("s-q", Some("Queued meeting"));
        queued["state"] = json!({"phase": "queued", "ahead": 0});
        h.event_on_open_library(&mut vcx, daemon_state(None, json!([queued]), json!([])));
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Starts next")
        );

        h.state.update(&mut vcx, |state, cx| {
            state.jobs_mut().active.push(crate::jobs::ActiveJob {
                job_id: "local-1".into(),
                kind: Some("enrich".into()),
                meeting_id: None,
                fraction: Some(0.25),
                message: None,
                source: crate::jobs::JobSource::LocalWorker,
            });
            cx.notify();
        });
        vcx.run_until_parked();
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Starts when 1 task finishes")
        );

        h.state.update(&mut vcx, |state, cx| {
            state.jobs_mut().active.clear();
            cx.notify();
        });
        vcx.run_until_parked();
        let tree = vcx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("visor-state")),
            ("Status", "Starts next")
        );
    }

    #[gpui::test]
    fn panel_language_picker_reorders_live_on_preferred_languages_change(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let h = Harness::new(cx);
        h.event(cx, recording_with("s1", |r| r.language = Some("fr".into())));
        let panel_entity = h.window.entity(cx).unwrap();
        let redraws = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let redraws_c = std::rc::Rc::clone(&redraws);
        let _sub = cx.update(|cx| {
            cx.observe(&panel_entity, move |_, _| {
                redraws_c.set(redraws_c.get() + 1)
            })
        });

        let vcx = &mut gpui::VisualTestContext::from_window(h.window.into(), cx);
        vcx.simulate_resize(size(px(480.), px(760.)));
        draw(vcx);
        click(vcx, "recording-more-button", Role::Button);
        click(vcx, "panel-details", Role::MenuItem);
        draw(vcx);

        // Unrelated config changes must not trigger a spurious RecordingPanel redraw (K40).
        let before_unrelated = redraws.get();
        h.state.update(vcx, |state, cx| {
            let mut cfg = state.config().clone();
            cfg.hotwords = vec!["BroScribe".into()];
            state.set_config(cfg, cx);
        });
        vcx.run_until_parked();
        assert_eq!(redraws.get(), before_unrelated);

        // Updating preferred_languages notifies once and reorders the open Details picker.
        h.state.update(vcx, |state, cx| {
            let mut cfg = state.config().clone();
            cfg.set_preferred_languages(["ja", "pt-BR"]).unwrap();
            state.set_config(cfg, cx);
        });
        vcx.run_until_parked();
        assert_eq!(redraws.get(), before_unrelated + 1);

        let trigger = vcx.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            let combo = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(Role::ComboBox))
                .expect("panel language ComboBox");
            assert_eq!(combo.value(), Some("Français · French"));
            combo.bounds()
        });
        vcx.simulate_click(
            gpui::point(trigger.center().x, trigger.top() + px(12.)),
            Default::default(),
        );
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list_ix = tree
                .nodes
                .iter()
                .position(|node| node.role == "List" && node.name == "Language")
                .expect("open panel language dropdown");
            let items: Vec<_> = tree
                .subtree(list_ix)
                .into_iter()
                .filter(|&ix| tree.nodes[ix].role == "ListItem")
                .map(|ix| {
                    (
                        tree.nodes[ix].name.clone(),
                        tree.nodes[ix].description.clone(),
                    )
                })
                .collect();
            assert_eq!(items[0], ("Automatic".into(), String::new()));
            assert_eq!(
                items[1],
                ("日本語 · Japanese".into(), "In Your languages".into())
            );
            assert_eq!(
                items[2],
                (
                    "Português (Brasil) · Portuguese (Brazil)".into(),
                    "In Your languages".into()
                )
            );
            assert_eq!(items[3].1, "");
        });
    }

    #[gpui::test]
    fn panel_revalidates_library_authority_on_missing_directory_and_reconnect(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, lib, s) = fixtures::state(cx, dir.path());
        let lib_dir = lib.root().to_path_buf();
        let agent = FakeAgent::new();
        let transport: Arc<dyn Transport> = agent.clone();
        let daemon = cx.update(|cx| DaemonClient::detached(transport, cx));
        let notifications = cx.update(|cx| {
            NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().join("data"),
                cx,
            )
        });
        let starter = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        let window = Harness::open(cx, &daemon, &notifications, &state, &starter);

        let state_event = || {
            let Event::State(mut st) = daemon_state(None, json!([]), json!([])) else {
                unreachable!()
            };
            st.library = lib_dir.display().to_string();
            Event::State(st)
        };
        daemon.update(cx, |d, cx| d.received(state_event(), cx));
        cx.run_until_parked();

        let rev1 = window
            .update(cx, |panel, _, cx| panel.library_link_revision(cx))
            .unwrap()
            .expect("matching library should verify initially");

        // Remove the library directory while daemon remains connected:
        // action-time revalidation must immediately fail closed and bump revision.
        let moved = dir.path().join("lib-moved");
        std::fs::rename(&lib_dir, &moved).unwrap();
        window
            .update(cx, |panel, window, cx| {
                panel.open_delete(&s.meeting.to_string(), None, window, cx);
                assert!(
                    panel.delete.is_none(),
                    "delete prompt must fail closed when library moved/missing"
                );
                assert!(
                    panel.library_link_revision(cx).is_none(),
                    "library authority must clear immediately after move"
                );
                assert!(panel.library_match_revision > rev1);
            })
            .unwrap();
        cx.run_until_parked();

        // Restore directory and reconnect daemon: authority recovers with a new revision.
        std::fs::rename(&moved, &lib_dir).unwrap();
        daemon.update(cx, |d, cx| d.lost(None, cx));
        cx.run_until_parked();
        daemon.update(cx, |d, cx| d.received(state_event(), cx));
        cx.run_until_parked();
        let rev2 = window
            .update(cx, |panel, _, cx| panel.library_link_revision(cx))
            .unwrap()
            .expect("authority should recover after restore + reconnect");
        assert!(rev2 > rev1);
    }

    #[cfg(unix)]
    #[gpui::test]
    fn panel_invalidates_library_authority_when_symlink_retargets(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let lib_a = dir.path().join("lib-a");
        let lib_b = dir.path().join("lib-b");
        let _la = broscribe_core::Library::open(&lib_a).unwrap();
        let _lb = broscribe_core::Library::open(&lib_b).unwrap();
        let link = dir.path().join("lib-link");
        std::os::unix::fs::symlink(&lib_a, &link).unwrap();

        let opened = broscribe_core::Library::open(&link).unwrap();
        let s = fixtures::seed(&opened);
        let cli_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cli_calls_for_fake = cli_calls.clone();
        let paths = broscribe_platform::resolve_paths(&broscribe_platform::fakes::FakePaths::new(
            dir.path(),
        ))
        .unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    paths,
                    Default::default(),
                    opened,
                    move |req, _| {
                        cli_calls_for_fake.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        assert!(
                            req.args.iter().any(|a| a == "--expect-library"),
                            "panel delete must bind CLI invocations with --expect-library"
                        );
                        Ok(json!({
                            "owned_audio": [],
                            "jobs_cancelled": 0,
                            "people_affected": 0,
                            "moved_original": false,
                            "preview_confirmation": "tok-lib-a"
                        }))
                    },
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let agent = FakeAgent::new();
        let transport: Arc<dyn Transport> = agent.clone();
        let daemon = cx.update(|cx| DaemonClient::detached(transport, cx));
        let notifications = cx.update(|cx| {
            NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                dir.path().join("data"),
                cx,
            )
        });
        let starter = cx.new(|cx| AgentStarter::new(state.clone(), daemon.clone(), cx));
        let mut panel_entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                RecordingPanel::new(
                    daemon.clone(),
                    notifications.clone(),
                    state.clone(),
                    starter.clone(),
                    window,
                    cx,
                )
            });
            panel_entity = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        let panel = panel_entity.unwrap();

        // Daemon canonicalized `lib-a` at startup while app holds symlink `lib-link -> lib-a`.
        let canon_a = lib_a.canonicalize().unwrap().display().to_string();
        let state_event = || {
            let Event::State(mut st) = daemon_state(None, json!([]), json!([])) else {
                unreachable!()
            };
            st.library = canon_a.clone();
            Event::State(st)
        };
        daemon.update(cx, |d, cx| d.received(state_event(), cx));
        cx.run_until_parked();

        let rev_before = panel
            .read_with(cx, |panel, cx| panel.library_link_revision(cx))
            .expect("symlink to lib-a matches daemon's canonical lib-a");

        // Retarget symlink `lib-link -> lib-b` while raw path strings remain identical.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&lib_b, &link).unwrap();

        // 1) Action-time revalidation must fail closed immediately even before another State event.
        cx.update_window(window.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_delete(&s.meeting.to_string(), None, window, cx);
                assert!(
                    panel.delete.is_none(),
                    "delete prompt must refuse action after symlink retarget"
                );
                assert!(panel.library_link_revision(cx).is_none());
                assert!(panel.library_match_revision > rev_before);
            });
        })
        .unwrap();
        cx.run_until_parked();

        // 2) Retarget back to `lib-a` and verify background `Event::State` revalidation
        //    picks up the change without a disconnect or raw-string change.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&lib_a, &link).unwrap();
        daemon.update(cx, |d, cx| d.received(state_event(), cx));
        cx.run_until_parked();
        let rev_restored = panel
            .read_with(cx, |panel, cx| panel.library_link_revision(cx))
            .expect("background State revalidation should detect symlink restore");
        assert!(rev_restored > rev_before);

        // 3) Retarget to `lib-b` again and verify background `Event::State` revalidation
        //    invalidates authority automatically off the UI thread.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&lib_b, &link).unwrap();
        daemon.update(cx, |d, cx| d.received(state_event(), cx));
        cx.run_until_parked();
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel.library_link_revision(cx).is_none(),
                "background State revalidation must invalidate retargeted symlink"
            );
            assert!(panel.library_match_revision > rev_restored);
        });

        // 4) Open delete prompt while verified on `lib-a`, let dry-run settle into
        //    Planned (with --expect-library), then retarget symlink to `lib-b` before
        //    confirming: DeleteMeetingPrompt must refuse confirmation without invoking CLI.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&lib_a, &link).unwrap();
        daemon.update(cx, |d, cx| d.received(state_event(), cx));
        cx.run_until_parked();
        let prompt = cx
            .update_window(window.into(), |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.open_delete(
                        &s.meeting.to_string(),
                        Some("Lib A Title".into()),
                        window,
                        cx,
                    );
                    panel
                        .delete
                        .as_ref()
                        .map(|(prompt, _)| prompt.clone())
                        .expect("delete prompt should open while verified on lib-a")
                })
            })
            .unwrap();
        cx.run_until_parked();
        let calls_after_plan = cli_calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            calls_after_plan, 1,
            "dry-run preview should run once on lib-a"
        );
        prompt.read_with(cx, |prompt, _| {
            assert!(
                matches!(
                    prompt.phase(),
                    crate::views::delete_meeting::DeletePhase::Planned(_)
                ),
                "dry-run preview should settle into Planned"
            );
        });
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&lib_b, &link).unwrap();
        prompt.update(cx, |prompt, cx| {
            prompt.confirm(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            cli_calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_after_plan,
            "confirm after symlink retarget must fail closed without invoking CLI on lib-b"
        );
        prompt.read_with(cx, |prompt, _| {
            assert!(
                matches!(
                    prompt.phase(),
                    crate::views::delete_meeting::DeletePhase::Failed(_)
                ),
                "confirm across retargeted symlink must transition to Failed"
            );
        });
    }
}
