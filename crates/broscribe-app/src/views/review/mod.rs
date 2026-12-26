//! Review queue (design §4 "Review queue", plan §4.4): speakers across
//! meetings grouped by voice, most distinct meetings first (`ops::configured_review_queue`).
//! Each row shows the meeting, the speaker's first words, the suggestion and
//! voice samples (the shared [`SampleControls`]: the longest line first,
//! Previous / Next through `ops::sample_clips`, the line played shown under
//! the row). Keys on the focused list: `Enter` accepts the suggestion or
//! opens the picker when there is none, `R` rejects, and `N` names the
//! speaker (the shared [`PersonPicker`]: search
//! People, Return or a click chooses an existing match by ID, and the final
//! option offers a typed name. Escape cancels), `D` is "Can't tell"
//! (dismisses the speaker from review without naming it; "Dismissed — Undo"
//! follows in the message area), the navigation keys move between rows,
//! and `Space` plays or stops the sample. A choice names the speaker the picker was opened for, never the
//! row selected meanwhile; leaving the review queue cancels the picker.
//! The Dismissed tab lists every dismissed speaker with Restore.
//!
//! Accepting and naming apply the speaker's centroid immediately and queue a
//! `confirm-samples` job for the queue worker (plan §8 item 18) through the
//! meeting view's `name_with_history`; core requests the speaker
//! recheck in the same write. The message says only what was saved ("name
//! saved as …, checking other speakers"); the recheck block below it
//! follows the recheck's job (this view's meeting first, then the other
//! meetings, links to the meetings it changed, meetings waiting while
//! busy), across navigation and agent reconnects, and rows reload as its
//! writes land. Rejecting goes through `ops::reject_suggestion`
//! (rejections are remembered by core); "Can't tell" and Restore through
//! `ops::dismiss_review` / `ops::restore_review`. Every decision is fenced
//! by the speakers as read with the row. All library work runs on the
//! background executor.
//!
//! Mounting: `cx.new(|cx| ReviewView::new(state.clone(), window, cx))` once
//! per window, rendered for [`Route::Review`](crate::state::Route::Review);
//! focus it on navigation (`view.focus_handle(cx).focus(window, cx)`) so the
//! keys work without a click.

mod focus;
mod identity;
pub(crate) mod identity_checks;
mod live_conflicts;
mod render;
mod short_reviews;

pub(crate) use render::{render, render_identify};

#[cfg(test)]
use gpui::AppContext as _;

use crate::ui::kit::{self, BadgeTone, Button, OpenRowMenu, RowPopup, StatusKind, button};
use std::collections::HashMap;
use std::sync::Arc;

use broscribe_core::config::Config;
use broscribe_core::index::ReviewItem;
use broscribe_core::live_identity::{LiveReviewMeeting, RecordedSpeakerNaming};
use broscribe_core::ops::{
    self, DismissOutcome, DismissedRow, ReviewEntry, SampleClip, SpeakerFence,
};
use broscribe_core::queue::{JobId, JobState};
use broscribe_core::schema::{Assignment, Meeting, RecordingState};
use broscribe_core::{Library, MeetingId, PersonId, Result, SpeakerId};
use gpui::component::{
    ActiveTheme as _, Sizable as _,
    button::ButtonVariants as _,
    input::{Redo, Undo},
    kbd::Kbd,
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, Keystroke, ParentElement as _, Render, Role, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::{self, failure_text};
use crate::learning::{self, Focus, RecheckText};
use crate::state::{AppState, Route};
use crate::ui::title;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::meeting::{Naming, PersonLabel, name_with_history};
use crate::views::people::{ClipSource, SamplePlayback};
use crate::views::person_picker::{PersonChoice, PersonPicker, PersonPickerEvent, VoiceTarget};
use crate::views::speaker_review::{
    DismissalTimes, ReviewDismissal, SampleControls, SampleCursor, SampleKeyboard,
    apply_review_dismissal, clip_of, group_dismissal_times,
};

// Keep this shorter than the core retention grace so Undo can still restore.
const REVIEW_UNDO_WINDOW: std::time::Duration = std::time::Duration::from_secs(
    broscribe_core::retention::DISMISS_GRACE.num_seconds() as u64 - 60,
);

gpui::actions!(
    review,
    [
        Decide,
        Reject,
        Name,
        Dismiss,
        PlaySample,
        PreviousSample,
        NextSample
    ]
);

// ---- model (pure, tested) ----

/// What a key does in the focused review list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewKey {
    Accept,
    Reject,
    Name,
    Dismiss,
    Up,
    Down,
    First,
    Last,
    PageUp,
    PageDown,
    Play,
    Previous,
    Next,
}

/// The review action of `keystroke`; `None` for other keys and for
/// Command / Control / Option / Fn chords (Shift is allowed: `R` = `r`).
pub fn review_key(keystroke: &Keystroke) -> Option<ReviewKey> {
    let m = &keystroke.modifiers;
    if m.control || m.alt || m.platform || m.function {
        return None;
    }
    Some(match keystroke.key.as_str() {
        "enter" => ReviewKey::Accept,
        "r" => ReviewKey::Reject,
        "n" => ReviewKey::Name,
        "d" => ReviewKey::Dismiss,
        "up" => ReviewKey::Up,
        "down" => ReviewKey::Down,
        "home" => ReviewKey::First,
        "end" => ReviewKey::Last,
        "pageup" => ReviewKey::PageUp,
        "pagedown" => ReviewKey::PageDown,
        "space" => ReviewKey::Play,
        "left" if !m.shift => ReviewKey::Previous,
        "right" if !m.shift => ReviewKey::Next,
        _ => return None,
    })
}

/// The selection after moving one row up or down in a list of `len` rows.
pub fn step(selected: usize, len: usize, down: bool) -> usize {
    if len == 0 {
        0
    } else if down {
        (selected + 1).min(len - 1)
    } else {
        selected.saturating_sub(1)
    }
}

/// The person `Enter` accepts: the auto-name or the suggestion.
pub fn accept_target(item: &ReviewItem) -> Option<&PersonId> {
    match item.assignment {
        Assignment::Auto => item.person_id.as_ref(),
        Assignment::Suggested => item.suggested_person_id.as_ref(),
        Assignment::Confirmed | Assignment::None => None,
    }
}

/// One speaker waiting for review, with the clips played as their samples.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewRow {
    pub entry: ReviewEntry,
    activity: Option<broscribe_readers::evidence::ActivityEvidence>,
    /// The recording the samples play from; missing without one.
    pub source: Option<ClipSource>,
    /// `ops::sample_clips` of the speaker, in rank order.
    pub samples: Vec<SampleClip>,
    /// The meeting's speakers (analysis and grouping) as read with this
    /// row: a decision is refused once they changed. Missing when the
    /// canonical meeting could not be read.
    pub fence: Option<Arc<SpeakerFence>>,
    /// Canonical data shared by the rows from this meeting. Rank a voice
    /// only when a picker needs the displayed speaker's snapshot.
    voice_meeting: Option<Arc<Meeting>>,
}

impl ReviewRow {
    fn conflict_text(&self, cx: &App) -> Option<String> {
        let speaker = self.entry.item.speaker_id;
        let conflict = self
            .voice_meeting
            .as_ref()?
            .speaker(speaker)?
            .identity_conflict
            .as_ref()?;
        let person =
            |id: &PersonId| conflict_name_in(i18n::locale(cx), id, &self.entry.conflict_names);
        Some(conflict_message(speaker, conflict, person, cx))
    }

    fn speaker_revision(&self) -> Option<String> {
        let meeting = self.voice_meeting.as_ref()?;
        let speaker = meeting.speaker(self.entry.item.speaker_id)?;
        Some(ops::speaker_revision(meeting, speaker))
    }

    fn voice_target(&self) -> Option<Arc<VoiceTarget>> {
        self.voice_meeting
            .as_ref()
            .and_then(|meeting| VoiceTarget::from_slim(meeting, self.entry.item.speaker_id))
            .map(Arc::new)
    }

    pub fn key(&self) -> RowKey {
        (
            self.entry.item.meeting_id.clone(),
            self.entry.item.speaker_id,
        )
    }
}

fn conflict_base_in(locale: Locale, label: &ops::ConflictName) -> &str {
    label.name.as_deref().unwrap_or_else(|| {
        i18n::t_in(
            locale,
            if label.is_self {
                Key::PeopleListMe
            } else {
                Key::ReviewConflictUnknown
            },
        )
    })
}

/// Core disambiguates English display names. An unnamed self and a profile
/// named "Moi" or "Eu" can first become indistinguishable after translation.
pub(crate) fn conflict_name_in(
    locale: Locale,
    id: &PersonId,
    labels: &std::collections::BTreeMap<PersonId, ops::ConflictName>,
) -> String {
    let Some(label) = labels.get(id) else {
        return i18n::t_in(locale, Key::ReviewConflictUnknown).to_owned();
    };
    let name = conflict_base_in(locale, label);
    if !labels
        .iter()
        .any(|(other, peer)| other != id && conflict_base_in(locale, peer) == name)
    {
        return name.to_owned();
    }
    use ops::ConflictHint;
    match &label.hint {
        Some(ConflictHint::Detail(detail)) => format!("{name} ({detail})"),
        Some(ConflictHint::You) => {
            format!(
                "{name} ({})",
                i18n::t_in(locale, Key::ReviewPickerYouDetail)
            )
        }
        Some(ConflictHint::Caption) => {
            i18n::fmt_in(locale, Key::ReviewConflictCaptionName, &[("name", name)])
        }
        Some(ConflictHint::Profile) | None => profile_name_in(locale, id, name),
    }
}

fn profile_name_in(locale: Locale, id: &PersonId, name: &str) -> String {
    i18n::fmt_in(
        locale,
        Key::ReviewProfile,
        &[("name", name), ("id", id.short_hex())],
    )
}

/// Review and Meeting use the same voice label and conflict explanation.
pub(crate) fn conflict_message(
    speaker: SpeakerId,
    conflict: &ops::IdentityConflict,
    person: impl Fn(&PersonId) -> String,
    cx: &App,
) -> String {
    let lines = conflict
        .lines
        .iter()
        .map(|line| {
            i18n::fmt(
                Key::ReviewConflictLine,
                &[
                    ("name", &person(&line.person_id)),
                    ("time", &broscribe_core::render::format_hms(line.start)),
                ],
                cx,
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let voice = voice_name(speaker, cx);
    let with_lines = |key, name: &str| {
        i18n::fmt(
            key,
            &[("voice", &voice), ("name", name), ("lines", &lines)],
            cx,
        )
    };
    if let Some(caption) = &conflict.unlinked_caption {
        with_lines(Key::ReviewConflictCaption, caption)
    } else if let Some(id) = &conflict.candidate {
        let name = person(id);
        match (conflict.rejected, lines.is_empty()) {
            (true, true) => i18n::fmt(
                Key::ReviewConflictRejected,
                &[("voice", &voice), ("name", &name)],
                cx,
            ),
            (true, false) => with_lines(Key::ReviewConflictRejectedLines, &name),
            (false, _) => with_lines(Key::ReviewConflictMatch, &name),
        }
    } else {
        i18n::fmt(
            Key::ReviewConflictLines,
            &[("voice", &voice), ("lines", &lines)],
            cx,
        )
    }
}

/// A row's identity across reloads.
pub type RowKey = (MeetingId, SpeakerId);

const WAITING_ROW: &str = "review-row";
const DISMISSED_ROW: &str = "review-dismissed";

/// The queue, checks and merge previews carry display strings. Only the
/// unnamed self profile should be relabeled when the app language changes.
#[derive(Default)]
pub(super) struct ReviewNames {
    pub(super) unnamed_self: Option<PersonId>,
}

impl ReviewNames {
    fn load(lib: &Library) -> Result<Self> {
        use broscribe_core::index::Index;
        let unnamed_self = match Index::open_readonly(lib.root()) {
            Ok(index) => index.unnamed_self_id()?,
            Err(broscribe_core::Error::NotFound(_)) if !Index::path(lib.root()).exists() => lib
                .self_person()?
                .filter(|person| person.name.trim().is_empty())
                .map(|person| person.id),
            Err(error) => return Err(error),
        };
        Ok(Self { unnamed_self })
    }

    pub(super) fn label(&self, id: &PersonId, name: &str) -> PersonLabel {
        if self.unnamed_self.as_ref() == Some(id) {
            PersonLabel::Me
        } else {
            PersonLabel::Name(name.to_owned())
        }
    }

    fn candidate(
        &self,
        id: &PersonId,
        name: String,
        naming: Option<&NamingSession>,
    ) -> ops::ConflictName {
        let is_self = self.unnamed_self.as_ref() == Some(id);
        ops::ConflictName {
            name: (!is_self).then_some(name),
            is_self,
            hint: naming
                .and_then(|n| n.reference_labels.get(id))
                .and_then(|label| label.hint.clone()),
        }
    }

    fn picked_profile(
        &self,
        id: &PersonId,
        picker: &PersonPicker,
        naming: Option<&NamingSession>,
    ) -> Option<ChoiceLabel> {
        // A search can narrow the picker down to one of the voice
        // options, or show names that aren't among those options.
        let mut peers = naming
            .map(|n| n.reference_labels.clone())
            .unwrap_or_default();
        for person in picker.candidates() {
            let label = self.candidate(&person.id, person.name.clone(), naming);
            peers.insert(person.id.clone(), label);
        }
        peers.contains_key(id).then(|| ChoiceLabel::Profile {
            id: id.clone(),
            peers: Arc::new(peers),
        })
    }

    pub(super) fn display<'a>(&self, id: &PersonId, name: &'a str, locale: Locale) -> &'a str {
        if self.unnamed_self.as_ref() == Some(id) {
            i18n::t_in(locale, Key::PeopleListMe)
        } else {
            name
        }
    }

    fn proposal<'a>(
        &self,
        item: &'a ReviewItem,
        locale: Locale,
    ) -> Option<(Key, &'a str, Option<f32>)> {
        let (kind, name, score) = proposal(item)?;
        let name = accept_target(item).map_or(name, |id| self.display(id, name, locale));
        Some((kind, name, score))
    }

    fn suggests_self(&self, item: &ReviewItem) -> bool {
        self.unnamed_self.is_some() && self.unnamed_self.as_ref() == accept_target(item)
    }

    fn action_name<'a>(&self, item: &'a ReviewItem, locale: Locale) -> Option<&'a str> {
        let (_, name, _) = proposal(item)?;
        Some(if self.suggests_self(item) {
            i18n::t_in(locale, Key::ReviewMyProfile)
        } else {
            name
        })
    }

    fn pair<'a>(
        &self,
        pair: &ops::PersonPair,
        names: &'a [String; 2],
        locale: Locale,
    ) -> [&'a str; 2] {
        [
            self.display(&pair.0, &names[0], locale),
            self.display(&pair.1, &names[1], locale),
        ]
    }
}

/// Primary naming work, separately reachable unresolved transcription
/// quality, the speakers dismissed with "Can't tell", and the meetings with
/// names given during the recording that were not applied.
#[derive(Default)]
pub struct ReviewSnapshot {
    names: ReviewNames,
    pub rows: Vec<ReviewRow>,
    decision_count: usize,
    short_preview: Option<Result<ops::ShortReviewPreview>>,
    pub without_transcript: Vec<ReviewEntry>,
    pub dismissed: Vec<DismissedEntry>,
    /// `live_identity::live_reviews`: reviewed in each meeting's view.
    pub live: Vec<LiveReviewMeeting>,
    live_evidence: live_conflicts::Evidence,
    latest_live_naming: Option<RecordedSpeakerNaming>,
    identity: identity::Snapshot,
    identity_checks: identity_checks::Snapshot,
}

/// A speaker dismissed from review, with the meeting's speakers as read
/// with it (Restore is refused once they changed; missing when the meeting
/// could not be read).
#[derive(Clone, Debug, PartialEq)]
pub struct DismissedEntry {
    pub row: DismissedRow,
    pub fence: Option<Arc<SpeakerFence>>,
    revision: Option<String>,
    pub source: Option<ClipSource>,
    pub samples: Vec<SampleClip>,
}

impl DismissedEntry {
    pub fn key(&self) -> RowKey {
        (self.row.meeting_id.clone(), self.row.speaker_id)
    }
}

#[derive(Clone, Copy)]
enum ReviewCountLabel {
    Speakers,
    Decisions,
}

fn review_summary_in(
    locale: Locale,
    rows: usize,
    without_transcript: usize,
    dismissed: usize,
    label: ReviewCountLabel,
) -> String {
    let (empty, counted) = match label {
        ReviewCountLabel::Speakers => (Key::ReviewNoneWaiting, PluralKey::ReviewSpeakers),
        ReviewCountLabel::Decisions => (Key::ReviewNoDecisions, PluralKey::NavReviewDecisions),
    };
    let mut parts = vec![if rows == 0 {
        i18n::t_in(locale, empty).to_owned()
    } else {
        i18n::plural_in(locale, counted, rows as u64)
    }];
    if rows == 0 && without_transcript > 0 {
        parts.push(i18n::plural_in(
            locale,
            PluralKey::ReviewWithoutCount,
            without_transcript as u64,
        ));
    }
    if dismissed > 0 {
        parts.push(i18n::plural_in(
            locale,
            PluralKey::ReviewDismissedCount,
            dismissed as u64,
        ));
    }
    parts.join(" · ")
}

/// The review queue with sample clips, and the dismissed speakers (reads the
/// disk: background executor). Merged members never appear: their group is
/// reviewed as its kept speaker.
#[cfg(test)]
pub fn load_review(lib: &Library) -> Result<ReviewSnapshot> {
    load_review_with_identity(lib, &Config::default())
}

fn load_review_with_identity(lib: &Library, config: &Config) -> Result<ReviewSnapshot> {
    let mut files = ops::ReviewFiles::new(lib);
    let work = ops::review_work_using(lib, config, &mut files)?;
    let decision_count = work.decision_count();
    let queue = work.queue;
    let mut identity = identity::Snapshot {
        pending: work.pending_merge,
        ..Default::default()
    };
    match work.duplicates {
        Ok(duplicates) => identity.duplicates = duplicates,
        Err(error) => identity.duplicate_error = Some(error),
    }
    let identity_checks = Some(work.identity_checks);
    let short_preview = queue
        .entries
        .iter()
        .any(|entry| entry.too_short)
        .then(|| ops::ShortReviewPreview::read_using(config, &queue, &mut files));
    let dismissed_rows = ops::dismissed_speakers_using(lib, &mut files)?;
    let mut evidence = broscribe_readers::evidence::EvidenceReader::new(lib);
    let mut activities = HashMap::new();
    let mut loaded: HashMap<MeetingId, (Arc<Meeting>, Arc<SpeakerFence>)> = HashMap::new();
    for id in queue
        .entries
        .iter()
        .map(|entry| &entry.item.meeting_id)
        .chain(dismissed_rows.iter().map(|row| &row.meeting_id))
    {
        if !loaded.contains_key(id)
            && let Ok((_, meeting)) = files.find(id)
        {
            let fence = Arc::new(SpeakerFence::of(meeting));
            loaded.insert(id.clone(), (Arc::clone(meeting), fence));
        }
    }
    let clips_by_meeting: HashMap<&MeetingId, ops::MeetingSampleClips<'_>> = loaded
        .iter()
        .map(|(id, (meeting, _))| (id, ops::MeetingSampleClips::new(meeting)))
        .collect();
    let slim_voice_meetings: HashMap<&MeetingId, Arc<Meeting>> = loaded
        .iter()
        .map(|(id, (meeting, _))| {
            (
                id,
                Arc::new(crate::views::person_picker::slim_for_voice_ranking(meeting)),
            )
        })
        .collect();
    let mut rows = Vec::new();
    let mut without_transcript = Vec::new();
    for entry in queue.entries {
        let item = &entry.item;
        let meeting = loaded.get(&item.meeting_id);
        if meeting
            .as_ref()
            .is_some_and(|(m, _)| ops::is_grouped_member(m, item.speaker_id))
        {
            continue;
        }
        if entry.without_transcript {
            without_transcript.push(entry);
            continue;
        }
        let clips = clips_by_meeting.get(&item.meeting_id);
        let activity = meeting.and_then(|(m, _)| {
            let voice = m.speaker(item.speaker_id)?;
            if voice.auto_source != Some(broscribe_core::schema::AutoNameSource::UiActivity)
                || ops::SpeakerState::of(voice).person_id.as_ref() != accept_target(item)
            {
                return None;
            }
            let (dir, _) = files.find(&item.meeting_id).ok()?;
            activities
                .entry(item.meeting_id.clone())
                .or_insert_with(|| evidence.for_meeting(dir, m).unwrap_or_default())
                .remove(&item.speaker_id)
        });
        rows.push(ReviewRow {
            activity,
            source: meeting.as_ref().and_then(|(m, _)| sample_source(m)),
            samples: meeting
                .as_ref()
                .map(|(m, _)| review_samples(m, clips, item.speaker_id))
                .unwrap_or_default(),
            fence: meeting.as_ref().map(|(_, fence)| Arc::clone(fence)),
            voice_meeting: slim_voice_meetings.get(&item.meeting_id).map(Arc::clone),
            entry,
        });
    }
    let dismissed = dismissed_rows
        .into_iter()
        .map(|row| {
            let meeting = loaded.get(&row.meeting_id);
            let clips = clips_by_meeting.get(&row.meeting_id);
            DismissedEntry {
                source: meeting.as_ref().and_then(|(m, _)| sample_source(m)),
                samples: clips.map_or_else(Vec::new, |c| c.sample_clips(row.speaker_id)),
                fence: meeting.as_ref().map(|(_, fence)| Arc::clone(fence)),
                revision: meeting.as_ref().and_then(|(meeting, _)| {
                    meeting
                        .speaker(row.speaker_id)
                        .map(|speaker| ops::speaker_revision(meeting, speaker))
                }),
                row,
            }
        })
        .collect();
    let live_evidence = live_conflicts::Evidence::read(lib, &work.live, &mut files);
    identity.apply_groups(queue.groups, &mut rows);
    rows.sort_by_key(|row| (row.entry.too_short, row.entry.identity_conflict.is_some()));
    Ok(ReviewSnapshot {
        names: ReviewNames::load(lib)?,
        rows,
        decision_count,
        short_preview,
        without_transcript,
        dismissed,
        live: work.live,
        live_evidence,
        latest_live_naming: work.latest_live_naming,
        identity,
        identity_checks,
    })
}

fn review_samples(
    meeting: &Meeting,
    clips: Option<&ops::MeetingSampleClips<'_>>,
    speaker: SpeakerId,
) -> Vec<SampleClip> {
    let conflict = meeting
        .speaker(speaker)
        .and_then(|speaker| speaker.identity_conflict.as_ref());
    if let Some(conflict) = conflict {
        let clips: Vec<_> = conflict
            .lines
            .iter()
            .filter_map(|line| {
                let segment = meeting.segments.iter().find(|segment| {
                    segment.id == line.segment_id
                        && segment.start == line.start
                        && segment.end == line.end
                })?;
                let end = segment.end.min(segment.start + ops::MAX_SAMPLE_S);
                (segment.start.is_finite() && segment.start >= 0. && end > segment.start).then(
                    || SampleClip {
                        start: segment.start,
                        end,
                        text: segment.text.clone(),
                    },
                )
            })
            .take(ops::MAX_SAMPLES)
            .collect();
        if !clips.is_empty() {
            return clips;
        }
    }
    clips.map_or_else(
        || ops::sample_clips(meeting, speaker),
        |c| c.sample_clips(speaker),
    )
}

fn sample_source(meeting: &Meeting) -> Option<ClipSource> {
    let rec = meeting
        .recording
        .as_ref()
        .filter(|r| r.state != RecordingState::Deleted)?;
    Some(ClipSource::Meeting {
        meeting_id: meeting.id.clone(),
        sha256: Some(rec.sha256.clone()),
    })
}

fn voice_name(speaker: SpeakerId, cx: &App) -> String {
    voice_name_in(speaker, i18n::locale(cx))
}

fn voice_name_in(speaker: SpeakerId, locale: Locale) -> String {
    crate::ui::format::voice_label_in(locale, speaker)
}

fn review_cause_in(locale: Locale, error: &broscribe_core::Error) -> String {
    let broscribe_core::Error::Service { code, message } = error else {
        return jobs::core_user_text_in(locale, error);
    };
    // The local selection checks can finish after a language switch.
    let key = match *code {
        "review_selection_changed" => Key::ReviewMatchesChanged,
        "review_pending_merge_changed" => Key::ReviewPendingChanged,
        "review_duplicate_changed" => Key::ReviewDuplicateChanged,
        "review_suggestion_changed" => Key::ReviewSuggestionChanged,
        // Short-review previews wrap file errors as a service code and message.
        _ => return jobs::answer_in(locale, code, message),
    };
    i18n::t_in(locale, key).into()
}

fn review_failure_in(locale: Locale, heading: Key, error: &broscribe_core::Error) -> String {
    failure_text(
        i18n::t_in(locale, heading),
        &review_cause_in(locale, error),
        "",
    )
}

/// Store the last message and up to 20 history entries in each supported
/// language so switching languages needs neither the row nor the raw result.
#[derive(Clone, Debug)]
struct ReviewText(HashMap<Locale, String>);

impl ReviewText {
    fn new(render: impl Fn(Locale) -> String) -> Self {
        Self(HashMap::from(
            Locale::ALL.map(|locale| (locale, render(locale))),
        ))
    }

    fn failure(heading: Key, error: &broscribe_core::Error) -> Self {
        Self::new(|locale| review_failure_in(locale, heading, error))
    }

    fn text_in(&self, locale: Locale) -> &str {
        &self.0[&locale]
    }
}

impl From<Key> for ReviewText {
    fn from(key: Key) -> Self {
        Self::new(|locale| i18n::t_in(locale, key).into())
    }
}

fn count_text(value: usize, cx: &App) -> String {
    crate::ui::format::integer_in(i18n::locale(cx), value)
}

fn voice_label_in(speaker: SpeakerId, title: Option<&str>, locale: Locale) -> String {
    let name = voice_name_in(speaker, locale);
    match title.filter(|title| !title.trim().is_empty()) {
        Some(title) => i18n::fmt_in(
            locale,
            Key::ReviewVoiceIn,
            &[("name", &name), ("title", title)],
        ),
        None => i18n::fmt_in(locale, Key::ReviewVoiceUntitled, &[("name", &name)]),
    }
}

fn voice_in(speaker: SpeakerId, title: Option<&str>, cx: &App) -> String {
    voice_label_in(speaker, title, i18n::locale(cx))
}

fn picker_label(speaker: SpeakerId, title: Option<&str>, cx: &App) -> String {
    i18n::fmt(
        Key::ReviewNameFor,
        &[("voice", &voice_in(speaker, title, cx))],
        cx,
    )
}

fn voice_label(item: &ReviewItem, cx: &App) -> String {
    voice_in(item.speaker_id, item.meeting_title.as_deref(), cx)
}

fn title_or_untitled<'a>(title: Option<&'a str>, cx: &App) -> &'a str {
    title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| i18n::t(Key::CommonUntitledMeeting, cx))
}

fn duration(seconds: f64, spoken: bool, cx: &App) -> String {
    crate::ui::format::review_duration_in(i18n::locale(cx), seconds, spoken)
}

fn voice_score(score: f32, cx: &App) -> String {
    crate::ui::format::voice_score_number_in(i18n::locale(cx), score)
}

#[cfg(test)]
fn speaker_label(item: &ReviewItem) -> String {
    label_of(item.speaker_id, item.meeting_title.as_deref())
}

#[cfg(test)]
fn speaker_name(speaker: SpeakerId) -> String {
    voice_name_in(speaker, Locale::EnUs)
}

#[cfg(test)]
fn label_of(speaker: SpeakerId, meeting_title: Option<&str>) -> String {
    let name = speaker_name(speaker);
    match meeting_title.filter(|title| !title.trim().is_empty()) {
        Some(title) => format!("{name} in “{title}”"),
        None => format!("{name} in an untitled meeting"),
    }
}

fn proposal(item: &ReviewItem) -> Option<(Key, &str, Option<f32>)> {
    match item.assignment {
        Assignment::Auto => Some((
            Key::ReviewAutomatic,
            item.person_name.as_deref()?,
            item.score,
        )),
        Assignment::Suggested => Some((
            Key::ReviewSuggested,
            item.suggested_name.as_deref()?,
            item.suggested_score,
        )),
        _ => None,
    }
}

// ---- view ----

/// A choice can remain staged while the interface language changes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ChoiceLabel {
    Person(PersonLabel),
    Profile {
        id: PersonId,
        peers: Arc<std::collections::BTreeMap<PersonId, ops::ConflictName>>,
    },
}

impl ChoiceLabel {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Person(name) => name.text_in(locale).to_owned(),
            Self::Profile { id, peers } => conflict_name_in(locale, id, peers),
        }
    }

    fn action_text_in(
        &self,
        locale: Locale,
        names: &ReviewNames,
        person: Option<&PersonId>,
    ) -> String {
        let name = self.text_in(locale);
        // A search result can sit outside the voice options. Its saved name
        // can still match the translated self label after the picker closes.
        if let (Some(id), Some(own)) = (person, &names.unnamed_self)
            && name == i18n::t_in(locale, Key::PeopleListMe)
        {
            if id == own {
                return i18n::t_in(locale, Key::ReviewMyProfile).to_owned();
            }
            return profile_name_in(locale, id, &name);
        }
        name
    }
}

#[derive(Clone)]
enum Action {
    Accept(PersonId),
    Reject(PersonId),
    Name {
        choice: PersonChoice,
        label: Option<ChoiceLabel>,
        /// The meeting's speakers when the picker opened.
        fence: Arc<SpeakerFence>,
        revision: Option<String>,
    },
    /// "Can't tell" (`true`) or Restore (`false`).
    Dismiss(bool),
    UndoDismiss {
        previous: DismissalTimes,
        retry: Option<Box<UndoDismiss>>,
    },
}

enum RowCommand {
    Open,
    Identify,
    Play,
    Name,
    Decide(Action),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    Accept,
    Reject,
    Name,
    Dismiss,
    Restore,
    Undo,
}

impl Decision {
    fn label(self, saving: bool, cx: &App) -> &'static str {
        match (self, saving) {
            (Self::Accept, false) => i18n::t(Key::ReviewAccept, cx),
            (Self::Reject, false) => i18n::t(Key::ReviewReject, cx),
            (Self::Name, false) => i18n::t(Key::ReviewName, cx),
            (Self::Dismiss, false) => i18n::t(Key::ReviewCantTell, cx),
            (Self::Restore, false) => i18n::t(Key::ReviewRestore, cx),
            (Self::Undo, false) => i18n::t(Key::MenuEditUndo, cx),
            (Self::Accept, true) => i18n::t(Key::ReviewConfirming, cx),
            (Self::Reject, true) => i18n::t(Key::ReviewRejecting, cx),
            (Self::Name, true) => i18n::t(Key::ReviewNaming, cx),
            (Self::Dismiss, true) => i18n::t(Key::ReviewDismissing, cx),
            (Self::Restore | Self::Undo, true) => i18n::t(Key::ReviewRestoring, cx),
        }
    }
}

impl Action {
    fn decision(&self) -> Decision {
        match self {
            Self::Accept(_) => Decision::Accept,
            Self::Reject(_) => Decision::Reject,
            Self::Name { .. } => Decision::Name,
            Self::Dismiss(true) => Decision::Dismiss,
            Self::Dismiss(false) => Decision::Restore,
            Self::UndoDismiss { .. } => Decision::Undo,
        }
    }
}

enum Done {
    Named(Naming, Option<Box<ops::ReviewEdit>>),
    Rejected,
    Dismissed(DismissOutcome, Option<DismissalSnapshot>),
}

#[derive(Clone)]
struct DismissalSnapshot {
    revision: String,
    previous: DismissalTimes,
}

/// "Dismissed — Undo" after "Can't tell": restores the previous dismissals.
#[derive(Clone)]
struct UndoDismiss {
    key: RowKey,
    meeting_title: Option<String>,
    fence: Arc<SpeakerFence>,
    group: Option<Vec<focus::RestoreOccurrence>>,
    dismissal: Option<DismissalSnapshot>,
    /// Its offer ends after [`REVIEW_UNDO_WINDOW`] unless a newer one replaced it.
    generation: u64,
}

/// The picker open on one row; a choice names that row's speaker.
struct NamingSession {
    key: RowKey,
    meeting_title: Option<String>,
    fence: Arc<SpeakerFence>,
    revision: Option<String>,
    group: Option<Arc<identity::Group>>,
    generation: u64,
    picker: Entity<PersonPicker>,
    popover: Option<crate::ui::naming_popover::NamingPopover>,
    reference_request: (u64, u64, Vec<PersonId>, Vec<MeetingId>),
    reference_voices: HashMap<PersonId, ops::Clip>,
    reference_labels: std::collections::BTreeMap<PersonId, ops::ConflictName>,
    reference_load: Option<gpui::Task<()>>,
    _subscription: Subscription,
    _voice_observer: Option<Subscription>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ReviewTab {
    #[default]
    Identify,
    Dismissed,
    Duplicates,
}

pub struct ReviewView {
    names: ReviewNames,
    state: Entity<AppState>,
    embedded: bool,
    focus_handle: FocusHandle,
    selected_row_focus: FocusHandle,
    preview_focus: FocusHandle,
    scroll: ScrollHandle,
    tab: ReviewTab,
    duplicates_focus: FocusHandle,
    identify_scroll: ScrollHandle,
    heard_list: focus::IdentifyList,
    heard_list_key: Option<RowKey>,
    finish_list: focus::IdentifyList,
    row_bounds: ScrollHandle,
    queue_list: gpui::ListState,
    dismissed_list: gpui::ListState,
    short_list: gpui::ListState,
    duplicate_list: gpui::ListState,
    duplicate_merge_focus: FocusHandle,
    check_list: gpui::ListState,
    live_list: gpui::ListState,
    coverage_list: gpui::ListState,
    dismissed_row_bounds: ScrollHandle,
    dismissed_focus: FocusHandle,
    short_row_bounds: ScrollHandle,
    short_focus: FocusHandle,
    short_action_focus: FocusHandle,
    short_limit: usize,
    short_preview: Option<Result<ops::ShortReviewPreview>>,
    primary_len: usize,
    decision_count: usize,
    dismissed_selection: usize,
    row_popup: Option<RowPopup>,
    reveal_selection: bool,
    rows: Vec<ReviewRow>,
    without_transcript: Vec<ReviewEntry>,
    show_without_transcript: bool,
    loading: bool,
    loaded: bool,
    error: Option<broscribe_core::Error>,
    generation: u64,
    seen_revisions: (u64, u64, u64),
    seen_review_request: u64,
    /// The library changed since the last load while the queue was hidden:
    /// it reloads once when the queue is shown again.
    stale: bool,
    selected: usize,
    /// Last voice in the other waiting list, if still available on Tab.
    other_list_selection: Option<usize>,
    naming: Option<NamingSession>,
    /// Bumped by every naming start and end; a picker's choice only counts
    /// while its session is current.
    naming_generation: u64,
    /// An accept / reject / name / dismissal is being written.
    saving: Option<(RowKey, Decision)>,
    /// Result of the last action.
    message: Option<ReviewText>,
    message_kind: StatusKind,
    /// The meeting of the last naming made here and its title: its own
    /// recheck result comes first.
    recheck_focus: Option<(MeetingId, Option<String>)>,
    /// The recheck result the user hid (job, requested, processed): shown
    /// again once the recheck moves on.
    recheck_hidden: Option<(JobId, u64, u64)>,
    /// Undo offered for the last "Can't tell".
    undo: Option<UndoDismiss>,
    undo_generation: u64,
    expired_undo_generation: u64,
    route_generation: u64,
    // Event handlers capture this when drawn, before a reload can replace a row.
    snapshot_generation: u64,
    shown: bool,
    /// The speaker to select once the next reload lists it (a restored one).
    reselect: Option<RowKey>,
    /// Speakers dismissed with "Can't tell" (`ops::dismissed_speakers`).
    dismissed: Vec<DismissedEntry>,
    identity: identity::ReviewIdentity,
    identity_checks: identity_checks::Snapshot,
    open_identity_check: Option<PersonId>,
    show_kept_identity_checks: bool,
    check_naming: Option<identity_checks::CheckNamingSession>,
    /// Popover ended off the render path (e.g. background reload) awaiting focus handoff.
    stale_naming_popover: Option<(FocusHandle, crate::ui::naming_popover::NamingPopover)>,
    /// The focused "Identify voices" mode, while it is open.
    focus: Option<focus::FocusMode>,
    waveform: focus::Waveform,
    staged_name: Option<focus::StagedName>,
    /// Meetings whose live naming decisions wait for a review.
    live: Vec<LiveReviewMeeting>,
    live_evidence: live_conflicts::Evidence,
    latest_live_naming: Option<RecordedSpeakerNaming>,
    playback: SamplePlayback,
    /// The speaker whose samples are current and their clip.
    cursor: SampleCursor,
    activity_cursor: Option<(RowKey, usize)>,
    _subscriptions: Vec<Subscription>,
}

fn playback_of(view: &mut ReviewView) -> &mut SamplePlayback {
    &mut view.playback
}

fn revisions(state: &Entity<AppState>, cx: &App) -> (u64, u64, u64) {
    let s = state.read(cx);
    (
        s.people_revision(),
        s.meetings_revision(),
        s.config().revision(),
    )
}

const PREVIEW_SAMPLE_PREFIX: &str = "identify/";

fn playback_key(key: &RowKey) -> SharedString {
    format!("{}/{}", key.0, key.1).into()
}

impl ReviewView {
    pub(crate) fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let seen_revisions = revisions(&state, cx);
        let mut last_route = state.read(cx).route().clone();
        let subscriptions = vec![
            cx.observe_global::<i18n::ActiveLocale>(|this: &mut Self, cx| {
                if let Some(session) = &this.naming {
                    let label = picker_label(session.key.1, session.meeting_title.as_deref(), cx);
                    session
                        .picker
                        .update(cx, |picker, cx| picker.set_label(label, cx));
                }
                this.relabel_check_picker(cx);
                cx.notify();
            }),
            cx.observe_in(&state, window, move |this: &mut Self, state, window, cx| {
                // The view outlives its route: leaving it cancels naming, and a
                // change while hidden only marks it stale (reloaded once shown).
                let was_shown = this.shown;
                let shown = state.read(cx).route().is_review();
                if !shown && this.shown {
                    this.end_naming(cx);
                    this.stale_naming_popover = None;
                    this.playback.stop(&this.state, cx);
                    this.clear_identity_preview(cx);
                    this.undo = None;
                    this.row_popup = None;
                    this.focus = None;
                    this.route_generation += 1;
                    cx.notify();
                }
                this.shown = shown;
                let route = state.read(cx).route();
                if *route != last_route {
                    last_route = route.clone();
                    match route {
                        Route::Identify { meeting } => {
                            this.enter_focus(meeting.clone(), cx);
                            // The outgoing tab may have owned a different focus handle.
                            this.focus_handle.focus(window, cx);
                        }
                        Route::Review => this.clear_focus(cx),
                        _ => {}
                    }
                }
                if this.apply_requested_tab(cx) && (was_shown || !this.embedded) {
                    this.focus_selected_list(window, cx);
                }
                let now = revisions(&state, cx);
                let count_request = state.read(cx).review_read_request();
                if now != this.seen_revisions || count_request != this.seen_review_request {
                    this.seen_revisions = now;
                    this.seen_review_request = count_request;
                    this.stale = true;
                }
                if this.stale && shown {
                    this.reload(cx);
                }
            }),
        ];
        let shown = state.read(cx).route().is_review();
        let tab = state.read(cx).take_review_tab().unwrap_or_default();
        let scroll = ScrollHandle::new();
        let mut view = Self {
            names: ReviewNames::default(),
            state,
            embedded: false,
            focus_handle: cx.focus_handle(),
            selected_row_focus: cx.focus_handle(),
            preview_focus: cx.focus_handle(),
            tab,
            duplicates_focus: cx.focus_handle(),
            scroll,
            identify_scroll: ScrollHandle::new(),
            heard_list: focus::IdentifyList::new(cx),
            heard_list_key: None,
            finish_list: focus::IdentifyList::new(cx),
            row_bounds: ScrollHandle::new(),
            queue_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            dismissed_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            short_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            duplicate_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            duplicate_merge_focus: cx.focus_handle(),
            check_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            live_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            coverage_list: kit::list_state(gpui::ListAlignment::Top, kit::LIST_OVERDRAW),
            dismissed_row_bounds: ScrollHandle::new(),
            dismissed_focus: cx.focus_handle(),
            short_row_bounds: ScrollHandle::new(),
            short_focus: cx.focus_handle(),
            short_action_focus: cx.focus_handle(),
            short_limit: 0,
            short_preview: None,
            primary_len: 0,
            decision_count: 0,
            dismissed_selection: 0,
            row_popup: None,
            reveal_selection: false,
            rows: Vec::new(),
            without_transcript: Vec::new(),
            show_without_transcript: false,
            loading: false,
            loaded: false,
            error: None,
            generation: 0,
            seen_revisions,
            seen_review_request: 0,
            stale: false,
            selected: 0,
            other_list_selection: None,
            naming: None,
            naming_generation: 0,
            saving: None,
            message: None,
            message_kind: StatusKind::Info,
            recheck_focus: None,
            recheck_hidden: None,
            undo: None,
            undo_generation: 0,
            expired_undo_generation: 0,
            route_generation: 0,
            snapshot_generation: 0,
            shown,
            reselect: None,
            dismissed: Vec::new(),
            identity: identity::ReviewIdentity::default(),
            identity_checks: None,
            open_identity_check: None,
            show_kept_identity_checks: false,
            check_naming: None,
            stale_naming_popover: None,
            focus: None,
            waveform: focus::Waveform::default(),
            staged_name: None,
            live: Vec::new(),
            live_evidence: live_conflicts::Evidence::default(),
            latest_live_naming: None,
            playback: SamplePlayback::default(),
            cursor: SampleCursor::default(),
            activity_cursor: None,
            _subscriptions: subscriptions,
        };
        // A list box that takes focus shows its selected row: its keys act
        // on that row, which must not be out of view while they do.
        for kind in [
            render::QueueSection::Waiting,
            render::QueueSection::Short,
            render::QueueSection::Dismissed,
        ] {
            let focus = view.list_box_focus(kind).clone();
            // Shift+Tab can enter on a row control before the list box.
            let shown = cx.on_focus_in(&focus, window, move |this, window, cx| {
                if window.last_input_was_keyboard() {
                    this.show_selection_in(kind, cx);
                }
            });
            view._subscriptions.push(shown);
        }
        // A group preview stays open while the selection moves. Tabbing
        // back into its controls targets that group again, including D and R.
        view._subscriptions
            .push(cx.on_focus_in(&view.preview_focus, window, |this, _, cx| {
                if let Some(preview) = &this.identity.identify {
                    let key = preview.key.clone();
                    this.select_key(&key, cx);
                }
            }));
        view.reload(cx);
        if let Route::Identify { meeting } = view.state.read(cx).route() {
            view.enter_focus(meeting.clone(), cx);
        }
        view
    }

    #[cfg(test)]
    pub(crate) fn rows(&self) -> &[ReviewRow] {
        &self.rows
    }

    #[cfg(test)]
    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    /// The last action's message ("… name saved as …").
    #[cfg(test)]
    pub(crate) fn message(&self) -> Option<&str> {
        self.message
            .as_ref()
            .map(|message| message.text_in(Locale::EnUs))
    }

    /// The speaker recheck as this view shows it: the last status read
    /// (still checking; the meeting named in here first, then the other
    /// meetings; meetings waiting while busy), links to the meetings it
    /// changed, and a failed newer read, reported under that status, which
    /// stays shown as its last known state (never cleared, never hidden by
    /// it). `None` when there is nothing to say: no recheck and no error,
    /// or a settled one without results, or one the user hid.
    pub fn recheck(&self, cx: &App) -> Option<ShownRecheck> {
        let state = self.state.read(cx);
        let locale = crate::i18n::locale(cx);
        let shown = self.recheck_status(state, locale);
        let failure = state
            .recheck_error_in(locale)
            .as_deref()
            .map(|cause| learning::recheck_failure_in(locale, cause, shown.is_some()));
        let RecheckText {
            outcome,
            lines,
            links,
        } = match (shown, &failure) {
            (Some(text), _) => text,
            (None, Some(_)) => RecheckText::default(),
            (None, None) => return None,
        };
        Some(ShownRecheck {
            outcome,
            lines,
            links,
            failure,
        })
    }

    /// [`Self::recheck`] from the last status read alone.
    fn recheck_status(&self, state: &AppState, locale: crate::i18n::Locale) -> Option<RecheckText> {
        let recheck = state.recheck();
        let status = recheck.status.as_ref()?;
        if self.recheck_hidden.as_ref()
            == Some(&(status.job_id.clone(), status.requested, status.processed))
        {
            return None;
        }
        let request = state
            .recheck_request()
            .filter(|r| r.job_id == status.job_id);
        let since = request.map(|r| r.generation);
        if request.is_none()
            && !learning::pending(status, None)
            && status.report.is_none()
            && status.deferred.is_empty()
            && status.state != JobState::Failed
        {
            return None;
        }
        let focus = self
            .recheck_focus
            .as_ref()
            .filter(|(m, _)| request.is_some_and(|r| r.source_meeting.as_ref() == Some(m)))
            .map(|(meeting, title)| Focus {
                meeting,
                label: title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting)),
            });
        Some(RecheckText {
            // Said only when the pass processed the generation requested
            // here: an older settled result shown again, or a later one
            // requested elsewhere on the same job, says nothing.
            outcome: request.and_then(|r| learning::recheck_outcome(status, r)),
            lines: learning::recheck_lines_in(
                locale,
                status,
                focus,
                since,
                state.recheck_progress(),
            ),
            links: learning::affected_links_in(locale, recheck, since),
        })
    }

    /// Hides the recheck's result until it moves on.
    fn hide_recheck(&mut self, cx: &mut Context<Self>) {
        let hidden = self
            .state
            .read(cx)
            .recheck()
            .status
            .as_ref()
            .map(|s| (s.job_id.clone(), s.requested, s.processed));
        self.recheck_hidden = hidden;
        cx.notify();
    }

    /// Reloads the queue on the background executor, keeping the selected
    /// speaker selected when it is still there.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.stale = false;
        self.error = None;
        self.generation += 1;
        let generation = self.generation;
        // The speaker may change: a voice result in flight is dropped; the
        // scores shown stay until the reload completes.
        if let Some(naming) = &self.naming {
            naming
                .picker
                .update(cx, |picker, _| picker.begin_voice_reload());
        }
        self.loading = true;
        let view = cx.weak_entity();
        let (count_generation, reader) = self
            .state
            .update(cx, |state, _| state.begin_review_snapshot(view));
        let app = self.state.read(cx);
        self.seen_review_request = app.review_read_request();
        if app.index_upgrade().blocks_review() {
            cx.notify();
            return;
        }
        let lib = app.library().clone();
        let config = app.config().clone();
        let task = cx.background_executor().spawn(async move {
            reader.run(count_generation, || {
                load_review_with_identity(&lib, &config)
            })
        });
        cx.spawn(async move |this, cx| {
            let Some(result) = task.await else {
                return;
            };
            this.update(cx, |view, cx| {
                if generation == view.generation {
                    view.state.update(cx, |state, cx| {
                        state.apply_review_snapshot_count(
                            count_generation,
                            result.as_ref().map(|snapshot| snapshot.decision_count),
                            cx,
                        );
                    });
                    view.apply_rows(generation, result, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Applies a reload; `false` when a newer one was started.
    pub fn apply_rows(
        &mut self,
        generation: u64,
        result: Result<ReviewSnapshot>,
        cx: &mut Context<Self>,
    ) -> bool {
        if generation != self.generation {
            return false;
        }
        self.loading = false;
        match result {
            Ok(snapshot) => {
                self.loaded = true;
                self.snapshot_generation += 1;
                let restored = self.reselect.take().and_then(|key| {
                    if snapshot.rows.iter().any(|row| row.key() == key) {
                        return Some(key);
                    }
                    // A restored occurrence can fold into a different row, for
                    // example if only some meetings were dismissed.
                    snapshot.identity.groups.iter().find_map(|(row, group)| {
                        group
                            .members
                            .iter()
                            .any(|(o, _)| o.key() == (&key.0, key.1))
                            .then(|| row.clone())
                    })
                });
                let reveal_restored = restored.is_some();
                let old_waiting_index = self.selected;
                let old_dismissed_index = self.dismissed_selection;
                let previous =
                    restored.or_else(|| self.rows.get(self.selected).map(ReviewRow::key));
                let previous_dismissed = self
                    .dismissed
                    .get(self.dismissed_selection)
                    .map(DismissedEntry::key);
                self.other_list_selection = self
                    .other_list_selection
                    .and_then(|i| self.rows.get(i))
                    .and_then(|old| {
                        let key = old.key();
                        snapshot.rows.iter().position(|row| row.key() == key)
                    });
                self.names = snapshot.names;
                self.rows = snapshot.rows;
                self.primary_len = self.rows.partition_point(|row| !row.entry.too_short);
                self.decision_count = snapshot.decision_count;
                self.short_preview = snapshot.short_preview;
                if self.short_count() == 0 {
                    self.short_limit = 0;
                }
                if reveal_restored
                    && let Some(index) = self
                        .rows
                        .iter()
                        .position(|row| Some(row.key()).as_ref() == previous.as_ref())
                {
                    self.reveal_short_index(index);
                }
                self.without_transcript = snapshot.without_transcript;
                self.dismissed = snapshot.dismissed;
                self.dismissed_selection = previous_dismissed
                    .and_then(|key| self.dismissed.iter().position(|row| row.key() == key))
                    .unwrap_or(self.dismissed_selection)
                    .min(self.dismissed.len().saturating_sub(1));
                self.live = snapshot.live;
                self.live_evidence = snapshot.live_evidence;
                self.latest_live_naming = snapshot.latest_live_naming;
                self.identity.snapshot = snapshot.identity;
                let old_check_naming_group = self.check_naming_group_index().map(|(ix, _)| ix);
                if identity_checks::playable(&self.identity_checks)
                    != identity_checks::playable(&snapshot.identity_checks)
                {
                    self.stop_identity_check_sample(cx);
                }
                self.identity_checks = snapshot.identity_checks;
                self.error = None;
                // The current sample follows its clip; a clip that is no
                // longer a candidate stops (its text would describe another).
                if let Some(key) = self.cursor.current_key().cloned() {
                    let clips = self
                        .rows
                        .iter()
                        .find(|r| playback_key(&r.key()) == key)
                        .map(|r| r.samples.as_slice())
                        .or_else(|| {
                            self.dismissed
                                .iter()
                                .find(|row| playback_key(&row.key()) == key)
                                .map(|row| row.samples.as_slice())
                        });
                    if !self.cursor.reconcile(clips) && self.playback.active() == Some(&key) {
                        self.playback.stop(&self.state, cx);
                    }
                }
                self.selected = previous
                    .and_then(|k| self.rows.iter().position(|r| r.key() == k))
                    .unwrap_or(self.selected)
                    .min(self.visible_waiting_len().saturating_sub(1));
                self.reveal_selection |= if self.tab == ReviewTab::Dismissed {
                    old_dismissed_index != self.dismissed_selection
                } else {
                    reveal_restored || old_waiting_index != self.selected
                };
                match self.naming.as_ref().map(|naming| {
                    self.rows[..self.visible_waiting_len()].iter().find(|r| {
                        r.key() == naming.key
                            && r.fence.as_deref() == Some(naming.fence.as_ref())
                            && naming.revision.as_ref().is_none_or(|expected| {
                                r.speaker_revision().as_ref() == Some(expected)
                            })
                    })
                }) {
                    Some(None) => {
                        self.end_naming(cx);
                    }
                    // Every reload recomputes the closest voices from the
                    // speaker as read now.
                    Some(Some(row)) => {
                        let voice = row.voice_target();
                        if let Some(naming) = &self.naming {
                            let proposed = focus::proposed_person(&row.entry.item).cloned();
                            let focused = self.focus.is_some();
                            naming.picker.update(cx, |picker, cx| {
                                if focused {
                                    picker.set_external_voice_options(
                                        proposed,
                                        focus::OPTION_KEYS,
                                        cx,
                                    );
                                }
                                picker.set_voice_target(voice, cx);
                            });
                        }
                    }
                    None => {}
                }
                if self.check_naming.is_some() && !self.check_naming_visible() {
                    if let Some(session) = self.check_naming.take() {
                        self.stale_naming_popover =
                            Some((session.picker.read(cx).search_focus(cx), session.popover));
                        self.naming_generation += 1;
                    }
                } else if let Some((group_ix, group_count)) = self.check_naming_group_index()
                    && group_count >= render::VIRTUAL_QUEUE_MIN
                    && (self.check_list.item_count() != group_count
                        || old_check_naming_group != Some(group_ix))
                {
                    if self.check_list.item_count() != group_count {
                        self.check_list.reset(group_count);
                    }
                    self.check_list.scroll_to(gpui::ListOffset {
                        item_ix: group_ix,
                        offset_in_item: px(0.),
                    });
                }
                self.focus_sync(cx);
            }
            Err(e) => {
                tracing::warn!(code = e.code(), "reading the review queue");
                self.error = Some(e);
                // The speaker was not re-read: keep its voices current.
                if let Some(naming) = &self.naming {
                    naming
                        .picker
                        .update(cx, |picker, cx| picker.resume_voices(cx));
                }
            }
        }
        cx.notify();
        true
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.visible_waiting_len() && ix != self.selected {
            if (ix < self.primary_len) != (self.selected < self.primary_len) {
                self.other_list_selection = Some(self.selected);
            }
            self.selected = ix;
            self.reveal_selection = true;
            cx.notify();
        }
    }

    fn select_key(&mut self, key: &RowKey, cx: &mut Context<Self>) -> bool {
        match self.rows[..self.visible_waiting_len()]
            .iter()
            .position(|r| r.key() == *key)
        {
            Some(ix) => {
                self.select(ix, cx);
                true
            }
            None => false,
        }
    }

    fn set_identification(
        &mut self,
        next: Option<identity::Identification>,
        cx: &mut Context<Self>,
    ) {
        if self.identity.identify.is_none() && next.is_none() {
            return;
        }
        if self
            .playback
            .active()
            .is_some_and(|key| key.starts_with(PREVIEW_SAMPLE_PREFIX))
        {
            self.playback.stop(&self.state, cx);
        }
        self.identity.identify = next;
        self.snapshot_generation += 1;
    }

    fn cancel_identification(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_identification(None, cx);
        self.clear_focus_selection();
        self.playback.stop(&self.state, cx);
        if self.focus.is_some() {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    fn clear_identity_preview(&mut self, cx: &mut Context<Self>) {
        self.set_identification(None, cx);
        self.identity.clear_preview();
    }

    fn displayed_snapshot(&self) -> (u64, u64) {
        (self.route_generation, self.snapshot_generation)
    }

    fn require_displayed_snapshot(&mut self, snapshot: (u64, u64), cx: &mut Context<Self>) -> bool {
        if self.displayed_snapshot() == snapshot {
            return true;
        }
        self.report_stale_selection(cx);
        false
    }

    fn report_stale_selection(&mut self, cx: &mut Context<Self>) {
        self.message_kind = StatusKind::Attention;
        self.message = Some(Key::ReviewStale.into());
        cx.notify();
    }

    fn handle_key(
        &mut self,
        snapshot: (u64, u64),
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.naming.is_some() || self.check_naming.is_some() {
            // Keys go to the picker.
            if ev.keystroke.key == "escape" {
                self.cancel_naming(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        let Some(key) = review_key(&ev.keystroke) else {
            return;
        };
        self.dispatch_key(snapshot, key, window, cx);
    }

    fn dispatch_key(
        &mut self,
        snapshot: (u64, u64),
        key: ReviewKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab == ReviewTab::Duplicates
            || self.naming.is_some()
            || self.check_naming.is_some()
            || self.row_popup.is_some()
        {
            cx.propagate();
            return;
        }
        if matches!(key, ReviewKey::Accept | ReviewKey::Play)
            && self.selected_row_focus.contains_focused(window, cx)
        {
            cx.propagate();
            return;
        }
        cx.stop_propagation();
        if matches!(
            key,
            ReviewKey::Accept | ReviewKey::Name | ReviewKey::Reject | ReviewKey::Dismiss
        ) && !self.require_displayed_snapshot(snapshot, cx)
        {
            return;
        }
        if self.tab != ReviewTab::Dismissed && self.visible_waiting_len() == 0 {
            return;
        }
        let (selected, len) = if self.tab == ReviewTab::Dismissed {
            (self.dismissed_selection, self.dismissed.len())
        } else {
            (self.selected, self.visible_waiting_len())
        };
        let page_size = || {
            self.row_layout_bounds(selected)
                .filter(|row| row.size.height > px(0.))
                .map_or(5, |row| {
                    ((self.scroll.bounds().size.height / row.size.height) as usize).max(5)
                })
        };
        let next = match key {
            ReviewKey::Up | ReviewKey::Down => Some(step(selected, len, key == ReviewKey::Down)),
            ReviewKey::First => Some(0),
            ReviewKey::Last => Some(len.saturating_sub(1)),
            ReviewKey::PageUp => Some(selected.saturating_sub(page_size())),
            ReviewKey::PageDown => Some(
                selected
                    .saturating_add(page_size())
                    .min(len.saturating_sub(1)),
            ),
            _ => None,
        };
        if let Some(next) = next {
            if self.tab == ReviewTab::Dismissed {
                self.dismissed_selection = next;
                self.reveal_selection = true;
                cx.notify();
            } else {
                self.select(next, cx);
            }
            self.reveal_laid_out_selection(cx);
            self.focus_selected_list(window, cx);
            return;
        }
        // A refresh can move the selection into the other list while this
        // one still owns the keyboard. Reveal the target before acting.
        if !self.selected_list_focus().contains_focused(window, cx) {
            self.focus_selected_list(window, cx);
            return;
        }
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        match key {
            ReviewKey::Play => self.play_selected(cx),
            ReviewKey::Previous | ReviewKey::Next => self.step_selected(key == ReviewKey::Next, cx),
            ReviewKey::Accept if self.tab == ReviewTab::Dismissed => {
                if let Some(key) = self
                    .dismissed
                    .get(self.dismissed_selection)
                    .map(DismissedEntry::key)
                {
                    self.restore(key, cx);
                }
            }
            _ if self.tab == ReviewTab::Dismissed => {}
            ReviewKey::Accept => self.accept_selected(window, cx),
            ReviewKey::Reject => self.reject_selected(cx),
            ReviewKey::Name => self.start_naming(window, cx),
            ReviewKey::Dismiss => self.dismiss_selected(cx),
            _ => {}
        }
    }

    fn wait_for_write(&mut self, cx: &mut Context<Self>) {
        self.message_kind = StatusKind::Info;
        self.message = Some(Key::ReviewWait.into());
        cx.notify();
    }

    // A new decision or history replay supersedes the dismissal shown in
    // the activity line. Restoring that dismissal keeps its own retry state.
    fn begin_identity_edit(&mut self, cx: &mut Context<Self>) {
        self.identity.saving = true;
        self.undo = None;
        self.playback.stop(&self.state, cx);
    }

    fn accept_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        match accept_target(&row.entry.item).cloned() {
            Some(person) => self.run(row.key(), Action::Accept(person), cx),
            None => self.start_naming(window, cx),
        }
    }

    pub fn reject_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        if let Some(person) = accept_target(&row.entry.item).cloned() {
            self.run(row.key(), Action::Reject(person), cx);
        } else {
            self.message_kind = StatusKind::Info;
            self.message = Some(Key::ReviewNothingToReject.into());
            cx.notify();
        }
    }

    fn selected_samples(&self) -> Option<(RowKey, Option<ClipSource>, Vec<SampleClip>)> {
        if self.tab == ReviewTab::Dismissed {
            let row = self.dismissed.get(self.dismissed_selection)?;
            Some((row.key(), row.source.clone(), row.samples.clone()))
        } else {
            let row = self.rows.get(self.selected)?;
            Some((row.key(), row.source.clone(), row.samples.clone()))
        }
    }

    /// Plays (or stops) the selected row's current sample.
    pub fn play_selected(&mut self, cx: &mut Context<Self>) {
        let Some((row_key, source, samples)) = self.selected_samples() else {
            return;
        };
        let key = playback_key(&row_key);
        if self.playback.is_playing(&key) || self.playback.is_pending(&key) {
            self.playback.stop(&self.state, cx);
            cx.notify();
            return;
        }
        let Some(source) = source else {
            self.message_kind = StatusKind::Info;
            self.message = Some(Key::ReviewMissingSample.into());
            cx.notify();
            return;
        };
        let Some(ix) = self.cursor.select(&key, &samples) else {
            self.message_kind = StatusKind::Info;
            self.message = Some(Key::ReviewMissingSample.into());
            cx.notify();
            return;
        };
        let clip = clip_of(&source, &samples[ix]);
        let state = self.state.clone();
        self.playback.play(key, clip, &state, cx, playback_of);
    }

    /// Steps the selected row to its next (or previous) sample and plays it.
    pub fn step_selected(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some((row_key, source, samples)) = self.selected_samples() else {
            return;
        };
        let key = playback_key(&row_key);
        let (Some(source), Some(ix)) = (source, self.cursor.step(&key, &samples, forward)) else {
            return;
        };
        let clip = clip_of(&source, &samples[ix]);
        let state = self.state.clone();
        self.playback.play(key, clip, &state, cx, playback_of);
    }

    /// Dismisses the selected speaker without naming them.
    pub fn dismiss_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.rows.get(self.selected).map(ReviewRow::key) {
            self.run(key, Action::Dismiss(true), cx);
        }
    }

    /// Returns a dismissed speaker (`key`) to the review queue.
    pub fn restore(&mut self, key: RowKey, cx: &mut Context<Self>) {
        self.run(key, Action::Dismiss(false), cx);
    }

    fn undo_shown(&mut self, generation: u64, cx: &mut Context<Self>) {
        if self
            .undo
            .as_ref()
            .is_some_and(|undo| undo.generation == generation)
        {
            self.undo_dismiss(cx);
        } else {
            self.report_stale_selection(cx);
        }
    }

    /// Undoes the last dismissal while the offer is visible.
    pub fn undo_dismiss(&mut self, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        if let Some((generation, receipts)) = self
            .undo
            .as_ref()
            .and_then(|undo| Some((undo.generation, undo.group.clone()?)))
        {
            self.select_tab(ReviewTab::Identify, cx);
            self.restore_group(generation, receipts, cx);
        } else if let Some(undo) = self.undo.take()
            && let Some(dismissal) = undo.dismissal.clone()
        {
            self.select_tab(ReviewTab::Identify, cx);
            let key = undo.key.clone();
            let meeting_title = undo.meeting_title.clone();
            let fence = Arc::clone(&undo.fence);
            self.run_with(
                key,
                meeting_title,
                Some(fence),
                Action::UndoDismiss {
                    previous: dismissal.previous,
                    retry: Some(Box::new(undo)),
                },
                Some(dismissal.revision),
                cx,
            );
        }
    }

    pub(crate) fn can_undo_for_focus(&self, window: &Window, cx: &App) -> bool {
        self.undo.is_some() && self.undo_has_focus(window, cx)
    }

    fn undo_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.saving.is_none()
            && !self.identity.saving
            && self.naming.is_none()
            && self.check_naming.is_none()
            && (self.focus_handle.contains_focused(window, cx)
                || self.short_focus.contains_focused(window, cx)
                || self.dismissed_focus.contains_focused(window, cx)
                || self.duplicates_focus.contains_focused(window, cx))
    }

    pub(crate) fn active_tab(&self) -> ReviewTab {
        self.tab
    }

    pub(crate) fn apply_requested_tab(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(tab) = self.state.read(cx).take_review_tab() else {
            return false;
        };
        // Back can restore a tab before our route observer runs. The shell
        // needs the restored list's focus handle as soon as this returns.
        self.clear_focus(cx);
        self.select_tab(tab, cx);
        true
    }

    fn open_tab(&mut self, tab: ReviewTab, window: &mut Window, cx: &mut Context<Self>) {
        self.select_tab(tab, cx);
        self.focus_selected_list(window, cx);
    }

    fn select_tab(&mut self, tab: ReviewTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            // Callbacks from a discarded row must not act on the next tab.
            self.snapshot_generation += 1;
            self.clear_identity_preview(cx);
            self.playback.stop(&self.state, cx);
            self.end_naming(cx);
            self.row_popup = None;
            self.tab = tab;
            self.scroll.set_offset(gpui::Point::default());
            self.reveal_selection = tab != ReviewTab::Duplicates;
            cx.notify();
        }
    }

    // Match ReviewWork::decision_count: a pending merge replaces all
    // suggestions. Dismissals and manual comparisons are outside the badge.
    fn tab_count(&self, tab: ReviewTab) -> usize {
        let duplicates = if self.identity.snapshot.pending.is_some() {
            1
        } else {
            self.identity.snapshot.duplicates.len()
        };
        match tab {
            ReviewTab::Identify => self.decision_count.saturating_sub(duplicates),
            ReviewTab::Dismissed => self.dismissed.len(),
            ReviewTab::Duplicates => duplicates,
        }
    }

    #[cfg(test)]
    pub(crate) fn dismissed(&self) -> &[DismissedEntry] {
        &self.dismissed
    }

    /// The status line ("No speakers to review · 3 dismissed").
    #[cfg(test)]
    pub fn summary(&self) -> String {
        self.summary_in(Locale::EnUs)
    }

    fn summary_in(&self, locale: Locale) -> String {
        if let Some(cause) = &self.error {
            review_failure_in(locale, Key::ReviewLoadError, cause)
        } else if self.loading && !self.loaded {
            i18n::t_in(locale, Key::ReviewLoading).to_owned()
        } else if let Some(cause) = &self.identity.snapshot.group_error {
            review_failure_in(locale, Key::ReviewGroupError, cause)
        } else {
            let has_other_decisions = self.identity.snapshot.pending.is_some()
                || !self.identity.snapshot.duplicates.is_empty()
                || matches!(&self.identity_checks, Some(Ok(checks)) if !checks.groups.is_empty())
                || !self.live.is_empty()
                || self.rows[..self.primary_len].iter().any(|row| {
                    row.entry.identity_conflict.is_some()
                        || self.identity.snapshot.groups.contains_key(&row.key())
                });
            let label = if has_other_decisions {
                ReviewCountLabel::Decisions
            } else {
                ReviewCountLabel::Speakers
            };
            review_summary_in(
                locale,
                self.decision_count,
                self.without_transcript.len(),
                self.dismissed.len(),
                label,
            )
        }
    }

    /// Opens the person picker for the selected row.
    pub fn start_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_picker(true, window, cx);
    }

    /// [`Self::start_naming`]; `focus_search` moves focus into its field
    /// (the focused mode keeps it on the voice so number keys choose).
    fn open_picker(&mut self, focus_search: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let key = row.key();
        let meeting_title = row.entry.item.meeting_title.clone();
        let label = picker_label(key.1, meeting_title.as_deref(), cx);
        let voice = row.voice_target();
        let proposed = focus::proposed_person(&row.entry.item).cloned();
        let revision = row.speaker_revision();
        let fence = row.fence.clone();
        self.set_identification(None, cx);
        let Some(fence) = fence else {
            self.end_naming(cx);
            self.message_kind = StatusKind::Attention;
            self.message = Some(Key::ReviewUnreadableHint.into());
            cx.notify();
            return;
        };
        let group = self.displayed_group(&key).cloned();
        self.stale_naming_popover = None;
        self.naming_generation += 1;
        let generation = self.naming_generation;
        let state = self.state.clone();
        let (picker, popover) = if focus_search {
            let picker = crate::ui::naming_popover::picker(state, label, voice, window, cx);
            let opener = window
                .focused(cx)
                .unwrap_or_else(|| self.selected_list_focus().clone());
            let view = cx.weak_entity();
            let popover = crate::ui::naming_popover::NamingPopover::open(
                opener,
                &picker,
                move |window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.naming_is(generation) {
                            this.cancel_naming(window, cx);
                        }
                    });
                },
                window,
                cx,
            );
            (picker, Some(popover))
        } else {
            let picker = crate::ui::naming_popover::picker(state, label, voice, window, cx);
            picker.update(cx, |picker, cx| {
                picker.set_cancel_button(false);
                picker.set_external_voice_options(proposed, focus::OPTION_KEYS, cx);
            });
            (picker, None)
        };
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this: &mut Self, _, ev: &PersonPickerEvent, window, cx| match ev {
                PersonPickerEvent::Picked(choice) => {
                    this.choose(generation, choice.clone(), window, cx)
                }
                PersonPickerEvent::Cancelled => {
                    if this.focus.is_some() {
                        // The focused mode keeps its picker: back to the voice.
                        this.focus_handle.focus(window, cx);
                    } else if this.naming_is(generation) {
                        this.cancel_naming(window, cx);
                    }
                }
            },
        );
        if focus_search {
            self.message = None;
            // The popover is drawn by its row: bring the row into view (N on
            // a list box whose selection the wheel moved away).
            self.reveal_selection = true;
        }
        let voice_observer = (!focus_search).then(|| {
            cx.observe(&picker, |this, _, cx| {
                this.load_focus_references(cx);
                cx.notify();
            })
        });
        self.naming = Some(NamingSession {
            key,
            meeting_title,
            fence,
            revision,
            group,
            generation,
            picker,
            popover,
            reference_request: Default::default(),
            reference_voices: HashMap::new(),
            reference_labels: Default::default(),
            reference_load: None,
            _subscription: subscription,
            _voice_observer: voice_observer,
        });
        if !focus_search {
            self.load_focus_references(cx);
        }
        cx.notify();
    }

    /// The open picker, if any.
    #[cfg(test)]
    pub(crate) fn picker(&self) -> Option<&Entity<PersonPicker>> {
        self.naming.as_ref().map(|n| &n.picker)
    }

    fn naming_is(&self, generation: u64) -> bool {
        self.naming
            .as_ref()
            .is_some_and(|n| n.generation == generation)
    }

    /// A choice from the picker of session `generation`: names the row the
    /// picker was opened for, if the session is still open.
    fn choose(
        &mut self,
        generation: u64,
        choice: PersonChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.naming_is(generation) {
            return;
        }
        if !self.state.read(cx).route().is_review() {
            self.end_naming(cx);
            return;
        }
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        let Some(naming) = self.naming.as_ref() else {
            return;
        };
        let key = naming.key.clone();
        let fence = Arc::clone(&naming.fence);
        let revision = naming.revision.clone();
        let group = naming.group.clone();
        let label = match &choice {
            PersonChoice::Typed(name) => Some(ChoiceLabel::Person(PersonLabel::Name(name.clone()))),
            PersonChoice::Existing(id) => {
                self.names
                    .picked_profile(id, naming.picker.read(cx), Some(naming))
            }
        };
        if let Some(popover) = &naming.popover {
            popover.dismiss_to(self.selected_list_focus(), window, cx);
        }
        self.end_naming(cx);
        let current = self.rows.iter().find(|row| row.key() == key);
        if current.is_some_and(|row| row.speaker_revision() == revision)
            && identity::Group::same_selection(
                group.as_deref(),
                self.displayed_group(&key).map(Arc::as_ref),
            )
            && self.select_key(&key, cx)
        {
            self.focus_selected_list(window, cx);
            let action = Action::Name {
                choice,
                label: label.clone(),
                fence,
                revision: revision.clone(),
            };
            if self.focus.is_some() {
                if let Some(revision) = revision {
                    self.stage_focus_name(
                        key,
                        action,
                        label.unwrap_or_else(|| {
                            ChoiceLabel::Person(PersonLabel::Name(String::new()))
                        }),
                        revision,
                        cx,
                    );
                }
            } else {
                self.run(key, action, cx);
            }
        } else {
            self.report_stale_selection(cx);
        }
        cx.notify();
    }

    fn cancel_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(naming) = &self.naming {
            if let Some(popover) = &naming.popover {
                popover.dismiss(window, cx);
            }
            self.end_naming(cx);
        }
        self.cancel_check_naming(window, cx);
    }

    /// Closes the picker; later choices from it are ignored.
    fn end_naming(&mut self, cx: &mut Context<Self>) -> bool {
        let closed_row = self.naming.take().is_some();
        let closed_check = self.check_naming.take().is_some();
        if !closed_row && !closed_check {
            return false;
        }
        self.stop_focus_reference(cx);
        self.naming_generation += 1;
        cx.notify();
        true
    }

    /// Writes the decision for the row `key` (a waiting or dismissed
    /// speaker) on the background executor.
    fn run(&mut self, key: RowKey, action: Action, cx: &mut Context<Self>) {
        if let Some(reject) = match action {
            Action::Dismiss(true) => Some(false),
            Action::Reject(_) => Some(true),
            _ => None,
        } && self.identification_for(&key).is_some()
        {
            self.decide_voice(key, reject, cx);
            return;
        }
        let found = if matches!(action, Action::Dismiss(false)) {
            self.dismissed
                .iter()
                .find(|row| row.key() == key)
                .map(|row| {
                    (
                        row.row.meeting_title.clone(),
                        row.fence.clone(),
                        row.revision.clone(),
                    )
                })
        } else {
            self.rows.iter().find(|row| row.key() == key).map(|row| {
                (
                    row.entry.item.meeting_title.clone(),
                    row.fence.clone(),
                    row.speaker_revision(),
                )
            })
        };
        if let Some((meeting_title, fence, revision)) = found {
            let choice = match &action {
                Action::Accept(person) => Some((PersonChoice::Existing(person.clone()), None)),
                Action::Name { choice, label, .. } => Some((choice.clone(), label.clone())),
                _ => None,
            };
            if let Some((choice, name)) = choice
                && let Some(group) = self.displayed_group(&key).cloned()
            {
                if self.saving.is_none() && !self.identity.saving {
                    self.end_naming(cx);
                    self.select_key(&key, cx);
                    self.preview_identification(key, group, choice, name, cx);
                }
                return;
            }
            self.set_identification(None, cx);
            let revision = match &action {
                Action::Name { revision, .. } => revision.clone(),
                _ => revision,
            };
            self.run_with(key, meeting_title, fence, action, revision, cx);
        }
    }

    /// [`Self::run`] for the speaker `key` and meeting title as read with
    /// `fence` (`None`: the meeting could not be read).
    fn run_with(
        &mut self,
        key: RowKey,
        meeting_title: Option<String>,
        fence: Option<Arc<SpeakerFence>>,
        mut action: Action,
        revision: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        // Decisions act on the speakers as they were shown.
        let (Some(shown), Some(revision)) = (fence, revision) else {
            self.message_kind = StatusKind::Attention;
            self.message = Some(Key::ReviewUnreadableHint.into());
            cx.notify();
            return;
        };
        self.playback.stop(&self.state, cx);
        let (lib, model, thresholds, cli) = {
            let s = self.state.read(cx);
            let model = s.config().profile.speaker_embedding.clone();
            let thresholds = s.config().thresholds(&model);
            (s.library().clone(), model, thresholds, s.cli().clone())
        };
        let action_decision = action.decision();
        let retry_undo = match &mut action {
            Action::UndoDismiss { retry, .. } => retry.take(),
            _ => None,
        };
        self.saving = Some((key.clone(), action_decision));
        let route_generation = self.route_generation;
        self.message = None;
        self.undo = None;
        cx.notify();
        let (meeting_id, speaker_id) = key;
        // The meeting named in comes first in the recheck's result.
        let focus_id = meeting_id.clone();
        let undo_fence = Arc::clone(&shown);
        let locale = i18n::locale(cx);
        let task = cx.background_executor().spawn(async move {
            match action {
                Action::Accept(person) => name_with_history(
                    &lib,
                    &meeting_id,
                    speaker_id,
                    person.as_str(),
                    &model,
                    Some(&person),
                    &shown,
                    Some(&revision),
                    true,
                )
                .map(|(naming, edit)| Done::Named(naming, edit.map(Box::new))),
                Action::Name { choice, fence, .. } => name_with_history(
                    &lib,
                    &meeting_id,
                    speaker_id,
                    choice.person_ref(),
                    &model,
                    None,
                    &fence,
                    Some(&revision),
                    true,
                )
                .map(|(naming, edit)| Done::Named(naming, edit.map(Box::new))),
                Action::Reject(person) => {
                    let publication = ops::with_index(&lib, |tx, index| {
                        let meeting = tx.load_meeting(&meeting_id)?;
                        ops::check_speaker_fence(&meeting, &shown)?;
                        ops::check_speaker_revision(&meeting, speaker_id, &revision)?;
                        let proposed =
                            meeting.speaker(speaker_id).and_then(|speaker| {
                                match speaker.assignment {
                                    Assignment::Auto => speaker.person_id.as_ref(),
                                    Assignment::Suggested => speaker
                                        .suggestion
                                        .as_ref()
                                        .map(|suggestion| &suggestion.person_id),
                                    _ => None,
                                }
                            });
                        if proposed != Some(&person) {
                            return Err(broscribe_core::Error::Service {
                                code: "review_suggestion_changed",
                                message: i18n::t_in(locale, Key::ReviewSuggestionChanged).into(),
                            });
                        }
                        focus::reject_occurrence(
                            tx,
                            index,
                            &meeting_id,
                            speaker_id,
                            &person,
                            &model,
                            thresholds.as_ref(),
                        )?;
                        super::TranscriptRevision::capture(&tx.load_meeting(&meeting_id)?)
                    })?;
                    super::apply_retention_after_edit(&cli, [&publication]);
                    Ok(Done::Rejected)
                }
                Action::Dismiss(_) | Action::UndoDismiss { .. } => {
                    ops::with_index(&lib, |tx, index| {
                        let op = match &action {
                            Action::UndoDismiss { previous, .. } => {
                                ReviewDismissal::Replay(previous)
                            }
                            Action::Dismiss(true) => ReviewDismissal::Dismiss,
                            _ => ReviewDismissal::Restore,
                        };
                        let (before, outcome) = apply_review_dismissal(
                            tx,
                            index,
                            &meeting_id,
                            speaker_id,
                            &shown,
                            Some(&revision),
                            op,
                        )?;
                        let dismissal = if outcome.dismissed && outcome.changed {
                            let after = tx.load_meeting(&meeting_id)?;
                            let saved = after.speaker(speaker_id).ok_or_else(|| {
                                broscribe_core::Error::NotFound(
                                    i18n::t_in(locale, Key::ReviewCannotRead).into(),
                                )
                            })?;
                            Some(DismissalSnapshot {
                                revision: ops::speaker_revision(&after, saved),
                                previous: group_dismissal_times(&before, outcome.speaker_id),
                            })
                        } else {
                            None
                        };
                        Ok(Done::Dismissed(outcome, dismissal))
                    })
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                view.saving = None;
                view.message_kind = match &result {
                    Ok(Done::Named(naming, _)) if naming.warning.is_some() => StatusKind::Attention,
                    Ok(_) => StatusKind::Done,
                    Err(_) => StatusKind::Failed,
                };
                view.message = Some(ReviewText::new(|locale| {
                    let label = voice_label_in(speaker_id, meeting_title.as_deref(), locale);
                    let describe = |key| i18n::fmt_in(locale, key, &[("label", &label)]);
                    match &result {
                        Ok(Done::Named(naming, _)) => naming.message_in(locale, &label),
                        Ok(Done::Rejected) => describe(Key::ReviewRejected),
                        Ok(Done::Dismissed(outcome, _)) if outcome.dismissed => {
                            describe(Key::ReviewWasDismissed)
                        }
                        Ok(Done::Dismissed(..)) => describe(Key::ReviewRestored),
                        Err(e) => match e.code() {
                            "speakers_regrouped" => describe(Key::ReviewRegrouped),
                            "speakers_reanalysed" => describe(Key::ReviewReanalysed),
                            "speaker_changed"
                                if !matches!(
                                    action_decision,
                                    Decision::Name | Decision::Accept
                                ) =>
                            {
                                describe(Key::ReviewStaleVoice)
                            }
                            _ => failure_text(
                                &describe(Key::ReviewUpdateFailed),
                                &review_cause_in(locale, e),
                                "",
                            ),
                        },
                    }
                }));
                match &result {
                    Ok(Done::Dismissed(outcome, Some(dismissal)))
                        if view.shown && view.route_generation == route_generation =>
                    {
                        view.focus_intend(
                            &(outcome.meeting_id.clone(), outcome.speaker_id),
                            focus::Outcome::CantTell,
                        );
                        view.offer_undo(
                            (outcome.meeting_id.clone(), outcome.speaker_id),
                            meeting_title.clone(),
                            undo_fence,
                            Some(dismissal.clone()),
                            cx,
                        )
                    }
                    // A restored speaker is selected again.
                    Ok(Done::Dismissed(outcome, _)) if !outcome.dismissed => {
                        view.reselect = Some((outcome.meeting_id.clone(), outcome.speaker_id));
                    }
                    Err(broscribe_core::Error::LibraryBusy(_)) => {
                        if view.shown
                            && view.route_generation == route_generation
                            && view.undo.is_none()
                            && let Some(retry) = retry_undo
                            && retry.generation == view.undo_generation
                            && retry.generation > view.expired_undo_generation
                        {
                            view.undo = Some(*retry);
                        }
                    }
                    _ => {}
                }
                match result {
                    // The name is saved: run its confirm-samples job and
                    // the recheck it requested, and follow the recheck.
                    Ok(Done::Named(naming, edit)) => {
                        let key = (focus_id.clone(), speaker_id);
                        view.focus_intend(&key, focus::Outcome::Named(naming.person_name.clone()));
                        view.focus_named(&key, [focus_id.clone()]);
                        view.identity.remember(
                            Key::ReviewIdentification,
                            ReviewText::new(|locale| {
                                i18n::fmt_in(
                                    locale,
                                    Key::ReviewNamedHistory,
                                    &[
                                        (
                                            "label",
                                            &voice_label_in(
                                                speaker_id,
                                                meeting_title.as_deref(),
                                                locale,
                                            ),
                                        ),
                                        ("person", naming.person_name.text_in(locale)),
                                    ],
                                )
                            }),
                            edit.map(|edit| *edit),
                        );
                        view.recheck_focus = Some((focus_id, meeting_title));
                        view.recheck_hidden = None;
                        let request = naming.learning.clone();
                        view.state
                            .update(cx, |s, cx| s.recheck_requested(request, cx));
                    }
                    // Recheck saved meetings and run any vector refresh.
                    Ok(Done::Rejected) => {
                        view.state.update(cx, |s, cx| s.kick_jobs(cx));
                    }
                    _ => {}
                }
                view.state.update(cx, |s, cx| s.refresh_review_count(cx));
                view.reload(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Offers "Dismissed — Undo" for [`REVIEW_UNDO_WINDOW`].
    fn offer_undo(
        &mut self,
        key: RowKey,
        meeting_title: Option<String>,
        fence: Arc<SpeakerFence>,
        dismissal: Option<DismissalSnapshot>,
        cx: &mut Context<Self>,
    ) {
        self.undo_generation += 1;
        let generation = self.undo_generation;
        self.undo = Some(UndoDismiss {
            key,
            meeting_title,
            fence,
            group: None,
            dismissal,
            generation,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REVIEW_UNDO_WINDOW).await;
            this.update(cx, |view, cx| {
                view.expired_undo_generation = view.expired_undo_generation.max(generation);
                if view
                    .undo
                    .as_ref()
                    .is_some_and(|u| u.generation == generation)
                {
                    view.undo = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    // ---- rendering ----

    fn select_in_tab(&mut self, key: &RowKey, cx: &mut Context<Self>) -> bool {
        if self.tab == ReviewTab::Duplicates {
            return false;
        }
        if self.tab != ReviewTab::Dismissed {
            return self.select_key(key, cx);
        }
        let Some(ix) = self.dismissed.iter().position(|row| row.key() == *key) else {
            return false;
        };
        if self.dismissed_selection != ix {
            self.dismissed_selection = ix;
            self.reveal_selection = true;
            cx.notify();
        }
        true
    }

    fn activity_line(
        &self,
        ix: usize,
        row: &ReviewRow,
        tab_stop: bool,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        use super::activity_evidence::{self, Action};
        let evidence = row.activity.as_ref()?;
        let key = row.key();
        let selected = self
            .activity_cursor
            .as_ref()
            .filter(|(k, _)| k == &key)
            .map_or(0, |(_, i)| *i);
        Some(activity_evidence::line(
            ix,
            evidence,
            selected,
            tab_stop,
            &voice_label(&row.entry.item, cx),
            cx,
            move |this, action, _, cx| {
                if !this.select_in_tab(&key, cx) {
                    return;
                }
                match action {
                    Action::Select(i) => {
                        this.activity_cursor = Some((key.clone(), i));
                        cx.notify();
                    }
                    Action::Open(at) => this.state.update(cx, |state, cx| {
                        state.open_meeting_at_time(key.0.clone(), at, Some(key.1), cx)
                    }),
                }
            },
        ))
    }

    fn open_meeting(&mut self, key: &RowKey, cx: &mut Context<Self>) {
        if self.select_in_tab(key, cx) {
            self.state
                .update(cx, |state, cx| state.open_meeting(key.0.clone(), cx));
        }
    }

    fn close_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(popup) = self.row_popup.take() {
            popup.restore_focus(window, cx);
            cx.notify();
        }
    }

    fn open_selected_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (ix, key) = if self.tab == ReviewTab::Dismissed {
            (
                self.dismissed_selection,
                self.dismissed
                    .get(self.dismissed_selection)
                    .map(DismissedEntry::key),
            )
        } else {
            (
                self.selected,
                self.rows.get(self.selected).map(ReviewRow::key),
            )
        };
        if let Some((key, bounds)) = key.zip(self.row_layout_bounds(ix)) {
            let viewport = self.scroll.bounds();
            let origin = gpui::point(
                bounds.left() + px(12.),
                bounds.bottom().clamp(viewport.top(), viewport.bottom()),
            );
            self.open_row_menu(key, origin, window, cx);
        }
    }

    fn open_row_menu(
        &mut self,
        key: RowKey,
        origin: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.naming.is_some() || self.check_naming.is_some() || !self.select_in_tab(&key, cx) {
            return;
        }
        let (fence, revision, commands) = if self.tab == ReviewTab::Dismissed {
            let row = &self.dismissed[self.dismissed_selection];
            let fence = row.fence.clone();
            let commands = (fence.is_some() && self.saving.is_none())
                .then(|| {
                    (
                        i18n::t(Key::ReviewRestore, cx).into(),
                        RowCommand::Decide(Action::Dismiss(false)),
                    )
                })
                .into_iter()
                .collect::<Vec<_>>();
            (fence, row.revision.clone(), commands)
        } else {
            let row = &self.rows[self.selected];
            let fence = row.fence.clone();
            let mut commands = Vec::new();
            let selected = self
                .identification_for(&key)
                .map(|preview| preview.selected().count());
            let decision_label = |label: String| match selected {
                Some(count) => i18n::fmt_plural(
                    PluralKey::ReviewSelected,
                    count as u64,
                    &[("action", &label)],
                    cx,
                ),
                None => label,
            };
            if fence.is_some() && self.saving.is_none() {
                if let Some(person) = accept_target(&row.entry.item).cloned() {
                    let name = self
                        .names
                        .action_name(&row.entry.item, i18n::locale(cx))
                        .unwrap_or(i18n::t(Key::ReviewSuggestion, cx));
                    commands.push((
                        i18n::fmt(Key::ReviewAcceptName, &[("name", name)], cx),
                        RowCommand::Decide(Action::Accept(person.clone())),
                    ));
                    if selected != Some(0) {
                        commands.push((
                            decision_label(i18n::fmt(Key::ReviewRejectName, &[("name", name)], cx)),
                            RowCommand::Decide(Action::Reject(person)),
                        ));
                    }
                }
                commands.push((i18n::t(Key::ReviewName, cx).into(), RowCommand::Name));
                if selected != Some(0) {
                    commands.push((
                        decision_label(i18n::t(Key::ReviewCantTell, cx).into()),
                        RowCommand::Decide(Action::Dismiss(true)),
                    ));
                }
            }
            (fence, row.speaker_revision(), commands)
        };
        let can_play = self
            .selected_samples()
            .is_some_and(|(_, source, clips)| source.is_some() && !clips.is_empty());
        let view = cx.weak_entity();
        let dismissed = self.tab == ReviewTab::Dismissed;
        let snapshot = self.displayed_snapshot();
        let item = |label, command: RowCommand| {
            let view = view.clone();
            let key = key.clone();
            let fence = fence.clone();
            let revision = revision.clone();
            use gpui::assets::IconName;
            let item = kit::MenuItem::new(label);
            let item = match &command {
                RowCommand::Name => item.shortcut_for(Name),
                RowCommand::Play => item.shortcut_for(PlaySample).icon(IconName::Play),
                RowCommand::Open => item.icon(IconName::ExternalLink),
                RowCommand::Identify => item.icon(IconName::AudioLines),
                RowCommand::Decide(Action::Dismiss(true)) => item.shortcut_for(Dismiss),
                RowCommand::Decide(Action::Accept(_)) => item.shortcut_for(Decide),
                RowCommand::Decide(Action::Reject(_)) => item.shortcut_for(Reject),
                RowCommand::Decide(_) => item,
            };
            item.on_click(move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.close_row_menu(window, cx);
                    if this.tab == ReviewTab::Duplicates
                        || dismissed != (this.tab == ReviewTab::Dismissed)
                        || !this.select_in_tab(&key, cx)
                    {
                        if matches!(command, RowCommand::Name | RowCommand::Decide(_)) {
                            this.report_stale_selection(cx);
                        }
                        return;
                    }
                    match &command {
                        RowCommand::Open => this.open_meeting(&key, cx),
                        RowCommand::Identify => this
                            .state
                            .update(cx, |state, cx| state.open_identify(Some(key.0.clone()), cx)),
                        RowCommand::Play => this.play_selected(cx),
                        RowCommand::Name | RowCommand::Decide(_) => {
                            let (current_fence, current_revision) = if dismissed {
                                let row = &this.dismissed[this.dismissed_selection];
                                (&row.fence, row.revision.clone())
                            } else {
                                let row = &this.rows[this.selected];
                                (&row.fence, row.speaker_revision())
                            };
                            if current_fence != &fence || current_revision != revision {
                                this.message_kind = StatusKind::Attention;
                                this.message = Some(Key::ReviewSpeakerChanged.into());
                                cx.notify();
                                return;
                            }
                            if !this.require_displayed_snapshot(snapshot, cx) {
                                return;
                            }
                            match &command {
                                RowCommand::Name => this.start_naming(window, cx),
                                RowCommand::Decide(action) => {
                                    this.run(key.clone(), action.clone(), cx)
                                }
                                _ => unreachable!(),
                            }
                        }
                    }
                });
            })
        };
        // Named as the row's More button is.
        let name = i18n::fmt(
            Key::ReviewMoreFor,
            &[("speaker", &voice_name(key.1, cx))],
            cx,
        );
        let play_sample = i18n::t(Key::ReviewPlay, cx);
        let open_meeting = i18n::t(Key::ReviewOpenMeeting, cx);
        let full_view = i18n::t(Key::ReviewFullView, cx);
        self.row_popup = Some(RowPopup::open(
            origin,
            self.selected_list_focus(),
            name,
            window,
            cx,
            |mut menu: kit::MenuItems| {
                let has_decisions = !commands.is_empty();
                for (label, command) in commands {
                    menu = menu.item(item(label, command));
                }
                menu.width(gpui::rems(17.))
                    .when(has_decisions && !dismissed, kit::MenuItems::separator)
                    .when(can_play, |menu| {
                        menu.item(item(play_sample.into(), RowCommand::Play))
                    })
                    .item(item(open_meeting.into(), RowCommand::Open))
                    .when(!dismissed, |menu| {
                        menu.separator()
                            .item(item(full_view.into(), RowCommand::Identify))
                    })
            },
            Self::close_row_menu,
        ));
        cx.notify();
    }

    fn list_box_focus(&self, kind: render::QueueSection) -> &FocusHandle {
        match kind {
            render::QueueSection::Waiting => &self.focus_handle,
            render::QueueSection::Short => &self.short_focus,
            render::QueueSection::Dismissed => &self.dismissed_focus,
        }
    }

    /// Arrow navigation spans both lists. Keep a stable Tab stop in each
    /// direction, including when Shift+Tab lands on the last row control.
    fn waiting_tab_row(&self, short: bool) -> Option<usize> {
        let range = if short {
            self.primary_len..self.visible_waiting_len()
        } else {
            0..self.primary_len
        };
        [
            Some(self.selected),
            self.other_list_selection,
            Some(range.start),
        ]
        .into_iter()
        .flatten()
        .find(|i| range.contains(i))
    }

    fn show_selection_in(&mut self, kind: render::QueueSection, cx: &mut Context<Self>) {
        if self.focus.is_some() {
            return;
        }
        let index = if matches!(kind, render::QueueSection::Dismissed) {
            self.dismissed_selection
        } else {
            let Some(index) = self.waiting_tab_row(matches!(kind, render::QueueSection::Short))
            else {
                return;
            };
            self.select(index, cx);
            index
        };
        if let Some((list, local)) = self.virtual_waiting_list(index)
            && kit::show_list_item(list, local)
        {
            cx.notify();
        }
    }

    fn reveal_laid_out_selection(&mut self, cx: &mut Context<Self>) {
        if self.tab == ReviewTab::Duplicates {
            return;
        }
        let index = if self.tab == ReviewTab::Dismissed {
            self.dismissed_selection
        } else {
            self.selected
        };
        let empty = if self.tab == ReviewTab::Dismissed {
            self.dismissed.is_empty()
        } else {
            self.visible_waiting_len() == 0
        };
        if let Some((list, local)) = self.virtual_waiting_list(index)
            && (list.item_is_above_viewport(local) != Some(false)
                || list.item_is_below_viewport(local) != Some(false))
        {
            list.scroll_to(gpui::ListOffset {
                item_ix: local,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
        let Some(row) = self.row_layout_bounds(index).filter(|_| !empty) else {
            return;
        };
        let viewport = self.scroll.bounds();
        let mut offset = self.scroll.offset();
        if row.top() < viewport.top() || row.size.height > viewport.size.height {
            offset.y += viewport.top() - row.top();
        } else if row.bottom() > viewport.bottom() {
            offset.y += viewport.bottom() - row.bottom();
        } else {
            return;
        }
        self.scroll.set_offset(offset);
        cx.notify();
    }
}

/// The speaker recheck as the review queue shows it ([`ReviewView::recheck`]).
pub struct ShownRecheck {
    /// How a recheck requested here ended ([`learning::recheck_outcome`]).
    pub outcome: Option<Key>,
    /// The last status read: still checking, then committed counts. Empty
    /// when none could be read.
    pub lines: Vec<String>,
    /// The meetings it changed, with their link labels.
    pub links: Vec<(MeetingId, String)>,
    /// A newer read that failed, said under `lines`, which stay as its last
    /// known state.
    pub failure: Option<String>,
}

#[cfg(test)]
#[path = "u45_tests.rs"]
mod u45_tests;

#[cfg(test)]
mod tests {
    use broscribe_core::index::ReviewItem;
    use broscribe_core::schema::Segment;
    use broscribe_platform::PlayerState;
    use chrono::DateTime;
    use gpui::{TestAppContext, WindowHandle};

    use super::*;
    use crate::views::person_picker::fixtures::{self, Synthetic, sid};

    fn seg(id: u32, speaker: u32, start: f64, end: f64, text: &str) -> Segment {
        Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id,
            track: "t0".into(),
            speaker: Some(SpeakerId::new(speaker).unwrap()),
            start,
            end,
            text: text.into(),
            words: Vec::new(),
        }
    }

    fn item(assignment: Assignment) -> ReviewItem {
        ReviewItem {
            meeting_id: MeetingId::random(),
            meeting_title: Some("Weekly sync".into()),
            started_at: DateTime::parse_from_rfc3339("2026-03-02T10:00:00+00:00").unwrap(),
            speaker_id: SpeakerId::new(2).unwrap(),
            talk_s: 125.0,
            assignment,
            person_id: Some(PersonId::random()),
            person_name: Some("Rui".into()),
            score: Some(0.91),
            suggested_person_id: Some(PersonId::random()),
            suggested_name: Some("Ana".into()),
            suggested_score: Some(0.82),
        }
    }

    #[test]
    fn keys_map_to_actions() {
        let key = |s: &'static str| review_key(&Keystroke::parse(s).unwrap());
        assert_eq!(key("enter"), Some(ReviewKey::Accept));
        assert_eq!(key("r"), Some(ReviewKey::Reject));
        assert_eq!(key("shift-r"), Some(ReviewKey::Reject));
        assert_eq!(key("n"), Some(ReviewKey::Name));
        assert_eq!(key("d"), Some(ReviewKey::Dismiss));
        assert_eq!(key("shift-d"), Some(ReviewKey::Dismiss));
        assert_eq!(key("up"), Some(ReviewKey::Up));
        assert_eq!(key("down"), Some(ReviewKey::Down));
        assert_eq!(key("space"), Some(ReviewKey::Play));
        assert_eq!(key("cmd-r"), None);
        assert_eq!(key("ctrl-n"), None);
        assert_eq!(key("x"), None);
    }

    #[test]
    fn navigation_stays_in_bounds() {
        assert_eq!(step(0, 0, true), 0);
        assert_eq!(step(0, 3, false), 0);
        assert_eq!(step(0, 3, true), 1);
        assert_eq!(step(2, 3, true), 2);
        assert_eq!(step(2, 3, false), 1);
    }

    #[test]
    fn accept_targets_follow_the_assignment() {
        let auto = item(Assignment::Auto);
        assert_eq!(accept_target(&auto), auto.person_id.as_ref());
        let suggested = item(Assignment::Suggested);
        assert_eq!(
            accept_target(&suggested),
            suggested.suggested_person_id.as_ref()
        );
        assert_eq!(accept_target(&item(Assignment::None)), None);
        assert_eq!(
            proposal(&suggested).map(|(kind, _, _)| kind),
            Some(Key::ReviewSuggested)
        );
        assert_eq!(
            proposal(&auto).map(|(kind, _, _)| kind),
            Some(Key::ReviewAutomatic)
        );
    }

    #[test]
    fn review_causes_keep_preflight_advice_and_hide_short_preview_paths() {
        let changed = broscribe_core::Error::Service {
            code: "review_duplicate_changed",
            message: i18n::t_in(Locale::PtBr, Key::ReviewDuplicateChanged).into(),
        };
        let failed = broscribe_core::Error::Service {
            code: "io",
            message: "/private/synthetic/meeting.json: read failed".into(),
        };
        for locale in Locale::ALL {
            assert_eq!(
                review_cause_in(locale, &changed),
                i18n::t_in(locale, Key::ReviewDuplicateChanged)
            );
            assert_eq!(
                review_cause_in(locale, &failed),
                i18n::t_in(locale, Key::FeedbackCauseFile)
            );
        }
    }

    #[test]
    fn the_status_line_counts_dismissed_speakers() {
        assert_eq!(
            review_summary_in(Locale::EnUs, 0, 0, 0, ReviewCountLabel::Speakers),
            "No speakers to review"
        );
        assert_eq!(
            review_summary_in(Locale::EnUs, 0, 0, 3, ReviewCountLabel::Speakers),
            "No speakers to review · 3 dismissed"
        );
        assert_eq!(
            review_summary_in(Locale::EnUs, 1, 0, 1, ReviewCountLabel::Speakers),
            "1 speaker to review · 1 dismissed"
        );
        assert_eq!(
            review_summary_in(Locale::EnUs, 2, 1, 0, ReviewCountLabel::Speakers),
            "2 speakers to review"
        );
        assert_eq!(
            review_summary_in(Locale::EnUs, 0, 2, 1, ReviewCountLabel::Speakers),
            "No speakers to review · 2 voices without a transcript · 1 dismissed"
        );
        assert_eq!(
            review_summary_in(Locale::EnUs, 1, 0, 0, ReviewCountLabel::Decisions),
            "1 decision to review"
        );
        assert_eq!(
            review_summary_in(Locale::EnUs, 3, 1, 2, ReviewCountLabel::Decisions),
            "3 decisions to review · 2 dismissed"
        );
    }

    #[gpui::test]
    fn review_rows_share_the_meeting_and_rank_their_own_speaker(cx: &mut TestAppContext) {
        let (window, _, _, _, _) = open_review(cx);
        window
            .update(cx, |view, _, _| {
                let rows = view.rows();
                let first = &rows[0];
                let second = &rows[1];
                assert!(Arc::ptr_eq(
                    first.voice_meeting.as_ref().unwrap(),
                    second.voice_meeting.as_ref().unwrap()
                ));
                let target = second.voice_target().expect("readable voice");
                assert_eq!(target.speaker_id, second.key().1);
                assert_eq!(
                    second.fence.as_deref(),
                    Some(&SpeakerFence::of(&target.meeting))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn review_wording_uses_decision_kinds_even_when_counts_are_equal(cx: &mut TestAppContext) {
        let (window, _, _, _, _) = open_review(cx);
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.decision_count, view.primary_len);
                assert_eq!(view.summary(), "3 speakers to review");
                let first = &view.rows[0].entry.item;
                view.live.push(LiveReviewMeeting {
                    meeting_id: first.meeting_id.clone(),
                    title: first.meeting_title.clone(),
                    started_at: first.started_at,
                    recording_sha256: None,
                    items: Vec::new(),
                });
                // A mixed snapshot can carry the same displayed total during a
                // reload. Numeric equality never changes the unit of the result.
                assert_eq!(view.summary(), "3 decisions to review");
            })
            .unwrap();
    }

    #[gpui::test]
    fn start_identifying_fits_at_largest_and_activates_with_keyboard(cx: &mut TestAppContext) {
        let (window, app, _lib, _people, _dir) = open_review(cx);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(600.), px(720.)));
        visual.update(|window, cx| {
            crate::ui::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx);
            window.set_rem_size(cx.theme().font_size);
            window.blur(cx);
            window.draw(cx).clear(cx);
            window.focus_next(cx);
            window.draw(cx).clear(cx);
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| node.role() == Some(Role::Tab) && node.focused() == Some(true))
            );
            let bounds = (0..5)
                .find_map(|_| {
                    window.focus_next(cx);
                    window.draw(cx).clear(cx);
                    gpui::base::test_support::snapshots(window)
                        .into_iter()
                        .find(|node| {
                            node.role() == Some(Role::Button)
                                && node.label() == Some("Start identifying")
                                && node.focused() == Some(true)
                        })
                        .map(|node| node.bounds())
                })
                .expect("Start identifying follows the tabs and decision history controls");
            assert!(bounds.size.height >= window.rem_size());
            assert!(bounds.left() >= px(0.) && bounds.right() <= window.viewport_size().width);
        });
        visual.simulate_keystrokes("enter");
        visual.simulate_event(gpui::KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(matches!(app.read(cx).route(), Route::Identify { .. }));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("identify-title")).1,
                "Identify voices · 1 of 3"
            );
        });
    }

    #[gpui::test]
    fn review_row_menu_opens_identify_for_its_meeting(cx: &mut TestAppContext) {
        let (window, app, _, _, _) = open_review_with(cx, with_audio);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let meeting = window
            .update(&mut visual, |view, window, cx| {
                let key = view.rows[0].key();
                view.open_row_menu(
                    key.clone(),
                    gpui::point(60_u32.into(), 60_u32.into()),
                    window,
                    cx,
                );
                key.0
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role == "MenuItem" && node.name == "Identify in full view")
        );
        visual.update(|window, _| {
            let texts = gpui::base::test_support::texts(window);
            for hint in ["N", "D", "Space"] {
                assert!(
                    texts.iter().any(|text| text.text() == hint),
                    "missing {hint}"
                );
            }
        });
        visual.simulate_keystrokes("end enter");
        visual.run_until_parked();
        assert_eq!(
            app.read_with(&visual, |app, _| app.route().clone()),
            Route::Identify {
                meeting: Some(meeting)
            }
        );
    }

    #[gpui::test]
    fn review_opens_verified_activity_at_the_matched_speech(cx: &mut TestAppContext) {
        use broscribe_core::ledger::{self, Kind, Owner, Store};
        let (window, app, _lib, s, _dir) = open_review_with(cx, |lib, s| {
            lib.write(|tx| {
                let mut m = tx.load_meeting(&s.meeting)?;
                m.speakers.retain(|voice| voice.id == sid(2));
                m.speakers[0].auto_source =
                    Some(broscribe_core::schema::AutoNameSource::UiActivity);
                m.segments = vec![seg(1, 2, 10.7, 20.7, "Synthetic turn")];
                tx.save_meeting(&m)?;
                broscribe_core::index::Index::rebuild(tx)?;
                Ok(())
            })
            .unwrap();
            let path = lib.meeting_dir(&s.meeting).unwrap().join("captions.jsonl");
            let body = r#"{"type":"speaker_activity","data":{"display_name":"José Pereira","participant_key":"jose pereira","is_self":false,"signal":"speaking","start_s":10.7,"end_s":20.7}}"#;
            std::fs::write(&path, body).unwrap();
            Store::library(lib.root())
                .record_mark(
                    &Owner::Meeting(s.meeting.clone()),
                    &path,
                    Kind::Sidecar,
                    ledger::full_bytes_mark(body.as_bytes()),
                )
                .unwrap();
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let opened = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen = opened.clone();
        let _events = visual.update(|_, cx| {
            cx.subscribe(&app, move |_, event: &crate::state::AppEvent, _| {
                if let crate::state::AppEvent::OpenMeetingTime { id, at, speaker } = event {
                    *seen.borrow_mut() = Some((id.clone(), *at, *speaker));
                }
            })
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.name.contains("speaking indicator (unknown method)"))
        );
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.name.to_lowercase().contains("voice similarity"))
        );
        kit::dialog_gate::click(&mut visual, "activity-open-0", gpui::Role::Button);
        assert_eq!(*opened.borrow(), Some((s.meeting, 10.7, Some(sid(2)))));
    }

    #[gpui::test]
    fn review_queue_draws_one_title(cx: &mut TestAppContext) {
        let (window, _app, _lib, _people, _dir) = open_review(cx);
        cx.update_window(window.into(), |_, window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx).assert_title("review-title");
        })
        .unwrap();
    }

    #[gpui::test]
    fn rejecting_in_review_and_identify_keeps_audio_after_a_later_transcript_edit(
        cx: &mut TestAppContext,
    ) {
        use crate::views::retention_fixtures::{
            assert_retention_skips_newer_transcript, due_recording, retention_cli,
        };

        for (identify, already_rejected) in [(false, false), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let (app, lib, fixture) =
                fixtures::state_with_fake_cli(cx, dir.path(), retention_cli(dir.path()));
            let other = MeetingId::random();
            let first_audio = due_recording(&lib, &fixture.meeting);
            let other_audio = due_recording(&lib, &other);
            let key = (fixture.meeting.clone(), sid(2));
            if identify {
                // Both occurrences have the same voice. Exercise both an
                // unchecked occurrence and a checked one already rejected.
                ops::with_index(&lib, |tx, index| {
                    let mut first = tx.load_meeting(&fixture.meeting)?;
                    let mut second = tx.load_meeting(&other)?;
                    fixtures::set_voice(&mut first, 2, &[1., 0.]);
                    first.speakers[1].talk_s = 45.;
                    second.speakers = vec![first.speakers[1].clone()];
                    second.speakers[0].talk_s = 5.;
                    if already_rejected {
                        second.speakers[0].assignment = Assignment::None;
                        second.speakers[0].suggestion = None;
                        second.speakers[0]
                            .rejected_person_ids
                            .push(fixture.jose.clone());
                    }
                    second.segments = vec![first.segments[1].clone()];
                    second.duration_s = first.duration_s;
                    tx.save_meeting(&first)?;
                    index.upsert_meeting(tx, &first)?;
                    tx.save_meeting(&second)?;
                    index.upsert_meeting(tx, &second)
                })
                .unwrap();
            }
            app.update(cx, |state, cx| {
                if identify {
                    state.open_identify(None, cx);
                } else {
                    state.open_review(cx);
                }
            });
            let before = lib.load_meeting(&other).unwrap();
            let window = cx.add_window(move |window, cx| ReviewView::new(app, window, cx));
            cx.run_until_parked();
            window
                .update(cx, |view, _, cx| {
                    if identify {
                        assert_eq!(view.displayed_group(&key).unwrap().meeting_count(), 2);
                        if !already_rejected {
                            view.focus_include(key.clone(), other.clone(), false, cx);
                        }
                        view.decide_voice(key.clone(), true, cx);
                    } else {
                        view.selected = view.rows.iter().position(|row| row.key() == key).unwrap();
                        view.reject_selected(cx);
                    }
                })
                .unwrap();
            cx.run_until_parked();
            assert_retention_skips_newer_transcript(
                dir.path(),
                &lib,
                &fixture.meeting,
                &first_audio,
            );
            assert!(
                lib.load_meeting(&fixture.meeting)
                    .unwrap()
                    .speaker(sid(2))
                    .unwrap()
                    .rejected_person_ids
                    .contains(&fixture.jose)
            );
            assert_eq!(lib.load_meeting(&other).unwrap(), before);
            assert_eq!(
                std::fs::read_to_string(other_audio).unwrap(),
                other.as_str()
            );
        }
    }

    pub(super) fn open_review(
        cx: &mut TestAppContext,
    ) -> (
        WindowHandle<ReviewView>,
        Entity<AppState>,
        Library,
        Synthetic,
        tempfile::TempDir,
    ) {
        open_review_with(cx, |_, _| {})
    }

    /// [`open_review`] after `prepare` changed the seeded library.
    pub(super) fn open_review_with(
        cx: &mut TestAppContext,
        prepare: impl FnOnce(&Library, &Synthetic),
    ) -> (
        WindowHandle<ReviewView>,
        Entity<AppState>,
        Library,
        Synthetic,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| cx.bind_keys(crate::ui::keymap::key_bindings(cx)));
        let (app, lib, s) = fixtures::state(cx, dir.path());
        prepare(&lib, &s);
        app.update(cx, |st, cx| st.open_review(cx));
        let window = cx.add_window({
            let app = app.clone();
            |window, cx| ReviewView::new(app, window, cx)
        });
        cx.run_until_parked();
        (window, app, lib, s, dir)
    }

    #[gpui::test]
    fn review_and_dismissed_dates_do_not_depend_on_the_stored_offset(cx: &mut TestAppContext) {
        let (window, _app, _lib, _synthetic, _dir) = open_review(cx);
        window
            .update(cx, |view, win, cx| {
                let at = DateTime::parse_from_rfc3339("2026-01-01T23:30:00Z").unwrap();
                let other = DateTime::parse_from_rfc3339("2026-01-02T01:30:00+02:00").unwrap();
                let mut row = view.rows()[0].clone();
                let read = |row: &ReviewRow| {
                    let element = view.render_waiting(0, row, false, win, cx).into_element();
                    assert_eq!(
                        gpui::Element::a11y_role(&element),
                        Some(Role::ListBoxOption)
                    );
                    let mut node = gpui::accesskit::Node::new(Role::ListBoxOption);
                    gpui::Element::write_a11y_info(&element, &mut node);
                    node.label().expect("review's accessible text").to_owned()
                };
                row.entry.item.started_at = at;
                let first = read(&row);
                row.entry.item.started_at = other;
                assert_eq!(read(&row), first);
                assert!(
                    first.contains(&crate::ui::format::spoken_date_time_in(
                        i18n::locale(cx),
                        &at
                    )),
                    "{first}"
                );

                let mut dismissed = DismissedEntry {
                    row: DismissedRow {
                        meeting_id: row.entry.item.meeting_id.clone(),
                        meeting_title: row.entry.item.meeting_title.clone(),
                        started_at: at,
                        speaker_id: row.entry.item.speaker_id,
                        talk_s: row.entry.item.talk_s,
                        assignment: row.entry.item.assignment,
                        person_id: None,
                        dismissed_at: at,
                        sample_text: Vec::new(),
                    },
                    fence: row.fence.clone(),
                    revision: row.speaker_revision(),
                    source: None,
                    samples: Vec::new(),
                };
                let read = |row: &DismissedEntry| {
                    let element = view.render_dismissed(0, row, false, win, cx).into_element();
                    let mut node = gpui::accesskit::Node::new(Role::ListBoxOption);
                    gpui::Element::write_a11y_info(&element, &mut node);
                    node.label()
                        .expect("dismissed row’s accessible text")
                        .to_owned()
                };
                let first = read(&dismissed);
                dismissed.row.started_at = other;
                assert_eq!(read(&dismissed), first);
                assert!(
                    first.contains(&crate::ui::format::spoken_date_time_in(
                        i18n::locale(cx),
                        &at
                    )),
                    "{first}"
                );
            })
            .unwrap();
    }

    fn keys(view: &ReviewView) -> Vec<SpeakerId> {
        view.rows()
            .iter()
            .map(|r| r.entry.item.speaker_id)
            .collect()
    }

    pub(super) fn dismissed_at(lib: &Library, s: &Synthetic, n: u32) -> bool {
        let m = lib.load_meeting(&s.meeting).unwrap();
        m.speaker(sid(n)).unwrap().review_dismissed_at.is_some()
    }

    fn badge(app: &Entity<AppState>, cx: &mut TestAppContext) -> Option<usize> {
        app.update(cx, |s, cx| s.refresh_review_count(cx));
        cx.run_until_parked();
        app.read_with(cx, |s, _| s.review_count())
    }

    /// Voice 1 gets three lines (4 s at 20 s, 3 s at 5 s, 2 s at 30 s)
    /// and the meeting a natively playable recording; a fake player plays.
    pub(super) fn with_audio(lib: &Library, s: &Synthetic) {
        use broscribe_core::schema::{Handling, Recording};
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.segments.push(seg(4, 1, 20.0, 24.0, "the longest line"));
            m.segments.push(seg(5, 1, 30.0, 32.0, "the shortest line"));
            m.recording = Some(Recording {
                state: RecordingState::Available,
                handling: Handling::Copy,
                path: "audio.m4a".into(),
                original_path: None,
                sha256: "ab".repeat(32),
                source_sha256: None,
                sources: Vec::new(),
                bytes: 9,
                retention_override: None,
                delete_after: None,
            });
            tx.save_meeting(&m)
        })
        .unwrap();
        std::fs::write(
            lib.meeting_dir(&s.meeting).unwrap().join("audio.m4a"),
            b"synthetic",
        )
        .unwrap();
    }

    fn player_position(app: &Entity<AppState>, cx: &mut TestAppContext) -> PlayerState {
        app.update(cx, |s, _| s.player_mut().unwrap().poll())
    }

    /// The line shown under row `ix`, if its samples are current.
    fn shown_line(view: &ReviewView, ix: usize) -> Option<String> {
        let row = &view.rows()[ix];
        let key = playback_key(&row.key());
        SampleControls {
            key: &key,
            speaker: &speaker_label(&row.entry.item),
            clips: &row.samples,
            playable: row.source.is_some(),
            tab_stop: ix == view.selected,
            keyboard: None,
        }
        .current_line(&view.cursor, Locale::EnUs)
        .map(|(text, _)| text)
    }

    #[gpui::test]
    fn review_keys_follow_selection_when_another_rows_button_has_focus(cx: &mut TestAppContext) {
        let (window, app, _lib, _synthetic, _dir) = open_review_with(cx, with_audio);
        app.update(cx, |state, _| {
            state.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )));
        });
        window
            .update(cx, |view, win, cx| view.focus_handle.focus(win, cx))
            .unwrap();
        cx.run_until_parked();
        window.update(cx, |_, win, cx| win.focus_next(cx)).unwrap();
        window
            .update(cx, |view, win, cx| {
                assert!(view.selected_row_focus.contains_focused(win, cx));
                // A reload may move selection while a control retains focus.
                view.select(1, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "space");
        cx.run_until_parked();
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 10.0 }
        );
        cx.simulate_keystrokes(window.into(), "down");
        window
            .update(cx, |view, win, _| {
                assert_eq!(view.selected, 2);
                assert!(view.focus_handle.is_focused(win));
            })
            .unwrap();
    }

    #[gpui::test]
    fn samples_step_in_rank_order_and_another_sample_stops_the_first(cx: &mut TestAppContext) {
        let (window, app, _lib, _s, _dir) = open_review_with(cx, with_audio);
        app.update(cx, |st, _| {
            st.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        let play = |cx: &mut TestAppContext,
                    f: &dyn Fn(&mut ReviewView, &mut Context<ReviewView>)| {
            window.update(cx, |view, _, cx| f(view, cx)).unwrap();
            cx.run_until_parked();
        };
        window
            .update(cx, |view, _, _| {
                assert_eq!(keys(view), [sid(1), sid(2), sid(3)]);
                assert_eq!(view.rows()[0].samples.len(), 3);
                assert_eq!(shown_line(view, 0), None, "nothing played yet");
            })
            .unwrap();
        // Play sample: the longest line first.
        play(cx, &|view, cx| view.play_selected(cx));
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 20.0 }
        );
        let line = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, _| shown_line(view, 0).unwrap())
                .unwrap()
        };
        assert_eq!(
            line(cx),
            "Sample 1 of 3 · longest · 0:20 Voice 1 in “Synthetic sync”: the longest line"
        );
        // Next steps in rank order and plays; it wraps around.
        play(cx, &|view, cx| view.step_selected(true, cx));
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 5.0 }
        );
        assert_eq!(
            line(cx),
            "Sample 2 of 3 · 0:05 Voice 1 in “Synthetic sync”: line 1"
        );
        play(cx, &|view, cx| view.step_selected(true, cx));
        assert!(line(cx).starts_with("Sample 3 of 3 · 0:30"));
        play(cx, &|view, cx| view.step_selected(true, cx));
        assert!(line(cx).starts_with("Sample 1 of 3 · longest"));
        // Previous goes back (wrapping too).
        play(cx, &|view, cx| view.step_selected(false, cx));
        assert!(line(cx).starts_with("Sample 3 of 3"));
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 30.0 }
        );
        // Another speaker's sample stops the first.
        play(cx, &|view, cx| {
            view.select(1, cx);
            view.play_selected(cx);
        });
        window
            .update(cx, |view, _, _| {
                let first = playback_key(&view.rows()[0].key());
                let second = playback_key(&view.rows()[1].key());
                assert!(!view.playback.is_playing(&first));
                assert!(view.playback.is_playing(&second));
                assert_eq!(shown_line(view, 0), None);
                assert_eq!(
                    shown_line(view, 1).unwrap(),
                    "Sample · 0:10 Voice 2 in “Synthetic sync”: line 2"
                );
            })
            .unwrap();
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 10.0 }
        );
    }

    #[gpui::test]
    fn a_second_press_on_a_loading_sample_stops_it(cx: &mut TestAppContext) {
        let (window, app, _lib, _s, _dir) = open_review_with(cx, with_audio);
        app.update(cx, |st, _| {
            st.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        window
            .update(cx, |view, _, cx| {
                view.play_selected(cx);
                assert!(
                    view.playback
                        .is_pending(&playback_key(&view.rows()[0].key()))
                );
                view.play_selected(cx);
                assert!(view.playback.active().is_none());
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!matches!(
            player_position(&app, cx),
            PlayerState::Playing { .. }
        ));
    }

    #[gpui::test]
    fn review_shortcuts_refuse_to_use_the_replacement_row(cx: &mut TestAppContext) {
        let (window, _app, lib, fixture, _dir) = open_review(cx);
        let shown = window
            .update(cx, |view, _, _| view.displayed_snapshot())
            .unwrap();
        ops::with_index(&lib, |tx, index| {
            let meeting = tx.load_meeting(&fixture.meeting)?;
            ops::dismiss_review(
                tx,
                index,
                &fixture.meeting,
                sid(1),
                &SpeakerFence::of(&meeting),
            )
        })
        .unwrap();
        let before = lib.load_meeting(&fixture.meeting).unwrap();
        let fresh = load_review(&lib).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.apply_rows(view.generation, Ok(fresh), cx);
                assert_eq!(view.rows[view.selected].key().1, sid(2));
                for action in [
                    ReviewKey::Accept,
                    ReviewKey::Name,
                    ReviewKey::Reject,
                    ReviewKey::Dismiss,
                ] {
                    view.dispatch_key(shown, action, window, cx);
                    assert!(view.message().unwrap().contains("selection changed"));
                    assert!(view.saving.is_none());
                    assert!(view.naming.is_none());
                }
            })
            .unwrap();
        cx.run_until_parked();
        let after = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(
            ops::speaker_revision(&before, before.speaker(sid(2)).unwrap()),
            ops::speaker_revision(&after, after.speaker(sid(2)).unwrap())
        );
    }

    #[gpui::test]
    fn restore_and_undo_refuse_a_different_dismissal_of_the_same_speaker(cx: &mut TestAppContext) {
        for undo in [false, true] {
            let (window, _app, lib, fixture, _dir) = open_review(cx);
            window
                .update(cx, |view, _, cx| view.dismiss_selected(cx))
                .unwrap();
            cx.run_until_parked();
            let key = (fixture.meeting.clone(), sid(1));
            let changed_at = lib
                .write(|tx| {
                    let mut meeting = tx.load_meeting(&fixture.meeting)?;
                    let saved = meeting.speaker_mut(sid(1)).unwrap();
                    let changed_at =
                        saved.review_dismissed_at.unwrap() + chrono::Duration::minutes(1);
                    saved.review_dismissed_at = Some(changed_at);
                    tx.save_meeting(&meeting)?;
                    Ok(changed_at)
                })
                .unwrap();
            // The refreshed library is only visible to the writer. Both old
            // controls refer to the original dismissal, with the same fence.
            window
                .update(cx, |view, _, cx| {
                    if undo {
                        let generation = view.undo.as_ref().unwrap().generation;
                        view.undo_shown(generation, cx);
                    } else {
                        view.restore(key, cx);
                    }
                })
                .unwrap();
            cx.run_until_parked();
            assert_eq!(
                lib.load_meeting(&fixture.meeting)
                    .unwrap()
                    .speaker(sid(1))
                    .unwrap()
                    .review_dismissed_at,
                Some(changed_at),
            );
            window
                .update(cx, |view, _, _| {
                    assert!(view.message().unwrap().contains("speaker changed"));
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn an_old_undo_offer_cannot_restore_the_next_dismissed_speaker(cx: &mut TestAppContext) {
        let (window, _, lib, fixture, _dir) = open_review(cx);
        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        let first = window
            .update(cx, |view, _, cx| {
                let first = view.undo.as_ref().unwrap().generation;
                view.dismiss_selected(cx);
                first
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_ne!(view.undo.as_ref().unwrap().generation, first);
                view.undo_shown(first, cx);
                assert!(view.message().unwrap().contains("selection changed"));
            })
            .unwrap();
        cx.run_until_parked();
        assert!(dismissed_at(&lib, &fixture, 1));
        assert!(dismissed_at(&lib, &fixture, 2));
    }

    #[gpui::test]
    fn review_picker_refuses_identity_changes_within_the_same_namespace(cx: &mut TestAppContext) {
        use broscribe_core::queue::{CONFIRM_KIND, Queue};

        let (window, _, lib, fixture, _dir) = open_review(cx);
        window
            .update(cx, |view, window, cx| view.start_naming(window, cx))
            .unwrap();
        cx.run_until_parked();
        let before = lib.load_meeting(&fixture.meeting).unwrap();
        ops::with_index(&lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &fixture.meeting,
                sid(1),
                fixture.jose.as_str(),
                Vec::new(),
                &fixtures::voice_model(),
            )
        })
        .unwrap();
        let after = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(SpeakerFence::of(&before), SpeakerFence::of(&after));
        window
            .update(cx, |view, window, cx| {
                let generation = view.naming.as_ref().unwrap().generation;
                view.choose(
                    generation,
                    PersonChoice::Existing(fixture.ana.clone()),
                    window,
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            named(&lib, &fixture, 1),
            (Assignment::Confirmed, Some(fixture.jose.clone()))
        );
        assert!(
            Queue::open(lib.root())
                .unwrap()
                .list(CONFIRM_KIND)
                .unwrap()
                .is_empty()
        );
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.message()
                        .unwrap()
                        .contains("speaker or suggestion changed")
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn cant_tell_removes_the_row_and_undo_restores_it(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_review(cx);
        assert_eq!(badge(&app, cx), Some(3));
        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(dismissed_at(&lib, &s, 1));
        window
            .update(cx, |view, _, _| {
                assert_eq!(keys(view), [sid(2), sid(3)]);
                assert_eq!(
                    view.message(),
                    Some("Voice 1 in “Synthetic sync”: dismissed.")
                );
                assert!(view.undo.is_some());
                assert_eq!(view.dismissed().len(), 1);
                assert_eq!(view.summary(), "2 speakers to review · 1 dismissed");
            })
            .unwrap();
        assert_eq!(badge(&app, cx), Some(2), "the badge excludes dismissed");
        // Nothing else changed: the speaker stays unnamed.
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));

        window
            .update(cx, |view, _, cx| view.undo_dismiss(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!dismissed_at(&lib, &s, 1));
        window
            .update(cx, |view, _, _| {
                assert_eq!(keys(view), [sid(1), sid(2), sid(3)]);
                assert_eq!(view.selected(), 0, "the restored speaker is selected again");
                assert!(view.undo.is_none());
                assert!(view.dismissed().is_empty());
                assert_eq!(
                    view.message(),
                    Some("Voice 1 in “Synthetic sync” is back in the review queue.")
                );
            })
            .unwrap();
        assert_eq!(badge(&app, cx), Some(3));

        // The Undo offer ends after its window.
        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.undo.is_some()))
            .unwrap();
        cx.executor().advance_clock(REVIEW_UNDO_WINDOW);
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.undo.is_none()))
            .unwrap();
        assert!(dismissed_at(&lib, &s, 1));
    }

    #[gpui::test]
    fn single_undo_dismiss_survives_library_busy_until_expiry_or_stale(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| cx.bind_keys(crate::ui::keymap::key_bindings(cx)));
        let library = Library::open(dir.path().join("lib"))
            .unwrap()
            .with_lock_wait(std::time::Duration::ZERO);
        let s = fixtures::seed(&library);
        let lib = library.clone();
        let app = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    broscribe_platform::resolve_paths(&broscribe_platform::fakes::FakePaths::new(
                        dir.path(),
                    ))
                    .unwrap(),
                    Default::default(),
                    library,
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        app.update(cx, |st, cx| {
            st.set_local_jobs_allowed(false, cx);
            st.open_review(cx);
        });
        cx.update(gpui::init);
        let window = cx.add_window({
            let app = app.clone();
            |window, cx| ReviewView::new(app, window, cx)
        });
        cx.run_until_parked();

        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(dismissed_at(&lib, &s, 1));
        let initial_gen = window
            .update(cx, |view, _, _| view.undo.as_ref().unwrap().generation)
            .unwrap();

        // While the library writer lock is held, Undo fails with LibraryBusy
        // and keeps the single-dismissal offer intact (without extending expiry).
        lib.write(|_| {
            window
                .update(cx, |view, _, cx| view.undo_dismiss(cx))
                .unwrap();
            cx.run_until_parked();
            Ok(())
        })
        .unwrap();
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.undo.as_ref().map(|u| u.generation),
                    Some(initial_gen),
                    "LibraryBusy must keep the original UndoDismiss offer"
                );
            })
            .unwrap();
        assert!(dismissed_at(&lib, &s, 1));

        // Retrying after the lock clears restores the speaker and clears Undo.
        window
            .update(cx, |view, _, cx| view.undo_dismiss(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!dismissed_at(&lib, &s, 1));
        window
            .update(cx, |view, _, _| assert!(view.undo.is_none()))
            .unwrap();

        // Stale speaker evidence (non-LibraryBusy failure) does NOT restore Undo.
        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(dismissed_at(&lib, &s, 1));
        ops::with_index(&lib, |tx, index| {
            let mut m = tx.load_meeting(&s.meeting)?;
            m.speaker_mut(sid(1))
                .unwrap()
                .rejected_person_ids
                .push(s.ana.clone());
            tx.save_meeting(&m)?;
            index.upsert_meeting(tx, &m)
        })
        .unwrap();
        window
            .update(cx, |view, _, cx| view.undo_dismiss(cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.undo.is_none(),
                    "speaker_changed must not restore the UndoDismiss offer"
                );
            })
            .unwrap();

        // Expiry is not extended when LibraryBusy happens near the end of the window.
        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(REVIEW_UNDO_WINDOW - std::time::Duration::from_secs(1));
        lib.write(|_| {
            window
                .update(cx, |view, _, cx| view.undo_dismiss(cx))
                .unwrap();
            cx.run_until_parked();
            Ok(())
        })
        .unwrap();
        window
            .update(cx, |view, _, _| assert!(view.undo.is_some()))
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.undo.is_none(),
                    "original nine-minute window must still expire after LibraryBusy"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn empty_queue_counts_dismissed_and_the_list_restores(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_review(cx);
        for _ in 0..3 {
            window
                .update(cx, |view, _, cx| view.dismiss_selected(cx))
                .unwrap();
            cx.run_until_parked();
        }
        assert!((1..=3).all(|n| dismissed_at(&lib, &s, n)));
        assert_eq!(badge(&app, cx), Some(0));
        let restored = window
            .update(cx, |view, win, cx| {
                assert!(view.rows().is_empty());
                assert_eq!(view.summary(), "No speakers to review · 3 dismissed");
                assert_eq!(view.tab, ReviewTab::Identify);
                view.open_tab(ReviewTab::Dismissed, win, cx);
                assert_eq!(view.tab, ReviewTab::Dismissed);
                let listed: Vec<SpeakerId> =
                    view.dismissed().iter().map(|d| d.row.speaker_id).collect();
                assert_eq!(listed, [sid(1), sid(2), sid(3)]);
                let key = view.dismissed()[1].key();
                view.restore(key.clone(), cx);
                key
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(restored.1, sid(2));
        assert!(!dismissed_at(&lib, &s, 2));
        window
            .update(cx, |view, _, _| {
                assert_eq!(keys(view), [sid(2)]);
                assert_eq!(view.dismissed().len(), 2);
                assert_eq!(view.summary(), "1 speaker to review · 2 dismissed");
                // Restoring offers no Undo.
                assert!(view.undo.is_none());
            })
            .unwrap();
        assert_eq!(badge(&app, cx), Some(1));
    }

    #[gpui::test]
    fn cant_tell_on_a_reanalysed_meeting_is_refused(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_review(cx);
        // Reanalysed elsewhere; the view has not reloaded.
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&s.meeting)?;
            meeting.speaker_namespace = "replacement-analysis".into();
            tx.save_meeting(&meeting)
        })
        .unwrap();
        window
            .update(cx, |view, _, cx| view.dismiss_selected(cx))
            .unwrap();
        cx.run_until_parked();
        assert!(!dismissed_at(&lib, &s, 1));
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.message(),
                    Some(
                        "Voice 1 in “Synthetic sync”: This meeting was reanalysed; review its \
                         speakers again."
                    )
                );
                assert!(view.undo.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_reload_follows_the_playing_clip_or_stops_it(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_review_with(cx, with_audio);
        app.update(cx, |st, _| {
            st.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        let edit = |cx: &mut TestAppContext, change: &dyn Fn(&mut Meeting)| {
            lib.write(|tx| {
                let mut m = tx.library().load_meeting(&s.meeting)?;
                change(&mut m);
                tx.save_meeting(&m)
            })
            .unwrap();
            window.update(cx, |view, _, cx| view.reload(cx)).unwrap();
            cx.run_until_parked();
        };
        let state = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, _| {
                    let key = playback_key(&view.rows()[0].key());
                    (view.playback.is_playing(&key), shown_line(view, 0))
                })
                .unwrap()
        };
        window
            .update(cx, |view, _, cx| {
                view.play_selected(cx);
                view.step_selected(true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 5.0 }
        );
        // Moved: a longer line ranks first; the line shown follows the
        // clip still playing.
        edit(cx, &|m| {
            m.segments.push(seg(6, 1, 40.0, 46.0, "a new long line"))
        });
        let (playing, line) = state(cx);
        assert!(playing);
        assert_eq!(
            line.unwrap(),
            "Sample 3 of 4 · 0:05 Voice 1 in “Synthetic sync”: line 1"
        );
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 5.0 }
        );
        // Removed: the playing line is no longer a candidate; it stops and no
        // other clip's text is shown for it.
        edit(cx, &|m| m.segments.retain(|seg| seg.id != 1));
        assert_eq!(state(cx), (false, None));
        app.update(cx, |s, _| assert!(!s.player_mut().unwrap().is_playing()));
        // Playing again starts at the longest.
        window
            .update(cx, |view, _, cx| view.play_selected(cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            player_position(&app, cx),
            PlayerState::Playing { position_s: 40.0 }
        );
    }

    #[gpui::test]
    fn many_dismissed_speakers_scroll_and_every_restore_is_reachable(cx: &mut TestAppContext) {
        const EXTRA: u32 = 30;
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            for n in 4..4 + EXTRA {
                let mut speaker = broscribe_core::schema::Speaker::new(sid(n), "t0");
                speaker.talk_s = 2.0;
                speaker.review_dismissed_at = Some(broscribe_core::schema::now());
                m.speakers.push(speaker);
                m.segments.push(seg(
                    n,
                    n,
                    f64::from(n) * 2.0,
                    f64::from(n) * 2.0 + 1.0,
                    "hm",
                ));
            }
            tx.save_meeting(&m)
        })
        .unwrap();
        app.update(cx, |st, cx| st.open_review(cx));
        let window = cx.open_window(gpui::size(gpui::px(700.), gpui::px(400.)), {
            let app = app.clone();
            move |window, cx| ReviewView::new(app, window, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |view, win, cx| {
                assert_eq!(view.dismissed().len(), EXTRA as usize);
                view.open_tab(ReviewTab::Dismissed, win, cx);
            })
            .unwrap();
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        let tree = vcx.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("review-dismissed-list")).0, "ListBox");
        let last = "review-restore-29";
        assert!(
            tree.all(last).is_empty(),
            "offscreen restore should be virtualized"
        );
        window
            .update(&mut vcx, |view, window, cx| {
                view.dismissed_focus.focus(window, cx);
            })
            .unwrap();
        vcx.simulate_keystrokes("end");
        vcx.run_until_parked();
        crate::ui::kit::dialog_gate::draw(&mut vcx);
        let (list, outer) = window
            .update(&mut vcx, |view, _, _| {
                (view.dismissed_list.viewport_bounds(), view.scroll.bounds())
            })
            .unwrap();
        assert!(list.size.height > px(0.) && list.size.height < px(400.));
        let restore = vcx.debug_bounds(last).unwrap();
        assert!(
            restore.intersects(&list) && restore.intersects(&outer),
            "the last Restore is not in view: {restore:?} in {list:?}, {outer:?}"
        );
        vcx.simulate_click(restore.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        let last_speaker = sid(4 + EXTRA - 1);
        assert!(
            lib.load_meeting(&s.meeting)
                .unwrap()
                .speaker(last_speaker)
                .unwrap()
                .review_dismissed_at
                .is_none()
        );
    }

    /// Opens the picker on row `row` and lets it load.
    fn start(
        window: &WindowHandle<ReviewView>,
        cx: &mut TestAppContext,
        row: usize,
    ) -> Entity<PersonPicker> {
        let picker = window
            .update(cx, |view, window, cx| {
                view.select(row, cx);
                view.start_naming(window, cx);
                view.picker().unwrap().clone()
            })
            .unwrap();
        cx.run_until_parked();
        picker
    }

    pub(super) fn named(lib: &Library, s: &Synthetic, n: u32) -> (Assignment, Option<PersonId>) {
        let m = lib.load_meeting(&s.meeting).unwrap();
        let speaker = m.speaker(sid(n)).unwrap();
        (speaker.assignment, speaker.person_id.clone())
    }

    #[gpui::test]
    fn naming_picks_an_existing_person_for_the_row_it_was_opened_on(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_review(cx);
        let before = fixtures::people_count(&lib);
        window
            .update(cx, |view, _, _| {
                let speakers: Vec<SpeakerId> = view
                    .rows()
                    .iter()
                    .map(|r| r.entry.item.speaker_id)
                    .collect();
                assert_eq!(speakers, [sid(1), sid(2), sid(3)]);
            })
            .unwrap();
        let picker = start(&window, cx, 0);
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |p, cx| p.set_query("silva", window, cx));
            })
            .unwrap();
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
            });
            cx.run_until_parked();
            let label = window
                .update(cx, |view, _, cx| {
                    assert!(picker.read(cx).query() == "silva");
                    i18n::fmt(
                        Key::ReviewNameFor,
                        &[("voice", &voice_label(&view.rows()[0].entry.item, cx))],
                        cx,
                    )
                })
                .unwrap();
            cx.update_window(window.into(), |_, window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "Group" && node.name == label),
                    "picker label in {}",
                    locale.tag()
                );
            })
            .unwrap();
        }
        window
            .update(cx, |view, _, cx| {
                // The user moves to another row before choosing.
                view.select(1, cx);
                picker.update(cx, |p, cx| {
                    assert_eq!(p.candidates().count(), 2);
                    let ix = p.candidates().position(|c| c.id == s.ana_other).unwrap();
                    p.pick(ix, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            named(&lib, &s, 1),
            (Assignment::Confirmed, Some(s.ana_other.clone()))
        );
        assert_eq!(named(&lib, &s, 2).0, Assignment::Suggested);
        assert_eq!(fixtures::people_count(&lib), before);
        window
            .update(cx, |view, _, _| {
                assert!(view.picker().is_none());
                assert!(
                    view.rows()
                        .iter()
                        .all(|r| r.entry.item.speaker_id != sid(1))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn closed_pickers_and_unmatched_enter_name_nobody(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_review(cx);
        let before = fixtures::people_count(&lib);
        // Opened on speaker 1, then the user leaves the review queue.
        let left = start(&window, cx, 0);
        app.update(cx, |st, cx| st.navigate(Route::Meetings, cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.picker().is_none()))
            .unwrap();
        app.update(cx, |st, cx| st.open_review(cx));
        // Cancelled.
        let cancelled = start(&window, cx, 0);
        cancelled.update(cx, |p, cx| p.cancel(cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.picker().is_none()))
            .unwrap();
        // Replaced by a picker on speaker 3.
        let replaced = start(&window, cx, 0);
        let current = start(&window, cx, 2);
        // Late choices from closed pickers change nothing.
        for old in [&left, &cancelled, &replaced] {
            old.update(cx, |p, cx| p.pick(0, cx));
        }
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(named(&lib, &s, 3), (Assignment::None, None));
        // Return on an unmatched name leaves the speaker and People unchanged.
        window
            .update(cx, |_, window, cx| {
                current.update(cx, |p, cx| {
                    p.set_query("Carla Nova", window, cx);
                    p.confirm_highlighted(cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 3), (Assignment::None, None));
        assert_eq!(fixtures::people_count(&lib), before);
        // The open picker names its own speaker through an alias match.
        window
            .update(cx, |view, window, cx| {
                assert!(view.picker().is_some());
                current.update(cx, |p, cx| {
                    p.set_query("ze", window, cx);
                    p.confirm_highlighted(cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            named(&lib, &s, 3),
            (Assignment::Confirmed, Some(s.jose.clone()))
        );
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(fixtures::people_count(&lib), before);
    }

    #[gpui::test]
    fn cached_review_picker_cannot_name_a_reanalysed_speaker(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_review(cx);
        let picker = start(&window, cx, 0);
        let before = fixtures::people_count(&lib);
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&s.meeting)?;
            meeting.speaker_namespace = "replacement-analysis".into();
            tx.save_meeting(&meeting)
        })
        .unwrap();
        // The index row and view have not refreshed: the locked check must refuse.
        picker.update(cx, |p, cx| p.pick(0, cx));
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(fixtures::people_count(&lib), before);
    }

    #[gpui::test]
    fn review_hides_merged_members_and_refuses_a_regrouped_row(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_review(cx);
        let before = fixtures::people_count(&lib);
        let picker = start(&window, cx, 0);
        // Voice 3 merged into speaker 1 elsewhere; the index still lists
        // speaker 3 and the view has not reloaded.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.speaker_groups
                .push(broscribe_core::schema::SpeakerGroup::new(
                    sid(1),
                    [sid(3)],
                    broscribe_core::schema::GroupOrigin::User,
                ));
            tx.save_meeting(&m)
        })
        .unwrap();
        picker.update(cx, |p, cx| p.pick(0, cx));
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(named(&lib, &s, 3), (Assignment::None, None));
        assert_eq!(fixtures::people_count(&lib), before);
        let m = lib.load_meeting(&s.meeting).unwrap();
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.message().unwrap().contains("regrouped"),
                    "{:?}",
                    view.message
                );
                // Reloaded after the refusal: the member has no row, and the
                // rows carry the meeting's speakers as read now.
                let speakers: Vec<SpeakerId> = view
                    .rows()
                    .iter()
                    .map(|r| r.entry.item.speaker_id)
                    .collect();
                assert_eq!(speakers, [sid(1), sid(2)]);
                assert_eq!(view.rows()[0].fence.as_deref(), Some(&SpeakerFence::of(&m)));
            })
            .unwrap();
        assert!(
            load_review(&lib)
                .unwrap()
                .rows
                .iter()
                .all(|r| r.entry.item.speaker_id != sid(3))
        );
    }

    #[gpui::test]
    fn review_reload_closes_picker_when_speaker_number_is_reused(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_review(cx);
        let picker = start(&window, cx, 0);
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&s.meeting)?;
            meeting.speaker_namespace = "replacement-analysis".into();
            tx.save_meeting(&meeting)
        })
        .unwrap();
        window.update(cx, |view, _, cx| view.reload(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.rows.iter().any(|r| r.entry.item.speaker_id == sid(1)));
                assert!(view.picker().is_none());
            })
            .unwrap();
        picker.update(cx, |p, cx| p.pick(0, cx));
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
    }

    /// The retained queue reads no meetings while another route shows: a
    /// change (watcher or window activation) only marks it stale, and
    /// showing the queue again reloads once, keeping the selected speaker.
    #[gpui::test]
    fn a_hidden_queue_reloads_once_when_shown_again(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_review(cx);
        let loaded = window
            .update(cx, |view, _, cx| {
                assert_eq!(keys(view), [sid(1), sid(2), sid(3)]);
                view.select(1, cx);
                view.generation
            })
            .unwrap();
        app.update(cx, |st, cx| st.navigate(Route::Meetings, cx));
        // Voice 1 merged into speaker 2 elsewhere: its row goes on reload.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.speaker_groups
                .push(broscribe_core::schema::SpeakerGroup::new(
                    sid(2),
                    [sid(1)],
                    broscribe_core::schema::GroupOrigin::User,
                ));
            tx.save_meeting(&m)
        })
        .unwrap();
        app.update(cx, |st, cx| {
            st.library_changed(
                &crate::watch::Changes {
                    index: true,
                    people: true,
                    ..Default::default()
                },
                cx,
            );
            st.refresh_all(cx);
        });
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.generation, loaded, "no read while hidden");
                assert_eq!(keys(view), [sid(1), sid(2), sid(3)]);
            })
            .unwrap();
        app.update(cx, |st, cx| st.open_review(cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.generation, loaded + 1, "one reload on return");
                let mut shown = keys(view);
                shown.sort();
                assert_eq!(shown, [sid(2), sid(3)]);
                assert_eq!(view.rows()[view.selected()].entry.item.speaker_id, sid(2));
            })
            .unwrap();
    }

    #[gpui::test]
    fn review_picker_lists_the_rows_closest_voices(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_review(cx);
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            fixtures::set_voice(&mut m, 1, &fixtures::voice(1.0));
            tx.save_meeting(&m)
        })
        .unwrap();
        fixtures::enroll(&lib, &s.ana, &fixtures::voice(1.0));
        fixtures::enroll(&lib, &s.jose, &fixtures::voice(0.6));
        app.update(cx, |st, cx| {
            st.library_changed(
                &crate::watch::Changes {
                    index: true,
                    people: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        let row = window
            .update(cx, |view, _, _| {
                view.rows()
                    .iter()
                    .position(|r| r.entry.item.speaker_id == sid(1))
                    .unwrap()
            })
            .unwrap();
        let picker = start(&window, cx, row);
        let closest: Vec<PersonId> = picker.read_with(cx, |p, _| {
            p.closest_voices().map(|c| c.id.clone()).collect()
        });
        assert_eq!(closest, [s.ana.clone(), s.jose.clone()]);
    }

    /// The recheck's lines as assistive technology gets them: the view's
    /// own recheck through the nodes its render shows, each identified,
    /// with a unique ID, as (role, label).
    fn spoken_recheck(
        window: &WindowHandle<ReviewView>,
        cx: &mut TestAppContext,
    ) -> Vec<(Role, String)> {
        window
            .update(cx, |view, _, cx| {
                let ShownRecheck {
                    outcome,
                    lines,
                    failure,
                    ..
                } = view.recheck(cx).unwrap();
                let nodes: Vec<(String, Role, String)> =
                    learning::recheck_nodes("review-recheck", outcome, lines, failure, cx)
                        .iter()
                        .map(|node| {
                            crate::ui::a11y_name(node).expect("every recheck line is identified")
                        })
                        .collect();
                let ids: std::collections::BTreeSet<&str> =
                    nodes.iter().map(|(id, ..)| id.as_str()).collect();
                assert_eq!(ids.len(), nodes.len(), "IDs are unique: {nodes:?}");
                nodes
                    .into_iter()
                    .map(|(_, role, label)| (role, label))
                    .collect()
            })
            .unwrap()
    }

    /// The Review queue naming route end to end: the name saves at once and
    /// the message says only that; core stores the recheck job (no names in
    /// it, none in the worker's argv); the queue worker's committed writes
    /// and progress reload the rows and show this meeting's result first,
    /// then the other meeting's, with links; a weaker match stays a pending
    /// suggestion; leaving and returning, and a fresh read as after an
    /// agent reconnect, keep the committed counts. A newer read that fails
    /// (a linked meeting became unreadable) is shown, and reaches assistive
    /// technology as an alert, under the last known lines, which stay.
    #[gpui::test]
    fn naming_in_review_rechecks_other_speakers_and_keeps_committed_counts(
        cx: &mut TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::ffi::OsString;
        use std::rc::Rc;

        use broscribe_core::config::Config;
        use broscribe_core::learning::REIDENTIFY_KIND;
        use broscribe_core::queue::Queue;
        use broscribe_core::schema::{ProcessingStatus, Source, Speaker};
        use broscribe_platform::fakes::FakePaths;
        use broscribe_platform::resolve_paths;

        use crate::views::person_picker::fixtures::{set_voice, voice, voice_model};

        let dir = tempfile::tempdir().unwrap();
        // The app's local worker, started on the test thread: its argv is
        // recorded, and its exit is reported through the same channel.
        let launches: Rc<RefCell<Vec<Vec<OsString>>>> = Rc::default();
        let mut config = Config::default();
        let naming =
            broscribe_core::config::SpeakerNaming::custom(Some(90.0), Some(80.0), Some(10.0))
                .unwrap();
        config.set_speaker_naming(&voice_model(), naming).unwrap();
        // The worker reads the active model and thresholds from the data
        // folder's config, as the agent does, never from the app's copy.
        config.save(&dir.path().join("data")).unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let s = fixtures::seed(&library);
        // Speakers 1 and 3 of the seeded meeting share a voice; an older
        // meeting has that voice (S1) and a weaker match (S2).
        let mut a = library.load_meeting(&s.meeting).unwrap();
        set_voice(&mut a, 1, &voice(1.0));
        set_voice(&mut a, 3, &voice(1.0));
        let mut b = Meeting::new(
            MeetingId::random(),
            Source::Import,
            DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z").unwrap(),
        );
        b.title = Some("Synthetic review".into());
        b.duration_s = 60.0;
        b.processing.status = ProcessingStatus::Done;
        for n in 1..=2 {
            let mut speaker = Speaker::new(sid(n), "t0");
            speaker.talk_s = 20.0;
            b.speakers.push(speaker);
            b.segments.push(seg(
                n,
                n,
                f64::from(n) * 5.0,
                f64::from(n) * 5.0 + 3.0,
                "words",
            ));
        }
        set_voice(&mut b, 1, &voice(1.0));
        set_voice(&mut b, 2, &voice(0.85));
        library
            .write(|tx| {
                tx.save_meeting(&a)?;
                tx.create_meeting_dir(&b)?;
                tx.save_meeting(&b)?;
                broscribe_core::index::Index::rebuild(tx).map(|_| ())
            })
            .unwrap();
        let app = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config.clone(),
                    library,
                    dir.path().join("broscribe"),
                ),
                cx,
            )
        });
        let lib = app.read_with(cx, |state, _| state.library().clone());
        app.update(cx, |st, _| {
            let launches = launches.clone();
            st.worker_mut().set_launcher(move |_, args, _| {
                launches.borrow_mut().push(args.to_vec());
                Ok(())
            });
        });
        cx.update(gpui::init);
        app.update(cx, |st, cx| st.open_review(cx));
        let window = cx.add_window({
            let app = app.clone();
            |window, cx| ReviewView::new(app, window, cx)
        });
        cx.run_until_parked();
        let waiting = |window: &WindowHandle<ReviewView>, cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, _| {
                    view.rows()
                        .iter()
                        .map(|r| (r.entry.item.meeting_id.clone(), r.entry.item.speaker_id))
                        .collect::<Vec<_>>()
                })
                .unwrap()
        };
        // The three close voices now share a row. Keep just the first
        // occurrence in this decision so the other two exercise recheck.
        assert!(waiting(&window, cx).contains(&(s.meeting.clone(), sid(1))));
        assert!(!waiting(&window, cx).contains(&(s.meeting.clone(), sid(3))));
        assert!(!waiting(&window, cx).contains(&(b.id.clone(), sid(1))));
        let picker = start(&window, cx, 0);
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |p, cx| {
                    p.set_query("ana@example", window, cx);
                    let ix = p.candidates().position(|c| c.id == s.ana).unwrap();
                    p.pick(ix, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                view.select_identification(&(s.meeting.clone(), sid(1)));
                view.save_identification(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            named(&lib, &s, 1),
            (Assignment::Confirmed, Some(s.ana.clone()))
        );
        // Nobody else is named by the naming itself; the message says so.
        assert_eq!(named(&lib, &s, 3), (Assignment::None, None));
        window
            .update(cx, |view, _, cx| {
                let message = view.message().unwrap();
                assert!(
                    message.contains("Linked Ana Silva in 1 meeting"),
                    "{message}"
                );
                assert!(message.contains("Checking other speakers"), "{message}");
                let ShownRecheck {
                    outcome,
                    lines,
                    links,
                    failure,
                } = view.recheck(cx).unwrap();
                // Still checking: nothing ended yet.
                assert_eq!(outcome, None);
                assert_eq!(lines[0], "Checking other speakers, this meeting first…");
                assert!(links.is_empty());
                assert_eq!(failure, None);
            })
            .unwrap();
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            cx.update(|cx| {
                i18n::apply_locale(locale, cx);
            });
            cx.update_window(window.into(), |_, window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let expected = focus::Outcome::Linked {
                    person: PersonLabel::Name("Ana Silva".into()),
                    meetings: 1,
                    skipped: 0,
                }
                .text_in(locale);
                assert!(
                    tree.nodes.iter().any(|node| node.name == expected),
                    "receipt in {}",
                    locale.tag()
                );
            })
            .unwrap();
        }
        let request = app.read_with(cx, |st, _| st.recheck_request().cloned().unwrap());
        let queue = Queue::open(lib.root()).unwrap();
        let job = queue.get(&request.job_id).unwrap();
        assert_eq!(job.kind, REIDENTIFY_KIND);
        let stored = job.input.to_string();
        assert!(
            !stored.contains("Ana") && !stored.contains("line 1"),
            "{stored}"
        );
        // The kick started the app's worker child: flags and the library only.
        let argv: Vec<String> = launches
            .borrow()
            .iter()
            .map(|args| {
                args.iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert_eq!(argv.len(), 1, "{argv:?}");
        assert!(argv[0].ends_with("queue work --json-progress"), "{argv:?}");
        assert!(
            !argv[0].contains("Ana") && !argv[0].contains("line"),
            "{argv:?}"
        );
        // That child exits; the agent's worker takes the job here.
        let worker = app.update(cx, |st, _| st.worker_mut().sender());
        worker.send(crate::jobs::WorkerMsg::Finished);
        cx.run_until_parked();

        // The queue worker (the agent's, here in-process) runs the recheck;
        // its final event reaches the app as the agent forwards it.
        let decoders = broscribe_platform::DecoderChain::new(Vec::new());
        let probe = broscribe_platform::fakes::FakeProcessProbe::new(std::process::id());
        let execution = broscribe_models::ExecutionContext::new(
            std::sync::Arc::new(broscribe_platform::fakes::FakeProcessTreeControl::default()),
            std::sync::Arc::new(broscribe_platform::fakes::FakeTrustStore::default()),
        );
        let env = broscribe_pipeline::Env {
            lib: &lib,
            config: &config,
            decoders: &decoders,
            probe: &probe,
            progress: None,
            execution: &execution,
        };
        let options = broscribe_pipeline::worker::WorkerOptions::new(
            dir.path().join("cache"),
            std::sync::Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
            dir.path().join("data"),
            std::sync::Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            std::sync::Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
        );
        let mut last_message = None;
        for _ in 0..5 {
            broscribe_pipeline::worker::work_job(
                &env,
                &broscribe_models::fakes::FakeModelProvider::default(),
                &options,
                &request.job_id,
                &mut |e: &broscribe_pipeline::worker::WorkerEvent| {
                    if e.message.is_some() {
                        last_message.clone_from(&e.message);
                    }
                },
            )
            .unwrap();
            if queue.get(&request.job_id).unwrap().state == JobState::Done {
                break;
            }
        }
        assert_eq!(queue.get(&request.job_id).unwrap().state, JobState::Done);
        let message = last_message.unwrap();
        assert!(!message.contains("Ana"), "{message}");
        app.update(cx, |st, cx| {
            st.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: request.job_id.to_string(),
                    kind: REIDENTIFY_KIND.into(),
                    meeting_id: None,
                    phase: "done".into(),
                    fraction: Some(1.0),
                    failure_attempt: None,
                    message: Some(message),
                    retention_stop: None,
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 3), (Assignment::Auto, Some(s.ana.clone())));
        let rows = waiting(&window, cx);
        // Trusted automatic names leave the queue; the weaker match waits.
        assert!(!rows.contains(&(s.meeting.clone(), sid(3))), "{rows:?}");
        assert!(!rows.contains(&(b.id.clone(), sid(1))), "{rows:?}");
        assert!(rows.contains(&(b.id.clone(), sid(2))), "{rows:?}");
        let b_saved = lib.load_meeting(&b.id).unwrap();
        assert_eq!(
            b_saved.speaker(sid(2)).unwrap().assignment,
            Assignment::Suggested
        );
        let shown = |window: &WindowHandle<ReviewView>, cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, cx| view.recheck(cx).unwrap())
                .unwrap()
        };
        let ShownRecheck {
            outcome,
            lines,
            links,
            failure,
        } = shown(&window, cx);
        assert_eq!(outcome, Some(Key::PeopleRecheckFinished));
        assert_eq!(failure, None);
        assert!(
            lines[0].starts_with("Synthetic sync: 1 named automatically"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1], "Other meetings: 1 named automatically, 1 suggestion.",
            "{lines:?}"
        );
        assert_eq!(links.len(), 2, "{links:?}");
        assert_eq!(links[0].0, s.meeting);
        assert_eq!(links[1].0, b.id);
        for line in lines.iter().chain(links.iter().map(|(_, l)| l)) {
            assert!(!line.contains("Ana"), "{line}");
        }

        // Leaving and coming back keeps the result.
        app.update(cx, |st, cx| st.navigate(Route::people(), cx));
        cx.run_until_parked();
        app.update(cx, |st, cx| st.open_review(cx));
        cx.run_until_parked();
        assert_eq!(shown(&window, cx).lines, lines);
        // A fresh view and read, as after an agent reconnect: the committed
        // counts come from the job (meetings named in first).
        let fresh = cx.add_window({
            let app = app.clone();
            |window, cx| ReviewView::new(app, window, cx)
        });
        app.update(cx, |st, cx| st.refresh_recheck(cx));
        cx.run_until_parked();
        let again = shown(&fresh, cx).lines;
        // Assistive technology hears every line, not only the section's
        // name: how the recheck ended as a Status, then each line as a label.
        let finished = (
            Role::Status,
            i18n::t_in(Locale::EnUs, Key::PeopleRecheckFinished).to_owned(),
        );
        assert_eq!(
            spoken_recheck(&fresh, cx),
            std::iter::once(finished.clone())
                .chain(again.iter().map(|line| (Role::Label, line.clone())))
                .collect::<Vec<_>>()
        );
        assert!(
            again[0].starts_with("Meetings named in: 1 named automatically"),
            "{again:?}"
        );
        assert_eq!(again[1], lines[1]);

        // A newer read fails (a linked meeting became unreadable): the error
        // shows under the last known result, which stays as it was, and
        // assistive technology hears both: the kept lines, then the failure
        // as an alert.
        let path = lib
            .meeting_dir(&b.id)
            .unwrap()
            .join(broscribe_core::paths::MEETING_JSON);
        std::fs::write(&path, b"{ not json").unwrap();
        app.update(cx, |st, cx| st.refresh_recheck(cx));
        cx.run_until_parked();
        let failed = shown(&fresh, cx);
        assert_eq!(failed.lines, again);
        let failure = failed.failure.expect("the failed read is shown");
        assert!(
            failure.starts_with("Couldn't update the speaker recheck. "),
            "{failure}"
        );
        assert!(
            failure.ends_with("The lines above are its last known state."),
            "{failure}"
        );
        let spoken = spoken_recheck(&fresh, cx);
        assert_eq!(
            spoken,
            std::iter::once(finished)
                .chain(again.iter().map(|line| (Role::Label, line.clone())))
                .chain([(Role::Alert, failure)])
                .collect::<Vec<_>>()
        );
    }
}
