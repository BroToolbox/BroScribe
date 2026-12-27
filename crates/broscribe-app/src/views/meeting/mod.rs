//! The meeting view (design §4, plan §4.2; §8 items 4, 12, 14, 15, 18):
//! header (title with Rename, date, duration, participant chips, editable
//! tags, Export… and Delete meeting), a
//! Transcript tab (`[hh:mm:ss] Name: text`; clicking a line plays from there;
//! the current line is highlighted while audio plays; each line's "Name…"
//! opens the shared [`PersonPicker`] for every line of its speaker or only
//! that line, an attribution overlay that never changes speakers), a
//! Speakers tab (voice samples through the shared [`SampleControls`](super::speaker_review::SampleControls), accept
//! / reject a suggestion, name or rename through the picker, "Can't tell"
//! to dismiss a speaker from review with Undo / Restore, and the result of
//! the speaker recheck a naming here started), an Overview with the
//! [`GeneratePanel`], summary, decisions and actions, and a Templates tab
//! ([`TemplatesTab`]). The header holds a playback bar and opens the Export
//! dialog ([`ExportForm`]). Rename
//! runs `title <id> --stdin` and Delete meeting the shared
//! [`DeleteMeetingPrompt`] (`delete <id> --dry-run`, then `--yes`), both as
//! CLI children. A
//! picker's choice names what it was opened for; leaving the tab or the
//! meeting, or its target disappearing, cancels it.
//!
//! Execution paths (plan §8 item 14):
//! - reads and library writes (`ops::tag`, `ops::name_speaker` with the
//!   centroid fallback, `ops::reject_suggestion`, marking a vanished
//!   recording `missing`, enqueueing jobs) run on GPUI's background
//!   executor and deliver their result through a foreground task;
//! - naming queues a `confirm-samples` job, core requests the speaker
//!   recheck (`reidentify`) in the same write, and playback of formats the
//!   player cannot open queues a `playback-cache` job; all run in the queue
//!   worker (the agent's, or the `queue work` CLI child: no native model in
//!   the GUI process, item 18);
//! - the player lives on the main thread in [`AppState`]; a 4 Hz tick runs
//!   only while this view's audio plays.
//!
//! Mounting: create the view with [`MeetingView::new`] inside a window
//! (`cx.new(|cx| MeetingView::new(state, meeting_id, window, cx))`) and render
//! the entity as the main area's content; dropping the entity stops playback
//! it started.

mod about;
mod document;
pub(crate) use document::{NotesDraft, confirm_pending_notes, notes_exit_blocked, pending_notes};
pub(crate) use saved_transcript::LineDraft;
mod follow_up;
mod header;
mod history;
mod overview;
pub(crate) mod recording_actions;
use recording_actions::RecordingResult;
mod render;
mod saved_transcript;
pub(crate) mod speakers;
mod templates;
mod translation;

pub(crate) use header::RemoveMeetingTag;

gpui::actions!(meeting_tabs, [NextMeetingTab, PreviousMeetingTab]);
pub(crate) use saved_transcript::{
    BookmarkTranscriptLine, EditTranscriptLine, NameTranscriptLine, PlayTranscriptLine,
    SplitTranscriptLine,
};

pub(crate) fn render(view: Option<&Entity<MeetingView>>) -> gpui::AnyElement {
    div()
        .id("meeting-detail-pane")
        .size_full()
        .debug_selector(|| "main-detail-pane".into())
        .children(view.cloned())
        .into_any_element()
}

use crate::i18n::{self, Key, Locale};
use crate::ui::format::{voice_label_in, voice_score_number_in};
use crate::ui::kit::DialogBody as _;
use crate::ui::kit::{self, OpensContextMenu as _, OpensMenu as _, StatusKind, button};
use broscribe_platform::SystemSettingsOpener as _;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::ui::kit::Button;
use crate::ui::kit::Input;
use broscribe_core::config::{Config, Thresholds};
use broscribe_core::identity;
use broscribe_core::index::Index;
use broscribe_core::learning::LearningRequest;
use broscribe_core::live_identity::{LiveOutcome, LiveReviewItem, live_review_items};
use broscribe_core::ops::{self, SampleClip, SegmentFingerprint, SpeakerFence, SpeakerState};
#[cfg(test)]
use broscribe_core::queue::CONFIRM_KIND;
#[cfg(test)]
use broscribe_core::queue::PLAYBACK_KIND;
use broscribe_core::queue::{JobId, JobState, Queue};
use broscribe_core::render::{
    NameStyle, PeopleLookup, is_line_label, is_unnamed_microphone, map_placeholders,
};
use broscribe_core::schema::{
    ActionStatus, Assignment, Enrichment, GroupOrigin, Meeting, ProcessingStatus, RecordingState,
    ReviewNote, ReviewSource,
};
#[cfg(test)]
use broscribe_core::transcript::line_fingerprints;
use broscribe_core::transcript::{self, TranscriptFilter, TranscriptLine, merge_lines};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, SpeakerId};
use broscribe_platform::PlayerState;
use broscribe_platform::player::{
    PLAYBACK_CACHE_CHANGED, PLAYBACK_CANCELLED, PLAYBACK_NEEDS_CACHE, PLAYBACK_SUPERSEDED,
    PlaybackPreparation, PreparedPlayback, playback_cache_changed,
};
use broscribe_platform_native::NativePlatform;
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::component::slider::{Slider, SliderEvent, SliderState};
use gpui::component::tooltip::Tooltip;
use gpui::component::{ActiveTheme as _, Sizable as _, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, ElementId, Entity,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ListState,
    ParentElement as _, Render, Role, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px, rems,
};
use serde_json::json;

use crate::generation::GenerationTarget;
use crate::jobs::{ChildKind, CliError, core_user_text_in, failure_text, meeting_user_text_in};
use crate::state::{AppState, Route};
use crate::ui::format::spoken_position_in;
#[cfg(test)]
use crate::ui::format::{local_date_time_in, spoken_date_time_in};
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};
use crate::ui::{Spoken as _, format_clock, text_line};
use crate::views::delete_meeting::{DeleteEvent, DeleteMeetingPrompt};
use crate::views::export::{ExportEvent, ExportForm};
use crate::views::generate::{GenerateEvent, GeneratePanel, enrich_job_id};
use crate::views::people::{Clip, ClipSource, SamplePlayback};
use crate::views::person_picker::{PersonChoice, PersonPicker, PersonPickerEvent, VoiceTarget};
#[cfg(test)]
use crate::views::speaker_review::set_review_dismissed;
use crate::views::speaker_review::{
    ReviewDismissal, SampleCursor, apply_review_dismissal, clip_of,
};
use templates::TemplatesTab;

/// Playback position updates while audio plays (4 Hz).
pub const PLAYBACK_TICK: Duration = Duration::from_millis(250);
/// A slider change not followed by a release (keyboard steps) seeks after this.
const SCRUB_SETTLE: Duration = Duration::from_millis(400);

// ---- pure helpers (tested) ----

#[cfg(test)]
use broscribe_core::ops::playback_cache_key;
pub use broscribe_core::ops::playback_cache_path;

/// The meeting's transcript lines as every front end shows them (the one
/// projection, [`broscribe_core::transcript`]).
fn shown_lines(meeting: &Meeting, people: &PeopleLookup) -> Vec<TranscriptLine> {
    let mut lines = merge_lines(&transcript::transcript(
        meeting,
        people,
        &TranscriptFilter::default(),
    ));
    transcript::annotate_emptied_edits(meeting, &mut lines);
    lines
}

/// `transcript attribute <meeting> --fingerprints-stdin [--clear]` (the
/// runner adds `--library <lib> --json`); the fingerprints and the person go
/// on stdin ([`attribute_stdin`]), so a typed name never reaches argv.
pub fn attribute_args(meeting_id: &MeetingId, clear: bool) -> Vec<OsString> {
    let mut args = super::settings::args([
        "transcript",
        "attribute",
        meeting_id.as_str(),
        "--fingerprints-stdin",
    ]);
    if clear {
        args.push("--clear".into());
    }
    args
}

/// `{"fingerprints":[{"track","start","end","text_sha256"}],"person":"<ref>",
/// "fence":{"speaker_namespace","grouping_revision"}}`; no `person` key when
/// clearing. The fence is the speakers the line was read with: the CLI
/// refuses the line once they were reanalysed or regrouped.
pub fn attribute_stdin(
    fingerprints: &[SegmentFingerprint],
    person_ref: Option<&str>,
    fence: &SpeakerFence,
) -> Vec<u8> {
    attribute_input(fingerprints, person_ref, fence, false)
}

fn attribute_input(
    fingerprints: &[SegmentFingerprint],
    person_ref: Option<&str>,
    fence: &SpeakerFence,
    history: bool,
) -> Vec<u8> {
    let mut input = json!({ "fingerprints": fingerprints, "fence": fence });
    if history {
        input["history"] = true.into();
    }
    if let Some(person) = person_ref {
        input["person"] = person.into();
    }
    serde_json::to_vec(&input).expect("fingerprints serialize")
}

/// Sets (or, with `None`, removes) the person of the segments `fingerprints`
/// name — one transcript line — through `broscribe transcript attribute`,
/// which also refreshes the search vectors of the changed windows; returns
/// the person's display name. The CLI refuses (`library_busy`) while the
/// meeting is processed or enriched, (`invalid_input`) when the transcript
/// changed meanwhile, and (`speakers_regrouped` / `speakers_reanalysed`)
/// when the speakers changed since `fence`. Blocks: background executor
/// only.
pub fn attribute_line(
    lib: &Library,
    cli: &crate::jobs::CliRunner,
    meeting_id: &MeetingId,
    fingerprints: &[SegmentFingerprint],
    person_ref: Option<&str>,
    fence: &SpeakerFence,
) -> std::result::Result<Option<PersonLabel>, CliError> {
    run_attribution(
        lib,
        cli,
        meeting_id,
        person_ref.is_none(),
        attribute_stdin(fingerprints, person_ref, fence),
    )
    .map(|(name, _)| name)
}

fn run_attribution(
    lib: &Library,
    cli: &crate::jobs::CliRunner,
    meeting_id: &MeetingId,
    clear: bool,
    input: Vec<u8>,
) -> std::result::Result<(Option<PersonLabel>, serde_json::Value), CliError> {
    let mut out = cli.run_blocking_stdin(
        &attribute_args(meeting_id, clear),
        crate::jobs::ChildKind::Command,
        input,
    )?;
    let history = out
        .get_mut("history")
        .map(serde_json::Value::take)
        .unwrap_or_default();
    let Some(person) = out["person_id"].as_str() else {
        return Ok((None, history));
    };
    let person = PersonId::parse(person).map_err(|_| {
        CliError::new(
            "bad_output",
            "the CLI answered with a person id that couldn't be read",
        )
    })?;
    let people = lib
        .people_lookup_for_ids([&person])
        .map_err(|e| CliError::from_core(&e))?;
    Ok((Some(PersonLabel::receipt(&people, &person)), history))
}

/// Keep a specific line-naming refusal beside the original line.
fn attribution_refusal(cause: MeetingCause) -> Notice {
    let MeetingCause::Command(error) = &cause else {
        return Notice::FailedWithCause(Some(Key::MeetingFailureNameLine), cause);
    };
    match error.code.as_str() {
        "library_busy" => Notice::Failure(Key::MeetingFailureAttributionBusy),
        "speakers_regrouped" => Notice::Failure(Key::MeetingFailureRegrouped),
        "speakers_reanalysed" => Notice::Failure(Key::MeetingFailureReanalyzed),
        "invalid_input" if !error.user_text().is_empty() => Notice::FailedWithCause(None, cause),
        _ => Notice::FailedWithCause(Some(Key::MeetingFailureNameLine), cause),
    }
}

/// Index of the line playing at `position_s`: the last one starting at or
/// before it.
pub fn line_at(lines: &[TranscriptLine], position_s: f64) -> Option<usize> {
    lines
        .partition_point(|l| l.start <= position_s)
        .checked_sub(1)
}

#[derive(Clone, Debug)]
pub struct ParticipantChip {
    name: String,
    person: Option<PersonId>,
}

/// Named people first (in speaker order), then roster participants not already shown.
pub fn participant_chips(meeting: &Meeting, people: &PeopleLookup) -> Vec<ParticipantChip> {
    let mut ids = std::collections::HashSet::new();
    let mut chips = Vec::new();
    for speaker in ops::effective_speakers(meeting) {
        if let Some(person) = speaker.named_person()
            && ids.insert(person)
        {
            chips.push(ParticipantChip {
                name: person_name(people, person),
                person: Some(person.clone()),
            });
        }
    }
    for participant in &meeting.participants {
        let person = participant.person_id.as_ref();
        if person.is_some_and(|id| !ids.insert(id)) {
            continue;
        }
        let name = participant
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| person.map(|id| person_name(people, id)))
            .or_else(|| participant.email.clone());
        if let Some(name) = name
            && (person.is_some() || !chips.iter().any(|chip| chip.name == name))
        {
            chips.push(ParticipantChip {
                name,
                person: person.cloned(),
            });
        }
    }
    chips
}

fn person_name_in<'a>(locale: Locale, people: &'a PeopleLookup, id: &PersonId) -> Option<&'a str> {
    let person = people.get(id)?;
    if person.is_self && person.name.trim().is_empty() {
        Some(i18n::t_in(locale, Key::PeopleListMe))
    } else {
        people.display_name(id)
    }
}

/// A saved name can literally be "Me". Only the unnamed self profile uses a translated label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersonLabel {
    Name(String),
    Me,
}

impl PersonLabel {
    fn from_lookup(people: &PeopleLookup, id: &PersonId) -> Option<Self> {
        let person = people.get(id)?;
        if person.name.trim().is_empty() {
            person.is_self.then_some(Self::Me)
        } else {
            Some(Self::Name(person.name.clone()))
        }
    }

    fn receipt(people: &PeopleLookup, id: &PersonId) -> Self {
        Self::from_lookup(people, id).unwrap_or_else(|| Self::Name(id.to_string()))
    }

    pub(crate) fn text_in(&self, locale: Locale) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Me => i18n::t_in(locale, Key::PeopleListMe),
        }
    }
}

fn person_name(people: &PeopleLookup, id: &PersonId) -> String {
    people.display_name(id).unwrap_or(id.as_str()).to_owned()
}

/// A person a speaker was auto-named or suggested as; accepting confirms it.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub person_id: PersonId,
    name: PersonLabel,
    pub score: Option<f32>,
}

impl Proposal {
    fn name_in(&self, locale: Locale) -> &str {
        self.name.text_in(locale)
    }
}

/// A merged group shown as one Speakers-tab row.
#[derive(Clone, Debug, PartialEq)]
pub struct MergedRow {
    /// `G2`, what Unmerge names.
    pub group_id: String,
    pub members: Vec<SpeakerId>,
    pub origin: GroupOrigin,
}

/// One row of the Speakers tab: a shown speaker (a merged group is one row,
/// its kept speaker's).
#[derive(Clone, Debug, PartialEq)]
pub struct SpeakerRow {
    pub id: SpeakerId,
    /// A real name must remain verbatim, even if it looks like a voice number.
    name: Option<PersonLabel>,
    pub assignment: Assignment,
    /// Confirmed person ID, when `assignment == Assignment::Confirmed`.
    pub confirmed_person: Option<PersonId>,
    /// The group's total for a merged group.
    pub talk_s: f64,
    pub proposal: Option<Proposal>,
    live_lines: Option<usize>,
    pub merged: Option<MergedRow>,
    /// Dismissed from review with "Can't tell" (`ops::review_dismissed`).
    pub review_dismissed: bool,
    /// Voice samples (`ops::sample_clips`), in rank order.
    pub samples: Vec<SampleClip>,
    /// First transcript segment of this shown speaker or one of its members.
    pub transcript_segment: Option<u32>,
}

impl SpeakerRow {
    fn label_in(&self, locale: Locale) -> String {
        self.name.as_ref().map_or_else(
            || voice_label_in(locale, self.id),
            |name| name.text_in(locale).to_owned(),
        )
    }
}

#[cfg(test)]
pub(super) fn live_name_source(lines: usize) -> String {
    i18n::plural_in(Locale::EnUs, i18n::PluralKey::ReviewNamedLive, lines as u64)
}

fn speaker_label_in(
    locale: Locale,
    meeting: &Meeting,
    id: SpeakerId,
    people: &PeopleLookup,
) -> String {
    let id = ops::effective_speaker(meeting, id);
    meeting
        .speaker(id)
        .and_then(|speaker| speaker.named_person())
        .and_then(|person| person_name_in(locale, people, person))
        .map_or_else(|| voice_label_in(locale, id), str::to_owned)
}

/// The names the conflict message and its card show, two people who share
/// a display name told apart ([`ops::identity_conflict_labels`]).
fn identity_conflict_names(
    locale: Locale,
    conflict: &ops::IdentityConflict,
    people: &PeopleLookup,
) -> BTreeMap<PersonId, String> {
    let labels = ops::conflict_names(conflict.people(), people);
    labels
        .keys()
        .map(|id| {
            let name = crate::views::review::conflict_name_in(locale, id, &labels);
            (id.clone(), name)
        })
        .collect()
}

/// The conflict shown for `speaker`: none for a grouped member or a voice
/// dismissed with "Can't tell" ([`ops::visible_identity_conflict`]).
fn visible_conflict(meeting: &Meeting, speaker: SpeakerId) -> Option<&ops::IdentityConflict> {
    ops::visible_identity_conflict(meeting, meeting.speaker(speaker)?)
}

fn voice_review_rows(
    data: &MeetingData,
) -> impl Iterator<Item = (&SpeakerRow, &ops::IdentityConflict)> {
    data.speakers
        .iter()
        .filter_map(|row| Some((row, visible_conflict(&data.meeting, row.id)?)))
}

pub fn speaker_rows(meeting: &Meeting, people: &PeopleLookup) -> Vec<SpeakerRow> {
    let clips = ops::MeetingSampleClips::new(meeting);
    let mut rows: Vec<SpeakerRow> = ops::effective_speakers(meeting)
        .map(|s| {
            let state = SpeakerState::of(s);
            let proposal = match state.assignment {
                Assignment::Auto | Assignment::Suggested => {
                    state.person_id.as_ref().map(|p| Proposal {
                        person_id: p.clone(),
                        name: PersonLabel::receipt(people, p),
                        score: state.score.filter(|_| s.live_suggestion_lines.is_none()),
                    })
                }
                Assignment::Confirmed | Assignment::None => None,
            };
            let merged = ops::group_of(meeting, s.id).map(|group| MergedRow {
                group_id: group.id.clone(),
                members: group.members.clone(),
                origin: group.origin,
            });
            SpeakerRow {
                id: s.id,
                name: s
                    .named_person()
                    .and_then(|person| PersonLabel::from_lookup(people, person)),
                assignment: state.assignment,
                confirmed_person: (state.assignment == Assignment::Confirmed)
                    .then(|| state.person_id.clone())
                    .flatten(),
                talk_s: ops::effective_talk_s(meeting, s.id),
                proposal,
                live_lines: s
                    .live_suggestion_lines
                    .or_else(|| s.live_promotion.as_ref().map(|p| p.line_count)),
                merged,
                review_dismissed: ops::review_dismissed(meeting, s.id),
                samples: clips.sample_clips(s.id),
                transcript_segment: clips.first_segment(s.id).map(|seg| seg.id),
            }
        })
        .collect();
    rows.sort_by(|left, right| right.talk_s.total_cmp(&left.talk_s));
    rows
}

/// A pair of shown speakers that
/// may be one voice ([`ops::duplicate_suggestions`]); a merge keeps `a`.
#[derive(Clone, Debug, PartialEq)]
pub struct DuplicateRow {
    pub a: SpeakerId,
    pub b: SpeakerId,
    pub score: f32,
}

impl DuplicateRow {
    fn text_in(&self, locale: Locale, first: &str, second: &str) -> String {
        i18n::fmt_in(
            locale,
            Key::MeetingVoiceDuplicate,
            &[
                ("first", first),
                ("second", second),
                ("score", &voice_score_number_in(locale, self.score)),
            ],
        )
    }
}

/// The Speakers tab's grouping choices, computed with the voice model and
/// thresholds of the profile ([`grouping_view`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupingView {
    pub duplicates: Vec<DuplicateRow>,
    /// "Merge into…" for each shown speaker: the shown speakers on the same
    /// track (never the paired microphone) it may be merged into, in
    /// meeting order.
    pub merge_targets: HashMap<SpeakerId, Vec<SpeakerId>>,
}

/// The shown speakers `speaker`'s row may be merged into: same track, never
/// the paired microphone track, and compatible under the merge rule
/// (no two people proven different, no person one of them rejected).
/// "Not the same person" does not hide a target: merging overrides it.
pub fn merge_targets(
    meeting: &Meeting,
    speaker: SpeakerId,
    model: &str,
    proven: &BTreeMap<SpeakerId, PersonId>,
) -> Vec<SpeakerId> {
    let Some(own) = meeting.speaker(speaker) else {
        return Vec::new();
    };
    if meeting.paired_mic_track() == Some(own.track.as_str()) {
        return Vec::new();
    }
    let unit = |id: SpeakerId| -> Vec<SpeakerId> {
        match ops::group_of(meeting, id) {
            Some(g) => g.speakers().collect(),
            None => vec![id],
        }
    };
    let mine = unit(ops::effective_speaker(meeting, speaker));
    ops::effective_speakers(meeting)
        .filter(|t| t.track == own.track && !mine.contains(&t.id))
        .filter(|t| {
            let inputs: Option<Vec<_>> = mine
                .iter()
                .copied()
                .chain(unit(t.id))
                .map(|id| {
                    let s = meeting.speaker(id)?;
                    identity::merge_input(s, model, proven).ok()
                })
                .collect();
            inputs.is_some_and(|inputs| identity::compatible(&inputs, &[]))
        })
        .map(|t| t.id)
        .collect()
}

/// Possible duplicates and merge targets of `meeting` (reads the caption
/// samples that prove identities: background executor).
pub fn grouping_view(
    lib: &Library,
    meeting: &Meeting,
    model: &str,
    thresholds: Option<&Thresholds>,
) -> Result<GroupingView> {
    let proven = ops::caption_proven(lib, meeting)?;
    let duplicates = ops::duplicate_suggestions(meeting, model, thresholds, &proven)?
        .into_iter()
        .map(|d| DuplicateRow {
            a: d.a,
            b: d.b,
            score: d.score,
        })
        .collect();
    let merge_targets = ops::effective_speakers(meeting)
        .map(|s| (s.id, merge_targets(meeting, s.id, model, &proven)))
        .collect();
    Ok(GroupingView {
        duplicates,
        merge_targets,
    })
}

/// A grouping decision made in the Speakers tab.
#[derive(Clone, Debug, PartialEq)]
pub enum GroupingChange {
    /// `speakers merge <meeting> <kept> <member>…`.
    Merge {
        kept: SpeakerId,
        members: Vec<SpeakerId>,
    },
    /// `speakers unmerge <meeting> <group>`.
    Unmerge { group: String },
    /// `speakers not-same <meeting> <a> <b>`.
    NotSame { a: SpeakerId, b: SpeakerId },
}

/// Use the saved group. The library may have kept a different voice.
#[derive(Clone, Debug, PartialEq)]
enum GroupingResult {
    Merged {
        kept: SpeakerId,
        members: Vec<SpeakerId>,
        swapped: bool,
    },
    Unmerged(Vec<SpeakerId>),
    Distinct([SpeakerId; 2]),
}

impl GroupingResult {
    fn text_in(&self, locale: Locale) -> String {
        let labels = |ids: &[SpeakerId]| {
            ids.iter()
                .map(|&id| voice_label_in(locale, id))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            Self::Merged {
                kept,
                members,
                swapped,
            } => {
                let kept = voice_label_in(locale, *kept);
                let mut text = i18n::fmt_in(
                    locale,
                    Key::MeetingVoiceMerged,
                    &[("members", &labels(members)), ("kept", &kept)],
                );
                if *swapped {
                    text.push(' ');
                    text.push_str(&i18n::fmt_in(
                        locale,
                        Key::MeetingVoiceKept,
                        &[("kept", &kept)],
                    ));
                }
                text
            }
            Self::Unmerged(ids) => i18n::fmt_in(
                locale,
                Key::MeetingVoiceUnmerged,
                &[("voices", &labels(ids))],
            ),
            Self::Distinct([a, b]) => {
                let voices = i18n::fmt_in(
                    locale,
                    Key::ReviewPair,
                    &[
                        ("first", &voice_label_in(locale, *a)),
                        ("second", &voice_label_in(locale, *b)),
                    ],
                );
                i18n::fmt_in(locale, Key::MeetingVoiceNotSame, &[("voices", &voices)])
            }
        }
    }
}

#[cfg(test)]
pub fn rename_failure(cause: &str) -> String {
    rename_failure_in(Locale::EnUs, cause)
}

fn rename_failure_in(locale: Locale, cause: &str) -> String {
    failure_text(
        i18n::t_in(locale, Key::MeetingFailureRename),
        cause,
        i18n::t_in(locale, Key::MeetingFailureTitleKept),
    )
}

#[cfg(test)]
pub fn playback_failure(cause: &str) -> String {
    playback_failure_in(Locale::EnUs, cause)
}

fn playback_failure_in(locale: Locale, cause: &str) -> String {
    failure_text(i18n::t_in(locale, Key::MeetingFailurePlay), cause, "")
}

/// The meeting's title as the view shows it.
pub(crate) fn shown_title_in(locale: Locale, title: Option<&str>) -> String {
    title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting))
        .to_owned()
}

/// Today shows a plain-text excerpt of the same summary as Overview.
pub(super) fn summary_line_in(
    locale: Locale,
    meeting: &Meeting,
    people: &PeopleLookup,
    enrichment: &Enrichment,
    line: &str,
) -> String {
    ResultNames {
        locale,
        meeting,
        people,
        line_people: &enrichment.line_people,
    }
    .text(line)
}

/// Resolve only references in generated prose. A stored name or sentence can
/// itself say "Me", "Unknown" or "Voice 1" and must stay exactly as written.
struct ResultNames<'a> {
    locale: Locale,
    meeting: &'a Meeting,
    people: &'a PeopleLookup,
    line_people: &'a BTreeMap<String, PersonId>,
}

impl ResultNames<'_> {
    fn person(&self, id: Option<&PersonId>) -> String {
        id.and_then(|id| person_name_in(self.locale, self.people, id))
            .unwrap_or_else(|| i18n::t_in(self.locale, Key::MeetingVoiceUnknown))
            .to_owned()
    }

    fn speaker(&self, id: SpeakerId) -> String {
        if !self.meeting.import_kind.is_meeting() {
            return String::new();
        }
        let id = ops::effective_speaker(self.meeting, id);
        if let Some(name) = self
            .meeting
            .speaker(id)
            .and_then(|speaker| speaker.named_person())
            .and_then(|id| person_name_in(self.locale, self.people, id))
        {
            name.to_owned()
        } else if is_unnamed_microphone(self.meeting, id) {
            i18n::fmt_in(
                self.locale,
                Key::MeetingVoiceMic,
                &[("voice", i18n::t_in(self.locale, Key::MeetingVoiceUnknown))],
            )
        } else {
            voice_label_in(self.locale, id)
        }
    }

    fn reference(&self, inner: &str) -> Option<String> {
        if let Ok(id) = SpeakerId::parse(inner) {
            Some(self.speaker(id))
        } else if is_line_label(inner) {
            Some(self.person(self.line_people.get(inner)))
        } else {
            Some(self.person(Some(&PersonId::parse(inner).ok()?)))
        }
    }

    fn text(&self, text: &str) -> String {
        map_placeholders(text, |inner| self.reference(inner))
    }

    fn who(&self, speaker: Option<SpeakerId>, name: Option<&str>) -> Option<String> {
        if let Some(id) = speaker {
            return Some(self.speaker(id));
        }
        let name = name.map(str::trim).filter(|n| !n.is_empty())?;
        Some(if is_line_label(name) {
            self.person(self.line_people.get(name))
        } else {
            self.text(name)
        })
    }
}

/// The Actions table's columns and fixed widths (`None`: takes the rest).
const ACTION_COLUMNS: [(Key, Option<f32>); 5] = [
    (Key::MeetingActionDone, Some(2.5)),
    (Key::ActionsShort, None),
    (Key::ActionsOwner, Some(9.)),
    (Key::MeetingActionDue, Some(7.)),
    (Key::MeetingActionSaidAt, Some(6.5)),
];

/// One row of the Actions table, as shown.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionRow {
    pub id: String,
    status_version: crate::views::actions::data::StatusVersion,
    pub stale: bool,
    pub dropped: bool,
    pub action: String,
    pub owner: String,
    pub due: Option<chrono::NaiveDate>,
    pub open: bool,
    pub at_s: f64,
    /// Done (the row offers Reopen; else Done).
    pub done: bool,
}

/// The enrichment's actions as table rows: names substituted through the
/// enrichment's line attribution; a status the latest summary no longer
/// produced is marked.
fn action_rows_in(locale: Locale, meeting: &Meeting, people: &PeopleLookup) -> Vec<ActionRow> {
    let Some(enrichment) = &meeting.enrichment else {
        return Vec::new();
    };
    let names = ResultNames {
        locale,
        meeting,
        people,
        line_people: &enrichment.line_people,
    };
    enrichment
        .actions
        .iter()
        .map(|action| ActionRow {
            id: action.id.clone(),
            status_version: action.into(),
            stale: action.stale,
            dropped: action.status == ActionStatus::Dropped,
            action: names.text(&action.text),
            owner: names
                .who(action.owner_speaker, action.owner_name.as_deref())
                .unwrap_or_default(),
            due: action.due,
            open: action.status == ActionStatus::Open,
            at_s: action.at_s,
            done: action.status == ActionStatus::Done,
        })
        .collect()
}

/// The line above a summary: visible text and accessible name. The model
/// is the one the provider reported; without a report it is the one
/// requested (marked so), or none at all (the provider's default). A run
/// with custom instructions says so; the accessible name reads them.
#[cfg(test)]
pub fn enrichment_credit(
    enrichment: &Enrichment,
    provider: &str,
    dates: (&str, &str),
) -> (String, String) {
    let (mut text, mut aria) = credit_text(
        Locale::EnUs,
        Key::ResultSummary,
        provider,
        enrichment.model.as_deref(),
        enrichment.requested_model.as_deref(),
        enrichment.model_reported,
        dates,
    );
    if let Some(instructions) = enrichment
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|i| !i.is_empty())
    {
        text.push_str(" · custom instructions");
        aria.push_str(&format!(" Custom instructions: {instructions}"));
    }
    (text, aria)
}

/// The AI credit and its accessible name,
/// for any generated content (summary or template result).
pub fn credit_text(
    locale: Locale,
    kind: Key,
    provider: &str,
    model: Option<&str>,
    requested: Option<&str>,
    model_reported: bool,
    (when, spoken): (&str, &str),
) -> (String, String) {
    let kind = i18n::t_in(locale, kind);
    match model {
        Some(model) if model_reported => {
            let asked = match requested {
                Some(req) if req != model => {
                    i18n::fmt_in(locale, Key::ResultDifferent, &[("requested", req)])
                }
                Some(_) => String::new(),
                None => i18n::t_in(locale, Key::ResultDefaultRequest).to_owned(),
            };
            (
                format!("{kind} · {provider} · {model} · {when}"),
                i18n::fmt_in(
                    locale,
                    Key::ResultReported,
                    &[
                        ("kind", kind),
                        ("provider", provider),
                        ("model", model),
                        ("date", spoken),
                        ("asked", &asked),
                    ],
                ),
            )
        }
        Some(model) => {
            let credit = |key, date| {
                i18n::fmt_in(
                    locale,
                    key,
                    &[
                        ("kind", kind),
                        ("provider", provider),
                        ("model", model),
                        ("date", date),
                    ],
                )
            };
            (
                credit(Key::ResultRequested, when),
                credit(Key::ResultRequestedSpoken, spoken),
            )
        }
        None => {
            let credit = |key, date| {
                i18n::fmt_in(
                    locale,
                    key,
                    &[("kind", kind), ("provider", provider), ("date", date)],
                )
            };
            (
                credit(Key::ResultDefault, when),
                credit(Key::ResultDefaultSpoken, spoken),
            )
        }
    }
}

// ---- background work ----

/// Where the meeting's audio stands.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioSource {
    NoRecording,
    /// Removed by retention or by the user.
    Deleted,
    /// The referenced file is gone (`recording.state = missing`).
    Missing {
        path: Option<PathBuf>,
    },
    Available {
        path: PathBuf,
        sha256: String,
        /// The playback cache for formats the player cannot open.
        cache: PathBuf,
        cache_ready: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeetingEditKind {
    Rename,
    ChangeDate,
    AddTag,
    RemoveTag,
    MarkDone,
    DropAction,
    ReopenAction,
    LineName,
    Identification,
    RemovedIdentification,
    CantTell,
    Restore,
    SpeakerMerge,
    SpeakerSeparation,
    DifferentSpeakers,
    EditTranscript,
    RestoreOriginalText,
    SplitLine,
    MergeLines,
    Notes,
    Bookmark,
    KeepRecording,
    StopKeeping,
}

impl MeetingEditKind {
    pub(crate) const fn key(self) -> crate::i18n::Key {
        use crate::i18n::Key;
        match self {
            Self::Rename => Key::MeetingEditRename,
            Self::ChangeDate => Key::MeetingEditChangeDate,
            Self::AddTag => Key::MeetingEditAddTag,
            Self::RemoveTag => Key::MeetingEditRemoveTag,
            Self::MarkDone => Key::MeetingEditMarkDone,
            Self::DropAction => Key::MeetingEditDropAction,
            Self::ReopenAction => Key::MeetingEditReopenAction,
            Self::LineName => Key::MeetingEditLineName,
            Self::Identification => Key::MeetingEditIdentification,
            Self::RemovedIdentification => Key::MeetingEditRemovedIdentification,
            Self::CantTell => Key::MeetingEditCantTell,
            Self::Restore => Key::MeetingEditRestore,
            Self::SpeakerMerge => Key::MeetingEditSpeakerMerge,
            Self::SpeakerSeparation => Key::MeetingEditSpeakerSeparation,
            Self::DifferentSpeakers => Key::MeetingEditDifferentSpeakers,
            Self::EditTranscript => Key::MeetingEditEditTranscript,
            Self::RestoreOriginalText => Key::MeetingEditRestoreOriginalText,
            Self::SplitLine => Key::MeetingEditSplitLine,
            Self::MergeLines => Key::MeetingMergeTitle,
            Self::Notes => Key::MeetingNotesTitle,
            Self::Bookmark => Key::MeetingLineBookmark,
            Self::KeepRecording => Key::MeetingEditKeepRecording,
            Self::StopKeeping => Key::MeetingEditStopKeeping,
        }
    }

    pub(crate) fn label_in(self, locale: crate::i18n::Locale) -> &'static str {
        crate::i18n::t_in(locale, self.key())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MeetingEditMenuStep {
    pub(crate) id: u64,
    pub(crate) kind: MeetingEditKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MeetingMenuState {
    pub(crate) find_matches: bool,
    pub(crate) copy_line: bool,
    audio: bool,
    pub(crate) playing: bool,
    has_lines: bool,
    summary: bool,
    pub(crate) transcribe_block: Option<crate::i18n::Key>,
    pub(crate) name_voices_block: Option<crate::i18n::Key>,
    pub(crate) recording_kept: bool,
    pub(crate) recording_keep_reason: Option<Key>,
    has_neighbour: [bool; 2],
    pub(crate) undo: Option<MeetingEditMenuStep>,
    pub(crate) redo: Option<MeetingEditMenuStep>,
    pub(crate) typing: bool,
}

#[cfg(test)]
impl MeetingMenuState {
    pub(crate) fn transcribing_for_test() -> Self {
        Self {
            find_matches: false,
            copy_line: false,
            audio: true,
            playing: false,
            has_lines: true,
            summary: false,
            transcribe_block: Some(crate::i18n::Key::MenuReasonMeetingProcessing),
            name_voices_block: Some(crate::i18n::Key::MenuReasonNoVoicesWaiting),
            recording_kept: false,
            recording_keep_reason: None,
            has_neighbour: [false; 2],
            undo: None,
            redo: None,
            typing: false,
        }
    }
}

pub(crate) fn command_menu(
    state: Option<MeetingMenuState>,
    host: broscribe_platform::HostPlatform,
    locale: crate::i18n::Locale,
) -> Vec<gpui::MenuItem> {
    // AppKit menu equivalents do not check GPUI's focused key context.
    // The menu actions have no bindings; the view owns the playback keys.
    use crate::i18n::{Key, MenuKey, reveal_label_in, t_in, t_menu_in};
    use crate::menu::*;
    use gpui::MenuItem;
    let mac = has_global_menu_bar(host);
    let audio = state.is_some_and(|state| state.audio);
    let summary = state.is_some_and(|state| state.summary);
    let mut items = vec![
        MenuItem::action(t_in(locale, Key::MenuMeetingRename), RenameMeeting)
            .disabled(state.is_none()),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingCopyTranscript, mac),
            CopyTranscript,
        )
        .disabled(!state.is_some_and(|state| state.has_lines)),
        MenuItem::action(
            if mac {
                t_in(locale, Key::MenuMeetingRevealMac)
            } else {
                reveal_label_in(locale, host)
            },
            RevealRecording,
        )
        .disabled(!audio),
        MenuItem::separator(),
        MenuItem::action(
            if !mac {
                t_in(locale, Key::MenuMeetingPlayOrPause)
            } else if state.is_some_and(|state| state.playing) {
                t_in(locale, Key::RecordActionPause)
            } else {
                t_in(locale, Key::MenuMeetingPlay)
            },
            ToggleMeetingPlayback,
        )
        .disabled(!audio),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingBack15s, mac),
            BackFifteenSeconds,
        )
        .disabled(!audio),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingForward15s, mac),
            ForwardFifteenSeconds,
        )
        .disabled(!audio),
        MenuItem::separator(),
    ];
    items.extend([
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingNameVoices, mac),
            IdentifyMeetingVoices,
        )
        .disabled(state.is_none_or(|state| state.name_voices_block.is_some())),
        MenuItem::action(
            t_menu_in(
                locale,
                if summary {
                    MenuKey::MenuMeetingRegenerateSummary
                } else {
                    MenuKey::MenuMeetingGenerateSummary
                },
                mac,
            ),
            GenerateMeetingSummary,
        )
        .disabled(state.is_none()),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingCopySummary, mac),
            CopyMeetingSummary,
        )
        .disabled(!summary),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingTranscribeAgain, mac),
            RetranscribeMeeting,
        )
        .disabled(state.is_none_or(|state| state.transcribe_block.is_some())),
    ]);
    let keep = MenuItem::action(
        t_menu_in(
            locale,
            if state.is_some_and(|state| state.recording_kept) {
                MenuKey::MenuMeetingStopKeepingRecording
            } else {
                MenuKey::MenuMeetingKeepRecording
            },
            mac,
        ),
        KeepMeetingRecording,
    );
    items.push(keep.disabled(!state.is_some_and(|state| state.recording_keep_reason.is_none())));
    items.extend([
        MenuItem::separator(),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingPrevious, mac),
            PreviousMeeting,
        )
        .disabled(!state.is_some_and(|state| state.has_neighbour[0])),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingNext, mac),
            NextMeeting,
        )
        .disabled(!state.is_some_and(|state| state.has_neighbour[1])),
        MenuItem::separator(),
        MenuItem::action(
            t_menu_in(locale, MenuKey::MenuMeetingDelete, mac),
            DeleteMeeting,
        )
        .disabled(state.is_none()),
    ]);
    items
}

/// Everything the view shows, read off the main thread.
#[derive(Clone, Debug)]
pub struct MeetingData {
    activity: std::collections::BTreeMap<SpeakerId, broscribe_readers::evidence::ActivityEvidence>,
    /// On-disk `meeting.json` directory and file version captured during load,
    /// allowing unrelated `meetings_revision` bumps to skip re-parsing this
    /// meeting when its canonical record, audio, retention and jobs are unchanged.
    meeting_dir: Option<PathBuf>,
    meeting_json_version: Option<broscribe_core::cleanup::FileVersion>,
    pub meeting: std::sync::Arc<Meeting>,
    pub lines: Vec<TranscriptLine>,
    /// Pre-folded line texts computed once off the UI thread so Meeting Find
    /// avoids Unicode normalization over the full transcript on every keystroke.
    folded_line_texts: Vec<String>,
    /// Unique `(speaker_key, first_line_index)` entries in appearance order,
    /// precomputed off the UI thread so transcript filter controls avoid
    /// scanning every line and allocating a `HashSet` on each paint.
    transcript_speaker_keys: Vec<(String, usize)>,
    segment_indices: HashMap<u32, usize>,
    duplicate_segment_ids: std::collections::HashSet<u32>,
    pub speakers: Vec<SpeakerRow>,
    speakers_without_evidence: Vec<SpeakerRow>,
    voice_review: Result<ops::MeetingVoiceReview, std::sync::Arc<Error>>,
    pub participants: Vec<ParticipantChip>,
    library_tags: Vec<String>,
    app_name: Option<String>,
    missing_folder: Option<PathBuf>,
    processing_job: Option<header::HeaderJob>,
    cache_ahead: Option<usize>,
    recording_in_use: bool,
    failed_missing_recording: bool,
    recording_legacy: bool,
    /// The saved removal outcome, or what the current retention plan would leave pending.
    retention_pending: Option<broscribe_core::cleanup::PendingEntry>,
    retention_pending_saved: bool,
    neighbours: [Option<MeetingId>; 2],
    /// Actions added by hand and linked here; `None` when they can't be read.
    linked_actions: Option<usize>,
    pub audio: AudioSource,
    pub people: PeopleLookup,
    /// The enrichment no longer matches the transcript or its attribution.
    pub enrichment_stale: bool,
    /// State of the meeting's enrichment job in the queue, if any.
    pub enrich_job: Option<JobState>,
    /// Possible duplicates and merge targets; empty until [`grouping_view`]
    /// fills them (the view does on every load).
    pub grouping: GroupingView,
    /// The names given during the recording that were not applied and wait
    /// for the user's review ([`live_review_items`]), in decision order.
    pub live_review: Vec<LiveReviewItem>,
    /// Segment IDs matching each pending live-review decision, computed off the
    /// UI thread so opening a meeting never runs SHA-256 hashing on paint.
    live_review_segments: BTreeMap<u64, Vec<u32>>,
    /// The known voice ([`ops::reference_clip`]) of each person a shown
    /// speaker's proposal or identity conflict names, so the meeting's voice
    /// can be compared with theirs. A person without one has no entry.
    pub reference_voices: BTreeMap<PersonId, ops::Clip>,
}

impl MeetingData {
    /// First-match segment positions for `segment_ids` (all of them, or `None`
    /// when any ID is missing).
    pub(super) fn line_segment_indices(&self, segment_ids: &[u32]) -> Option<Vec<usize>> {
        segment_ids
            .iter()
            .map(|id| {
                self.segment_indices
                    .get(id)
                    .copied()
                    .filter(|&idx| idx < self.meeting.segments.len())
            })
            .collect()
    }

    /// Unique segment positions for `segment_ids` (all present, none repeated
    /// in `segment_ids` or duplicated in `meeting.segments`), for mutations.
    pub(super) fn unique_line_segment_indices(&self, segment_ids: &[u32]) -> Option<Vec<usize>> {
        let mut seen = std::collections::BTreeSet::new();
        segment_ids
            .iter()
            .map(|id| {
                if !seen.insert(*id) || self.duplicate_segment_ids.contains(id) {
                    return None;
                }
                self.segment_indices
                    .get(id)
                    .copied()
                    .filter(|&idx| idx < self.meeting.segments.len())
            })
            .collect()
    }

    /// Fingerprints for `segment_ids` only when every ID resolves uniquely.
    pub(super) fn unique_line_fingerprints(
        &self,
        segment_ids: &[u32],
    ) -> Option<Vec<ops::SegmentFingerprint>> {
        self.unique_line_segment_indices(segment_ids)
            .map(|indices| {
                indices
                    .into_iter()
                    .map(|idx| ops::segment_fingerprint(&self.meeting.segments[idx]))
                    .collect()
            })
    }

    /// Whether every ID in `segment_ids` resolves uniquely and matches the
    /// corresponding fingerprint in this loaded meeting snapshot.
    pub(super) fn unique_line_fingerprints_match(
        &self,
        segment_ids: &[u32],
        fingerprints: &[ops::SegmentFingerprint],
    ) -> bool {
        segment_ids.len() == fingerprints.len()
            && self
                .unique_line_segment_indices(segment_ids)
                .is_some_and(|indices| {
                    indices.into_iter().zip(fingerprints).all(|(idx, fp)| {
                        ops::segment_fingerprint(&self.meeting.segments[idx]) == *fp
                    })
                })
    }

    /// Whether every ID in `segment_ids` matches the corresponding fingerprint
    /// in this loaded meeting snapshot.
    pub(super) fn line_fingerprints_match(
        &self,
        segment_ids: &[u32],
        fingerprints: &[ops::SegmentFingerprint],
    ) -> bool {
        segment_ids.len() == fingerprints.len()
            && segment_ids.iter().zip(fingerprints).all(|(id, fp)| {
                self.segment_indices
                    .get(id)
                    .and_then(|&idx| self.meeting.segments.get(idx))
                    .is_some_and(|seg| ops::segment_fingerprint(seg) == *fp)
            })
    }
}

fn index_live_review_segments(
    meeting: &Meeting,
    live_review: &[LiveReviewItem],
) -> BTreeMap<u64, Vec<u32>> {
    if live_review.is_empty() {
        return BTreeMap::new();
    }
    #[derive(Hash, PartialEq, Eq)]
    struct FingerprintKey {
        track: String,
        start_bits: u64,
        end_bits: u64,
        text_sha256: String,
    }
    fn f64_key(v: f64) -> u64 {
        if v == 0.0 { 0 } else { v.to_bits() }
    }
    let mut by_fingerprint: HashMap<FingerprintKey, Vec<usize>> =
        HashMap::with_capacity(meeting.segments.len());
    for (idx, segment) in meeting.segments.iter().enumerate() {
        if !segment.start.is_finite() || !segment.end.is_finite() {
            continue;
        }
        let fp = ops::segment_fingerprint(segment);
        by_fingerprint
            .entry(FingerprintKey {
                track: fp.track,
                start_bits: f64_key(fp.start),
                end_bits: f64_key(fp.end),
                text_sha256: fp.text_sha256,
            })
            .or_default()
            .push(idx);
    }
    live_review
        .iter()
        .map(|item| {
            let mut seen_keys: std::collections::HashSet<FingerprintKey> =
                std::collections::HashSet::with_capacity(item.lines.len());
            let mut matched: Vec<usize> = Vec::new();
            for line in &item.lines {
                if !line.start.is_finite() || !line.end.is_finite() {
                    continue;
                }
                let key = FingerprintKey {
                    track: line.track.clone(),
                    start_bits: f64_key(line.start),
                    end_bits: f64_key(line.end),
                    text_sha256: line.text_sha256.clone(),
                };
                if let Some(indices) = by_fingerprint.get(&key)
                    && seen_keys.insert(key)
                {
                    matched.extend_from_slice(indices);
                }
            }
            matched.sort_unstable();
            let segments = matched
                .into_iter()
                .map(|idx| meeting.segments[idx].id)
                .collect();
            (item.decision, segments)
        })
        .collect()
}

/// [`MeetingData::reference_voices`] of each person named by a shown
/// speaker's proposal or identity conflict.
fn reference_voices(
    lib: &Library,
    cache_dir: &Path,
    meeting: &Meeting,
    rows: &[SpeakerRow],
) -> BTreeMap<PersonId, ops::Clip> {
    let mut people = BTreeSet::new();
    for row in rows {
        if !row.review_dismissed {
            people.extend(row.proposal.as_ref().map(|p| &p.person_id));
        }
        if let Some(conflict) = visible_conflict(meeting, row.id) {
            people.extend(conflict.people());
        }
    }
    let exclude = std::slice::from_ref(&meeting.id);
    let mut resolver = ops::ReferenceClipResolver::new(lib, cache_dir);
    people
        .into_iter()
        .filter_map(|person| Some((person.clone(), resolver.clip(person, exclude)?)))
        .collect()
}

/// What the recording's retention plan says (the removal plan `retention
/// explain`, the dry run and the deletion use, R20B-1): whether work holds
/// the recording, and the pending removal it would leave instead of a
/// verdict. A plan that cannot be made leaves the loaded answer.
fn retention_plan(
    lib: &Library,
    config: &broscribe_core::config::Config,
    cache_dir: &Path,
    data_dir: &Path,
    data: &mut MeetingData,
) {
    use broscribe_core::cleanup::{self, Target};

    match cleanup::pending_entry(lib.root(), &Target::Recording(data.meeting.id.clone())) {
        Ok(entry) => {
            data.retention_pending_saved = entry.is_some();
            data.retention_pending = entry;
        }
        Err(e) => tracing::warn!(code = e.code(), "reading the pending recording deletion"),
    }
    if !matches!(data.audio, AudioSource::Available { .. }) {
        return;
    }
    let journal_root = broscribe_core::lifecycle::journal_root(data_dir);
    match ops::recording_retention(
        lib,
        &*NativePlatform::process_probe(),
        config,
        &data.meeting,
        Some(cache_dir),
        Some(&journal_root),
    ) {
        Ok((in_use, pending)) => {
            data.recording_in_use = in_use;
            if !data.retention_pending_saved {
                data.retention_pending = pending;
            }
        }
        Err(e) => tracing::warn!(code = e.code(), "planning the recording's retention"),
    }
}

/// Loads the meeting; an `available` recording whose file is gone is marked
/// `missing` under the library lock (plan §8 item 12), and a `missing` one
/// (referenced, copied or moved) whose files are back at their expected
/// paths with matching hashes is restored under the same snapshot check.
#[cfg(test)]
pub(crate) fn load_meeting_data(
    lib: &Library,
    id: &MeetingId,
    cache_dir: &Path,
) -> Result<MeetingData> {
    load_meeting_data_inner(lib, id, cache_dir, true)
}

pub(crate) fn meeting_json_version_if_regular(
    dir: &Path,
) -> Option<broscribe_core::cleanup::FileVersion> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir()) {
        return None;
    }
    let path = dir.join(broscribe_core::paths::MEETING_JSON);
    if !matches!(broscribe_core::cleanup::regular_file(&path), Ok(true)) {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    broscribe_core::cleanup::FileVersion::from_file(&file).ok()
}

fn load_meeting_data_inner(
    lib: &Library,
    id: &MeetingId,
    cache_dir: &Path,
    compute_recording_in_use: bool,
) -> Result<MeetingData> {
    let dir_before = lib.meeting_dir(id).ok();
    let ver_before = dir_before
        .as_deref()
        .and_then(meeting_json_version_if_regular);
    let meeting = ops::reconcile_recording(lib, id)?;
    let meeting_dir = lib.meeting_dir(id).ok();
    let ver_after = meeting_dir
        .as_deref()
        .and_then(meeting_json_version_if_regular);
    let meeting_json_version = if meeting_dir == dir_before && ver_before == ver_after {
        ver_after
    } else {
        None
    };
    let audio = match meeting.recording.as_ref().map(|r| r.state) {
        None => AudioSource::NoRecording,
        Some(RecordingState::Deleted) => AudioSource::Deleted,
        Some(RecordingState::Missing) => AudioSource::Missing {
            path: ops::expected_recording_path(lib, &meeting)?,
        },
        Some(RecordingState::Available) => match ops::recording_path(lib, &meeting)? {
            Some(path) => available(lib, &meeting, path, cache_dir),
            None => AudioSource::NoRecording,
        },
    };
    let people = lib.people_lookup_for_meeting(&meeting)?;
    let missing_folder = if let AudioSource::Missing { path: Some(path) } = &audio {
        path.parent()
            .filter(|folder| folder.is_dir())
            .map(Path::to_path_buf)
    } else {
        None
    };
    let queue = Queue::open_existing(lib.root())?;
    let enrich_job = crate::views::generate::job_state_in(queue.as_ref(), &enrich_job_id(id))?
        .map(|(state, _)| state);
    let snapshot = queue.as_ref().and_then(|queue| queue.snapshot().ok());
    let failed_missing_recording = matches!(audio, AudioSource::Missing { .. })
        && lib.meeting_dir(id).is_ok_and(|dir| {
            broscribe_core::lifecycle::failed_missing_recording(lib, queue.as_ref(), &dir, &meeting)
        });
    let recording_in_use = compute_recording_in_use
        && matches!(audio, AudioSource::Available { .. })
        && ops::recording_in_use(
            lib,
            &*NativePlatform::process_probe(),
            &meeting,
            broscribe_core::schema::now(),
        )
        .unwrap_or(false);
    let recording_legacy = matches!(audio, AudioSource::Available { .. })
        && meeting
            .recording
            .as_ref()
            .is_some_and(|r| r.handling != broscribe_core::schema::Handling::Reference)
        && lib.meeting_dir(id).ok().is_some_and(|dir| {
            broscribe_core::retention::legacy_storage_status(lib, &dir, &meeting).is_some()
        });
    let processing_job = snapshot
        .as_ref()
        .and_then(|queue| header::meeting_job(queue, &meeting));
    let cache_ahead = snapshot.as_ref().and_then(|queue| {
        let AudioSource::Available { sha256, .. } = &audio else {
            return None;
        };
        let job = ops::playback_cache_job_id(lib, id, sha256);
        queue
            .jobs
            .iter()
            .filter(|entry| lib.can_run_job(entry) && queue.is_waiting(entry))
            .position(|entry| entry.id == job)
    });
    let index = Index::open_readonly(lib.root()).ok();
    let neighbours = index
        .as_ref()
        .and_then(|index| index.meeting_neighbours(id).ok())
        .unwrap_or_default();
    let library_tags = index
        .and_then(|index| index.meeting_tags().ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(tag, _)| tag)
        .collect();
    let finished = meeting.processing.status == ProcessingStatus::Done;
    let playable = matches!(audio, AudioSource::Available { .. });
    let (speakers_without_evidence, speakers): (Vec<_>, Vec<_>) = speaker_rows(&meeting, &people)
        .into_iter()
        .partition(|row| {
            finished
                && !row.review_dismissed
                && visible_conflict(&meeting, row.id).is_none()
                && matches!(row.assignment, Assignment::None | Assignment::Suggested)
                && row.transcript_segment.is_none()
                && (!playable || row.samples.is_empty())
        });
    let reference_voices = reference_voices(lib, cache_dir, &meeting, &speakers);
    let lines = shown_lines(&meeting, &people);
    let folded_line_texts = lines
        .iter()
        .map(|line| broscribe_core::names::fold_search_text(&line.text))
        .collect();
    let mut seen_speakers = std::collections::HashSet::new();
    let mut transcript_speaker_keys = Vec::new();
    for (ix, line) in lines.iter().enumerate() {
        let key = saved_transcript::line_speaker_key(line);
        if seen_speakers.insert(key.clone()) {
            transcript_speaker_keys.push((key, ix));
        }
    }
    let live_review = live_review_items(&meeting);
    let live_review_segments = index_live_review_segments(&meeting, &live_review);
    let mut segment_indices = HashMap::with_capacity(meeting.segments.len());
    let mut duplicate_segment_ids = std::collections::HashSet::new();
    for (i, s) in meeting.segments.iter().enumerate() {
        match segment_indices.entry(s.id) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(i);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                duplicate_segment_ids.insert(s.id);
            }
        }
    }
    let participants = participant_chips(&meeting, &people);
    let enrichment_stale = ops::enrichment_is_stale(&meeting);
    let app_name = meeting.app.clone();
    let activity = meeting_dir
        .as_deref()
        .and_then(|dir| {
            broscribe_readers::evidence::EvidenceReader::new(lib)
                .for_meeting(dir, &meeting)
                .ok()
        })
        .unwrap_or_default();
    Ok(MeetingData {
        activity,
        reference_voices,
        library_tags,
        app_name,
        missing_folder,
        processing_job,
        cache_ahead,
        recording_in_use,
        failed_missing_recording,
        recording_legacy,
        retention_pending: None,
        retention_pending_saved: false,
        neighbours,
        linked_actions: linked_actions(lib, id),
        lines,
        folded_line_texts,
        transcript_speaker_keys,
        segment_indices,
        duplicate_segment_ids,
        speakers,
        speakers_without_evidence,
        voice_review: Ok(ops::MeetingVoiceReview::default()),
        participants,
        enrichment_stale,
        enrich_job,
        grouping: GroupingView::default(),
        live_review,
        live_review_segments,
        people,
        meeting_dir,
        meeting_json_version,
        meeting: std::sync::Arc::new(meeting),
        audio,
    })
}

/// Snapshot of an open meeting's disk/queue invariants used to skip a full
/// `meeting.json` + voice-review + grouping reload when an unrelated meeting
/// changed in the library.
struct UnchangedProbe {
    meeting_dir: PathBuf,
    meeting_json_version: broscribe_core::cleanup::FileVersion,
    meeting: std::sync::Arc<Meeting>,
    audio: AudioSource,
    recording_legacy: bool,
    enrich_job: Option<JobState>,
    processing_job: Option<header::HeaderJob>,
    cache_ahead: Option<usize>,
    retention_pending_saved: bool,
    retention_pending: Option<broscribe_core::cleanup::PendingEntry>,
    recording_in_use: bool,
    voice_review: ops::MeetingVoiceReview,
}

enum ReloadOutcome {
    Full(Box<Result<MeetingData>>),
    /// The open meeting's canonical record, audio, retention and jobs are all
    /// unchanged; only library-wide index metadata (`neighbours`, `library_tags`)
    /// and the linked manual actions needed refreshing.
    IndexMetadataOnly {
        neighbours: [Option<MeetingId>; 2],
        library_tags: Vec<String>,
        linked_actions: Option<usize>,
    },
}

fn linked_actions(lib: &Library, id: &MeetingId) -> Option<usize> {
    match broscribe_core::manual_actions::load(lib) {
        Ok(items) => Some(
            items
                .iter()
                .filter(|item| item.meeting_id.as_ref() == Some(id))
                .count(),
        ),
        Err(error) => {
            tracing::warn!(code = error.code(), "reading the meeting's manual actions");
            None
        }
    }
}

fn probe_unchanged_meeting(
    lib: &Library,
    config: &Config,
    cache_dir: &Path,
    data_dir: &Path,
    prior: &UnchangedProbe,
) -> Option<([Option<MeetingId>; 2], Vec<String>)> {
    let id = &prior.meeting.id;
    let dir = lib.meeting_dir(id).ok()?;
    if dir != prior.meeting_dir {
        return None;
    }
    if meeting_json_version_if_regular(&dir) != Some(prior.meeting_json_version) {
        return None;
    }
    // Check that recording availability / playback cache state has not changed.
    let audio = match prior.meeting.recording.as_ref().map(|r| r.state) {
        None => AudioSource::NoRecording,
        Some(RecordingState::Deleted) => AudioSource::Deleted,
        Some(RecordingState::Missing) => {
            // A missing recording might have been restored on disk; run full reconcile.
            return None;
        }
        Some(RecordingState::Available) => match ops::recording_path(lib, &prior.meeting).ok()? {
            Some(path)
                if path.is_file()
                    && prior.meeting.recording.as_ref().is_none_or(|r| {
                        r.sources
                            .iter()
                            .all(|s| s.path.is_absolute() && s.path.is_file())
                    }) =>
            {
                available(lib, &prior.meeting, path, cache_dir)
            }
            _ => return None,
        },
    };
    if audio != prior.audio {
        return None;
    }
    let recording_legacy = matches!(audio, AudioSource::Available { .. })
        && prior
            .meeting
            .recording
            .as_ref()
            .is_some_and(|r| r.handling != broscribe_core::schema::Handling::Reference)
        && broscribe_core::retention::legacy_storage_status(lib, &dir, &prior.meeting).is_some();
    if recording_legacy != prior.recording_legacy {
        return None;
    }
    // Check pending removal and recording retention state.
    let saved_pending = broscribe_core::cleanup::pending_entry(
        lib.root(),
        &broscribe_core::cleanup::Target::Recording(id.clone()),
    )
    .ok()?;
    if saved_pending.is_some() != prior.retention_pending_saved {
        return None;
    }
    if saved_pending.is_some() && saved_pending != prior.retention_pending {
        return None;
    }
    if matches!(audio, AudioSource::Available { .. }) {
        let journal_root = broscribe_core::lifecycle::journal_root(data_dir);
        let (in_use, pending) = ops::recording_retention(
            lib,
            &*NativePlatform::process_probe(),
            config,
            &prior.meeting,
            Some(cache_dir),
            Some(&journal_root),
        )
        .ok()?;
        if in_use != prior.recording_in_use {
            return None;
        }
        if !prior.retention_pending_saved && pending != prior.retention_pending {
            return None;
        }
    }
    // Check queue jobs for this meeting.
    let queue = Queue::open_existing(lib.root()).ok()?;
    let enrich_job = crate::views::generate::job_state_in(queue.as_ref(), &enrich_job_id(id))
        .ok()?
        .map(|(state, _)| state);
    if enrich_job != prior.enrich_job {
        return None;
    }
    let snapshot = queue.as_ref().and_then(|q| q.snapshot().ok());
    let processing_job = snapshot
        .as_ref()
        .and_then(|q| header::meeting_job(q, &prior.meeting));
    if processing_job != prior.processing_job {
        return None;
    }
    let cache_ahead = snapshot.as_ref().and_then(|q| {
        let AudioSource::Available { sha256, .. } = &audio else {
            return None;
        };
        let job = ops::playback_cache_job_id(lib, id, sha256);
        q.jobs
            .iter()
            .filter(|entry| lib.can_run_job(entry) && q.is_waiting(entry))
            .position(|entry| entry.id == job)
    });
    if cache_ahead != prior.cache_ahead {
        return None;
    }
    // Cross-meeting recurring voice promotion/demotion can change this
    // meeting's Review placement without modifying its own `meeting.json`.
    let voice_review = ops::meeting_voice_review(lib, config, &prior.meeting).ok()?;
    if voice_review != prior.voice_review {
        return None;
    }
    // Re-check `meeting.json` after reading queue/retention/voice-review to bracket-validate.
    if meeting_json_version_if_regular(&dir) != Some(prior.meeting_json_version) {
        return None;
    }
    let index = Index::open_readonly(lib.root()).ok();
    let neighbours = index
        .as_ref()
        .and_then(|index| index.meeting_neighbours(id).ok())
        .unwrap_or_default();
    let library_tags = index
        .and_then(|index| index.meeting_tags().ok())
        .unwrap_or_default()
        .into_iter()
        .map(|(tag, _)| tag)
        .collect();
    Some((neighbours, library_tags))
}

fn short_voice_settings(config: &Config) -> (f64, String, Option<Thresholds>) {
    let model = config.profile.speaker_embedding.clone();
    (
        config.review_min_speech_s(),
        model.clone(),
        config.thresholds(&model),
    )
}

fn available(lib: &Library, meeting: &Meeting, path: PathBuf, cache_dir: &Path) -> AudioSource {
    let sha256 = meeting
        .recording
        .as_ref()
        .map(|r| r.sha256.clone())
        .unwrap_or_default();
    let ready = ops::ready_playback_cache(lib, cache_dir, &meeting.id, &sha256)
        .ok()
        .flatten();
    let cache_ready = ready.is_some();
    let cache = ready.unwrap_or_else(|| {
        ops::playback_cache_candidate(cache_dir, meeting.started_at, &sha256, 1).unwrap_or_default()
    });
    AudioSource::Available {
        path,
        sha256,
        cache,
        cache_ready,
    }
}

/// Why the playback-cache job `job` failed, if it did: reported by the
/// worker, or found crashed out of attempts by the app's queue check.
fn cache_job_failure(jobs: &crate::jobs::JobsStatus, job: &JobId) -> Option<PlaybackCause> {
    jobs.recent_failures
        .iter()
        .rev()
        .find(|f| f.job_id == job.as_str())
        .map(|f| PlaybackCause::CacheJob(f.message.clone()))
}

/// Result of naming a speaker from the view.
#[derive(Clone, Debug, PartialEq)]
pub struct Naming {
    /// The speaker named: a merged group's kept speaker when the request
    /// named a member.
    pub speaker_id: SpeakerId,
    pub person_name: PersonLabel,
    pub voiceprint_added: bool,
    /// The speaker recheck core requested with the naming (this meeting
    /// first, then the rest of the library), run by the queue worker.
    pub learning: LearningRequest,
    /// The separated voices and their evidence, ready for either view to render.
    pub separated: Vec<(SpeakerId, ops::SeparationReason, PersonLabel)>,
    /// What the saved name still lacks ([`naming_warning`]).
    pub warning: Option<Key>,
}

/// The text for work that did not finish after a name was saved.
pub(crate) fn naming_warning(outcome: &ops::NameOutcome) -> Option<Key> {
    outcome.followup_warnings.first().map(|code| match *code {
        "index_refresh_failed" => Key::MeetingVoiceIndexFailed,
        "voice_refresh_pending" => Key::MeetingVoiceRetry,
        "search_refresh_failed" => Key::MeetingVoiceSearchFailed,
        _ => Key::MeetingVoiceIncomplete,
    })
}

impl Naming {
    pub(crate) fn message_in(&self, locale: Locale, label: &str) -> String {
        let mut words = vec![i18n::fmt_in(
            locale,
            Key::ReviewNameSaved,
            &[
                ("label", label),
                ("person", self.person_name.text_in(locale)),
            ],
        )];
        for (speaker, reason, person) in &self.separated {
            let key = match reason {
                ops::SeparationReason::Rejected => Key::MeetingVoiceSeparatedRejected,
                ops::SeparationReason::Captions => Key::MeetingVoiceSeparatedCaptions,
            };
            words.push(i18n::fmt_in(
                locale,
                key,
                &[
                    ("voice", &voice_label_in(locale, *speaker)),
                    ("person", person.text_in(locale)),
                ],
            ));
        }
        if !self.voiceprint_added {
            words.push(i18n::t_in(locale, Key::ReviewNoVoice).into());
        }
        if let Some(warning) = self.warning {
            words.push(i18n::t_in(locale, warning).into());
        }
        words.push(i18n::t_in(locale, Key::ReviewChecking).into());
        words.join(" ")
    }
}

/// Names a speaker (`person_ref`: person ID, email or name; a new name
/// creates the person) with the centroid fallback and, in the same
/// transaction, queues the `confirm-samples` job that adds sample-based
/// voiceprints later; core requests the speaker recheck in that write too.
/// Nobody else is named here: the recheck runs in the queue worker. A
/// merged member names its group's kept speaker. Refuses, before any
/// mutation, a picker opened before the meeting was reanalysed or its
/// speakers regrouped (`fence`, taken when it opened).
#[cfg(test)]
fn name_speaker_and_queue(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    model: &str,
    fence: &SpeakerFence,
) -> Result<Naming> {
    name_with_history(
        lib, meeting_id, speaker_id, person_ref, model, None, fence, None, false,
    )
    .map(|(naming, _)| naming)
}

/// Confirms the proposal shown for the speaker, refused (nothing changed)
/// when it or the speakers' grouping (`fence`) changed since it was shown.
#[cfg(test)]
fn accept_proposal_and_queue(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person: &PersonId,
    model: &str,
    fence: &SpeakerFence,
) -> Result<Naming> {
    name_with_history(
        lib,
        meeting_id,
        speaker_id,
        person.as_str(),
        model,
        Some(person),
        fence,
        None,
        false,
    )
    .map(|(naming, _)| naming)
}

fn check_proposal(meeting: &Meeting, speaker_id: SpeakerId, expected: &PersonId) -> Result<()> {
    let current = meeting
        .speakers
        .iter()
        .find(|speaker| speaker.id == speaker_id)
        .and_then(|speaker| match speaker.assignment {
            Assignment::Auto => speaker.person_id.as_ref(),
            Assignment::Suggested => speaker
                .suggestion
                .as_ref()
                .map(|suggestion| &suggestion.person_id),
            _ => None,
        });
    if current != Some(expected) {
        return Err(Error::Service {
            code: "review_suggestion_changed",
            message: "The suggestion changed; review it again.".into(),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn name_with_history(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    model: &str,
    proposal: Option<&PersonId>,
    fence: &SpeakerFence,
    revision: Option<&str>,
    capture: bool,
) -> Result<(Naming, Option<ops::ReviewEdit>)> {
    name_with_history_checked(
        lib,
        meeting_id,
        speaker_id,
        person_ref,
        model,
        proposal,
        fence,
        capture,
        |_, meeting| {
            if let Some(revision) = revision {
                ops::check_speaker_revision(meeting, speaker_id, revision)?;
            }
            Ok(())
        },
    )
}

/// Explicitly selected an unnamed voice as Me from People. Recheck both
/// targets under the same write lock as the name and the learning request.
pub(super) fn name_own_voice(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person: &PersonId,
    model: &str,
    fence: &SpeakerFence,
    revision: &str,
) -> Result<(Naming, Option<ops::ReviewEdit>)> {
    name_with_history_checked(
        lib,
        meeting_id,
        speaker_id,
        person.as_str(),
        model,
        None,
        fence,
        true,
        |lib, meeting| {
            if lib.self_person()?.as_ref().map(|me| &me.id) != Some(person) {
                return Err(Error::Service {
                    code: "review_profile_changed",
                    message: "Your profile changed. Choose the voice again.".into(),
                });
            }
            ops::check_speaker_revision(meeting, speaker_id, revision)
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn name_with_history_checked(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person_ref: &str,
    model: &str,
    proposal: Option<&PersonId>,
    fence: &SpeakerFence,
    capture: bool,
    check: impl FnOnce(&Library, &Meeting) -> Result<()>,
) -> Result<(Naming, Option<ops::ReviewEdit>)> {
    let (outcome, edit) = ops::with_index(lib, |tx, index| {
        let work = |tx: &mut broscribe_core::WriteTx<'_>, index: &mut Index| {
            let meeting = tx.library().load_meeting(meeting_id)?;
            ops::check_speaker_fence(&meeting, fence)?;
            check(tx.library(), &meeting)?;
            if let Some(person) = proposal {
                check_proposal(&meeting, speaker_id, person)?;
            }
            ops::name_and_queue(tx, index, meeting_id, speaker_id, person_ref, model)
        };
        if capture {
            ops::record_review_edit(tx, index, model, work)
        } else {
            work(tx, index).map(|outcome| (outcome, None))
        }
    })?;
    let separated = outcome.separated.iter().map(|s| &s.person_id);
    let people = lib.people_lookup_for_ids(std::iter::once(&outcome.person_id).chain(separated))?;
    Ok((
        Naming {
            speaker_id: outcome.speaker_id,
            person_name: PersonLabel::receipt(&people, &outcome.person_id),
            voiceprint_added: outcome.voiceprint_added,
            warning: naming_warning(&outcome),
            learning: outcome.learning,
            separated: outcome
                .separated
                .iter()
                .map(|s| {
                    (
                        s.speaker_id,
                        s.reason,
                        PersonLabel::receipt(&people, &s.person_id),
                    )
                })
                .collect(),
        },
        edit,
    ))
}

/// Queues the meeting's `refresh-vectors` job (one per meeting, in the
/// identity write's transaction) when that write separated speakers from a
/// group: their lines now show as another speaker, so the transcript's
/// search windows changed and need vectors. Returns whether it was queued.
fn queue_vector_refresh(
    tx: &mut broscribe_core::WriteTx<'_>,
    meeting_id: &MeetingId,
    separated: &[ops::Separation],
) -> Result<bool> {
    if separated.is_empty() {
        return Ok(false);
    }
    broscribe_core::queue::request_vectors(tx, meeting_id, None)?;
    Ok(true)
}

/// Renames a confirmed speaker from Review › To double-check while checking
/// that the analysis namespace, grouping overlay and confirmation still match
/// what was shown.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rename_confirmed_with_history(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    expected_person: &PersonId,
    fence: &SpeakerFence,
    person_ref: &str,
    model: &str,
) -> Result<(Naming, Option<ops::ReviewEdit>)> {
    name_with_history_checked(
        lib,
        meeting_id,
        speaker_id,
        person_ref,
        model,
        None,
        fence,
        true,
        |_, meeting| {
            let effective = ops::effective_speaker(meeting, speaker_id);
            let still_confirmed = meeting.speaker(effective).is_some_and(|speaker| {
                speaker.assignment == Assignment::Confirmed
                    && speaker.person_id.as_ref() == Some(expected_person)
            });
            if !still_confirmed {
                return Err(Error::Service {
                    code: "identity_edit_changed",
                    message: "The identification changed. Check it again.".into(),
                });
            }
            Ok(())
        },
    )
}

/// Unconfirms a confirmed speaker ("not this person"), capturing an Undo
/// receipt and queuing vector refresh / retention as needed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn unconfirm_with_history(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    expected_person: &PersonId,
    fence: &SpeakerFence,
    model: &str,
    thresholds: Option<&Thresholds>,
    cli: &crate::jobs::CliRunner,
) -> Result<(
    ops::UnconfirmOutcome,
    Option<PersonLabel>,
    Option<ops::ReviewEdit>,
)> {
    let (outcome, edit) = ops::with_index(lib, |tx, index| {
        ops::record_review_edit(tx, index, model, |tx, index| {
            let outcome = ops::unconfirm_speaker_checked(
                tx,
                index,
                meeting_id,
                speaker_id,
                Some(expected_person.as_str()),
                Some(fence),
                None,
                model,
                thresholds,
            )?;
            queue_vector_refresh(tx, meeting_id, &outcome.separated)?;
            Ok(outcome)
        })
    })?;
    if let Some(target) = &outcome.retention {
        super::apply_retention_after_edit(cli, [target.revision()]);
    }
    let after_name = outcome.after.person_id.as_ref().and_then(|id| {
        lib.people_lookup_for_ids([id])
            .ok()
            .map(|lookup| PersonLabel::receipt(&lookup, id))
    });
    Ok((outcome, after_name, edit))
}

/// Rejects the speaker's current suggestion or auto-name, refused (nothing
/// changed) when it or the speakers' grouping (`fence`) changed since it was
/// shown. The caller kicks the worker for the recheck and any vector refresh.
/// Returns whether a `refresh-vectors` job was queued.
#[allow(clippy::too_many_arguments)]
pub fn reject_proposal(
    lib: &Library,
    meeting_id: &MeetingId,
    speaker_id: SpeakerId,
    person: &PersonId,
    model: &str,
    thresholds: Option<&Thresholds>,
    fence: &SpeakerFence,
    cli: &crate::jobs::CliRunner,
) -> Result<bool> {
    let (queued, publication) = ops::with_index(lib, |tx, index| {
        let meeting = tx.library().load_meeting(meeting_id)?;
        ops::check_speaker_fence(&meeting, fence)?;
        check_proposal(&meeting, speaker_id, person)?;
        let outcome = ops::reject_suggestion(
            tx,
            index,
            meeting_id,
            speaker_id,
            Some(person.as_str()),
            model,
            thresholds,
        )?;
        let queued = queue_vector_refresh(tx, meeting_id, &outcome.separated)?;
        let publication = super::TranscriptRevision::capture(&tx.load_meeting(meeting_id)?)?;
        Ok((queued, publication))
    })?;
    super::apply_retention_after_edit(cli, [&publication]);
    Ok(queued)
}

/// Adds and removes tags and captures the Undo values under the same writer lock.
fn edit_tags(
    lib: &Library,
    meeting_id: &MeetingId,
    add: &[String],
    remove: &[String],
) -> Result<(Vec<String>, Option<history::FieldEdit>)> {
    ops::with_index(lib, |tx, index| {
        history::Scope::Tags.record(tx, meeting_id, |tx| {
            ops::tag(tx, index, meeting_id, add, remove)
        })
    })
}

/// Changes the date and captures the Undo values under the same writer lock.
fn edit_start(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    start: chrono::DateTime<chrono::FixedOffset>,
) -> Result<(ops::StartOutcome, Option<history::FieldEdit>)> {
    ops::with_index(lib, |tx, index| {
        history::Scope::Start.record(tx, id, |tx| {
            ops::set_meeting_start(tx, index, data_dir, id, &start.into())
        })
    })
}

/// Tags typed in a tag field, comma-separated, trimmed, empty ones dropped.
/// Every entry is a literal tag to add (a typed `-x` adds `-x`); removing is
/// the chip's own action. Shared by the meeting header and the recording
/// panel.
pub fn typed_tags(input: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in input.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !tags.iter().any(|t| t == tag) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// `title <meeting> --stdin` (the runner adds `--library <lib> --json`);
/// the title travels on stdin only.
pub fn title_args(meeting_id: &MeetingId) -> Vec<OsString> {
    super::settings::args(["title", meeting_id.as_str(), "--stdin"])
}

/// Renames through the CLI; returns what to tell the user. Blocks:
/// background executor only.
pub fn rename_meeting(
    cli: &crate::jobs::CliRunner,
    meeting_id: &MeetingId,
    title: &str,
) -> std::result::Result<Key, CliError> {
    run_rename(cli, meeting_id, title, false).map(|(key, _)| key)
}

fn run_rename(
    cli: &crate::jobs::CliRunner,
    meeting_id: &MeetingId,
    title: &str,
    history: bool,
) -> std::result::Result<(Key, serde_json::Value), CliError> {
    let mut args = title_args(meeting_id);
    if history {
        args.push("--history".into());
    }
    let mut out = cli.run_blocking_stdin(
        &args,
        crate::jobs::ChildKind::Command,
        title.as_bytes().to_vec(),
    )?;
    let key = if out["session_id"].is_string() {
        Key::MeetingEditTitleRecording
    } else {
        Key::MeetingEditTitleSaved
    };
    Ok((
        key,
        out.get_mut("history")
            .map(serde_json::Value::take)
            .unwrap_or_default(),
    ))
}

pub use broscribe_core::ops::enqueue_playback_cache;

/// Keeps the ledger-verified file open through the player's native handoff.
/// Run on the background executor.
pub(super) fn prepare_verified_cache(
    preparation: PlaybackPreparation,
    lib: &Library,
    cache_dir: &Path,
    meeting: &MeetingId,
    sha256: &str,
) -> Result<PreparedPlayback> {
    let path = preparation.path().to_path_buf();
    let cache = ops::open_ready_playback_cache(lib, cache_dir, meeting, sha256, &path)
        .ok()
        .flatten()
        .ok_or_else(playback_cache_changed)?;
    let prepared = preparation.run();
    // The file or its ledger entry may change during the probe.
    let ready = ops::ready_playback_cache(lib, cache_dir, meeting, sha256)
        .ok()
        .flatten();
    if ready.as_deref() != Some(path.as_path()) || !cache.is_current() {
        return Err(playback_cache_changed());
    }
    prepared.map(|prepared| prepared.with_open_cache(cache))
}

// ---- view ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeetingTab {
    Overview,
    Notes,
    Transcript,
    Speakers,
    Templates,
}

const MEETING_TABS: [(MeetingTab, Key); 4] = [
    (MeetingTab::Overview, Key::MeetingAboutSummary),
    (MeetingTab::Transcript, Key::ShortcutsGroupTranscript),
    (MeetingTab::Notes, Key::MeetingNotesTitle),
    (MeetingTab::Speakers, Key::MeetingRailTitle),
];

/// Keep the cause until the header renders both parts of the error together.
/// Player diagnostics can include private paths and are never UI copy.
#[derive(Debug)]
enum PlaybackCause {
    NoPlayer,
    PlayerStopped,
    Core(Error),
    CacheJob(Option<String>),
}

impl PlaybackCause {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::NoPlayer => i18n::t_in(locale, Key::MeetingFailureNoPlayer).to_owned(),
            Self::PlayerStopped => i18n::t_in(locale, Key::MeetingFailurePlayerStopped).to_owned(),
            Self::Core(error) => crate::jobs::player_error_in(locale, error),
            Self::CacheJob(stored) => {
                crate::jobs::playback_cache_failure_in(locale, stored.as_deref())
            }
        }
    }
}

/// Playback as this view drives it.
#[derive(Debug, Default)]
pub struct PlaybackStatus {
    /// The player holds this view's file (playing or paused).
    pub loaded: bool,
    /// The loaded file was a derived playback copy.
    loaded_cache: bool,
    pub playing: bool,
    /// Recording-relative seconds.
    pub position_s: f64,
    pub current_line: Option<usize>,
    /// Prefer the chosen voice during overlapping speech until playback leaves its line.
    activity_line: Option<usize>,
    /// Waiting for the playback cache; plays from here when it is ready.
    pub pending_start: Option<f64>,
    /// Whether `pending_start` should open paused once the cache is ready.
    pending_start_paused: bool,
    /// The queued `playback-cache` job.
    pub cache_job: Option<JobId>,
    /// The cache job failed (it is retried by the next worker run).
    cache_failed: Option<PlaybackCause>,
    /// The cache selected for playback no longer matches its file mark.
    cache_changed: bool,
    error: Option<PlaybackCause>,
    /// The file is being opened off the UI loop; it plays once ready.
    pub preparing: bool,
    /// Whether an in-flight preparation should pause once opened, preserving
    /// paused state across repeated seeks after retiring the prior stream.
    preparing_paused: bool,
    /// Playback reached the end of the recording.
    pub finished: bool,
}

impl PlaybackStatus {
    fn clear_pending_start(&mut self) {
        self.pending_start = None;
        self.pending_start_paused = false;
    }
}

/// Notes the user should check on the meeting (references enrichment or
/// reprocessing could not map), with or without an enrichment; `None` when
/// there are none.
pub fn review_notice(meeting: &Meeting) -> Option<&[ReviewNote]> {
    Some(meeting.review_notes.as_slice()).filter(|notes| !notes.is_empty())
}

/// One name given during the recording that waits for review, as shown:
/// who was named (`name`: `None` for a person since forgotten), where, and
/// why it was not applied; then its accessible name.
pub(crate) fn live_review_text_in(
    item: &LiveReviewItem,
    name: Option<&str>,
    locale: crate::i18n::Locale,
) -> (String, String) {
    use crate::i18n::{self, Key, PluralKey};
    let who = name.unwrap_or(i18n::t_in(locale, Key::ReviewLiveUnknown));
    let span = format!("{}–{}", format_clock(item.from_s), format_clock(item.to_s));
    let why = match item.outcome {
        LiveOutcome::Partial => i18n::t_in(locale, Key::ReviewPartial),
        LiveOutcome::Conflicting => i18n::t_in(locale, Key::ReviewConflicting),
        _ if !item.mapped => i18n::t_in(locale, Key::ReviewNoSpeech),
        _ => i18n::t_in(locale, Key::ReviewNoLine),
    };
    let lines = match item.lines.len() {
        0 => String::new(),
        n => format!(
            " · {}",
            i18n::plural_in(locale, PluralKey::ReviewLineCount, n as u64)
        ),
    };
    (
        format!("{who} · {span}{lines}"),
        i18n::fmt_in(locale, Key::ReviewLiveWhy, &[("why", why)]),
    )
}

fn speakers_to_name(data: &MeetingData) -> usize {
    data.speakers
        .iter()
        .filter(|row| {
            !row.review_dismissed
                && matches!(row.assignment, Assignment::None | Assignment::Suggested)
        })
        .count()
}

fn initial_tab(data: &MeetingData) -> MeetingTab {
    let meeting = &data.meeting;
    if meeting.enrichment.is_some() {
        MeetingTab::Overview
    } else {
        MeetingTab::Transcript
    }
}

/// The review notes the banner lists: a live-preview note is left out while
/// the structured review below lists the same decisions.
fn banner_notes<'a>(meeting: &'a Meeting, live_review: &[LiveReviewItem]) -> Vec<&'a ReviewNote> {
    review_notice(meeting)
        .into_iter()
        .flatten()
        .filter(|note| note.source != ReviewSource::SpeakerIdentity)
        .filter(|n| live_review.is_empty() || n.source != ReviewSource::LivePreview)
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
enum SavedEdit {
    Message(Key),
    Date {
        saved: Key,
        suffix: Option<Key>,
    },
    Split {
        time: String,
        speaker: SpeakerId,
        suffix: Option<Key>,
    },
    Replaced {
        count: u64,
        word: String,
        suffix: Option<Key>,
    },
}

// Keep file and meeting read errors as specific as meeting_user_text_in,
// without retaining the path or OS diagnostics.
#[derive(Clone, Debug, PartialEq)]
enum MeetingCause {
    Label(Key),
    Command(crate::jobs::CliError),
}

impl MeetingCause {
    fn from_core(error: &Error) -> Self {
        match error {
            Error::Io { source, .. } => Self::Label(crate::jobs::io_cause_key(source)),
            Error::Schema(_) | Error::Decode(_) => Self::Label(Key::FeedbackCauseMeeting),
            Error::IdentityRepairPreviewChanged { .. } => {
                Self::Label(Key::FeedbackCauseVoiceChanged)
            }
            _ => Self::Command(crate::jobs::CliError::from_core(error)),
        }
    }

    fn message_in(&self, locale: Locale, action: Option<Key>) -> String {
        let detail = match self {
            Self::Label(key) => i18n::t_in(locale, *key).to_owned(),
            Self::Command(error) => error.user_text_in(locale),
        };
        let Some(action) = action else {
            return detail;
        };
        if action == Key::MeetingFailureRename {
            return rename_failure_in(locale, &detail);
        }
        if action == Key::MeetingFailureRefreshRetry {
            return i18n::fmt_in(locale, action, &[("detail", &detail)]);
        }
        let suffix = if action == Key::MeetingFailureDeleteCheck {
            i18n::t_in(locale, Key::MeetingFailureNothingDeleted)
        } else {
            ""
        };
        failure_text(i18n::t_in(locale, action), &detail, suffix)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Notice {
    Grouped(GroupingResult),
    Rejected {
        speaker: SpeakerId,
        name: PersonLabel,
    },
    Unconfirmed {
        speaker: SpeakerId,
        name: Option<PersonLabel>,
        next: Option<(Key, PersonLabel)>,
    },
    LiveApplied {
        count: u64,
        name: Option<PersonLabel>,
    },
    Saved {
        edit: SavedEdit,
        refresh_failed: bool,
    },
    /// A successful new line attribution. Clearing a line and replaying
    /// history use ordinary status messages and do not offer inline Undo.
    LineNamed {
        name: PersonLabel,
        step: Option<MeetingEditMenuStep>,
    },
    Identified {
        naming: Box<Naming>,
        step: Option<MeetingEditMenuStep>,
    },
    Dismissal {
        speaker: SpeakerId,
        dismissed: bool,
    },
    Attention(Key),
    Done(Key),
    Failure(Key),
    FailedWithCause(Option<Key>, MeetingCause),
    Recording(RecordingResult),
}

impl Notice {
    fn succeeded(&self) -> bool {
        matches!(
            self,
            Self::Grouped(_)
                | Self::Rejected { .. }
                | Self::Unconfirmed { .. }
                | Self::LiveApplied { .. }
                | Self::Done(_)
                | Self::Recording(
                    RecordingResult::StoppedKeeping(_)
                        | RecordingResult::Cleanup {
                            done: true,
                            details: None,
                            ..
                        }
                )
                | Self::Saved {
                    refresh_failed: false,
                    ..
                }
                | Self::LineNamed { .. }
                | Self::Identified { .. }
                | Self::Dismissal { .. }
        )
    }

    fn kind(&self) -> StatusKind {
        match self {
            Self::Attention(_) => StatusKind::Attention,
            Self::Identified { naming, .. } if naming.warning.is_some() => StatusKind::Attention,
            Self::Recording(result) => result.kind(),
            Self::Failure(_)
            | Self::FailedWithCause(_, _)
            | Self::Saved {
                refresh_failed: true,
                ..
            } => StatusKind::Failed,
            _ => StatusKind::Done,
        }
    }

    fn undo_step(&self) -> Option<&MeetingEditMenuStep> {
        match self {
            Self::LineNamed { step, .. } | Self::Identified { step, .. } => step.as_ref(),
            _ => None,
        }
    }

    fn failed(key: Key, error: &Error) -> Self {
        Self::FailedWithCause(Some(key), MeetingCause::from_core(error))
    }

    fn identity_failure(key: Key, error: &Error) -> Self {
        match error.code() {
            "speakers_regrouped" => Self::Failure(Key::MeetingFailureRegrouped),
            "speakers_reanalysed" => Self::Failure(Key::MeetingFailureReanalyzed),
            "library_busy" if key == Key::MeetingFailureGroup => {
                Self::Failure(Key::MeetingFailureGroupingBusy)
            }
            _ => Self::failed(key, error),
        }
    }

    fn text_in(
        &self,
        locale: Locale,
        title: Option<&str>,
        speaker: Option<&(SpeakerId, Option<PersonLabel>)>,
        refresh: Option<&MeetingCause>,
    ) -> String {
        let label = |id| match speaker {
            Some((_, Some(name))) => name.text_in(locale).to_owned(),
            Some((effective, None)) => voice_label_in(locale, *effective),
            None => voice_label_in(locale, id),
        };
        match self {
            Self::Done(key) | Self::Failure(key) | Self::Attention(key) => {
                i18n::t_in(locale, *key).into()
            }
            Self::FailedWithCause(action, cause) => cause.message_in(locale, *action),
            Self::Recording(result) => result.text_in(locale),
            Self::Grouped(group) => group.text_in(locale),
            Self::LiveApplied {
                count,
                name: Some(name),
            } => i18n::fmt_plural_in(
                locale,
                i18n::PluralKey::MeetingLiveApplied,
                *count,
                &[("name", name.text_in(locale))],
            ),
            Self::LiveApplied { count, name: None } => {
                i18n::plural_in(locale, i18n::PluralKey::MeetingLiveCorrected, *count)
            }
            Self::Rejected { speaker, name } => i18n::fmt_in(
                locale,
                Key::MeetingVoiceRejected,
                &[
                    ("voice", &voice_label_in(locale, *speaker)),
                    ("name", name.text_in(locale)),
                ],
            ),
            Self::Unconfirmed {
                speaker,
                name,
                next,
            } => {
                let voice = voice_label_in(locale, *speaker);
                let name = name
                    .as_ref()
                    .map_or(voice.as_str(), |name| name.text_in(locale));
                if let Some((key, other)) = next {
                    i18n::fmt_in(
                        locale,
                        *key,
                        &[
                            ("voice", &voice),
                            ("name", name),
                            ("other", other.text_in(locale)),
                        ],
                    )
                } else {
                    i18n::fmt_in(
                        locale,
                        Key::MeetingVoiceReturned,
                        &[("voice", &voice), ("name", name)],
                    )
                }
            }
            Self::Saved {
                edit,
                refresh_failed,
            } => {
                let with_suffix = |mut text: String, suffix: Option<Key>| {
                    if let Some(key) = suffix {
                        text.push(' ');
                        text.push_str(i18n::t_in(locale, key));
                    }
                    text
                };
                let saved = match edit {
                    SavedEdit::Message(key) => i18n::t_in(locale, *key).to_owned(),
                    SavedEdit::Date { saved, suffix } => {
                        with_suffix(i18n::t_in(locale, *saved).to_owned(), *suffix)
                    }
                    SavedEdit::Replaced { count, suffix, .. } => with_suffix(
                        i18n::plural_in(locale, i18n::PluralKey::MeetingReplaceSaved, *count),
                        *suffix,
                    ),
                    SavedEdit::Split {
                        time,
                        speaker,
                        suffix,
                    } => with_suffix(
                        i18n::fmt_in(
                            locale,
                            Key::MeetingVoiceSplit,
                            &[("time", time), ("voice", &label(*speaker))],
                        ),
                        *suffix,
                    ),
                };
                if *refresh_failed && let Some(error) = refresh {
                    i18n::fmt_in(
                        locale,
                        Key::MeetingFailureRefresh,
                        &[
                            ("saved", &saved),
                            ("detail", &error.message_in(locale, None)),
                        ],
                    )
                } else {
                    saved
                }
            }
            Self::LineNamed { name, .. } => i18n::fmt_in(
                locale,
                Key::MeetingEditLineNamed,
                &[("name", name.text_in(locale))],
            ),
            Self::Identified { naming, .. } => {
                let label = i18n::fmt_in(
                    locale,
                    Key::ReviewVoiceIn,
                    &[
                        ("name", &voice_label_in(locale, naming.speaker_id)),
                        ("title", &shown_title_in(locale, title)),
                    ],
                );
                naming.message_in(locale, &label)
            }
            Self::Dismissal { speaker, dismissed } => i18n::fmt_in(
                locale,
                if *dismissed {
                    Key::ReviewWasDismissed
                } else {
                    Key::ReviewRestored
                },
                &[("label", &label(*speaker))],
            ),
        }
    }

    fn action_result<T>(result: Result<T>, success: Key) -> Self {
        match result {
            Ok(_) => Self::Done(success),
            Err(error) => Self::published_action_warning(&error)
                .unwrap_or_else(|| Self::failed(Key::MeetingFailureAction, &error)),
        }
    }
    fn published_action_warning(error: &Error) -> Option<Self> {
        crate::views::actions::data::published_warning(error).map(Self::Attention)
    }
}

/// A queued banner can outlive the meeting. Keep the original display
/// operands, including literal names that happen to look like UI labels.
#[derive(Clone)]
pub(crate) struct MeetingWriteResult {
    pub title: Option<String>,
    notice: Notice,
    voice: Option<(SpeakerId, Option<PersonLabel>)>,
    refresh: Option<MeetingCause>,
}

impl MeetingWriteResult {
    pub fn text_in(&self, locale: Locale) -> String {
        self.notice.text_in(
            locale,
            self.title.as_deref(),
            self.voice.as_ref(),
            self.refresh.as_ref(),
        )
    }

    pub fn kind(&self) -> StatusKind {
        self.notice.kind()
    }

    pub fn details(&self) -> Option<&str> {
        match &self.notice {
            Notice::Recording(result) => result.details().map(|(details, _)| details),
            _ => None,
        }
    }
}

impl gpui::EventEmitter<MeetingWriteResult> for MeetingView {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SpeakerControl {
    Row,
    Name,
    Accept,
    Reject,
    Unconfirm,
    Review,
    More,
    Details,
}

const SPEAKER_CONTROLS: [SpeakerControl; 7] = [
    SpeakerControl::Name,
    SpeakerControl::Accept,
    SpeakerControl::Reject,
    SpeakerControl::Unconfirm,
    SpeakerControl::Review,
    SpeakerControl::More,
    SpeakerControl::Details,
];

struct SpeakerFocusReturn {
    opener: gpui::FocusHandle,
    speaker: SpeakerId,
    control: SpeakerControl,
    neighbours: [Option<SpeakerId>; 2],
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EditTarget {
    Title,
    Date,
    Notes,
    Bookmarks,
    Merge,
    Replace,
    Tags,
    Line(Vec<u32>),
    Action(String),
    LiveReview(u64),
    ReviewNote(String),
    Speaker(SpeakerId),
    Speakers,
    Processing,
    Recording,
}

/// "Dismissed — Undo" after "Can't tell" on the Speakers tab.
const UNDO_WINDOW: Duration =
    Duration::from_secs((broscribe_core::retention::DISMISS_GRACE.num_seconds() - 60) as u64);

struct UndoDismiss {
    speaker: SpeakerId,
    /// The speakers as read when dismissing.
    fence: SpeakerFence,
    /// The offer ends after [`UNDO_WINDOW`] unless a newer one replaced it.
    generation: u64,
}

enum Playable {
    File(PathBuf),
    NeedsCache,
    Nothing,
}

/// Which lines a choice from a transcript line's picker names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamingScope {
    /// Every line of the line's speaker: names the speaker
    /// ([`name_with_history`]).
    SpeakerLines,
    /// Only this line: an attribution overlay ([`attribute_line`]).
    ThisLine,
}

/// What an open picker names.
#[derive(Clone, Debug, PartialEq)]
enum NamingTarget {
    /// A speaker, from the Speakers tab.
    Speaker(SpeakerId),
    /// A transcript line, from the Transcript tab.
    Line {
        speaker: Option<SpeakerId>,
        segment_ids: Vec<u32>,
        /// Taken when the picker opened; "Only this line" writes against
        /// them, so a changed transcript is refused, never renamed blindly.
        fingerprints: Vec<SegmentFingerprint>,
        scope: NamingScope,
    },
}

impl NamingTarget {
    fn picker_label(&self, data: &MeetingData, locale: Locale) -> Option<String> {
        Some(match self {
            Self::Speaker(speaker) => {
                let row = data
                    .speakers
                    .iter()
                    .chain(&data.speakers_without_evidence)
                    .find(|row| row.id == *speaker)?;
                i18n::fmt_in(
                    locale,
                    Key::ReviewNameFor,
                    &[("voice", &row.label_in(locale))],
                )
            }
            // The first segment starts the line. Use the same snapshot as the write.
            Self::Line { fingerprints, .. } => i18n::fmt_in(
                locale,
                Key::MeetingVoiceNameForLine,
                &[(
                    "time",
                    &spoken_position_in(locale, fingerprints.first()?.start),
                )],
            ),
        })
    }
}

/// The picker open on one speaker or line; a choice names that target.
struct NamingSession {
    target: NamingTarget,
    speaker_anchor: Option<ElementId>,
    /// The review card's speaker revision when the picker opened.
    conflict_revision: Option<String>,
    /// The meeting's speakers when the picker opened: a reanalysis may give
    /// the speaker number to another voice, a regrouping may show it as
    /// another speaker.
    fence: SpeakerFence,
    generation: u64,
    picker: Entity<PersonPicker>,
    popover: Option<crate::ui::naming_popover::NamingPopover>,
    _subscription: Subscription,
}

impl NamingSession {
    fn speaker(&self) -> Option<SpeakerId> {
        match &self.target {
            NamingTarget::Speaker(speaker) => Some(*speaker),
            NamingTarget::Line { speaker, .. } => *speaker,
        }
    }

    fn line(&self) -> Option<&[u32]> {
        match &self.target {
            NamingTarget::Line { segment_ids, .. } => Some(segment_ids),
            NamingTarget::Speaker(_) => None,
        }
    }
}

/// Key of a speaker's sample in [`MeetingView::samples`].
fn sample_key(speaker: SpeakerId) -> SharedString {
    format!("speaker-{speaker}").into()
}

struct VoiceReviewFocus {
    row: gpui::FocusHandle,
    naming: gpui::FocusHandle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReferenceVoiceOrigin {
    Card(SpeakerId),
    Speaker(SpeakerId),
}

struct SpeakerNaming {
    speaker_id: SpeakerId,
    choice: PersonChoice,
    fence: SpeakerFence,
    proposal: Option<PersonId>,
    conflict_revision: Option<String>,
    picker_generation: Option<u64>,
    line: Option<Vec<u32>>,
}

fn voice_review_naming_id(speaker: SpeakerId) -> (&'static str, usize) {
    ("voice-review-other", speaker.number() as usize)
}

fn voice_review_line_key(speaker: SpeakerId, segment_id: u32) -> SharedString {
    format!("{VOICE_REVIEW_LINE_PREFIX}{speaker}-{segment_id}").into()
}

fn parse_voice_review_line_key(key: &str) -> Option<(SpeakerId, u32)> {
    let rest = key.strip_prefix(VOICE_REVIEW_LINE_PREFIX)?;
    let (speaker, segment) = rest.rsplit_once('-')?;
    Some((SpeakerId::parse(speaker).ok()?, segment.parse().ok()?))
}

const VOICE_REVIEW_LINE_PREFIX: &str = "voice-review-line-";

/// Playable disputed lines a voice card offers: when there is a candidate,
/// the first playable line naming someone else (or any playable line when
/// ruled out); when there is no candidate (the user's own lines disagree),
/// the first playable line per distinct person.
fn disputed_voice_play_lines(
    conflict: &ops::IdentityConflict,
) -> Vec<(u32, &PersonId, std::ops::Range<f64>)> {
    let playable = conflict.lines.iter().filter(|line| {
        (conflict.rejected || conflict.candidate.as_ref() != Some(&line.person_id))
            && line.start.is_finite()
            && line.end.is_finite()
            && line.start >= 0.
            && line.end > line.start
    });
    if conflict.candidate.is_some() {
        return playable
            .take(1)
            .map(|line| (line.segment_id, &line.person_id, line.start..line.end))
            .collect();
    }
    let mut seen = BTreeSet::new();
    playable
        .filter(|line| seen.insert(&line.person_id))
        .map(|line| (line.segment_id, &line.person_id, line.start..line.end))
        .collect()
}

fn disputed_voice_lines(
    conflict: &ops::IdentityConflict,
) -> impl Iterator<Item = (u32, std::ops::Range<f64>)> + '_ {
    conflict
        .lines
        .iter()
        .filter(|line| conflict.rejected || conflict.candidate.as_ref() != Some(&line.person_id))
        .map(|line| (line.segment_id, line.start..line.end))
}

/// The player key of a live decision's stretch of the recording.
fn live_review_key(decision: u64) -> SharedString {
    format!("live-review-{decision}").into()
}

/// The player key of a person's known voice ([`MeetingData::reference_voices`]).
fn reference_voice_key(person: &PersonId) -> SharedString {
    format!("{REFERENCE_VOICE_PREFIX}{person}").into()
}

const REFERENCE_VOICE_PREFIX: &str = "reference-voice-";

/// The voice samples of the speaker shown as `speaker` (`ops::sample_clips`,
/// rank order); empty before the meeting loads.
fn speaker_clips(data: Option<&MeetingData>, speaker: SpeakerId) -> &[SampleClip] {
    data.and_then(|d| d.speakers.iter().find(|row| row.id == speaker))
        .map(|row| row.samples.as_slice())
        .unwrap_or_default()
}

fn samples_of(view: &mut MeetingView) -> &mut SamplePlayback {
    &mut view.samples
}

/// Whether the picker's target is still what the meeting shows: same
/// speakers (namespace and grouping), and its speaker or its line (same
/// segments) still there.
fn naming_still_valid(session: &NamingSession, data: &MeetingData) -> bool {
    session.fence == SpeakerFence::of(&data.meeting)
        && match &session.target {
            NamingTarget::Speaker(speaker) => {
                if let Some(revision) = &session.conflict_revision {
                    visible_conflict(&data.meeting, *speaker).is_some()
                        && ops::check_speaker_revision(&data.meeting, *speaker, revision).is_ok()
                } else {
                    data.speakers
                        .iter()
                        .chain(&data.speakers_without_evidence)
                        .any(|row| row.id == *speaker)
                }
            }
            NamingTarget::Line { segment_ids, .. } => data
                .lines
                .iter()
                .any(|line| line.segment_ids == *segment_ids),
        }
}

pub struct MeetingView {
    state: Entity<AppState>,
    embedded: bool,
    setup_tips: [Option<bool>; 2],
    word_tip_model: Option<(String, Option<bool>)>,
    meeting_id: MeetingId,
    data: Option<MeetingData>,
    load_error: Option<Error>,
    meeting_not_found: bool,
    header_narrow: bool,
    recording_options_open: bool,
    recording_confirmation_fence: Option<String>,
    recording_retention_focus: gpui::FocusHandle,
    recording_retention_close: gpui::FocusHandle,
    recording_retention: kit::KitPopover,
    recording_retention_more: kit::KitPopover,
    stacked: bool,
    content_size: Option<gpui::Size<gpui::Pixels>>,
    /// Whether both panes were on screen. The first frame only guesses the
    /// layout from the window, before the page itself is measured.
    shown_wide: bool,
    page_start_focus: gpui::FocusHandle,
    about_focus: gpui::FocusHandle,
    voices_notice_focus: gpui::FocusHandle,
    voice_chip_focus: HashMap<SpeakerId, gpui::FocusHandle>,
    participant_focus: HashMap<PersonId, gpui::FocusHandle>,
    about_width: gpui::Pixels,
    about_section_focus: [gpui::FocusHandle; 8],
    details_delete_focus: gpui::FocusHandle,
    about_expansion: about::Expansion,
    participants_expanded: bool,
    job_display: header::JobDisplay,
    last_neighbours: [Option<MeetingId>; 2],
    load_generation: u64,
    /// True from when a full reload begins until its generation finishes in
    /// `apply_load`, preventing a subsequent meetings-only notification from
    /// cancelling the in-flight full reload with an `IndexMetadataOnly` probe.
    full_reload_pending: bool,
    seen_meetings_revision: u64,
    seen_people_revision: u64,
    seen_short_voice_settings: (f64, String, Option<Thresholds>),
    seen_jobs_completed: u64,
    tab: MeetingTab,
    /// The player opens the recording itself (else the cache is used).
    native: bool,
    /// The recording (by SHA-256) the player refused to play faithfully
    /// ([`PLAYBACK_NEEDS_CACHE`]): it plays from the cache from then on.
    needs_cache: Option<String>,
    playback: PlaybackStatus,
    player_owner: Option<u64>,
    tick: Option<Task<()>>,
    ticking: bool,
    slider: Option<(Entity<SliderState>, f32, Subscription)>,
    scrub: Option<f64>,
    scrub_generation: u64,
    transcript_list: ListState,
    /// Set when the view itself positions the transcript (restoring a
    /// place, following playback, jumping to a match or a section): that
    /// frame's position is the view's, and the kit's reveal leaves it.
    transcript_placed: std::cell::Cell<bool>,
    transcript_rows: Vec<gpui::FocusHandle>,
    transcript_entries: Vec<saved_transcript::Entry>,
    transcript_line_rows: Vec<Option<usize>>,
    transcript_speaker: String,
    timeline: Vec<saved_transcript::Marker>,
    live_review_segments: BTreeMap<u64, Vec<u32>>,
    transcript_rem: gpui::Pixels,
    transcript_hinted_width: Option<gpui::Pixels>,
    transcript_row_builds: saved_transcript::RowBuildCount,
    following_transcript: bool,
    playback_away: bool,
    playback_away_row: Option<usize>,
    transcript_invalidated: bool,
    detail_focus: gpui::FocusHandle,
    transcript_cursor: Option<usize>,
    transcript_menu: Option<kit::RowPopup>,
    transcript_copy_status: Option<saved_transcript::CopyStatus>,
    line_clip: Option<saved_transcript::LineClipState>,
    line_clip_generation: u64,
    clip_focus: gpui::FocusHandle,
    line_edit: Option<saved_transcript::LineEdit>,
    transcript_edit_generation: u64,
    vector_refresh_failed: Option<MeetingCause>,
    vector_refresh_retrying: bool,
    /// `(segment_id, should_focus_row)`: maps the split result row for notice
    /// migration and (only when `should_focus_row` is true) keyboard focus.
    pending_focus_segment: Option<(u32, bool)>,
    library_match: Option<(u32, Vec<String>)>,
    pending_library_match: Option<bool>,
    pending_library_command: Option<crate::views::library::RowCommand>,
    pending_generated: Option<MeetingTab>,
    pending_time: Option<(f64, Option<SpeakerId>)>,
    find_input: Entity<InputState>,
    find_open: bool,
    find_hits: Vec<usize>,
    find_index: Option<usize>,
    find_query: String,
    find_debounce: Option<Task<()>>,
    replace_input: Entity<InputState>,
    replace_whole_words: bool,
    replacement: ops::TextReplacement,
    restore_place: Option<crate::state::MeetingPlace>,
    choose_initial_tab: bool,
    new_review_notes: usize,
    review_announcement: usize,
    review_focus: gpui::FocusHandle,
    voice_review_focus: HashMap<SpeakerId, VoiceReviewFocus>,
    voice_review_edit: Option<SpeakerId>,
    voice_review_status: std::collections::HashSet<SpeakerId>,
    next_write_from_voice_review: bool,
    reference_voice_origin: Option<ReferenceVoiceOrigin>,
    live_row_focus: HashMap<u64, gpui::FocusHandle>,
    live_first_focus: HashMap<u64, gpui::FocusHandle>,
    settled_live_focus: Option<(u64, Option<u64>)>,
    reviewed_line: Option<u32>,
    /// Summary, Decisions and Actions (one scroll area).
    enrichment_scroll: ScrollHandle,
    translation: translation::Reading,
    follow_up_open: bool,
    created_reminders: Vec<follow_up::CreatedReminder>,
    bookmark_dialog: Option<gpui::component::dialog::DialogId>,
    notes: document::Notes,
    rail_scroll: ScrollHandle,
    rail_focus: gpui::FocusHandle,
    action_sort_focus: gpui::FocusHandle,
    primary_tab: MeetingTab,
    pending_merge: Option<(Vec<u32>, ops::MergeLinesSpec)>,
    merge_focus: gpui::FocusHandle,
    merge_group_focus: gpui::FocusHandle,
    tag_input: Entity<InputState>,
    tag_open: bool,
    tag_choice: Option<usize>,
    add_tag_focus: gpui::FocusHandle,
    title_focus: gpui::FocusHandle,
    rename_form_focus: gpui::FocusHandle,
    rename_save_focus: gpui::FocusHandle,
    rename_opener: Option<gpui::FocusHandle>,
    /// The open date field of an imported meeting.
    date_edit: Option<(Entity<kit::DateField>, gpui::Subscription)>,
    date_form_focus: gpui::FocusHandle,
    tag_focus: HashMap<String, gpui::FocusHandle>,
    overview: overview::Overview,
    speaker_focus: HashMap<(SpeakerId, SpeakerControl), gpui::FocusHandle>,
    speaker_list_focus: gpui::FocusHandle,
    speaker_disclosure_focus: gpui::FocusHandle,
    speaker_focus_return: Option<SpeakerFocusReturn>,
    naming: Option<NamingSession>,
    /// Bumped by every naming start and end; a picker's choice only counts
    /// while its session is current.
    naming_generation: u64,
    /// The speaker row whose "Merge into…" list is open.
    selected_speaker: Option<SpeakerId>,
    show_speakers_without_evidence: bool,
    speaker_rows_bounds: ScrollHandle,
    speaker_details: Option<(SpeakerId, kit::KitPopover)>,
    speaker_menu: Option<speakers::OpenSpeakerMenu>,
    speaker_recheck_dismissed: Option<speakers::RecheckRevision>,
    /// A library write in flight and feedback retained beside each control.
    busy: Option<(EditTarget, Key)>,
    edit_status: HashMap<EditTarget, Notice>,
    last_edit: Option<EditTarget>,
    /// Undo offered for the last "Can't tell".
    undo: Option<UndoDismiss>,
    undo_edits: Vec<history::Step>,
    redo_edits: Vec<history::Step>,
    undo_generation: u64,
    /// Speaker samples (Speakers tab); one owner of the player at a time
    /// with the playback bar.
    samples: SamplePlayback,
    /// The speaker whose samples are current and their clip.
    sample_cursor: SampleCursor,
    activity_cursor: Option<(SpeakerId, usize)>,
    generate: Entity<GeneratePanel>,
    templates: Entity<TemplatesTab>,
    /// The Export… form while open.
    export: Option<(Entity<ExportForm>, Subscription)>,
    export_focus: gpui::FocusHandle,
    follow_up_focus: gpui::FocusHandle,
    export_result: Option<PathBuf>,
    /// The title field while renaming.
    rename: Option<(Entity<InputState>, Subscription)>,
    /// The "Delete meeting" confirmation while open.
    delete: Option<(Entity<DeleteMeetingPrompt>, Subscription)>,
    delete_focus: gpui::FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl MeetingView {
    pub(crate) fn detail_focus(&self) -> &gpui::FocusHandle {
        self.active_transcript_row()
            .filter(|_| self.transcript_visible())
            .map_or(&self.detail_focus, |ix| &self.transcript_rows[ix])
    }

    fn saved_title(&self) -> Option<&str> {
        self.data.as_ref()?.meeting.title.as_deref()
    }

    pub(crate) fn window_title(&self, cx: &App) -> String {
        shown_title_in(i18n::locale(cx), self.saved_title())
    }

    pub(crate) fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    pub fn new(
        state: Entity<AppState>,
        meeting_id: MeetingId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let tag_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::t(Key::MeetingHeaderAddTag, cx))
        });
        let generate = cx.new(|cx| {
            GeneratePanel::new(
                state.clone(),
                meeting_id.clone(),
                GenerationTarget::Summary,
                window,
                cx,
            )
        });
        let templates = cx.new(|_| TemplatesTab::new(state.clone(), meeting_id.clone()).embedded());
        let find_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::MeetingTranscriptFindInTranscript, cx))
        });
        let replace_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::t(Key::MeetingReplaceWith, cx))
        });
        let shown_token = state.update(cx, |s, _| {
            s.meeting_view_shown(meeting_id.clone(), window.window_handle())
        });
        document::track_notes(&state, shown_token, cx);
        let restore_place = state.read(cx).meeting_place(&meeting_id);
        let subscriptions = vec![
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this, window, cx| {
                let mut update = |input: &Entity<InputState>, key| {
                    input.update(cx, |input, cx| {
                        input.set_placeholder(i18n::t(key, cx), window, cx)
                    });
                };
                update(&this.find_input, Key::MeetingTranscriptFindInTranscript);
                update(&this.replace_input, Key::MeetingReplaceWith);
                update(&this.tag_input, Key::MeetingHeaderAddTag);
                if let Some((input, _)) = &this.rename {
                    update(input, Key::MeetingHeaderTitle);
                }
                if let Some((field, _)) = &this.date_edit {
                    let name = i18n::t(Key::ImportDate, cx);
                    field.update(cx, |field, cx| field.relabel(name, name, cx));
                }
                if let Some(edit) = this
                    .line_edit
                    .as_ref()
                    .and_then(saved_transcript::LineEdit::text)
                {
                    edit.textarea.update(cx, |input, cx| {
                        input.set_placeholder(i18n::t(Key::MeetingLineText, cx), window, cx);
                    });
                }
                this.relabel_action_editor(cx);
                if let Some(data) = &this.data {
                    let locale = i18n::locale(cx);
                    this.overview.update(data, locale);
                    if let Some(session) = &this.naming
                        && let Some(label) = session.target.picker_label(data, locale)
                    {
                        session
                            .picker
                            .update(cx, |picker, cx| picker.set_label(label, cx));
                    }
                }
                if this.find_open {
                    this.update_find(cx);
                } else {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&find_input, window, |this, _, event, _, cx| match event {
                InputEvent::Change => this.schedule_find(cx),
                InputEvent::PressEnter { shift, .. } => this.step_find(!shift, cx),
                _ => {}
            }),
            cx.subscribe(&replace_input, |this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.update_replacement(cx);
                    cx.notify();
                }
            }),
            cx.observe_in(&state, window, |this, _, window, cx| {
                this.state_changed(window, cx)
            }),
            cx.observe_in(
                &state.read(cx).activity().clone(),
                window,
                |this, _, window, cx| this.state_changed(window, cx),
            ),
            cx.observe(
                &state.read(cx).model_catalog().clone(),
                |this, catalog, cx| {
                    let catalog = catalog.read(cx);
                    if !catalog.loaded() || catalog.error().is_some() {
                        return;
                    }
                    if let Some((model, result @ None)) = &mut this.word_tip_model {
                        let accepts_words = catalog
                            .list()
                            .rows
                            .iter()
                            .any(|row| row.id == *model && row.accepts_hotwords == Some(true));
                        *result = Some(accepts_words);
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(&state, window, |this, _, event, window, cx| {
                if matches!(event, crate::state::AppEvent::LibraryChanged(changes)
                    if changes.pending && !changes.affects_meetings())
                {
                    this.reload(window, cx);
                }
            }),
            cx.subscribe_in(
                &tag_input,
                window,
                |this, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::PressEnter { .. } => this.submit_tag(window, cx),
                    InputEvent::Change => {
                        this.tag_choice = None;
                        cx.notify();
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &generate,
                window,
                |this, _, ev: &GenerateEvent, window, cx| match ev {
                    GenerateEvent::Finished => this.reload(window, cx),
                    GenerateEvent::CopySummary => this.copy_summary(cx),
                    GenerateEvent::CatalogChanged => {}
                },
            ),
            cx.subscribe_in(
                &templates,
                window,
                |this, _, ev: &GenerateEvent, window, cx| match ev {
                    GenerateEvent::Finished => this.reload(window, cx),
                    GenerateEvent::CopySummary | GenerateEvent::CatalogChanged => {}
                },
            ),
            // Playback this view started ends with it; the app no longer
            // counts it as shown.
            cx.on_release(move |this, cx| {
                // A deleted meeting keeps nothing.
                if this.state.read(cx).meeting_view_active(shown_token) {
                    this.keep_line_draft(cx);
                }
                let place = crate::state::MeetingPlace {
                    notes_draft: this.notes.draft(this.state.read(cx).library().root(), cx),
                    // The rail sits beside the main tab in a wide window.
                    tab: if this.tab == MeetingTab::Speakers && !this.stacked {
                        this.primary_tab
                    } else {
                        this.tab
                    },
                    playback_s: this.playback.position_s,
                    transcript: this.transcript_scroll_top(),
                    overview: this.enrichment_scroll.offset(),
                };
                this.stop_owned_playback(cx);
                this.samples.stop(&this.state, cx);
                this.state.update(cx, |s, _| {
                    s.meeting_view_hidden(shown_token, this.notes.initialized().then_some(place));
                });
            }),
        ];
        let (meetings_revision, people_revision, voice_settings, completed) = {
            let s = state.read(cx);
            (
                s.meetings_revision(),
                s.people_revision(),
                short_voice_settings(s.config()),
                s.jobs().completed,
            )
        };
        let recording_retention_focus = cx.focus_handle();
        let delete_focus = cx.focus_handle();
        let mut this = Self {
            state,
            embedded: false,
            setup_tips: [None; 2],
            word_tip_model: None,
            meeting_id,
            data: None,
            load_error: None,
            meeting_not_found: false,
            header_narrow: window.viewport_size().width < window.rem_size() * 40.,
            recording_options_open: false,
            recording_confirmation_fence: None,
            recording_retention: kit::KitPopover::new(recording_retention_focus.clone(), cx)
                .width(rems(22.))
                .keyboard_scroll()
                .contain_focus(),
            recording_retention_more: kit::KitPopover::new(delete_focus.clone(), cx)
                .width(rems(22.))
                .align_end()
                .keyboard_scroll()
                .contain_focus(),
            recording_retention_focus,
            recording_retention_close: cx.focus_handle(),
            stacked: false,
            content_size: None,
            shown_wide: false,
            page_start_focus: cx.focus_handle(),
            about_focus: cx.focus_handle(),
            voices_notice_focus: cx.focus_handle(),
            voice_chip_focus: HashMap::new(),
            participant_focus: HashMap::new(),
            about_width: px(0.),
            about_section_focus: std::array::from_fn(|_| cx.focus_handle()),
            details_delete_focus: cx.focus_handle(),
            about_expansion: about::Expansion::default(),
            participants_expanded: false,
            job_display: header::JobDisplay::default(),
            last_neighbours: [None, None],
            load_generation: 0,
            full_reload_pending: false,
            seen_meetings_revision: meetings_revision,
            seen_people_revision: people_revision,
            seen_short_voice_settings: voice_settings,
            seen_jobs_completed: completed,
            tab: restore_place
                .as_ref()
                .map_or(MeetingTab::Transcript, |place| place.tab),
            native: false,
            needs_cache: None,
            playback: PlaybackStatus::default(),
            player_owner: None,
            tick: None,
            ticking: false,
            slider: None,
            scrub: None,
            scrub_generation: 0,
            transcript_list: Self::new_transcript_list(cx),
            transcript_placed: std::cell::Cell::new(false),
            transcript_rows: Vec::new(),
            transcript_entries: Vec::new(),
            transcript_line_rows: Vec::new(),
            transcript_speaker: String::new(),
            timeline: Vec::new(),
            live_review_segments: BTreeMap::new(),
            transcript_rem: window.rem_size(),
            transcript_hinted_width: None,
            transcript_row_builds: saved_transcript::RowBuildCount::default(),
            following_transcript: true,
            playback_away: false,
            playback_away_row: None,
            transcript_invalidated: false,
            transcript_menu: None,
            transcript_copy_status: None,
            line_clip: None,
            line_clip_generation: 0,
            clip_focus: cx.focus_handle(),
            line_edit: None,
            transcript_edit_generation: 0,
            vector_refresh_failed: None,
            vector_refresh_retrying: false,
            pending_focus_segment: None,
            detail_focus: cx.focus_handle(),
            transcript_cursor: None,
            library_match: None,
            pending_library_match: None,
            pending_library_command: None,
            pending_generated: None,
            pending_time: None,
            find_input,
            find_open: false,
            find_hits: Vec::new(),
            find_index: None,
            find_query: String::new(),
            replace_input,
            replace_whole_words: true,
            replacement: Default::default(),
            find_debounce: None,
            choose_initial_tab: restore_place.is_none(),
            restore_place,
            new_review_notes: 0,
            review_announcement: 0,
            review_focus: cx.focus_handle(),
            voice_review_focus: HashMap::new(),
            voice_review_edit: None,
            voice_review_status: std::collections::HashSet::new(),
            next_write_from_voice_review: false,
            reference_voice_origin: None,
            live_row_focus: HashMap::new(),
            live_first_focus: HashMap::new(),
            settled_live_focus: None,
            reviewed_line: None,
            enrichment_scroll: ScrollHandle::new(),
            translation: translation::Reading::default(),
            follow_up_open: false,
            created_reminders: Vec::new(),
            bookmark_dialog: None,
            notes: document::Notes::new(window, cx),
            rail_scroll: ScrollHandle::new(),
            rail_focus: cx.focus_handle(),
            action_sort_focus: cx.focus_handle(),
            primary_tab: MeetingTab::Transcript,
            pending_merge: None,
            merge_focus: cx.focus_handle(),
            merge_group_focus: cx.focus_handle(),
            tag_input,
            tag_open: false,
            tag_choice: None,
            add_tag_focus: cx.focus_handle(),
            title_focus: cx.focus_handle(),
            rename_form_focus: cx.focus_handle(),
            rename_save_focus: cx.focus_handle(),
            rename_opener: None,
            date_edit: None,
            date_form_focus: cx.focus_handle(),
            tag_focus: HashMap::new(),
            overview: overview::Overview::default(),
            speaker_focus: HashMap::new(),
            speaker_list_focus: cx.focus_handle(),
            speaker_disclosure_focus: cx.focus_handle(),
            speaker_focus_return: None,
            naming: None,
            naming_generation: 0,
            selected_speaker: None,
            show_speakers_without_evidence: false,
            speaker_rows_bounds: ScrollHandle::new(),
            speaker_details: None,
            speaker_menu: None,
            speaker_recheck_dismissed: None,
            busy: None,
            edit_status: HashMap::new(),
            last_edit: None,
            samples: SamplePlayback::default(),
            sample_cursor: SampleCursor::default(),
            activity_cursor: None,
            undo: None,
            undo_edits: Vec::new(),
            redo_edits: Vec::new(),
            undo_generation: 0,
            generate,
            templates,
            export: None,
            export_focus: cx.focus_handle(),
            follow_up_focus: cx.focus_handle(),
            export_result: None,
            rename: None,
            delete: None,
            delete_focus,
            _subscriptions: subscriptions,
        };
        this.reload(window, cx);
        this
    }

    #[cfg(test)]
    fn text_edit_textarea(&self) -> Entity<gpui::component::input::TextareaState> {
        self.line_edit
            .as_ref()
            .unwrap()
            .text()
            .unwrap()
            .textarea
            .clone()
    }

    pub fn meeting_id(&self) -> &MeetingId {
        &self.meeting_id
    }

    pub fn data(&self) -> Option<&MeetingData> {
        self.data.as_ref()
    }

    pub(crate) fn meeting_dir(&self) -> Option<&Path> {
        self.data.as_ref().and_then(|d| d.meeting_dir.as_deref())
    }

    pub(crate) fn write_in_flight(&self) -> bool {
        self.busy.is_some()
    }

    pub(crate) fn recording_confirmation_fence(&self) -> Option<&str> {
        self.recording_confirmation_fence.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn set_recording_confirmation_test_busy(
        &mut self,
        busy: bool,
        cx: &mut Context<Self>,
    ) {
        self.busy = busy.then_some((EditTarget::Tags, Key::MeetingWaitSave));
        cx.notify();
    }

    pub(crate) fn dialog_open(&self) -> bool {
        self.follow_up_open
            || self.bookmark_dialog.is_some()
            || self.export.is_some()
            || self.delete.is_some()
            || self.recording_options_open
    }

    pub(crate) fn menu_state_for_focus(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<MeetingMenuState> {
        let mut state = self.menu_state(cx)?;
        state.copy_line = self.focused_transcript_row(window).is_some();
        let focused =
            |input: &Entity<InputState>| input.read(cx).focus_handle(cx).is_focused(window);
        state.typing = self
            .rename
            .as_ref()
            .is_some_and(|(input, _)| focused(input))
            || self
                .notes
                .input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || (self.tag_open && focused(&self.tag_input))
            || self.find_focused(window, cx)
            || self
                .line_edit
                .as_ref()
                .and_then(saved_transcript::LineEdit::text)
                .is_some_and(|edit| edit.textarea.read(cx).focus_handle(cx).is_focused(window));
        if state.typing || !self.detail_focus.contains_focused(window, cx) {
            state.undo = None;
            state.redo = None;
        }
        Some(state)
    }

    pub(crate) fn menu_state(&self, cx: &App) -> Option<MeetingMenuState> {
        let data = self.data.as_ref()?;
        Some(MeetingMenuState {
            find_matches: self.find_open && !self.find_hits.is_empty(),
            copy_line: false,
            audio: matches!(data.audio, AudioSource::Available { .. }),
            playing: self.playback.playing,
            has_lines: !data.lines.is_empty(),
            undo: self.undo_edits.last().map(history::Step::menu_step),
            redo: self.redo_edits.last().map(history::Step::menu_step),
            typing: false,
            summary: data.meeting.enrichment.is_some(),
            transcribe_block: self.transcribe_again_unavailable(data),
            name_voices_block: Self::name_voices_unavailable(data),
            recording_kept: recording_actions::is_kept(data),
            recording_keep_reason: self.recording_keep_reason(data, cx),
            has_neighbour: data.neighbours.each_ref().map(Option::is_some),
        })
    }

    pub(crate) fn apply_menu_history(
        &mut self,
        redo: bool,
        id: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let current = self
            .menu_state_for_focus(window, cx)
            .and_then(|state| if redo { state.redo } else { state.undo });
        if self.dialog_open() || current.is_none_or(|step| step.id != id) {
            return false;
        }
        self.replay_edit(redo, window, cx);
        true
    }

    fn transcribe_again_unavailable(&self, data: &MeetingData) -> Option<crate::i18n::Key> {
        use crate::i18n::Key;
        if !matches!(data.audio, AudioSource::Available { .. }) {
            return Some(Key::MenuReasonRecordingRequired);
        }
        match data.processing_job {
            Some(header::HeaderJob::Running) => Some(Key::MenuReasonMeetingProcessing),
            Some(header::HeaderJob::Waiting(_)) => Some(Key::MenuReasonMeetingWaiting),
            None if self.busy.is_some() => Some(Key::MenuReasonMeetingBusy),
            None => None,
        }
    }

    fn name_voices_unavailable(data: &MeetingData) -> Option<crate::i18n::Key> {
        use crate::i18n::Key;
        match &data.voice_review {
            Ok(review) if !review.needs_names.is_empty() => None,
            Ok(_) => Some(Key::MenuReasonNoVoicesWaiting),
            Err(_) => Some(Key::MenuReasonVoicesCheckFailed),
        }
    }

    pub(crate) fn identify_meeting_voices(&self, cx: &mut Context<Self>) {
        if self
            .data
            .as_ref()
            .is_some_and(|data| Self::name_voices_unavailable(data).is_none())
        {
            self.state.update(cx, |state, cx| {
                state.open_identify(Some(self.meeting_id.clone()), cx)
            });
        }
    }

    pub(crate) fn neighbours(&self) -> [Option<MeetingId>; 2] {
        if self.delete.is_none()
            && let Some(data) = &self.data
        {
            data.neighbours.clone()
        } else {
            self.last_neighbours.clone()
        }
    }

    pub(crate) fn open_neighbour(&self, next: bool, cx: &mut Context<Self>) {
        if let Some(id) = self
            .data
            .as_ref()
            .and_then(|data| data.neighbours[usize::from(next)].clone())
        {
            self.state
                .update(cx, |state, cx| state.open_meeting(id, cx));
        }
    }

    pub(crate) fn reveal_recording(&self, cx: &App) {
        if let Some(MeetingData {
            audio: AudioSource::Available { path, .. },
            ..
        }) = &self.data
        {
            super::export::reveal_file(path, cx);
        }
    }

    pub(crate) fn seek_relative(
        &mut self,
        seconds: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(data) = &self.data
            && matches!(data.audio, AudioSource::Available { .. })
        {
            self.seek(
                (self.playback.position_s + seconds).clamp(0., data.meeting.duration_s.max(0.)),
                window,
                cx,
            );
        }
    }

    pub(crate) fn show_summary_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_tab(MeetingTab::Overview, cx);
        self.reveal_about(about::Section::Summary);
        self.generate
            .update(cx, |panel, cx| panel.show_options(window, cx));
    }

    pub(crate) fn copy_summary(&mut self, cx: &mut Context<Self>) {
        use broscribe_core::export::{ExportFormat, ExportSection, render_export};
        if let Some(data) = &self.data
            && data.meeting.enrichment.is_some()
            && let Ok(doc) = render_export(
                &data.meeting,
                &data.people,
                &[
                    ExportSection::Summary,
                    ExportSection::Decisions,
                    ExportSection::Actions,
                ],
                ExportFormat::Markdown,
                true,
            )
        {
            cx.write_to_clipboard(ClipboardItem::new_string(doc.content));
            self.generate
                .update(cx, |panel, cx| panel.summary_copied(cx));
        }
    }

    pub fn playback(&self) -> &PlaybackStatus {
        &self.playback
    }

    pub fn tab(&self) -> MeetingTab {
        self.tab
    }

    /// Whether the transcript is on screen. A wide window keeps the main tab
    /// beside the Speakers rail, whichever of the two was used last.
    fn transcript_visible(&self) -> bool {
        self.tab == MeetingTab::Transcript
            || (!self.stacked && self.primary_tab == MeetingTab::Transcript)
    }

    /// Whether the Speakers rail is on screen.
    fn speakers_visible(&self) -> bool {
        !self.stacked || self.tab == MeetingTab::Speakers
    }

    fn visible_tabs(&self) -> &'static [(MeetingTab, Key)] {
        if self.stacked {
            &MEETING_TABS
        } else {
            &MEETING_TABS[..3]
        }
    }

    fn selected_tab(&self) -> usize {
        let current = if self.stacked {
            self.tab
        } else {
            self.primary_tab
        };
        self.visible_tabs()
            .iter()
            .position(|(tab, _)| *tab == current)
            .unwrap_or_default()
    }

    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = self.visible_tabs();
        let step = if forward { 1 } else { tabs.len() - 1 };
        let section = tabs[(self.selected_tab() + step) % tabs.len()].0;
        self.set_tab(section, cx);
        self.focus_tab(section, window, cx);
    }

    fn focus_tab(&mut self, tab: MeetingTab, window: &mut Window, cx: &mut Context<Self>) {
        match tab {
            MeetingTab::Transcript => {
                if let Some(row) = self.active_transcript_row() {
                    self.select_entry(row, window, cx);
                } else if self.stacked {
                    self.place_transcript().scroll_to_reveal_item(0);
                }
            }
            MeetingTab::Notes => self.notes.input.read(cx).focus_handle(cx).focus(window, cx),
            MeetingTab::Overview => self.focus_about(about::Section::Summary, window, cx),
            MeetingTab::Speakers => self.focus_about(about::Section::Speakers, window, cx),
            MeetingTab::Templates => self.focus_about(about::Section::Templates, window, cx),
        }
    }

    pub fn set_tab(&mut self, tab: MeetingTab, cx: &mut Context<Self>) {
        self.choose_initial_tab = false;
        match tab {
            MeetingTab::Templates => self.primary_tab = MeetingTab::Overview,
            MeetingTab::Speakers => {}
            _ => self.primary_tab = tab,
        }
        match tab {
            MeetingTab::Overview => self.about_expansion.open(about::Section::Summary),
            MeetingTab::Speakers => self.about_expansion.open(about::Section::Speakers),
            MeetingTab::Templates => self.about_expansion.open(about::Section::Templates),
            MeetingTab::Transcript | MeetingTab::Notes => {}
        }
        if self.tab != tab {
            if matches!(tab, MeetingTab::Overview | MeetingTab::Speakers) {
                self.new_review_notes = 0;
            }
            self.tab = tab;
            if tab != MeetingTab::Speakers {
                self.speaker_details = None;
            }
            self.speaker_menu = None;
            // Pickers live on the tab they were opened from.
            self.end_naming(cx);
            if !self.transcript_visible() {
                self.close_merge(cx);
                if self.line_edit.is_some() {
                    self.keep_line_draft(cx);
                    self.clear_line_edit(cx);
                }
            }
            if self.samples.active().is_some() {
                self.samples.stop(&self.state, cx);
            }
        }
        self.sync_about_visibility(cx);
        cx.notify();
    }

    /// The generation panel of the enrichment tabs.
    #[cfg(test)]
    pub(crate) fn generate_panel(&self) -> &Entity<GeneratePanel> {
        &self.generate
    }

    /// The scroll position of the Summary, Decisions and Actions tabs.
    #[cfg(test)]
    pub(crate) fn enrichment_scroll(&self) -> &ScrollHandle {
        &self.enrichment_scroll
    }

    /// The Templates tab.
    #[cfg(test)]
    pub(crate) fn templates_tab(&self) -> &Entity<TemplatesTab> {
        &self.templates
    }

    /// The Export… form, while open.
    #[cfg(test)]
    pub(crate) fn export_form(&self) -> Option<&Entity<ExportForm>> {
        self.export.as_ref().map(|(form, _)| form)
    }

    pub(crate) fn present_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opener = if self.header_narrow {
            self.delete_focus.clone()
        } else {
            self.export_focus.clone()
        };
        self.present_export_from(opener, window, cx);
    }

    fn present_export_from(
        &mut self,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.export.is_some()
            || self.delete.is_some()
            || window.root::<gpui::component::Root>().flatten().is_none()
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some(data) = &self.data else { return };
        self.export_result = None;
        let title = self.saved_title().map(str::to_owned);
        let state = self.state.clone();
        let meeting = data.meeting.clone();
        let form = cx.new(|_| ExportForm::new(state, meeting));
        let close_opener = opener.clone();
        let sub = cx.subscribe_in(
            &form,
            window,
            move |view, _, ev: &ExportEvent, window, cx| {
                if matches!(ev, ExportEvent::NotesChanged) {
                    return view.reload(window, cx);
                }
                if let ExportEvent::Saved(path) = ev {
                    view.export_result = Some(path.clone());
                }
                view.export = None;
                window.close_dialog(cx);
                close_opener.focus(window, cx);
                cx.notify();
            },
        );
        self.export = Some((form.clone(), sub));
        let meeting = cx.weak_entity();
        let cancel = form.downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            // BroScribe's dialogs stand on the popover ground, not the desk.
            let dialog = dialog.bg(cx.theme().popover);
            let meeting = meeting.clone();
            let cancel = cancel.clone();
            let opener = opener.clone();
            let heading = i18n::t(Key::ShortcutsLabelExportMeeting, cx);
            let title = shown_title_in(i18n::locale(cx), title.as_deref());
            // The design's Export dialog is 32 rem wide.
            dialog
                .width(window.rem_size() * 32.)
                .p_6()
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, _, cx| {
                    if cancel.upgrade().is_some_and(|form| form.read(cx).running()) {
                        return false;
                    }
                    let _ = meeting.update(cx, |view, cx| {
                        view.export = None;
                        cx.notify();
                    });
                    true
                })
                .on_close(move |_, window, cx| opener.focus(window, cx))
                .title(kit::dialog_title_with_close(kit::described_dialog_heading(
                    crate::ui::heading("export-heading", heading),
                    heading,
                    Some(title.to_string()),
                )))
                .scroll_body(
                    "export-dialog-body",
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(text_line(
                            "export-meeting-description",
                            Role::Label,
                            title.clone(),
                        ))
                        .child(form.clone()),
                )
                .footer(form.update(cx, |form, cx| form.footer(cx)))
        });
        cx.notify();
    }

    // ---- loading ----

    /// Re-reads the meeting on the background executor. Older loads still in
    /// flight are discarded.
    pub fn reload(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.reload_with_probe(None, window, cx);
    }

    fn reload_with_probe(
        &mut self,
        probe: Option<UnchangedProbe>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.load_generation += 1;
        let generation = self.load_generation;
        if probe.is_none() {
            self.full_reload_pending = true;
        }
        // The speaker may change: a voice result in flight is dropped; the
        // scores shown stay until the reload completes.
        if probe.is_none()
            && let Some(session) = &self.naming
        {
            session
                .picker
                .update(cx, |picker, _| picker.begin_voice_reload());
        }
        let (lib, cache_dir, data_dir, config) = {
            let s = self.state.read(cx);
            (
                s.library().clone(),
                s.paths().cache_dir.clone(),
                s.paths().data_dir.clone(),
                s.config().clone(),
            )
        };
        let (model, thresholds) = self.model_and_thresholds(cx);
        let id = self.meeting_id.clone();
        let task = cx.background_executor().spawn(async move {
            if let Some(prior) = probe.as_ref()
                && let Some((neighbours, library_tags)) =
                    probe_unchanged_meeting(&lib, &config, &cache_dir, &data_dir, prior)
            {
                return ReloadOutcome::IndexMetadataOnly {
                    neighbours,
                    library_tags,
                    linked_actions: linked_actions(&lib, &id),
                };
            }
            let full = (|| -> Result<MeetingData> {
                // `retention_plan` computes `recording_in_use` immediately below;
                // skip the duplicate queue scan in `load_meeting_data_inner`.
                let mut data = load_meeting_data_inner(&lib, &id, &cache_dir, false)?;
                retention_plan(&lib, &config, &cache_dir, &data_dir, &mut data);
                data.voice_review = ops::meeting_voice_review(&lib, &config, &data.meeting)
                    .map_err(|error| {
                        tracing::warn!(code = error.code(), "reading the meeting's voice review");
                        std::sync::Arc::new(error)
                    });
                if let Some(app) = &data.meeting.app {
                    data.app_name = broscribe_core::detected_apps::names(&data_dir)
                        .remove(&app.to_ascii_lowercase())
                        .or_else(|| Some(app.clone()));
                }
                data.grouping = grouping_view(&lib, &data.meeting, &model, thresholds.as_ref())?;
                Ok(data)
            })();
            ReloadOutcome::Full(Box::new(full))
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            this.update_in(cx, |view, window, cx| match outcome {
                ReloadOutcome::Full(result) => view.apply_load(generation, *result, window, cx),
                ReloadOutcome::IndexMetadataOnly {
                    neighbours,
                    library_tags,
                    linked_actions,
                } => {
                    if generation != view.load_generation {
                        return;
                    }
                    if let Some(data) = view.data.as_mut()
                        && (data.neighbours != neighbours
                            || data.library_tags != library_tags
                            || data.linked_actions != linked_actions)
                    {
                        if view.delete.is_none() {
                            view.last_neighbours = neighbours.clone();
                        }
                        data.neighbours = neighbours;
                        data.library_tags = library_tags;
                        data.linked_actions = linked_actions;
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_load(
        &mut self,
        generation: u64,
        result: Result<MeetingData>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if generation != self.load_generation {
            return;
        }
        self.full_reload_pending = false;
        self.translation.loaded();
        let data = match result {
            Ok(data) => data,
            Err(e) => {
                self.meeting_not_found = matches!(e, Error::NotFound(_));
                if !self.meeting_not_found {
                    tracing::warn!(code = e.code(), "reading the meeting");
                }
                self.load_error = Some(e);
                self.stop_owned_playback(cx);
                self.samples.stop(&self.state, cx);
                self.sample_cursor = SampleCursor::default();
                self.end_naming(cx);
                self.keep_line_draft(cx);
                self.line_edit = None;
                self.speaker_details = None;
                self.sync_transcript_rows(Some(&[]), Vec::new(), window, cx);
                self.data = None;
                if let Some(draft) = self
                    .restore_place
                    .as_mut()
                    .and_then(|place| place.notes_draft.take())
                {
                    self.notes.restore(
                        draft,
                        self.state.read(cx).library().root().to_owned(),
                        window,
                        cx,
                    );
                }
                cx.notify();
                return;
            }
        };
        let first_load = self.data.is_none();
        if (data.retention_pending.is_none()
            && self
                .data
                .as_ref()
                .is_some_and(|prior| prior.retention_pending.is_some())
            || !data.retention_pending_saved
                && self
                    .data
                    .as_ref()
                    .is_some_and(|prior| prior.retention_pending_saved))
            && self
                .edit_status
                .get(&EditTarget::Recording)
                .is_some_and(|notice| notice.kind() == StatusKind::Failed)
        {
            self.edit_status.remove(&EditTarget::Recording);
        }
        self.load_error = None;
        self.meeting_not_found = false;
        let review_voices: BTreeSet<_> = voice_review_rows(&data).map(|(row, _)| row.id).collect();
        if let Some(session) = self
            .naming
            .as_ref()
            .filter(|n| !naming_still_valid(n, &data))
        {
            // A card's picker closed by a change made elsewhere says so and
            // gives focus back to its opener, or to Needs review without one.
            let card = session.conflict_revision.as_ref().and(session.speaker());
            if card.is_some()
                && let Some(popover) = &session.popover
            {
                popover.dismiss(window, cx);
            }
            self.end_naming(cx);
            if let Some(speaker) = card {
                let visible = review_voices.contains(&speaker);
                // A refused write already said why; keep its words.
                let target = EditTarget::Speaker(speaker);
                if !self
                    .edit_status
                    .get(&target)
                    .is_some_and(|notice| notice.kind() == StatusKind::Failed)
                {
                    let key = if visible {
                        Key::MeetingVoiceChanged
                    } else {
                        Key::MeetingVoiceGone
                    };
                    self.edit_status.insert(target, Notice::Failure(key));
                }
                self.voice_review_status.insert(speaker);
                self.voice_review_edit = Some(speaker);
                if !visible {
                    self.review_focus.focus(window, cx);
                }
            }
        }
        // Every reload recomputes the closest voices from the speaker as read now.
        if let Some(session) = &self.naming {
            let voice = session
                .speaker()
                .and_then(|s| VoiceTarget::of(&data.meeting, s))
                .map(std::sync::Arc::new);
            session
                .picker
                .update(cx, |picker, cx| picker.set_voice_target(voice, cx));
        }
        self.overview.update(&data, i18n::locale(cx));
        self.generate.update(cx, |g, cx| {
            g.set_summary(data.meeting.enrichment.as_ref(), cx);
            g.set_can_restore(data.meeting.previous_enrichment.is_some(), cx);
            let created = data.meeting.enrichment.as_ref().map(|e| e.created_at);
            g.set_meeting_version(
                data.meeting_dir.as_deref(),
                data.meeting_json_version,
                created,
            );
            g.set_meeting(created, data.enrichment_stale, data.enrich_job, cx)
        });
        let (meeting, people) = (data.meeting.clone(), data.people.clone());
        let (meeting_dir, meeting_version) = (data.meeting_dir.clone(), data.meeting_json_version);
        self.templates.update(cx, |t, cx| {
            t.set_meeting_version(meeting_dir, meeting_version);
            t.set_meeting(meeting, people, cx)
        });
        self.native = match &data.audio {
            AudioSource::Available { path, sha256, .. }
                if data
                    .meeting
                    .recording
                    .as_ref()
                    .is_none_or(|r| r.sources.is_empty())
                    && self.needs_cache.as_deref() != Some(sha256.as_str()) =>
            {
                self.can_play_natively(path, cx)
            }
            _ => false,
        };
        let playable = matches!(data.audio, AudioSource::Available { .. });
        if let AudioSource::Available {
            cache_ready: true, ..
        } = data.audio
        {
            self.playback.cache_job = None;
            self.playback.cache_failed = None;
            self.playback.cache_changed = false;
        }
        if !playable {
            self.stop_owned_playback(cx);
            self.playback.clear_pending_start();
            self.playback.cache_changed = false;
        }
        if let Some(key) = self.samples.active() {
            let stop = if let Some(person) = key
                .strip_prefix(REFERENCE_VOICE_PREFIX)
                .and_then(|id| PersonId::parse(id).ok())
            {
                let now = data.reference_voices.get(&person);
                now.is_none()
                    || self
                        .data
                        .as_ref()
                        .and_then(|old| old.reference_voices.get(&person))
                        != now
            } else if let Some((speaker, segment_id)) = parse_voice_review_line_key(key) {
                // The card's line, now and as shown: a changed line is other audio.
                let line = |data: &MeetingData| {
                    voice_review_rows(data)
                        .find(|(row, _)| row.id == speaker)
                        .and_then(|(_, conflict)| {
                            disputed_voice_play_lines(conflict)
                                .into_iter()
                                .find(|(seg, _, _)| *seg == segment_id)
                                .map(|(seg, _, span)| (seg, span))
                        })
                };
                let now = line(&data);
                !playable || now.is_none() || self.data.as_ref().and_then(line) != now
            } else if let Some(decision) = key
                .strip_prefix("live-review-")
                .and_then(|id| id.parse::<u64>().ok())
            {
                let now = data
                    .live_review
                    .iter()
                    .find(|item| item.decision == decision);
                !playable || now.is_none() || self.live_review_item(decision) != now
            } else {
                !playable
            };
            if stop {
                self.reference_voice_origin = None;
                self.samples.stop(&self.state, cx);
            }
        }
        if let Some(origin) = self.reference_voice_origin {
            let active_person = self
                .samples
                .active()
                .and_then(|key| key.strip_prefix(REFERENCE_VOICE_PREFIX))
                .and_then(|id| PersonId::parse(id).ok());
            self.reference_voice_origin = active_person.and_then(|person| {
                let card_offers = |speaker| {
                    voice_review_rows(&data).any(|(row, conflict)| {
                        row.id == speaker && conflict.people().any(|id| id == &person)
                    })
                };
                let row_offers = |speaker| {
                    data.speakers.iter().any(|row| {
                        row.id == speaker
                            && ((!row.review_dismissed
                                && row.proposal.as_ref().is_some_and(|p| p.person_id == person))
                                || visible_conflict(&data.meeting, row.id).is_some_and(
                                    |conflict| conflict.people().any(|id| id == &person),
                                ))
                    })
                };
                match origin {
                    ReferenceVoiceOrigin::Card(speaker) if card_offers(speaker) => {
                        Some(ReferenceVoiceOrigin::Card(speaker))
                    }
                    ReferenceVoiceOrigin::Card(speaker)
                    | ReferenceVoiceOrigin::Speaker(speaker)
                        if row_offers(speaker) =>
                    {
                        Some(ReferenceVoiceOrigin::Speaker(speaker))
                    }
                    _ => Self::reference_voice_origin_in(&data, &person),
                }
            });
        }
        // The current sample follows its clip; a clip that is no longer a
        // candidate stops (its text would describe another clip).
        if let Some(key) = self.sample_cursor.current_key().cloned() {
            let clips = data
                .speakers
                .iter()
                .find(|row| sample_key(row.id) == key)
                .map(|row| row.samples.as_slice());
            if !self.sample_cursor.reconcile(clips) && self.samples.active() == Some(&key) {
                self.samples.stop(&self.state, cx);
            }
        }
        if let Some(old) = &self.data {
            let previous = banner_notes(&old.meeting, &old.live_review);
            let previous_voices = voice_review_rows(old).map(|(row, _)| row.id).collect();
            self.new_review_notes = banner_notes(&data.meeting, &data.live_review)
                .into_iter()
                .filter(|note| !previous.contains(note))
                .count()
                + review_voices.difference(&previous_voices).count();
            if self.new_review_notes > 0 {
                self.review_announcement += 1;
            }
        }
        if self.choose_initial_tab {
            self.set_tab(initial_tab(&data), cx);
        }
        // Snapshot playback visibility before `sync_transcript_rows` remaps
        // with the pre-reload `current_line` (which can drop to `None` when a
        // line merge shrinks `data.lines.len()` while playing the last line).
        self.snapshot_playback_away();
        let had_playback_away = self.playback_away_row.is_some();
        self.sync_transcript_rows(
            Some(&data.lines),
            saved_transcript::markers(&data.meeting),
            window,
            cx,
        );
        self.live_review_segments = data.live_review_segments.clone();
        if let Some(place) = self.restore_place.take() {
            if let Some(draft) = place.notes_draft {
                self.notes.restore(
                    draft,
                    self.state.read(cx).library().root().to_owned(),
                    window,
                    cx,
                );
            }
            self.set_tab(place.tab, cx);
            self.playback.position_s = place.playback_s.min(data.meeting.duration_s);
            self.place_transcript().scroll_to(gpui::ListOffset {
                item_ix: if place.transcript.item_ix == 0
                    && place.transcript.offset_in_item == px(0.)
                {
                    0
                } else {
                    self.transcript_item(place.transcript.item_ix)
                },
                offset_in_item: place.transcript.offset_in_item,
            });
            self.enrichment_scroll.set_offset(place.overview);
        }
        self.ensure_slider(data.meeting.duration_s, window, cx);
        // Cache preparation reloads the meeting. Re-find the selected speech
        // instead of retaining a row index across transcript edits.
        let at = self.playback.position_s;
        self.playback.activity_line = self.playback.activity_line.and_then(|ix| {
            let previous = self.data.as_ref()?.lines.get(ix)?;
            data.lines.iter().position(|line| {
                line.speaker == previous.speaker
                    && line.segment_ids == previous.segment_ids
                    && line.start <= at
                    && at < line.end
            })
        });
        self.playback.current_line = self
            .playback
            .activity_line
            .or_else(|| line_at(&data.lines, at));
        if self.transcript_invalidated && had_playback_away {
            self.playback_away_row = self
                .playback
                .current_line
                .and_then(|ix| self.transcript_row(ix));
        }
        let effective_tags = data.meeting.effective_tags();
        self.tag_focus.retain(|tag, _| effective_tags.contains(tag));
        for tag in effective_tags {
            self.tag_focus
                .entry(tag)
                .or_insert_with(|| cx.focus_handle());
        }
        self.voice_chip_focus
            .retain(|id, _| data.speakers.iter().any(|speaker| speaker.id == *id));
        for speaker in &data.speakers {
            self.voice_chip_focus
                .entry(speaker.id)
                .or_insert_with(|| cx.focus_handle());
        }
        let mut previous_participant_focus = std::mem::take(&mut self.participant_focus);
        self.participant_focus = data
            .participants
            .iter()
            .filter_map(|participant| participant.person.as_ref())
            .map(|id| {
                let focus = previous_participant_focus
                    .remove(id)
                    .unwrap_or_else(|| cx.focus_handle().tab_stop(true));
                (id.clone(), focus)
            })
            .collect();
        if self
            .speaker_details
            .as_ref()
            .is_some_and(|(id, _)| !data.speakers.iter().any(|row| row.id == *id))
        {
            self.speaker_details = None;
        }
        self.sync_speaker_focus(&data, window, cx);
        let review_pending = self.settled_live_focus.take();
        for item in &data.live_review {
            self.live_row_focus
                .entry(item.decision)
                .or_insert_with(|| cx.focus_handle());
            self.live_first_focus
                .entry(item.decision)
                .or_insert_with(|| cx.focus_handle());
        }
        if let Some((decision, next)) = review_pending
            && !data
                .live_review
                .iter()
                .any(|item| item.decision == decision)
            && self
                .live_row_focus
                .get(&decision)
                .is_some_and(|row| row.contains_focused(window, cx))
        {
            next.filter(|id| data.live_review.iter().any(|item| item.decision == *id))
                .and_then(|id| self.live_first_focus.get(&id))
                .unwrap_or(&self.review_focus)
                .focus(window, cx);
        }
        self.live_row_focus
            .retain(|id, _| data.live_review.iter().any(|item| item.decision == *id));
        self.live_first_focus
            .retain(|id, _| data.live_review.iter().any(|item| item.decision == *id));
        self.voice_review_focus.retain(|speaker, focus| {
            let visible = review_voices.contains(speaker);
            if !visible && focus.row.contains_focused(window, cx) {
                let fallback = if self.voice_review_edit.is_some()
                    || !review_voices.is_empty()
                    || !data.live_review.is_empty()
                    || !banner_notes(&data.meeting, &data.live_review).is_empty()
                {
                    &self.review_focus
                } else {
                    &self.about_section_focus[about::Section::Speakers as usize]
                };
                fallback.focus(window, cx);
            }
            visible
        });
        for speaker in review_voices {
            self.voice_review_focus
                .entry(speaker)
                .or_insert_with(|| VoiceReviewFocus {
                    row: cx.focus_handle(),
                    naming: cx.focus_handle(),
                });
        }
        if let Some((seg_id, _)) = self.pending_focus_segment
            && let Some(new_line) = data.lines.iter().find(|l| l.segment_ids.contains(&seg_id))
            && let Some(EditTarget::Line(old_ids)) = self.last_edit.clone()
            && old_ids != new_line.segment_ids
            && let Some(notice) = self.edit_status.remove(&EditTarget::Line(old_ids.clone()))
        {
            let new_target = EditTarget::Line(new_line.segment_ids.clone());
            self.edit_status.insert(new_target.clone(), notice);
            self.last_edit = Some(new_target);
        }
        self.edit_status.retain(|target, _| match target {
            EditTarget::Line(ids) => data.lines.iter().any(|line| &line.segment_ids == ids),
            _ => true,
        });
        let current_fence = SpeakerFence::of(&data.meeting);
        let mut closed_editors: Vec<Vec<u32>> = Vec::new();
        let keep_edit = self.line_edit.as_ref().is_some_and(|edit| {
            let unchanged =
                saved_transcript::unchanged_line(&data, &edit.segment_ids, &edit.fingerprints);
            match edit.kind {
                saved_transcript::LineEditKind::Text(_) => {
                    unchanged.is_some_and(|ix| self.transcript_row(ix).is_some())
                }
                saved_transcript::LineEditKind::Split(_) => {
                    edit.fence == current_fence && unchanged.is_some()
                }
            }
        });
        if keep_edit {
            if let Some(edit) = &mut self.line_edit
                && edit.text().is_some()
            {
                // Regrouped speakers don't change the words being edited. Save
                // checks the speakers now shown.
                edit.fence = current_fence.clone();
            } else if let Some(split) = self
                .line_edit
                .as_mut()
                .and_then(saved_transcript::LineEdit::split_mut)
            {
                split.next_speaker =
                    ops::max_referenced_speaker_number(&data.meeting).checked_add(1);
            }
        } else {
            self.keep_line_draft(cx);
            if let Some(edit) = self.line_edit.take() {
                let had_focus = edit.form_focus.contains_focused(window, cx);
                self.stop_transcript_edit_previews(cx);
                closed_editors.push(edit.segment_ids);
                if had_focus {
                    self.detail_focus.focus(window, cx);
                }
            }
        }
        if let Some((ids, _)) = self.pending_merge.take() {
            if self.merge_has_focus(window, cx) {
                self.detail_focus.focus(window, cx);
            }
            closed_editors.push(ids);
        }
        self.state.update(cx, |state, _| {
            state.retain_line_drafts(&self.meeting_id, |draft| !draft.saved_in(&data))
        });
        self.notes.sync(&data.meeting, window, cx);
        // An async translation can arrive while the original is being edited.
        // Leave the original visible and focused until the editor closes.
        let mut translation_changed = false;
        if self.line_edit.is_none() {
            let was_active = self.translation.active();
            translation_changed = self.translation.refresh(&data);
            if !was_active && self.translation.active() {
                self.close_line_actions(Some(window), cx);
            }
        }
        if self.delete.is_none() || self.last_neighbours == [None, None] {
            self.last_neighbours = data.neighbours.clone();
        }
        self.data = Some(data);
        if translation_changed && !self.transcript_rows.is_empty() {
            self.snapshot_playback_away();
            self.transcript_invalidated = true;
            let scroll = self.transcript_list.logical_scroll_top();
            let start = self.transcript_item(0);
            let end = start + self.transcript_rows.len();
            self.transcript_list
                .splice_focusable(start..end, self.transcript_rows.iter().cloned().map(Some));
            self.hint_transcript_row_heights();
            self.place_transcript().scroll_to(scroll);
            if scroll.offset_in_item > gpui::Pixels::ZERO
                && scroll.item_ix >= start
                && scroll.item_ix < end
            {
                // Re-arm GPUI's `PendingScroll::Absolute` clamp so a shrinking
                // translated anchor row never overshoots its new measured height.
                self.transcript_list
                    .remeasure_items(scroll.item_ix..scroll.item_ix + 1);
            }
        }
        self.prune_hidden_line_clip(cx);
        // A job already running when the page opens: its end is a change too.
        self.job_display = self.job_display(cx);
        for seg_ids in closed_editors {
            self.remeasure_transcript_line(&seg_ids);
        }
        self.sync_about_visibility(cx);
        if self.find_open {
            self.update_find(cx);
        }
        if let Some((seg_id, focus_row)) = self.pending_focus_segment.take()
            && focus_row
            && self.transcript_visible()
            && !self.find_open
            && self.line_edit.is_none()
            && self.naming.is_none()
            && self.rename.is_none()
            && let Some(ix) = self
                .data
                .as_ref()
                .and_then(|d| d.lines.iter().position(|l| l.segment_ids.contains(&seg_id)))
        {
            self.select_transcript_row(ix, window, cx);
        }
        if let Some(focus) = self.pending_library_match.take() {
            self.set_tab(MeetingTab::Transcript, cx);
            self.reveal_library_match(focus, window, cx);
        }
        if let Some(command) = self.pending_library_command.take() {
            self.open_library_command(command, window, cx);
        }
        if let Some(tab) = self.pending_generated.take() {
            self.open_generated(tab, window, cx);
        }
        // A meeting can receive focus while it is still loading. Transfer
        // that focus when its transcript arrives if the user has stayed there.
        if first_load && self.detail_focus.is_focused(window) {
            self.detail_focus().focus(window, cx);
        }
        if let Some((at, speaker)) = self.pending_time.take() {
            self.open_transcript_time(at, speaker, window, cx);
        }
        if let Some(start) = self.playback.pending_start
            && let Playable::File(path) = self.playable()
        {
            let paused = self.playback.pending_start_paused;
            self.playback.clear_pending_start();
            self.start_playback(path, start, paused, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_library_command(
        &mut self,
        command: crate::views::library::RowCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::views::library::RowCommand;
        if self.data.is_none() {
            self.pending_library_command = Some(command);
            return;
        }
        match command {
            RowCommand::Rename => self.start_rename(window, cx),
            RowCommand::TranscribeAgain => self.offer_transcribe_again(window, cx),
            RowCommand::AddTag => self.open_tag(window, cx),
            RowCommand::Export => {
                let opener = window
                    .focused(cx)
                    .unwrap_or_else(|| self.export_focus.clone());
                self.present_export_from(opener, window, cx);
            }
            RowCommand::Delete => {
                let opener = window
                    .focused(cx)
                    .unwrap_or_else(|| self.delete_focus.clone());
                self.present_delete_from(opener, self.saved_title().map(str::to_owned), window, cx);
            }
        }
    }

    pub(crate) fn open_library_match(
        &mut self,
        segment: u32,
        snippet: &str,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.library_match = Some((
            segment,
            snippet
                .split("**")
                .skip(1)
                .step_by(2)
                .map(str::to_owned)
                .collect(),
        ));
        self.set_tab(MeetingTab::Transcript, cx);
        if self.data.is_some() {
            self.reveal_library_match(focus, window, cx);
        } else {
            self.pending_library_match = Some(focus);
        }
    }

    /// Shows the summary (Overview) or the template results (Templates) that
    /// a search found, once the meeting is read.
    pub(crate) fn open_generated(
        &mut self,
        tab: MeetingTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.data.is_none() {
            self.pending_generated = Some(tab);
            return;
        }
        self.set_tab(tab, cx);
        self.focus_tab(tab, window, cx);
    }

    /// Activity links also select the matching voice when several lines overlap.
    pub(crate) fn open_transcript_time(
        &mut self,
        at: f64,
        speaker: Option<SpeakerId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_tab(MeetingTab::Transcript, cx);
        let Some(data) = &self.data else {
            self.pending_time = Some((at, speaker));
            return;
        };
        let matched = speaker.and_then(|id| {
            data.lines
                .iter()
                .rposition(|line| line.speaker == Some(id) && line.start <= at && at < line.end)
        });
        let index = matched.or_else(|| line_at(&data.lines, at)).unwrap_or(0);
        self.playback.activity_line = None;
        if speaker.is_some() {
            // A pending keyboard scrub must not seek back after this jump.
            self.scrub = None;
            if at < self.duration() {
                self.playback.finished = false;
            }
            self.seek(at, window, cx);
            if let Some(ix) = matched {
                self.playback.activity_line = Some(ix);
                self.playback.current_line = Some(ix);
            }
        } else if !self.playback.loaded && !self.playback.preparing {
            // The arrow keys start from the paused position.
            self.set_position(at, false, window, cx);
        }
        self.following_transcript = false;
        if let Some(row) = self.unhidden_row(index, window, cx) {
            if speaker.is_some() {
                // Let the matched playback line drive selection, even before Play.
                self.transcript_cursor = None;
            }
            self.place_transcript().scroll_to(gpui::ListOffset {
                item_ix: self.transcript_item(row),
                offset_in_item: px(0.),
            });
        }
        self.detail_focus.focus(window, cx);
        cx.notify();
    }

    fn reveal_library_match(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((segment, _)) = self.library_match {
            self.reveal_transcript_segment(segment, focus, window, cx);
        }
    }

    fn reveal_transcript_segment(
        &mut self,
        segment: u32,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.data.as_ref().and_then(|data| {
            data.lines
                .iter()
                .position(|line| line.segment_ids.contains(&segment))
        }) else {
            if focus {
                self.detail_focus.focus(window, cx);
            }
            return;
        };
        let Some(row) = self.unhidden_row(index, window, cx) else {
            return;
        };
        self.transcript_cursor = Some(row);
        self.following_transcript = false;
        self.place_transcript().scroll_to(gpui::ListOffset {
            item_ix: self.transcript_item(row),
            offset_in_item: px(0.),
        });
        if focus {
            self.transcript_rows[row].focus(window, cx);
        }
        cx.notify();
    }

    fn state_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.read(cx).route(), Route::Meeting { id } if *id == self.meeting_id) {
            self.end_naming(cx);
        }
        let (meetings, people, voice_settings, completed, failure) = {
            let s = self.state.read(cx);
            let failure = self
                .playback
                .cache_job
                .as_ref()
                .and_then(|job| cache_job_failure(s.jobs(), job));
            (
                s.meetings_revision(),
                s.people_revision(),
                short_voice_settings(s.config()),
                s.jobs().completed,
                failure,
            )
        };
        let meetings_changed = meetings != self.seen_meetings_revision;
        let people_changed = people != self.seen_people_revision;
        let voice_changed = voice_settings != self.seen_short_voice_settings;
        let mut reload = meetings_changed || people_changed || voice_changed;
        self.seen_meetings_revision = meetings;
        self.seen_people_revision = people;
        self.seen_short_voice_settings = voice_settings;
        let display = self.job_display(cx);
        let job_transition = display.state_changed(&self.job_display);
        if display != self.job_display {
            self.job_display = display;
            cx.notify();
        }
        let mut completed_triggered = false;
        if completed != self.seen_jobs_completed {
            self.seen_jobs_completed = completed;
            // A finished job may have been our playback cache. While Activity
            // still shows the meeting's job, its end below loads the page.
            completed_triggered = self.playback.cache_job.is_some()
                || self.job_display.processing.is_none()
                    && self.data.as_ref().is_some_and(|d| {
                        d.processing_job.is_some()
                            || d.meeting.processing.status != ProcessingStatus::Done
                    });
            reload |= completed_triggered;
        }
        if let Some(PlaybackCause::CacheJob(stored)) = failure
            && !matches!(&self.playback.cache_failed, Some(PlaybackCause::CacheJob(old)) if old == &stored)
        {
            self.playback.cache_failed = Some(PlaybackCause::CacheJob(stored));
            self.playback.clear_pending_start();
            cx.notify();
        }
        if reload || job_transition {
            let probe = (meetings_changed
                && !people_changed
                && !voice_changed
                && !job_transition
                && !completed_triggered
                && !self.full_reload_pending
                && self.load_error.is_none())
            .then(|| {
                let d = self.data.as_ref()?;
                let Ok(voice_review) = d.voice_review.as_ref() else {
                    return None;
                };
                // Reference clips for suggested/conflicting speakers can come from
                // other meetings, so fall back to a full reload when any exist.
                let has_reference_candidates = d.speakers.iter().any(|row| {
                    (!row.review_dismissed && row.proposal.is_some())
                        || visible_conflict(&d.meeting, row.id).is_some()
                });
                if has_reference_candidates {
                    return None;
                }
                Some(UnchangedProbe {
                    meeting_dir: d.meeting_dir.clone()?,
                    meeting_json_version: d.meeting_json_version?,
                    meeting: std::sync::Arc::clone(&d.meeting),
                    audio: d.audio.clone(),
                    recording_legacy: d.recording_legacy,
                    enrich_job: d.enrich_job,
                    processing_job: d.processing_job.clone(),
                    cache_ahead: d.cache_ahead,
                    retention_pending_saved: d.retention_pending_saved,
                    retention_pending: d.retention_pending.clone(),
                    recording_in_use: d.recording_in_use,
                    voice_review: voice_review.clone(),
                })
            })
            .flatten();
            self.reload_with_probe(probe, window, cx);
        }
    }

    // ---- playback ----

    fn ensure_player(&self, cx: &mut Context<Self>) {
        self.state.update(cx, |s, _| {
            if s.player_mut().is_none() {
                s.set_player(NativePlatform::audio_player());
            }
        });
    }

    fn can_play_natively(&self, path: &Path, cx: &mut Context<Self>) -> bool {
        self.ensure_player(cx);
        self.state.update(cx, |s, _| {
            s.player_mut().is_some_and(|p| p.can_play_natively(path))
        })
    }

    fn playable(&self) -> Playable {
        match self.data.as_ref().map(|d| &d.audio) {
            Some(AudioSource::Available {
                path,
                cache,
                cache_ready,
                ..
            }) => {
                if self.native {
                    Playable::File(path.clone())
                } else if *cache_ready {
                    Playable::File(cache.clone())
                } else {
                    Playable::NeedsCache
                }
            }
            _ => Playable::Nothing,
        }
    }

    fn duration(&self) -> f64 {
        self.data
            .as_ref()
            .map_or(0.0, |d| d.meeting.duration_s.max(0.0))
    }

    /// Plays from `start_s` (seconds into the recording). Formats the player
    /// cannot open wait for the playback cache, queued on first use.
    pub fn play_from(&mut self, start_s: f64, window: &mut Window, cx: &mut Context<Self>) {
        // An explicit line or marker supersedes a previous activity selection,
        // even if the two choices happen to start at the same instant.
        self.playback.activity_line = None;
        self.play_following(start_s, window, cx);
    }

    fn play_following(&mut self, start_s: f64, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.playable(), Playable::Nothing) {
            self.following_transcript = true;
            if let Some(ix) = self
                .playback
                .activity_line
                .or_else(|| self.data.as_ref().and_then(|d| line_at(&d.lines, start_s)))
            {
                self.reveal_transcript_line(ix);
            }
        }
        self.play_at(start_s, false, window, cx);
    }

    fn clamp_playback_position(&self, position_s: f64) -> f64 {
        let duration = self.duration();
        if duration > 0.0 {
            position_s.clamp(0.0, duration)
        } else {
            position_s.max(0.0)
        }
    }

    /// [`Self::play_from`], paused there once it is open when `paused`.
    fn play_at(&mut self, start_s: f64, paused: bool, window: &mut Window, cx: &mut Context<Self>) {
        // The bar takes the player back from a speaker sample.
        self.stop_sample(cx);
        let start = self.clamp_playback_position(start_s);
        match self.playable() {
            Playable::File(path) => self.start_playback(path, start, paused, window, cx),
            Playable::NeedsCache => {
                // Retire any prior owned playback, preparation, or tick before
                // waiting on a fresh cache copy so Cancel cannot leave old
                // audio playing and old ticks cannot overwrite the seek target.
                self.stop_owned_playback(cx);
                self.playback.pending_start = Some(start);
                self.playback.pending_start_paused = paused;
                self.set_position(start, false, window, cx);
                self.request_cache(window, cx);
                cx.notify();
            }
            Playable::Nothing => {}
        }
    }

    /// Opens `path` without blocking the UI loop: the player issues a
    /// request here (no file I/O), the file is checked and probed on the
    /// background executor (bounded by the player's own timeout), and the
    /// result plays here, unless a newer request (another start, a stop, a
    /// sample taking the player) superseded it, which ends it silently.
    fn start_playback(
        &mut self,
        path: PathBuf,
        start: f64,
        paused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Retire any previous playback and tick before opening a replacement so
        // old ticks never overwrite the seek target and Cancel/errors never
        // leave the prior stream playing.
        self.stop_owned_playback(cx);
        self.playback.clear_pending_start();
        self.playback.error = None;
        self.playback.cache_failed = None;
        self.ensure_player(cx);
        let (owner, preparation) = self.state.update(cx, |s, _| {
            let owner = s.claim_player();
            let preparation = match s.player_owned(owner) {
                Some(player) => player.prepare(&path).map_err(PlaybackCause::Core),
                None => Err(PlaybackCause::NoPlayer),
            };
            (owner, preparation)
        });
        self.player_owner = Some(owner);
        let preparation = match preparation {
            Ok(preparation) => preparation,
            Err(e) => {
                self.stop_owned_playback(cx);
                self.playback.error = Some(e);
                cx.notify();
                return;
            }
        };
        self.playback.preparing = true;
        self.playback.preparing_paused = paused;
        self.playback.finished = false;
        self.set_position(start, false, window, cx);
        cx.notify();
        let original = self.native;
        let cache_check = match self.data.as_ref().map(|d| &d.audio) {
            Some(AudioSource::Available { sha256, .. }) if !original => {
                let state = self.state.read(cx);
                Some((
                    state.library().clone(),
                    state.paths().cache_dir.clone(),
                    self.meeting_id.clone(),
                    sha256.clone(),
                ))
            }
            _ => None,
        };
        let run = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                match cache_check {
                    Some((lib, cache_dir, id, sha)) => {
                        prepare_verified_cache(preparation, &lib, &cache_dir, &id, &sha)
                    }
                    None => preparation.run(),
                }
            });
        cx.spawn_in(window, async move |this, cx| {
            let prepared = run.await;
            this.update_in(cx, |view, window, cx| {
                // A newer request owns the player now: this one is over.
                if view.player_owner != Some(owner) {
                    return;
                }
                view.playback.preparing = false;
                view.playback.preparing_paused = false;
                let started = prepared.and_then(|prepared| {
                    view.state.update(cx, |s, _| {
                        let rate = s.playback_rate;
                        match s.player_owned(owner) {
                            Some(player) => {
                                player.set_rate_for_start(rate)?;
                                player.play_prepared(prepared, start, None)?;
                                if paused {
                                    player.pause();
                                }
                                Ok(())
                            }
                            None => Err(Error::Service {
                                code: PLAYBACK_SUPERSEDED,
                                message: "the player was taken over".to_owned(),
                            }),
                        }
                    })
                });
                match started {
                    Ok(()) => {
                        view.playback.loaded = true;
                        view.playback.loaded_cache = !original;
                        view.playback.playing = !paused;
                        view.playback.cache_failed = None;
                        view.set_position(start, false, window, cx);
                        if paused {
                            view.stop_tick();
                        } else {
                            view.start_tick(window, cx);
                        }
                    }
                    Err(e) if matches!(e.code(), PLAYBACK_CANCELLED | PLAYBACK_SUPERSEDED) => {}
                    Err(e) if e.code() == PLAYBACK_CACHE_CHANGED => {
                        view.stop_owned_playback(cx);
                        if let Some(AudioSource::Available {
                            cache, cache_ready, ..
                        }) = view.data.as_mut().map(|data| &mut data.audio)
                            && *cache == path
                        {
                            *cache_ready = false;
                            view.playback.cache_changed = true;
                        }
                    }
                    // The player cannot play this file faithfully (unreadable
                    // here, or tracks of different lengths): play the
                    // playable cache instead, made on first use, as for a
                    // format it never opens.
                    Err(e) if original && e.code() == PLAYBACK_NEEDS_CACHE => {
                        view.stop_owned_playback(cx);
                        view.native = false;
                        view.needs_cache = view.data.as_ref().and_then(|d| match &d.audio {
                            AudioSource::Available { sha256, .. } => Some(sha256.clone()),
                            _ => None,
                        });
                        view.play_at(start, paused, window, cx);
                    }
                    Err(e) => {
                        view.stop_owned_playback(cx);
                        view.playback.error = Some(PlaybackCause::Core(e));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_playback_rate(&mut self, rate: f32, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.state.update(cx, |state, _| {
            broscribe_platform::player::check_rate(rate)?;
            let mut restart_at = None;
            if self.playback.loaded
                && !self.playback.preparing
                && let Some(player) = self
                    .player_owner
                    .and_then(|owner| state.player_owned(owner))
            {
                if self.playback.loaded_cache {
                    if self.playback.playing {
                        restart_at = player.position_s();
                    }
                } else {
                    player.set_rate(rate)?;
                }
            }
            state.playback_rate = rate;
            Ok::<_, broscribe_platform::Error>(restart_at)
        });
        self.playback.error = None;
        match changed {
            Ok(Some(position)) => {
                // A rate change can reopen the file. Stop before asking the
                // same verified startup path to play the copy at the new rate.
                self.stop_owned_playback(cx);
                match self.playable() {
                    Playable::File(path) => self.start_playback(path, position, false, window, cx),
                    Playable::NeedsCache => {
                        self.set_position(position, false, window, cx);
                        self.playback.cache_changed = true;
                    }
                    Playable::Nothing => {}
                }
            }
            Ok(None) => {}
            Err(e) => self.playback.error = Some(PlaybackCause::Core(e)),
        }
        cx.notify();
    }

    pub(crate) fn apply_menu_playback(
        &mut self,
        pause: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.dialog_open() && self.playback.playing == pause {
            self.toggle_playback(window, cx);
        }
    }

    /// Play / pause.
    pub fn toggle_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.playback.pending_start.is_some() {
            self.playback.clear_pending_start();
            // Leave the cache job running. Its completion no longer starts audio.
            cx.notify();
        } else if self.playback.preparing {
            // Pressed again while the file is still opening: cancel it.
            self.stop_owned_playback(cx);
            cx.notify();
        } else if self.playback.loaded && self.playback.playing {
            self.state.update(cx, |s, _| {
                if let Some(p) = self.player_owner.and_then(|owner| s.player_owned(owner)) {
                    p.pause();
                }
            });
            self.playback.playing = false;
            self.stop_tick();
            cx.notify();
        } else if self.playback.loaded && self.playback.loaded_cache {
            // Some players reopen the file when resuming from pause.
            self.stop_owned_playback(cx);
            self.play_following(self.playback.position_s, window, cx);
        } else if self.playback.loaded {
            self.stop_sample(cx);
            let resumed = self.state.update(cx, |s, _| {
                match self.player_owner.and_then(|owner| s.player_owned(owner)) {
                    Some(p) => p.resume().map_err(PlaybackCause::Core),
                    None => Err(PlaybackCause::NoPlayer),
                }
            });
            match resumed {
                Ok(()) => {
                    self.playback.playing = true;
                    self.playback.finished = false;
                    self.following_transcript = true;
                    if let Some(ix) = self.playback.current_line {
                        self.reveal_transcript_line(ix);
                    }
                    self.start_tick(window, cx);
                }
                Err(e) => {
                    self.playback.loaded = false;
                    self.playback.error = Some(e);
                }
            }
            cx.notify();
        } else {
            let duration = self.duration();
            let focused = self.focused_playback_position(window);
            if focused.is_some() {
                self.playback.activity_line = None;
            }
            let mut start = focused.unwrap_or(self.playback.position_s);
            if self.playback.activity_line.is_none() && duration > 0.0 && start >= duration - 0.5 {
                start = 0.0;
            }
            self.play_following(start, window, cx);
        }
    }

    /// Moves the position; keeps playing or paused as before.
    pub fn seek(&mut self, position_s: f64, window: &mut Window, cx: &mut Context<Self>) {
        self.playback.activity_line = None;
        if self.playback.loaded || self.playback.preparing {
            let paused = if self.playback.preparing {
                self.playback.preparing_paused
            } else {
                !self.playback.playing
            };
            self.play_at(position_s, paused, window, cx);
        } else if self.playback.pending_start.is_some() {
            let start = self.clamp_playback_position(position_s);
            self.playback.pending_start = Some(start);
            self.set_position(start, false, window, cx);
        } else {
            self.set_position(position_s.max(0.0), false, window, cx);
        }
        cx.notify();
    }

    /// Stops this view's playback, and cancels a file still being opened
    /// (the player's `stop` ends a pending preparation without waiting).
    fn stop_owned_playback(&mut self, cx: &mut App) {
        // Only this view's own playback or pending opening: a player another
        // owner took meanwhile is left alone.
        if let Some(owner) = self.player_owner {
            self.state.update(cx, |s, _| s.release_player(owner));
        }
        self.playback.loaded = false;
        self.playback.loaded_cache = false;
        self.playback.playing = false;
        self.playback.preparing = false;
        self.playback.preparing_paused = false;
        self.playback.finished = false;
        self.player_owner = None;
        self.tick = None;
        self.ticking = false;
    }

    /// Stops the speaker sample, if one is active.
    fn stop_sample(&mut self, cx: &mut Context<Self>) {
        if self.samples.active().is_some() {
            self.samples.stop(&self.state, cx);
            cx.notify();
        }
    }

    /// The recording speaker samples play from; `None` without audio.
    fn sample_source(&self) -> Option<ClipSource> {
        let data = self.data.as_ref()?;
        matches!(data.audio, AudioSource::Available { .. }).then(|| ClipSource::Meeting {
            meeting_id: self.meeting_id.clone(),
            sha256: data.meeting.recording.as_ref().map(|r| r.sha256.clone()),
        })
    }

    /// The clip "Play sample" plays for `speaker`: their current sample
    /// (the longest until stepped); `None` without audio or speech.
    pub fn speaker_sample(&self, speaker: SpeakerId) -> Option<Clip> {
        let source = self.sample_source()?;
        let clips = speaker_clips(self.data.as_ref(), speaker);
        let ix = self.sample_cursor.index(&sample_key(speaker), clips.len());
        clips.get(ix).map(|clip| clip_of(&source, clip))
    }

    /// Plays (or stops) `speaker`'s current sample. Starting one pauses the
    /// playback bar at its position: the player has one owner at a time.
    pub fn toggle_sample(&mut self, speaker: SpeakerId, cx: &mut Context<Self>) {
        let key = sample_key(speaker);
        if self.sample_playing(speaker) {
            self.samples.stop(&self.state, cx);
            cx.notify();
            return;
        }
        let Some(clip) = self.speaker_sample(speaker) else {
            return;
        };
        self.sample_cursor
            .select(&key, speaker_clips(self.data.as_ref(), speaker));
        self.play_sample(key, clip, cx);
    }

    fn toggle_voice_review_line(
        &mut self,
        speaker: SpeakerId,
        segment_id: u32,
        cx: &mut Context<Self>,
    ) {
        let Some((start, end)) = self
            .data
            .as_ref()
            .and_then(|data| visible_conflict(&data.meeting, speaker))
            .and_then(|conflict| {
                disputed_voice_play_lines(conflict)
                    .into_iter()
                    .find(|(seg, _, _)| *seg == segment_id)
                    .map(|(_, _, span)| (span.start, span.end))
            })
        else {
            return;
        };
        let Some(source) = self.sample_source() else {
            return;
        };
        self.reference_voice_origin = None;
        self.prepare_sample_player(cx);
        self.samples.toggle(
            voice_review_line_key(speaker, segment_id),
            Clip {
                source,
                start_s: start,
                end_s: end.min(start + ops::MAX_SAMPLE_S),
            },
            &self.state,
            cx,
            samples_of,
        );
    }

    /// Steps `speaker` to their next (or previous) sample and plays it.
    pub fn step_sample(&mut self, speaker: SpeakerId, forward: bool, cx: &mut Context<Self>) {
        let Some(source) = self.sample_source() else {
            return;
        };
        let key = sample_key(speaker);
        let clips = speaker_clips(self.data.as_ref(), speaker);
        let Some(ix) = self.sample_cursor.step(&key, clips, forward) else {
            return;
        };
        let clip = clip_of(&source, &clips[ix]);
        self.play_sample(key, clip, cx);
    }

    fn prepare_sample_player(&mut self, cx: &mut Context<Self>) {
        if self.playback.loaded || self.playback.preparing || self.playback.pending_start.is_some()
        {
            self.stop_owned_playback(cx);
            self.playback.clear_pending_start();
        }
        self.ensure_player(cx);
    }

    fn play_sample(&mut self, key: SharedString, clip: Clip, cx: &mut Context<Self>) {
        self.reference_voice_origin = None;
        self.prepare_sample_player(cx);
        let state = self.state.clone();
        self.samples.play(key, clip, &state, cx, samples_of);
    }

    /// Whether `speaker`'s sample plays or is loading (its button stops it).
    pub fn sample_playing(&self, speaker: SpeakerId) -> bool {
        let key = sample_key(speaker);
        self.samples.is_playing(&key) || self.samples.is_pending(&key)
    }

    fn reference_voice_origin_in(
        data: &MeetingData,
        person: &PersonId,
    ) -> Option<ReferenceVoiceOrigin> {
        voice_review_rows(data)
            .find(|(_, conflict)| conflict.people().any(|id| id == person))
            .map(|(row, _)| ReferenceVoiceOrigin::Card(row.id))
            .or_else(|| {
                data.speakers
                    .iter()
                    .find(|row| {
                        (!row.review_dismissed
                            && row
                                .proposal
                                .as_ref()
                                .is_some_and(|p| &p.person_id == person))
                            || visible_conflict(&data.meeting, row.id)
                                .is_some_and(|conflict| conflict.people().any(|id| id == person))
                    })
                    .map(|row| ReferenceVoiceOrigin::Speaker(row.id))
            })
    }

    #[cfg(test)]
    fn default_reference_voice_origin(&self, person: &PersonId) -> Option<ReferenceVoiceOrigin> {
        let data = self.data.as_ref()?;
        Self::reference_voice_origin_in(data, person)
    }

    /// Plays (or stops) `person`'s known voice from a specific card or Who spoke
    /// control so loading and failure status is shown only at that control.
    pub(super) fn toggle_reference_voice_at(
        &mut self,
        person: &PersonId,
        origin: ReferenceVoiceOrigin,
        cx: &mut Context<Self>,
    ) {
        self.toggle_reference_voice_inner(person, Some(origin), cx);
    }

    /// Plays (or stops) `person`'s known voice, to
    /// compare it with a speaker of this meeting. Nothing without one.
    #[cfg(test)]
    pub fn toggle_reference_voice(&mut self, person: &PersonId, cx: &mut Context<Self>) {
        let origin = self.default_reference_voice_origin(person);
        self.toggle_reference_voice_inner(person, origin, cx);
    }

    fn toggle_reference_voice_inner(
        &mut self,
        person: &PersonId,
        origin: Option<ReferenceVoiceOrigin>,
        cx: &mut Context<Self>,
    ) {
        let Some(clip) = self
            .data
            .as_ref()
            .and_then(|data| data.reference_voices.get(person))
            .cloned()
        else {
            return;
        };
        let key = reference_voice_key(person);
        let stopping = self.samples.is_playing(&key) || self.samples.is_pending(&key);
        self.reference_voice_origin = if stopping { None } else { origin };
        self.prepare_sample_player(cx);
        self.samples.toggle(key, clip, &self.state, cx, samples_of);
    }

    fn stop_tick(&mut self) {
        self.tick = None;
        self.ticking = false;
    }

    fn start_tick(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        self.tick = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(PLAYBACK_TICK).await;
                let keep = this
                    .update_in(cx, |view, window, cx| view.on_tick(window, cx))
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    /// One 4 Hz poll; `false` ends the tick.
    fn on_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.ticking
            || self.playback.preparing
            || !self.playback.loaded
            || !self.playback.playing
        {
            self.ticking = false;
            return false;
        }
        let polled = self.state.update(cx, |s, _| {
            self.player_owner
                .and_then(|owner| s.player_owned(owner))
                .map(|p| p.poll())
        });
        let before_s = self.playback.position_s as u64;
        let before_line = self.playback.current_line;
        let keep = match polled {
            // Still opening: keep following it like playback.
            Some(PlayerState::Playing { position_s } | PlayerState::Loading { position_s }) => {
                self.set_position(position_s, true, window, cx);
                true
            }
            Some(PlayerState::Paused { position_s }) => {
                self.set_position(position_s, true, window, cx);
                self.playback.playing = false;
                false
            }
            Some(PlayerState::Finished { position_s }) => {
                self.set_position(position_s, true, window, cx);
                // The recording can end slightly before the final transcript line.
                self.playback.activity_line = None;
                self.playback.playing = false;
                self.playback.loaded = false;
                self.playback.finished = true;
                false
            }
            Some(PlayerState::Failed { .. }) => {
                self.playback.error = Some(PlaybackCause::PlayerStopped);
                self.playback.playing = false;
                self.playback.loaded = false;
                false
            }
            Some(PlayerState::Stopped) | None => {
                self.playback.playing = false;
                self.playback.loaded = false;
                false
            }
        };
        if !keep {
            self.ticking = false;
        }
        if !keep
            || self.playback.position_s as u64 != before_s
            || self.playback.current_line != before_line
        {
            cx.notify();
        }
        keep
    }

    fn set_position(
        &mut self,
        position_s: f64,
        follow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.playback.position_s = position_s;
        let line = self.data.as_ref().and_then(|d| {
            self.playback.activity_line = self.playback.activity_line.filter(|&ix| {
                d.lines
                    .get(ix)
                    .is_some_and(|l| l.start <= position_s && position_s < l.end)
            });
            self.playback
                .activity_line
                .or_else(|| line_at(&d.lines, position_s))
        });
        if line != self.playback.current_line {
            self.playback.current_line = line;
            if follow
                && self.following_transcript
                && self.naming.is_none()
                && !self.find_focused(window, cx)
                && let Some(ix) = line
            {
                self.reveal_transcript_line(ix);
            }
        }
        if self.scrub.is_none()
            && let Some((slider, max, _)) = &self.slider
        {
            let target = (position_s as f32).clamp(0.0, *max);
            slider.update(cx, |s, cx| {
                let current = s.value().start();
                let threshold = (*max / 200.0).min(1.0);
                let moved = *max > 0.0 && (current - target).abs() >= threshold;
                let endpoint_changed = (target == 0.0 || target == *max) && current != target;
                if moved || endpoint_changed {
                    s.set_value(target, window, cx);
                }
            });
        }
    }

    fn ensure_slider(&mut self, duration_s: f64, window: &mut Window, cx: &mut Context<Self>) {
        let max = if duration_s > 0.0 {
            duration_s as f32
        } else {
            1.0
        };
        if self.slider.as_ref().is_some_and(|(_, m, _)| *m == max) {
            return;
        }
        let position = (self.playback.position_s as f32).min(max);
        let slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(max)
                .step(1.0)
                .default_value(position)
        });
        let sub = cx.subscribe_in(
            &slider,
            window,
            |this, _, ev: &SliderEvent, window, cx| match ev {
                SliderEvent::Change(v) => this.scrub_to(f64::from(v.start()), window, cx),
                SliderEvent::Release(v) => {
                    this.scrub_generation += 1;
                    this.scrub = None;
                    this.seek(f64::from(v.start()), window, cx);
                }
            },
        );
        self.slider = Some((slider, max, sub));
    }

    /// A slider move: drags end with a release; keyboard steps only change,
    /// so a change that is not followed by another one seeks shortly after.
    fn scrub_to(&mut self, position_s: f64, window: &Window, cx: &mut Context<Self>) {
        self.scrub = Some(position_s);
        self.scrub_generation += 1;
        let generation = self.scrub_generation;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SCRUB_SETTLE).await;
            this.update_in(cx, |view, window, cx| {
                if view.scrub_generation == generation
                    && let Some(position) = view.scrub.take()
                {
                    view.seek(position, window, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn request_cache(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(AudioSource::Available { sha256, .. }) = self.data.as_ref().map(|d| &d.audio)
        else {
            return;
        };
        let sha256 = sha256.clone();
        let lib = self.state.read(cx).library().clone();
        let id = self.meeting_id.clone();
        self.playback.cache_failed = None;
        let task = cx
            .background_executor()
            .spawn(async move { enqueue_playback_cache(&lib, &id, &sha256) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |view, window, cx| {
                match result {
                    Ok(job) => {
                        view.state.update(cx, |s, cx| {
                            s.clear_playback_job_failure(&job);
                            s.kick_jobs(cx);
                        });
                        view.playback.cache_job = Some(job);
                        // The cache may already exist (made by another run).
                        view.reload(window, cx);
                    }
                    Err(e) => {
                        view.playback.clear_pending_start();
                        tracing::warn!(code = e.code(), "queueing the playback cache");
                        view.playback.error = Some(PlaybackCause::Core(e));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- library writes ----

    fn speaker_label(&self, speaker: SpeakerId, cx: &App) -> String {
        let locale = i18n::locale(cx);
        self.data.as_ref().map_or_else(
            || voice_label_in(locale, speaker),
            |data| speaker_label_in(locale, &data.meeting, speaker, &data.people),
        )
    }

    fn notice_voice(&self, notice: &Notice) -> Option<(SpeakerId, Option<PersonLabel>)> {
        let speaker = match notice {
            Notice::Dismissal { speaker, .. }
            | Notice::Saved {
                edit: SavedEdit::Split { speaker, .. },
                ..
            } => *speaker,
            _ => return None,
        };
        let data = self.data.as_ref()?;
        let id = ops::effective_speaker(&data.meeting, speaker);
        let name = data
            .meeting
            .speaker(id)
            .and_then(|row| row.named_person())
            .and_then(|person| PersonLabel::from_lookup(&data.people, person));
        Some((id, name))
    }

    fn notice_text(&self, notice: &Notice, cx: &App) -> String {
        notice.text_in(
            i18n::locale(cx),
            self.saved_title(),
            self.notice_voice(notice).as_ref(),
            self.vector_refresh_failed.as_ref(),
        )
    }

    /// Displays the status of a serialized write only at its own control.
    fn edit_line(
        &self,
        target: &EditTarget,
        id: impl Into<ElementId>,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        if self
            .busy
            .as_ref()
            .is_some_and(|(active, _)| active == target)
        {
            return Some(kit::status_line(
                id,
                StatusKind::Pending,
                i18n::t(Key::ReviewSaving, cx),
                cx,
            ));
        }
        let notice = self.edit_status.get(target)?;
        let status = kit::status_line(id, notice.kind(), self.notice_text(notice, cx), cx);
        let Notice::Recording(result) = notice else {
            return Some(status);
        };
        let Some((details, folder)) = result.details() else {
            return Some(status);
        };
        let details = details.to_owned();
        Some(
            status
                .when_some(folder.cloned(), |status, folder| {
                    status.child(crate::views::removal_result::show_folder(
                        "recording-result-show-folder",
                        folder,
                        cx,
                    ))
                })
                .child(kit::text_action(
                    "recording-result-copy",
                    i18n::t(Key::CommonCopyDetails, cx),
                    cx,
                    move |_, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(details.clone()));
                    },
                )),
        )
    }

    fn naming_edit_line(
        &self,
        target: EditTarget,
        id: impl Into<ElementId>,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.busy.is_none()
            && self.last_edit.as_ref() == Some(&target)
            && let Some(step) = self.undo_edits.last().filter(|step| step.target == target)
            && let Some(notice) = self.edit_status.get(&target)
            && notice.undo_step() == Some(&step.menu_step())
        {
            let text = self.notice_text(notice, cx);
            let expected = step.menu_step();
            let undo =
                button(
                    "naming-undo",
                    i18n::t(Key::MenuEditUndo, cx),
                    true,
                    cx,
                    move |this: &mut Self, window, cx| {
                        if this.undo_edits.last().is_some_and(|step| {
                            step.target == target && step.menu_step() == expected
                        }) {
                            this.replay_edit(false, window, cx);
                        }
                    },
                )
                .small()
                .outline()
                .accessibility_label(i18n::fmt(
                    Key::MenuEditUndoNamed,
                    &[("step", expected.kind.label_in(i18n::locale(cx)))],
                    cx,
                ));
            return Some(crate::ui::naming_popover::named_status(id, text, undo, cx));
        }
        self.edit_line(&target, id, cx)
            .map(IntoElement::into_any_element)
    }

    fn set_speaker_status_owner(
        &mut self,
        target: &EditTarget,
        from_voice_review: bool,
        update_settled: bool,
    ) {
        if let EditTarget::Speaker(speaker) = target {
            if from_voice_review {
                self.voice_review_status.insert(*speaker);
                if update_settled {
                    self.voice_review_edit = Some(*speaker);
                }
            } else {
                self.voice_review_status.remove(speaker);
                if self.voice_review_edit == Some(*speaker) {
                    self.voice_review_edit = None;
                }
            }
        }
    }

    fn write_refused_while_busy(&mut self, target: &EditTarget, cx: &mut Context<Self>) -> bool {
        let Some((active, wait)) = &self.busy else {
            return false;
        };
        if active != target {
            self.edit_status
                .insert(target.clone(), Notice::Failure(*wait));
            self.last_edit = Some(target.clone());
            cx.notify();
        }
        true
    }

    fn emit_write_result(&self, notice: &Notice, cx: &mut Context<Self>) {
        cx.emit(MeetingWriteResult {
            title: self.saved_title().map(str::to_owned),
            voice: self.notice_voice(notice),
            refresh: if matches!(
                notice,
                Notice::Saved {
                    refresh_failed: true,
                    ..
                }
            ) {
                self.vector_refresh_failed.clone()
            } else {
                None
            },
            notice: notice.clone(),
        });
    }

    /// Whether Needs review (a voice conflict card or its settled notice)
    /// owns `speaker`'s status and Undo controls instead of the Who spoke row.
    pub(super) fn voice_review_owns_status(&self, speaker: SpeakerId) -> bool {
        self.voice_review_status.contains(&speaker)
    }

    /// Runs one library edit, reports beside its control, then reloads.
    fn run_write_then<T: Send + 'static>(
        &mut self,
        target: EditTarget,
        wait: Key,
        window: &Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Library) -> Result<T> + Send + 'static,
        finish: impl FnOnce(&mut Self, Result<T>, &mut Window, &mut Context<Self>) -> Notice + 'static,
    ) {
        self.run_write_then_maybe(
            target,
            wait,
            window,
            cx,
            work,
            |view, result, window, cx| Some(finish(view, result, window, cx)),
        );
    }

    /// A check can open a confirmation without editing the library.
    fn run_write_then_maybe<T: Send + 'static>(
        &mut self,
        target: EditTarget,
        wait: Key,
        window: &Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Library) -> Result<T> + Send + 'static,
        finish: impl FnOnce(&mut Self, Result<T>, &mut Window, &mut Context<Self>) -> Option<Notice>
        + 'static,
    ) {
        let from_voice_review = std::mem::take(&mut self.next_write_from_voice_review);
        if self
            .busy
            .as_ref()
            .is_some_and(|(active, _)| active != &target)
        {
            self.set_speaker_status_owner(&target, from_voice_review, false);
        }
        if self.write_refused_while_busy(&target, cx) {
            return;
        }
        let speaker_focus = match &target {
            EditTarget::Speaker(speaker) => self.speaker_focus_return(*speaker, window, cx),
            _ => None,
        };
        let previous_voice_review_edit = self.voice_review_edit;
        let previous_voice_review_owned = match &target {
            EditTarget::Speaker(speaker) => {
                Some((*speaker, self.voice_review_status.contains(speaker)))
            }
            _ => None,
        };
        self.set_speaker_status_owner(&target, from_voice_review, true);
        self.busy = Some((target.clone(), wait));
        let previous_notice = self.edit_status.remove(&target);
        let previous_undo = self.undo.take();
        cx.notify();
        let lib = self.state.read(cx).library().clone();
        let task = cx.background_executor().spawn(async move { work(&lib) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |view, window, cx| {
                view.busy = None;
                let Some(notice) = finish(view, result, window, cx) else {
                    view.undo = previous_undo;
                    if let Some((speaker, owned)) = previous_voice_review_owned {
                        view.voice_review_edit = previous_voice_review_edit;
                        if owned {
                            view.voice_review_status.insert(speaker);
                        } else {
                            view.voice_review_status.remove(&speaker);
                        }
                    }
                    if let Some(previous) = previous_notice {
                        view.edit_status.insert(target, previous);
                    }
                    cx.notify();
                    return;
                };
                if notice.succeeded() {
                    view.speaker_focus_return = speaker_focus;
                }
                view.last_edit = Some(target.clone());
                if let (
                    EditTarget::LiveReview(decision),
                    Notice::Done(_) | Notice::LiveApplied { .. },
                ) = (&target, &notice)
                {
                    let next = view.data.as_ref().and_then(|data| {
                        let current = data
                            .live_review
                            .iter()
                            .position(|item| item.decision == *decision)?;
                        data.live_review.get(current + 1).map(|item| item.decision)
                    });
                    view.settled_live_focus = Some((*decision, next));
                }
                let action_changed = matches!(target, EditTarget::Action(_))
                    && matches!(notice, Notice::Done(_) | Notice::Attention(_));
                if matches!(notice, Notice::Attention(_)) {
                    // The file changed without a fresh, checked history step.
                    view.undo_edits.retain(|step| step.target != target);
                    view.redo_edits.retain(|step| step.target != target);
                }
                view.emit_write_result(&notice, cx);
                view.edit_status.insert(target, notice);
                view.state.update(cx, |s, cx| {
                    if action_changed {
                        s.library_changed(
                            &crate::watch::Changes {
                                index: true,
                                ..Default::default()
                            },
                            cx,
                        );
                    } else {
                        s.refresh_review_count(cx);
                    }
                });
                view.reload(window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    #[cfg(test)]
    fn last_notice(&self) -> Option<&Notice> {
        self.edit_status.get(self.last_edit.as_ref()?)
    }

    fn speaker_focus_return(
        &self,
        speaker: SpeakerId,
        window: &Window,
        cx: &App,
    ) -> Option<SpeakerFocusReturn> {
        let rows = &self.data.as_ref()?.speakers;
        let index = rows.iter().position(|row| row.id == speaker)?;
        let neighbours = [
            rows.get(index + 1).map(|row| row.id),
            index.checked_sub(1).map(|index| rows[index].id),
        ];
        let opener = window.focused(cx)?;
        let control = SPEAKER_CONTROLS
            .into_iter()
            .find(|control| self.speaker_focus.get(&(speaker, *control)) == Some(&opener))
            .or_else(|| (opener == self.speaker_list_focus).then_some(SpeakerControl::Row))
            .or_else(|| {
                let naming_speaker = self.naming.as_ref().and_then(NamingSession::speaker);
                (naming_speaker == Some(speaker)).then_some(SpeakerControl::Name)
            })?;
        Some(SpeakerFocusReturn {
            opener,
            speaker,
            control,
            neighbours,
        })
    }

    fn sync_speaker_focus(
        &mut self,
        data: &MeetingData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.speaker_focus
            .retain(|(id, _), _| data.speakers.iter().any(|row| row.id == *id));
        for row in &data.speakers {
            for control in SPEAKER_CONTROLS {
                self.speaker_focus
                    .entry((row.id, control))
                    .or_insert_with(|| cx.focus_handle());
            }
        }
        if !data
            .speakers
            .iter()
            .any(|row| Some(row.id) == self.selected_speaker)
        {
            self.selected_speaker = self
                .speaker_focus_return
                .as_ref()
                .into_iter()
                .flat_map(|restore| restore.neighbours.into_iter().flatten())
                .find(|id| data.speakers.iter().any(|row| row.id == *id))
                .or_else(|| data.speakers.first().map(|row| row.id));
        }
        if self.speaker_menu.as_ref().is_some_and(|menu| {
            menu.fence != SpeakerFence::of(&data.meeting)
                || !data.speakers.iter().any(|row| row.id == menu.speaker)
        }) {
            self.close_speaker_menu(window, cx);
        }
        let Some(restore) = self.speaker_focus_return.take() else {
            return;
        };
        if !restore.opener.is_focused(window) {
            return;
        }
        let target = if let Some(row) = data.speakers.iter().find(|row| row.id == restore.speaker) {
            let present = match restore.control {
                SpeakerControl::Accept | SpeakerControl::Reject => row.proposal.is_some(),
                SpeakerControl::Unconfirm => {
                    row.assignment == Assignment::Confirmed && row.confirmed_person.is_some()
                }
                SpeakerControl::Review => {
                    row.review_dismissed || row.assignment == Assignment::None
                }
                SpeakerControl::More => self.speaker_has_menu(row, data),
                SpeakerControl::Row | SpeakerControl::Name | SpeakerControl::Details => true,
            };
            let control = if present {
                restore.control
            } else {
                SpeakerControl::Name
            };
            if control == SpeakerControl::Row {
                None
            } else {
                self.speaker_focus.get(&(row.id, control))
            }
        } else {
            None
        };
        let fallback = if data.speakers.is_empty() && !data.speakers_without_evidence.is_empty() {
            &self.speaker_disclosure_focus
        } else {
            &self.speaker_list_focus
        };
        target.unwrap_or(fallback).focus(window, cx);
    }

    fn model_and_thresholds(&self, cx: &App) -> (String, Option<Thresholds>) {
        let config = self.state.read(cx).config();
        let model = config.profile.speaker_embedding.clone();
        let thresholds = config.thresholds(&model);
        (model, thresholds)
    }

    /// Names or confirms a speaker from a picker, proposal acceptance, or voice
    /// review card. Opened from transcript line `line` (its segments), a failure
    /// shows under that line instead of the speaker row.
    fn name_speaker(&mut self, request: SpeakerNaming, window: &Window, cx: &mut Context<Self>) {
        let model = self.model_and_thresholds(cx).0;
        let id = self.meeting_id.clone();
        let speaker_id = request.speaker_id;
        let from_voice_review = request.conflict_revision.is_some();
        let target = request
            .line
            .clone()
            .map_or(EditTarget::Speaker(speaker_id), EditTarget::Line);
        let history_target = target.clone();
        let (wait, failed) = if request.proposal.is_some() {
            (Key::MeetingWaitAccept, Key::MeetingFailureAccept)
        } else {
            (Key::MeetingWaitName, Key::MeetingFailureNameSpeaker)
        };
        let line_error = request.line.is_some();
        let picker_generation = request.picker_generation;
        self.next_write_from_voice_review = from_voice_review;
        self.run_write_then(
            target,
            wait,
            window,
            cx,
            move |lib| {
                name_with_history(
                    lib,
                    &id,
                    speaker_id,
                    request.choice.person_ref(),
                    &model,
                    request.proposal.as_ref(),
                    &request.fence,
                    request.conflict_revision.as_deref(),
                    true,
                )
            },
            move |view, result, window, cx| match result {
                Ok((naming, edit)) => {
                    if let Some(generation) = picker_generation {
                        view.finish_speaker_naming(speaker_id, generation, window, cx);
                    }
                    let step = view.remember_identity(
                        history_target,
                        MeetingEditKind::Identification,
                        edit,
                    );
                    view.state
                        .update(cx, |s, cx| s.recheck_requested(naming.learning.clone(), cx));
                    Notice::Identified {
                        naming: Box::new(naming),
                        step,
                    }
                }
                Err(e) if line_error => attribution_refusal(MeetingCause::from_core(&e)),
                Err(e) => Notice::identity_failure(failed, &e),
            },
        );
    }

    fn finish_speaker_naming(
        &mut self,
        speaker: SpeakerId,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.naming.as_ref().filter(|n| n.generation == generation) else {
            return;
        };
        if let Some(anchor) = &session.speaker_anchor {
            let focus = if *anchor == voice_review_naming_id(speaker).into() {
                &self.review_focus
            } else {
                &self.title_focus
            };
            if let Some(popover) = &session.popover {
                popover.dismiss_to(focus, window, cx);
            }
            self.end_naming(cx);
        } else {
            self.dismiss_naming(window, cx);
        }
    }

    fn shown_conflict_revision(&self, speaker: SpeakerId) -> Option<String> {
        self.voice_review_focus.get(&speaker)?;
        let meeting = &self.data.as_ref()?.meeting;
        Some(ops::speaker_revision(meeting, meeting.speaker(speaker)?))
    }

    /// The fence of the speakers the view shows now, if loaded.
    fn shown_fence(&self) -> Option<SpeakerFence> {
        self.data.as_ref().map(|d| SpeakerFence::of(&d.meeting))
    }

    pub fn accept_proposal(
        &mut self,
        speaker_id: SpeakerId,
        person: PersonId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fence) = self.shown_fence() else {
            return;
        };
        self.name_speaker(
            SpeakerNaming {
                speaker_id,
                choice: PersonChoice::Existing(person.clone()),
                fence,
                proposal: Some(person),
                conflict_revision: None,
                picker_generation: None,
                line: None,
            },
            window,
            cx,
        );
    }

    pub(super) fn name_voice_review_speaker(
        &mut self,
        speaker_id: SpeakerId,
        person: PersonId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(fence), Some(revision)) =
            (self.shown_fence(), self.shown_conflict_revision(speaker_id))
        else {
            return;
        };
        self.name_speaker(
            SpeakerNaming {
                speaker_id,
                choice: PersonChoice::Existing(person),
                fence,
                proposal: None,
                conflict_revision: Some(revision),
                picker_generation: None,
                line: None,
            },
            window,
            cx,
        );
    }

    pub fn reject_proposal(
        &mut self,
        speaker_id: SpeakerId,
        person: PersonId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fence) = self.shown_fence() else {
            return;
        };
        let Some(proposal) = self.data.as_ref().and_then(|data| {
            data.speakers
                .iter()
                .find(|row| row.id == speaker_id)?
                .proposal
                .as_ref()
                .filter(|proposal| proposal.person_id == person)
        }) else {
            return;
        };
        let name = proposal.name.clone();
        let (model, thresholds) = self.model_and_thresholds(cx);
        let id = self.meeting_id.clone();
        let cli = self.state.read(cx).cli().clone();
        self.run_write_then(
            EditTarget::Speaker(speaker_id),
            Key::MeetingWaitReject,
            window,
            cx,
            move |lib| {
                reject_proposal(
                    lib,
                    &id,
                    speaker_id,
                    &person,
                    &model,
                    thresholds.as_ref(),
                    &fence,
                    &cli,
                )
            },
            move |view, result, _, cx| match result {
                Ok(_) => {
                    view.state.update(cx, AppState::kick_jobs);
                    Notice::Rejected {
                        speaker: speaker_id,
                        name,
                    }
                }
                Err(e) => Notice::identity_failure(Key::MeetingFailureReject, &e),
            },
        );
    }

    pub fn unconfirm_speaker(
        &mut self,
        speaker_id: SpeakerId,
        person: PersonId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fence) = self.shown_fence() else {
            return;
        };
        let Some(name) = self.data.as_ref().and_then(|data| {
            let row = data.speakers.iter().find(|row| row.id == speaker_id)?;
            (row.confirmed_person.as_ref() == Some(&person)).then(|| row.name.clone())
        }) else {
            return;
        };
        let (model, thresholds) = self.model_and_thresholds(cx);
        let id = self.meeting_id.clone();
        let cli = self.state.read(cx).cli().clone();
        self.run_write_then(
            EditTarget::Speaker(speaker_id),
            Key::MeetingWaitUnconfirm,
            window,
            cx,
            move |lib| {
                unconfirm_with_history(
                    lib,
                    &id,
                    speaker_id,
                    &person,
                    &fence,
                    &model,
                    thresholds.as_ref(),
                    &cli,
                )
            },
            move |view, result, _, cx| match result {
                Ok((outcome, after_name, edit)) => {
                    view.remember_identity(
                        EditTarget::Speaker(speaker_id),
                        MeetingEditKind::RemovedIdentification,
                        edit,
                    );
                    view.state.update(cx, |s, cx| {
                        s.recheck_requested(outcome.learning, cx);
                        s.refresh_review_count(cx);
                    });
                    let next = match (outcome.after.assignment, after_name) {
                        (Assignment::Suggested, Some(other)) => {
                            Some((Key::MeetingVoiceSuggested, other))
                        }
                        (Assignment::Auto, Some(other)) => {
                            Some((Key::MeetingVoiceAutomatic, other))
                        }
                        _ => None,
                    };
                    Notice::Unconfirmed {
                        speaker: outcome.speaker_id,
                        name,
                        next,
                    }
                }
                Err(e) => Notice::identity_failure(Key::MeetingFailureUnconfirm, &e),
            },
        );
    }

    /// "Can't tell" (`dismissed`) or Restore for the speaker shown as
    /// `speaker`, against the speakers the view shows now; a dismissal offers
    /// Undo for [`UNDO_WINDOW`].
    pub fn set_dismissed(
        &mut self,
        speaker: SpeakerId,
        dismissed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.set_dismissed_from(speaker, dismissed, false, window, cx);
    }

    pub(super) fn dismiss_voice_review(
        &mut self,
        speaker: SpeakerId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.set_dismissed_from(speaker, true, true, window, cx);
    }

    fn set_dismissed_from(
        &mut self,
        speaker: SpeakerId,
        dismissed: bool,
        from_voice_review: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((fence, revision)) = self.data.as_ref().map(|d| {
            (
                SpeakerFence::of(&d.meeting),
                d.meeting
                    .speaker(speaker)
                    .map(|s| ops::speaker_revision(&d.meeting, s)),
            )
        }) else {
            return;
        };
        self.write_dismissed(
            speaker,
            fence,
            revision,
            dismissed,
            from_voice_review,
            window,
            cx,
        );
    }

    /// Undoes the last "Can't tell" while it is offered.
    pub fn undo_dismiss(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        if let Some(undo) = self.undo.take() {
            if self
                .undo_edits
                .last()
                .is_some_and(|step| step.target == EditTarget::Speaker(undo.speaker))
            {
                self.replay_edit(false, window, cx);
            } else {
                let from_voice_review = self.voice_review_owns_status(undo.speaker);
                self.write_dismissed(
                    undo.speaker,
                    undo.fence,
                    None,
                    false,
                    from_voice_review,
                    window,
                    cx,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_dismissed(
        &mut self,
        speaker: SpeakerId,
        fence: SpeakerFence,
        revision: Option<String>,
        dismissed: bool,
        from_voice_review: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.meeting_id.clone();
        let (action, failed) = if dismissed {
            (Key::MeetingWaitDismiss, Key::MeetingFailureDismiss)
        } else {
            (Key::MeetingWaitRestore, Key::MeetingFailureRestore)
        };
        let undo_fence = fence.clone();
        self.next_write_from_voice_review = from_voice_review;
        self.run_reversible_write(
            EditTarget::Speaker(speaker),
            history::Scope::Dismiss {
                speaker,
                fence: fence.clone(),
            },
            if dismissed {
                MeetingEditKind::CantTell
            } else {
                MeetingEditKind::Restore
            },
            action,
            window,
            cx,
            move |lib, scope| {
                ops::with_index(lib, |tx, index| {
                    scope.record(tx, &id, |tx| {
                        let op = if dismissed {
                            ReviewDismissal::Dismiss
                        } else {
                            ReviewDismissal::Restore
                        };
                        apply_review_dismissal(
                            tx,
                            index,
                            &id,
                            speaker,
                            &fence,
                            revision.as_deref(),
                            op,
                        )
                        .map(|(_, outcome)| outcome)
                    })
                })
            },
            move |view, result, _, cx| match result {
                Ok(outcome) => {
                    if outcome.dismissed {
                        view.offer_undo(outcome.speaker_id, undo_fence, cx);
                    }
                    Notice::Dismissal {
                        speaker: outcome.speaker_id,
                        dismissed: outcome.dismissed,
                    }
                }
                Err(e) => Notice::identity_failure(failed, &e),
            },
        );
    }

    fn offer_undo(&mut self, speaker: SpeakerId, fence: SpeakerFence, cx: &mut Context<Self>) {
        self.undo_generation += 1;
        let generation = self.undo_generation;
        self.undo = Some(UndoDismiss {
            speaker,
            fence,
            generation,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UNDO_WINDOW).await;
            this.update(cx, |view, cx| {
                if view
                    .undo
                    .as_ref()
                    .is_some_and(|u| u.generation == generation)
                {
                    if let Some(undo) = view.undo.take() {
                        view.undo_edits
                            .retain(|edit| edit.target != EditTarget::Speaker(undo.speaker));
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Merges, unmerges or separates speakers against the
    /// speakers the view shows now; the result or the refusal becomes the
    /// notice.
    pub fn change_grouping(
        &mut self,
        change: GroupingChange,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fence) = self.shown_fence() else {
            return;
        };
        let target = match &change {
            GroupingChange::Merge { members, .. } => members.first().copied(),
            GroupingChange::Unmerge { group } => self.data.as_ref().and_then(|data| {
                data.speakers
                    .iter()
                    .find(|row| row.merged.as_ref().is_some_and(|m| &m.group_id == group))
                    .map(|row| row.id)
            }),
            GroupingChange::NotSame { a, .. } => Some(*a),
        }
        .map_or(EditTarget::Speakers, EditTarget::Speaker);
        // A picker open on a speaker of this meeting no longer matches.
        self.end_naming(cx);
        let id = self.meeting_id.clone();
        let (model, thresholds) = self.model_and_thresholds(cx);
        let kind = match change {
            GroupingChange::Merge { .. } => MeetingEditKind::SpeakerMerge,
            GroupingChange::Unmerge { .. } => MeetingEditKind::SpeakerSeparation,
            GroupingChange::NotSame { .. } => MeetingEditKind::DifferentSpeakers,
        };
        let history_target = target.clone();
        self.run_write_then(
            target,
            Key::MeetingWaitUpdate,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    ops::record_review_edit(tx, index, &model, |tx, index| {
                        let (value, refresh) = match &change {
                            GroupingChange::Merge { kept, members } => {
                                let outcome = ops::group_speakers(
                                    tx,
                                    index,
                                    &id,
                                    *kept,
                                    members,
                                    GroupOrigin::User,
                                    &fence,
                                    &model,
                                    thresholds.as_ref(),
                                )?;
                                (
                                    GroupingResult::Merged {
                                        kept: outcome.group.kept,
                                        members: outcome.group.members,
                                        swapped: outcome.kept_swapped,
                                    },
                                    outcome.changed,
                                )
                            }
                            GroupingChange::Unmerge { group } => {
                                let saved =
                                    ops::ungroup_speakers(tx, index, &id, group, &fence)?.group;
                                (
                                    GroupingResult::Unmerged(
                                        std::iter::once(saved.kept).chain(saved.members).collect(),
                                    ),
                                    true,
                                )
                            }
                            GroupingChange::NotSame { a, b } => {
                                let saved = ops::mark_not_same(tx, index, &id, *a, *b, &fence)?;
                                (GroupingResult::Distinct(saved.pair), false)
                            }
                        };
                        if refresh {
                            broscribe_core::queue::request_vectors(tx, &id, None)?;
                        }
                        Ok((value, refresh))
                    })
                })
            },
            move |view, result, _, cx| match result {
                Ok(((value, refresh), edit)) => {
                    view.remember_identity(history_target, kind, edit);
                    if refresh {
                        view.state.update(cx, |state, cx| state.kick_jobs(cx));
                    }
                    Notice::Grouped(value)
                }
                Err(e) => Notice::identity_failure(Key::MeetingFailureGroup, &e),
            },
        );
    }

    pub fn add_tags(&mut self, tags: Vec<String>, window: &Window, cx: &mut Context<Self>) {
        self.write_tags(tags, Vec::new(), None, window, cx);
    }

    fn write_tags(
        &mut self,
        add: Vec<String>,
        remove: Vec<String>,
        draft: Option<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if add.is_empty() && remove.is_empty() {
            return;
        }
        let adding = remove.is_empty();
        let id = self.meeting_id.clone();
        let focus = remove.first().and_then(|tag| {
            let from = self.tag_focus.get(tag)?;
            if !from.is_focused(window) {
                return None;
            }
            let tags = self.data.as_ref()?.meeting.effective_tags();
            let next = tags.iter().position(|value| value == tag)? + 1;
            Some((from.clone(), tags.get(next).cloned()))
        });
        let (wait, failed, done) = if adding {
            (
                Key::MeetingWaitTag,
                Key::MeetingFailureAddTag,
                Key::MeetingEditTagsSaved,
            )
        } else {
            (
                Key::MeetingWaitUntag,
                Key::MeetingFailureRemoveTag,
                Key::MeetingEditTagRemoved,
            )
        };
        self.run_reversible_write(
            EditTarget::Tags,
            history::Scope::Tags,
            if adding {
                MeetingEditKind::AddTag
            } else {
                MeetingEditKind::RemoveTag
            },
            wait,
            window,
            cx,
            move |lib, _| edit_tags(lib, &id, &add, &remove),
            move |view, result, window, cx| match result {
                Ok(tags) => {
                    if draft.is_some_and(|sent| view.tag_input.read(cx).value().as_str() == sent) {
                        view.tag_input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                    }
                    if let Some((from, next)) = focus
                        && from.is_focused(window)
                    {
                        if let Some(target) = next
                            .filter(|tag| tags.contains(tag))
                            .and_then(|tag| view.tag_focus.get(&tag))
                        {
                            target.focus(window, cx);
                        } else if view.tag_open {
                            view.tag_input
                                .update(cx, |input, cx| input.focus(window, cx));
                        } else {
                            view.add_tag_focus.focus(window, cx);
                        }
                    }
                    Notice::Done(done)
                }
                Err(e) => Notice::failed(failed, &e),
            },
        );
    }

    pub fn remove_tag(&mut self, tag: String, window: &Window, cx: &mut Context<Self>) {
        self.write_tags(Vec::new(), vec![tag], None, window, cx);
    }

    fn set_action_status(
        &mut self,
        action: String,
        shown: crate::views::actions::data::StatusVersion,
        status: ActionStatus,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.meeting_id.clone();
        self.run_reversible_write(
            EditTarget::Action(action.clone()),
            history::Scope::Action(action.clone()),
            match status {
                ActionStatus::Done => MeetingEditKind::MarkDone,
                ActionStatus::Dropped => MeetingEditKind::DropAction,
                ActionStatus::Open => MeetingEditKind::ReopenAction,
            },
            Key::MeetingWaitAction,
            window,
            cx,
            move |lib, scope| {
                ops::with_index_checked(
                    lib,
                    || shown.check(lib, &id, &action),
                    |tx, index| {
                        scope.record(tx, &id, |tx| {
                            ops::set_action_status(tx, index, &id, &action, status)
                        })
                    },
                )
            },
            move |_, result, _, _| {
                Notice::action_result(
                    result,
                    match status {
                        ActionStatus::Done => Key::MeetingEditActionDone,
                        ActionStatus::Dropped => Key::MeetingEditActionDropped,
                        ActionStatus::Open => Key::MeetingEditActionOpen,
                    },
                )
            },
        );
    }

    fn open_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tag_open {
            self.edit_status.remove(&EditTarget::Tags);
            self.tag_open = true;
        }
        self.tag_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn close_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tag_open = false;
        self.tag_choice = None;
        self.tag_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.add_tag_focus.focus(window, cx);
        cx.notify();
    }

    fn tag_suggestions(&self, cx: &App) -> Vec<&str> {
        use broscribe_core::schema::fold_tag;
        let value = self.tag_input.read(cx).value();
        let prefix = fold_tag(value.rsplit(',').next().unwrap_or_default());
        let Some(data) = &self.data else {
            return Vec::new();
        };
        let current = data.meeting.effective_tags();
        data.library_tags
            .iter()
            .filter(|tag| {
                fold_tag(tag).starts_with(&prefix)
                    && !current
                        .iter()
                        .any(|existing| fold_tag(existing) == fold_tag(tag))
            })
            .take(8)
            .map(String::as_str)
            .collect()
    }

    fn complete_tag(value: &str, suggestion: &str) -> String {
        value.rsplit_once(',').map_or_else(
            || suggestion.to_owned(),
            |(prefix, _)| format!("{prefix}, {suggestion}"),
        )
    }

    fn choose_tag(&mut self, suggestion: &str, window: &mut Window, cx: &mut Context<Self>) {
        let draft = Self::complete_tag(&self.tag_input.read(cx).value(), suggestion);
        self.tag_choice = None;
        self.tag_input
            .update(cx, |input, cx| input.set_value(draft, window, cx));
        self.tag_input
            .update(cx, |input, cx| input.focus(window, cx));
        self.submit_tag(window, cx);
    }

    fn submit_tag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.write_refused_while_busy(&EditTarget::Tags, cx) {
            return;
        }
        let value = self.tag_input.read(cx).value().to_string();
        let completed = self
            .tag_choice
            .take()
            .and_then(|index| self.tag_suggestions(cx).get(index).copied())
            .map(|suggestion| Self::complete_tag(&value, suggestion));
        let mut tags = typed_tags(completed.as_deref().unwrap_or(&value));
        if let Some(data) = &self.data {
            use broscribe_core::schema::fold_tag;
            for tag in &mut tags {
                if let Some(existing) = data
                    .library_tags
                    .iter()
                    .find(|existing| fold_tag(existing) == fold_tag(tag))
                {
                    tag.clone_from(existing);
                }
            }
        }
        self.write_tags(tags, Vec::new(), Some(value), window, cx);
    }

    /// "Rename": a title field prefilled with the saved title.
    pub fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_rename_from(self.title_focus.clone(), window, cx);
    }

    fn start_rename_from(
        &mut self,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((input, _)) = &self.rename {
            input.update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        self.edit_status.remove(&EditTarget::Title);
        // The localized fallback is a label, never a draft to write to disk.
        let current = self.saved_title().unwrap_or_default().to_owned();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::MeetingHeaderTitle, cx))
                .default_value(current)
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.submit_rename(window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        );
        self.rename = Some((input, subscription));
        self.rename_opener = Some(opener);
        cx.notify();
    }

    pub fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_rename(true, window, cx);
    }

    fn finish_rename(&mut self, restore: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.rename = None;
        if let Some(opener) = self.rename_opener.take()
            && restore
        {
            opener.focus(window, cx);
        }
        cx.notify();
    }

    fn cancel_transient(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let transcript_visible = self.transcript_visible();
        let find_focused = transcript_visible && self.find_focused(window, cx);
        if self
            .line_edit
            .as_ref()
            .is_some_and(|edit| edit.form_focus.contains_focused(window, cx))
        {
            self.cancel_line_edit(window, cx);
        } else if self.rename.is_some() && self.rename_form_focus.contains_focused(window, cx) {
            self.cancel_rename(window, cx);
        } else if let Some(field) = self.date_edit.as_ref().map(|(field, _)| field.clone())
            && self.date_form_focus.contains_focused(window, cx)
        {
            // An open calendar closes first, back to its button.
            if field.update(cx, |field, cx| field.close(window, cx)) {
                field.focus_handle(cx).focus(window, cx);
            } else {
                self.close_date(window, cx);
            }
        } else if self.tag_open && self.tag_input.read(cx).focus_handle(cx).is_focused(window) {
            self.close_tag(window, cx);
        } else if find_focused && self.transcript_menu.is_none() {
            self.close_find(window, cx);
        } else if self
            .naming
            .as_ref()
            .is_some_and(|session| session.popover.is_none() && session.line().is_some())
        {
            self.dismiss_line_naming(window, cx);
        } else if self.pending_merge.is_some()
            && transcript_visible
            && (!self.find_open || self.merge_has_focus(window, cx))
        {
            self.dismiss_merge(window, cx);
        } else if self.line_clip.is_some()
            && transcript_visible
            && (!self.find_open || self.clip_focus.contains_focused(window, cx))
        {
            self.cancel_line_clip(window, cx);
        } else if self.find_open
            && transcript_visible
            && self.naming.is_none()
            && self.transcript_menu.is_none()
        {
            self.close_find(window, cx);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    /// The title typed in the open rename field, when it can be saved.
    fn rename_draft(&self, cx: &App) -> Option<String> {
        let (input, _) = self.rename.as_ref()?;
        let title = input.read(cx).value().trim().to_owned();
        (!title.is_empty() && self.saved_title() != Some(title.as_str())).then_some(title)
    }

    /// Saves the typed title through `title <id> --stdin`; the field closes
    /// only once it is saved, so a refusal keeps the draft.
    pub fn submit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self.rename_draft(cx) else {
            return;
        };
        let input = self.rename.as_ref().map(|(input, _)| input.entity_id());
        let sent = title.clone();
        let id = self.meeting_id.clone();
        let cli = self.state.read(cx).cli().clone();
        self.run_reversible_write(
            EditTarget::Title,
            history::Scope::Title,
            MeetingEditKind::Rename,
            Key::MeetingWaitTitle,
            window,
            cx,
            move |_, scope| Ok(scope.record_cli(run_rename(&cli, &id, &title, true))),
            move |view, result, window, cx| match result {
                Ok(Ok(key)) => {
                    if view.rename.as_ref().is_some_and(|(current, _)| {
                        Some(current.entity_id()) == input
                            && current.read(cx).value().trim() == sent
                    }) {
                        let restore = view.rename_form_focus.contains_focused(window, cx);
                        view.finish_rename(restore, window, cx);
                    }
                    Notice::Done(key)
                }
                Ok(Err(e)) => Notice::FailedWithCause(
                    Some(Key::MeetingFailureRename),
                    MeetingCause::Command(e),
                ),
                Err(e) => Notice::failed(Key::MeetingFailureRename, &e),
            },
        );
    }

    /// "Change date…": a date and time field with the start shown now.
    fn open_date(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.date_edit.is_none() {
            let Some(shown) = self.shown_start() else {
                return;
            };
            self.edit_status.remove(&EditTarget::Date);
            let field = cx.new(|cx| {
                let name = i18n::t(Key::ImportDate, cx);
                let mut field = kit::DateField::date_time("meeting-date", name, name, window, cx);
                field.set_date_time(Some(shown), window, cx);
                field
            });
            let changed = cx.subscribe(&field, |_, _, _: &kit::DateFieldEvent, cx| cx.notify());
            self.date_edit = Some((field, changed));
        }
        if let Some((field, _)) = &self.date_edit {
            field.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn close_date(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let restore = self.date_form_focus.contains_focused(window, cx);
        self.date_edit = None;
        if restore {
            self.delete_focus.focus(window, cx);
        }
        cx.notify();
    }

    /// The start in local time, to the minute the field can show.
    fn shown_start(&self) -> Option<chrono::NaiveDateTime> {
        use chrono::Timelike as _;
        let start = self.data.as_ref()?.meeting.started_at;
        let local = start.with_timezone(&chrono::Local).naive_local();
        local.with_second(0)?.with_nanosecond(0)
    }

    /// The date in the open field, when it can be saved. The date shown can
    /// be saved as it is while it is only the file's: that confirms it.
    fn date_draft(&self, cx: &App) -> Option<chrono::DateTime<chrono::FixedOffset>> {
        use chrono::TimeZone as _;
        let value = self.date_value(cx)?;
        if Some(value) == self.shown_start() {
            let meeting = &self.data.as_ref()?.meeting;
            return (!meeting.started_at_known).then_some(meeting.started_at);
        }
        let start = chrono::Local.from_local_datetime(&value).earliest()?;
        Some(start.fixed_offset())
    }

    /// The day and time in the open field, whether or not it can be saved.
    fn date_value(&self, cx: &App) -> Option<chrono::NaiveDateTime> {
        self.date_edit.as_ref()?.0.read(cx).date_time_value(cx)
    }

    fn submit_date(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(start) = self.date_draft(cx) else {
            return;
        };
        let sent = self.date_value(cx);
        let id = self.meeting_id.clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        self.run_reversible_write(
            EditTarget::Date,
            history::Scope::Start,
            MeetingEditKind::ChangeDate,
            Key::MeetingWaitSave,
            window,
            cx,
            move |lib, _| edit_start(lib, &data_dir, &id, start),
            move |view, result, window, cx| match result {
                Ok(outcome) => {
                    // A date picked while this one was saved stays.
                    if view.date_value(cx) == sent {
                        view.close_date(window, cx);
                    }
                    history::date_notice(&outcome, Key::MeetingEditDateSaved)
                }
                Err(e) => Notice::failed(Key::MeetingFailureDate, &e),
            },
        );
    }

    /// "Delete meeting": opens the confirmation, which first asks the CLI
    /// what deleting would remove.
    #[cfg(test)]
    pub(crate) fn open_delete(&mut self, cx: &mut Context<Self>) {
        self.open_delete_with_title(self.saved_title().map(str::to_owned), cx);
    }

    fn open_delete_with_title(&mut self, title: Option<String>, cx: &mut Context<Self>) {
        if self.delete.is_some() {
            return;
        }
        let state = self.state.clone();
        let id = self.meeting_id.clone();
        let prompt = cx.new(|cx| DeleteMeetingPrompt::with_title(state, id, title, cx));
        let subscription = cx.subscribe(&prompt, |this, _, ev: &DeleteEvent, cx| {
            this.delete = None;
            match ev {
                DeleteEvent::Deleted { .. } => {
                    this.stop_owned_playback(cx);
                    if !this.embedded {
                        this.state
                            .update(cx, |state, cx| state.navigate(Route::Meetings, cx));
                    }
                }
                DeleteEvent::Cancelled => {}
            }
            cx.notify();
        });
        self.delete = Some((prompt, subscription));
        cx.notify();
    }

    pub(crate) fn present_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.present_delete_from(
            self.delete_focus.clone(),
            self.saved_title().map(str::to_owned),
            window,
            cx,
        );
    }

    pub(crate) fn confirm_meeting_retry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.write_in_flight() || self.dialog_open() {
            return false;
        }
        self.present_delete_from(self.delete_focus.clone(), None, window, cx);
        true
    }

    fn present_delete_from(
        &mut self,
        opener: gpui::FocusHandle,
        title: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.delete.is_none() && self.export.is_none() && !window.has_active_dialog(cx) {
            self.open_delete_with_title(title, cx);
            if let Some((prompt, _)) = &self.delete {
                DeleteMeetingPrompt::present(prompt, opener, window, cx);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn delete_prompt(&self) -> Option<&Entity<DeleteMeetingPrompt>> {
        self.delete.as_ref().map(|(prompt, _)| prompt)
    }

    /// Opens the person picker for `speaker_id` (Speakers tab).
    pub fn start_naming(
        &mut self,
        speaker_id: SpeakerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_naming_at(speaker_id, None, window, cx);
    }

    fn start_voice_review_naming(
        &mut self,
        speaker: SpeakerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(focus) = self.voice_review_focus.get(&speaker) else {
            return;
        };
        self.start_naming_at(
            speaker,
            Some((voice_review_naming_id(speaker).into(), focus.naming.clone())),
            window,
            cx,
        );
    }

    fn start_naming_at(
        &mut self,
        speaker_id: SpeakerId,
        anchor: Option<(ElementId, gpui::FocusHandle)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_picker(NamingTarget::Speaker(speaker_id), anchor, window, cx);
    }

    /// Opens the person picker for transcript line `ix`, with the segment
    /// fingerprints taken now. The scope starts at "All of Voice N's lines"
    /// (only "Only this line" when the line has no speaker).
    pub fn start_line_naming(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open_line_naming(ix, None, window, cx);
    }

    fn open_line_naming(
        &mut self,
        ix: usize,
        scope: Option<NamingScope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = self.data.as_ref() else {
            return;
        };
        if self.translation.active() || !data.meeting.import_kind.is_meeting() {
            return;
        }
        let Some(line) = data.lines.get(ix) else {
            return;
        };
        let Some(fingerprints) = data.unique_line_fingerprints(&line.segment_ids) else {
            return;
        };
        let target = NamingTarget::Line {
            speaker: line.speaker,
            segment_ids: line.segment_ids.clone(),
            fingerprints,
            scope: if line.speaker.is_some() {
                scope.unwrap_or(NamingScope::SpeakerLines)
            } else {
                NamingScope::ThisLine
            },
        };
        self.edit_status
            .remove(&EditTarget::Line(line.segment_ids.clone()));
        self.set_tab(MeetingTab::Transcript, cx);
        self.close_merge(cx);
        self.select_transcript_row(ix, window, cx);
        self.open_picker(target, None, window, cx);
    }

    fn open_picker(
        &mut self,
        target: NamingTarget,
        anchor: Option<(ElementId, gpui::FocusHandle)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = self.data.as_ref() else {
            return;
        };
        let Some(label) = target.picker_label(data, i18n::locale(cx)) else {
            return;
        };
        let speaker_anchor = anchor.as_ref().map(|(id, _)| id.clone());
        let conflict_revision = match (&target, &speaker_anchor) {
            (NamingTarget::Speaker(speaker), Some(anchor))
                if *anchor == voice_review_naming_id(*speaker).into() =>
            {
                let Some(revision) = self.shown_conflict_revision(*speaker) else {
                    return;
                };
                Some(revision)
            }
            _ => None,
        };
        let fence = SpeakerFence::of(&data.meeting);
        let voice = match &target {
            NamingTarget::Speaker(speaker) => Some(*speaker),
            NamingTarget::Line { speaker, .. } => *speaker,
        }
        .and_then(|speaker| VoiceTarget::of(&data.meeting, speaker))
        .map(std::sync::Arc::new);
        if matches!(target, NamingTarget::Speaker(_)) {
            self.set_tab(MeetingTab::Speakers, cx);
        }
        self.naming_generation += 1;
        let generation = self.naming_generation;
        let opener = anchor
            .map(|(_, focus)| focus)
            .unwrap_or_else(|| match &target {
                NamingTarget::Speaker(_) => window
                    .focused(cx)
                    .unwrap_or_else(|| self.speaker_list_focus.clone()),
                NamingTarget::Line { .. } => self
                    .active_transcript_row()
                    .map(|ix| self.transcript_rows[ix].clone())
                    .unwrap_or_else(|| self.detail_focus.clone()),
            });
        let picker =
            crate::ui::naming_popover::picker(self.state.clone(), label, voice, window, cx);
        let view = cx.weak_entity();
        let popover = if let NamingTarget::Line { segment_ids, .. } = &target {
            self.remeasure_transcript_line(segment_ids);
            picker.update(cx, |picker, _| picker.set_cancel_button(false));
            picker.read(cx).search_focus(cx).focus(window, cx);
            None
        } else {
            Some(crate::ui::naming_popover::NamingPopover::open(
                opener,
                &picker,
                move |window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.naming_is(generation) {
                            this.dismiss_naming(window, cx);
                        }
                    });
                },
                window,
                cx,
            ))
        };
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this: &mut Self, _, ev: &PersonPickerEvent, window, cx| match ev {
                PersonPickerEvent::Picked(choice) => {
                    this.choose(generation, choice.clone(), window, cx)
                }
                PersonPickerEvent::Cancelled => {
                    if this.naming_is(generation) {
                        this.dismiss_naming(window, cx);
                    }
                }
            },
        );
        self.naming = Some(NamingSession {
            target,
            speaker_anchor,
            conflict_revision,
            fence,
            generation,
            picker,
            popover,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// The open picker, if any.
    pub fn picker(&self) -> Option<&Entity<PersonPicker>> {
        self.naming.as_ref().map(|n| &n.picker)
    }

    /// The scope of the open line picker, if one is open.
    pub fn naming_scope(&self) -> Option<NamingScope> {
        match self.naming.as_ref().map(|n| &n.target) {
            Some(NamingTarget::Line { scope, .. }) => Some(*scope),
            _ => None,
        }
    }

    /// Switches the open line picker's scope; "All of Voice N's lines" only
    /// when the line has a speaker.
    pub fn set_naming_scope(&mut self, new: NamingScope, cx: &mut Context<Self>) {
        if let Some(NamingTarget::Line { speaker, scope, .. }) =
            self.naming.as_mut().map(|n| &mut n.target)
            && *scope != new
            && (new == NamingScope::ThisLine || speaker.is_some())
        {
            *scope = new;
            cx.notify();
        }
    }

    #[cfg(test)]
    fn line_error(&self, cx: &App) -> Option<(Vec<u32>, String)> {
        let target = self.last_edit.as_ref()?;
        match (target, self.edit_status.get(target)?) {
            (EditTarget::Line(ids), notice) if notice.kind() == StatusKind::Failed => {
                Some((ids.clone(), self.notice_text(notice, cx)))
            }
            _ => None,
        }
    }

    fn naming_is(&self, generation: u64) -> bool {
        self.naming
            .as_ref()
            .is_some_and(|n| n.generation == generation)
    }

    /// A choice from the picker of session `generation`: names what the
    /// picker was opened for while the session, the route, the tab and the
    /// meeting's speakers or lines are unchanged.
    fn choose(
        &mut self,
        generation: u64,
        choice: PersonChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.naming.as_ref().filter(|n| n.generation == generation) else {
            return;
        };
        let visible = match session.target {
            NamingTarget::Speaker(_) => self.speakers_visible(),
            NamingTarget::Line { .. } => self.transcript_visible(),
        };
        let current = matches!(self.state.read(cx).route(), Route::Meeting { id } if *id == self.meeting_id)
            && visible
            && self
                .data
                .as_ref()
                .is_some_and(|d| naming_still_valid(session, d));
        if !current {
            self.end_naming(cx);
            return;
        }
        let fence = session.fence.clone();
        let conflict_revision = session.conflict_revision.clone();
        match session.target.clone() {
            NamingTarget::Speaker(speaker) => self.name_speaker(
                SpeakerNaming {
                    speaker_id: speaker,
                    choice,
                    fence,
                    proposal: None,
                    conflict_revision,
                    picker_generation: Some(generation),
                    line: None,
                },
                window,
                cx,
            ),
            NamingTarget::Line {
                speaker: Some(speaker),
                segment_ids,
                scope: NamingScope::SpeakerLines,
                ..
            } => self.name_speaker(
                SpeakerNaming {
                    speaker_id: speaker,
                    choice,
                    fence,
                    proposal: None,
                    conflict_revision: None,
                    picker_generation: Some(generation),
                    line: Some(segment_ids),
                },
                window,
                cx,
            ),
            NamingTarget::Line {
                segment_ids,
                fingerprints,
                ..
            } => self.attribute(
                segment_ids,
                fingerprints,
                Some(choice),
                Some(generation),
                fence,
                window,
                cx,
            ),
        }
    }

    /// The live decision `decision` awaiting review, as loaded.
    fn live_review_item(&self, decision: u64) -> Option<&LiveReviewItem> {
        self.data
            .as_ref()?
            .live_review
            .iter()
            .find(|item| item.decision == decision)
    }

    /// Plays (or stops) the stretch of the recording a live decision
    /// covers; the playback bar pauses meanwhile (one player owner).
    pub fn toggle_live_review_audio(&mut self, decision: u64, cx: &mut Context<Self>) {
        let key = live_review_key(decision);
        if self.samples.is_playing(&key) || self.samples.is_pending(&key) {
            self.samples.stop(&self.state, cx);
            cx.notify();
            return;
        }
        let (Some(item), Some(source)) = (self.live_review_item(decision), self.sample_source())
        else {
            return;
        };
        let clip = Clip {
            source,
            start_s: item.from_s,
            end_s: item.to_s,
        };
        self.play_sample(key, clip, cx);
    }

    /// Shows the transcript at the first line a live decision touches.
    pub fn show_live_review(&mut self, decision: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(segment) = self
            .live_review_segments
            .get(&decision)
            .and_then(|segments| {
                self.data.as_ref()?.lines.iter().find_map(|line| {
                    line.segment_ids
                        .iter()
                        .find(|id| segments.contains(id))
                        .copied()
                })
            })
        else {
            return;
        };
        self.show_review_segment(segment, window, cx);
    }

    fn show_review_segment(&mut self, segment: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.set_tab(MeetingTab::Transcript, cx);
        self.reviewed_line = Some(segment);
        self.reveal_transcript_segment(segment, true, window, cx);
    }

    /// The user's explicit correction of the lines a live decision touches:
    /// names them as said during the recording, through the CLI against the
    /// speakers shown, like any line correction; that settles the decision.
    pub fn apply_live_review(&mut self, decision: u64, window: &Window, cx: &mut Context<Self>) {
        let Some((item, fence)) = self.data.as_ref().and_then(|d| {
            let item = d.live_review.iter().find(|i| i.decision == decision)?;
            Some((item.clone(), SpeakerFence::of(&d.meeting)))
        }) else {
            return;
        };
        let Some(person) = item.person_id.clone() else {
            return;
        };
        if item.lines.is_empty() {
            return;
        }
        let id = self.meeting_id.clone();
        let cli = self.state.read(cx).cli().clone();
        let count = item.lines.len();
        self.run_write_then(
            EditTarget::LiveReview(decision),
            Key::MeetingWaitCorrect,
            window,
            cx,
            move |lib| {
                Ok(attribute_line(
                    lib,
                    &cli,
                    &id,
                    &item.lines,
                    Some(person.as_str()),
                    &fence,
                ))
            },
            move |_, result, _, _| match result {
                Ok(Ok(name)) => Notice::LiveApplied {
                    count: count as u64,
                    name,
                },
                Ok(Err(e)) => attribution_refusal(MeetingCause::Command(e)),
                Err(e) => attribution_refusal(MeetingCause::from_core(&e)),
            },
        );
    }

    /// "Leave as transcribed": settles a live decision without changing any
    /// line ([`ops::dismiss_live_review`]), fenced by the item exactly as
    /// shown (`decision` and `review_key`): a decision that changed since is
    /// refused and the meeting reloads.
    pub fn leave_live_review(&mut self, decision: u64, window: &Window, cx: &mut Context<Self>) {
        let Some(key) = self
            .live_review_item(decision)
            .map(|i| i.review_key.clone())
        else {
            return;
        };
        let id = self.meeting_id.clone();
        self.run_write_then(
            EditTarget::LiveReview(decision),
            Key::MeetingWaitReview,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    ops::dismiss_live_review(tx, index, &id, decision, &key)
                })
            },
            |_, result, _, _| match result {
                Ok(outcome) if !outcome.changed => Notice::Done(Key::MeetingLiveSettled),
                Ok(_) => Notice::Done(Key::MeetingLiveLeft),
                Err(e) if e.code() == ops::STALE_REVIEW => Notice::Failure(Key::MeetingVoiceStale),
                Err(e) => attribution_refusal(MeetingCause::from_core(&e)),
            },
        );
    }

    /// "Use the speaker's name" on corrected line `ix`: removes its overlay.
    pub fn clear_line(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.translation.active() {
            return;
        }
        let Some(line) = self.data.as_ref().and_then(|d| d.lines.get(ix)) else {
            return;
        };
        if line.line_person.is_none() {
            return;
        }
        let segment_ids = line.segment_ids.clone();
        let Some((fingerprints, fence)) = self.data.as_ref().and_then(|d| {
            Some((
                d.unique_line_fingerprints(&segment_ids)?,
                SpeakerFence::of(&d.meeting),
            ))
        }) else {
            return;
        };
        self.dismiss_line_naming(window, cx);
        self.attribute(segment_ids, fingerprints, None, None, fence, window, cx);
    }

    /// Writes (or with `None` removes) one line's person through the CLI
    /// (off the UI thread) against the speakers `fence` the line was read
    /// with, then reloads; a refusal shows under the line and keeps its
    /// picker open.
    #[allow(clippy::too_many_arguments)]
    fn attribute(
        &mut self,
        segment_ids: Vec<u32>,
        fingerprints: Vec<SegmentFingerprint>,
        choice: Option<PersonChoice>,
        generation: Option<u64>,
        fence: SpeakerFence,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.meeting_id.clone();
        let cli = self.state.read(cx).cli().clone();
        self.run_reversible_write(
            EditTarget::Line(segment_ids.clone()),
            history::Scope::Line {
                fingerprints: fingerprints.clone(),
                fence: fence.clone(),
            },
            MeetingEditKind::LineName,
            Key::MeetingWaitLine,
            window,
            cx,
            move |lib, scope| {
                let person = choice.as_ref().map(PersonChoice::person_ref);
                Ok(scope.record_cli(run_attribution(
                    lib,
                    &cli,
                    &id,
                    person.is_none(),
                    attribute_input(&fingerprints, person, &fence, true),
                )))
            },
            move |view, result, window, cx| match result {
                Ok(Ok(name)) => {
                    view.state.update(cx, AppState::kick_jobs);
                    if generation.is_some_and(|g| view.naming_is(g)) {
                        view.dismiss_line_naming(window, cx);
                    }
                    match name {
                        Some(name) => Notice::LineNamed { name, step: None },
                        None => Notice::Done(Key::MeetingEditLineRestored),
                    }
                }
                Ok(Err(e)) => attribution_refusal(MeetingCause::Command(e)),
                Err(e) => attribution_refusal(MeetingCause::from_core(&e)),
            },
        );
    }

    fn dismiss_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.speakers_visible()
            && let Some(session) = self.naming.as_ref()
            && matches!(session.target, NamingTarget::Speaker(_))
        {
            if let Some(popover) = &session.popover {
                popover.dismiss(window, cx);
            }
            self.end_naming(cx);
        } else {
            self.dismiss_line_naming(window, cx);
        }
    }

    /// Closes the picker; later choices from it are ignored.
    fn end_naming(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.naming.take() {
            if let Some(ids) = session.line() {
                self.remeasure_transcript_line(ids);
            }
            self.naming_generation += 1;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn credit_line(&self, cx: &App) -> Option<(String, String)> {
        let result = self.data.as_ref()?.meeting.enrichment.as_ref()?;
        let provider = self.state.read(cx).provider_name(&result.provider)?;
        Some(enrichment_credit(
            result,
            provider,
            (
                &local_date_time_in(i18n::locale(cx), &result.created_at),
                &spoken_date_time_in(i18n::locale(cx), &result.created_at),
            ),
        ))
    }

    fn prepare_render(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Snapshot whether the currently playing line is outside the viewport
        // before any `set_stacked`, `rem` resplice, or uniform height re-hint
        // demotes measured rows back to unmeasured for this frame (preserving
        // the prior snapshot if a row was just invalidated before render).
        self.snapshot_playback_away();
        self.transcript_invalidated = false;
        let rem = window.rem_size();
        let size = self.content_size.unwrap_or_else(|| window.viewport_size());
        let width = size.width;
        // A wide, short window also needs a scrollable header. Measure the
        // actual content area after the shell, sidebar and notices.
        self.set_stacked(width < rem * 56. || size.height < rem * 35., window, cx);
        self.shown_wide |= !self.stacked && self.content_size.is_some();
        if width < rem * 40. {
            self.header_narrow = true;
        }
        let Some(data) = self.data.as_ref() else {
            return;
        };
        if self.transcript_rem != rem {
            let old_rem = self.transcript_rem;
            self.transcript_rem = rem;
            let mut scroll = self.transcript_list.logical_scroll_top();
            if old_rem > gpui::Pixels::ZERO && scroll.offset_in_item > gpui::Pixels::ZERO {
                scroll.offset_in_item *= rem / old_rem;
            }
            let count = self.transcript_list.item_count();
            let handles = self
                .stacked
                .then(|| Some(self.page_start_focus.clone()))
                .into_iter()
                .chain(self.transcript_rows.iter().cloned().map(Some));
            self.transcript_list.splice_focusable(0..count, handles);
            self.hint_transcript_row_heights();
            self.place_transcript().scroll_to(scroll);
            if scroll.offset_in_item > gpui::Pixels::ZERO && scroll.item_ix < count {
                // Re-arm GPUI's `PendingScroll::Absolute` clamp so reducing
                // text size (collapsing wrapped lines) never overshoots the
                // row's new measured height.
                self.transcript_list
                    .remeasure_items(scroll.item_ix..scroll.item_ix + 1);
            }
            self.transcript_hinted_width = None;
        } else {
            // GPUI clears `size_hint` on first layout and width changes; re-seed
            // uniform row-height estimates once the viewport width settles so
            // scrolling upward from deep in a long transcript stays proportional
            // without measuring all rows up front.
            let viewport_width = self.transcript_list.viewport_bounds().size.width;
            if viewport_width > gpui::Pixels::ZERO
                && self.transcript_hinted_width != Some(viewport_width)
            {
                self.transcript_hinted_width = Some(viewport_width);
                self.hint_transcript_row_heights();
            }
        }
        let state = self.state.read(cx);
        let data_dir = &state.paths().data_dir;
        let setup_finished = state
            .config()
            .setup
            .completed_steps
            .iter()
            .any(|step| step == super::setup::ASSISTANT_DONE);
        if setup_finished
            && self.setup_tips[0].is_none()
            && !data.lines.is_empty()
            && data.meeting.processing.status == ProcessingStatus::Done
        {
            let asr = &state.config().profile.asr;
            match &self.word_tip_model {
                Some((model, result)) if model == asr => {
                    if *result == Some(true) {
                        self.setup_tips[0] =
                            Some(crate::ui::once::claim(data_dir, "setup-words-tip"));
                    }
                }
                _ => {
                    let asr = asr.clone();
                    let catalog = state.model_catalog().clone();
                    let (loaded, has_error) = {
                        let catalog = catalog.read(cx);
                        (catalog.loaded(), catalog.error().is_some())
                    };
                    if loaded && !has_error {
                        let accepts_words = catalog
                            .read(cx)
                            .list()
                            .rows
                            .iter()
                            .any(|row| row.id == asr && row.accepts_hotwords == Some(true));
                        self.word_tip_model = Some((asr, Some(accepts_words)));
                        if accepts_words {
                            self.setup_tips[0] =
                                Some(crate::ui::once::claim(data_dir, "setup-words-tip"));
                        }
                    } else {
                        self.word_tip_model = Some((asr, None));
                        cx.spawn(async move |_, cx| {
                            catalog.update(cx, |catalog, cx| {
                                if has_error {
                                    catalog.schedule_refresh(cx);
                                } else {
                                    catalog.ensure_loaded(cx);
                                }
                            });
                        })
                        .detach();
                    }
                }
            }
        }
        if setup_finished
            && self.setup_tips[1].is_none()
            && data.participants.is_empty()
            && broscribe_platform_native::NativePlatform::system_settings().host_platform()
                == broscribe_platform::HostPlatform::MacOs
        {
            self.setup_tips[1] = Some(crate::ui::once::claim(data_dir, "setup-calendars-tip"));
        }
    }

    fn check_review_note(
        &mut self,
        position: usize,
        revision: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.meeting_id.clone();
        self.run_write_then(
            EditTarget::ReviewNote(revision.clone()),
            Key::MeetingWaitNote,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    ops::dismiss_review_note(tx, index, &id, position, &revision)
                })
            },
            |this, result, window, cx| match result {
                Ok(()) => {
                    if this.data.as_ref().is_some_and(|data| {
                        banner_notes(&data.meeting, &data.live_review).len() > 1
                            || speakers_to_name(data) > 0
                            || !data.live_review.is_empty()
                            || voice_review_rows(data).next().is_some()
                    }) {
                        this.review_focus.focus(window, cx);
                    } else {
                        this.detail_focus.focus(window, cx);
                    }
                    Notice::Done(Key::MeetingEditChecked)
                }
                Err(error) => Notice::failed(Key::MeetingFailureCheckNote, &error),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use broscribe_core::schema::{
        Centroid, Handling, Participant, Person, Recording, Segment, Source, Speaker,
    };
    use chrono::DateTime;
    use gpui::{TestAppContext, WindowHandle};

    use super::*;
    use crate::views::person_picker::fixtures::{self, Synthetic};

    const MODEL: &str = "test-embedder";

    fn sid(n: u32) -> SpeakerId {
        SpeakerId::new(n).unwrap()
    }

    fn seg(id: u32, speaker: u32, start: f64, text: &str) -> Segment {
        Segment::new(id, "t0", Some(sid(speaker)), start, start + 2.0, text)
    }

    fn meeting() -> Meeting {
        let started = DateTime::parse_from_rfc3339("2026-11-02T10:00:00Z").unwrap();
        let mut m = Meeting::new(
            MeetingId::parse("m-0000a1").unwrap(),
            Source::Import,
            started,
        );
        m.title = Some("Sync".into());
        m.duration_s = 60.0;
        m.processing.status = ProcessingStatus::Done;
        let mut s1 = Speaker::new(sid(1), "t0");
        s1.talk_s = 20.0;
        s1.centroid = Some(Centroid::new(MODEL, &[1.0, 0.0, 0.0, 0.0], 3));
        m.speakers = vec![s1, Speaker::new(sid(2), "t0")];
        m.segments = vec![
            seg(0, 1, 0.0, "hello"),
            seg(1, 1, 2.5, " there "),
            seg(2, 2, 6.0, "hi"),
            seg(3, 1, 9.0, ""),
            seg(4, 1, 12.0, "bye"),
        ];
        m
    }

    #[test]
    fn transcript_merges_turns_and_finds_the_current_line() {
        let lines = shown_lines(&meeting(), &PeopleLookup::default());
        let shown: Vec<String> = lines.iter().map(|l| l.display(NameStyle::Plain)).collect();
        assert_eq!(
            shown,
            [
                "[00:00:00] Voice 1: hello there",
                "[00:00:06] Voice 2: hi",
                "[00:00:12] Voice 1: bye",
            ]
        );
        assert_eq!(line_at(&lines, -1.0), None);
        assert_eq!(line_at(&lines, 0.0), Some(0));
        assert_eq!(line_at(&lines, 5.9), Some(0));
        assert_eq!(line_at(&lines, 6.0), Some(1));
        assert_eq!(line_at(&lines, 100.0), Some(2));
    }

    #[test]
    fn rows_and_chips_show_names_and_proposals() {
        let ana = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "Ana");
        let people = PeopleLookup::new([ana.clone()]);
        let mut m = meeting();
        m.speakers[0].person_id = Some(ana.id.clone());
        m.speakers[0].assignment = Assignment::Auto;
        m.speakers[0].score = Some(0.8);
        m.participants = vec![
            Participant {
                person_id: Some(ana.id.clone()),
                name: Some("Ana".into()),
                ..Participant::default()
            },
            Participant {
                email: Some("bia@example.com".into()),
                ..Participant::default()
            },
        ];
        assert_eq!(
            participant_chips(&m, &people)
                .into_iter()
                .map(|chip| chip.name)
                .collect::<Vec<_>>(),
            ["Ana", "bia@example.com"]
        );
        let rows = speaker_rows(&m, &people);
        assert_eq!(rows[0].label_in(Locale::EnUs), "Ana");
        assert_eq!(rows[0].assignment, Assignment::Auto);
        assert_eq!(rows[0].proposal.as_ref().unwrap().person_id, ana.id);
        assert_eq!(rows[1].label_in(Locale::EnUs), "Voice 2");
        assert_eq!(rows[1].assignment, Assignment::None);
        assert!(rows[1].proposal.is_none());
    }

    fn library_with(m: &Meeting) -> (tempfile::TempDir, Library) {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        lib.write(|tx| {
            tx.create_meeting_dir(m)?;
            tx.save_meeting(m)
        })
        .unwrap();
        (dir, lib)
    }

    #[test]
    fn naming_applies_the_centroid_and_queues_confirmation() {
        use crate::views::retention_fixtures::due_recording;

        let m = meeting();
        let (_dir, lib) = library_with(&m);
        let unrelated = MeetingId::random();
        let audio = [&m.id, &unrelated].map(|id| due_recording(&lib, id));
        let naming =
            name_speaker_and_queue(&lib, &m.id, sid(1), "Ana", MODEL, &SpeakerFence::of(&m))
                .unwrap();
        assert_eq!(naming.person_name.text_in(Locale::FrFr), "Ana");
        assert!(naming.voiceprint_added);

        let saved = lib.load_meeting(&m.id).unwrap();
        let speaker = saved.speaker(sid(1)).unwrap();
        assert_eq!(speaker.assignment, Assignment::Confirmed);
        let person = speaker.person_id.clone().unwrap();

        let jobs = Queue::open(lib.root()).unwrap().list(CONFIRM_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].key.split_once("/explicit/").unwrap().0,
            format!("{}/S1/{person}/{MODEL}", m.id)
        );
        assert_eq!(jobs[0].input["speaker_id"], "S1");
        assert_eq!(jobs[0].input["meeting_id"], m.id.as_str());
        assert_eq!(jobs[0].input["person_id"], person.as_str());
        assert!(audio.iter().all(|path| path.is_file()));
        // Core requested the recheck of other speakers, this meeting first;
        // nobody else was named by the naming itself.
        let recheck = Queue::open(lib.root())
            .unwrap()
            .get(&naming.learning.job_id)
            .unwrap();
        assert_eq!(recheck.kind, broscribe_core::learning::REIDENTIFY_KIND);
        assert_eq!(naming.learning.source_meeting.as_ref(), Some(&m.id));
        assert!(
            saved
                .speakers
                .iter()
                .filter(|s| s.id != sid(1))
                .all(|s| s.assignment != Assignment::Confirmed)
        );
    }

    #[test]
    fn vanished_recording_is_marked_missing() {
        let mut m = meeting();
        m.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: "audio.m4a".into(),
            original_path: None,
            sha256: "ab".repeat(32),
            source_sha256: None,
            sources: Vec::new(),
            bytes: 10,
            retention_override: None,
            delete_after: None,
        });
        let (dir, lib) = library_with(&m);
        let data = load_meeting_data(&lib, &m.id, dir.path()).unwrap();
        assert!(matches!(data.audio, AudioSource::Missing { .. }));
        let saved = lib.load_meeting(&m.id).unwrap();
        assert_eq!(saved.recording.unwrap().state, RecordingState::Missing);
    }

    #[test]
    fn available_recording_reports_its_cache() {
        let mut m = meeting();
        let sha = "cd".repeat(32);
        m.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: "audio.ogg".into(),
            original_path: None,
            sha256: sha.clone(),
            source_sha256: None,
            sources: Vec::new(),
            bytes: 10,
            retention_override: None,
            delete_after: None,
        });
        let (dir, lib) = library_with(&m);
        let audio_path = lib.meeting_dir(&m.id).unwrap().join("audio.ogg");
        std::fs::write(&audio_path, b"ogg").unwrap();
        let cache_dir = dir.path().join("cache");
        let data = load_meeting_data(&lib, &m.id, &cache_dir).unwrap();
        assert_eq!(
            data.audio,
            AudioSource::Available {
                path: audio_path.clone(),
                sha256: sha.clone(),
                cache: ops::playback_cache_candidate(&cache_dir, m.started_at, &sha, 1).unwrap(),
                cache_ready: false,
            }
        );
        let job = enqueue_playback_cache(&lib, &m.id, &sha).unwrap();
        assert_eq!(
            job,
            JobId::for_key(PLAYBACK_KIND, &playback_cache_key(&m.id, &sha))
        );
        std::fs::create_dir_all(cache_dir.join("playback")).unwrap();
        let cache = playback_cache_path(&cache_dir, &sha);
        std::fs::write(&cache, b"wav").unwrap();
        let cache_ready = || match load_meeting_data(&lib, &m.id, &cache_dir).unwrap().audio {
            AudioSource::Available { cache_ready, .. } => cache_ready,
            other => panic!("expected available audio, got {other:?}"),
        };
        assert!(!cache_ready());
        use broscribe_core::ledger::{Kind, Owner, Store};
        Store::cache(&cache_dir, lib.root())
            .record(&Owner::Meeting(m.id.clone()), &cache, Kind::PlaybackCache)
            .unwrap();
        let data = load_meeting_data(&lib, &m.id, &cache_dir).unwrap();
        assert!(matches!(
            data.audio,
            AudioSource::Available {
                cache_ready: true,
                ..
            }
        ));
        std::fs::write(&cache, b"replacement").unwrap();
        assert!(!cache_ready());
    }

    #[test]
    fn restored_reference_requires_matching_content_and_updates_index() {
        let mut m = meeting();
        let source = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(source.path(), b"synthetic recording").unwrap();
        m.recording = Some(Recording {
            state: RecordingState::Missing,
            handling: Handling::Reference,
            path: source.path().into(),
            original_path: None,
            sha256: broscribe_core::schema::sha256_hex(b"synthetic recording"),
            bytes: 19,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        let (dir, lib) = library_with(&m);
        std::fs::write(source.path(), b"different").unwrap();
        assert!(matches!(
            load_meeting_data(&lib, &m.id, dir.path()).unwrap().audio,
            AudioSource::Missing { .. }
        ));
        std::fs::write(source.path(), b"synthetic recording").unwrap();
        assert!(matches!(
            load_meeting_data(&lib, &m.id, dir.path()).unwrap().audio,
            AudioSource::Available { .. }
        ));
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().recording.unwrap().state,
            RecordingState::Available
        );
        assert_eq!(
            broscribe_core::index::Index::open_readonly(lib.root())
                .unwrap()
                .search_meetings(&Default::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn crashed_out_playback_cache_job_reports_a_failure() {
        use broscribe_platform::fakes::FakeProcessProbe;
        let m = meeting();
        let (_dir, lib) = library_with(&m);
        let sha = "ef".repeat(32);
        let job = enqueue_playback_cache(&lib, &m.id, &sha).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        // Every worker dies holding the lease until no attempt is left.
        for pid in 1..=broscribe_core::queue::MAX_ATTEMPTS {
            drop(
                queue
                    .claim(&lib, &job, &FakeProcessProbe::new(pid))
                    .unwrap()
                    .unwrap(),
            );
        }
        let mut jobs = crate::jobs::JobsStatus::default();
        assert!(cache_job_failure(&jobs, &job).is_none());
        let check = crate::jobs::has_pending_jobs(
            &lib,
            &FakeProcessProbe::new(900),
            broscribe_core::schema::now(),
        )
        .unwrap();
        for failed in check.crashed {
            jobs.record_failure(failed);
        }
        // The view explains the failure instead of waiting forever.
        assert_eq!(
            cache_job_failure(&jobs, &job)
                .unwrap()
                .text_in(Locale::EnUs),
            "The background worker stopped unexpectedly."
        );
    }

    #[test]
    fn playback_cache_failure_hides_private_job_text() {
        let mut jobs = crate::jobs::JobsStatus::default();
        let job = JobId::for_key("playback-cache", "synthetic");
        for (stored, words) in [
            (
                "decode error: /synthetic/private/recording.m4a",
                "BroScribe couldn't read its library data.",
            ),
            (
                "unexpected output from /synthetic/private/ffmpeg",
                "The preparation job failed.",
            ),
        ] {
            jobs.record_failure(crate::jobs::FailedJob {
                job_id: job.to_string(),
                kind: None,
                meeting_id: None,
                failure_attempt: None,
                message: Some(stored.into()),
                source: crate::jobs::JobSource::LocalWorker,
                seq: 0,
                untokened: true,
            });
            assert_eq!(
                cache_job_failure(&jobs, &job)
                    .unwrap()
                    .text_in(Locale::EnUs),
                words
            );
        }
    }

    #[test]
    fn returned_owned_recording_is_restored_after_hash_check() {
        for handling in [Handling::Copy, Handling::Move] {
            let mut m = meeting();
            m.recording = Some(Recording {
                state: RecordingState::Available,
                handling,
                path: "audio.m4a".into(),
                original_path: None,
                sha256: broscribe_core::schema::sha256_hex(b"synthetic recording"),
                bytes: 19,
                source_sha256: None,
                sources: Vec::new(),
                retention_override: None,
                delete_after: None,
            });
            let (dir, lib) = library_with(&m);
            // Opened while the file is absent: marked missing.
            assert!(matches!(
                load_meeting_data(&lib, &m.id, dir.path()).unwrap().audio,
                AudioSource::Missing { .. }
            ));
            let audio = lib.meeting_dir(&m.id).unwrap().join("audio.m4a");
            std::fs::write(&audio, b"different").unwrap();
            assert!(matches!(
                load_meeting_data(&lib, &m.id, dir.path()).unwrap().audio,
                AudioSource::Missing { .. }
            ));
            std::fs::write(&audio, b"synthetic recording").unwrap();
            match load_meeting_data(&lib, &m.id, dir.path()).unwrap().audio {
                AudioSource::Available { path, .. } => assert_eq!(path, audio),
                other => panic!("{handling:?}: expected available, got {other:?}"),
            }
            assert_eq!(
                lib.load_meeting(&m.id).unwrap().recording.unwrap().state,
                RecordingState::Available
            );
        }
    }

    #[test]
    fn stale_proposal_cannot_accept_or_reject_a_different_person() {
        let mut m = meeting();
        let shown = PersonId::random();
        let changed = PersonId::random();
        m.speakers[0].assignment = Assignment::Auto;
        m.speakers[0].person_id = Some(changed.clone());
        let (_dir, lib) = library_with(&m);
        let fence = SpeakerFence::of(&m);
        let error =
            accept_proposal_and_queue(&lib, &m.id, sid(1), &shown, MODEL, &fence).unwrap_err();
        for locale in [Locale::PtBr, Locale::FrFr] {
            assert_eq!(
                meeting_user_text_in(locale, &error),
                i18n::t_in(locale, Key::ReviewSuggestionChanged)
            );
        }
        let cli = crate::test_support::runner("/unused".into(), lib.root().into());
        assert!(reject_proposal(&lib, &m.id, sid(1), &shown, MODEL, None, &fence, &cli).is_err());
        assert_eq!(
            lib.load_meeting(&m.id).unwrap().speakers[0].person_id,
            Some(changed)
        );
    }

    #[test]
    fn enrichment_references_follow_the_language_without_translating_names_or_prose() {
        let mut m = meeting();
        m.speakers[1].track = "mic".into();
        let mut me = Person::new(PersonId::random(), "");
        me.is_self = true;
        let literal = Person::new(PersonId::random(), "Voice 1 {{S1}}");
        let text = format!(
            "Voice 1 · {{{{S1}}}} · {{{{S2}}}} · {{{{P1}}}} · {{{{P2}}}} · {{{{{}}}}} · {{{{X}}}}",
            literal.id
        );
        let line_people = BTreeMap::from([("P1".into(), me.id.clone())]);
        let people = PeopleLookup::new([me, literal]);
        for (locale, expected) in [
            (
                Locale::EnUs,
                "Voice 1 · Voice 1 · Unknown (mic) · Me · Unknown · Voice 1 {{S1}} · {{X}}",
            ),
            (
                Locale::PtBr,
                "Voice 1 · Voz 1 · Desconhecido (microfone) · Eu · Desconhecido · Voice 1 {{S1}} · {{X}}",
            ),
            (
                Locale::FrFr,
                "Voice 1 · Voix 1 · Inconnu (micro) · Moi · Inconnu · Voice 1 {{S1}} · {{X}}",
            ),
        ] {
            let names = ResultNames {
                locale,
                meeting: &m,
                people: &people,
                line_people: &line_people,
            };
            assert_eq!(names.text(&text), expected);
            assert_eq!(
                names.who(None, Some("P1")).as_deref(),
                Some(i18n::t_in(locale, Key::PeopleListMe))
            );
            assert_eq!(
                names.who(Some(sid(1)), Some("P1")),
                Some(voice_label_in(locale, sid(1)))
            );
            assert_eq!(names.who(None, Some("Me")).as_deref(), Some("Me"));
        }
    }

    #[test]
    fn enrichment_substitutes_names_and_action_status_persists() {
        let mut m = meeting();
        let person = Person::new(PersonId::random(), "Synthetic Alex");
        m.speakers[0].assignment = Assignment::Confirmed;
        m.speakers[0].person_id = Some(person.id.clone());
        m.enrichment = Some(
            serde_json::from_value(json!({
                "provider":"synthetic", "created_at":"2026-11-14T00:00:00Z",
                "summary":"{{S1}} led.", "decisions":[{"id":"d1","text":"{{S1}} agreed."}],
                "actions":[{"id":"a1","text":"{{S1}} ships."}]
            }))
            .unwrap(),
        );
        let (dir, lib) = library_with(&m);
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let data = load_meeting_data(&lib, &m.id, dir.path()).unwrap();
        let enrichment = data.meeting.enrichment.as_ref().unwrap();
        assert_eq!(
            ResultNames {
                locale: Locale::EnUs,
                meeting: &data.meeting,
                people: &data.people,
                line_people: &enrichment.line_people
            }
            .text(&enrichment.summary),
            "Synthetic Alex led."
        );
        let rows = action_rows_in(Locale::EnUs, &data.meeting, &data.people);
        assert!(!rows[0].stale);
        assert!(!rows[0].dropped);
        assert!(!rows[0].done);
        ops::with_index(&lib, |tx, index| {
            ops::set_action_status(tx, index, &m.id, "a1", ActionStatus::Done)
        })
        .unwrap();
        let data = load_meeting_data(&lib, &m.id, dir.path()).unwrap();
        // The Actions tab's table: Status, Action, Owner, Due, At.
        assert_eq!(
            action_rows_in(Locale::EnUs, &data.meeting, &data.people),
            [ActionRow {
                id: "a1".into(),
                status_version: (&data.meeting.enrichment.as_ref().unwrap().actions[0]).into(),
                stale: false,
                dropped: false,
                action: "Synthetic Alex ships.".into(),
                owner: String::new(),
                due: None,
                open: false,
                at_s: 0.0,
                done: true,
            }]
        );
        assert_eq!(
            ACTION_COLUMNS.map(|(key, _)| i18n::t_in(Locale::EnUs, key)),
            ["Done", "Action", "Owner", "Due", "Said at"]
        );
        assert_eq!(
            data.meeting.enrichment.as_ref().unwrap().actions[0].status,
            ActionStatus::Done
        );
    }

    #[test]
    fn credit_line_names_reported_requested_or_default_model() {
        let enrichment = |extra: serde_json::Value| -> Enrichment {
            let mut v =
                json!({"provider": "synthetic-agent", "created_at": "2026-11-14T09:30:00Z"});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(v).unwrap()
        };
        let when = ("2026-11-14 09:30", "Saturday 14 November at 09:30");
        // The provider reported what the alias resolved to.
        let (text, aria) = enrichment_credit(
            &enrichment(json!({
                "model": "synthetic-large-2", "requested_model": "large", "model_reported": true
            })),
            "Synthetic Agent",
            when,
        );
        assert_eq!(
            text,
            "AI summary · Synthetic Agent · synthetic-large-2 · 2026-11-14 09:30"
        );
        assert!(
            aria.contains("Saturday 14 November at 09:30 using model synthetic-large-2, as reported by the provider")
                && aria.contains("requested: large"),
            "{aria}"
        );
        // Reported for the provider default.
        let (text, aria) = enrichment_credit(
            &enrichment(json!({"model": "synthetic-large-2", "model_reported": true})),
            "Synthetic Agent",
            when,
        );
        assert_eq!(
            text,
            "AI summary · Synthetic Agent · synthetic-large-2 · 2026-11-14 09:30"
        );
        assert!(aria.ends_with("for its default model."), "{aria}");
        // Not reported: the requested model, marked as such (also how a
        // record from before reported models reads).
        let (text, aria) = enrichment_credit(
            &enrichment(json!({"model": "large"})),
            "synthetic-agent",
            when,
        );
        assert_eq!(
            text,
            "AI summary · synthetic-agent · large (requested) · 2026-11-14 09:30"
        );
        assert!(aria.contains("did not report which version ran"), "{aria}");
        // Neither reported nor requested: the provider default.
        let (text, aria) = enrichment_credit(&enrichment(json!({})), "Synthetic Agent", when);
        assert_eq!(
            text,
            "AI summary · Synthetic Agent · provider default model · 2026-11-14 09:30"
        );
        assert!(
            aria.contains("using the provider's default model"),
            "{aria}"
        );
    }

    /// The header shows the start in local time, as the Library groups and
    /// shows it: one instant stored with different offsets reads the same,
    /// while the same wall-clock time at another offset (another instant)
    /// does not. Its accessible label says what each fact is.
    #[test]
    fn header_shows_one_local_start_whatever_offset_it_was_stored_with() {
        let facts = |started_at: &str| {
            let mut m = meeting();
            m.started_at = DateTime::parse_from_rfc3339(started_at).unwrap();
            header::header_facts(
                crate::i18n::Locale::EnUs,
                &m,
                None,
                &AudioSource::NoRecording,
            )
        };
        let utc = facts("2026-11-14T12:00:00Z");
        assert_eq!(facts("2026-11-14T09:00:00-03:00"), utc);
        assert_eq!(facts("2026-11-14T13:00:00+01:00"), utc);
        assert_ne!(facts("2026-11-14T12:00:00-03:00").0, utc.0);

        let (text, label) = utc;
        assert!(
            text.ends_with(" · 1 min · Imported · No recording"),
            "{text}"
        );
        assert!(label.starts_with("Started "), "{label}");
        assert!(label.contains(" at "), "{label}");
        assert!(
            label.ends_with(", 1 minute long, Imported, No recording"),
            "{label}"
        );
        // An unfinished meeting says so, visibly and in the label.
        let mut analyzed = meeting();
        analyzed.processing.status = ProcessingStatus::Analyzed;
        let (text, label) = header::header_facts(
            crate::i18n::Locale::EnUs,
            &analyzed,
            None,
            &AudioSource::NoRecording,
        );
        assert!(text.ends_with(" · Identifying speakers…"), "{text}");
        assert!(label.ends_with(", Identifying speakers…"), "{label}");
    }

    #[test]
    fn review_notice_lists_meeting_notes_with_or_without_enrichment() {
        use broscribe_core::schema::ReviewSource;
        let mut m = meeting();
        assert!(review_notice(&m).is_none());
        // Reprocessing without an enrichment (providers off) still warns.
        assert!(m.enrichment.is_none());
        m.set_review_notes(
            ReviewSource::Reprocess,
            ["old S9: confirmed but matches no single new speaker".to_owned()],
        );
        let texts = |m: &Meeting| -> Vec<String> {
            review_notice(m)
                .unwrap()
                .iter()
                .map(|n| n.text.clone())
                .collect()
        };
        assert_eq!(
            texts(&m),
            ["old S9: confirmed but matches no single new speaker"]
        );
        m.enrichment = Some(
            serde_json::from_value(json!({
                "provider":"synthetic", "created_at":"2026-11-14T00:00:00Z", "summary":"x"
            }))
            .unwrap(),
        );
        m.set_review_notes(ReviewSource::Enrichment, ["Check S2's action.".to_owned()]);
        assert_eq!(
            texts(&m),
            [
                "old S9: confirmed but matches no single new speaker",
                "Check S2's action."
            ]
        );
    }

    #[test]
    fn rejecting_a_shown_proposal_keeps_audio_after_a_later_transcript_edit() {
        use crate::views::retention_fixtures::{
            assert_retention_skips_newer_transcript, due_recording, retention_cli,
        };

        let mut m = meeting();
        let person = Person::new(PersonId::random(), "Synthetic Alex");
        m.speakers[0].assignment = Assignment::Auto;
        m.speakers[0].person_id = Some(person.id.clone());
        let (dir, lib) = library_with(&m);
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let audio = due_recording(&lib, &m.id);
        let unrelated = MeetingId::random();
        let unrelated_audio = due_recording(&lib, &unrelated);
        let cli = crate::test_support::fake_runner(lib.root().into(), retention_cli(dir.path()));
        let fence = SpeakerFence::of(&m);
        reject_proposal(&lib, &m.id, sid(1), &person.id, MODEL, None, &fence, &cli).unwrap();
        assert_retention_skips_newer_transcript(dir.path(), &lib, &m.id, &audio);
        assert_eq!(
            std::fs::read_to_string(unrelated_audio).unwrap(),
            unrelated.as_str()
        );
        assert!(
            lib.load_meeting(&m.id).unwrap().speakers[0]
                .rejected_person_ids
                .contains(&person.id)
        );
    }

    #[test]
    fn reject_succeeds_when_retention_afterwards_fails() {
        let mut m = meeting();
        let person = Person::new(PersonId::random(), "Synthetic Alex");
        m.speakers[0].assignment = Assignment::Auto;
        m.speakers[0].person_id = Some(person.id.clone());
        let (dir, lib) = library_with(&m);
        lib.write(|tx| tx.save_person(&person)).unwrap();
        let cli = crate::test_support::runner(dir.path().join("missing-cli"), lib.root().into());
        let fence = SpeakerFence::of(&m);
        reject_proposal(&lib, &m.id, sid(1), &person.id, MODEL, None, &fence, &cli).unwrap();
        assert!(
            lib.load_meeting(&m.id).unwrap().speakers[0]
                .rejected_person_ids
                .contains(&person.id)
        );
    }

    fn open_meeting(
        cx: &mut TestAppContext,
    ) -> (
        WindowHandle<MeetingView>,
        Entity<AppState>,
        Library,
        Synthetic,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| view.set_tab(MeetingTab::Speakers, cx))
            .unwrap();
        (window, app, lib, s, dir)
    }

    /// Opens the picker on speaker `n` and lets it load.
    fn start(
        window: &WindowHandle<MeetingView>,
        cx: &mut TestAppContext,
        n: u32,
    ) -> Entity<PersonPicker> {
        let picker = window
            .update(cx, |view, window, cx| {
                view.start_naming(sid(n), window, cx);
                view.picker().unwrap().clone()
            })
            .unwrap();
        cx.run_until_parked();
        picker
    }

    /// Searches `query` and clicks the candidate `id`.
    fn click(
        window: &WindowHandle<MeetingView>,
        cx: &mut TestAppContext,
        picker: &Entity<PersonPicker>,
        query: &str,
        id: &PersonId,
    ) {
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |p, cx| {
                    p.set_query(query, window, cx);
                    let ix = p.candidates().position(|c| c.id == *id).unwrap();
                    p.pick(ix, cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
    }

    fn named(lib: &Library, s: &Synthetic, n: u32) -> (Assignment, Option<PersonId>) {
        let m = lib.load_meeting(&s.meeting).unwrap();
        let speaker = m.speaker(sid(n)).unwrap();
        (speaker.assignment, speaker.person_id.clone())
    }

    /// WRT-04: a damaged meeting says so in words. Neither the Alert nor
    /// the log line names its folder (named after its title) or its file.
    #[gpui::test]
    fn a_damaged_meeting_shows_and_logs_no_path(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_meeting(cx);
        let folder = lib.meeting_dir(&s.meeting).unwrap();
        let name = folder.file_name().unwrap().to_str().unwrap().to_owned();
        std::fs::write(folder.join("meeting.json"), b"{ not json").unwrap();
        let (log, _guard) = crate::test_support::LogCapture::start();
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        let shown = window
            .update(cx, |view, _, _| view.load_error_in(Locale::EnUs))
            .unwrap()
            .expect("the failed read is shown");
        assert_eq!(
            shown,
            "Couldn't open this meeting. BroScribe couldn't read this meeting's data."
        );
        let logged = log.text();
        assert!(
            logged.contains("reading the meeting") && logged.contains("code=\"schema\""),
            "{logged}"
        );
        let root = lib.root().to_str().unwrap().to_owned();
        for private in [name.as_str(), root.as_str(), "meeting.json"] {
            assert!(!shown.contains(private), "{private}: {shown}");
            assert!(!logged.contains(private), "{private}: {logged}");
        }
    }

    #[gpui::test]
    fn open_naming_search_follows_the_language_and_keeps_the_draft(cx: &mut TestAppContext) {
        let (view, visual, _, _dir) = open_edited_in_shell(cx, |_, _| {});
        crate::ui::kit::resize(visual, 880., 720.);
        let draft = "Zia Lume Aurora Polaris";
        for line in [true, false] {
            let picker = view.update_in(visual, |view, window, cx| {
                if line {
                    view.start_line_naming(0, window, cx);
                } else {
                    view.start_naming(sid(1), window, cx);
                }
                view.picker().unwrap().clone()
            });
            visual.run_until_parked();
            picker.update_in(visual, |picker, window, cx| {
                picker.set_query(draft, window, cx);
            });
            for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                let expected = view.read_with(visual, |view, cx| {
                    let data = view.data().unwrap();
                    assert_eq!(view.picker(), Some(&picker));
                    assert!(picker.read(cx).query() == draft);
                    if line {
                        i18n::fmt_in(
                            locale,
                            Key::MeetingVoiceNameForLine,
                            &[("time", &spoken_position_in(locale, data.lines[0].start))],
                        )
                    } else {
                        i18n::fmt_in(
                            locale,
                            Key::ReviewNameFor,
                            &[("voice", &data.speakers[0].label_in(locale))],
                        )
                    }
                });
                visual.update(|window, cx| {
                    window.activate_a11y_for_tests();
                    window.draw(cx).clear(cx);
                    assert!(picker.read(cx).search_focused(window, cx));
                    assert!(
                        gpui::base::test_support::snapshots(window)
                            .iter()
                            .any(|node| node.label() == Some(expected.as_str())),
                        "{locale:?}, line picker: {line}"
                    );
                });
                let label = visual
                    .debug_bounds("person-picker-add-label")
                    .expect("the action to add a person is shown");
                visual.update(|window, _| {
                    assert!(
                        label.size.height > window.rem_size() * 1.8,
                        "the long label must wrap at 880 px ({locale:?}, line picker: {line})"
                    );
                });
            }
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
    }

    #[gpui::test]
    fn picker_names_the_opened_speaker_by_id(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_meeting(cx);
        let before = fixtures::people_count(&lib);
        // Email search tells the two "Ana Silva"s apart.
        let picker = start(&window, cx, 1);
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(
            named(&lib, &s, 1),
            (Assignment::Confirmed, Some(s.ana.clone()))
        );
        window
            .update(cx, |view, _, _| assert!(view.picker().is_none()))
            .unwrap();
        // A caption placeholder waiting for review and the unnamed self are
        // selectable; naming confirms the placeholder's identity.
        let picker = start(&window, cx, 3);
        click(&window, cx, &picker, "caption", &s.placeholder);
        assert_eq!(
            named(&lib, &s, 3),
            (Assignment::Confirmed, Some(s.placeholder.clone()))
        );
        assert!(!lib.load_person(&s.placeholder).unwrap().needs_review);
        let picker = start(&window, cx, 2);
        click(&window, cx, &picker, "me", &s.me);
        assert_eq!(
            named(&lib, &s, 2),
            (Assignment::Confirmed, Some(s.me.clone()))
        );
        assert_eq!(fixtures::people_count(&lib), before);
        // Free text only through the explicit action, with the backend's
        // resolve-or-create semantics.
        let picker = start(&window, cx, 2);
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |p, cx| {
                    p.set_query("Bea Nova", window, cx);
                    p.use_typed(cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(fixtures::people_count(&lib), before + 1);
        let (assignment, person) = named(&lib, &s, 2);
        assert_eq!(assignment, Assignment::Confirmed);
        assert_eq!(lib.load_person(&person.unwrap()).unwrap().name, "Bea Nova");
        window
            .update(cx, |view, _, cx| {
                let text = view.notice_text(view.last_notice().unwrap(), cx);
                assert!(
                    text.contains("Voice ") && text.contains(" in “Synthetic sync”: name saved as")
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn closed_or_off_route_pickers_name_nobody(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_meeting(cx);
        let tab_left = start(&window, cx, 1);
        window
            .update(cx, |view, _, cx| {
                view.set_tab(MeetingTab::Transcript, cx);
                assert!(view.picker().is_none());
                view.set_tab(MeetingTab::Speakers, cx);
            })
            .unwrap();
        let cancelled = start(&window, cx, 1);
        cancelled.update(cx, |p, cx| p.cancel(cx));
        cx.run_until_parked();
        let route_left = start(&window, cx, 3);
        app.update(cx, |st, cx| st.navigate(Route::Meetings, cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.picker().is_none()))
            .unwrap();
        for old in [&tab_left, &cancelled, &route_left] {
            old.update(cx, |p, cx| p.pick(0, cx));
        }
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(named(&lib, &s, 3), (Assignment::None, None));
    }

    #[gpui::test]
    fn removed_person_fails_closed_without_a_name_fallback(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_meeting(cx);
        let picker = start(&window, cx, 1);
        // Deleted (or merged away) after the picker cached it; another
        // registered person still has the same display name.
        lib.write(|tx| tx.delete_person_dir_listed(&s.ana, &[]))
            .unwrap();
        let before = fixtures::people_count(&lib);
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(fixtures::people_count(&lib), before);
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.last_notice().unwrap().kind(), StatusKind::Failed);
                assert!(view.picker().is_some());
            })
            .unwrap();
        let err = name_speaker_and_queue(
            &lib,
            &s.meeting,
            sid(1),
            PersonChoice::Existing(s.ana.clone()).person_ref(),
            MODEL,
            &SpeakerFence::of(&lib.load_meeting(&s.meeting).unwrap()),
        )
        .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
    }

    #[gpui::test]
    fn cached_picker_cannot_name_a_reanalysed_speaker(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_meeting(cx);
        let picker = start(&window, cx, 1);
        let before = fixtures::people_count(&lib);
        // No notification: the view still shows its cached, old namespace.
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&s.meeting)?;
            meeting.speaker_namespace = "replacement-analysis".into();
            tx.save_meeting(&meeting)
        })
        .unwrap();
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |p, cx| {
                    p.set_query("Dora New Example", window, cx);
                    p.use_typed(cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(fixtures::people_count(&lib), before);
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.last_notice().unwrap().kind(), StatusKind::Failed);
            })
            .unwrap();
    }

    // ---- per-line attribution ----

    fn overlay_entry(
        segment: &Segment,
        person: &PersonId,
    ) -> broscribe_core::schema::UtterancePerson {
        let f = ops::segment_fingerprint(segment);
        broscribe_core::schema::UtterancePerson {
            track: f.track,
            start: f.start,
            end: f.end,
            text_sha256: f.text_sha256,
            person_id: person.clone(),
            at: DateTime::parse_from_rfc3339("2026-11-15T00:00:00Z").unwrap(),
            live_decision: None,
        }
    }

    #[test]
    fn transcript_splits_where_a_line_correction_starts_and_ends() {
        let mut m = meeting();
        let lines = shown_lines(&m, &PeopleLookup::default());
        let ids: Vec<&[u32]> = lines.iter().map(|l| l.segment_ids.as_slice()).collect();
        assert_eq!(ids, [&[0, 1][..], &[2], &[4]]);
        assert!(lines.iter().all(|l| l.line_person.is_none()));

        let bia = Person::new(PersonId::random(), "Bia Example");
        m.utterance_people = vec![overlay_entry(&m.segments[1], &bia.id)];
        let lines = shown_lines(&m, &PeopleLookup::new([bia.clone()]));
        let shown: Vec<(Vec<u32>, String, bool)> = lines
            .iter()
            .map(|l| {
                (
                    l.segment_ids.clone(),
                    l.display(NameStyle::Plain),
                    l.line_person.is_some(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (vec![0], "[00:00:00] Voice 1: hello".to_owned(), false),
                (vec![1], "[00:00:02] Bia Example: there".to_owned(), true),
                (vec![2], "[00:00:06] Voice 2: hi".to_owned(), false),
                (vec![4], "[00:00:12] Voice 1: bye".to_owned(), false),
            ]
        );
        assert_eq!(
            line_fingerprints(&m, &[0, 1]).unwrap(),
            [
                ops::segment_fingerprint(&m.segments[0]),
                ops::segment_fingerprint(&m.segments[1])
            ]
        );
        assert_eq!(line_fingerprints(&m, &[0, 99]), None);

        // MeetingData::segment_indices and Scope::Line preserve first-match
        // semantics on duplicate IDs and handle >2-segment lines via indexed paths.
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let mut dup = m.clone();
        dup.id = lib.new_meeting_id().unwrap();
        let mut shadow = dup.segments[0].clone();
        shadow.text = "shadow duplicate".into();
        shadow.start = 20.0;
        shadow.end = 21.0;
        dup.segments.push(shadow);
        ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&dup)?;
            tx.save_meeting(&dup)?;
            index.upsert_meeting(tx, &dup)
        })
        .unwrap();
        let data = load_meeting_data(&lib, &dup.id, dir.path()).unwrap();
        assert_eq!(data.line_segment_indices(&[0]), Some(vec![0]));
        let expected_first = ops::segment_fingerprint(&dup.segments[0]);
        assert!(data.line_fingerprints_match(&[0], std::slice::from_ref(&expected_first)));
        assert!(!data.line_fingerprints_match(
            &[0],
            &[ops::segment_fingerprint(dup.segments.last().unwrap())]
        ));
        let three_fps = line_fingerprints(&dup, &[0, 1, 2]).unwrap();
        let scope = history::Scope::Line {
            fingerprints: three_fps.clone(),
            fence: SpeakerFence::of(&dup),
        };
        assert!(scope.read(&dup).is_ok());
        let mut mutated = dup.clone();
        mutated.segments[2].text = "altered".into();
        assert!(scope.read(&mutated).is_err());
    }

    /// An in-process fake `broscribe`: argv to `args.log`, stdin to `stdin.log`
    /// (one line per call), then reads `reply.json`. It writes nothing: tests
    /// apply the real command's effect themselves where they need it.
    pub(super) fn fake_cli(dir: &Path) -> impl crate::test_support::FakeCliFn {
        let dir = dir.to_path_buf();
        move |req, _| {
            let full = req.full_joined();
            if full.contains("providers list") {
                if let Ok(bytes) = std::fs::read(dir.join("reply.json"))
                    && String::from_utf8_lossy(&bytes).contains("\"providers\"")
                {
                    return crate::test_support::cli_result_raw(0, &bytes);
                }
                return Ok(json!({"providers": []}));
            }
            crate::test_support::append_log_line(&dir.join("args.log"), &full);
            crate::test_support::append_log_bytes(
                &dir.join("stdin.log"),
                req.stdin.unwrap_or_default(),
            );
            let bytes = std::fs::read(dir.join("reply.json")).unwrap_or_default();
            crate::test_support::cli_result_raw(0, &bytes)
        }
    }

    pub(super) fn reply(dir: &Path, value: serde_json::Value) {
        std::fs::write(dir.join("reply.json"), value.to_string()).unwrap();
    }

    /// `(argv, stdin JSON)` of every CLI call so far.
    fn calls(dir: &Path) -> Vec<(String, serde_json::Value)> {
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let args = read("args.log");
        let stdin = read("stdin.log");
        args.lines()
            .zip(stdin.lines())
            .map(|(a, s)| (a.to_owned(), serde_json::from_str(s).unwrap_or_default()))
            .collect()
    }

    /// The argv and stdin `transcript attribute` must get for `segments`:
    /// the person (never in argv) on stdin, `--clear` without one.
    fn attribute_call(
        lib: &Library,
        m: &Meeting,
        person: Option<&str>,
        segments: &[u32],
    ) -> (String, serde_json::Value) {
        let fingerprints: Vec<serde_json::Value> = segments
            .iter()
            .map(|id| {
                let s = m.segments.iter().find(|s| s.id == *id).unwrap();
                json!({
                    "track": s.track, "start": s.start, "end": s.end,
                    "text_sha256": broscribe_core::schema::sha256_hex(s.text.as_bytes()),
                })
            })
            .collect();
        let mut argv = format!(
            "--library {} --json transcript attribute {} --fingerprints-stdin",
            lib.root().display(),
            m.id
        );
        let mut stdin =
            json!({ "fingerprints": fingerprints, "fence": SpeakerFence::of(m), "history": true });
        match person {
            Some(p) => stdin["person"] = p.into(),
            None => argv.push_str(" --clear"),
        }
        (argv, stdin)
    }

    /// Opens the meeting after `edit` changed it on disk (index built once),
    /// on the Transcript tab, with [`fake_cli`].
    pub(super) fn open_edited(
        cx: &mut TestAppContext,
        edit: impl FnOnce(&mut Meeting, &Synthetic),
    ) -> (
        WindowHandle<MeetingView>,
        Entity<AppState>,
        Library,
        Synthetic,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) =
            fixtures::state_with_fake_cli_and_edit(cx, dir.path(), edit, fake_cli(dir.path()));
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| {
                let mut view = MeetingView::new(app, id, window, cx);
                view.set_tab(MeetingTab::Transcript, cx);
                view
            }
        });
        cx.run_until_parked();
        (window, app, lib, s, dir)
    }

    #[gpui::test]
    fn integ15_export_tab_reveals_all_selected_templates(cx: &mut TestAppContext) {
        let (view, visual, _, lib, _, dir) = open_edited_rooted(cx, |meeting, _| {
            meeting.template_results = (0..24)
                .map(|i| {
                    serde_json::from_value(json!({
                        "template_id": format!("fixture-{i}"),
                        "template_name": format!("Synthetic export template {i}"),
                        "instructions_sha256": "00", "provider": "agent-a",
                        "created_at": "2026-11-15T00:00:00Z", "markdown": "Synthetic."
                    }))
                    .unwrap()
                })
                .collect();
        });
        kit::resize(visual, 880., 720.);
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        view.update_in(visual, |view, window, cx| view.present_export(window, cx));
        visual.run_until_parked();

        // A refusal must remain visible alongside the pinned retry action,
        // even before anyone has scrolled the list of templates.
        reply(
            dir.path(),
            json!({"error":{"code":"io","message":"/private/synthetic.json"}}),
        );
        for (destination, advice) in [
            (lib.root().join("Synthetic.md"), Key::ExportOutsideLibrary),
            (dir.path().join("Synthetic.md"), Key::ExportRetry),
        ] {
            click_meeting_control(visual, "export-save");
            visual.simulate_new_path_selection(move |_| Some(destination));
            visual.run_until_parked();
            for locale in i18n::Locale::ALL {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let (role, message) = tree.read(tree.find("export-notice"));
                    assert_eq!(role, "Alert");
                    assert!(message.starts_with(i18n::t_in(locale, Key::ExportFailed)));
                    assert!(message.ends_with(i18n::t_in(locale, advice)));
                    assert!(!message.contains("/private"));
                });
                let alert = visual
                    .debug_bounds("export-notice")
                    .expect("export refusal");
                let save = meeting_control_bounds(visual, "export-save");
                assert!(
                    alert.top() >= px(0.)
                        && alert.bottom() <= save.top()
                        && save.bottom() <= px(720.),
                    "export refusal outside dialog ({locale:?})"
                );
            }
        }
        visual.update(|_, cx| i18n::apply_locale(i18n::Locale::EnUs, cx));
        let required = (0..24)
            .map(|i| format!("Synthetic export template {i}"))
            .collect::<Vec<_>>();
        let required = required.iter().map(String::as_str).collect::<Vec<_>>();
        kit::assert_tab_region_at_both_sizes(visual, "Export", "export-dialog-body", &required);
    }

    /// Round 13: every scrolling surface a meeting opens, in a short window
    /// at both sizes: the transcript rows, the export dialog,
    /// the line-naming popover, the speaker-naming popover and
    /// a voice's details popover. Tab and Shift+Tab reveal every control.
    fn r13_meeting_dialogs_and_popovers_tab_reveal_their_controls(
        cx: &mut TestAppContext,
        size: broscribe_core::config::ReadingSize,
    ) {
        let (view, visual, _, _, _, _dir) = open_edited_rooted(cx, |_, _| {});
        crate::ui::kit::resize(visual, 960., 560.);
        crate::ui::kit::use_text_size(visual, size);
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Transcript at {size:?}"),
            "transcript-rows",
            &[],
        );
        view.update_in(visual, |view, window, cx| view.present_export(window, cx));
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Export dialog at {size:?}"),
            "export-dialog-body",
            &["Cancel", "Export…"],
        );
        crate::ui::kit::resize(visual, 880., 720.);
        for locale in i18n::Locale::ALL {
            let tree = visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                crate::ui::a11y_tree::draw_and_read(window, cx)
            });
            assert_eq!(
                tree.read(tree.find("export-save")).1,
                i18n::t_in(locale, Key::ImportExport)
            );
            for id in ["export-close", "export-save"] {
                assert!(
                    meeting_control_bounds(visual, id).bottom() <= px(720.),
                    "export action outside dialog ({locale:?})"
                );
            }
        }
        visual.update(|_, cx| i18n::apply_locale(i18n::Locale::EnUs, cx));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        // Open each popover with its row in view.
        crate::ui::kit::resize(visual, 1920., 1080.);
        view.update(visual, |view, cx| {
            // The popover hangs from its row, which a person names from.
            let item = view.transcript_item(0);
            view.transcript_list.scroll_to_reveal_item(item);
            cx.notify();
        });
        visual.run_until_parked();
        view.update_in(visual, |view, window, cx| {
            view.start_line_naming(0, window, cx)
        });
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Line naming at {size:?}"),
            "line-naming-content",
            &[],
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        view.update_in(visual, |view, window, cx| {
            view.start_naming(sid(1), window, cx)
        });
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Speaker naming at {size:?}"),
            "speaker-naming",
            &[],
        );
        // The picker's candidates move with the arrow keys from its
        // search field.
        crate::ui::kit::assert_owned_region(
            visual,
            &format!("Picker list at {size:?}"),
            "person-picker-list",
            "Name for",
            &["down"; 12],
            &["up"; 12],
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        view.update_in(visual, |view, window, cx| {
            view.toggle_speaker_details(sid(1), window, cx)
        });
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Voice details at {size:?}"),
            "speaker-details-popover",
            &[],
        );
        view.update_in(visual, |view, window, cx| {
            view.toggle_speaker_details(sid(1), window, cx)
        });
        visual.run_until_parked();
    }

    #[gpui::test]
    fn r13_meeting_dialogs_and_popovers_tab_reveal_their_controls_at_standard(
        cx: &mut TestAppContext,
    ) {
        r13_meeting_dialogs_and_popovers_tab_reveal_their_controls(
            cx,
            broscribe_core::config::ReadingSize::Standard,
        );
    }

    #[gpui::test]
    fn r13_meeting_dialogs_and_popovers_tab_reveal_their_controls_at_largest(
        cx: &mut TestAppContext,
    ) {
        r13_meeting_dialogs_and_popovers_tab_reveal_their_controls(
            cx,
            broscribe_core::config::ReadingSize::Largest,
        );
    }

    /// Forty more lines, voices 1 to 3 in turn, so the transcript scrolls
    /// well past a row in every layout.
    pub(super) fn long_transcript(m: &mut Meeting, _: &Synthetic) {
        m.duration_s = 400.;
        m.segments.extend((4..44).map(|n| {
            Segment::new(
                n,
                "t0",
                Some(sid(1 + n % 3)),
                f64::from(n) * 8.,
                f64::from(n) * 8. + 5.,
                format!("synthetic line {n} about the observatory rota"),
            )
        }));
    }

    /// The inline panel must stay reachable when focus leaves the virtual
    /// list and the row scrolls away. Exercise short and long meetings in
    /// both directions, with and without a stacked header.
    fn r14_inline_line_naming_keeps_its_tab_stops(
        cx: &mut TestAppContext,
        long: bool,
        stacked: bool,
    ) {
        use broscribe_core::config::ReadingSize;
        let layouts = [
            (ReadingSize::Largest, 1440., 900., true),
            (ReadingSize::Standard, 800., 600., true),
            (ReadingSize::Standard, 1440., 900., false),
            (ReadingSize::Largest, 1920., 1080., true),
            (ReadingSize::Largest, 2560., 1440., false),
        ];
        let short = |_: &mut Meeting, _: &Synthetic| {};
        let (fixture, edit, row) = if long {
            (
                "long",
                &long_transcript as &dyn Fn(&mut Meeting, &Synthetic),
                20,
            )
        } else {
            ("short", &short as _, 0)
        };
        let (view, visual, app, _dir) = open_edited_in_shell(cx, edit);
        for (size, width, height, stacks) in layouts {
            // The long meeting needs only the layouts that differ.
            if stacks != stacked || (long && stacked && size == ReadingSize::Standard) {
                continue;
            }
            crate::ui::kit::resize(visual, width, height);
            shell_text_size(&app, visual, size);
            assert_eq!(
                view.read_with(visual, |view, _| view.stacked),
                stacked,
                "{size:?} at {width}×{height}"
            );
            view.update_in(visual, |view, window, cx| {
                view.select_transcript_row(row, window, cx);
                view.start_line_naming(row, window, cx);
            });
            // The scope group uses one Tab stop. Its arrows change the choice.
            // Navigation must return to the panel after the page toolbar.
            crate::ui::kit::assert_tab_region(
                visual,
                &format!("Line naming, {fixture} meeting, {size:?}, {width}×{height}"),
                "line-naming-content",
                &[
                    "All of Voice",
                    "Name for the line at",
                    "Undo",
                    "Transcript",
                    "Back to Meetings",
                ],
            );
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
    }

    #[gpui::test]
    fn r14_inline_line_naming_keeps_its_tab_stops_short_stacked(cx: &mut TestAppContext) {
        r14_inline_line_naming_keeps_its_tab_stops(cx, false, true);
    }

    #[gpui::test]
    fn r14_inline_line_naming_keeps_its_tab_stops_short_wide(cx: &mut TestAppContext) {
        r14_inline_line_naming_keeps_its_tab_stops(cx, false, false);
    }

    #[gpui::test]
    fn r14_inline_line_naming_keeps_its_tab_stops_long_stacked(cx: &mut TestAppContext) {
        r14_inline_line_naming_keeps_its_tab_stops(cx, true, true);
    }

    #[gpui::test]
    fn r14_inline_line_naming_keeps_its_tab_stops_long_wide(cx: &mut TestAppContext) {
        r14_inline_line_naming_keeps_its_tab_stops(cx, true, false);
    }

    /// Round 14, council (Fable #2): in the stacked meeting at Largest the
    /// line-naming popover's first choice read "All of Voice 1's lines ·
    /// BroScribe learns th" and then "voice": the label was laid out wider
    /// than the popover showed and cut at its edge. Every choice and the
    /// search field lie inside the popover's content, ring included, at
    /// both sizes, wide and stacked.
    #[gpui::test]
    fn r14_inline_line_naming_choices_fit_its_width(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let (view, visual, app, _dir) = open_edited_in_shell(cx, |_, _| {});
        for (size, width, height) in [
            (ReadingSize::Largest, 1440., 900.),
            (ReadingSize::Standard, 800., 600.),
            (ReadingSize::Standard, 1440., 900.),
            (ReadingSize::Largest, 1920., 1080.),
        ] {
            crate::ui::kit::resize(visual, width, height);
            shell_text_size(&app, visual, size);
            view.update_in(visual, |view, window, cx| {
                view.select_transcript_row(0, window, cx);
                view.start_line_naming(0, window, cx);
            });
            crate::ui::kit::use_text_size(visual, size);
            let area = visual
                .debug_bounds("line-naming-content")
                .expect("the popover is open");
            let inside = area.dilate(-crate::ui::kit::RING_OUTSET);
            let choices: Vec<_> = visual.update(|window, cx| {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .filter(|node| {
                        matches!(node.role(), Some(gpui::Role::RadioButton))
                            || node
                                .label()
                                .is_some_and(|label| label.starts_with("Name for the line"))
                    })
                    .map(|node| (node.label().unwrap_or_default().to_owned(), node.bounds()))
                    .collect()
            });
            assert!(
                choices.len() >= 3,
                "{size:?} {width}×{height}: both choices and the field: {choices:?}"
            );
            // The choice's own label, which ran past the radio's bounds.
            let label = visual
                .debug_bounds("choice-label: All of Voice 1's lines · BroScribe learns this voice")
                .expect("the voice choice's label is drawn");
            for (name, bounds) in choices.into_iter().chain([("its label".to_owned(), label)]) {
                assert!(
                    bounds.left() >= inside.left() - gpui::px(0.5)
                        && bounds.right() <= inside.right() + gpui::px(0.5),
                    "{size:?} {width}×{height}: {name:?} at {bounds:?} runs past the \
                     popover's content {inside:?}"
                );
            }
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
    }

    /// Round 14: stacked, the About card is the last item of the
    /// transcript's virtual list, which draws only what is in view. Under a
    /// long transcript Tab went from the selected row back to the top and
    /// never reached the card; Shift+Tab from the top never reached it
    /// either.
    #[gpui::test]
    fn r14_stacked_meeting_tab_reaches_the_about_card_under_a_long_transcript(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::config::ReadingSize;
        let (view, visual, _, _, _, _dir) = open_edited_rooted(cx, long_transcript);
        for (size, width, height) in [
            (ReadingSize::Largest, 1440., 900.),
            (ReadingSize::Standard, 800., 600.),
        ] {
            crate::ui::kit::resize(visual, width, height);
            crate::ui::kit::use_text_size(visual, size);
            assert!(view.read_with(visual, |view, _| view.stacked));
            crate::ui::kit::assert_tab_region(
                visual,
                &format!("Stacked meeting, {size:?}"),
                "transcript-rows",
                &["Undo", "About this meeting", "Voice 1 at", "Transcript"],
            );
            // Tab enters the selected tab. Arrows move within the tab list
            // without closing the transcript until the user activates a tab.
            let focused = |visual: &mut gpui::VisualTestContext| {
                visual.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    crate::ui::kit::focused_node(window)
                })
            };
            assert!((0..60).any(|_| {
                visual.simulate_keystrokes("tab");
                focused(visual) == ("Tab".into(), "Transcript".into())
            }));
            for (key, label) in [
                ("left", "Summary"),
                ("right", "Transcript"),
                ("right", "Notes"),
                ("right", "Speakers and bookmarks"),
            ] {
                visual.simulate_keystrokes(key);
                assert_eq!(focused(visual), ("Tab".into(), label.into()));
                assert_eq!(
                    view.read_with(visual, |v, _| v.tab()),
                    MeetingTab::Transcript
                );
            }
        }
    }

    /// Round 14: the transcript and the kit share its list with one owner
    /// per frame. Before, its rows never used the kit's reveal (it fought
    /// the view's restore), so Tab onto a selected row the person had
    /// scrolled half out of view left it clipped. Both ways, at both sizes,
    /// wide and stacked: Tab reveals the row whole; a place the view sets in
    /// the same frame as a focus change, or restores on reopening, stays.
    fn r14_transcript_reveal_and_restore_share_one_owner(
        cx: &mut TestAppContext,
        reading: broscribe_core::config::ReadingSize,
    ) {
        use broscribe_core::config::ReadingSize;
        for (size, width, height) in [
            (ReadingSize::Standard, 1440., 900.),
            (ReadingSize::Largest, 1920., 1080.),
            (ReadingSize::Standard, 800., 600.),
            (ReadingSize::Largest, 1440., 900.),
        ] {
            if size != reading {
                continue;
            }
            let (view, visual, app, _, s, _dir) = open_edited_rooted(cx, long_transcript);
            crate::ui::kit::resize(visual, width, height);
            crate::ui::kit::use_text_size(visual, size);
            let context = format!("{size:?} at {width}×{height}");
            let row = 20;
            // Reveal: the person selected row 20, moved on, and scrolled so
            // only the row's top edge shows; Tab comes back to it.
            view.update_in(visual, |view, window, cx| {
                view.select_transcript_row(row, window, cx);
                view.detail_focus.focus(window, cx);
            });
            crate::ui::kit::use_text_size(visual, size);
            view.update(visual, |view, cx| {
                let item = view.transcript_item(row);
                let viewport = view.transcript_list.viewport_bounds();
                view.transcript_list.scroll_to(gpui::ListOffset {
                    item_ix: item,
                    offset_in_item: gpui::Pixels::ZERO,
                });
                view.transcript_list
                    .scroll_by(-(viewport.size.height - crate::ui::kit::RING_OUTSET * 4.));
                cx.notify();
            });
            crate::ui::kit::use_text_size(visual, size);
            let clipped = view.read_with(visual, |view, _| {
                let item = view.transcript_item(row);
                let viewport = view.transcript_list.viewport_bounds();
                view.transcript_list
                    .bounds_for_item(item)
                    .is_some_and(|bounds| bounds.bottom() > viewport.bottom())
            });
            assert!(clipped, "{context}: the fixture clips the selected row");
            let label = view.read_with(visual, |view, _| {
                let line = &view.data.as_ref().unwrap().lines[row];
                format!("Voice {} at", line.speaker.unwrap().number())
            });
            assert!(
                crate::ui::kit::tab_to(visual, &label),
                "{context}: Tab reaches the row"
            );
            view.read_with(visual, |view, _| {
                let item = view.transcript_item(row);
                let viewport = view.transcript_list.viewport_bounds();
                let bounds = view.transcript_list.bounds_for_item(item).unwrap();
                assert!(
                    // The reveal leaves room for the ring on both sides.
                    bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom(),
                    "{context}: row {bounds:?} outside {viewport:?}"
                );
            });
            crate::ui::kit::assert_tab_region(visual, &context, "transcript-rows", &[]);

            // Restore: in one frame the view focuses row 0 and puts the
            // list at row 20 (as reopening at a saved place does); the
            // place stays.
            view.update_in(visual, |view, window, cx| {
                view.select_transcript_row(0, window, cx);
                let item = view.transcript_item(row);
                view.place_transcript().scroll_to(gpui::ListOffset {
                    item_ix: item,
                    offset_in_item: gpui::Pixels::ZERO,
                });
                cx.notify();
            });
            crate::ui::kit::use_text_size(visual, size);
            view.read_with(visual, |view, _| {
                assert_eq!(
                    view.transcript_list.logical_scroll_top().item_ix,
                    view.transcript_item(row),
                    "{context}: the view's place stays"
                );
            });
            // Reopened, the meeting comes back at that place.
            let place = view.read_with(visual, |view, _| view.transcript_scroll_top());
            // Closing the meeting remembers its place once the view goes.
            drop(view);
            visual.update(|window, _| window.remove_window());
            visual.run_until_parked();
            let (reopened, visual) = crate::ui::kit::root_window(cx, width, height, {
                let app = app.clone();
                let id = s.meeting.clone();
                move |window, cx| cx.new(|cx| MeetingView::new(app, id, window, cx))
            });
            crate::ui::kit::use_text_size(visual, size);
            reopened.read_with(visual, |view, _| {
                assert_eq!(
                    view.transcript_scroll_top().item_ix,
                    place.item_ix,
                    "{context}"
                );
            });
        }
    }

    #[gpui::test]
    fn r14_transcript_reveal_and_restore_share_one_owner_at_standard(cx: &mut TestAppContext) {
        r14_transcript_reveal_and_restore_share_one_owner(
            cx,
            broscribe_core::config::ReadingSize::Standard,
        );
    }

    #[gpui::test]
    fn r14_transcript_reveal_and_restore_share_one_owner_at_largest(cx: &mut TestAppContext) {
        r14_transcript_reveal_and_restore_share_one_owner(
            cx,
            broscribe_core::config::ReadingSize::Largest,
        );
    }

    /// [`open_edited`] under gpui-component's Root, as the app opens the
    /// meeting, at 1440×900 for the Tab-through harness.
    pub(crate) fn open_edited_rooted(
        cx: &mut TestAppContext,
        edit: impl FnOnce(&mut Meeting, &Synthetic),
    ) -> (
        Entity<MeetingView>,
        &mut gpui::VisualTestContext,
        Entity<AppState>,
        Library,
        Synthetic,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) =
            fixtures::state_with_fake_cli_and_edit(cx, dir.path(), edit, fake_cli(dir.path()));
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let (view, visual) = crate::ui::kit::root_window(cx, 1440., 900., {
            let app = app.clone();
            move |window, cx| {
                cx.new(|cx| {
                    let mut view = MeetingView::new(app, id, window, cx);
                    view.set_tab(MeetingTab::Transcript, cx);
                    view
                })
            }
        });
        (view, visual, app, lib, s, dir)
    }

    /// [`open_edited`] in the main window, toolbar and all, as the person
    /// sees the meeting: Tab leaves the meeting for the toolbar and comes
    /// back from outside its lists. 1440×900, on the transcript.
    pub(crate) fn open_edited_in_shell(
        cx: &mut TestAppContext,
        edit: impl FnOnce(&mut Meeting, &Synthetic),
    ) -> (
        Entity<MeetingView>,
        &mut gpui::VisualTestContext,
        Entity<AppState>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, _lib, s) =
            fixtures::state_with_fake_cli_and_edit(cx, dir.path(), edit, fake_cli(dir.path()));
        app.update(cx, |st, cx| {
            let mut config = st.config().clone();
            config
                .setup
                .completed_steps
                .push(crate::views::setup::ASSISTANT_DONE.into());
            st.set_config(config, cx);
            st.navigate(crate::state::Route::meeting(s.meeting.clone()), cx);
        });
        let (shell, visual) = crate::ui::u56_tests::root_shell(&app, cx);
        crate::ui::kit::resize(visual, 1440., 900.);
        visual.run_until_parked();
        let view = shell.read_with(visual, |shell, _| {
            shell
                .meeting_view()
                .expect("the main window shows the meeting")
                .clone()
        });
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Transcript, cx));
        visual.run_until_parked();
        (view, visual, app, dir)
    }

    /// The main window takes its text size from the settings: save `size`
    /// there, then prove it took (see [`crate::ui::kit::use_text_size`]).
    pub(crate) fn shell_text_size(
        app: &Entity<AppState>,
        visual: &mut gpui::VisualTestContext,
        size: broscribe_core::config::ReadingSize,
    ) {
        app.update(visual, |st, cx| {
            let mut config = st.config().clone();
            config.appearance.reading_size = size;
            st.set_config(config, cx);
        });
        crate::ui::kit::use_text_size(visual, size);
    }

    /// What `transcript attribute` would have written: `person` on
    /// `segments` (`None` clears them), saved without notifying the view.
    fn apply_overlay(lib: &Library, s: &Synthetic, segments: &[u32], person: Option<&PersonId>) {
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            let prints: Vec<_> = m
                .segments
                .iter()
                .filter(|seg| segments.contains(&seg.id))
                .map(ops::segment_fingerprint)
                .collect();
            m.utterance_people.retain(|u| {
                !prints.iter().any(|f| {
                    f.track == u.track
                        && f.start == u.start
                        && f.end == u.end
                        && f.text_sha256 == u.text_sha256
                })
            });
            if let Some(person) = person {
                let added: Vec<_> = m
                    .segments
                    .iter()
                    .filter(|seg| segments.contains(&seg.id))
                    .map(|seg| overlay_entry(seg, person))
                    .collect();
                m.utterance_people.extend(added);
            }
            tx.save_meeting(&m)
        })
        .unwrap();
    }

    /// Voice 1 says segments 1 and 4 back to back (one line).
    fn merged(m: &mut Meeting, _: &Synthetic) {
        m.segments.push(Segment::new(
            4,
            "t0",
            Some(sid(1)),
            8.5,
            9.5,
            "more from one",
        ));
    }

    fn draw(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext) {
        cx.update_window((*window).into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
    }

    /// Opens the picker on transcript line `ix` and lets it load.
    fn start_line(
        window: &WindowHandle<MeetingView>,
        cx: &mut TestAppContext,
        ix: usize,
    ) -> Entity<PersonPicker> {
        let picker = window
            .update(cx, |view, window, cx| {
                view.start_line_naming(ix, window, cx);
                view.picker().unwrap().clone()
            })
            .unwrap();
        cx.run_until_parked();
        draw(window, cx);
        picker
    }

    fn this_line(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext) {
        window
            .update(cx, |view, _, cx| {
                view.set_naming_scope(NamingScope::ThisLine, cx);
                assert_eq!(view.naming_scope(), Some(NamingScope::ThisLine));
            })
            .unwrap();
    }

    fn confirm_jobs(lib: &Library) -> usize {
        Queue::open(lib.root())
            .unwrap()
            .list(CONFIRM_KIND)
            .unwrap()
            .len()
    }

    #[gpui::test]
    fn naming_status_undo_replays_the_meeting_edit(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click as click_ui;

        let (window, _, lib, s, _dir) = open_edited(cx, merged);
        let picker = start_line(&window, cx, 0);
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(
            named(&lib, &s, 1),
            (Assignment::Confirmed, Some(s.ana.clone()))
        );

        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        click_ui(&mut visual, "naming-undo", Role::Button);
        visual.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
    }

    #[gpui::test]
    fn inline_line_name_undo_survives_language_changes(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click as click_ui;

        let (handle, _, lib, fixture, dir) = open_edited(cx, merged);
        // A whole-speaker identification on this same row remains one step below the correction.
        let picker = start_line(&handle, cx, 0);
        click(&handle, cx, &picker, "me", &fixture.me);
        assert_eq!(named(&lib, &fixture, 1).1, Some(fixture.me.clone()));
        handle
            .update(cx, |view, _, cx| {
                i18n::apply_locale(Locale::FrFr, cx);
                let notice = view.notice_text(view.last_notice().unwrap(), cx);
                assert!(notice.contains("nom enregistré sous Moi."), "{notice}");
                assert_eq!(PersonLabel::Name("Me".into()).text_in(Locale::FrFr), "Me");
            })
            .unwrap();
        let id = fixture.meeting.clone();
        let meeting = lib.load_meeting(&id).unwrap();
        let picker = start_line(&handle, cx, 0);
        this_line(&handle, cx);
        apply_overlay(&lib, &fixture, &[1, 4], Some(&fixture.ana));
        let saved = lib.load_meeting(&id).unwrap();
        reply(
            dir.path(),
            json!({
                "person_id": fixture.ana,
                "history": [meeting.utterance_people, saved.utterance_people]
            }),
        );
        click(&handle, cx, &picker, "ana@example", &fixture.ana);
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        for locale in [Locale::PtBr, Locale::FrFr] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let status = i18n::fmt_in(locale, Key::MeetingEditLineNamed, &[("name", "Ana Silva")]);
            let undo = i18n::fmt_in(
                locale,
                Key::MenuEditUndoNamed,
                &[("step", MeetingEditKind::LineName.label_in(locale))],
            );
            assert_eq!(tree.read(tree.find("line-edit-status-0")).1, status);
            assert_eq!(tree.read(tree.find("naming-undo")).1, undo);
        }
        click_ui(&mut visual, "naming-undo", Role::Button);
        visual.run_until_parked();
        assert!(lib.load_meeting(&id).unwrap().utterance_people.is_empty());
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.all("naming-undo").is_empty(),
            "undoing a line must not expose the earlier whole-speaker Undo"
        );
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(
                    view.undo_edits.last().unwrap().kind,
                    MeetingEditKind::Identification
                );
            })
            .unwrap();
        handle
            .update(&mut visual, |view, window, cx| {
                view.replay_edit(true, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(lib.load_meeting(&id).unwrap().utterance_people.len(), 2);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.all("naming-undo").is_empty(),
            "replaying a line name is not a new attribution"
        );
    }

    #[gpui::test]
    fn line_naming_scopes_take_their_paths(cx: &mut TestAppContext) {
        let (window, _app, lib, s, dir) = open_edited(cx, merged);
        crate::views::retention_fixtures::due_recording(&lib, &s.meeting);
        window
            .update(cx, |view, _, _| {
                let ids: Vec<Vec<u32>> = view
                    .data()
                    .unwrap()
                    .lines
                    .iter()
                    .map(|l| l.segment_ids.clone())
                    .collect();
                assert_eq!(ids, [vec![1, 4], vec![2], vec![3]]);
            })
            .unwrap();
        draw(&window, cx);

        // "All of Voice 1's lines" (the default) names the speaker.
        let picker = start_line(&window, cx, 0);
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.naming_scope(), Some(NamingScope::SpeakerLines))
            })
            .unwrap();
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(
            named(&lib, &s, 1),
            (Assignment::Confirmed, Some(s.ana.clone()))
        );
        assert!(
            lib.load_meeting(&s.meeting)
                .unwrap()
                .utterance_people
                .is_empty()
        );
        assert_eq!(confirm_jobs(&lib), 1);

        // "Only this line" runs `transcript attribute` for every merged
        // segment (fingerprints taken when the picker opened, on stdin), then
        // reloads; speakers, samples and the queue are left alone.
        let prints_before = std::fs::read(lib.person_dir(&s.ana).join("voiceprints.json")).ok();
        let before = lib.load_meeting(&s.meeting).unwrap();
        let picker = start_line(&window, cx, 0);
        this_line(&window, cx);
        reply(
            dir.path(),
            json!({"meeting_id": s.meeting, "segments": [1, 4], "person_id": s.placeholder}),
        );
        apply_overlay(&lib, &s, &[1, 4], Some(&s.placeholder));
        click(&window, cx, &picker, "caption", &s.placeholder);
        assert_eq!(
            calls(dir.path()),
            [attribute_call(
                &lib,
                &before,
                Some(s.placeholder.as_str()),
                &[1, 4]
            )]
        );
        assert_eq!(
            named(&lib, &s, 1),
            (Assignment::Confirmed, Some(s.ana.clone()))
        );
        assert_eq!(confirm_jobs(&lib), 1);
        assert_eq!(
            std::fs::read(lib.person_dir(&s.ana).join("voiceprints.json")).ok(),
            prints_before
        );
        window
            .update(cx, |view, _, cx| {
                assert!(view.picker().is_none());
                assert!(view.line_error(cx).is_none());
                assert_eq!(
                    view.last_notice(),
                    Some(&Notice::LineNamed {
                        name: PersonLabel::Name("Caption Person".into()),
                        step: None
                    })
                );
                let line = &view.data().unwrap().lines[0];
                assert_eq!(line.segment_ids, [1, 4]);
                assert_eq!(line.line_person.as_ref(), Some(&s.placeholder));
                assert_eq!(line.label, "Caption Person");
            })
            .unwrap();
        draw(&window, cx);

        // A suggested speaker's line: only the line goes to the CLI.
        let picker = start_line(&window, cx, 1);
        this_line(&window, cx);
        reply(
            dir.path(),
            json!({"meeting_id": s.meeting, "segments": [2], "person_id": s.ana}),
        );
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(
            calls(dir.path())[1],
            attribute_call(&lib, &before, Some(s.ana.as_str()), &[2])
        );
        let m = lib.load_meeting(&s.meeting).unwrap();
        assert_eq!(m.speaker(sid(2)).unwrap().assignment, Assignment::Suggested);

        // A typed name goes on stdin like an ID, never in argv.
        let picker = start_line(&window, cx, 2);
        this_line(&window, cx);
        reply(
            dir.path(),
            json!({"meeting_id": s.meeting, "segments": [3], "person_id": s.jose}),
        );
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |p, cx| {
                    p.set_query("Dora Typed Example", window, cx);
                    p.use_typed(cx);
                })
            })
            .unwrap();
        cx.run_until_parked();
        let (argv, stdin) = calls(dir.path()).remove(2);
        assert_eq!(
            (argv.clone(), stdin),
            attribute_call(&lib, &before, Some("Dora Typed Example"), &[3])
        );
        assert!(!argv.contains("Dora"), "{argv}");
    }

    #[gpui::test]
    fn corrected_line_shows_its_person_and_clears(cx: &mut TestAppContext) {
        let (window, _app, lib, s, dir) = open_edited(cx, |m, s| {
            let entry = overlay_entry(&m.segments[1], &s.ana);
            m.utterance_people.push(entry);
        });
        draw(&window, cx);
        let before = lib.load_meeting(&s.meeting).unwrap();
        reply(
            dir.path(),
            json!({"meeting_id": s.meeting, "segments": [2], "person_id": null}),
        );
        apply_overlay(&lib, &s, &[2], None);
        window
            .update(cx, |view, window, cx| {
                let lines = &view.data().unwrap().lines;
                assert_eq!(lines[1].line_person.as_ref(), Some(&s.ana));
                assert_eq!(lines[1].label, "Ana Silva");
                assert!(lines[0].line_person.is_none());
                // Lines without a correction have nothing to clear.
                view.clear_line(0, window, cx);
                assert!(view.busy.is_none());
                view.clear_line(1, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            calls(dir.path()),
            [attribute_call(&lib, &before, None, &[2])]
        );
        window
            .update(cx, |view, _, cx| {
                let line = &view.data().unwrap().lines[1];
                assert!(line.line_person.is_none());
                assert_eq!(line.label, "Voice 2");
                assert!(view.line_error(cx).is_none());
            })
            .unwrap();
        draw(&window, cx);
    }

    #[gpui::test]
    fn line_refusals_show_under_the_line(cx: &mut TestAppContext) {
        // A refusal with no usable detail must still say what failed.
        let empty = attribution_refusal(MeetingCause::Command(CliError::answered(
            "invalid_input",
            " ",
        )));
        for locale in Locale::ALL {
            assert_eq!(
                empty.text_in(locale, None, None, None),
                i18n::t_in(locale, Key::MeetingFailureNameLine)
            );
        }
        let (window, _app, lib, s, dir) = open_edited(cx, merged);
        // Stale: the transcript changed after the picker opened.
        let picker = start_line(&window, cx, 0);
        this_line(&window, cx);
        reply(
            dir.path(),
            json!({"error": {"code": "invalid_input",
                             "message": "invalid input: the transcript changed; reload"}}),
        );
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(calls(dir.path()).len(), 1);
        assert!(
            lib.load_meeting(&s.meeting)
                .unwrap()
                .utterance_people
                .is_empty()
        );
        let local = MeetingCause::from_core(&Error::InvalidInput(
            "the transcript changed; reload".into(),
        ));
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            draw(&window, cx);
            window
                .update(cx, |view, _, cx| {
                    let (ids, text) = view.line_error(cx).unwrap();
                    assert_eq!(ids, [1, 4]);
                    let expected = i18n::t_in(locale, Key::MeetingFailureTranscriptChanged);
                    assert_eq!(text, expected);
                    assert_eq!(local.message_in(locale, None), expected);
                    assert_eq!(view.picker(), Some(&picker));
                })
                .unwrap();
        }
        assert_eq!(calls(dir.path()).len(), 1);

        // Busy: a summary of the meeting is being generated.
        reply(
            dir.path(),
            json!({"error": {"code": "library_busy",
                             "message": "library busy: an enrichment of it is queued"}}),
        );
        let picker = start_line(&window, cx, 1);
        this_line(&window, cx);
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(calls(dir.path()).len(), 2);
        window
            .update(cx, |view, _, cx| {
                let (ids, text) = view.line_error(cx).unwrap();
                assert_eq!(ids, [2]);
                assert!(text.contains("busy"), "{text}");
                // The picker stays open to try again.
                assert!(view.picker().is_some());
            })
            .unwrap();
        draw(&window, cx);

        // A failed command keeps its diagnostic payload out of the localized notice.
        for locale in [Locale::PtBr, Locale::FrFr] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            reply(
                dir.path(),
                json!({"error":{"code":"io","message":"/private/synthetic.wav"}}),
            );
            let picker = start_line(&window, cx, 1);
            this_line(&window, cx);
            click(&window, cx, &picker, "ana@example", &s.ana);
            window
                .update(cx, |view, _, cx| {
                    let (_, text) = view.line_error(cx).unwrap();
                    assert_eq!(
                        text,
                        failure_text(
                            i18n::t_in(locale, Key::MeetingFailureNameLine),
                            i18n::t_in(locale, Key::FeedbackCauseFile),
                            ""
                        )
                    );
                })
                .unwrap();
        }
    }

    // ---- speaker samples ----

    /// The seeded meeting with a natively playable recording on disk.
    pub(super) fn with_recording(m: &mut Meeting, _: &Synthetic) {
        m.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: "audio.m4a".into(),
            original_path: None,
            sha256: broscribe_core::schema::sha256_hex(b"synthetic"),
            source_sha256: None,
            sources: Vec::new(),
            bytes: 9,
            retention_override: None,
            delete_after: None,
        });
    }

    fn player_state(app: &Entity<AppState>, cx: &mut TestAppContext) -> PlayerState {
        app.update(cx, |s, _| s.player_mut().unwrap().poll())
    }

    #[gpui::test]
    fn who_spoke_plays_only_proposals_with_a_known_voice_sample(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree::draw_and_read;
        use broscribe_core::schema::Suggestion;
        use broscribe_platform::fakes::FakeAudioPlayer;
        use gpui::VisualTestContext;

        let (window, app, lib, s, dir) = open_edited(cx, |meeting, s| {
            let speaker = meeting.speaker_mut(sid(3)).unwrap();
            speaker.assignment = Assignment::Suggested;
            speaker.suggestion = Some(Suggestion {
                person_id: s.ana.clone(),
                score: 0.7,
            });
        });
        fixtures::enroll_replayable(&lib, &s.jose, &fixtures::voice(1.0));
        fixtures::enroll(&lib, &s.ana, &fixtures::voice(0.6));
        let data = load_meeting_data(&lib, &s.meeting, dir.path()).unwrap();
        assert_eq!(data.reference_voices.keys().collect::<Vec<_>>(), [&s.jose]);
        let clip = &data.reference_voices[&s.jose];
        assert!(
            matches!(&clip.source, ops::ClipSource::Enrollment { person_id, .. } if person_id == &s.jose)
        );
        assert_eq!((clip.start_s, clip.end_s), (1.0, 2.0));

        app.update(cx, |state, _| {
            state.set_player(Box::new(FakeAudioPlayer::new(60.0)))
        });
        speakers_tab(&window, cx);
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(1040.), px(900.)));
        let play = "speaker-reference-voice-2";
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find(play)),
            (
                "Button",
                "Play José Pereira's voice, a saved sample of their known voice"
            )
        );
        tree.find("speaker-accept-3");
        assert!(tree.all("speaker-reference-voice-3").is_empty());

        window
            .update(&mut visual, |view, _, cx| {
                view.toggle_reference_voice(&s.jose, cx)
            })
            .unwrap();
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 1.0 }
        );
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find(play)),
            ("Button", "Stop José Pereira's voice")
        );
        window
            .update(&mut visual, |view, _, cx| {
                view.toggle_reference_voice(&s.jose, cx)
            })
            .unwrap();
        app.update(cx, |state, _| {
            assert!(!state.player_mut().unwrap().is_playing())
        });

        window
            .update(&mut visual, |view, _, cx| {
                view.toggle_reference_voice(&s.jose, cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert!(matches!(
            player_state(&app, &mut visual),
            PlayerState::Playing { .. }
        ));
        window
            .update(&mut visual, |view, window, cx| {
                view.set_dismissed(sid(2), true, window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        assert!(visual.update(draw_and_read).all(play).is_empty());
        assert!(!matches!(
            player_state(&app, &mut visual),
            PlayerState::Playing { .. }
        ));
    }

    #[gpui::test]
    fn r43_open_meeting_refuses_a_replaced_playback_cache(cx: &mut TestAppContext) {
        refuses_a_replaced_playback_cache(cx, CacheReplacement::BeforePlay);
    }

    #[gpui::test]
    fn r47_speed_change_refuses_a_replaced_playback_cache(cx: &mut TestAppContext) {
        refuses_a_replaced_playback_cache(cx, CacheReplacement::BeforeSpeedChange);
    }

    #[gpui::test]
    fn r48_play_refuses_a_cache_replaced_at_player_open(cx: &mut TestAppContext) {
        refuses_a_replaced_playback_cache(cx, CacheReplacement::AtOpen);
    }

    #[derive(PartialEq, Eq)]
    enum CacheReplacement {
        BeforePlay,
        BeforeSpeedChange,
        AtOpen,
    }

    fn refuses_a_replaced_playback_cache(cx: &mut TestAppContext, when: CacheReplacement) {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::schema::RecordingSource;
        use broscribe_pipeline::worker::wav_16k_bytes;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        let mut meeting = lib.load_meeting(&s.meeting).unwrap();
        with_recording(&mut meeting, &s);
        let audio = lib.meeting_dir(&s.meeting).unwrap().join("audio.m4a");
        std::fs::write(&audio, b"synthetic").unwrap();
        let recording = meeting.recording.as_mut().unwrap();
        recording.sources = vec![RecordingSource {
            path: audio,
            track_index: 0,
            offset_s: 0.0,
            sha256: recording.sha256.clone(),
        }];
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let sha = &meeting.recording.as_ref().unwrap().sha256;
        let cache_dir = app.read_with(cx, |state, _| state.paths().cache_dir.clone());
        let cache = playback_cache_path(&cache_dir, sha);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(&cache, wav_16k_bytes(&[0.0; 4]).unwrap()).unwrap();
        Store::cache(&cache_dir, lib.root())
            .record(
                &Owner::Meeting(s.meeting.clone()),
                &cache,
                Kind::PlaybackCache,
            )
            .unwrap();

        let mut player = broscribe_platform::fakes::FakeAudioPlayer::new(60.0);
        player.native_extensions = vec!["wav".into(), "m4a".into()];
        let replacement = wav_16k_bytes(&[0.5; 7]).unwrap();
        if when == CacheReplacement::AtOpen {
            let other = cache.with_extension("replacement.wav");
            std::fs::write(&other, &replacement).unwrap();
            let cache = cache.clone();
            player.before_open = Some(Box::new(move || std::fs::rename(other, cache).unwrap()));
        }
        let id = s.meeting.clone();
        app.update(cx, |state, cx| {
            state.set_player(Box::new(player));
            state.open_meeting(id.clone(), cx);
        });
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("play-pause")), ("Button", "Play"));
        window
            .update(&mut visual, |view, window, cx| {
                assert!(!view.native && matches!(view.playable(), Playable::File(_)));
                view.set_position(20.0, false, window, cx);
            })
            .unwrap();
        if when == CacheReplacement::BeforeSpeedChange {
            click_meeting_control(&mut visual, "play-pause");
            visual.run_until_parked();
            assert!(matches!(
                player_state(&app, &mut visual),
                PlayerState::Playing { position_s: 20.0 }
            ));
            window
                .update(&mut visual, |view, window, cx| {
                    view.set_playback_rate(1.25, window, cx);
                })
                .unwrap();
            visual.run_until_parked();
            assert_eq!(app.read_with(&visual, |s, _| s.playback_rate), 1.25);
            assert_eq!(
                player_state(&app, &mut visual),
                PlayerState::Playing { position_s: 20.0 }
            );
        }
        if when != CacheReplacement::AtOpen {
            std::fs::write(&cache, &replacement).unwrap();
        }
        if when == CacheReplacement::BeforeSpeedChange {
            window
                .update(&mut visual, |view, window, cx| {
                    view.set_playback_rate(1.5, window, cx);
                })
                .unwrap();
        } else {
            click_meeting_control(&mut visual, "play-pause");
        }
        visual.run_until_parked();
        window
            .update(&mut visual, |view, _, _| {
                assert!(!view.playback().playing && !view.playback().loaded);
                assert!(matches!(view.playable(), Playable::NeedsCache));
                assert_eq!(view.playback().position_s, 20.0);
            })
            .unwrap();
        assert!(!matches!(
            player_state(&app, &mut visual),
            PlayerState::Playing { .. }
        ));
        assert_eq!(std::fs::read(&cache).unwrap(), replacement);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("play-pause")),
            ("Button", "Prepare audio")
        );
        assert_eq!(
            tree.read(tree.find("playback-state")).1,
            "Playback audio needs to be prepared again."
        );
        click_meeting_control(&mut visual, "play-pause");
        window
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.playback.pending_start, Some(20.0));
            })
            .unwrap();
    }

    #[gpui::test]
    fn speaker_sample_plays_its_range_and_hands_off_with_the_bar(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            with_recording(&mut m, &s);
            tx.save_meeting(&m)
        })
        .unwrap();
        std::fs::write(
            lib.meeting_dir(&s.meeting).unwrap().join("audio.m4a"),
            b"synthetic",
        )
        .unwrap();
        app.update(cx, |st, _| {
            st.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                view.set_tab(MeetingTab::Speakers, cx);
                // Voice 1 speaks 5–8 s: that range is the sample.
                assert_eq!(
                    view.speaker_sample(sid(1)).map(|c| (c.start_s, c.end_s)),
                    Some((5.0, 8.0))
                );
                // The bar plays first: the file opens off the UI loop.
                view.play_from(20.0, window, cx);
                assert!(view.playback().preparing && !view.playback().loaded);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && !view.playback().preparing);
            })
            .unwrap();
        draw(&window, cx);
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 20.0 }
        );
        // Starting the sample pauses the bar at its position.
        window
            .update(cx, |view, _, cx| view.toggle_sample(sid(1), cx))
            .unwrap();
        cx.run_until_parked();
        draw(&window, cx);
        window
            .update(cx, |view, _, _| {
                assert!(view.sample_playing(sid(1)));
                assert!(!view.playback().loaded && !view.playback().playing);
                assert_eq!(view.playback().position_s, 20.0);
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 5.0 }
        );
        // It stops at the end of its range.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(3_100));
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(!view.sample_playing(sid(1))))
            .unwrap();
        app.update(cx, |s, _| assert!(!s.player_mut().unwrap().is_playing()));

        // The bar's Play stops a playing sample and takes the player back.
        window
            .update(cx, |view, _, cx| view.toggle_sample(sid(2), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert!(view.sample_playing(sid(2)));
                view.toggle_playback(window, cx);
                assert!(!view.sample_playing(sid(2)));
                assert!(view.playback().preparing);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && view.playback().playing);
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 20.0 }
        );
        // "Stop" stops the sample itself.
        window
            .update(cx, |view, _, cx| view.toggle_sample(sid(3), cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert!(view.sample_playing(sid(3)));
                view.toggle_sample(sid(3), cx);
                assert!(!view.sample_playing(sid(3)));
            })
            .unwrap();
        app.update(cx, |s, _| assert!(!s.player_mut().unwrap().is_playing()));
    }

    #[gpui::test]
    fn a_reload_follows_the_playing_speaker_sample_or_stops_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        let edit = |change: &dyn Fn(&mut Meeting)| {
            lib.write(|tx| {
                let mut m = tx.library().load_meeting(&s.meeting)?;
                change(&mut m);
                tx.save_meeting(&m)
            })
            .unwrap();
        };
        edit(&|m| {
            with_recording(m, &s);
            m.segments.push(seg(10, 1, 20.0, "a second line"));
        });
        std::fs::write(
            lib.meeting_dir(&s.meeting).unwrap().join("audio.m4a"),
            b"synthetic",
        )
        .unwrap();
        app.update(cx, |st, _| {
            st.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        let reload = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, window, cx| view.reload(window, cx))
                .unwrap();
            cx.run_until_parked();
        };
        let current = |cx: &mut TestAppContext| {
            window
                .update(cx, |view, _, _| {
                    let clips = speaker_clips(view.data.as_ref(), sid(1));
                    let key = sample_key(sid(1));
                    let ix = view.sample_cursor.index(&key, clips.len());
                    (
                        view.sample_playing(sid(1)),
                        view.sample_cursor.is_current(&key).then(|| {
                            let label = crate::views::speaker_review::sample_label;
                            (
                                label(ix, clips.len(), crate::i18n::Locale::EnUs),
                                clips[ix].start,
                            )
                        }),
                    )
                })
                .unwrap()
        };
        window
            .update(cx, |view, _, cx| {
                view.set_tab(MeetingTab::Speakers, cx);
                view.toggle_sample(sid(1), cx);
                view.step_sample(sid(1), true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(current(cx), (true, Some(("Sample 2 of 2".into(), 20.0))));
        // Moved: a longer line ranks first; the cursor follows the clip.
        edit(&|m| {
            let mut long = seg(11, 1, 40.0, "a long line");
            long.end = 50.0;
            m.segments.push(long);
        });
        reload(cx);
        assert_eq!(current(cx), (true, Some(("Sample 3 of 3".into(), 20.0))));
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 20.0 }
        );
        // Removed: the playing line is no longer a candidate; it stops.
        edit(&|m| m.segments.retain(|seg| seg.id != 10));
        reload(cx);
        assert_eq!(current(cx), (false, None));
        app.update(cx, |s, _| assert!(!s.player_mut().unwrap().is_playing()));
    }

    fn open_needs_cache_meeting(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<AppState>,
        broscribe_core::Library,
        fixtures::Synthetic,
        gpui::WindowHandle<MeetingView>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            with_recording(&mut m, &s);
            m.duration_s = 60.0;
            tx.save_meeting(&m)
        })
        .unwrap();
        let original = lib.meeting_dir(&s.meeting).unwrap().join("audio.m4a");
        std::fs::write(&original, b"synthetic").unwrap();
        // A multi-track recording the native player would cut short.
        let mut player = broscribe_platform::fakes::FakeAudioPlayer::new(60.0);
        player.needs_cache = vec![original];
        app.update(cx, |st, _| st.set_player(Box::new(player)));
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        (dir, app, lib, s, window)
    }

    fn publish_verified_playback_cache(
        app: &Entity<AppState>,
        lib: &broscribe_core::Library,
        meeting: &broscribe_core::MeetingId,
        cache: &Path,
        bytes: &[u8],
        cx: &TestAppContext,
    ) {
        use broscribe_core::ledger::Store;

        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(cache, bytes).unwrap();
        let cache_dir = app.read_with(cx, |state, _| state.paths().cache_dir.clone());
        Store::cache(&cache_dir, lib.root())
            .record_playback(
                meeting,
                cache,
                broscribe_core::ledger::file_mark(cache).unwrap(),
                lib.load_meeting(meeting).unwrap().recording.unwrap().sha256,
            )
            .unwrap();
    }

    #[gpui::test]
    fn a_recording_the_player_cannot_play_faithfully_plays_from_the_cache(cx: &mut TestAppContext) {
        let (_dir, app, lib, s, window) = open_needs_cache_meeting(cx);
        window
            .update(cx, |view, window, cx| view.play_from(20.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        // Never shown as playing or as a plain error: it waits for the cache.
        let cache = window
            .update(cx, |view, _, _| {
                let playback = view.playback();
                assert!(!playback.loaded && !playback.playing && !playback.preparing);
                assert!(playback.error.is_none());
                assert_eq!(playback.pending_start, Some(20.0));
                match &view.data().unwrap().audio {
                    AudioSource::Available { cache, .. } => cache.clone(),
                    other => panic!("audio: {other:?}"),
                }
            })
            .unwrap();
        // The cache is made (as the CLI job would); the reload plays it.
        publish_verified_playback_cache(&app, &lib, &s.meeting, &cache, b"synthetic wav", cx);
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && view.playback().playing);
                assert_eq!(view.playback().pending_start, None);
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 20.0 }
        );

        // If the cache disappears while playing and a reload clears cache_ready,
        // seeking enters NeedsCache by retiring the old stream/tick immediately.
        // A second seek updates only pending_start, ticks cannot move the target,
        // and Cancel ensures a fresh verified copy starts nothing.
        std::fs::remove_file(&cache).unwrap();
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert!(matches!(
                    view.data().unwrap().audio,
                    AudioSource::Available {
                        cache_ready: false,
                        ..
                    }
                ));
                assert!(view.playback().loaded && view.playback().playing);
                view.seek(30.0, window, cx);
                assert!(!view.playback().loaded && !view.playback().playing);
                assert!(!view.playback().preparing && !view.ticking);
                assert_eq!(view.playback().pending_start, Some(30.0));
                assert_eq!(view.playback().position_s, 30.0);
            })
            .unwrap();
        assert_eq!(player_state(&app, cx), PlayerState::Stopped);
        cx.run_until_parked();

        let gen_after_first_seek = window
            .update(cx, |view, window, cx| {
                let load_gen = view.load_generation;
                view.seek(40.0, window, cx);
                assert_eq!(view.playback().pending_start, Some(40.0));
                assert_eq!(view.playback().position_s, 40.0);
                load_gen
            })
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert_eq!(
                    view.load_generation, gen_after_first_seek,
                    "a second seek while waiting must not trigger request_cache again"
                );
                assert_eq!(view.playback().position_s, 40.0);
                assert_eq!(view.playback().pending_start, Some(40.0));
                view.toggle_playback(window, cx);
                assert_eq!(view.playback().pending_start, None);
                assert!(!view.playback().loaded && !view.playback().playing);
            })
            .unwrap();
        assert_eq!(player_state(&app, cx), PlayerState::Stopped);

        publish_verified_playback_cache(&app, &lib, &s.meeting, &cache, b"synthetic wav v2", cx);
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(!view.playback().loaded && !view.playback().playing);
                assert!(!view.playback().preparing);
                assert_eq!(view.playback().pending_start, None);
            })
            .unwrap();
        assert_eq!(player_state(&app, cx), PlayerState::Stopped);

        // Repeat from paused playback without cancelling: seeking twice while
        // waiting preserves the paused state and opens paused at the last target.
        window
            .update(cx, |view, window, cx| view.play_from(10.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| view.toggle_playback(window, cx))
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Paused { position_s: 10.0 }
        );

        std::fs::remove_file(&cache).unwrap();
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                assert!(view.playback().loaded && !view.playback().playing);
                view.seek(25.0, window, cx);
                assert!(!view.playback().loaded && !view.playback().playing);
                assert_eq!(view.playback().pending_start, Some(25.0));
                assert_eq!(view.playback().position_s, 25.0);
            })
            .unwrap();
        assert_eq!(player_state(&app, cx), PlayerState::Stopped);
        cx.run_until_parked();

        let gen_after_paused_seek = window
            .update(cx, |view, window, cx| {
                let load_gen = view.load_generation;
                view.seek(35.0, window, cx);
                assert_eq!(view.playback().pending_start, Some(35.0));
                assert_eq!(view.playback().position_s, 35.0);
                load_gen
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.load_generation, gen_after_paused_seek);
            })
            .unwrap();

        publish_verified_playback_cache(&app, &lib, &s.meeting, &cache, b"synthetic wav v3", cx);
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && !view.playback().playing);
                assert!(!view.playback().preparing);
                assert_eq!(view.playback().pending_start, None);
                assert_eq!(view.playback().position_s, 35.0);
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Paused { position_s: 35.0 }
        );
    }

    #[gpui::test]
    fn seek_while_waiting_for_playback_cache_updates_pending_start_without_requeueing(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::queue::{PLAYBACK_KIND, Queue};

        let (_dir, app, lib, s, window) = open_needs_cache_meeting(cx);
        window
            .update(cx, |view, window, cx| view.play_from(20.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        let queue = Queue::open(lib.root()).unwrap();
        let jobs_before = queue.list(PLAYBACK_KIND).unwrap().len();
        assert_eq!(jobs_before, 1);

        // Seeking while waiting clamps and updates pending_start without running request_cache again.
        let (cache, gen_before) = window
            .update(cx, |view, window, cx| {
                let gen_before = view.load_generation;
                assert_eq!(view.playback().pending_start, Some(20.0));
                view.seek(999.0, window, cx);
                assert_eq!(view.playback().pending_start, Some(60.0));
                assert_eq!(view.playback().position_s, 60.0);
                view.seek(45.0, window, cx);
                assert_eq!(view.playback().pending_start, Some(45.0));
                assert_eq!(view.playback().position_s, 45.0);
                let cache = match &view.data().unwrap().audio {
                    AudioSource::Available { cache, .. } => cache.clone(),
                    other => panic!("audio: {other:?}"),
                };
                (cache, gen_before)
            })
            .unwrap();
        cx.run_until_parked();
        let jobs_after = queue.list(PLAYBACK_KIND).unwrap().len();
        assert_eq!(jobs_after, 1);
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.load_generation, gen_before,
                    "seeking while waiting for cache must not trigger request_cache/reload"
                );
            })
            .unwrap();

        // Once the cache finishes and reloads, playback starts at the sought timestamp.
        publish_verified_playback_cache(&app, &lib, &s.meeting, &cache, b"synthetic wav", cx);
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && view.playback().playing);
                assert_eq!(view.playback().pending_start, None);
                assert_eq!(view.playback().position_s, 45.0);
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 45.0 }
        );
    }

    #[gpui::test]
    fn seek_cancel_error_and_paused_reseek_leave_playback_and_errors_consistent(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::player::{
            AudioPlayer, PREPARE_TIMEOUT, PlaybackPreparation, PlaybackRequests, PreparedPlayback,
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ControllablePlayer {
            inner: broscribe_platform::fakes::FakeAudioPlayer,
            requests: PlaybackRequests,
            fail_probe: Arc<AtomicBool>,
        }

        impl AudioPlayer for ControllablePlayer {
            fn can_play_natively(&self, path: &Path) -> bool {
                self.inner.can_play_natively(path)
            }
            fn prepare(&mut self, path: &Path) -> broscribe_platform::Result<PlaybackPreparation> {
                if self.fail_probe.load(Ordering::SeqCst) {
                    return Ok(self.requests.begin(
                        path,
                        PREPARE_TIMEOUT,
                        Box::new(|_, _| {
                            Err(broscribe_platform::Error::InvalidInput(
                                "synthetic probe failure".into(),
                            ))
                        }),
                    ));
                }
                self.inner.prepare(path)
            }
            fn play_prepared(
                &mut self,
                prepared: PreparedPlayback,
                start_s: f64,
                end_s: Option<f64>,
            ) -> broscribe_platform::Result<()> {
                self.inner.play_prepared(prepared, start_s, end_s)
            }
            fn set_rate(&mut self, rate: f32) -> broscribe_platform::Result<()> {
                self.inner.set_rate(rate)
            }
            fn pause(&mut self) {
                self.inner.pause()
            }
            fn resume(&mut self) -> broscribe_platform::Result<()> {
                self.inner.resume()
            }
            fn stop(&mut self) {
                self.requests.supersede();
                self.inner.stop()
            }
            fn position_s(&self) -> Option<f64> {
                self.inner.position_s()
            }
            fn ends_clips(&self) -> bool {
                self.inner.ends_clips()
            }
            fn is_playing(&self) -> bool {
                self.inner.is_playing()
            }
            fn poll(&mut self) -> PlayerState {
                self.inner.poll()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            with_recording(&mut m, &s);
            m.duration_s = 60.0;
            tx.save_meeting(&m)
        })
        .unwrap();
        std::fs::write(
            lib.meeting_dir(&s.meeting).unwrap().join("audio.m4a"),
            b"synthetic",
        )
        .unwrap();
        let fail_probe = Arc::new(AtomicBool::new(false));
        app.update(cx, |st, _| {
            st.set_player(Box::new(ControllablePlayer {
                inner: broscribe_platform::fakes::FakeAudioPlayer::new(60.0),
                requests: PlaybackRequests::new(),
                fail_probe: fail_probe.clone(),
            }))
        });
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();

        // 1) Play at 10s, seek to 40s, then Cancel while still preparing:
        //    the old stream stops immediately and completing the probe starts nothing.
        window
            .update(cx, |view, window, cx| view.play_from(10.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 10.0 }
        );
        window
            .update(cx, |view, window, cx| {
                view.seek(40.0, window, cx);
                assert!(view.playback().preparing);
                assert!(!view.playback().loaded && !view.playback().playing);
                assert_eq!(view.playback().position_s, 40.0);
                // Cancel button calls toggle_playback while preparing.
                view.toggle_playback(window, cx);
                assert!(!view.playback().preparing && !view.playback().loaded);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(
                    !view.playback().loaded
                        && !view.playback().playing
                        && !view.playback().preparing
                );
                assert_eq!(view.playback().position_s, 40.0);
            })
            .unwrap();
        assert_eq!(player_state(&app, cx), PlayerState::Stopped);

        // 2) Repeated seeks while paused preserve the paused state.
        window
            .update(cx, |view, window, cx| view.play_from(10.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                view.toggle_playback(window, cx);
                assert!(view.playback().loaded && !view.playback().playing);
                view.seek(25.0, window, cx);
                assert!(view.playback().preparing);
                view.seek(35.0, window, cx);
                assert!(view.playback().preparing);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && !view.playback().playing);
                assert_eq!(view.playback().position_s, 35.0);
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Paused { position_s: 35.0 }
        );

        // 3) Ordinary preparation error during seek stops the previous stream,
        //    records playback.error (not cache_failed), and a successful retry clears
        //    both error and any stale cache_failed banner.
        window
            .update(cx, |view, window, cx| view.play_from(10.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 10.0 }
        );
        fail_probe.store(true, Ordering::SeqCst);
        window
            .update(cx, |view, window, cx| view.seek(45.0, window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(player_state(&app, cx), PlayerState::Stopped);
        window
            .update(cx, |view, _, _| {
                assert!(
                    !view.playback().loaded
                        && !view.playback().playing
                        && !view.playback().preparing
                );
                assert!(view.playback().error.is_some());
                assert!(view.playback().cache_failed.is_none());
            })
            .unwrap();

        // Retry after a stale cache_failed clears it once start_playback succeeds.
        fail_probe.store(false, Ordering::SeqCst);
        window
            .update(cx, |view, window, cx| {
                view.playback.cache_failed = Some(PlaybackCause::CacheJob(Some("stale".into())));
                view.play_from(45.0, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.playback().loaded && view.playback().playing);
                assert!(view.playback().error.is_none());
                assert!(view.playback().cache_failed.is_none());
            })
            .unwrap();
        assert_eq!(
            player_state(&app, cx),
            PlayerState::Playing { position_s: 45.0 }
        );
    }

    #[gpui::test]
    fn speaker_sample_is_disabled_without_audio(cx: &mut TestAppContext) {
        let (window, app, _lib, _s, _dir) = open_meeting(cx);
        app.update(cx, |st, _| {
            st.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        draw(&window, cx);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.speaker_sample(sid(1)), None);
                view.toggle_sample(sid(1), cx);
                assert!(!view.sample_playing(sid(1)));
                assert!(view.samples.active().is_none());
            })
            .unwrap();
        cx.run_until_parked();
        app.update(cx, |s, _| assert!(!s.player_mut().unwrap().is_playing()));
    }

    fn row_dismissed(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext, n: u32) -> bool {
        window
            .update(cx, |view, _, _| {
                let data = view.data().unwrap();
                let row = data.speakers.iter().find(|r| r.id == sid(n)).unwrap();
                assert_eq!(
                    row.review_dismissed,
                    ops::review_dismissed(&data.meeting, sid(n))
                );
                row.review_dismissed
            })
            .unwrap()
    }

    #[gpui::test]
    fn speakers_tab_cant_tell_offers_undo_and_restore(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_meeting(cx);
        let label = window
            .update(cx, |view, _, _| {
                view.data().unwrap().speakers[1].label_in(Locale::EnUs)
            })
            .unwrap();
        let dismiss = |cx: &mut TestAppContext, n: u32, dismissed: bool| {
            window
                .update(cx, |view, window, cx| {
                    view.set_dismissed(sid(n), dismissed, window, cx)
                })
                .unwrap();
            cx.run_until_parked();
            draw(&window, cx);
        };
        let flag = |n: u32| {
            lib.load_meeting(&s.meeting)
                .unwrap()
                .speaker(sid(n))
                .unwrap()
                .review_dismissed_at
                .is_some()
        };
        // "Can't tell" on the suggested speaker: dismissed, nothing else.
        dismiss(cx, 2, true);
        assert!(flag(2));
        assert!(row_dismissed(&window, cx, 2));
        assert_eq!(named(&lib, &s, 2).0, Assignment::Suggested);
        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.notice_text(view.last_notice().unwrap(), cx),
                    format!("{label}: dismissed.")
                );
            })
            .unwrap();
        // Undo restores it.
        window
            .update(cx, |view, window, cx| {
                assert_eq!(view.undo.as_ref().map(|u| u.speaker), Some(sid(2)));
                view.undo_dismiss(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!flag(2));
        assert!(!row_dismissed(&window, cx, 2));
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.notice_text(view.last_notice().unwrap(), cx), "Undone.");
            })
            .unwrap();
        // Restore on the dismissed chip's row.
        dismiss(cx, 2, true);
        dismiss(cx, 2, false);
        assert!(!flag(2));
        window
            .update(cx, |view, _, _| assert!(view.undo.is_none()))
            .unwrap();

        // A reanalysed meeting refuses; nothing is written.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.speaker_namespace = "replacement-analysis".into();
            tx.save_meeting(&m)
        })
        .unwrap();
        dismiss(cx, 1, true);
        assert!(!flag(1));
        assert_eq!(
            notice(&window, cx),
            Notice::Failure(Key::MeetingFailureReanalyzed)
        );
    }

    fn closest_voices(picker: &Entity<PersonPicker>, cx: &mut TestAppContext) -> Vec<PersonId> {
        picker.read_with(cx, |p, _| {
            p.closest_voices().map(|c| c.id.clone()).collect()
        })
    }

    #[gpui::test]
    fn name_pickers_list_the_speakers_closest_voices(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) =
            open_edited(cx, |m, _| fixtures::set_voice(m, 1, &fixtures::voice(1.0)));
        fixtures::enroll(&lib, &s.ana, &fixtures::voice(1.0));
        fixtures::enroll(&lib, &s.jose, &fixtures::voice(0.6));
        // Transcript "Name…" on Voice 1's line.
        let picker = start_line(&window, cx, 0);
        assert_eq!(closest_voices(&picker, cx), [s.ana.clone(), s.jose.clone()]);
        // A reload of the meeting recomputes from the speaker as read now.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            fixtures::set_voice(&mut m, 1, &fixtures::voice(0.6));
            tx.save_meeting(&m)
        })
        .unwrap();
        app.update(cx, |st, cx| {
            st.library_changed(
                &crate::watch::Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(closest_voices(&picker, cx), [s.jose.clone(), s.ana.clone()]);
        // Speakers tab "Name"; a speaker without a voice lists none.
        window
            .update(cx, |view, _, cx| view.set_tab(MeetingTab::Speakers, cx))
            .unwrap();
        let picker = start(&window, cx, 1);
        assert_eq!(closest_voices(&picker, cx), [s.jose.clone(), s.ana.clone()]);
        let picker = start(&window, cx, 2);
        assert!(closest_voices(&picker, cx).is_empty());
    }

    fn changed(app: &Entity<AppState>, cx: &mut TestAppContext, people: bool) {
        app.update(cx, |st, cx| {
            st.library_changed(
                &crate::watch::Changes {
                    index: true,
                    people,
                    ..Default::default()
                },
                cx,
            )
        });
    }

    #[gpui::test]
    fn unrelated_reloads_keep_closest_voices_and_the_highlight(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) =
            open_edited(cx, |m, _| fixtures::set_voice(m, 1, &fixtures::voice(1.0)));
        fixtures::enroll(&lib, &s.ana, &fixtures::voice(1.0));
        fixtures::enroll(&lib, &s.jose, &fixtures::voice(0.6));
        // More people than the picker shows at once.
        lib.write(|tx| {
            for i in 0..6 {
                tx.save_person(&Person::new(
                    PersonId::random(),
                    format!("Extra Person {i}"),
                ))?;
            }
            broscribe_core::index::Index::rebuild(tx)
        })
        .unwrap();
        assert!(fixtures::people_count(&lib) > crate::views::person_picker::MAX_RESULTS);
        let picker = start_line(&window, cx, 0);
        assert_eq!(closest_voices(&picker, cx), [s.ana.clone(), s.jose.clone()]);
        let (generation, jose) = picker.update(cx, |p, cx| {
            p.move_highlight(true, cx);
            p.move_highlight(true, cx);
            assert_eq!(p.highlighted(), Some(1));
            assert_eq!(
                p.candidates().count(),
                crate::views::person_picker::MAX_RESULTS
            );
            (p.voice_generation(), p.voice_of(&s.jose).cloned().unwrap())
        });
        // The meeting reloads unchanged: nothing is recomputed or moved.
        changed(&app, cx, false);
        cx.run_until_parked();
        picker.read_with(cx, |p, _| {
            assert_eq!(p.highlighted(), Some(1));
            assert_eq!(p.candidates().nth(1).unwrap().id, s.jose);
            assert_eq!(p.voice_of(&s.jose), Some(&jose));
            assert_eq!(
                p.voice_generation(),
                generation + 1,
                "only the in-flight drop at reload start, no new request"
            );
        });
        assert_eq!(closest_voices(&picker, cx), [s.ana.clone(), s.jose.clone()]);
    }

    #[gpui::test]
    fn a_changed_speaker_drops_voices_in_flight(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_edited(cx, |m, s| {
            fixtures::set_voice(m, 1, &fixtures::voice(1.0));
            let speaker = m.speaker_mut(sid(1)).unwrap();
            speaker.assignment = Assignment::Suggested;
            speaker.suggestion = Some(broscribe_core::schema::Suggestion {
                person_id: s.ana.clone(),
                score: 1.0,
            });
        });
        fixtures::enroll(&lib, &s.ana, &fixtures::voice(1.0));
        fixtures::enroll(&lib, &s.jose, &fixtures::voice(0.6));
        // Open the line picker without letting its request finish.
        let picker = window
            .update(cx, |view, window, cx| {
                view.start_line_naming(0, window, cx);
                view.picker().unwrap().clone()
            })
            .unwrap();
        let in_flight = picker.read_with(cx, |p, _| p.voice_generation());
        // Forgetting Ana's voice clears the speaker's suggestion of her.
        ops::with_index(&lib, |tx, index| {
            ops::forget_voice(tx, index, s.ana.as_str())
        })
        .unwrap();
        changed(&app, cx, true);
        picker.update(cx, |p, cx| {
            let old = ops::VoiceMatch {
                person_id: s.ana.clone(),
                score: 1.0,
                likely: false,
                current_suggestion: true,
            };
            assert!(!p.apply_voices(in_flight, Ok(vec![old]), cx));
            assert!(p.voice_of(&s.ana).is_none());
        });
        cx.run_until_parked();
        assert_eq!(closest_voices(&picker, cx), std::slice::from_ref(&s.jose));
        let now = lib.load_meeting(&s.meeting).unwrap();
        assert!(now.speaker(sid(1)).unwrap().suggestion.is_none());
        picker.read_with(cx, |p, _| {
            assert!(p.voice_of(&s.ana).is_none());
            assert_eq!(
                p.voice_target().and_then(|t| t.speaker()),
                now.speaker(sid(1)),
                "recomputed for the speaker as reloaded"
            );
            assert!(!p.voice_of(&s.jose).unwrap().current_suggestion);
        });
    }

    // ---- speaker groups ----

    /// S3 (5 s, one line right after S1's "bye") merged into S1.
    fn grouped(origin: GroupOrigin) -> Meeting {
        let mut m = meeting();
        let mut s3 = Speaker::new(sid(3), "t0");
        s3.talk_s = 5.0;
        m.speakers.push(s3);
        m.segments.push(seg(5, 3, 13.0, "and more"));
        m.speaker_groups
            .push(broscribe_core::schema::SpeakerGroup::new(
                sid(1),
                [sid(3)],
                origin,
            ));
        m
    }

    fn refresh_jobs(lib: &Library) -> Vec<(String, serde_json::Value)> {
        Queue::open(lib.root())
            .unwrap()
            .list(broscribe_core::queue::VECTORS_KIND)
            .unwrap()
            .into_iter()
            .map(|j| (j.key, j.input))
            .collect()
    }

    #[test]
    fn vectors_are_refreshed_exactly_when_members_are_separated() {
        let ana = Person::new(PersonId::random(), "Synthetic Ana");
        let bia = Person::new(PersonId::random(), "Synthetic Bia");
        let cli = |dir: &tempfile::TempDir, lib: &Library| {
            crate::test_support::runner(dir.path().join("missing-cli"), lib.root().into())
        };
        // S3, merged into S1, was marked not to be Ana.
        let mut m = grouped(GroupOrigin::User);
        m.speaker_mut(sid(3)).unwrap().rejected_person_ids = vec![ana.id.clone()];

        // Naming the group Bia keeps it whole: no refresh.
        let (_dir, lib) = library_with(&m);
        lib.write(|tx| tx.save_person(&bia)).unwrap();
        crate::views::retention_fixtures::due_recording(&lib, &m.id);
        let fence = SpeakerFence::of(&m);
        let naming =
            name_speaker_and_queue(&lib, &m.id, sid(3), bia.id.as_str(), MODEL, &fence).unwrap();
        assert_eq!(naming.speaker_id, sid(1), "the member names its group");
        let jobs = Queue::open(lib.root()).unwrap().list(CONFIRM_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].key.split_once("/explicit/").unwrap().0,
            format!("{}/S1/{}/{MODEL}", m.id, bia.id)
        );
        assert_eq!(jobs[0].input["speaker_id"], "S1");
        assert!(naming.separated.is_empty());
        assert!(refresh_jobs(&lib).is_empty());
        assert!(ops::is_grouped_member(
            &lib.load_meeting(&m.id).unwrap(),
            sid(3)
        ));

        // Naming it Ana separates S3: one refresh job for the meeting, in
        // the same write; a second separating write reuses it.
        let (_dir, lib) = library_with(&m);
        lib.write(|tx| tx.save_person(&ana)).unwrap();
        let naming =
            name_speaker_and_queue(&lib, &m.id, sid(1), ana.id.as_str(), MODEL, &fence).unwrap();
        assert_eq!(naming.separated.len(), 1, "{naming:?}");
        assert!(!ops::is_grouped_member(
            &lib.load_meeting(&m.id).unwrap(),
            sid(3)
        ));
        let revision = broscribe_core::index::Index::open_readonly(lib.root())
            .unwrap()
            .window_revision(&m.id)
            .unwrap();
        let expected = vec![(
            m.id.to_string(),
            json!({ "meeting_id": m.id, "search_revision": revision }),
        )];
        assert_eq!(refresh_jobs(&lib), expected);
        lib.write(|tx| {
            queue_vector_refresh(
                tx,
                &m.id,
                &[ops::Separation {
                    speaker_id: sid(3),
                    kept: sid(1),
                    reason: ops::SeparationReason::Rejected,
                    person_id: ana.id.clone(),
                    message: String::new(),
                }],
            )
        })
        .unwrap();
        assert_eq!(refresh_jobs(&lib), expected);

        // A rejection that separates nobody queues nothing.
        let mut auto = grouped(GroupOrigin::User);
        auto.speakers[0].assignment = Assignment::Auto;
        auto.speakers[0].person_id = Some(bia.id.clone());
        let (dir, lib) = library_with(&auto);
        lib.write(|tx| tx.save_person(&bia)).unwrap();
        let queued = reject_proposal(
            &lib,
            &auto.id,
            sid(1),
            &bia.id,
            MODEL,
            None,
            &SpeakerFence::of(&auto),
            &cli(&dir, &lib),
        )
        .unwrap();
        assert!(!queued);
        assert!(refresh_jobs(&lib).is_empty());
    }

    /// The receipt names everyone it mentions, also the other person whom the captions
    /// identified in a separated voice.
    #[test]
    fn a_naming_receipt_names_the_person_of_a_separated_voice() {
        use broscribe_core::schema::VoiceprintKind;
        let ana = Person::new(PersonId::random(), "Synthetic Ana");
        let bia = Person::new(PersonId::random(), "Synthetic Bia");
        // S3, merged into S1, was named Ana by the captions.
        let mut m = grouped(GroupOrigin::User);
        let s3 = m.speaker_mut(sid(3)).unwrap();
        s3.assignment = Assignment::Auto;
        s3.person_id = Some(ana.id.clone());
        let (_dir, lib) = library_with(&m);
        lib.write(|tx| {
            tx.save_person(&ana)?;
            tx.save_person(&bia)
        })
        .unwrap();
        fixtures::confirmed_in(&lib, &ana.id, &m.id);
        lib.write(|tx| {
            let mut prints = tx.library().load_voiceprints(&ana.id)?;
            let source = &mut prints.embeddings[0].source;
            source.kind = VoiceprintKind::Captions;
            source.set_speaker(&m, sid(3));
            tx.save_voiceprints(&prints)
        })
        .unwrap();

        let fence = SpeakerFence::of(&m);
        let naming =
            name_speaker_and_queue(&lib, &m.id, sid(1), bia.id.as_str(), MODEL, &fence).unwrap();
        assert_eq!(naming.person_name, PersonLabel::Name(bia.name));
        assert_eq!(
            naming.separated,
            [(
                sid(3),
                ops::SeparationReason::Captions,
                PersonLabel::Name(ana.name)
            )]
        );
    }

    #[test]
    fn merged_speakers_show_as_one_row_and_one_voice() {
        let people = PeopleLookup::default();
        let m = grouped(GroupOrigin::Auto { score: 0.93 });
        let lines = shown_lines(&m, &people);
        let shown: Vec<String> = lines.iter().map(|l| l.display(NameStyle::Plain)).collect();
        assert_eq!(
            shown,
            [
                "[00:00:00] Voice 1: hello there",
                "[00:00:06] Voice 2: hi",
                "[00:00:12] Voice 1: bye and more",
            ]
        );
        assert_eq!(lines[2].speaker, Some(sid(1)));
        assert_eq!(lines[2].segment_ids, [4, 5]);

        let rows = speaker_rows(&m, &people);
        assert_eq!(rows.len(), 2, "the member has no row of its own");
        assert_eq!(rows[0].label_in(Locale::EnUs), "Voice 1");
        assert_eq!(
            rows[0].merged.as_ref().unwrap().origin,
            GroupOrigin::Auto { score: 0.93 }
        );
        assert_eq!(rows[0].talk_s, 25.0);
        assert_eq!(rows[0].merged.as_ref().unwrap().group_id, "G1");
        assert_eq!(rows[1].label_in(Locale::EnUs), "Voice 2");
        let user = speaker_rows(&grouped(GroupOrigin::User), &people);
        assert_eq!(user[0].merged.as_ref().unwrap().origin, GroupOrigin::User);

        let none = BTreeMap::new();
        assert_eq!(merge_targets(&m, sid(2), MODEL, &none), [sid(1)]);
        assert_eq!(merge_targets(&m, sid(1), MODEL, &none), [sid(2)]);
        // A member moves with its group.
        assert_eq!(merge_targets(&m, sid(3), MODEL, &none), [sid(2)]);

        // Two people proven different are never offered; a member's frozen
        // name is not a participant.
        let ana = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "Ana");
        let bia = Person::new(PersonId::parse("p-b2b2b2").unwrap(), "Bia");
        let cai = Person::new(PersonId::parse("p-c3c3c3").unwrap(), "Cai");
        let people = PeopleLookup::new([ana.clone(), bia.clone(), cai.clone()]);
        let mut m = m;
        for (n, p) in [(1, &ana), (2, &bia)] {
            let s = m.speaker_mut(sid(n)).unwrap();
            s.assignment = Assignment::Confirmed;
            s.person_id = Some(p.id.clone());
        }
        let s3 = m.speaker_mut(sid(3)).unwrap();
        s3.assignment = Assignment::Auto;
        s3.person_id = Some(cai.id.clone());
        assert!(merge_targets(&m, sid(2), MODEL, &none).is_empty());
        assert_eq!(
            participant_chips(&m, &people)
                .into_iter()
                .map(|chip| chip.name)
                .collect::<Vec<_>>(),
            ["Ana", "Bia"]
        );
        assert_eq!(speaker_rows(&m, &people)[0].label_in(Locale::EnUs), "Ana");
    }

    #[test]
    fn conflict_card_names_tell_apart_people_who_share_a_name() {
        let mut first = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "Ana");
        first.emails = vec!["ana@one.test".into()];
        let mut second = Person::new(PersonId::parse("p-b2b2b2").unwrap(), "Ana");
        second.needs_review = true;
        let conflict: ops::IdentityConflict = serde_json::from_value(json!({
            "candidate": first.id,
            "lines": [{ "segment_id": 1, "person_id": second.id, "start": 1.0, "end": 2.0 }],
            "rejected": false,
        }))
        .unwrap();
        let people = PeopleLookup::new([first.clone(), second.clone()]);
        let names = identity_conflict_names(Locale::EnUs, &conflict, &people);
        assert_eq!(names[&first.id], "Ana (ana@one.test)");
        assert_eq!(names[&second.id], "Ana (from captions)");
        let names = identity_conflict_names(Locale::FrFr, &conflict, &people);
        assert_eq!(names[&first.id], "Ana (ana@one.test)");
        assert_eq!(
            names[&second.id],
            i18n::fmt_in(
                Locale::FrFr,
                Key::ReviewConflictCaptionName,
                &[("name", "Ana")]
            )
        );

        // The two labels only collide in French, after the core computed its hints.
        first.name.clear();
        first.is_self = true;
        second.name = "Moi".into();
        let people = PeopleLookup::new([first.clone(), second.clone()]);
        let names = identity_conflict_names(Locale::FrFr, &conflict, &people);
        assert_eq!(names[&first.id], "Moi (profil a1a1a1)");
        assert_eq!(names[&second.id], "Moi (profil b2b2b2)");
        let names = identity_conflict_names(Locale::PtBr, &conflict, &people);
        assert_eq!(names[&first.id], "Eu");
        assert_eq!(names[&second.id], "Moi");
    }

    #[test]
    fn grouping_changes_report_the_saved_result() {
        let swapped = GroupingResult::Merged {
            kept: sid(9),
            members: vec![sid(2)],
            swapped: true,
        };
        assert_eq!(
            swapped.text_in(Locale::EnUs),
            "Merged Voice 2 into Voice 9. Voice 9 is kept: it is the confirmed speaker, \
             or the one who talks most."
        );
        let removed = GroupingResult::Unmerged(vec![sid(2), sid(9)]);
        assert_eq!(
            removed.text_in(Locale::EnUs),
            "Voice 2, Voice 9 show separately again; they won't be merged automatically \
             again."
        );
        assert_eq!(
            GroupingResult::Distinct([sid(2), sid(9)]).text_in(Locale::EnUs),
            "Voice 2 and Voice 9 won't be merged automatically or suggested as one speaker \
             again."
        );
        for (code, reason, expected) in [
            (
                "speakers_regrouped",
                "the speakers of m were regrouped",
                "The speakers were regrouped; review again.",
            ),
            (
                "invalid_input",
                "S2 and S9 are on different tracks.",
                "Couldn't change the speakers. S2 and S9 are on different tracks.",
            ),
        ] {
            let error = if code == "invalid_input" {
                Error::InvalidInput(reason.into())
            } else {
                Error::Service {
                    code,
                    message: reason.into(),
                }
            };
            let notice = Notice::identity_failure(Key::MeetingFailureGroup, &error);
            assert_eq!(notice.text_in(Locale::EnUs, None, None, None), expected);
        }
    }

    pub(super) fn speakers_tab(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext) {
        window
            .update(cx, |view, window, cx| {
                view.set_tab(MeetingTab::Speakers, cx);
                view.reload(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        draw(window, cx);
    }

    fn change(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext, c: GroupingChange) {
        window
            .update(cx, |view, window, cx| view.change_grouping(c, window, cx))
            .unwrap();
        cx.run_until_parked();
    }

    fn notice(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext) -> Notice {
        window
            .update(cx, |view, _, _| view.last_notice().cloned().unwrap())
            .unwrap()
    }

    #[gpui::test]
    fn speakers_tab_can_undo_and_redo_a_group(cx: &mut TestAppContext) {
        let (window, app, lib, s, _dir) = open_edited(cx, |m, _| {
            fixtures::set_voice(m, 1, &fixtures::voice(1.0));
            fixtures::set_voice(m, 3, &fixtures::voice(0.86));
        });
        app.update(cx, |st, cx| {
            let mut config = st.config().clone();
            config.identity.insert(
                fixtures::voice_model(),
                Thresholds {
                    merge: Some(0.5),
                    auto_merge: Some(0.95),
                    ..Default::default()
                },
            );
            st.set_config(config, cx);
        });
        speakers_tab(&window, cx);
        window
            .update(cx, |view, _, _| {
                let grouping = &view.data().unwrap().grouping;
                assert_eq!(grouping.duplicates.len(), 1);
                let d = &grouping.duplicates[0];
                assert_eq!((d.a, d.b), (sid(1), sid(3)));
                assert_eq!(
                    d.text_in(Locale::EnUs, "Voice 3", "Voice 1"),
                    "Voice 3 may be the same person as Voice 1 · voice 0.86"
                );
                assert_eq!(grouping.merge_targets[&sid(2)], [sid(1), sid(3)]);
            })
            .unwrap();
        let original = lib.load_meeting(&s.meeting).unwrap();
        let fence = SpeakerFence::of(&original);
        change(
            &window,
            cx,
            GroupingChange::Merge {
                kept: sid(1),
                members: vec![sid(3)],
            },
        );
        assert_eq!(
            notice(&window, cx),
            Notice::Grouped(GroupingResult::Merged {
                kept: sid(1),
                members: vec![sid(3)],
                swapped: false
            })
        );
        let grouped = lib.load_meeting(&s.meeting).unwrap();
        assert_ne!(SpeakerFence::of(&grouped), fence);
        assert_eq!(grouped.speaker_groups[0].members, [sid(3)]);

        for (redo, expected) in [(false, &original), (true, &grouped)] {
            window
                .update(cx, |view, window, cx| view.replay_edit(redo, window, cx))
                .unwrap();
            cx.run_until_parked();
            let current = lib.load_meeting(&s.meeting).unwrap();
            assert_eq!(current.speaker_groups, expected.speaker_groups);
            assert_eq!(current.not_same, expected.not_same);
            assert_eq!(current.segments, original.segments);
        }
    }

    #[gpui::test]
    fn a_stale_line_naming_after_regrouping_changes_nothing(cx: &mut TestAppContext) {
        let (window, _app, lib, s, dir) = open_edited(cx, |m, _| {
            m.speaker_groups
                .push(broscribe_core::schema::SpeakerGroup::new(
                    sid(1),
                    [sid(3)],
                    GroupOrigin::User,
                ));
        });
        window
            .update(cx, |view, _, _| {
                let lines = &view.data().unwrap().lines;
                assert_eq!(lines[2].label, "Voice 1", "S3's line shows its group");
                assert_eq!(lines[2].speaker, Some(sid(1)));
            })
            .unwrap();
        let people_before = lib.list_people().unwrap();
        let picker = start_line(&window, cx, 2);
        // Unmerged elsewhere; the view has not reloaded.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.speaker_groups.clear();
            tx.save_meeting(&m)
        })
        .unwrap();
        click(&window, cx, &picker, "ana@example", &s.ana);
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
        assert_eq!(named(&lib, &s, 3), (Assignment::None, None));
        assert_eq!(
            lib.list_people().unwrap(),
            people_before,
            "no person changed"
        );
        assert!(
            lib.load_voiceprints(&s.ana).unwrap().embeddings.is_empty(),
            "no sample learned"
        );
        assert_eq!(confirm_jobs(&lib), 0);
        assert!(calls(dir.path()).is_empty());
        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.line_error(cx),
                    Some((
                        vec![3],
                        "The speakers were regrouped; review again.".to_owned()
                    ))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_stale_this_line_choice_carries_the_fence_it_was_read_with(cx: &mut TestAppContext) {
        let (window, _app, lib, s, dir) = open_edited(cx, |m, _| {
            m.speaker_groups
                .push(broscribe_core::schema::SpeakerGroup::new(
                    sid(1),
                    [sid(3)],
                    GroupOrigin::User,
                ));
        });
        let seen = lib.load_meeting(&s.meeting).unwrap();
        let picker = start_line(&window, cx, 2);
        this_line(&window, cx);
        // Unmerged elsewhere; the view has not reloaded.
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.speaker_groups.clear();
            tx.save_meeting(&m)
        })
        .unwrap();
        reply(
            dir.path(),
            json!({ "error": { "code": "speakers_regrouped", "message": "the speakers were regrouped; review again" } }),
        );
        click(&window, cx, &picker, "ana@example", &s.ana);
        // The CLI got the view's (old) speakers; it refuses them under the
        // lock (tested in the CLI), so nothing is written.
        let (_, stdin) = calls(dir.path()).pop().unwrap();
        assert_eq!(
            stdin["fence"],
            serde_json::to_value(SpeakerFence::of(&seen)).unwrap()
        );
        assert_ne!(
            stdin["fence"],
            serde_json::to_value(SpeakerFence::of(&lib.load_meeting(&s.meeting).unwrap())).unwrap()
        );
        assert!(
            lib.load_meeting(&s.meeting)
                .unwrap()
                .utterance_people
                .is_empty()
        );
        window
            .update(cx, |view, _, cx| {
                assert_eq!(
                    view.line_error(cx),
                    Some((
                        vec![3],
                        "The speakers were regrouped; review again.".to_owned()
                    ))
                );
                // The reload after the refusal shows the new grouping, which
                // cancels the picker opened on the old one.
                assert!(view.picker().is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn regrouping_cancels_an_open_picker(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_meeting(cx);
        let picker = start(&window, cx, 1);
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.speaker_groups
                .push(broscribe_core::schema::SpeakerGroup::new(
                    sid(1),
                    [sid(3)],
                    GroupOrigin::User,
                ));
            tx.save_meeting(&m)
        })
        .unwrap();
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| assert!(view.picker().is_none()))
            .unwrap();
        picker.update(cx, |p, cx| p.pick(0, cx));
        cx.run_until_parked();
        assert_eq!(named(&lib, &s, 1), (Assignment::None, None));
    }

    /// A synthetic `broscribe` listing one usable provider and no models.
    pub(super) fn listing_cli() -> impl crate::test_support::FakeCliFn {
        |req, _| {
            let words = req.words();
            match (
                words.first().map(AsRef::as_ref),
                words.get(1).map(AsRef::as_ref),
            ) {
                (Some("providers"), Some("list")) => Ok(json!({
                    "providers": [{
                        "id": "agent-a",
                        "name": "Synthetic Agent",
                        "purpose": "llm",
                        "runtime": "agent-cli",
                        "enabled": true,
                        "consented": true,
                        "provider_confirmation": "synthetic-agent-grant",
                    }]
                })),
                (Some("providers"), Some("models")) => Ok(json!({
                    "provider": "agent-a",
                    "source": "none",
                    "models": [],
                })),
                _ => Ok(json!({})),
            }
        }
    }

    /// The seeded meeting with ~60 decisions and a ~200-line `meeting-notes`
    /// result, open in a 900×500 window.
    fn long_content_window(
        cx: &mut TestAppContext,
        dir: &Path,
    ) -> (Entity<MeetingView>, gpui::AnyWindowHandle) {
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir, listing_cli());
        let mut m = lib.load_meeting(&s.meeting).unwrap();
        let decisions: Vec<serde_json::Value> = (0..60)
            .map(|i| json!({"id": format!("d{i}"), "text": format!("Synthetic decision {i}"), "at_s": i as f64}))
            .collect();
        m.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                "summary": "Synthetic summary.", "decisions": decisions
            }))
            .unwrap(),
        );
        let markdown: String = (0..200)
            .map(|i| format!("- Synthetic note line {i}\n"))
            .collect();
        m.template_results = vec![
            serde_json::from_value(json!({
                "template_id": "meeting-notes", "template_name": "Meeting notes",
                "instructions_sha256": "00", "provider": "agent-a",
                "created_at": "2026-11-15T00:00:00Z", "markdown": markdown
            }))
            .unwrap(),
        ];
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        app.update(cx, |st, cx| st.open_meeting(s.meeting, cx));
        let (main, window) = meeting_test_shell(cx, app, gpui::size(px(900.), px(500.)));
        let view = main.read_with(cx, |m, _| m.meeting_view().unwrap().clone());
        (view, window)
    }

    pub(super) fn meeting_test_shell(
        cx: &mut TestAppContext,
        app: Entity<AppState>,
        size: gpui::Size<gpui::Pixels>,
    ) -> (Entity<crate::ui::MainWindow>, gpui::AnyWindowHandle) {
        let mut config = app.read_with(cx, |st, _| st.config().clone());
        config
            .setup
            .completed_steps
            .push(crate::views::setup::ASSISTANT_DONE.into());
        app.update(cx, |st, cx| st.set_config(config, cx));
        let deps = crate::views::setup::SetupDeps {
            mic: std::sync::Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16_000)),
            system: std::sync::Arc::new(broscribe_platform::fakes::FakeSystemInfo::default()),
        };
        let main = std::rc::Rc::new(std::cell::RefCell::new(None));
        let window = cx.open_window(size, {
            let app = app.clone();
            let main = main.clone();
            move |window, cx| {
                let view = cx.new(|cx| crate::ui::MainWindow::new(app, deps, window, cx));
                *main.borrow_mut() = Some(view.clone());
                gpui::component::Root::new(view, window, cx)
            }
        });
        cx.run_until_parked();
        let main: Entity<crate::ui::MainWindow> = main.borrow().clone().unwrap();
        (main, window.into())
    }

    fn draw_settled(window: gpui::AnyWindowHandle, cx: &mut TestAppContext) {
        cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.run_until_parked();
    }

    pub(super) fn press_key(visual: &mut gpui::VisualTestContext, key: &'static str) {
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
    }

    #[gpui::test]
    fn a_library_match_selects_and_scrolls_to_its_segment(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, fixture) = fixtures::state_with_fake_cli(cx, dir.path(), listing_cli());
        let mut meeting = lib.load_meeting(&fixture.meeting).unwrap();
        meeting.segments = (0..60)
            .map(|id| {
                Segment::new(
                    id,
                    "mic",
                    Some(sid(1 + id % 2)),
                    f64::from(id) * 10.,
                    f64::from(id) * 10. + 1.,
                    format!("Synthetic orbit line {id}"),
                )
            })
            .collect();
        meeting.duration_s = 600.;
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        app.update(cx, |state, _| {
            state.remember_meeting_place(
                meeting.id.clone(),
                crate::state::MeetingPlace {
                    tab: MeetingTab::Notes,
                    notes_draft: None,
                    playback_s: 0.,
                    transcript: Default::default(),
                    overview: Default::default(),
                },
            );
        });
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|window, cx| MeetingView::new(app, fixture.meeting, window, cx));
        window
            .update(cx, |view, window, cx| {
                view.open_library_match(52, "Synthetic **orbit** line", true, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        draw_settled(window.into(), cx);
        draw_settled(window.into(), cx);
        window
            .update(cx, |view, _, _| {
                assert_eq!(view.tab(), MeetingTab::Transcript);
                let line = view.transcript_cursor.unwrap();
                assert_eq!(line, 52);
                assert!(
                    view.data.as_ref().unwrap().lines[line]
                        .segment_ids
                        .contains(&52)
                );
                assert_eq!(view.library_match.as_ref().unwrap().1, ["orbit"]);
                assert!(view.transcript_list.logical_scroll_top().item_ix > 0);
                let row = view.transcript_list.bounds_for_item(line).unwrap();
                let viewport = view.transcript_list.viewport_bounds();
                assert!(
                    row.bottom() > viewport.top() && row.top() < viewport.bottom(),
                    "matched row is outside the viewport: {row:?} {viewport:?}"
                );
                assert!(!view.playback.playing);
            })
            .unwrap();
    }

    /// The container `handle` tracks is bounded by the 500 px window, its
    /// content is taller, and a wheel scroll over it moves it.
    fn assert_scrolls(
        window: gpui::AnyWindowHandle,
        handle: &ScrollHandle,
        cx: &mut TestAppContext,
    ) {
        draw_settled(window, cx);
        let bounds = handle.bounds();
        assert!(
            bounds.size.height > px(0.) && bounds.bottom() <= px(500.),
            "the scroll area is not bounded by the window: {bounds:?}"
        );
        assert!(
            handle.max_offset().y > px(0.),
            "the content fits: nothing to scroll ({:?})",
            handle.max_offset()
        );
        assert_eq!(handle.offset().y, px(0.));
        let mut vcx = gpui::VisualTestContext::from_window(window, cx);
        vcx.simulate_event(gpui::ScrollEvent {
            position: bounds.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-240.))),
            ..Default::default()
        });
        draw_settled(window, cx);
        assert!(
            handle.offset().y < px(0.),
            "the wheel did not scroll: {:?}",
            handle.offset()
        );
    }

    #[gpui::test]
    fn long_decisions_scroll_and_the_panel_and_export_still_work(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, window) = long_content_window(cx, dir.path());
        let handle = view.update(cx, |view, cx| {
            view.set_tab(MeetingTab::Overview, cx);
            view.enrichment_scroll().clone()
        });
        cx.run_until_parked();
        assert_scrolls(window, &handle, cx);

        // The Generate panel at the top of the scroll area still lists and
        // takes a provider; the Export… form opens under the header.
        let panel = cx
            .update_window(window, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.present_export(window, cx);
                    view.generate_panel().clone()
                })
            })
            .unwrap();
        panel.update(cx, |p, cx| p.choose_provider("agent-a".into(), cx));
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert!(p.providers().is_some_and(|r| r.is_ok()));
            assert!(p.can_generate());
        });
        draw_settled(window, cx);
        view.read_with(cx, |view, cx| {
            let form = view.export_form().unwrap().read(cx);
            assert!(form.chosen().len() >= 3, "{:?}", form.chosen());
        });
        // With the form open in this short window the tab keeps a usable,
        // window-bounded scroll area; the form gives way and scrolls.
        let bounds = handle.bounds();
        assert!(
            bounds.bottom() <= px(500.) && bounds.size.height >= px(120.),
            "{bounds:?}"
        );
        assert!(handle.max_offset().y > px(0.));
    }

    #[gpui::test]
    fn a_long_template_result_scrolls(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, window) = long_content_window(cx, dir.path());
        let tab = view.update(cx, |view, cx| {
            view.set_tab(MeetingTab::Templates, cx);
            view.templates_tab().clone()
        });
        cx.run_until_parked();
        draw_settled(window, cx);
        let handle = view.read_with(cx, |view, _| view.enrichment_scroll().clone());
        assert_eq!(
            tab.read_with(cx, |tab, _| tab.scroll_handle().max_offset().y),
            px(0.)
        );
        assert_scrolls(window, &handle, cx);
        // The template's panel inside the scroll area still works.
        let panel = tab.read_with(cx, |t, _| t.panel("meeting-notes").unwrap().clone());
        panel.update(cx, |p, cx| p.ensure_loaded(cx));
        cx.run_until_parked();
        panel.read_with(cx, |p, _| assert!(p.can_generate()));
    }

    fn log(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn type_title(window: &WindowHandle<MeetingView>, cx: &mut TestAppContext, text: &'static str) {
        window
            .update(cx, |view, window, cx| {
                if view.rename.is_none() {
                    view.start_rename(window, cx);
                }
                let input = view.rename.as_ref().unwrap().0.clone();
                input.update(cx, |i, cx| i.set_value(text, window, cx));
            })
            .unwrap();
    }

    #[gpui::test]
    fn unnamed_meeting_follows_the_locale_without_populating_a_rename_draft(
        cx: &mut TestAppContext,
    ) {
        let (window, _, _, _, _dir) = open_edited(cx, |meeting, _| meeting.title = None);
        window
            .update(cx, |view, window, cx| view.start_rename(window, cx))
            .unwrap();
        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.window_title(cx), "Réunion sans titre");
                assert!(view.rename.as_ref().unwrap().0.read(cx).value().is_empty());
                assert!(view.rename_draft(cx).is_none());
            })
            .unwrap();
        type_title(&window, cx, "Aurora");
        cx.update(|cx| i18n::apply_locale(Locale::PtBr, cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                assert_eq!(view.rename_draft(cx).as_deref(), Some("Aurora"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_imported_meetings_date_changes_in_place_and_undo_restores_it(cx: &mut TestAppContext) {
        let (window, _app, lib, s, _dir) = open_edited(cx, |meeting, _| {
            meeting.source = broscribe_core::schema::Source::Import;
        });
        let start = || {
            let meeting = lib.load_meeting(&s.meeting).unwrap();
            (meeting.started_at, ops::MeetingStart::from(&meeting))
        };
        let before = start();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 4).unwrap();
        let chosen = day.and_hms_opt(9, 30, 0).unwrap();
        let later = day.and_hms_opt(11, 0, 0).unwrap();
        window
            .update(cx, |view, window, cx| {
                view.open_date(window, cx);
                let field = view.date_edit.as_ref().unwrap().0.clone();
                field.update(cx, |field, cx| {
                    field.set_date_time(Some(chosen), window, cx);
                });
                view.submit_date(window, cx);
                // Picked while the first date is being saved.
                field.update(cx, |field, cx| {
                    field.set_date_time(Some(later), window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        let local = |at: chrono::DateTime<chrono::FixedOffset>| {
            at.with_timezone(&chrono::Local).naive_local()
        };
        assert_eq!(local(start().0), chosen);
        window
            .update(cx, |view, window, cx| {
                assert_eq!(view.date_value(cx), Some(later), "the form keeps it");
                view.submit_date(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(local(start().0), later);
        for earlier in [Some(chosen), None] {
            window
                .update(cx, |view, window, cx| {
                    assert!(view.date_edit.is_none());
                    view.replay_edit(false, window, cx);
                })
                .unwrap();
            cx.run_until_parked();
            if let Some(earlier) = earlier {
                assert_eq!(local(start().0), earlier);
            }
        }
        assert_eq!(start(), before);
    }

    #[gpui::test]
    fn escape_closes_the_calendar_then_the_date_form_and_returns_to_more(cx: &mut TestAppContext) {
        let (_, app, _, _, _dir) = open_edited(cx, |meeting, _| {
            meeting.source = broscribe_core::schema::Source::Import;
        });
        let (shell, window) = meeting_test_shell(cx, app, gpui::size(px(1400.), px(900.)));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        visual.update(|window, cx| {
            let keys = crate::ui::keymap::key_bindings(cx);
            cx.bind_keys(keys);
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 4).unwrap();
        let picked = day.and_hms_opt(9, 30, 0);
        view.update_in(&mut visual, |view, window, cx| {
            view.open_date(window, cx);
            let field = view.date_edit.as_ref().unwrap().0.clone();
            field.update(cx, |field, cx| field.set_date_time(picked, window, cx));
        });
        let press = |visual: &mut gpui::VisualTestContext, key| {
            visual.update(crate::ui::a11y_tree::draw_and_read);
            press_key(visual, key);
            visual.run_until_parked();
            visual.update(crate::ui::a11y_tree::draw_and_read);
        };
        let calendar = |visual: &mut gpui::VisualTestContext| {
            view.read_with(visual, |view, cx| {
                let (field, _) = view.date_edit.as_ref().expect("the date form");
                field.read(cx).is_open(cx)
            })
        };
        // As it opens, inside the calendar, and back on the date button with
        // the calendar still open, where the page gets the key first.
        for place in ["", "Next month", "Date, "] {
            press(&mut visual, "enter");
            assert!(place.is_empty() || kit::tab_to(&mut visual, place));
            assert!(calendar(&mut visual), "open, with focus on {place:?}");
            press(&mut visual, "escape");
            assert!(!calendar(&mut visual), "closed from {place:?}");
            assert_eq!(view.read_with(&visual, |v, cx| v.date_value(cx)), picked);
        }
        let mut primary = visual.update(kit::painted_primary_actions);
        primary.retain(|id| id.starts_with("date-"));
        assert_eq!(primary, ["date-save"]);
        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let named = |name: &str| tree.nodes.iter().any(|node| node.name.starts_with(name));
        assert!(named("Data, ") && !named("Date, "));
        press(&mut visual, "escape");
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert!(view.date_edit.is_none());
            assert!(view.delete_focus.is_focused(window), "focus is on More");
        });
    }

    #[gpui::test]
    fn rename_sends_the_title_on_stdin_and_keeps_the_draft_when_refused(cx: &mut TestAppContext) {
        let (window, _app, lib, s, dir) = open_edited(cx, |_, _| {});
        reply(
            dir.path(),
            json!({"error": {"code": "library_busy", "message": "library busy: synthetic"}}),
        );
        type_title(&window, cx, "Synthetic private title");
        window
            .update(cx, |view, window, cx| view.submit_rename(window, cx))
            .unwrap();
        cx.run_until_parked();
        let argv = log(dir.path(), "args.log");
        let library_arg = format!("--library {} ", lib.root().display());
        let command = argv.trim().strip_prefix(&library_arg).unwrap();
        assert_eq!(
            command,
            format!("--json title {} --stdin --history", s.meeting)
        );
        assert!(!command.contains("private"), "the title never reaches argv");
        assert_eq!(
            log(dir.path(), "stdin.log").trim(),
            "Synthetic private title"
        );
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            window
                .update(cx, |view, _, cx| {
                    i18n::apply_locale(locale, cx);
                    assert!(view.rename.is_some(), "a refusal keeps the draft");
                    assert_eq!(
                        view.rename_draft(cx).as_deref(),
                        Some("Synthetic private title")
                    );
                    let notice = view.last_notice().unwrap();
                    assert_eq!(notice.kind(), StatusKind::Failed);
                    let text = view.notice_text(notice, cx);
                    assert!(text.starts_with(i18n::t_in(locale, Key::MeetingFailureRename)));
                    assert!(text.ends_with(i18n::t_in(locale, Key::MeetingFailureTitleKept)));
                    assert!(!text.contains("synthetic"));
                })
                .unwrap();
        }

        reply(
            dir.path(),
            json!({"meeting_id": s.meeting, "title": "Synthetic private title", "session_id": "s-synthetic"}),
        );
        window
            .update(cx, |view, window, cx| view.submit_rename(window, cx))
            .unwrap();
        cx.run_until_parked();
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            window
                .update(cx, |view, _, cx| {
                    i18n::apply_locale(locale, cx);
                    assert!(view.rename.is_none());
                    assert_eq!(
                        view.notice_text(view.last_notice().unwrap(), cx),
                        i18n::t_in(locale, Key::MeetingEditTitleRecording)
                    );
                })
                .unwrap();
        }
        // An unchanged or empty title is not sent.
        type_title(&window, cx, "   ");
        window
            .update(cx, |view, window, cx| view.submit_rename(window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(log(dir.path(), "args.log").lines().count(), 2);
    }

    #[gpui::test]
    fn untitled_delete_follows_the_locale_from_the_library_and_meeting(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree::draw_and_read;
        let (view, visual, _, _, _, dir) =
            open_edited_rooted(cx, |meeting, _| meeting.title = None);
        reply(
            dir.path(),
            json!({
                "state": "planned", "dry_run": true, "preview_confirmation": "synthetic-preview"
            }),
        );
        for (from_library, locale, expected) in [
            (
                true,
                Locale::PtBr,
                "Excluir “Reunião sem título” permanentemente?",
            ),
            (
                false,
                Locale::FrFr,
                "Supprimer définitivement «\u{a0}Réunion sans titre\u{a0}»\u{a0}?",
            ),
        ] {
            view.update_in(visual, |view, window, cx| {
                if from_library {
                    view.open_library_command(
                        crate::views::library::RowCommand::Delete,
                        window,
                        cx,
                    );
                } else {
                    view.present_delete(window, cx);
                }
            });
            visual.run_until_parked();
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            let tree = visual.update(draw_and_read);
            assert_eq!(tree.read(tree.find("delete-meeting-title")).1, expected);
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
    }

    #[gpui::test]
    fn delete_meeting_shows_the_plan_and_only_confirm_deletes(cx: &mut TestAppContext) {
        use crate::views::delete_meeting::DeletePhase;
        let (window, app, lib, s, dir) = open_edited(cx, |_, _| {});
        let plan = json!({
            "meeting_id": s.meeting, "dry_run": true, "owned_audio": [],
            "referenced_originals_kept": ["/synthetic/original.wav"], "moved_original": false,
            "voice_samples": 2, "people_affected": 1, "playback_caches": 0,
            "jobs_cancelled": 0, "state": "planned", "cleanup_failures": [],
            "preview_confirmation": "synthetic-preview"
        });
        reply(dir.path(), plan.clone());
        window
            .update(cx, |view, _, cx| view.open_delete(cx))
            .unwrap();
        cx.run_until_parked();
        let prompt = window
            .update(cx, |view, _, _| view.delete_prompt().cloned())
            .unwrap()
            .unwrap();
        let phase = prompt.read_with(cx, |p, _| p.phase().clone());
        let DeletePhase::Planned(consequences) = phase else {
            panic!("a plan: {phase:?}");
        };
        let consequences = consequences.words_in(crate::i18n::Locale::EnUs);
        assert_eq!(consequences.warning, None);
        assert!(
            consequences
                .goes
                .join(" ")
                .contains("Removes 2 voice samples")
        );
        assert!(
            consequences
                .stays
                .join(" ")
                .contains("The people and their other voice samples stay")
        );
        assert!(
            consequences
                .stays
                .join(" ")
                .contains("Keeps 1 original file that BroScribe only referenced")
        );
        // Cancel: nothing but the dry run ran.
        prompt.update(cx, |p, cx| p.cancel(cx));
        cx.run_until_parked();
        assert!(
            window
                .update(cx, |view, _, _| view.delete_prompt().is_none())
                .unwrap()
        );
        let root = lib.root().display().to_string();
        assert_eq!(
            log(dir.path(), "args.log").trim(),
            format!(
                "--library {root} --json delete {} --dry-run --record-refusal",
                s.meeting
            )
        );
        // Confirmed deletion also retires the unsaved draft before the
        // main window drops the meeting view.
        window
            .update(cx, |view, window, cx| {
                view.notes
                    .input
                    .update(cx, |i, cx| i.set_value("Synthetic draft", window, cx));
            })
            .unwrap();
        assert_eq!(cx.update(|cx| pending_notes(cx)), Some(s.meeting.clone()));
        window
            .update(cx, |view, _, cx| view.open_delete(cx))
            .unwrap();
        cx.run_until_parked();
        let prompt = window
            .update(cx, |view, _, _| view.delete_prompt().cloned())
            .unwrap()
            .unwrap();
        let mut deleted = plan;
        deleted["dry_run"] = json!(false);
        deleted["state"] = json!("deleted");
        reply(dir.path(), deleted);
        prompt.update(cx, |p, cx| p.confirm(cx));
        cx.run_until_parked();
        assert_eq!(
            log(dir.path(), "args.log").lines().last().unwrap(),
            format!(
                "--library {root} --json delete {} --yes --expect-preview synthetic-preview",
                s.meeting
            )
        );
        assert_eq!(
            app.read_with(cx, |st, _| st.route().clone()),
            Route::Meetings
        );
        assert!(cx.update(|cx| pending_notes(cx)).is_none());
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert!(app.read_with(cx, |st, _| st.meeting_place(&s.meeting).is_none()));
    }

    #[gpui::test]
    fn live_names_not_applied_are_reviewed_with_audio_and_an_explicit_correction(
        cx: &mut TestAppContext,
    ) {
        use crate::views::retention_fixtures::due_recording;
        use broscribe_core::live_identity::{LiveAction, LiveAttribution, LiveRange};
        let (window, app, lib, s, dir) = open_edited(cx, |m, s| {
            let seg = m.segments.iter().find(|seg| seg.id == 1).unwrap().clone();
            let mid = (seg.start + seg.end) / 2.0;
            m.live_attributions.push(LiveAttribution {
                turn_id: "synthetic-turn".into(),
                decision: 7,
                action: LiveAction::Name,
                person_id: Some(s.ana.clone()),
                range: LiveRange {
                    track: seg.track.clone(),
                    from_sample: (seg.start * 16_000.0) as u64,
                    to_sample: (mid * 16_000.0) as u64,
                    from: None,
                    to: None,
                },
                from_s: Some(seg.start),
                to_s: Some(mid),
                supported: vec![[seg.start, mid]],
                outcome: LiveOutcome::Partial,
                at: broscribe_core::schema::now(),
                user_override: false,
                forget_fence: None,
            });
            m.set_review_notes(
                ReviewSource::LivePreview,
                ["Live preview: synthetic note".to_owned()],
            );
        });
        let unrelated = MeetingId::random();
        let audio = [&s.meeting, &unrelated].map(|id| due_recording(&lib, id));
        let m = lib.load_meeting(&s.meeting).unwrap();
        app.update(cx, |state, _| {
            state.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.0,
            )))
        });
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| {
                let key = live_review_key(7);
                view.toggle_live_review_audio(7, cx);
                assert!(view.samples.is_pending(&key));
                view.toggle_live_review_audio(7, cx);
                assert!(view.samples.active().is_none());
                view.toggle_live_review_audio(7, cx);
                let original = view.data().unwrap().clone();
                let mut changed = original.clone();
                changed.live_review[0].to_s += 1.;
                view.apply_load(view.load_generation, Ok(changed), window, cx);
                assert!(view.samples.active().is_none());
                view.apply_load(view.load_generation, Ok(original), window, cx);
            })
            .unwrap();
        window
            .update(cx, |view, _, _| {
                let data = view.data().unwrap();
                let [item] = data.live_review.as_slice() else {
                    panic!("one decision to review: {:?}", data.live_review);
                };
                let seg = m.segments.iter().find(|seg| seg.id == 1).unwrap();
                assert_eq!(item.lines, [ops::segment_fingerprint(seg)]);
                let name = data.people.display_name(&s.ana);
                let (text, aria) = live_review_text_in(item, name, Locale::EnUs);
                assert!(aria.contains("covers only part"), "{aria}");
                assert!(text.contains(name.unwrap()), "{text}");
                // The structured list replaces the decision's plain note.
                assert!(banner_notes(&data.meeting, &data.live_review).is_empty());
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        window
            .update(cx, |view, _, cx| view.set_tab(MeetingTab::Overview, cx))
            .unwrap();
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("live-review")),
            ("List", "Line names to check")
        );
        assert_eq!(
            tree.read(tree.find("live-review-show-0")),
            ("Button", "Show lines")
        );
        window
            .update(cx, |view, window, cx| {
                view.show_live_review(7, window, cx);
                assert_eq!(view.tab, MeetingTab::Transcript);
                assert_eq!(view.reviewed_line, Some(1));
                assert!(view.detail_focus().is_focused(window));
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let marker = tree.find("line-live-name-7");
        assert_eq!(tree.read(marker).0, "Note");
        assert!(
            tree.read(marker)
                .1
                .contains("while recording · not applied")
        );
        assert_eq!(
            tree.read(tree.find("line-leave-live-name-7")).1,
            "Leave as transcribed"
        );
        // A clipped caption hides the crucial “not applied” after the name.
        crate::ui::kit::resize(&mut visual, 880., 720.);
        crate::ui::kit::use_text_size(&mut visual, broscribe_core::config::ReadingSize::Largest);
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            window
                .update(cx, |view, window, cx| view.show_live_review(7, window, cx))
                .unwrap();
            visual.run_until_parked();
            let caption = visual.debug_bounds("line-live-name-7").unwrap();
            visual.update(|window, _| {
                assert!(
                    caption.right() <= window.viewport_size().width,
                    "the unapplied name must fit at 880 px ({locale:?})"
                );
            });
        }
        // Naming the lines as said is an explicit line correction.
        reply(dir.path(), json!({ "person_id": s.ana }));
        window
            .update(cx, |view, window, cx| view.apply_live_review(7, window, cx))
            .unwrap();
        cx.run_until_parked();
        let (args, mut input) = attribute_call(&lib, &m, Some(s.ana.as_str()), &[1]);
        input.as_object_mut().unwrap().remove("history");
        assert_eq!(calls(dir.path()), [(args, input)]);
        window
            .update(cx, |view, _, cx| {
                let notice = view.last_notice().unwrap();
                assert_eq!(notice.kind(), StatusKind::Done);
                assert!(view.notice_text(notice, cx).contains("now name"));
            })
            .unwrap();
        // The synthetic CLI wrote nothing, so the decision still waits.
        // Leaving the lines as transcribed settles it without any line
        // change (in-process, fenced by the item as shown).
        window
            .update(cx, |view, window, cx| {
                assert_eq!(view.data().unwrap().live_review.len(), 1);
                view.toggle_live_review_audio(7, cx);
                assert!(view.samples.is_pending(&live_review_key(7)));
                view.leave_live_review(7, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(view.data().unwrap().live_review.is_empty(), "settled");
                assert!(view.samples.active().is_none());
                assert_eq!(
                    view.last_notice(),
                    Some(&Notice::Done(Key::MeetingLiveLeft))
                );
            })
            .unwrap();
        let after = lib.load_meeting(&s.meeting).unwrap();
        assert!(after.live_attributions.iter().all(|a| a.user_override));
        assert_eq!(
            after.utterance_people, m.utterance_people,
            "no line changed"
        );
        assert_eq!(calls(dir.path()).len(), 1);
        assert!(audio.iter().all(|path| path.is_file()));
    }

    fn identity_conflict_meeting(meeting: &mut Meeting, fixture: &Synthetic) {
        let lines: Vec<_> = [(4, 25., 28.), (5, 35., 38.)]
            .into_iter()
            .map(|(id, start, end)| {
                let mut segment = meeting.segments[0].clone();
                segment.id = id;
                segment.start = start;
                segment.end = end;
                meeting.segments.push(segment);
                json!({ "segment_id": id, "person_id": fixture.ana, "start": start, "end": end })
            })
            .collect();
        let conflict: ops::IdentityConflict = serde_json::from_value(json!({
            "candidate": fixture.jose,
            "lines": lines,
            "rejected": false,
        }))
        .unwrap();
        for speaker in &mut meeting.speakers {
            speaker.identity_conflict = Some(conflict.clone());
        }
        meeting.speakers[1].review_dismissed_at = Some(broscribe_core::schema::now());
        meeting
            .speaker_groups
            .push(broscribe_core::schema::SpeakerGroup::new(
                sid(1),
                [sid(3)],
                GroupOrigin::User,
            ));
        meeting.set_review_notes(
            ReviewSource::SpeakerIdentity,
            ["Replaced identity note".into()],
        );
        meeting.set_review_notes(ReviewSource::Enrichment, ["Another review note".into()]);
    }

    #[gpui::test]
    fn voice_review_card_shows_actions_for_only_the_open_conflict(cx: &mut TestAppContext) {
        use crate::views::retention_fixtures::due_recording;

        let (view, visual, app, lib, fixture, _dir) = open_edited_rooted(cx, |meeting, fixture| {
            identity_conflict_meeting(meeting, fixture);
            let lines = &mut meeting.speakers[0]
                .identity_conflict
                .as_mut()
                .unwrap()
                .lines;
            let mut invalid = lines[1].clone();
            invalid.start = 29.;
            invalid.end = invalid.start;
            lines[0].person_id = fixture.jose.clone();
            lines.insert(1, invalid);
        });
        due_recording(&lib, &fixture.meeting);
        app.update(visual, |state, _| {
            state.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )))
        });
        view.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Speakers, cx);
            view.reload(window, cx);
        });
        visual.run_until_parked();
        view.update(visual, |view, cx| {
            let data = view.data.as_mut().unwrap();
            let row = data.speakers.iter().find(|row| row.id == sid(1)).unwrap();
            assert_eq!(
                view.sample_cursor
                    .step(&sample_key(row.id), &row.samples, true),
                Some(1)
            );
            for person in [&fixture.ana, &fixture.jose] {
                data.reference_voices.insert(
                    person.clone(),
                    Clip {
                        source: ClipSource::Meeting {
                            meeting_id: fixture.meeting.clone(),
                            sha256: None,
                        },
                        start_s: 5.,
                        end_s: 8.,
                    },
                );
            }
            cx.notify();
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("voice-review")),
            ("List", "Voices to check")
        );
        let card = tree.find("voice-review-card-1");
        assert_eq!(tree.read(card), ("ListItem", "Voice 1"));
        let sample = tree.find("voice-review-sample-line-1");
        assert!(tree.subtree(card).contains(&sample));
        let (role, caption) = tree.read(sample);
        assert_eq!(role, "Status");
        assert!(caption.starts_with("Sample 2 of "), "{caption}");
        for id in ["voice-review-card-2", "voice-review-card-3"] {
            assert!(tree.all(id).is_empty(), "{id}");
        }
        let button_names: Vec<_> = tree
            .subtree(card)
            .into_iter()
            .filter_map(|ix| {
                let (role, name) = tree.read(ix);
                (role == "Button").then_some(name)
            })
            .collect();
        let expected = [
            "Play sample: listen to Voice 1 from this meeting",
            "Previous sample · Voice 1",
            "Next sample · Voice 1",
            "Play the line at 00:00:35: Voice 1 from this meeting",
            &format!(
                "Show in transcript: Voice 1 at {}",
                spoken_position_in(Locale::EnUs, 35.)
            ),
            "Play José Pereira's voice, a saved sample of their known voice",
            "Play Ana Silva's voice, a saved sample of their known voice",
            "Name as José Pereira: name Voice 1 as José Pereira",
            "Name as Ana Silva: name Voice 1 as Ana Silva",
            "Someone else…: name Voice 1 as someone else",
            "Can't tell: dismiss Voice 1 from review without naming it",
        ];
        assert_eq!(button_names.len(), expected.len(), "{button_names:?}");
        for name in expected {
            assert!(button_names.contains(&name), "{name}: {button_names:?}");
        }
        assert!(tree.all("overview-review-note-0").is_empty());
        assert_eq!(
            tree.read(tree.find("overview-review-note-1")),
            ("Note", "Another review note")
        );
        assert!(tree.all("speaker-conflict-reference-0").iter().any(|&ix| {
            tree.read(ix)
                == (
                    "Button",
                    "Play José Pereira's voice, a saved sample of their known voice",
                )
        }));
        // The rail stays when the page narrows because the focus is in it.
        click_meeting_control(visual, "meeting-show-who-spoke");
        crate::ui::kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        for name in expected {
            assert!(
                crate::ui::kit::tab_to(visual, name),
                "Tab reaches {name} at 200%"
            );
        }
        assert!(kit::tab_to(visual, "Play the line at 00:00:35"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, visual),
            PlayerState::Playing { position_s: 35. }
        );
        assert!(kit::tab_to(visual, "Show in transcript: Voice 1 at"));
        press_key(visual, "enter");
        view.read_with(visual, |view, _| {
            assert_eq!(view.tab(), MeetingTab::Transcript);
            assert_eq!(view.reviewed_line, Some(5));
        });
    }

    #[gpui::test]
    fn voice_review_undo_restores_a_group_with_a_previously_dismissed_member(
        cx: &mut TestAppContext,
    ) {
        let earlier = broscribe_core::schema::now() - chrono::Duration::minutes(1);
        let (view, visual, _, lib, fixture, _dir) = open_edited_rooted(cx, |meeting, fixture| {
            identity_conflict_meeting(meeting, fixture);
            meeting.speaker_mut(sid(3)).unwrap().review_dismissed_at = Some(earlier);
        });
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        let card = "voice-review-card-1";
        let draw = crate::ui::a11y_tree::draw_and_read;
        assert!(!visual.update(draw).all(card).is_empty());

        assert!(kit::tab_to(
            visual,
            "Can't tell: dismiss Voice 1 from review"
        ));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert!(visual.update(draw).all(card).is_empty());

        assert!(kit::tab_to(
            visual,
            "Undo: return Voice 1 to the review queue"
        ));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert!(!visual.update(draw).all(card).is_empty());
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(meeting.speaker(sid(1)).unwrap().review_dismissed_at, None);
        assert_eq!(
            meeting.speaker(sid(3)).unwrap().review_dismissed_at,
            Some(earlier)
        );
        assert!(
            meeting
                .review_notes
                .iter()
                .all(|note| !note.text.starts_with("Review Voice 1"))
        );
        let people = broscribe_core::render::PeopleLookup::new(lib.list_people().unwrap());
        assert!(
            broscribe_core::ops::visible_review_notes(&meeting, &people).any(|(pos, note)| {
                pos.is_none()
                    && note.source == ReviewSource::SpeakerIdentity
                    && note.text.starts_with("Review Voice 1")
            })
        );
    }

    #[gpui::test]
    fn reference_voice_and_card_status_appear_only_at_the_acted_control(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree::draw_and_read, kit::tab_to};
        use broscribe_platform::fakes::FakeAudioPlayer;

        let (view, visual, app, lib, fixture, _dir) =
            open_edited_rooted(cx, identity_conflict_meeting);
        app.update(visual, |state, _| {
            state.set_player(Box::new(FakeAudioPlayer::new(60.0)))
        });
        fixtures::enroll_replayable(&lib, &fixture.jose, &fixtures::voice(1.0));
        view.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Speakers, cx);
            view.reload(window, cx);
        });
        visual.run_until_parked();

        view.update(visual, |view, cx| {
            view.toggle_reference_voice(&fixture.jose, cx);
            let key = reference_voice_key(&fixture.jose);
            assert!(view.samples.is_pending(&key));
            view.toggle_reference_voice(&fixture.jose, cx);
            assert!(
                view.samples.active().is_none(),
                "a second click cancels the load"
            );
        });
        let source = &lib.load_voiceprints(&fixture.jose).unwrap().embeddings[0].source;
        let wav = lib
            .person_dir(&fixture.jose)
            .join(ops::ENROLLMENT_DIR)
            .join(format!("{}.wav", source.sha256.as_ref().unwrap()));
        std::fs::remove_file(wav).unwrap();

        // Triggering from the card reports the alert only on the card.
        assert!(tab_to(visual, "Play José Pereira's voice"));
        press_key(visual, "enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("voice-review-reference-status-1")),
            ("Alert", "The voice reading was deleted.")
        );
        assert!(tree.all("speaker-reference-status-1").is_empty());

        // Triggering from Who spoke reports the alert only on the Who spoke row.
        view.update(visual, |view, cx| {
            view.toggle_reference_voice_at(
                &fixture.jose,
                ReferenceVoiceOrigin::Speaker(sid(1)),
                cx,
            );
        });
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("speaker-reference-status-1")),
            ("Alert", "The voice reading was deleted.")
        );
        assert!(tree.all("voice-review-reference-status-1").is_empty());

        // A busy refusal on a voice card stays on the card, not on Who spoke.
        view.update(visual, |view, cx| {
            view.busy = Some((EditTarget::Title, Key::MeetingWaitTitle));
            cx.notify();
        });
        assert!(tab_to(visual, "Can't tell: dismiss Voice 1 from review"));
        press_key(visual, "enter");
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("voice-review-status-1")),
            ("Alert", "Wait until the title is saved.")
        );
        assert!(tree.all("speaker-status-1").is_empty());
        view.update(visual, |view, cx| {
            view.busy = None;
            cx.notify();
        });

        // A card decision status appears only in Needs review, never duplicated on Who spoke,
        // and stays owned by Needs review across later unrelated writes.
        press_key(visual, "enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("settled-voice-review")),
            ("Status", "Voice 1: dismissed.")
        );
        assert!(tree.all("speaker-status-1").is_empty());
        assert!(tree.all("undo-dismiss-1").is_empty());

        view.update_in(visual, |view, window, cx| {
            view.add_tags(vec!["sync".into()], window, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("settled-voice-review")),
            ("Status", "Voice 1: dismissed.")
        );
        assert!(tree.all("speaker-status-1").is_empty());
        assert!(tree.all("undo-dismiss-1").is_empty());
    }

    #[gpui::test]
    fn reference_voice_survives_unrelated_reloads_and_stops_when_its_clip_changes(
        cx: &mut TestAppContext,
    ) {
        use crate::views::retention_fixtures::due_recording;
        use broscribe_platform::fakes::FakeAudioPlayer;

        let (view, visual, app, lib, fixture, dir) =
            open_edited_rooted(cx, identity_conflict_meeting);
        due_recording(&lib, &fixture.meeting);
        fixtures::enroll_replayable(&lib, &fixture.jose, &fixtures::voice(1.0));
        app.update(visual, |state, _| {
            state.set_player(Box::new(FakeAudioPlayer::new(60.0)))
        });
        let reload = |visual: &mut gpui::VisualTestContext| {
            view.update_in(visual, |view, window, cx| view.reload(window, cx));
            visual.run_until_parked();
        };
        reload(visual);
        view.update(visual, |view, cx| {
            view.toggle_reference_voice(&fixture.jose, cx)
        });
        visual.run_until_parked();
        let playing = |visual: &mut gpui::VisualTestContext| {
            app.update(visual, |state, _| state.player_mut().unwrap().is_playing())
        };
        assert!(playing(visual));
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&fixture.meeting)?;
            meeting.recording.as_mut().unwrap().state = RecordingState::Deleted;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        reload(visual);
        view.read_with(visual, |view, _| {
            assert!(matches!(view.data().unwrap().audio, AudioSource::Deleted));
        });
        assert!(playing(visual));

        lib.write(|tx| {
            let mut prints = tx.library().load_voiceprints(&fixture.jose)?;
            prints.embeddings[0].source.end = 3.;
            tx.save_voiceprints(&prints)
        })
        .unwrap();
        reload(visual);
        let key = reference_voice_key(&fixture.jose);
        view.read_with(visual, |view, _| {
            assert_eq!(
                view.data().unwrap().reference_voices[&fixture.jose].end_s,
                3.
            );
            assert!(view.samples.active().is_none());
        });
        assert!(!playing(visual));

        // Even a pending start is cancelled when a new source replaces the clip.
        let mut data = load_meeting_data(&lib, &fixture.meeting, dir.path()).unwrap();
        data.reference_voices.get_mut(&fixture.jose).unwrap().source = ClipSource::Enrollment {
            person_id: fixture.jose.clone(),
            sha256: broscribe_core::schema::sha256_hex(b"new voice reading"),
        };
        view.update_in(visual, |view, window, cx| {
            view.toggle_reference_voice(&fixture.jose, cx);
            assert!(view.samples.is_pending(&key));
            view.apply_load(view.load_generation, Ok(data), window, cx);
            assert!(view.samples.active().is_none());
        });
        visual.run_until_parked();
        assert!(!playing(visual));
        reload(visual);
        view.update(visual, |view, cx| {
            view.toggle_reference_voice(&fixture.jose, cx)
        });
        visual.run_until_parked();
        assert!(playing(visual));

        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&fixture.meeting)?;
            for speaker in &mut meeting.speakers {
                speaker.identity_conflict = None;
                speaker.suggestion = None;
                if speaker.assignment == Assignment::Suggested {
                    speaker.assignment = Assignment::None;
                }
            }
            tx.save_meeting(&meeting)
        })
        .unwrap();
        reload(visual);
        view.read_with(visual, |view, _| {
            assert!(
                !view
                    .data()
                    .unwrap()
                    .reference_voices
                    .contains_key(&fixture.jose)
            );
            assert!(view.samples.active().is_none());
        });
        assert!(!playing(visual));
    }

    #[gpui::test]
    fn voice_review_keyboard_actions_work_without_audio_and_offer_undo(cx: &mut TestAppContext) {
        use crate::ui::kit::tab_to;
        let (view, visual, _, lib, fixture, _dir) =
            open_edited_rooted(cx, identity_conflict_meeting);
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        let draw = crate::ui::a11y_tree::draw_and_read;
        let tree = visual.update(draw);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.name.starts_with("Play sample: listen to Voice 1"))
        );
        // The card says why it can't play, and its heading sits outside the list.
        assert_eq!(
            tree.read(tree.find("voice-review-no-audio-1")).1,
            "No recording to play."
        );
        assert!(
            !tree
                .subtree(tree.find("voice-review"))
                .into_iter()
                .any(|ix| tree.nodes[ix].name == "Voices to check" && tree.read(ix).0 == "Heading")
        );
        assert!(tab_to(visual, "Show in transcript: Voice 1 at"));
        press_key(visual, "enter");
        visual.update(draw);
        view.update_in(visual, |view, window, _| {
            assert_eq!(view.tab(), MeetingTab::Transcript);
            assert_eq!(view.reviewed_line, Some(4));
            let line = view.focused_transcript_row(window).unwrap();
            assert!(view.data().unwrap().lines[line].segment_ids.contains(&4));
        });
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        visual.update(draw);
        assert!(tab_to(visual, "Can't tell: dismiss Voice 1"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert!(visual.update(draw).all("voice-review-card-1").is_empty());
        view.update_in(visual, |view, window, _| {
            assert!(view.review_focus.is_focused(window))
        });
        assert!(ops::review_dismissed(
            &lib.load_meeting(&fixture.meeting).unwrap(),
            sid(1)
        ));
        assert!(tab_to(visual, "Undo: return Voice 1"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert!(!visual.update(draw).all("voice-review-card-1").is_empty());
        assert!(!ops::review_dismissed(
            &lib.load_meeting(&fixture.meeting).unwrap(),
            sid(1)
        ));

        assert!(tab_to(visual, "Someone else…: name Voice 1"));
        press_key(visual, "enter");
        view.read_with(visual, |view, _| {
            assert_eq!(
                view.naming.as_ref().and_then(NamingSession::speaker),
                Some(sid(1))
            );
        });
        press_key(visual, "escape");
        visual.run_until_parked();
        assert!(tab_to(visual, "Name as Ana Silva: name Voice 1"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert!(visual.update(draw).all("voice-review-card-1").is_empty());
        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        let speaker = meeting.speaker(sid(1)).unwrap();
        assert_eq!(speaker.assignment, Assignment::Confirmed);
        assert_eq!(speaker.person_id.as_ref(), Some(&fixture.ana));
    }

    fn open_voice_review_picker_with_keyboard(visual: &mut gpui::VisualTestContext) {
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(kit::tab_to(
            visual,
            tree.read(tree.find("voice-review-other-1")).1
        ));
        press_key(visual, "enter");
        visual.update(crate::ui::a11y_tree::draw_and_read);
    }

    #[gpui::test]
    fn voice_review_picker_names_from_overview_and_returns_focus(cx: &mut TestAppContext) {
        let (view, visual, _, lib, fixture, _dir) =
            open_edited_rooted(cx, identity_conflict_meeting);
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Overview, cx));
        open_voice_review_picker_with_keyboard(visual);
        visual.simulate_input("Caption Person");
        press_key(visual, "enter");
        visual.run_until_parked();

        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(
            meeting.speaker(sid(1)).unwrap().person_id.as_ref(),
            Some(&fixture.placeholder)
        );
        visual.update(crate::ui::a11y_tree::draw_and_read);
        view.update_in(visual, |view, window, _| {
            assert!(view.picker().is_none());
            assert!(view.review_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn voice_review_picker_cannot_overwrite_an_intervening_name(cx: &mut TestAppContext) {
        let (view, visual, _, lib, fixture, _dir) =
            open_edited_rooted(cx, identity_conflict_meeting);
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        open_voice_review_picker_with_keyboard(visual);
        visual.simulate_input("Caption Person");
        ops::with_index(&lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &fixture.meeting,
                sid(1),
                fixture.ana.as_str(),
                Vec::new(),
                "fake",
            )
        })
        .unwrap();
        press_key(visual, "enter");
        visual.run_until_parked();

        let meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(
            meeting.speaker(sid(1)).unwrap().person_id.as_ref(),
            Some(&fixture.ana)
        );
        view.read_with(visual, |view, _| {
            assert!(matches!(
                view.edit_status.get(&EditTarget::Speaker(sid(1))),
                Some(notice) if notice.kind() == StatusKind::Failed
                    && notice.text_in(Locale::EnUs, None, None, None).contains("speaker or suggestion changed")
            ));
        });
    }

    #[gpui::test]
    fn voice_review_plays_the_only_line_when_it_was_renamed(cx: &mut TestAppContext) {
        let (view, visual, app, lib, fixture, _dir) = open_edited_rooted(cx, |meeting, fixture| {
            meeting.segments.truncate(1);
            meeting.segments[0].start = 5.;
            meeting.segments[0].end = 25.;
            meeting.speakers.truncate(1);
            meeting.speakers[0].person_id = Some(fixture.jose.clone());
            meeting.speakers[0].assignment = Assignment::Auto;
        });
        crate::views::retention_fixtures::due_recording(&lib, &fixture.meeting);
        ops::with_index(&lib, |tx, index| {
            let meeting = tx.load_meeting(&fixture.meeting)?;
            ops::set_utterance_people(
                tx,
                index,
                &fixture.meeting,
                &[ops::segment_fingerprint(&meeting.segments[0])],
                Some(fixture.ana.as_str()),
                "fake",
            )
        })
        .unwrap();
        app.update(visual, |app, _| {
            app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )))
        });
        view.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("overview-new-review-notes-1")),
            ("Status", "1 new review note")
        );
        assert_eq!(
            tree.read(tree.find("voice-review-play-line-1")),
            (
                "Button",
                "Play the line at 00:00:05: Voice 1 from this meeting"
            )
        );
        view.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("overview-new-review-notes-1").is_empty());
        view.read_with(visual, |view, _| assert_eq!(view.review_announcement, 1));
        let seg = view.read_with(visual, |view, _| {
            view.data().unwrap().meeting.segments[0].id
        });
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.toggle_voice_review_line(sid(1), seg, cx);
                assert!(view.samples.is_pending(&voice_review_line_key(sid(1), seg)));
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("voice-review-play-line-1")),
                (
                    "Button",
                    "Stop the line at 00:00:05: Voice 1 from this meeting"
                ),
            );
            view.update(cx, |view, cx| {
                view.toggle_voice_review_line(sid(1), seg, cx);
                assert!(view.samples.active().is_none());
            });
        });
        visual.run_until_parked();
        assert!(!matches!(
            player_state(&app, visual),
            PlayerState::Playing { .. }
        ));
        assert!(kit::tab_to(visual, "Play the line at 00:00:05"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, visual),
            PlayerState::Playing { position_s: 5. }
        );
        // An unrelated reload keeps the card, its line and its playback.
        view.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            assert!(view.samples.is_playing(&voice_review_line_key(sid(1), seg)))
        });
        visual.executor().advance_clock(Duration::from_secs(14));
        visual.run_until_parked();
        assert!(app.update(visual, |app, _| app.player_mut().unwrap().is_playing()));
        visual.executor().advance_clock(Duration::from_secs(1));
        visual.run_until_parked();
        assert!(!app.update(visual, |app, _| app.player_mut().unwrap().is_playing()));
    }

    #[gpui::test]
    fn voice_review_card_excludes_confirmed_sample_from_the_same_meeting(cx: &mut TestAppContext) {
        let (view, visual, _, lib, fixture, _dir) = open_edited_rooted(cx, |meeting, fixture| {
            meeting.segments.truncate(1);
            meeting.segments[0].start = 5.;
            meeting.segments[0].end = 25.;
            meeting.speakers.truncate(1);
            meeting.speakers[0].person_id = Some(fixture.jose.clone());
            meeting.speakers[0].assignment = Assignment::Auto;
            // Ana speaks, confirmed, only in this meeting.
            let mut ana = Speaker::new(SpeakerId::new(2).unwrap(), "t0");
            ana.person_id = Some(fixture.ana.clone());
            ana.assignment = Assignment::Confirmed;
            meeting.speakers.push(ana);
            let mut line = meeting.segments[0].clone();
            line.id = 2;
            line.speaker = Some(SpeakerId::new(2).unwrap());
            (line.start, line.end) = (30., 33.);
            meeting.segments.push(line);
        });
        crate::views::retention_fixtures::due_recording(&lib, &fixture.meeting);
        ops::with_index(&lib, |tx, index| {
            let meeting = tx.load_meeting(&fixture.meeting)?;
            let line = ops::segment_fingerprint(&meeting.segments[0]);
            ops::set_utterance_people(
                tx,
                index,
                &fixture.meeting,
                std::slice::from_ref(&line),
                Some(fixture.ana.as_str()),
                "fake",
            )
        })
        .unwrap();
        fixtures::enroll_replayable(&lib, &fixture.jose, &fixtures::voice(1.0));
        fixtures::confirmed_in(&lib, &fixture.ana, &fixture.meeting);
        assert!(ops::reference_clip(&lib, _dir.path(), &fixture.ana, &[]).is_some());

        view.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();

        view.read_with(visual, |view, _| {
            let voices = &view.data().unwrap().reference_voices;
            assert!(voices.contains_key(&fixture.jose));
            assert!(!voices.contains_key(&fixture.ana));
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.nodes.iter().any(|node| {
            node.name == "Play José Pereira's voice, a saved sample of their known voice"
        }));
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.name.contains("Play Ana Silva's voice"))
        );
        assert_eq!(
            tree.read(tree.find("voice-review-no-reference-1")),
            ("Label", "No saved voice of Ana Silva from other meetings.")
        );
        assert!(tree.all("voice-review-no-reference-0").is_empty());
    }

    #[gpui::test]
    fn voice_review_line_stops_when_dismissed_while_pending_or_playing(cx: &mut TestAppContext) {
        for pending in [true, false] {
            let (view, visual, app, lib, fixture, dir) =
                open_edited_rooted(cx, |meeting, fixture| {
                    identity_conflict_meeting(meeting, fixture);
                    meeting.speaker_groups.clear();
                    meeting.speakers.truncate(1);
                });
            crate::views::retention_fixtures::due_recording(&lib, &fixture.meeting);
            app.update(visual, |app, _| {
                app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                    60.,
                )));
            });
            view.update_in(visual, |view, window, cx| view.reload(window, cx));
            visual.run_until_parked();

            if pending {
                let fence = SpeakerFence::of(&lib.load_meeting(&fixture.meeting).unwrap());
                set_review_dismissed(&lib, &fixture.meeting, sid(1), &fence, None, true).unwrap();
                let data = load_meeting_data(&lib, &fixture.meeting, dir.path());
                view.update_in(visual, |view, window, cx| {
                    view.toggle_voice_review_line(sid(1), 4, cx);
                    assert!(view.samples.is_pending(&voice_review_line_key(sid(1), 4)));
                    view.apply_load(view.load_generation, data, window, cx);
                });
            } else {
                view.update(visual, |view, cx| {
                    view.toggle_voice_review_line(sid(1), 4, cx)
                });
                visual.run_until_parked();
                assert!(matches!(
                    player_state(&app, visual),
                    PlayerState::Playing { .. }
                ));
                view.update_in(visual, |view, window, cx| {
                    view.set_dismissed(sid(1), true, window, cx);
                });
            }
            visual.run_until_parked();
            view.read_with(visual, |view, _| {
                assert!(!view.voice_review_focus.contains_key(&sid(1)));
                assert!(view.samples.active().is_none(), "pending = {pending}");
            });
            assert!(!matches!(
                player_state(&app, visual),
                PlayerState::Playing { .. }
            ));
        }
    }

    #[gpui::test]
    fn voice_review_picker_closes_when_reload_removes_its_card(cx: &mut TestAppContext) {
        let (view, visual, _, lib, fixture, _dir) =
            open_edited_rooted(cx, identity_conflict_meeting);
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        open_voice_review_picker_with_keyboard(visual);
        view.read_with(visual, |view, _| assert!(view.picker().is_some()));
        ops::with_index(&lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &fixture.meeting,
                sid(1),
                fixture.ana.as_str(),
                Vec::new(),
                "fake",
            )
        })
        .unwrap();
        view.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.nodes.iter().any(|node| {
                node.name == "The voice changed and is no longer in Voices to check."
            })
        );
        view.update_in(visual, |view, window, cx| {
            assert!(!view.voice_review_focus.contains_key(&sid(1)));
            assert!(view.picker().is_none());
            assert!(view.review_focus.is_focused(window));
            view.start_voice_review_naming(sid(1), window, cx);
            assert!(view.picker().is_none());
        });
    }

    #[gpui::test]
    fn voice_review_picker_closes_when_reload_changes_its_conflict(cx: &mut TestAppContext) {
        for refused in [false, true] {
            let (view, visual, _, lib, fixture, _dir) =
                open_edited_rooted(cx, identity_conflict_meeting);
            view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
            open_voice_review_picker_with_keyboard(visual);
            if refused {
                view.update(visual, |view, cx| {
                    view.busy = Some((EditTarget::Recording, Key::MeetingWaitDelete));
                    assert!(view.write_refused_while_busy(&EditTarget::Speaker(sid(1)), cx));
                    view.busy = None;
                });
            }
            lib.write(|tx| {
                let mut meeting = tx.load_meeting(&fixture.meeting)?;
                meeting.speakers[0]
                    .identity_conflict
                    .as_mut()
                    .unwrap()
                    .rejected = true;
                tx.save_meeting(&meeting)
            })
            .unwrap();
            view.update_in(visual, |view, window, cx| view.reload(window, cx));
            visual.run_until_parked();
            view.read_with(visual, |view, _| {
                assert!(view.voice_review_focus.contains_key(&sid(1)));
                assert!(view.picker().is_none());
            });
            // Do not replace a more specific refusal when closing the picker.
            let expected = if refused {
                i18n::t_in(Locale::EnUs, Key::MeetingWaitDelete)
            } else {
                "The voice changed. Choose again."
            };
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(tree.nodes.iter().any(|node| node.name == expected));
            view.update_in(visual, |view, window, _| {
                assert!(view.voice_review_focus[&sid(1)].naming.is_focused(window));
            });
        }
    }

    #[gpui::test]
    fn voice_review_card_with_only_a_rejection_links_to_the_first_line(cx: &mut TestAppContext) {
        let (view, visual, _, _, _, _dir) = open_edited_rooted(cx, |meeting, fixture| {
            identity_conflict_meeting(meeting, fixture);
            let conflict = meeting.speakers[0].identity_conflict.as_mut().unwrap();
            conflict.lines.clear();
            conflict.rejected = true;
        });
        view.update(visual, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("voice-review-name-0").is_empty());
        assert_eq!(
            tree.read(tree.find("voice-review-show-1")).1,
            format!(
                "Show in transcript: Voice 1 at {}",
                spoken_position_in(Locale::EnUs, 5.)
            ),
        );
    }

    #[gpui::test]
    fn voice_review_card_keeps_a_rejected_voice_without_evidence(cx: &mut TestAppContext) {
        let (view, visual, _, _, _, _dir) = open_edited_rooted(cx, |meeting, fixture| {
            identity_conflict_meeting(meeting, fixture);
            meeting.segments.clear();
            meeting.speakers.truncate(1);
            meeting.speaker_groups.clear();
            let speaker = &mut meeting.speakers[0];
            speaker.person_id = None;
            speaker.assignment = Assignment::None;
            let conflict = speaker.identity_conflict.as_mut().unwrap();
            conflict.lines.clear();
            conflict.rejected = true;
        });
        view.update(visual, |view, cx| {
            let data = view.data().unwrap();
            assert!(data.speakers_without_evidence.is_empty());
            let row = &data.speakers[0];
            assert!(row.transcript_segment.is_none() && row.samples.is_empty());
            view.set_tab(MeetingTab::Speakers, cx);
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("voice-review-card-1")),
            ("ListItem", "Voice 1")
        );
        tree.find("speaker-1");
        assert!(tree.all("voice-review-show-1").is_empty());
        assert!(tree.all("voice-review-play-line-1").is_empty());
    }

    /// A card for the first speaker of [`identity_conflict_meeting`] alone,
    /// with a recording and the fake player.
    fn open_voice_review_card(
        cx: &mut TestAppContext,
        edit: impl FnOnce(&mut ops::IdentityConflict, &Synthetic),
    ) -> (
        Entity<MeetingView>,
        &mut gpui::VisualTestContext,
        Entity<AppState>,
        Library,
        Synthetic,
        tempfile::TempDir,
    ) {
        let (view, visual, app, lib, fixture, dir) = open_edited_rooted(cx, |meeting, fixture| {
            identity_conflict_meeting(meeting, fixture);
            meeting.speaker_groups.clear();
            meeting.speakers.truncate(1);
            edit(
                meeting.speakers[0].identity_conflict.as_mut().unwrap(),
                fixture,
            );
        });
        crate::views::retention_fixtures::due_recording(&lib, &fixture.meeting);
        app.update(visual, |app, _| {
            app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )))
        });
        view.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        (view, visual, app, lib, fixture, dir)
    }

    #[gpui::test]
    fn voice_review_card_plays_and_shows_a_line_naming_the_ruled_out_candidate(
        cx: &mut TestAppContext,
    ) {
        let (view, visual, app, _lib, _fixture, _dir) =
            open_voice_review_card(cx, |conflict, fixture| {
                conflict.candidate = Some(fixture.ana.clone());
                conflict.rejected = true;
            });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let (_, message) = tree.read(tree.find("voice-review-message-1"));
        assert!(message.contains("You ruled out Ana Silva"), "{message}");
        assert!(kit::tab_to(visual, "Play the line at 00:00:25"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, visual),
            PlayerState::Playing { position_s: 25. }
        );
        assert!(kit::tab_to(visual, "Show in transcript: Voice 1 at"));
        press_key(visual, "enter");
        view.read_with(visual, |view, _| {
            assert_eq!(view.tab(), MeetingTab::Transcript);
            assert_eq!(view.reviewed_line, Some(4));
        });
    }

    #[gpui::test]
    fn voice_review_card_shows_a_zero_length_line(cx: &mut TestAppContext) {
        let (_, visual, _, _, _, _dir) = open_voice_review_card(cx, |conflict, _| {
            conflict.lines.truncate(1);
            conflict.lines[0].end = conflict.lines[0].start;
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("voice-review-play-line-1").is_empty());
        assert_eq!(
            tree.read(tree.find("voice-review-show-1")).1,
            format!(
                "Show in transcript: Voice 1 at {}",
                spoken_position_in(Locale::EnUs, 25.)
            ),
        );
    }

    #[gpui::test]
    fn voice_review_card_jumps_to_the_zero_length_disputed_line(cx: &mut TestAppContext) {
        let (view, visual, _, _, _, _dir) = open_voice_review_card(cx, |conflict, fixture| {
            conflict.lines[0].person_id = fixture.jose.clone();
            conflict.lines[1].end = conflict.lines[1].start;
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("voice-review-play-line-1").is_empty());
        assert!(kit::tab_to(visual, "Show in transcript: Voice 1 at"));
        press_key(visual, "enter");
        view.read_with(visual, |view, _| {
            assert_eq!(view.tab(), MeetingTab::Transcript);
            assert_eq!(view.reviewed_line, Some(5));
        });
    }

    #[gpui::test]
    fn voice_review_cant_tell_is_refused_after_an_outside_confirmation(cx: &mut TestAppContext) {
        let (view, visual, _, lib, fixture, _dir) = open_voice_review_card(cx, |_, _| {});
        // Another surface (CLI, MCP) confirms the voice while the card shows.
        ops::with_index(&lib, |tx, index| {
            ops::name_speaker(
                tx,
                index,
                &fixture.meeting,
                sid(1),
                fixture.ana.as_str(),
                Vec::new(),
                "fake",
            )
        })
        .unwrap();
        view.update_in(visual, |view, window, cx| {
            view.set_dismissed(sid(1), true, window, cx)
        });
        visual.run_until_parked();
        let speaker = lib.load_meeting(&fixture.meeting).unwrap().speakers[0].clone();
        assert_eq!(speaker.person_id.as_ref(), Some(&fixture.ana));
        assert_eq!(speaker.assignment, Assignment::Confirmed);
        assert!(speaker.review_dismissed_at.is_none());
        view.update_in(visual, |view, window, cx| {
            assert!(matches!(
                view.edit_status.get(&EditTarget::Speaker(sid(1))),
                Some(notice) if notice.kind() == StatusKind::Failed
                    && notice.text_in(Locale::EnUs, None, None, None).contains("speaker or suggestion changed")
            ));
            view.reload(window, cx);
        });
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            let row = &view.data().unwrap().speakers[0];
            assert!(!row.review_dismissed);
            assert_eq!(row.assignment, Assignment::Confirmed);
        });
    }

    #[gpui::test]
    fn voice_review_line_stops_when_reload_changes_it(cx: &mut TestAppContext) {
        for pending in [true, false] {
            let (view, visual, app, lib, fixture, dir) = open_voice_review_card(cx, |_, _| {});
            // Another surface corrects the line being played: the card now
            // names the next one.
            lib.write(|tx| {
                let mut meeting = tx.load_meeting(&fixture.meeting)?;
                meeting.speakers[0]
                    .identity_conflict
                    .as_mut()
                    .unwrap()
                    .lines
                    .remove(0);
                tx.save_meeting(&meeting)
            })
            .unwrap();
            let data = load_meeting_data(&lib, &fixture.meeting, dir.path());
            view.update(visual, |view, cx| {
                view.toggle_voice_review_line(sid(1), 4, cx)
            });
            if !pending {
                visual.run_until_parked();
                assert_eq!(
                    player_state(&app, visual),
                    PlayerState::Playing { position_s: 25. }
                );
            }
            view.update_in(visual, |view, window, cx| {
                assert!(view.voice_review_focus.contains_key(&sid(1)));
                view.apply_load(view.load_generation, data, window, cx);
                assert!(view.samples.active().is_none(), "pending = {pending}");
            });
            visual.run_until_parked();
            assert!(!matches!(
                player_state(&app, visual),
                PlayerState::Playing { .. }
            ));
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert_eq!(
                tree.read(tree.find("voice-review-play-line-1")).1,
                "Play the line at 00:00:35: Voice 1 from this meeting"
            );
        }
    }

    #[gpui::test]
    fn voice_review_no_candidate_conflict_plays_one_line_per_distinct_person(
        cx: &mut TestAppContext,
    ) {
        let (_view, visual, app, _lib, _fixture, _dir) =
            open_voice_review_card(cx, |conflict, fixture| {
                conflict.candidate = None;
                let mut ana_second = conflict.lines[0].clone();
                ana_second.segment_id = 6;
                ana_second.start = 45.;
                ana_second.end = 48.;
                conflict.lines[1].person_id = fixture.jose.clone();
                conflict.lines.insert(1, ana_second);
            });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("voice-review-play-line-1")),
            (
                "Button",
                "Play the line at 00:00:25: Ana Silva, Voice 1 from this meeting"
            )
        );
        assert_eq!(
            tree.read(tree.find("voice-review-play-line-1-1")),
            (
                "Button",
                "Play the line at 00:00:35: José Pereira, Voice 1 from this meeting"
            )
        );
        assert!(tree.all("voice-review-play-line-1-2").is_empty());

        assert!(kit::tab_to(visual, "Play the line at 00:00:25"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, visual),
            PlayerState::Playing { position_s: 25. }
        );

        assert!(kit::tab_to(visual, "Play the line at 00:00:35"));
        press_key(visual, "enter");
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, visual),
            PlayerState::Playing { position_s: 35. }
        );
    }

    #[gpui::test]
    fn voice_review_second_press_on_a_loading_sample_stops_it(cx: &mut TestAppContext) {
        let (view, visual, app, _, _, _dir) = open_voice_review_card(cx, |_, _| {});
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.set_tab(MeetingTab::Speakers, cx);
                view.toggle_sample(sid(1), cx);
                assert!(view.samples.is_pending(&sample_key(sid(1))));
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let stop = |name: &str| tree.nodes.iter().any(|node| node.name == name);
            assert!(stop("Stop: Voice 1 sample from this meeting"), "{tree:?}");
            assert!(stop("Stop · Voice 1"), "Who spoke: {tree:?}");
            view.update(cx, |view, cx| {
                view.toggle_sample(sid(1), cx);
                assert!(view.samples.active().is_none());
            });
        });
        visual.run_until_parked();
        assert!(!matches!(
            player_state(&app, visual),
            PlayerState::Playing { .. }
        ));
    }

    #[gpui::test]
    fn voice_review_stale_identity_note_does_not_choose_overview(cx: &mut TestAppContext) {
        let (view, visual, _, _, _, _dir) = open_edited_rooted(cx, |meeting, _| {
            meeting.enrichment = None;
            meeting.bookmarks.clear();
            meeting.notes.clear();
            for speaker in &mut meeting.speakers {
                speaker.identity_conflict = None;
                speaker.review_dismissed_at = Some(broscribe_core::schema::now());
            }
            meeting.review_notes.clear();
            meeting.set_review_notes(ReviewSource::SpeakerIdentity, ["Review Voice 1.".into()]);
        });
        view.read_with(visual, |view, _| {
            assert_eq!(initial_tab(view.data().unwrap()), MeetingTab::Transcript);
        });
    }

    // ---- named text (U08) ----

    /// The nodes one render of the meeting view names (nested views, such
    /// as the picker, the generation controls and the Templates tab, render
    /// on their own).
    pub(super) fn spoken_nodes(
        window: &WindowHandle<MeetingView>,
        cx: &mut TestAppContext,
    ) -> Vec<crate::ui::spoken_log::Spoken> {
        window
            .update(cx, |view, window, cx| {
                crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
            .unwrap()
    }

    /// A meeting with two participants, a tag, and line 2 named Ana Silva
    /// for that line only.
    fn header_meeting(m: &mut Meeting, s: &Synthetic) {
        m.participants = vec![
            Participant {
                name: Some("Bia Example".into()),
                ..Participant::default()
            },
            Participant {
                email: Some("carla@example.com".into()),
                ..Participant::default()
            },
        ];
        m.tags = vec!["synthetic-tag".into()];
        let entry = overlay_entry(&m.segments[1], &s.ana);
        m.utterance_people.push(entry);
    }

    /// MTG-51, MTG-53, MTG-60, MTG-61, INS-01: the landmark and the tab
    /// panel say what they hold, participants are list items, a tag is read
    /// from its own node, the "corrected" marker and the line picker's voice
    /// note are their own nodes, and every header and transcript text is
    /// read.
    #[gpui::test]
    fn header_and_transcript_texts_are_named_nodes(cx: &mut TestAppContext) {
        use crate::ui::a11y_name;

        let (window, _app, _lib, _s, _dir) = open_edited(cx, header_meeting);
        window
            .update(cx, |view, window, cx| {
                view.set_tab(MeetingTab::Transcript, cx);
                let root = Render::render(view, window, cx).into_element();
                assert_eq!(
                    a11y_name(&root),
                    Some((
                        "meeting-view".to_owned(),
                        Role::Main,
                        "Meeting: Synthetic sync".to_owned()
                    ))
                );
                view.tab = MeetingTab::Transcript;
            })
            .unwrap();
        draw(&window, cx);

        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        for (id, role, name) in [
            ("meeting-title", "Heading", "Synthetic sync"),
            ("tag-0", "Label", "Tag: synthetic-tag"),
            ("participant-0", "Label", "Bia Example"),
            ("participant-1", "Label", "carla@example.com"),
            ("line-item-0", "ListItem", "Voice 1 at 5 seconds: line 1"),
            (
                "line-item-1",
                "ListItem",
                "Ana Silva at 10 seconds, corrected: line 2",
            ),
            ("line-item-2", "ListItem", "Voice 3 at 15 seconds: line 3"),
            ("line-corrected-1", "Label", "corrected"),
        ] {
            assert_eq!(tree.read(tree.find(id)), (role, name));
        }

        // The line picker notes whose voice the matches use.
        start_line(&window, &mut visual, 1);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("line-voice-note-1")),
            ("Note", "Closest voices use Voice 2's voice.")
        );
    }

    #[gpui::test]
    fn saved_transcript_clock_column_and_reading_text_scale_together(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |meeting, _| {
            meeting.duration_s = 7200.;
            meeting.segments[0].start = 3723.;
            meeting.segments[0].end = 3724.;
            meeting.segments.sort_by(|a, b| a.start.total_cmp(&b.start));
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        for width in [620., 1100.] {
            visual.simulate_resize(gpui::size(px(width), px(800.)));
            visual.update(crate::ui::a11y_tree::draw_and_read);
            let first = meeting_control_bounds(&mut visual, "line-time-0");
            let hour = meeting_control_bounds(&mut visual, "line-time-2");
            assert_eq!(first.size.width, px(68.));
            assert_eq!(first.size.width, hour.size.width);
            assert_eq!(first.left(), hour.left());
            let words = meeting_control_bounds(&mut visual, "line-words-0");
            assert_eq!(words.size.height, px(22.));
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let (role, label) = tree.read(tree.find("line-item-2"));
            assert_eq!(role, "ListItem");
            assert!(label.contains("1 hour 2 minutes 3 seconds"), "{label}");
            assert_eq!(tree.read(tree.find("meeting-title")).0, "Heading");
        }
    }

    #[gpui::test]
    fn saved_transcript_name_action_reveals_on_hover_without_moving_words(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |meeting, people| {
            for speaker in &mut meeting.speakers[1..] {
                speaker.assignment = Assignment::Confirmed;
                speaker.person_id = Some(people.ana.clone());
            }
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        let action_visible = |visual: &mut gpui::VisualTestContext, id: &str| {
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| {
                        node.visible()
                            && node
                                .path()
                                .last()
                                .is_some_and(|part| part.to_string() == id)
                    })
            })
        };
        assert!(!action_visible(&mut visual, "line-actions-1"));
        let words = meeting_control_bounds(&mut visual, "line-words-1");
        let disc = visual.debug_bounds("line-disc-1").unwrap();
        assert_eq!(disc.left(), words.left());
        assert!(disc.bottom() <= words.top());
        visual.simulate_mouse_move(words.center(), None, Default::default());
        assert!(action_visible(&mut visual, "line-actions-1"));
        assert!(!action_visible(&mut visual, "line-actions-2"));
        assert_eq!(meeting_control_bounds(&mut visual, "line-words-1"), words);
        click_meeting_control(&mut visual, "line-name-1");
        handle
            .update(&mut visual, |view, window, cx| {
                assert!(view.picker().unwrap().read(cx).search_focused(window, cx));
                assert_eq!(view.transcript_cursor, Some(1));
            })
            .unwrap();
    }

    #[gpui::test]
    fn unnamed_transcript_prompt_fits_beside_its_badge_at_both_sizes(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |_, _| {});
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        for rem in [gpui::Pixels::from(16_u32), gpui::Pixels::from(32_u32)] {
            visual.update(|window, _| window.set_rem_size(rem));
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let prompt_name = tree.assert_button_label("line-name-0", "Who’s this?");
            assert_eq!(prompt_name.name, "Who’s this? 0:05");
            assert_eq!(prompt_name.description, "Name the line at 5 seconds");
            let prompt = meeting_control_bounds(&mut visual, "line-name-0");
            let action = visual.debug_bounds("line-actions-0").unwrap();
            let words = meeting_control_bounds(&mut visual, "line-words-0");
            let name = "Who’s this?";
            let full_width = visual.update(|window, _| {
                let font = gpui::Font {
                    weight: FontWeight::MEDIUM,
                    ..gpui::font(crate::ui::fonts::SANS)
                };
                let run = gpui::TextRun {
                    len: name.len(),
                    font,
                    color: gpui::black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                window
                    .text_system()
                    .shape_line(name.into(), rem * 0.75, &[run], None)
                    .width()
            });
            assert!(prompt.size.width >= full_width + rem * 0.25, "{prompt:?}");
            assert!(
                prompt.size.height <= kit::CONTROL_SM.to_pixels(rem),
                "{prompt:?}"
            );
            assert!(
                action.left() > words.left() && action.right() <= words.right(),
                "{action:?}, {words:?}"
            );
            assert!(action.bottom() <= words.top(), "{action:?}, {words:?}");
        }
    }

    fn two_hour_transcript(m: &mut Meeting, _: &Synthetic) {
        m.duration_s = 7200.;
        m.segments = (0..1500)
            .map(|ix| seg(ix, ix % 3 + 1, f64::from(ix) * 4.8, "An invented turn."))
            .collect();
    }

    #[gpui::test]
    fn saved_transcript_roves_with_one_tab_stop_and_bounds_steady_state_work(
        cx: &mut TestAppContext,
    ) {
        let (handle, _, _, _, _dir) = open_edited(cx, two_hour_transcript);
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, window, cx| {
                // Virtualized list must not measure all 1,500 rows on open.
                assert!(
                    view.transcript_row_builds.get() < 150,
                    "initial open built {} rows (expected virtualized viewport only)",
                    view.transcript_row_builds.get()
                );
                view.select_transcript_row(0, window, cx);
                view.transcript_row_builds.reset();
            })
            .unwrap();
        visual.simulate_keystrokes("down down pagedown");
        handle
            .update(&mut visual, |view, window, _| {
                let ix = view.transcript_cursor.unwrap();
                assert!(ix > 2);
                assert!(view.transcript_rows[ix].is_focused(window));
            })
            .unwrap();
        visual.simulate_keystrokes("end");
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, window, cx| {
                assert_eq!(view.transcript_cursor, Some(1499));
                assert!(view.transcript_rows[1499].is_focused(window));
                window.focus_next(cx);
                assert!(
                    !view
                        .transcript_rows
                        .iter()
                        .any(|row| row.is_focused(window))
                );
                window.focus_prev(cx);
                assert!(view.transcript_rows[1499].is_focused(window));
            })
            .unwrap();
        visual.simulate_keystrokes("home");
        handle
            .update(&mut visual, |view, window, cx| {
                assert_eq!(view.transcript_cursor, Some(0));
                kit::show_list_item(&view.transcript_list, 1000);
                cx.notify();
                assert!(view.transcript_rows[0].is_focused(window));
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("line-item-0")).0, "ListItem");
        assert!(tree.all("line-item-500").is_empty());
        handle
            .update(&mut visual, |view, _, _| {
                assert!(
                    view.transcript_row_builds.get() < 250,
                    "{} row builds",
                    view.transcript_row_builds.get()
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn saved_transcript_virtualized_reveal_tall_rows_and_resize_no_away_flash(
        cx: &mut TestAppContext,
    ) {
        let long_turn = "A deliberately long synthetic paragraph that wraps across many lines \
            in a narrow or medium viewport so that each transcript row measures substantially \
            taller than the uniform 4.5-rem height estimate used for unmeasured rows. "
            .repeat(3);
        let (handle, _, _, _, _dir) = open_edited(cx, move |m, _| {
            m.duration_s = 3600.;
            m.segments = (0..400)
                .map(|ix| {
                    let text = if ix == 260 {
                        format!("{long_turn} UNIQUE_DEEP_NEEDLE")
                    } else {
                        long_turn.clone()
                    };
                    seg(ix, ix % 3 + 1, f64::from(ix) * 9.0, &text)
                })
                .collect();
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(640.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);

        // 1) Jumping from the top to a deep unmeasured row with tall wrapping
        // preceding rows must land the target inside the viewport on layout.
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_transcript_row(260, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, _, _| {
                assert!(
                    !view.transcript_row_outside(260),
                    "deep tall row 260 landed outside viewport"
                );
                let bounds = view
                    .transcript_list
                    .bounds_for_item(view.transcript_item(260))
                    .expect("row 260 measured");
                assert!(
                    bounds.size.height > px(120.),
                    "expected multi-line tall row, got {:?}",
                    bounds.size.height
                );
            })
            .unwrap();

        // 2) While playing on the visible line 260, resizing the viewport width
        // and rem size must NOT flash "Back to current" (`transcript-back-current`)
        // on the frame that re-seeds uniform row height hints, and a jump right
        // after resize must still land inside the viewport.
        handle
            .update(&mut visual, |view, window, cx| {
                view.playback.playing = true;
                view.playback.loaded = true;
                view.set_position(260.0 * 9.0 + 1.0, true, window, cx);
                cx.notify();
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);

        visual.simulate_resize(gpui::size(px(720.), px(640.)));
        let tree_after_resize_1 = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree_after_resize_1
                .all("transcript-back-current")
                .is_empty(),
            "Back to current flashed on resize frame 1"
        );
        // Trigger the follow-up frame where `prepare_render` sees the settled
        // new viewport width and re-seeds `hint_transcript_row_heights()`.
        handle.update(&mut visual, |_, _, cx| cx.notify()).unwrap();
        let tree_after_resize_2 = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree_after_resize_2
                .all("transcript-back-current")
                .is_empty(),
            "Back to current flashed on re-hint frame after width resize"
        );

        // Changing rem size must also keep Back to current hidden and update
        // the list cleanly.
        visual.update(|window, _| window.set_rem_size(px(18.)));
        let tree_after_rem = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree_after_rem.all("transcript-back-current").is_empty(),
            "Back to current flashed on rem size change"
        );

        // Jumping immediately after width/rem changes to an unmeasured row both
        // downward (340) and upward (80) must land inside the viewport.
        for target in [340usize, 80usize] {
            handle
                .update(&mut visual, |view, window, cx| {
                    view.select_transcript_row(target, window, cx);
                })
                .unwrap();
            visual.update(crate::ui::a11y_tree::draw_and_read);
            handle
                .update(&mut visual, |view, _, _| {
                    assert!(
                        !view.transcript_row_outside(target),
                        "row {target} landed outside viewport after resize/rem change"
                    );
                })
                .unwrap();
        }

        // 3) Re-jumping to a previously measured leading-overdraw row after
        // returning to row 0 (while intervening rows stay unmeasured) must keep
        // the target fully inside the viewport rather than relying on estimates.
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_transcript_row(260, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let earliest_measured_near_260 = handle
            .update(&mut visual, |view, _, _| {
                let first = (200..=260)
                    .find(|&row| {
                        view.transcript_list
                            .bounds_for_item(view.transcript_item(row))
                            .is_some()
                    })
                    .expect("previous jump must have measured leading-overdraw rows");
                assert!(
                    first < 260,
                    "expected leading-overdraw row before 260, got {first}"
                );
                assert!(
                    view.transcript_list
                        .bounds_for_item(view.transcript_item(first - 1))
                        .is_none(),
                    "predecessor {} of earliest measured row {first} must be unmeasured",
                    first - 1
                );
                first
            })
            .unwrap();
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_transcript_row(earliest_measured_near_260, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, _, _| {
                let viewport = view.transcript_list.viewport_bounds();
                let bounds = view
                    .transcript_list
                    .bounds_for_item(view.transcript_item(earliest_measured_near_260))
                    .expect("previously measured overdraw target must be rendered");
                assert!(
                    bounds.top() >= viewport.top() && bounds.bottom() <= viewport.bottom(),
                    "target {earliest_measured_near_260} clipped: {bounds:?} vs {viewport:?}"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn saved_transcript_step_reveal_fully_shows_clipped_rows_and_invalidation_keeps_position(
        cx: &mut TestAppContext,
    ) {
        let (handle, _, _, _, _dir) = open_edited(cx, two_hour_transcript);
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(520.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);

        // 1) Stepping line-by-line with ArrowDown past the bottom edge must
        // reveal EVERY row completely (never stopping on a partly visible sliver).
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        for step in 1..=35usize {
            visual.simulate_keystrokes("down");
            visual.update(crate::ui::a11y_tree::draw_and_read);
            handle
                .update(&mut visual, |view, _, _| {
                    let viewport = view.transcript_list.viewport_bounds();
                    let bounds = view
                        .transcript_list
                        .bounds_for_item(view.transcript_item(step))
                        .unwrap_or_else(|| panic!("row {step} not rendered after ArrowDown"));
                    assert!(
                        bounds.top() >= viewport.top()
                            && bounds.bottom() + kit::RING_OUTSET * 2. <= viewport.bottom(),
                        "ArrowDown step {step} left row partly clipped: {bounds:?} vs {viewport:?}"
                    );
                })
                .unwrap();
        }

        // 2) Playback follow stepping line-by-line must likewise keep every
        // followed row completely inside the viewport.
        handle
            .update(&mut visual, |view, window, cx| {
                view.playback.playing = true;
                view.playback.loaded = true;
                view.following_transcript = true;
                view.set_position(35.0 * 4.8 + 0.5, true, window, cx);
                cx.notify();
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        for line in 36..=55usize {
            handle
                .update(&mut visual, |view, window, cx| {
                    view.set_position(line as f64 * 4.8 + 0.5, true, window, cx);
                    cx.notify();
                })
                .unwrap();
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                tree.all("transcript-back-current").is_empty(),
                "Back to current flashed while following line {line}"
            );
            handle
                .update(&mut visual, |view, _, _| {
                    let viewport = view.transcript_list.viewport_bounds();
                    let bounds = view
                        .transcript_list
                        .bounds_for_item(view.transcript_item(line))
                        .unwrap_or_else(|| panic!("followed line {line} not rendered"));
                    assert!(
                        bounds.top() >= viewport.top()
                            && bounds.bottom() + kit::RING_OUTSET * 2. <= viewport.bottom(),
                        "followed line {line} partly clipped: {bounds:?} vs {viewport:?}"
                    );
                })
                .unwrap();
        }

        // 3) Invalidating the playing row before render (e.g. speaker name
        // update) must NOT flash "Back to current", and opening inline text
        // edit on an already-visible mid-viewport row must NOT jump it to top.
        let before_edit_top = handle
            .update(&mut visual, |view, _, cx| {
                let seg_ids = view.data.as_ref().unwrap().lines[55].segment_ids.clone();
                view.remeasure_transcript_line(&seg_ids);
                cx.notify();
                view.transcript_list.logical_scroll_top().item_ix
            })
            .unwrap();
        let tree_after_invalidate = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree_after_invalidate
                .all("transcript-back-current")
                .is_empty(),
            "Back to current flashed when playing row was invalidated before render"
        );
        handle
            .update(&mut visual, |view, window, cx| {
                view.playback.playing = false;
                let mid = (before_edit_top + 2).min(55);
                view.open_transcript_text_edit(mid, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(
                    view.transcript_list.logical_scroll_top().item_ix,
                    before_edit_top,
                    "opening text edit on an already-visible row must not jump it to the viewport top"
                );
            })
            .unwrap();

        // 4) Opening Text Edit or Split Edit on a row clipped at the bottom of
        // the viewport must top-anchor and bring the full expanded editor inside
        // the viewport (rather than leaving Save/Cancel off-screen).
        handle
            .update(&mut visual, |view, window, cx| {
                view.cancel_line_edit(window, cx);
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let clipped_row = handle
            .update(&mut visual, |view, _, _| {
                let viewport = view.transcript_list.viewport_bounds();
                (0..30usize)
                    .find(|&row| {
                        view.transcript_list
                            .bounds_for_item(view.transcript_item(row))
                            .is_some_and(|b| {
                                b.top() < viewport.bottom()
                                    && b.bottom() + kit::RING_OUTSET * 2. > viewport.bottom()
                            })
                    })
                    .expect("a row clipped at the bottom edge of the viewport")
            })
            .unwrap();
        let painted_bounds = |visual: &mut gpui::VisualTestContext, needle: &str| {
            visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string().contains(needle))
                    })
                    .unwrap_or_else(|| panic!("missing painted bounds containing {needle}"))
                    .bounds()
            })
        };

        handle
            .update(&mut visual, |view, window, cx| {
                view.open_transcript_text_edit(clipped_row, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let text_save_bounds = painted_bounds(&mut visual, "line-text-save");
        let viewport = handle
            .update(&mut visual, |view, _, _| {
                view.transcript_list.viewport_bounds()
            })
            .unwrap();
        assert!(
            text_save_bounds.top() >= viewport.top()
                && text_save_bounds.bottom() <= viewport.bottom(),
            "text editor Save button on bottom-clipped row {clipped_row} overflowed viewport: {text_save_bounds:?} vs {viewport:?}"
        );
        handle
            .update(&mut visual, |view, window, cx| {
                let textarea = view.text_edit_textarea();
                textarea.update(cx, |input, cx| input.set_value("Changed", window, cx));
            })
            .unwrap();
        let primary = visual.update(kit::painted_primary_actions);
        assert_eq!(primary, [format!("line-text-save-{clipped_row}")]);

        handle
            .update(&mut visual, |view, window, cx| {
                view.cancel_line_edit(window, cx);
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, window, cx| {
                view.open_transcript_split_edit(clipped_row, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let split_confirm_bounds = painted_bounds(&mut visual, "split-confirm");
        assert!(
            split_confirm_bounds.top() >= viewport.top()
                && split_confirm_bounds.bottom() <= viewport.bottom(),
            "split editor Split button on bottom-clipped row {clipped_row} overflowed viewport: {split_confirm_bounds:?} vs {viewport:?}"
        );
        let primary = visual.update(kit::painted_primary_actions);
        assert_eq!(primary, [format!("split-confirm-{clipped_row}")]);

        // 5) Opening Text Edit or Split on the LAST fully visible row near the
        // bottom must keep the full expanded editor card (Save / Split buttons)
        // inside the viewport via `kit::focus_context`.
        handle
            .update(&mut visual, |view, window, cx| {
                view.cancel_line_edit(window, cx);
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let last_fully_visible = handle
            .update(&mut visual, |view, _, _| {
                let viewport = view.transcript_list.viewport_bounds();
                let row = (0..30usize)
                    .filter(|&row| {
                        view.transcript_list
                            .bounds_for_item(view.transcript_item(row))
                            .is_some_and(|b| {
                                b.top() >= viewport.top()
                                    && b.bottom() + kit::RING_OUTSET * 2. <= viewport.bottom()
                            })
                    })
                    .last()
                    .expect("a last fully visible row");
                assert!(
                    row + 1 < 30 && !view.transcript_row_fully_visible(row + 1),
                    "row {row} must sit at the bottom edge of the viewport"
                );
                row
            })
            .unwrap();
        handle
            .update(&mut visual, |view, window, cx| {
                view.open_transcript_text_edit(last_fully_visible, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let bottom_text_save = painted_bounds(&mut visual, "line-text-save");
        assert!(
            bottom_text_save.top() >= viewport.top()
                && bottom_text_save.bottom() <= viewport.bottom(),
            "text editor Save button on last fully visible row {last_fully_visible} overflowed viewport: {bottom_text_save:?} vs {viewport:?}"
        );
        handle
            .update(&mut visual, |view, window, cx| {
                view.cancel_line_edit(window, cx);
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, window, cx| {
                view.open_transcript_split_edit(last_fully_visible, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let bottom_split_confirm = painted_bounds(&mut visual, "split-confirm");
        assert!(
            bottom_split_confirm.top() >= viewport.top()
                && bottom_split_confirm.bottom() <= viewport.bottom(),
            "split editor Split button on last fully visible row {last_fully_visible} overflowed viewport: {bottom_split_confirm:?} vs {viewport:?}"
        );
    }

    #[gpui::test]
    fn saved_transcript_shrink_reload_while_playing_last_line_never_flashes_back_to_current(
        cx: &mut TestAppContext,
    ) {
        let (handle, _, _, _, _dir) = open_edited(cx, |m, _| {
            m.duration_s = 30.0;
            m.segments = vec![
                seg(0, 1, 0.0, "First turn."),
                seg(1, 2, 5.0, "Second turn."),
                seg(2, 1, 10.0, "Third turn."),
                seg(3, 2, 15.0, "Final turn."),
            ];
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(600.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);

        // Start playback on the last line (index 3), which is visible on screen.
        handle
            .update(&mut visual, |view, window, cx| {
                view.playback.playing = true;
                view.playback.loaded = true;
                view.set_position(15.5, true, window, cx);
                assert_eq!(view.playback.current_line, Some(3));
                cx.notify();
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("transcript-back-current").is_empty());

        // Simulate a reload that contracts the transcript from 4 lines to 3
        // (e.g. merging the last two turns) while playback stays at 15.5 s.
        handle
            .update(&mut visual, |view, window, cx| {
                let mut next = view.data.clone().unwrap();
                let merged_end = next.lines[3].end;
                next.lines[2].end = merged_end;
                next.lines[2].text.push_str(" Final turn.");
                next.lines.pop();
                let generation = view.load_generation;
                view.apply_load(generation, Ok(next), window, cx);
                assert_eq!(view.transcript_entries.len(), 3);
                assert_eq!(view.playback.current_line, Some(2));
            })
            .unwrap();
        let tree_after_shrink = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree_after_shrink.all("transcript-back-current").is_empty(),
            "Back to current flashed after transcript contraction while playing last line"
        );
    }

    #[gpui::test]
    fn saved_transcript_rem_shrink_clamps_offset_inside_tall_row(cx: &mut TestAppContext) {
        let tall = "A wrapped paragraph long enough to span multiple lines at large text size \
            and collapse to fewer lines when the user decreases reading size. "
            .repeat(4);
        let (handle, _, _, _, _dir) = open_edited(cx, move |m, _| {
            m.duration_s = 600.;
            m.segments = (0..40)
                .map(|ix| seg(ix, ix % 2 + 1, f64::from(ix) * 10.0, &tall))
                .collect();
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(820.), px(640.)));
        visual.update(|window, _| window.set_rem_size(px(24.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);

        // Scroll deep into row 0 near its bottom at rem = 24 px, then shrink
        // reading text size to 12 px so wrapped lines collapse.
        let large_height = handle
            .update(&mut visual, |view, _, cx| {
                let h = view
                    .transcript_list
                    .bounds_for_item(view.transcript_item(0))
                    .expect("row 0 measured at 24px rem")
                    .size
                    .height;
                view.place_transcript().scroll_to(gpui::ListOffset {
                    item_ix: view.transcript_item(0),
                    offset_in_item: h * 0.9,
                });
                cx.notify();
                h
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);

        visual.update(|window, _| window.set_rem_size(px(12.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);

        handle
            .update(&mut visual, |view, _, _| {
                let top = view.transcript_list.logical_scroll_top();
                let new_height = view
                    .transcript_list
                    .bounds_for_item(view.transcript_item(0))
                    .expect("row 0 measured at 12px rem")
                    .size
                    .height;
                assert!(
                    new_height < large_height * 0.45,
                    "expected wrapped lines to collapse below scaled offset (0.45x): {new_height:?} vs {large_height:?}"
                );
                assert!(
                    top.offset_in_item <= new_height,
                    "rem shrink left scroll offset {:?} past collapsed row height {:?}",
                    top.offset_in_item,
                    new_height
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn saved_transcript_follow_leaves_reading_position_and_returns_to_playing_line(
        cx: &mut TestAppContext,
    ) {
        use gpui::{ScrollDelta, ScrollEvent, point};
        let (handle, _, _, _, _dir) = open_edited(cx, two_hour_transcript);
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |view, window, cx| {
                view.playback.playing = true;
                view.playback.loaded = true;
                view.set_position(1200., true, window, cx);
                cx.notify();
            })
            .unwrap();
        let list = handle
            .update(&mut visual, |view, _, _| view.transcript_list.clone())
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let away_delta = list.viewport_bounds().size.height + px(200.);
        visual.simulate_event(ScrollEvent {
            position: list.viewport_bounds().center(),
            delta: ScrollDelta::Pixels(point(px(0.), away_delta)),
            ..Default::default()
        });
        let reading = list.logical_scroll_top().item_ix;
        handle
            .update(&mut visual, |view, window, cx| {
                assert!(!view.following_transcript);
                view.set_position(4500., true, window, cx);
                cx.notify();
            })
            .unwrap();
        assert_eq!(reading, list.logical_scroll_top().item_ix);
        visual
            .update(crate::ui::a11y_tree::draw_and_read)
            .find("transcript-back-current");
        let back = meeting_control_bounds(&mut visual, "transcript-back-current");
        assert!(
            back.top() >= list.viewport_bounds().bottom(),
            "{back:?}, {:?}",
            list.viewport_bounds()
        );
        click_meeting_control(&mut visual, "transcript-back-current");
        handle
            .update(&mut visual, |view, window, cx| {
                assert!(view.following_transcript);
                let playing = view.playback.current_line.unwrap();
                assert_eq!(view.transcript_cursor, Some(playing));
                assert!(
                    view.transcript_rows[playing].is_focused(window),
                    "focus after returning: {:?}",
                    window.focused(cx)
                );
                assert_eq!(list.item_is_below_viewport(playing), Some(false));
                view.open_find(window, cx);
                let top = list.logical_scroll_top().item_ix;
                view.set_position(6000., true, window, cx);
                assert_eq!(top, list.logical_scroll_top().item_ix);
                view.close_find(window, cx);
                view.start_line_naming(playing, window, cx);
                let top = list.logical_scroll_top().item_ix;
                view.set_position(7000., true, window, cx);
                assert_eq!(top, list.logical_scroll_top().item_ix);
            })
            .unwrap();
    }

    #[gpui::test]
    fn saved_transcript_find_wraps_folds_and_escape_focuses_match(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |m, _| {
            m.segments[0].text = "The Café opens.".into();
            m.segments[2].text = "Find the cafe\u{301}.".into();
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let tools = visual.debug_bounds("transcript-tools").unwrap();
        let rows = visual.debug_bounds("transcript-list").unwrap();
        assert!(tools.bottom() <= rows.top());
        handle
            .update(&mut visual, |view, window, cx| {
                view.open_find(window, cx);
                assert!(view.find_input.focus_handle(cx).is_focused(window));
                view.find_input
                    .update(cx, |input, cx| input.replace_all("CAFE", window, cx));
            })
            .unwrap();
        visual.executor().advance_clock(Duration::from_millis(150));
        visual.run_until_parked();
        let status = |visual: &mut gpui::VisualTestContext| {
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            tree.read(tree.find("find-transcript-status")).1.to_owned()
        };
        assert_eq!(status(&mut visual), "1 of 2");
        visual.simulate_keystrokes("shift-enter");
        assert_eq!(status(&mut visual), "2 of 2");
        visual.simulate_keystrokes("enter");
        assert_eq!(status(&mut visual), "1 of 2");
        visual.simulate_keystrokes("shift-enter escape");
        handle
            .update(&mut visual, |view, window, _| {
                assert_eq!(view.transcript_cursor, Some(2));
                assert!(view.transcript_rows[2].is_focused(window));
                assert!(view.find_query.is_empty() && view.find_hits.is_empty() && !view.find_open);
            })
            .unwrap();
        let text = "The cafe\u{301} opens";
        let ranges = broscribe_core::names::folded_match_ranges(text, "cafe");
        assert_eq!(
            ranges
                .iter()
                .map(|range| &text[range.clone()])
                .collect::<Vec<_>>(),
            ["cafe\u{301}"]
        );
    }

    #[gpui::test]
    fn integ15_find_matches_the_visible_microphone_label(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |meeting, fixture| {
            header_meeting(meeting, fixture);
            meeting.speakers[0].track = "mic".into();
            meeting.segments[0].track = "mic".into();
        });
        for (locale, query, expected) in [
            (Locale::EnUs, "Unknown (mic)", None),
            (Locale::EnUs, "Voice 1 (mic)", Some(0)),
            (Locale::EnUs, "speaker", None),
            (Locale::PtBr, "Voz 1 (microfone)", Some(0)),
            (Locale::FrFr, "Voix 1 (micro)", Some(0)),
            (Locale::FrFr, "Voice 1", None),
        ] {
            handle
                .update(cx, |view, window, cx| {
                    i18n::apply_locale(locale, cx);
                    view.open_find(window, cx);
                    view.find_input
                        .update(cx, |input, cx| input.replace_all(query, window, cx));
                    view.update_find(cx);
                    assert_eq!(view.find_hits.first().copied(), expected, "query {query}");
                })
                .unwrap();
        }
        // A query stays open while a locale change relabels the speaker.
        for (locale, expected) in [(Locale::EnUs, Some(0)), (Locale::FrFr, None)] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            handle
                .update(cx, |view, _, _| {
                    assert_eq!(view.find_hits.first().copied(), expected);
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn editing_away_current_find_match_advances_to_next_match_and_wraps(cx: &mut TestAppContext) {
        use broscribe_core::schema::Segment;

        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let (handle, _app, lib, s, _dir) = open_edited(cx, |meeting, _| {
            meeting.segments = vec![
                Segment::new(1, "system", Some(s1), 0.0, 2.0, "Alpha misheard one"),
                Segment::new(2, "system", Some(s2), 3.0, 5.0, "Beta misheard two"),
                Segment::new(3, "system", Some(s1), 6.0, 8.0, "Gamma misheard three"),
            ];
        });
        handle
            .update(cx, |view, window, cx| {
                view.open_find(window, cx);
                view.find_input
                    .update(cx, |input, cx| input.replace_all("misheard", window, cx));
                view.update_find(cx);
                assert_eq!(view.find_hits, vec![0, 1, 2]);
                assert_eq!(view.find_index, Some(0));
                // Step to match 2 (line 1).
                view.step_find(true, cx);
                assert_eq!(view.find_index, Some(1));
                assert_eq!(view.find_hits[1], 1);
            })
            .unwrap();

        // Correcting line 1 removes it from hits; reload advances to line 2 (not back to 0).
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.segments[1].text = "Beta corrected two".into();
            tx.save_meeting(&m)
        })
        .unwrap();
        handle
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |view, _, _| {
                assert_eq!(view.find_hits, vec![0, 2]);
                assert_eq!(view.find_index, Some(1));
                assert_eq!(view.transcript_cursor, view.transcript_row(2));
            })
            .unwrap();

        // Correcting the last match (line 2) wraps cleanly back to the first surviving match (0).
        lib.write(|tx| {
            let mut m = tx.library().load_meeting(&s.meeting)?;
            m.segments[2].text = "Gamma corrected three".into();
            tx.save_meeting(&m)
        })
        .unwrap();
        handle
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |view, window, cx| {
                assert_eq!(view.find_hits, vec![0]);
                assert_eq!(view.find_index, Some(0));
                assert_eq!(view.transcript_cursor, view.transcript_row(0));
                // Changing the query starts at the first match for the new query.
                view.find_input
                    .update(cx, |input, cx| input.replace_all("corrected", window, cx));
                view.update_find(cx);
                assert_eq!(view.find_hits, vec![1, 2]);
                assert_eq!(view.find_index, Some(0));
            })
            .unwrap();
    }

    #[gpui::test]
    fn r11_microphone_voice_is_qualified_in_both_clipboard_actions_and_accessibility(
        cx: &mut TestAppContext,
    ) {
        use gpui::component::input::Copy;
        let (handle, _, _, _, _dir) = open_edited(cx, |meeting, fixture| {
            header_meeting(meeting, fixture);
            meeting.speakers[0].track = "mic".into();
            meeting.segments[0].track = "mic".into();
            // One corrected overlap, one uncertain overlap, and an unnamed self profile.
            meeting.segments[1].speech_overlap = vec![[10., 13.]];
            meeting.segments[2].speech_overlap = vec![[15., 18.]];
            meeting.speakers[2].assignment = Assignment::Confirmed;
            meeting.speakers[2].person_id = Some(fixture.me.clone());
            let mut last = meeting.segments[2].clone();
            last.id = 4;
            last.start = 20.;
            last.end = 23.;
            last.text = "last line".into();
            last.speech_overlap.clear();
            meeting.segments.push(last);
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_transcript_row(0, window, cx);
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        handle
            .update(&mut visual, |_, window, cx| {
                window.dispatch_action(Box::new(Copy), cx);
            })
            .unwrap();
        let line = visual.read_from_clipboard().unwrap().text().unwrap();
        handle
            .update(&mut visual, |view, _, cx| view.copy_transcript(cx))
            .unwrap();
        let transcript = visual.read_from_clipboard().unwrap().text().unwrap();
        handle
            .update(&mut visual, |view, _, _| {
                let data = view.data().unwrap();
                assert_eq!(
                    transcript,
                    broscribe_core::export::transcript_lines(
                        &data.meeting,
                        &data.people,
                        true,
                        NameStyle::Plain
                    )
                    .join("\n")
                );
            })
            .unwrap();
        assert!(
            transcript.contains("Ana Silva (Overlapping speech): line 2"),
            "{transcript}"
        );
        assert!(
            transcript.contains("] Overlapping speech: line 3"),
            "{transcript}"
        );
        assert_eq!(
            (
                line.as_str(),
                transcript.lines().next().unwrap(),
                tree.read(tree.find("line-item-0")).1
            ),
            (
                "0:05 Voice 1 (mic): line 1",
                "[00:00:05] Voice 1 (mic): line 1",
                "Voice 1 (mic) at 5 seconds: line 1"
            )
        );
        for (locale, label) in [
            (Locale::PtBr, "Voz 1 (microfone)"),
            (Locale::FrFr, "Voix 1 (micro)"),
        ] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(tree.read(tree.find("line-item-0")).1.starts_with(label));
            handle
                .update(&mut visual, |_, window, cx| {
                    window.dispatch_action(Box::new(Copy), cx)
                })
                .unwrap();
            let line = visual.read_from_clipboard().unwrap().text().unwrap();
            assert_eq!(line, format!("0:05 {label}: line 1"));
            handle
                .update(&mut visual, |view, _, cx| view.copy_transcript(cx))
                .unwrap();
            let transcript = visual.read_from_clipboard().unwrap().text().unwrap();
            let me = i18n::t_in(locale, Key::PeopleListMe);
            let overlap = i18n::t_in(locale, Key::MeetingVoiceOverlap);
            assert!(
                transcript.ends_with(&format!("{me}: last line")),
                "{transcript}"
            );
            assert!(
                transcript.contains(&format!("Ana Silva ({overlap}): line 2")),
                "{transcript}"
            );
            assert!(
                transcript.contains(&format!("] {overlap}: line 3")),
                "{transcript}"
            );
            handle
                .update(&mut visual, |view, _, _| {
                    let rows = &view.data().unwrap().speakers;
                    assert_eq!(
                        rows.iter()
                            .find(|row| row.id == sid(3))
                            .unwrap()
                            .label_in(locale),
                        me
                    );
                })
                .unwrap();
            assert_eq!(
                transcript.lines().next().unwrap(),
                format!("[00:00:05] {label}: line 1")
            );
        }
    }

    #[gpui::test]
    fn activity_controls_open_the_selected_interval_on_the_recording_clock(
        cx: &mut TestAppContext,
    ) {
        use broscribe_readers::{ActivityMethod, ActivitySignal, evidence::ActivityEvidence};
        let (view, visual, _app, _lib, _s, _dir) = open_edited_rooted(cx, |meeting, _| {
            meeting.segments[2].start = 14.;
            meeting.segments[2].speaker = Some(sid(1));
            // A later start on the other track wins ordinary time-only navigation.
            let mut overlap = meeting.segments[1].clone();
            overlap.id = 4;
            overlap.start = 14.5;
            overlap.end = 15.8;
            overlap.track = "mic".into();
            meeting.segments.push(overlap);
        });
        view.update(visual, |view, cx| {
            view.data.as_mut().unwrap().activity.insert(
                sid(1),
                ActivityEvidence {
                    cues: [(
                        ActivitySignal::Active,
                        [ActivityMethod::Accessibility].into(),
                    )]
                    .into(),
                    overlap_s: 2.,
                    ranges: vec![[5., 6.], [15.2, 16.2]],
                    applied_lag_s: 1.5,
                },
            );
            view.transcript_cursor = Some(3);
            view.scrub = Some(5.);
            view.playback.finished = true;
            view.set_tab(MeetingTab::Speakers, cx);
            cx.notify();
        });
        visual.run_until_parked();
        click_meeting_control(visual, "activity-next-1");
        click_meeting_control(visual, "activity-open-1");
        view.update_in(visual, |view, window, cx| {
            assert_eq!(view.tab(), MeetingTab::Transcript);
            assert_eq!(view.playback.position_s, 15.2);
            assert!(view.scrub.is_none());
            assert!(!view.playback.finished);
            assert_eq!(view.active_transcript_row(), view.transcript_row(2));
            assert_eq!(line_at(&view.data.as_ref().unwrap().lines, 15.2), Some(3));
            assert_eq!(view.playback.current_line, Some(2));
            let data = view.data.clone().unwrap();
            view.apply_load(view.load_generation, Ok(data), window, cx);
            assert_eq!(view.playback.current_line, Some(2));
            view.set_position(15.3, true, window, cx);
            assert_eq!(view.playback.current_line, Some(2));
            view.play_from(14.5, window, cx);
            assert!(view.playback.activity_line.is_none());
            view.open_transcript_time(15.2, Some(sid(1)), window, cx);
            view.seek(15.3, window, cx);
            assert_eq!(view.playback.current_line, Some(3));
        });
    }

    #[gpui::test]
    fn a_time_opens_the_transcript_there_without_choosing_a_line(cx: &mut TestAppContext) {
        let (view, visual, ..) = open_edited_rooted(cx, |_, _| {});
        view.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Overview, cx);
            view.open_transcript_time(11., None, window, cx);
            assert_eq!(view.tab(), MeetingTab::Transcript);
            assert_eq!(view.playback.position_s, 11.);
            assert_eq!(view.playback.current_line, Some(1));
            assert_eq!(view.transcript_cursor, None);
            assert_eq!(view.focused_transcript_row(window), None);
            // While the meeting is still being read, the time waits.
            let data = view.data.take();
            view.open_transcript_time(5., None, window, cx);
            assert_eq!(view.pending_time, Some((5., None)));
            view.data = data;
        });
    }

    #[gpui::test]
    fn a_turn_too_long_for_an_action_leaves_its_text_empty(cx: &mut TestAppContext) {
        use broscribe_core::manual_actions::MAX_TEXT;
        let (view, visual, app, ..) = open_edited_rooted(cx, |m, _| {
            m.segments[0].text = "a".repeat(MAX_TEXT);
            m.segments[1].text = "a".repeat(MAX_TEXT + 1);
        });
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let events = seen.clone();
        let _events = visual.update(|_, cx| {
            cx.subscribe(&app, move |_, event: &crate::state::AppEvent, _| {
                if let crate::state::AppEvent::NewMeetingAction { line, .. } = event {
                    events.borrow_mut().push(line.clone().unwrap());
                }
            })
        });
        for ix in 0..2 {
            view.update(visual, |view, cx| view.new_line_action(ix, cx));
        }
        let lines = seen.borrow();
        assert_eq!(lines[0].text.len(), MAX_TEXT);
        assert!(lines[1].text.is_empty() && lines[1].start > lines[0].start);
    }

    #[gpui::test]
    fn saved_transcript_menu_copy_and_scope_share_the_selected_line(cx: &mut TestAppContext) {
        use gpui::component::input::Copy;
        let (handle, _, _, _, _dir) = open_edited(cx, header_meeting);
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, window, cx| {
                let keys = crate::ui::keymap::key_bindings_for(
                    broscribe_platform::HostPlatform::Windows,
                    cx,
                );
                cx.bind_keys(keys);
                view.select_transcript_row(1, window, cx);
            })
            .unwrap();
        visual.simulate_keystrokes("shift-f10");
        let commands = |visual: &mut gpui::VisualTestContext| {
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .nodes
                .into_iter()
                .filter(|node| node.role == "MenuItem" && !node.name.is_empty())
                .map(|node| node.name)
                .collect::<Vec<_>>()
        };
        let expected = [
            "Name speaker…",
            "Name this line only…",
            "Use Voice 2's name again",
            "Edit text…",
            "Merge with next line",
            "Split line…",
            "Create action…",
            "Add bookmark",
            "Show only lines by Ana Silva",
            "Copy line",
        ];
        assert_eq!(commands(&mut visual), expected);
        visual.update(|window, cx| {
            use gpui::AsKeystroke as _;
            let keys = window.highest_precedence_binding_for_action(&Copy).unwrap();
            let key = gpui::component::kbd::Kbd::format(keys.keystrokes()[0].as_keystroke());
            window.draw(cx).clear(cx);
            assert!(
                gpui::base::test_support::texts(window)
                    .iter()
                    .any(|text| text.text() == key)
            );
        });
        visual.simulate_keystrokes("escape");
        let row = meeting_control_bounds(&mut visual, "line-item-1").center();
        visual.simulate_mouse_down(row, gpui::MouseButton::Right, Default::default());
        assert_eq!(commands(&mut visual), expected);
        visual.simulate_keystrokes("escape");
        handle
            .update(&mut visual, |view, window, cx| {
                assert!(view.transcript_rows[1].is_focused(window));
                window.dispatch_action(Box::new(Copy), cx);
            })
            .unwrap();
        assert_eq!(
            visual.read_from_clipboard().unwrap().text().unwrap(),
            "0:10 Ana Silva: line 2"
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("transcript-copy-status")).1,
            "Ligne copiée."
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        handle
            .update(&mut visual, |view, _, cx| view.copy_transcript(cx))
            .unwrap();
        assert!(
            visual
                .read_from_clipboard()
                .unwrap()
                .text()
                .unwrap()
                .contains("[00:00:10] Ana Silva: line 2")
        );
        visual.simulate_keystrokes("n");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("line-scope-1")),
            ("RadioGroup", "Name which lines")
        );
        assert!(
            tree.nodes.iter().any(|node| {
                node.name == "All of Voice 2's lines · BroScribe learns this voice"
            })
        );
        assert!(tree.nodes.iter().any(|node| node.name == "Only this line"));
        tree.assert_button_label("person-picker-cancel", "Cancel");
        handle
            .update(&mut visual, |view, window, cx| {
                assert!(view.picker().unwrap().read(cx).search_focused(window, cx));
                assert_eq!(view.naming_scope(), Some(NamingScope::SpeakerLines));
            })
            .unwrap();
        visual.update(|window, cx| {
            window.focus_prev(cx);
            window.focus_prev(cx);
            window.draw(cx).clear(cx);
        });
        visual.simulate_keystrokes("right");
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.naming_scope(), Some(NamingScope::ThisLine));
            })
            .unwrap();
        // The scope control and the Cancel button share the top of this panel.
        click_meeting_control(&mut visual, "person-picker-cancel");
        handle
            .update(&mut visual, |view, window, _| {
                assert!(view.picker().is_none());
                assert!(view.transcript_rows[1].is_focused(window));
            })
            .unwrap();
    }

    fn reference_audio(path: &Path, meeting: &mut Meeting, fixture: &Synthetic) {
        with_recording(meeting, fixture);
        let rec = meeting.recording.as_mut().unwrap();
        rec.handling = Handling::Reference;
        rec.path = path.to_path_buf();
        rec.sha256 = broscribe_core::schema::sha256_hex(b"synthetic");
    }

    pub(super) fn click_meeting_control(visual: &mut gpui::VisualTestContext, id: &str) {
        kit::dialog_gate::click(visual, id, Role::Button);
    }

    pub(super) fn meeting_control_bounds(
        visual: &mut gpui::VisualTestContext,
        id: &str,
    ) -> gpui::Bounds<gpui::Pixels> {
        visual.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing {id} bounds"))
                .bounds()
        })
    }

    /// Opens the text editor of `line` and types `text` over its words.
    pub(super) fn type_in_line(
        meeting: &Entity<MeetingView>,
        visual: &mut gpui::VisualTestContext,
        line: usize,
        text: &str,
    ) {
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(line, window, cx);
            let input = view.text_edit_textarea();
            input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        });
    }

    pub(super) fn menu_item(
        visual: &mut gpui::VisualTestContext,
        label: &str,
    ) -> gpui::Bounds<gpui::Pixels> {
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.role() == Some(Role::MenuItem) && node.label() == Some(label))
                .unwrap_or_else(|| panic!("no command {label:?}"))
                .bounds()
        })
    }

    fn focus_meeting_control(visual: &mut gpui::VisualTestContext, id: &str) {
        visual.update(|window, cx| {
            for _ in 0..48 {
                window.focus_next(cx);
                window.draw(cx).clear(cx);
                if gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                            && node.focused() == Some(true)
                    })
                {
                    return;
                }
            }
            panic!("{id} was never focused");
        });
    }

    #[gpui::test]
    fn who_spoke_controls_fit_the_about_card_at_both_text_sizes(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;

        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (_, app, _, _, _dir) = open_edited(cx, |meeting, fixture| {
            reference_audio(&path, meeting, fixture);
            for speaker in &mut meeting.speakers {
                speaker.talk_s = 10.;
            }
            meeting.segments.extend([1, 2].map(|n| {
                Segment::new(
                    n + 4,
                    "t0",
                    Some(sid(n)),
                    20. + f64::from(n) * 4.,
                    22. + f64::from(n) * 4.,
                    format!("Synthetic sample {n}"),
                )
            }));
        });
        let (shell, window) =
            meeting_test_shell(cx, app.clone(), gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            app.update(&mut visual, |state, cx| {
                let mut config = state.config().clone();
                config.appearance.reading_size = size;
                state.set_config(config, cx);
            });
            visual.update(|window, cx| {
                let keys = crate::ui::keymap::key_bindings(cx);
                cx.bind_keys(keys);
                view.update(cx, |view, cx| {
                    view.set_tab(MeetingTab::Speakers, cx);
                    view.reveal_about(about::Section::Speakers);
                    view.selected_speaker = Some(sid(1));
                    view.speaker_list_focus.focus(window, cx);
                });
            });
            visual.run_until_parked();
            visual.update(crate::ui::a11y_tree::draw_and_read);
            let card = visual.debug_bounds("meeting-rail").unwrap();
            visual.update(|window, _| {
                assert_eq!(window.rem_size(), gpui::Pixels::from(16_u32) * size.scale());
                let snapshots = gpui::base::test_support::snapshots(window);
                let controls: Vec<_> = snapshots
                    .iter()
                    .filter(|node| {
                        node.role() == Some(Role::Button)
                            && node.path().contains(&ElementId::from("speakers-scroll"))
                    })
                    .collect();
                for id in [
                    "speakers-identify",
                    "sample-play-speaker-S1",
                    "sample-previous-speaker-S1",
                    "sample-next-speaker-S1",
                    "speaker-accept-2",
                ] {
                    assert!(
                        controls.iter().any(|node| {
                            node.path()
                                .last()
                                .is_some_and(|part| part.to_string() == id)
                        }),
                        "{size:?}: {id}"
                    );
                }
                for node in controls {
                    let control = node.bounds();
                    assert!(
                        control.left() >= card.left() && control.right() <= card.right(),
                        "{size:?}: {:?} {control:?} is outside {card:?}",
                        node.path().last()
                    );
                }
            });
        }
    }

    #[gpui::test]
    fn who_spoke_and_the_notice_share_voice_review_placement(cx: &mut TestAppContext) {
        let (window, _, _, _, _dir) = open_edited(cx, |meeting, _| {
            meeting.speakers[0].talk_s = 20.;
            meeting.speakers[2].talk_s = 0.5;
            for segment in &mut meeting.segments {
                if segment.speaker == Some(sid(3)) {
                    segment.end = segment.start + 0.5;
                }
            }
        });
        speakers_tab(&window, cx);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-voices-to-name")).1,
            "2 speakers to check"
        );
        assert_eq!(
            tree.read(tree.find("speakers-count")).1,
            "3 speakers · 2 need a decision · 1 too short to tell"
        );
        let voice = tree.read(tree.find("speaker-1")).1;
        assert!(voice.starts_with("Voice 1"), "{voice}");

        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-voices-to-name")).1,
            "2 intervenants à vérifier"
        );
        tree.assert_button_label("meeting-name-voices", "Nommer les voix");
        assert!(tree.read(tree.find("speaker-1")).1.starts_with("Voix 1"));
    }

    #[gpui::test]
    fn voice_notice_explains_a_failed_review_read_and_retries(cx: &mut TestAppContext) {
        let (window, _, lib, synthetic, _dir) = open_edited(cx, |meeting, _| {
            meeting.speakers[0].talk_s = 20.;
        });
        let path = Index::path(lib.root());
        let backup = path.with_extension("test-backup");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::write(&path, b"synthetic unreadable index").unwrap();
        let meeting = lib.load_meeting(&synthetic.meeting).unwrap();
        assert!(ops::meeting_voice_review(&lib, &Config::default(), &meeting).is_err());
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();

        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("meeting-title")).1, "Synthetic sync");
        let (role, words) = tree.read(tree.find("meeting-voices-read-failed"));
        assert_eq!(role, "Alert");
        assert!(
            words.starts_with("Couldn't check which voices need names."),
            "{words}"
        );
        tree.assert_button_label("meeting-voices-retry", "Try again");
        assert!(tree.all("meeting-voices-to-name").is_empty());

        std::fs::remove_file(&path).unwrap();
        std::fs::rename(backup, path).unwrap();
        click_meeting_control(&mut visual, "meeting-voices-retry");
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("meeting-voices-read-failed").is_empty());
        tree.assert_button_label("meeting-name-voices", "Name voices");
    }

    #[gpui::test]
    fn voice_notice_keeps_suggestions_and_uses_the_review_short_voice_rule(
        cx: &mut TestAppContext,
    ) {
        let (window, app, lib, synthetic, _dir) = open_edited(cx, |meeting, _| {
            for speaker in &mut meeting.speakers {
                speaker.talk_s = 0.25;
            }
        });
        let review = ops::configured_review_queue(&lib, &Config::default()).unwrap();
        let short: Vec<_> = review
            .entries
            .iter()
            .filter(|entry| entry.too_short)
            .collect();
        assert_eq!(short.len(), 2);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-voices-to-name")),
            ("Note", "1 speaker to check")
        );
        click_meeting_control(&mut visual, "meeting-name-voices");
        window
            .update(&mut visual, |view, _, _| {
                assert!(matches!(
                    view.naming.as_ref().map(|session| &session.target),
                    Some(NamingTarget::Speaker(id)) if *id == sid(2)
                ));
            })
            .unwrap();
        // It stays open when the window narrows.
        visual.simulate_resize(gpui::size(px(800.), px(900.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);
        window
            .update(&mut visual, |view, _, _| {
                assert!(view.stacked && view.shown_wide && view.naming.is_some());
            })
            .unwrap();
        visual.simulate_keystrokes("escape");

        app.update(&mut visual, |state, cx| {
            let mut config = state.config().clone();
            config.set_review_min_speech_s(0.0).unwrap();
            state.set_config(config, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-voices-to-name")),
            ("Note", "3 speakers to check")
        );
        click_meeting_control(&mut visual, "meeting-name-voices");
        assert_eq!(
            app.read_with(&visual, |state, _| state.route().clone()),
            Route::Identify {
                meeting: Some(synthetic.meeting)
            }
        );
    }

    #[gpui::test]
    fn participant_chip_tabs_and_opens_the_person_with_return(cx: &mut TestAppContext) {
        let (_, app, _, synthetic, _dir) = open_edited(cx, |meeting, synthetic| {
            meeting.speakers[0].assignment = Assignment::Confirmed;
            meeting.speakers[0].person_id = Some(synthetic.ana.clone());
        });
        let (shell, window) = meeting_test_shell(cx, app.clone(), gpui::size(px(1100.), px(650.)));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        visual.update(|window, cx| {
            window.activate_window();
            let detail_focus = view.read(cx).detail_focus.clone();
            detail_focus.focus(window, cx);
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("participant-0")),
            ("Button", "Open Ana Silva in People")
        );
        let focus = view.read_with(&visual, |view, _| {
            view.participant_focus[&synthetic.ana].clone()
        });
        for _ in 0..48 {
            if visual.update(|window, _| focus.is_focused(window)) {
                break;
            }
            visual.simulate_keystrokes("tab");
        }
        assert!(visual.update(|window, _| focus.is_focused(window)));
        press_key(&mut visual, "enter");
        visual.run_until_parked();
        assert_eq!(
            app.read_with(&visual, |state, _| state.route().clone()),
            Route::People {
                person: Some(synthetic.ana)
            }
        );
    }

    #[gpui::test]
    fn meeting_sections_stack_transcript_first_and_are_keyboard_accessible_at_largest(
        cx: &mut TestAppContext,
    ) {
        let (handle, _, _, _, _dir) = open_edited(cx, |_, _| {});
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(1440_u32.into(), 900_u32.into()));
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let rail = visual.debug_bounds("meeting-rail").unwrap();
        let transcript = visual.debug_bounds("meeting-transcript-card").unwrap();
        assert!(transcript.right() <= rail.left());

        visual.update(|window, _| window.set_rem_size(px(32.)));
        kit::dialog_gate::draw(&mut visual);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("meeting-tabs")), ("TabList", "Meeting"));
        assert_eq!(tree.read(tree.find("tab-3")).0, "Tab");
        handle
            .update(&mut visual, |view, window, cx| {
                for tab in [
                    MeetingTab::Notes,
                    MeetingTab::Speakers,
                    MeetingTab::Overview,
                ] {
                    view.cycle_tab(true, window, cx);
                    assert_eq!(view.tab, tab);
                }
                view.cycle_tab(false, window, cx);
                assert_eq!(view.tab, MeetingTab::Speakers);
                view.cycle_tab(true, window, cx);
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-about")),
            ("Region", "About this meeting")
        );
        assert_eq!(tree.read(tree.find("about-summary")).0, "Button");
        handle
            .update(&mut visual, |view, _, _| {
                assert!(view.stacked);
                assert_eq!(
                    view.transcript_list.item_count(),
                    view.transcript_entries.len() + 1
                );
                assert_eq!(view.primary_tab, MeetingTab::Overview);
            })
            .unwrap();
    }

    #[gpui::test]
    fn playback_speed_and_timeline_share_the_toolbar_at_largest(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("invented.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (_, app, _, _, _dir) = open_edited(cx, |meeting, fixture| {
            reference_audio(&path, meeting, fixture);
        });
        use broscribe_core::config::ReadingSize;
        let (shell, window) = meeting_test_shell(cx, app.clone(), gpui::size(px(1120.), px(720.)));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        for (size, width, height) in [
            (ReadingSize::Standard, 1440_u32, 900_u32),
            (ReadingSize::Largest, 1440, 900),
            (ReadingSize::Largest, 1120, 720),
            (ReadingSize::Largest, 880, 720),
        ] {
            app.update(&mut visual, |state, cx| {
                let mut config = state.config().clone();
                config.appearance.reading_size = size;
                state.set_config(config, cx);
            });
            visual.simulate_resize(gpui::size(width.into(), height.into()));
            for locale in Locale::ALL {
                for (playing, action) in [
                    (false, Key::MenuMeetingPlay),
                    (true, Key::MeetingPlaybackPause),
                ] {
                    view.update(&mut visual, |view, cx| {
                        view.playback.playing = playing;
                        cx.notify();
                    });
                    visual.update(|_, cx| i18n::apply_locale(locale, cx));
                    visual.run_until_parked();
                    kit::dialog_gate::draw(&mut visual);
                    let clock = visual.debug_bounds("playback-position").unwrap();
                    visual.update(|window, _| {
                        assert_eq!(window.rem_size(), gpui::Pixels::from(16_u32) * size.scale());
                        let nodes = gpui::base::test_support::snapshots(window);
                        let bounds = |label| {
                            nodes
                                .iter()
                                .find(|node| node.label() == Some(label))
                                .unwrap_or_else(|| panic!("{label} was not laid out"))
                                .bounds()
                        };
                        let speed = bounds(i18n::t_in(locale, Key::MeetingPlaybackSpeed));
                        let slider = bounds(i18n::t_in(locale, Key::MeetingPlaybackPosition));
                        let play = bounds(i18n::t_in(locale, action));
                        assert!(play.right() <= slider.left(), "{play:?}, {slider:?}");
                        assert!(slider.right() <= clock.left(), "{slider:?}, {clock:?}");
                        assert!(
                            clock.right() <= speed.left(),
                            "{locale:?} {playing} {width} {clock:?}, {speed:?}"
                        );
                        assert!(
                            speed.top() <= slider.center().y && slider.center().y <= speed.bottom()
                        );
                    });
                }
            }
        }
    }

    #[gpui::test]
    fn meeting_header_more_transport_and_participants_fit_actual_width(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (_, app, _, fixture, _dir) = open_edited(cx, |m, s| {
            reference_audio(&path, m, s);
            m.bookmarks.push(broscribe_core::schema::Bookmark {
                at_s: 5.,
                label: Some("Synthetic cue".into()),
            });
            m.participants = (0..8)
                .map(|ix| Participant {
                    name: Some(format!("Person Example {ix}")),
                    person_id: (ix == 0).then(|| s.ana.clone()),
                    ..Default::default()
                })
                .collect();
        });
        let (shell, window) = meeting_test_shell(cx, app.clone(), gpui::size(px(1400.), px(800.)));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let header = tree.subtree(tree.find("meeting-header"));
        assert!(!header.contains(&tree.find("playback-bar")));
        assert!(
            tree.subtree(tree.find("meeting-transcript-card"))
                .contains(&tree.find("playback-bar"))
        );
        assert!(header.contains(&tree.find("export-open")));
        assert_eq!(tree.all("playback-bar").len(), 1);
        let more = tree.assert_button_label("participants-more", "+2 more");
        assert_eq!(more.description, "Show 2 more participants");
        for (id, help) in [
            ("playback-back", "Back 15 seconds"),
            ("playback-forward", "Forward 15 seconds"),
        ] {
            assert_eq!(tree.assert_button_label(id, "15 s").description, help);
        }
        visual.update(|window, cx| {
            let keys = crate::ui::keymap::key_bindings(cx);
            cx.bind_keys(keys);
            view.update(cx, |view, cx| {
                view.set_tab(MeetingTab::Overview, cx);
                view.detail_focus.focus(window, cx);
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let marker = tree.assert_button_label("overview-marker-0", "0:05");
            assert_eq!(marker.description, "Play from 5 seconds");
            assert_eq!(
                tree.read(tree.find("about-marker-0")),
                ("Note", "Bookmark · 5 seconds · Synthetic cue"),
            );
        });
        visual.simulate_keystrokes("secondary-f");
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert_eq!(view.tab, MeetingTab::Transcript);
            assert!(view.find_open && view.find_input.focus_handle(cx).is_focused(window));
            assert!(!view.playback.playing);
        });
        visual.simulate_keystrokes("escape");
        click_meeting_control(&mut visual, "meeting-more");
        let menu = |visual: &mut gpui::VisualTestContext| {
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .nodes
                .into_iter()
                .filter(|node| node.role == "MenuItem" && !node.name.is_empty())
                .map(|node| node.name)
                .collect::<Vec<_>>()
        };
        let reveal = crate::i18n::reveal_recording_in(
            crate::i18n::Locale::EnUs,
            NativePlatform::host_platform(),
        );
        assert_eq!(
            menu(&mut visual),
            [
                "Rename",
                "Change date…",
                "Copy transcript",
                "Transcribe again…",
                "When the recording is deleted",
                reveal,
                "Keyboard shortcuts",
                "Delete meeting"
            ]
        );
        visual.simulate_keystrokes("escape");
        // At the largest supported text size, a pane wider than 640 px
        // can still need the compact header.
        visual.simulate_resize(gpui::size(px(880.), px(1000.)));
        let reading_size = |app: &mut AppState, size, cx: &mut Context<AppState>| {
            let mut config = app.config().clone();
            config.appearance.reading_size = size;
            app.set_config(config, cx);
        };
        use broscribe_core::config::ReadingSize;
        app.update(&mut visual, |app, cx| {
            reading_size(app, ReadingSize::Largest, cx)
        });
        visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("export-open").is_empty());
        assert!(tree.all("playback-back").is_empty() && tree.all("playback-forward").is_empty());
        let more = tree.assert_button_label("participants-more", "+5 more");
        assert_eq!(more.description, "Show 5 more participants");
        // The French retention explanation is wider than the narrow header
        // at Largest and must wrap inside it.
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        visual.run_until_parked();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        let header = visual.debug_bounds("meeting-header").unwrap();
        let retention = visual
            .debug_bounds("meeting-recording-retention-label")
            .unwrap();
        let padding = visual.update(|window, _| kit::SPACE_4.to_pixels(window.rem_size()));
        assert!(
            retention.right() <= header.right() - padding,
            "{retention:?}, {header:?}"
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        app.update(&mut visual, |app, cx| {
            reading_size(app, ReadingSize::Standard, cx)
        });
        visual.simulate_resize(gpui::size(px(630.), px(800.)));
        visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.run_until_parked();
        click_meeting_control(&mut visual, "meeting-more");
        assert_eq!(
            menu(&mut visual).first().map(String::as_str),
            Some("Export…")
        );
        visual.simulate_keystrokes("end enter");
        visual.run_until_parked();
        assert!(view.read_with(&visual, |view, _| view.delete_prompt().is_some()));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        click_meeting_control(&mut visual, "participants-more");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("participant-7")),
            ("Label", "Person Example 7")
        );
        click_meeting_control(&mut visual, "participant-0");
        assert_eq!(
            app.read_with(&visual, |state, _| state.route().clone()),
            Route::People {
                person: Some(fixture.ana.clone())
            }
        );
        assert!(
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .nodes
                .iter()
                .any(|node| node.role == "Heading" && node.name == "Ana Silva")
        );
        click_meeting_control(&mut visual, "history-back");
        assert_eq!(
            app.read_with(&visual, |state, _| state.route().clone()),
            Route::meeting(fixture.meeting)
        );
    }

    /// Round 16 (focus part 6): the toolkit's menus were read as "menu"
    /// with no name, their separator as a command with no name, and no
    /// command said where it stood. The meeting's More menu is named for
    /// its trigger, counts its commands from 0 and separates its groups
    /// with a separator. The keys move as the design's menus do: End
    /// reaches the last command; Escape, and Tab, close the menu and
    /// return to the trigger.
    #[gpui::test]
    fn r18_meeting_more_explains_active_processing_with_playable_audio(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (_, app, _, _, _dir) = open_edited(cx, |meeting, fixture| {
            reference_audio(&path, meeting, fixture)
        });
        let (shell, window) =
            meeting_test_shell(cx, app, gpui::size(1400_u32.into(), 900_u32.into()));
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        visual.update(|_, cx| {
            let meeting = shell.read(cx).meeting_view().unwrap().clone();
            meeting.update(cx, |meeting, cx| {
                let data = meeting.data.as_mut().unwrap();
                assert!(matches!(data.audio, AudioSource::Available { .. }));
                data.processing_job = Some(header::HeaderJob::Running);
                meeting.edit_status.insert(
                    EditTarget::Processing,
                    Notice::Done(Key::MeetingReprocessQueued),
                );
                cx.notify();
            });
        });
        click_meeting_control(&mut visual, "meeting-more");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.all("meeting-transcription-write").len(), 1);
        let item = tree
            .nodes
            .iter()
            .find(|node| node.name == "Transcribe again…")
            .unwrap();
        assert_eq!(item.description, "This meeting is being processed");
    }

    #[gpui::test]
    fn r16_meeting_more_menu_is_named_counted_and_separated(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (_, app, _, _fixture, _dir) = open_edited(cx, |m, s| {
            reference_audio(&path, m, s);
            m.enrichment = Some(
                serde_json::from_value(serde_json::json!({
                    "provider": "synthetic",
                    "created_at": "2026-11-15T00:00:00Z",
                    "summary": "Synthetic summary"
                }))
                .unwrap(),
            );
        });
        let (shell, window) = meeting_test_shell(cx, app, gpui::size(px(1400.), px(800.)));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        visual.update(|window, cx| {
            let keys = crate::ui::keymap::key_bindings(cx);
            cx.bind_keys(keys);
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let trigger = view.read_with(&visual, |view, _| view.delete_focus.clone());
        let reveal = crate::i18n::reveal_recording_in(
            crate::i18n::Locale::EnUs,
            NativePlatform::host_platform(),
        );
        let commands = [
            "Rename",
            "Change date…",
            "Copy transcript",
            "Copy summary",
            "Transcribe again…",
            "When the recording is deleted",
            reveal,
            "Keyboard shortcuts",
            "Delete meeting",
        ];
        click_meeting_control(&mut visual, "meeting-more");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.assert_menu("More meeting actions"), commands);
        visual.update(|window, cx| {
            let host = NativePlatform::host_platform();
            let delete = crate::ui::keymap::shortcuts(host)
                .into_iter()
                .find(|row| row.action.partial_eq(&crate::menu::DeleteMeeting))
                .unwrap()
                .keystroke(cx)
                .unwrap();
            let key = gpui::component::kbd::Kbd::format(&delete);
            assert!(
                gpui::base::test_support::texts(window)
                    .iter()
                    .any(|text| text.text() == key)
            );
        });
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.role == "Splitter")
                .count(),
            3,
            "{tree:?}"
        );
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree.nodes.iter().any(|node| node.role == "Menu"),
                "{tree:?}"
            );
            assert!(trigger.is_focused(window), "Escape returns to the trigger");
        });
        // By keyboard: Enter on the trigger opens it; Tab closes it and
        // stays on the trigger.
        press_key(&mut visual, "enter");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.assert_menu("More meeting actions"), commands);
        });
        visual.simulate_keystrokes("tab");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(!tree.nodes.iter().any(|node| node.role == "Menu"));
            assert!(
                trigger.is_focused(window),
                "Tab closes the menu on its trigger"
            );
        });
        press_key(&mut visual, "enter");
        visual.simulate_keystrokes("end up enter");
        visual.run_until_parked();
        let shortcuts = visual.update(crate::ui::a11y_tree::draw_and_read);
        for label in [
            "Keyboard shortcuts on a meeting",
            "Move between lines",
            "Copy the line",
        ] {
            assert!(shortcuts.nodes.iter().any(|node| node.name == label));
        }
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        press_key(&mut visual, "enter");
        visual.simulate_keystrokes("end enter");
        visual.run_until_parked();
        assert!(view.read_with(&visual, |view, _| view.delete_prompt().is_some()));
    }

    #[gpui::test]
    fn meeting_header_facts_effective_tags_and_remove_follow_library_files(
        cx: &mut TestAppContext,
    ) {
        let (handle, _, lib, fixture, _dir) = open_edited(cx, |m, _| {
            m.app = Some("zoom".into());
            m.duration_s = 4355.;
            m.source = Source::Recording;
            m.tags = vec!["manual".into(), "shared".into()];
            m.tags_removed = vec!["hidden".into()];
            m.enrichment = Some(serde_json::from_value(json!({
                "provider": "fake", "created_at": "2026-11-15T00:00:00Z", "summary": "Synthetic.",
                "tags": ["hidden", "suggested", "shared"],
            })).unwrap());
            m.languages = [("en", 0., 10.), ("pt-BR", 10., 20.), ("en", 20., 30.)]
                .into_iter()
                .map(
                    |(lang, from_s, to_s)| broscribe_core::schema::LanguageSpan {
                        lang: lang.into(),
                        from_s,
                        to_s,
                    },
                )
                .collect();
            m.language_effective = Some("en".into());
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let facts = tree.read(tree.find("meeting-facts")).1;
        for word in [
            "local time",
            "1 hour",
            "Zoom",
            "Recorded",
            "No recording",
            "English",
            "Portuguese (Brazil)",
        ] {
            assert!(facts.contains(word), "{facts}");
        }
        assert_eq!(facts.matches("English").count(), 1);
        assert_eq!(
            tree.read(tree.find("meeting-detected-language")),
            ("Label", "Detected language: English")
        );
        assert!(tree.all("audio-none").is_empty());
        let names: Vec<_> = tree
            .nodes
            .iter()
            .filter(|node| node.name.starts_with("Tag: "))
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(names, ["Tag: manual", "Tag: shared", "Tag: suggested"]);
        let remove = tree
            .nodes
            .iter()
            .find(|node| node.name == "Remove tag suggested")
            .unwrap();
        assert_eq!(remove.role, "Button");
        let id = remove.element_id.clone().unwrap();
        let id = match id.as_str() {
            "tag-remove-2" => "tag-remove-2",
            other => panic!("unexpected chip order {other}"),
        };
        let bounds = meeting_control_bounds(&mut visual, id);
        assert!(
            bounds.size.width <= px(24.) && bounds.size.height <= px(24.),
            "{bounds:?}"
        );
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
            cx.bind_keys(keys);
        });
        focus_meeting_control(&mut visual, id);
        visual.simulate_keystrokes("delete");
        visual.run_until_parked();
        let saved = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(saved.effective_tags(), ["manual", "shared"]);
        assert!(saved.tags_removed.contains(&"suggested".to_owned()));
        let after = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            after
                .nodes
                .iter()
                .all(|node| node.name != "Remove tag suggested")
        );
    }

    /// A job run by another process: only the queue knows its percent.
    struct Elsewhere {
        lease: broscribe_core::queue::LeaseHandle,
        stored: std::sync::mpsc::Receiver<u8>,
        _listener: broscribe_core::queue::StoredPercents,
    }

    impl Elsewhere {
        fn run(lib: &Library, job: &broscribe_core::queue::JobId) -> Self {
            let queue = Queue::open(lib.root())
                .unwrap()
                .with_heartbeat(Duration::from_millis(5));
            let lease = queue
                .claim(lib, job, &*NativePlatform::process_probe())
                .unwrap()
                .unwrap();
            let (sender, stored) = std::sync::mpsc::channel();
            let listener = std::sync::Arc::new(sender);
            lease.report_to(&listener);
            Self {
                lease,
                stored,
                _listener: listener,
            }
        }

        fn store(&self, percent: u8) {
            self.lease.advance(percent);
            let stored = self.stored.recv_timeout(Duration::from_secs(10));
            assert_eq!(stored, Ok(percent));
        }
    }

    #[gpui::test]
    fn an_open_draft_shows_the_percent_of_its_final_pass(cx: &mut TestAppContext) {
        let session = "s-20260109-120000-beef";
        let (handle, app, lib, _, _dir) = open_edited(cx, |m, _| {
            m.source = broscribe_core::schema::Source::Recording;
            m.source_id = Some(format!("recording:{session}"));
            m.processing.status = ProcessingStatus::Provisional;
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        // While the session still records, its own row is not the draft's job.
        use crate::jobs::activity::{ActiveRecordingSnapshot, DaemonActivitySnapshot};
        let feed = app.read_with(&visual, |app, _| app.activity().clone());
        let recording = DaemonActivitySnapshot {
            active: Some(ActiveRecordingSnapshot {
                session_id: session.into(),
                title: None,
                paused: false,
                started_at: Default::default(),
            }),
            ..Default::default()
        };
        for snapshot in [recording, DaemonActivitySnapshot::default()] {
            feed.update(&mut visual, |feed, cx| {
                feed.authorize_daemon_for_tests(snapshot, cx);
            });
            handle
                .update(&mut visual, |view, _, cx| {
                    assert!(view.job_display(cx).processing.is_none());
                })
                .unwrap();
        }
        let job = lib
            .write(|tx| {
                Queue::open(lib.root())?.enqueue(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session, "journal_dir": "synthetic"}),
                )
            })
            .unwrap();
        let final_pass = Elsewhere::run(&lib, &job);
        final_pass.store(42);
        app.update(&mut visual, |app, cx| app.refresh_activity(cx));
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, _, _| {
                let data = view.data.as_ref().unwrap();
                assert_eq!(data.processing_job, Some(header::HeaderJob::Running));
                assert!(view.transcribe_again_unavailable(data).is_some());
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        for (id, expected) in [
            (
                "meeting-processing",
                (
                    "Status",
                    "Draft transcript · the final transcript replaces it when it’s ready",
                ),
            ),
            (
                "meeting-processing-percent",
                ("Label", "Transcribing · 42%"),
            ),
        ] {
            assert_eq!(tree.read(tree.find(id)), expected);
        }

        // Opened while the pass runs, the page also notices that it failed.
        handle
            .update(&mut visual, |view, window, cx| {
                view.job_display = header::JobDisplay::default();
                view.reload(window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        final_pass.lease.fail_terminal(&lib, "synthetic").unwrap();
        final_pass.lease.release(&lib).unwrap();
        app.update(&mut visual, |app, cx| app.refresh_activity(cx));
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.data.as_ref().unwrap().processing_job, None);
            })
            .unwrap();
    }

    #[gpui::test]
    fn meeting_header_processing_and_load_states_offer_bound_recovery(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (handle, app, lib, fixture, dir) = open_edited(cx, |m, s| {
            reference_audio(&path, m, s);
            m.processing.status = ProcessingStatus::Failed;
            m.processing.error = Some("decode error: corrupted audio".into());
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        let report = |visual: &mut gpui::VisualTestContext, id: &str| {
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let (role, name) = tree.read(tree.find(id));
            (role.to_owned(), name.to_owned())
        };
        let (role, message) = report(&mut visual, "processing-failed");
        assert_eq!(role, "Alert");
        assert!(
            message.starts_with("Couldn't transcribe this meeting."),
            "{message}"
        );
        assert!(message.len() > "Couldn't transcribe this meeting.".len());
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| {
                queue.enqueue(tx, "synthetic-first", "ahead", json!({}))?;
                queue.enqueue(
                    tx,
                    broscribe_core::queue::REPROCESS_KIND,
                    fixture.meeting.as_str(),
                    json!({"meeting_id": fixture.meeting}),
                )
            })
            .unwrap();
        reply(dir.path(), json!({"queued": true, "job_id": job}));
        click_meeting_control(&mut visual, "processing-retry");
        assert!(calls(dir.path()).iter().any(|call| {
            call.0
                .contains(&format!("reprocess {} --queue", fixture.meeting))
        }));
        assert_eq!(
            report(&mut visual, "meeting-processing").1,
            "Queued · 1 job ahead"
        );
        let elsewhere = Elsewhere::run(&lib, &job);
        elsewhere.store(42);
        app.update(&mut visual, |app, cx| app.refresh_activity(cx));
        visual.run_until_parked();
        assert_eq!(
            report(&mut visual, "meeting-processing"),
            ("Status".to_owned(), "Transcribing".to_owned()),
            "the announced status must not change with the percentage"
        );
        // Without a library watcher, each event makes the page look again. Its
        // own percent, here of a replaced worker, is never shown.
        for (stored, told) in [(50, 0.7), (61, 0.8)] {
            elsewhere.store(stored);
            let mut batch = crate::jobs::WorkerBatch::default();
            batch.push(crate::jobs::WorkerMsg::Progress(
                crate::jobs::ProgressEvent {
                    event: crate::jobs::ProgressEventKind::Progress,
                    job_id: Some(job.to_string()),
                    kind: Some(broscribe_core::queue::REPROCESS_KIND.into()),
                    meeting_id: Some(fixture.meeting.clone()),
                    fraction: Some(told),
                    failure_attempt: None,
                    message: None,
                    retention_stop: None,
                },
            ));
            app.update(&mut visual, |app, cx| app.apply_worker_batch(batch, cx));
            visual.run_until_parked();
            assert_eq!(
                report(&mut visual, "meeting-processing-percent").1,
                format!("· {stored}%")
            );
        }
        let commands = calls(dir.path()).len();
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            let percent = crate::ui::format::percent_in(locale, 61);
            assert_eq!(
                report(&mut visual, "meeting-processing-percent"),
                ("Label".to_owned(), format!("· {percent}"))
            );
        }
        assert_eq!(calls(dir.path()).len(), commands);
        for (status, expected) in [
            (ProcessingStatus::Analyzed, "Identifying speakers…"),
            (
                ProcessingStatus::Provisional,
                "Draft transcript · the final transcript replaces it when it’s ready",
            ),
        ] {
            let mut meeting = lib.load_meeting(&fixture.meeting).unwrap();
            meeting.processing.status = status;
            lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
            handle
                .update(&mut visual, |view, window, cx| {
                    view.set_tab(MeetingTab::Overview, cx);
                    view.reload(window, cx);
                })
                .unwrap();
            visual.run_until_parked();
            assert_eq!(report(&mut visual, "meeting-processing").1, expected);
        }

        handle
            .update(&mut visual, |view, window, cx| {
                view.apply_load(
                    view.load_generation,
                    Err(Error::Schema("synthetic damaged file".into())),
                    window,
                    cx,
                );
            })
            .unwrap();
        let (role, message) = report(&mut visual, "meeting-status");
        assert_eq!(role, "Alert");
        assert!(message.starts_with("Couldn't open this meeting."));
        click_meeting_control(&mut visual, "meeting-load-retry");
        handle
            .update(&mut visual, |view, window, cx| {
                assert!(view.data.is_some());
                view.apply_load(
                    view.load_generation,
                    Err(Error::NotFound("synthetic".into())),
                    window,
                    cx,
                );
            })
            .unwrap();
        assert_eq!(
            report(&mut visual, "meeting-status"),
            (
                "Status".to_owned(),
                "This meeting no longer exists.".to_owned()
            )
        );
        assert!(
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .all("meeting-load-retry")
                .is_empty()
        );
        click_meeting_control(&mut visual, "meeting-load-back");
        assert_eq!(
            app.read_with(&visual, |app, _| app.route().clone()),
            Route::Meetings
        );
    }

    #[gpui::test]
    fn meeting_header_rechecks_the_missing_reference_and_keeps_deleted_audio_in_facts(
        cx: &mut TestAppContext,
    ) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        let (handle, _, lib, fixture, _dir) = open_edited(cx, |m, s| reference_audio(&path, m, s));
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let (role, alert) = tree.read(tree.find("audio-missing"));
        assert_eq!(role, "Alert");
        assert!(alert.contains("BroScribe expects it at ") && alert.contains("synthetic.m4a"));
        assert_eq!(
            tree.read(tree.find("recording-show-folder")).1,
            crate::i18n::reveal_folder_in(
                crate::i18n::Locale::EnUs,
                NativePlatform::host_platform()
            )
        );
        assert!(tree.all("playback-bar").is_empty());
        std::fs::write(&path, b"synthetic").unwrap();
        click_meeting_control(&mut visual, "recording-check-again");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("audio-missing").is_empty());
        tree.find("playback-bar");
        let mut meeting = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(
            meeting.recording.as_ref().unwrap().state,
            RecordingState::Available
        );
        meeting.recording.as_mut().unwrap().state = RecordingState::Deleted;
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        handle
            .update(&mut visual, |view, window, cx| view.reload(window, cx))
            .unwrap();
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("meeting-facts"))
                .1
                .contains("Audio deleted")
        );
        assert_eq!(
            tree.read(tree.find("audio-deleted-note")),
            ("Note", "The transcript and speakers remain.")
        );
        assert!(tree.all("audio-deleted").is_empty());
    }

    #[gpui::test]
    fn overview_can_mark_a_review_note_checked(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = open_edited(cx, |meeting, _| {
            meeting.set_review_notes(
                ReviewSource::Reprocess,
                ["Check the synthetic timing.".into()],
            );
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, _, cx| {
                view.set_tab(MeetingTab::Overview, cx)
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        click_meeting_control(&mut visual, "check-review-note-0");
        assert!(
            lib.load_meeting(&fixture.meeting)
                .unwrap()
                .review_notes
                .is_empty()
        );
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("check-review-note-0").is_empty());
    }

    #[gpui::test]
    fn speaker_filter_preserves_original_transcript_indices(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |m, _| {
            m.segments = (0..4)
                .map(|i| {
                    broscribe_core::schema::Segment::new(
                        i + 100,
                        "mixed",
                        Some(sid(i % 2 + 1)),
                        f64::from(10 * i),
                        f64::from(10 * i + 5),
                        format!("Synthetic words {}", i + 1),
                    )
                })
                .collect();
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, window, cx| {
                let key = view.data.as_ref().unwrap().lines[1]
                    .person_id
                    .as_ref()
                    .map_or_else(
                        || {
                            view.data.as_ref().unwrap().lines[1]
                                .speaker
                                .unwrap()
                                .to_string()
                        },
                        ToString::to_string,
                    );
                view.set_transcript_speaker(&key, window, cx);
                assert_eq!(view.transcript_line_rows, [None, Some(0), None, Some(1)]);
                view.select_transcript_row(3, window, cx);
                assert_eq!(view.focused_playback_position(window), Some(30.));
            })
            .unwrap();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("transcript-speaker-status"))
                .1
                .contains("Showing 2 of 4 lines · Voice 2")
        );
        click_meeting_control(&mut visual, "transcript-show-all");
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(
                    view.transcript_line_rows,
                    [Some(0), Some(1), Some(2), Some(3)]
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn overlapped_lines_share_one_filter_and_are_copied_with_their_mark(cx: &mut TestAppContext) {
        use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, now, sha256_hex};
        use gpui::component::input::Copy;
        // Voices 1 and 3 each start with an uncertain overlap; line 2 is a
        // corrected one.
        let (handle, _, _, _, _dir) = open_edited(cx, |m, s| {
            header_meeting(m, s);
            for (n, start) in [(0, 20.), (2, 25.)] {
                let mut clean = m.segments[n].clone();
                clean.id = 10 + n as u32;
                (clean.start, clean.end) = (start, start + 3.);
                m.segments.push(clean);
            }
            for segment in &mut m.segments[..3] {
                segment.speech_overlap = vec![[segment.start, segment.end]];
            }
            m.translations.insert(
                "fr".into(),
                TranscriptTranslation {
                    target_lang: "fr".into(),
                    provider: "fixture".into(),
                    destination: None,
                    model: None,
                    translated_at: now(),
                    source_fingerprint: broscribe_core::translation::source_fingerprint(m),
                    segments: m
                        .segments
                        .iter()
                        .map(|s| TranslatedSegment {
                            segment_id: s.id,
                            track: s.track.clone(),
                            start: s.start,
                            end: s.end,
                            source_text_sha256: sha256_hex(s.text.as_bytes()),
                            text: format!("Traduction {}", s.id),
                        })
                        .collect(),
                },
            );
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut visual, |view, window, cx| {
                let keys = view.data().unwrap().transcript_speaker_keys.clone();
                let first_lines: Vec<_> = keys.iter().map(|(_, ix)| *ix).collect();
                assert_eq!(first_lines, [0, 1, 3, 4]);
                view.set_transcript_speaker(&keys[0].0, window, cx);
                assert_eq!(
                    view.transcript_line_rows,
                    [Some(0), None, Some(1), None, None]
                );
                view.set_transcript_speaker(&keys[2].0, window, cx);
                assert_eq!(view.transcript_line_rows, [None, None, None, Some(0), None]);
                view.set_transcript_speaker("", window, cx);
            })
            .unwrap();
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            let name = format!(
                "Ana Silva ({})",
                i18n::t_in(locale, Key::MeetingVoiceOverlap)
            );
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            handle
                .update(&mut visual, |view, window, cx| {
                    view.select_translation("", window, cx);
                    view.select_transcript_row(1, window, cx);
                })
                .unwrap();
            visual.update(crate::ui::a11y_tree::draw_and_read);
            handle
                .update(&mut visual, |_, window, cx| {
                    window.dispatch_action(Box::new(Copy), cx)
                })
                .unwrap();
            assert_eq!(
                visual.read_from_clipboard().unwrap().text().unwrap(),
                format!("0:10 {name}: line 2")
            );
            handle
                .update(&mut visual, |view, window, cx| {
                    view.select_translation("fr", window, cx);
                    view.copy_transcript(cx);
                })
                .unwrap();
            let copied = visual.read_from_clipboard().unwrap().text().unwrap();
            assert_eq!(
                copied.lines().nth(1).unwrap(),
                format!("[00:00:10] {name}: Traduction 2")
            );
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert_eq!(
                tree.read(tree.find("line-item-1")).1,
                format!("0:10 {name} Traduction 2")
            );
        }
    }

    #[gpui::test]
    fn copy_visible_lines_copies_filtered_lines_only_and_preserves_full_copy(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::{
            Bookmark, Note, TranscriptTranslation, TranslatedSegment, now, sha256_hex,
        };
        let (handle, _, _, s, _dir) = open_edited(cx, |m, s| {
            header_meeting(m, s);
            // Line 0 (Voice 1, t=5): uncorrected overlap -> excluded from Ana & Voice 1
            m.segments[0].speech_overlap = vec![[5., 8.]];
            // Line 1 (Ana Silva via utterance_people, t=10): corrected overlap
            m.segments[1].speech_overlap = vec![[10., 13.]];
            // Line 3 (Ana Silva via utterance_people, t=20): clean second line
            let mut ana_second = m.segments[1].clone();
            ana_second.id = 40;
            (ana_second.start, ana_second.end) = (20., 23.);
            ana_second.text = "line 4".into();
            ana_second.speech_overlap.clear();
            m.utterance_people.push(overlay_entry(&ana_second, &s.ana));
            m.segments.push(ana_second);
            // Private marks and Saved Notes must never appear in visible-line copies.
            m.notes_body = Some("Private saved note secret".into());
            m.notes.push(Note {
                at_s: 11.,
                text: "Private timed note secret".into(),
            });
            m.bookmarks.push(Bookmark {
                at_s: 12.,
                label: Some("Private bookmark secret".into()),
            });
            m.translations.insert(
                "fr".into(),
                TranscriptTranslation {
                    target_lang: "fr".into(),
                    provider: "fixture".into(),
                    destination: None,
                    model: None,
                    translated_at: now(),
                    source_fingerprint: broscribe_core::translation::source_fingerprint(m),
                    segments: vec![
                        // Current translation for Ana's first line
                        TranslatedSegment {
                            segment_id: m.segments[1].id,
                            track: m.segments[1].track.clone(),
                            start: m.segments[1].start,
                            end: m.segments[1].end,
                            source_text_sha256: sha256_hex(m.segments[1].text.as_bytes()),
                            text: "Ligne traduite 2".into(),
                        },
                        // Stale translation for Ana's second line -> must fall back to original
                        TranslatedSegment {
                            segment_id: 40,
                            track: "mixed".into(),
                            start: 20.,
                            end: 23.,
                            source_text_sha256: sha256_hex(b"outdated source"),
                            text: "Traduction obsolete".into(),
                        },
                    ],
                },
            );
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.all("transcript-copy-visible").is_empty(),
            "Copy visible lines must stay hidden without a speaker filter"
        );

        let ana_key = s.ana.to_string();
        handle
            .update(&mut visual, |view, window, cx| {
                view.set_transcript_speaker(&ana_key, window, cx);
            })
            .unwrap();
        click_meeting_control(&mut visual, "transcript-copy-visible");
        let copied = visual.read_from_clipboard().unwrap().text().unwrap();
        assert_eq!(
            copied,
            "[00:00:10] Ana Silva (Overlapping speech): line 2\n[00:00:20] Ana Silva: line 4"
        );
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("transcript-copy-status")).1,
            "Visible lines copied."
        );

        // Full Copy transcript keeps every line unchanged even while filtered.
        handle
            .update(&mut visual, |view, _, cx| view.copy_transcript(cx))
            .unwrap();
        let full = visual.read_from_clipboard().unwrap().text().unwrap();
        assert!(full.contains("line 1") && full.contains("line 3") && full.contains("line 4"));

        // Translation overlay uses translated current lines and falls back to original on stale lines.
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_translation("fr", window, cx);
            })
            .unwrap();
        click_meeting_control(&mut visual, "transcript-copy-visible");
        assert_eq!(
            visual.read_from_clipboard().unwrap().text().unwrap(),
            "[00:00:10] Ana Silva (Overlapping speech): Ligne traduite 2\n[00:00:20] Ana Silva: line 4"
        );

        // Uncorrected overlap filter copies only overlap lines without leaking speaker/person names.
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_translation("", window, cx);
                view.set_transcript_speaker(broscribe_core::transcript::OVERLAP_LABEL, window, cx);
            })
            .unwrap();
        click_meeting_control(&mut visual, "transcript-copy-visible");
        assert_eq!(
            visual.read_from_clipboard().unwrap().text().unwrap(),
            "[00:00:05] Overlapping speech: line 1"
        );

        // Clearing the filter hides the action and clears the visible-copy status.
        click_meeting_control(&mut visual, "transcript-show-all");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("transcript-copy-visible").is_empty());
        assert!(tree.all("transcript-copy-status").is_empty());
    }

    #[gpui::test]
    fn save_audio_clip_from_line_menu_checks_revisions_guards_destination_and_cancels(
        cx: &mut TestAppContext,
    ) {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let audio_dir = tempfile::tempdir().unwrap();
        let source_audio = audio_dir.path().join("synthetic.m4a");
        std::fs::write(&source_audio, b"synthetic").unwrap();
        let export_dir = tempfile::tempdir().unwrap();
        let calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let (app, lib, fixture) = fixtures::state_with_fake_cli_and_edit(
            cx,
            dir.path(),
            |m, s| {
                header_meeting(m, s);
                reference_audio(&source_audio, m, s);
                m.segments[1].start = 10.0;
                m.segments[1].end = 13.5;
            },
            move |req, _| {
                let joined = req.joined();
                if joined.starts_with("meeting clip ") {
                    assert!(
                        !joined.contains("private-clip"),
                        "destination must never enter argv: {joined}"
                    );
                    let spec: serde_json::Value =
                        serde_json::from_slice(req.stdin.unwrap()).unwrap();
                    log.lock().unwrap().push((joined, spec.clone()));
                    return Ok(json!({"path": spec["out"], "from_s": 10.0, "to_s": 13.5}));
                }
                Ok(json!({}))
            },
        );
        let id = fixture.meeting.clone();
        let (handle, visual) =
            cx.add_window_view(|window, cx| MeetingView::new(app.clone(), id.clone(), window, cx));
        visual.run_until_parked();

        // Row menu exposes "Save audio clip…" when audio is available.
        let menu_items = |visual: &mut gpui::VisualTestContext| {
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .nodes
                .into_iter()
                .filter(|node| node.role == "MenuItem" && !node.name.is_empty())
                .map(|node| node.name)
                .collect::<Vec<_>>()
        };
        handle.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Transcript, cx);
            view.open_transcript_menu(1, true, window, cx);
        });
        assert!(menu_items(visual).contains(&"Save audio clip…".to_owned()));
        visual.simulate_keystrokes("escape");

        // Open clip confirmation from line 1 (exact range 0:10–0:13, all-voices notice, named group).
        handle.update_in(visual, |view, window, cx| {
            view.open_line_clip(1, window, cx);
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("line-clip-panel")).0, "Group");
        let notice = tree.read(tree.find("line-clip-status")).1;
        assert!(notice.contains("0:10") && notice.contains("0:13"));
        assert!(notice.contains("All audible voices in this range are included."));

        // Changing speaker filter to hide line 1 dismisses Confirm and invalidates open picker.
        click_meeting_control(visual, "line-clip-choose");
        handle.update_in(visual, |view, window, cx| {
            let other = view
                .data
                .as_ref()
                .unwrap()
                .transcript_speaker_keys
                .iter()
                .find(|(_, line_ix)| *line_ix != 1)
                .unwrap()
                .0
                .clone();
            view.set_transcript_speaker(&other, window, cx);
        });
        visual.simulate_new_path_selection(|_| None);
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("line-clip-panel").is_empty());
        handle.update_in(visual, |view, window, cx| {
            view.set_transcript_speaker("", window, cx);
        });

        // Sub-second line (10.2–10.8 s) formats fractional bounds (0:10.2–0:10.8), never 0:10–0:10.
        handle.update_in(visual, |view, window, cx| {
            let data = view.data.as_mut().unwrap();
            Arc::make_mut(&mut data.meeting).segments[1].start = 10.2;
            Arc::make_mut(&mut data.meeting).segments[1].end = 10.8;
            data.lines[1].start = 10.2;
            data.lines[1].end = 10.8;
            view.open_line_clip(1, window, cx);
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let frac = tree.read(tree.find("line-clip-status")).1;
        assert!(frac.contains("0:10.2") && frac.contains("0:10.8"), "{frac}");
        // Restore 10.0–13.5 s for subsequent checks.
        handle.update_in(visual, |view, window, cx| {
            let data = view.data.as_mut().unwrap();
            Arc::make_mut(&mut data.meeting).segments[1].start = 10.0;
            Arc::make_mut(&mut data.meeting).segments[1].end = 13.5;
            data.lines[1].start = 10.0;
            data.lines[1].end = 13.5;
            view.open_line_clip(1, window, cx);
        });

        // Switching to a translation while picker is open invalidates the pending picker reply.
        handle.update_in(visual, |view, _, _| {
            let data = view.data.as_mut().unwrap();
            let seg = data.meeting.segments[1].clone();
            let m = Arc::make_mut(&mut data.meeting);
            let fp = broscribe_core::translation::source_fingerprint(m);
            m.translations.insert(
                "fr".into(),
                broscribe_core::schema::TranscriptTranslation {
                    target_lang: "fr".into(),
                    provider: "synthetic".into(),
                    destination: None,
                    model: None,
                    translated_at: broscribe_core::schema::now(),
                    source_fingerprint: fp,
                    segments: vec![broscribe_core::schema::TranslatedSegment {
                        segment_id: seg.id,
                        track: seg.track,
                        start: seg.start,
                        end: seg.end,
                        source_text_sha256: broscribe_core::schema::sha256_hex(seg.text.as_bytes()),
                        text: "Ligne traduite".into(),
                    }],
                },
            );
        });
        click_meeting_control(visual, "line-clip-choose");
        handle.update_in(visual, |view, window, cx| {
            view.select_translation("fr", window, cx);
        });
        visual.simulate_new_path_selection(|_| None);
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.all("line-clip-panel").is_empty(),
            "late picker cancel must not resurrect Confirm over a translated transcript"
        );
        handle.update_in(visual, |view, window, cx| {
            view.select_translation("", window, cx);
            view.open_line_clip(1, window, cx);
        });

        // Canceling the native save picker returns cleanly to Confirm with zero CLI calls.
        click_meeting_control(visual, "line-clip-choose");
        visual.simulate_new_path_selection(|_| None);
        visual.run_until_parked();
        assert!(calls.lock().unwrap().is_empty());
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        tree.find("line-clip-choose");

        // Destination inside library (and symlink alias) is refused AND keeps Confirm retryable.
        let inside_targets = {
            #[cfg(unix)]
            {
                let alias = export_dir.path().join("lib-alias");
                std::os::unix::fs::symlink(lib.root(), &alias).unwrap();
                vec![
                    lib.root().join("private-clip.wav"),
                    alias.join("private-clip.wav"),
                ]
            }
            #[cfg(not(unix))]
            {
                vec![lib.root().join("private-clip.wav")]
            }
        };
        for inside in inside_targets {
            click_meeting_control(visual, "line-clip-choose");
            visual.simulate_new_path_selection(move |_| Some(inside));
            visual.run_until_parked();
            assert!(calls.lock().unwrap().is_empty());
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            assert!(
                tree.read(tree.find("line-clip-status"))
                    .1
                    .contains("outside")
            );
            // User can immediately pick another location without reopening the line menu.
            tree.find("line-clip-choose");
        }

        // Existing destination is refused before CLI invocation AND stays retryable.
        let existing = export_dir.path().join("private-clip-existing.wav");
        std::fs::write(&existing, b"keep").unwrap();
        click_meeting_control(visual, "line-clip-choose");
        visual.simulate_new_path_selection(move |_| Some(existing));
        visual.run_until_parked();
        assert!(calls.lock().unwrap().is_empty());
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("line-clip-status"))
                .1
                .contains("already exists")
        );
        tree.find("line-clip-choose");

        // Valid outside-library destination runs meeting clip --spec-stdin and Reveal uses CLI's canonical path.
        let output = export_dir.path().join("private-clip-quote.wav");
        let output_expected = output.clone();
        click_meeting_control(visual, "line-clip-choose");
        visual.simulate_new_path_selection(move |_| Some(output));
        visual.run_until_parked();
        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].0.contains("--from 10 --to 13.5 --spec-stdin"));
            assert_eq!(calls[0].1["out"], output_expected.to_str().unwrap());
            assert_eq!(calls[0].1["cancel_on_stdin_eof"], true);
            assert_eq!(
                calls[0].1["recording_sha256"],
                broscribe_core::schema::sha256_hex(b"synthetic")
            );
            assert_eq!(calls[0].1["expect_segments"].as_array().unwrap().len(), 1);
        }
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("line-clip-status"))
                .1
                .contains("private-clip-quote.wav")
        );
        let _ = crate::views::export::take_last_file_action();
        click_meeting_control(visual, "line-clip-reveal");
        assert_eq!(
            crate::views::export::take_last_file_action(),
            Some(crate::views::export::LastFileAction::Reveal(
                output_expected.clone()
            ))
        );

        // Negative start time is excluded from menu and refused by open_line_clip; -0.0 normalizes to 0.
        handle.update_in(visual, |view, window, cx| {
            let data = view.data.as_mut().unwrap();
            data.lines[0].start = -0.5;
            view.open_transcript_menu(0, true, window, cx);
        });
        assert!(!menu_items(visual).contains(&"Save audio clip…".to_owned()));
        visual.simulate_keystrokes("escape");
        handle.update_in(visual, |view, window, cx| {
            view.set_line_clip(None, cx);
            view.open_line_clip(0, window, cx);
            assert!(view.line_clip.is_none());
            view.data.as_mut().unwrap().lines[0].start = -0.0;
            view.open_line_clip(0, window, cx);
        });
        let neg_zero_out = export_dir.path().join("neg-zero.wav");
        click_meeting_control(visual, "line-clip-choose");
        visual.simulate_new_path_selection(move |_| Some(neg_zero_out));
        visual.run_until_parked();
        assert!(
            calls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .0
                .contains("--from 0 "),
            "negative zero start must normalize to --from 0"
        );

        // Replacing the recording hash after opening Confirm refuses without invoking the CLI.
        let calls_before = calls.lock().unwrap().len();
        handle.update_in(visual, |view, window, cx| {
            view.open_line_clip(1, window, cx);
            let data = view.data.as_mut().unwrap();
            if let AudioSource::Available { sha256, .. } = &mut data.audio {
                *sha256 = "0000000000000000000000000000000000000000000000000000000000000000".into();
            }
        });
        click_meeting_control(visual, "line-clip-choose");
        visual.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), calls_before);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("line-clip-status"))
                .1
                .contains("changed")
        );

        // Changing the line after opening Confirm refuses without invoking the CLI.
        handle.update_in(visual, |view, window, cx| {
            view.open_line_clip(1, window, cx);
            let data = view.data.as_mut().unwrap();
            Arc::make_mut(&mut data.meeting).segments[1].text = "Changed words".into();
        });
        click_meeting_control(visual, "line-clip-choose");
        visual.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), calls_before);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("line-clip-status"))
                .1
                .contains("changed")
        );

        // Row menu omits "Save audio clip…" when the recording is deleted.
        handle.update_in(visual, |view, window, cx| {
            view.data.as_mut().unwrap().audio = AudioSource::Deleted;
            view.open_transcript_menu(1, true, window, cx);
        });
        assert!(!menu_items(visual).contains(&"Save audio clip…".to_owned()));
        visual.simulate_keystrokes("escape");

        // Dismiss closes the clip panel cleanly.
        click_meeting_control(visual, "line-clip-dismiss");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(tree.all("line-clip-panel").is_empty());
    }

    #[gpui::test]
    fn save_audio_clip_cooperative_cancel_late_publish_and_single_inflight(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let audio_dir = tempfile::tempdir().unwrap();
        let source_audio = audio_dir.path().join("synthetic.m4a");
        std::fs::write(&source_audio, b"synthetic").unwrap();
        let export_dir = tempfile::tempdir().unwrap();
        let published_file = export_dir.path().join("late-published.wav");
        let canonical_published = export_dir
            .path()
            .canonicalize()
            .unwrap()
            .join("late-published.wav");
        let cancelled_json = r#"{"error":{"code":"cancelled","message":"The clip was canceled."}}"#;
        let exists_json =
            r#"{"error":{"code":"already_exists","message":"Destination already exists."}}"#;
        let oor_json = r#"{"error":{"code":"invalid_input","message":"clip range falls outside the recording"}}"#;
        let published_json = json!({
            "path": canonical_published.to_str().unwrap(),
            "from_s": 10.0,
            "to_s": 13.5,
        })
        .to_string();

        // Real script CLI that honors stdin-EOF cancel for `cancel-case.wav`,
        // publishes before waiting/exiting for `late-publish*.wav`, returns `already_exists`
        // for `exists-case.wav`, and returns `invalid_input` for `oor-case.wav`.
        let ready_file = dir.path().join("clip-cancel-ready");
        let ready_sh = ready_file.to_str().unwrap().replace('\'', "'\\''");
        let pub_path_sh = published_file.to_str().unwrap().replace('\'', "'\\''");
        let sh = format!(
            "case \"$*\" in\n\
             *'meeting clip '*)\n\
               IFS= read -r spec\n\
               case \"$spec\" in\n\
                 *cancel-case.wav*)\n\
                   printf ready > '{ready_sh}'\n\
                   cat >/dev/null\n\
                   echo '{cancelled_json}'\n\
                   exit 1;;\n\
                 *late-publish-live.wav*)\n\
                   printf 'RIFF' > '{pub_path_sh}'\n\
                   cat >/dev/null\n\
                   echo '{published_json}'\n\
                   exit 0;;\n\
                 *late-publish.wav*)\n\
                   printf 'RIFF' > '{pub_path_sh}'\n\
                   echo '{published_json}'\n\
                   exit 0;;\n\
                 *exists-case.wav*)\n\
                   echo '{exists_json}'\n\
                   exit 1;;\n\
                 *oor-case.wav*)\n\
                   echo '{oor_json}'\n\
                   exit 1;;\n\
               esac;;\n\
             *) echo '{{}}';;\n\
             esac\n"
        );
        let ps = format!(
            "if($all -clike '*meeting clip *'){{\
             $spec=[Console]::In.ReadLine();\
             if($spec -like '*cancel-case.wav*'){{[IO.File]::WriteAllText({},'ready');fx_drain_stdin;fx_echo {};exit 1}}\
             elseif($spec -like '*late-publish-live.wav*'){{[IO.File]::WriteAllText({},'RIFF');fx_drain_stdin;fx_echo {};exit 0}}\
             elseif($spec -like '*late-publish.wav*'){{[IO.File]::WriteAllText({},'RIFF');fx_echo {};exit 0}}\
             elseif($spec -like '*exists-case.wav*'){{fx_echo {};exit 1}}\
             elseif($spec -like '*oor-case.wav*'){{fx_echo {};exit 1}}\
             }}else{{fx_echo '{{}}'}}",
            crate::test_support::ps_str(ready_file.to_str().unwrap()),
            crate::test_support::ps_str(cancelled_json),
            crate::test_support::ps_str(published_file.to_str().unwrap()),
            crate::test_support::ps_str(&published_json),
            crate::test_support::ps_str(published_file.to_str().unwrap()),
            crate::test_support::ps_str(&published_json),
            crate::test_support::ps_str(exists_json),
            crate::test_support::ps_str(oor_json),
        );
        let cli_path =
            crate::test_support::write_cli(&dir.path().join("synthetic-clip-cli"), &sh, &ps);

        let lib = Library::open(dir.path().join("lib")).unwrap();
        let fixture = fixtures::seed_with(&lib, |m, s| {
            header_meeting(m, s);
            reference_audio(&source_audio, m, s);
            m.segments[1].start = 10.0;
            m.segments[1].end = 13.5;
        });
        let paths = crate::test_support::test_paths(dir.path());
        let app = cx.new(|cx| {
            let mut st = AppState::new(
                crate::test_support::app_init(paths, Config::default(), lib.clone(), cli_path),
                cx,
            );
            st.set_local_jobs_allowed(false, cx);
            st
        });
        cx.update(gpui::init);
        let id = fixture.meeting.clone();
        let (handle, visual) =
            cx.add_window_view(|window, cx| MeetingView::new(app.clone(), id.clone(), window, cx));
        visual.run_until_parked();

        // 1. Pre-publication cooperative cancel + single in-flight save guard.
        let cancel_dir = export_dir.path().join("cancel-only");
        std::fs::create_dir_all(&cancel_dir).unwrap();
        let cancel_target = cancel_dir.join("cancel-case.wav");
        handle.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Transcript, cx);
            view.open_line_clip(1, window, cx);
            let Some(saved_transcript::LineClipState::Confirm { target, .. }) =
                view.line_clip.take()
            else {
                panic!("expected Confirm");
            };
            view.start_line_clip_save(target, cancel_target.clone(), cx);
            // Trying to start a second clip while Saving is a no-op (single in-flight save).
            view.open_line_clip(0, window, cx);
            assert!(matches!(
                view.line_clip,
                Some(saved_transcript::LineClipState::Saving { .. })
            ));
            // Menu disables "Save audio clip…" while Saving.
            view.open_transcript_menu(0, true, window, cx);
        });
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let save_item = tree
            .nodes
            .iter()
            .find(|n| n.role == "MenuItem" && n.name.contains("Save audio clip"))
            .expect("Save audio clip menu item");
        assert!(
            save_item
                .description
                .contains("Another meeting action is in progress"),
            "Save audio clip must show the meeting-busy disabled reason while Saving: {save_item:?}"
        );

        // Request cooperative cancel before the child finishes: UI waits for truthful reply.
        handle.update_in(visual, |view, window, cx| {
            view.cancel_line_clip(window, cx);
            assert!(matches!(
                &view.line_clip,
                Some(saved_transcript::LineClipState::Saving { cancel, canceling: true, .. })
                    if cancel.is_requested()
            ));
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("line-clip-status")).1,
            "Audio clip canceled."
        );
        assert!(
            std::fs::read_dir(&cancel_dir).unwrap().next().is_none(),
            "cooperative cancel must leave zero WAV or temp files"
        );

        // 1b. Real concurrent mid-flight cooperative cancel: child reads spec and blocks
        // waiting on stdin until ClipCancel::request() closes ChildStdin (no SIGKILL).
        let _ = std::fs::remove_file(&ready_file);
        let live_cli = app.read_with(visual, |st, _| st.cli().clone());
        let live_cancel = saved_transcript::ClipCancel::default();
        let live_attach = live_cancel.clone();
        let live_spec = format!("{}\n", json!({"out": cancel_target.to_str().unwrap()}));
        let live_args: Vec<std::ffi::OsString> = [
            "meeting",
            "clip",
            id.as_str(),
            "--from",
            "10",
            "--to",
            "13.5",
            "--spec-stdin",
        ]
        .map(std::ffi::OsString::from)
        .to_vec();
        let worker = std::thread::spawn(move || {
            live_cli.run_blocking_cooperative_stdin(&live_args, live_spec.as_bytes(), |pipe| {
                live_attach.attach(pipe);
            })
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ready_file.is_file() {
            assert!(
                std::time::Instant::now() < deadline,
                "child did not read spec and reach wait loop"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        live_cancel.request();
        let live_err = worker
            .join()
            .expect("worker thread panicked")
            .expect_err("cooperative stdin EOF must cancel live child");
        assert_eq!(live_err.code, "cancelled");

        // 2a. Real concurrent late cancel after publication: child writes WAV first,
        // then receives stdin EOF and still returns Ok with the canonical path intact.
        let _ = std::fs::remove_file(&published_file);
        let late_cli = app.read_with(visual, |st, _| st.cli().clone());
        let late_cancel = saved_transcript::ClipCancel::default();
        let late_attach = late_cancel.clone();
        let late_live_target = export_dir.path().join("late-publish-live.wav");
        let late_spec = format!("{}\n", json!({"out": late_live_target.to_str().unwrap()}));
        let late_args: Vec<std::ffi::OsString> = [
            "meeting",
            "clip",
            id.as_str(),
            "--from",
            "10",
            "--to",
            "13.5",
            "--spec-stdin",
        ]
        .map(std::ffi::OsString::from)
        .to_vec();
        let late_worker = std::thread::spawn(move || {
            late_cli.run_blocking_cooperative_stdin(&late_args, late_spec.as_bytes(), |pipe| {
                late_attach.attach(pipe);
            })
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !published_file.is_file() {
            assert!(
                std::time::Instant::now() < deadline,
                "child did not publish WAV before late cancel"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        late_cancel.request();
        let late_ok = late_worker
            .join()
            .expect("late worker thread panicked")
            .expect("late cancel after publication must preserve Ok outcome");
        assert_eq!(late_ok["path"], canonical_published.to_str().unwrap());
        assert!(published_file.is_file());

        // 2b. MeetingView late cancel synchronized AFTER publication on disk:
        // drive background work until WAV is published while UI is still Saving,
        // then press Cancel -> UI truthfully shows Saved + Reveal with canonical path.
        let _ = std::fs::remove_file(&published_file);
        let late_target = export_dir.path().join("late-publish.wav");
        handle.update_in(visual, |view, window, cx| {
            view.open_line_clip(1, window, cx);
            let Some(saved_transcript::LineClipState::Confirm { target, .. }) =
                view.line_clip.take()
            else {
                panic!("expected Confirm");
            };
            view.start_line_clip_save(target, late_target, cx);
        });
        while !published_file.is_file() {
            assert!(
                visual.background_executor.tick(),
                "background clip task did not publish WAV before UI delivery"
            );
        }
        handle.update_in(visual, |view, window, cx| {
            assert!(
                matches!(
                    view.line_clip,
                    Some(saved_transcript::LineClipState::Saving { .. })
                ),
                "UI must still be Saving when late Cancel is triggered after publication"
            );
            view.cancel_line_clip(window, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("line-clip-status"))
                .1
                .contains("late-published.wav"),
            "late cancel after publication must show Saved with canonical filename"
        );
        assert!(canonical_published.is_file());
        let _ = crate::views::export::take_last_file_action();
        click_meeting_control(visual, "line-clip-reveal");
        assert_eq!(
            crate::views::export::take_last_file_action(),
            Some(crate::views::export::LastFileAction::Reveal(
                canonical_published
            ))
        );

        // 3. Collision after speaker filter hides target line reports error without restoring Confirm.
        let exists_target = export_dir.path().join("exists-case.wav");
        handle.update_in(visual, |view, window, cx| {
            view.open_line_clip(1, window, cx);
            let Some(saved_transcript::LineClipState::Confirm { target, .. }) =
                view.line_clip.take()
            else {
                panic!("expected Confirm");
            };
            view.start_line_clip_save(target, exists_target, cx);
            let other = view
                .data
                .as_ref()
                .unwrap()
                .transcript_speaker_keys
                .iter()
                .find(|(_, line_ix)| *line_ix != 1)
                .unwrap()
                .0
                .clone();
            view.set_transcript_speaker(&other, window, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert!(
            tree.read(tree.find("line-clip-status"))
                .1
                .contains("already exists")
        );
        assert!(
            tree.all("line-clip-choose").is_empty(),
            "already_exists after hiding target line must not restore a hidden retry target"
        );
        handle.update_in(visual, |view, window, cx| {
            view.set_transcript_speaker("", window, cx);
        });

        // 4. Non-destination invalid_input (out-of-range) does NOT show MeetingClipOutside.
        let oor_target = export_dir.path().join("oor-case.wav");
        handle.update_in(visual, |view, window, cx| {
            view.open_line_clip(1, window, cx);
            let Some(saved_transcript::LineClipState::Confirm { target, .. }) =
                view.line_clip.take()
            else {
                panic!("expected Confirm");
            };
            view.start_line_clip_save(target, oor_target, cx);
        });
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let err_msg = tree.read(tree.find("line-clip-status")).1;
        assert!(
            err_msg.contains("falls outside the recording") && !err_msg.contains("library"),
            "out-of-range invalid_input must show the CLI message, not MeetingClipOutside: {err_msg}"
        );
    }

    #[gpui::test]
    fn clicking_words_in_a_long_turn_seeks_to_their_segment(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (handle, app, _, _, _dir) = open_edited(cx, |m, s| {
            reference_audio(&path, m, s);
            m.duration_s = 240.;
            m.segments = [
                (0, 0., 91., "First."),
                (
                    1,
                    91.,
                    180.,
                    "Second segment begins here and continues until the end.",
                ),
            ]
            .into_iter()
            .map(|(id, start, end, text)| {
                broscribe_core::schema::Segment::new(id, "mixed", Some(sid(1)), start, end, text)
            })
            .collect();
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(1000.), px(800.)));
        app.update(&mut visual, |app, _| {
            app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                240.,
            )))
        });
        handle
            .update(&mut visual, |view, _, _| view.native = true)
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        // The text may wrap. Hit the first line at the second segment,
        // keeping clear of the boundary between two rows of glyphs.
        let bounds = meeting_control_bounds(&mut visual, "line-words-0");
        visual.simulate_click(
            gpui::point(bounds.left() + px(105.), bounds.top() + px(10.)),
            Default::default(),
        );
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.playback.position_s, 91.);
                assert_eq!(view.data.as_ref().unwrap().lines[0].segment_ids, [0, 1]);
            })
            .unwrap();
    }

    #[gpui::test]
    fn meeting_transport_shortcuts_and_scrub_preview_use_the_same_player(cx: &mut TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (handle, app, _, _, _dir) = open_edited(cx, |m, s| {
            reference_audio(&path, m, s);
            m.bookmarks.push(broscribe_core::schema::Bookmark {
                at_s: 15.,
                label: None,
            });
            m.notes.push(broscribe_core::schema::Note {
                at_s: 45.,
                text: "Invented transcript note".into(),
            });
        });
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        app.update(&mut visual, |app, _| {
            app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )))
        });
        handle
            .update(&mut visual, |view, window, cx| {
                view.native = true;
                let keys = crate::ui::keymap::key_bindings_for(
                    broscribe_platform::HostPlatform::Windows,
                    cx,
                );
                cx.bind_keys(keys);
                view.select_transcript_row(1, window, cx);
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        visual.simulate_keystrokes("space");
        assert_eq!(
            player_state(&app, &mut visual),
            PlayerState::Playing { position_s: 10. }
        );
        visual.simulate_keystrokes("shift-right");
        assert_eq!(
            player_state(&app, &mut visual),
            PlayerState::Playing { position_s: 25. }
        );
        visual.simulate_keystrokes("space shift-left");
        assert_eq!(
            player_state(&app, &mut visual),
            PlayerState::Paused { position_s: 10. }
        );

        let bounds = meeting_control_bounds(&mut visual, "slider-bar-container");
        for (index, fraction) in [(0, 0.25), (1, 0.75)] {
            let mark = meeting_control_bounds(&mut visual, &format!("scrub-marker-{index}"));
            let expected_size = if index == 0 { (2_u32, 8_u32) } else { (4, 4) };
            assert_eq!(
                mark.size,
                gpui::size(expected_size.0.into(), expected_size.1.into())
            );
            let expected = bounds.left() + bounds.size.width * fraction;
            assert!(
                (mark.left() - expected).abs() < px(10.),
                "{mark:?} within {bounds:?}"
            );
        }
        let position = gpui::point(bounds.left() + bounds.size.width * 0.75, bounds.center().y);
        visual.simulate_mouse_down(position, gpui::MouseButton::Left, Default::default());
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        let readout = tree.read(tree.find("playback-position")).1.to_owned();
        assert!(readout.starts_with("45 seconds of "), "{readout}");
        handle
            .update(&mut visual, |view, _, _| {
                assert!(!view.ticking);
                assert_eq!(view.playback.position_s, 10.);
            })
            .unwrap();
        visual.simulate_mouse_up(position, gpui::MouseButton::Left, Default::default());
        assert_eq!(
            player_state(&app, &mut visual),
            PlayerState::Paused { position_s: 45. }
        );

        handle
            .update(&mut visual, |view, _, cx| {
                view.set_tab(MeetingTab::Speakers, cx)
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        focus_meeting_control(&mut visual, "sample-play-speaker-S1");
        let keystroke = gpui::Keystroke::parse("space").unwrap();
        visual.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        visual.run_until_parked();
        assert_eq!(
            player_state(&app, &mut visual),
            PlayerState::Playing { position_s: 5. }
        );
    }

    #[gpui::test]
    fn meeting_transport_cancel_leaves_preparation_running_and_failures_can_retry(
        cx: &mut TestAppContext,
    ) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (handle, app, _, fixture, _dir) = open_edited(cx, |m, s| reference_audio(&path, m, s));
        let lib = app.read_with(cx, |state, _| state.library().clone());
        let queue = Queue::open(lib.root()).unwrap();
        lib.write(|tx| {
            queue.enqueue(tx, "synthetic-first", "ahead", json!({}))?;
            Ok(())
        })
        .unwrap();
        let mut visual = gpui::VisualTestContext::from_window(handle.into(), cx);
        let mut player = broscribe_platform::fakes::FakeAudioPlayer::new(60.);
        player.native_extensions.clear();
        app.update(&mut visual, |app, _| app.set_player(Box::new(player)));
        handle
            .update(&mut visual, |view, _, cx| {
                view.native = false;
                cx.notify();
            })
            .unwrap();
        visual.update(crate::ui::a11y_tree::draw_and_read);
        click_meeting_control(&mut visual, "play-pause");
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("play-pause")), ("Button", "Cancel"));
        assert_eq!(
            tree.read(tree.find("playback-state")).1,
            "Preparing audio for playback · 1 job ahead"
        );
        let job = handle
            .update(&mut visual, |view, _, _| {
                view.playback.cache_job.clone().unwrap()
            })
            .unwrap();
        let mut progress = broscribe_ipc::JobProgress {
            job_id: job.as_str().into(),
            kind: PLAYBACK_KIND.into(),
            meeting_id: Some(fixture.meeting),
            phase: "started".into(),
            fraction: None,
            failure_attempt: None,
            message: None,
            retention_stop: None,
        };
        app.update(&mut visual, |app, cx| app.daemon_progress(&progress, cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("playback-state")).1,
            "Preparing audio for playback…"
        );
        click_meeting_control(&mut visual, "play-pause");
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.playback.pending_start, None);
                assert_eq!(view.playback.cache_job.as_ref(), Some(&job));
                assert!(!view.ticking);
            })
            .unwrap();
        assert!(queue.get(&job).is_ok());
        progress.phase = "failed".into();
        progress.message = Some("decode error: /synthetic/private/recording.m4a".into());
        app.update(&mut visual, |app, cx| app.daemon_progress(&progress, cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("audio-unsupported")),
            (
                "Alert",
                "Couldn't prepare this recording for playback. BroScribe couldn't read its library data."
            )
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("audio-unsupported")).1,
            failure_text(
                i18n::t_in(Locale::FrFr, Key::MeetingFailurePrepare),
                i18n::t_in(Locale::FrFr, Key::FeedbackCauseLibrary),
                "",
            )
        );
        tree.assert_button_label(
            "audio-cache-retry",
            i18n::t_in(Locale::FrFr, Key::CommonTryAgain),
        );
        click_meeting_control(&mut visual, "audio-cache-retry");
        handle
            .update(&mut visual, |view, _, cx| {
                assert!(view.playback.pending_start.is_some());
                view.playback.pending_start = None;
                view.playback.cache_failed = None;
                view.playback.error = Some(PlaybackCause::Core(Error::InvalidInput(
                    "file URL for /synthetic/private/meeting with spaces.m4a".into(),
                )));
                view.native = true;
                cx.notify();
            })
            .unwrap();
        app.update(&mut visual, |state, _| {
            state.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )));
        });
        for locale in [Locale::FrFr, Locale::EnUs, Locale::PtBr] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            let expected = failure_text(
                i18n::t_in(locale, Key::MeetingFailurePlay),
                i18n::t_in(locale, Key::MeetingFailurePlayerFile),
                "",
            );
            assert_eq!(
                tree.read(tree.find("audio-error")),
                ("Alert", expected.as_str())
            );
            tree.assert_button_label(
                "audio-playback-retry",
                i18n::t_in(locale, Key::CommonTryAgain),
            );
        }
        click_meeting_control(&mut visual, "audio-playback-retry");
        assert!(matches!(
            player_state(&app, &mut visual),
            PlayerState::Playing { .. }
        ));
    }

    #[gpui::test]
    fn setup_word_tip_waits_for_a_supported_model_and_final_transcript(cx: &mut TestAppContext) {
        let (window, app, _, meeting, _dir) = open_edited(cx, |meeting, _| {
            meeting.processing.status = ProcessingStatus::Done;
        });
        app.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config
                .setup
                .completed_steps
                .push(super::super::setup::ASSISTANT_DONE.into());
            state.set_config(config, cx);
        });
        let data_dir = app.read_with(cx, |state, _| state.paths().data_dir.clone());
        window
            .update(cx, |view, _, cx| {
                let asr = view.state.read(cx).config().profile.asr.clone();
                view.set_tab(MeetingTab::Transcript, cx);
                view.word_tip_model = Some((asr, Some(false)));
                cx.notify();
            })
            .unwrap();
        let tip = data_dir.join("state/setup-words-tip-shown");
        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert!(tree.all("setup-words-tip").is_empty());
        assert!(!tip.exists());

        window
            .update(cx, |view, _, cx| {
                view.word_tip_model.as_mut().unwrap().1 = Some(true);
                std::sync::Arc::make_mut(&mut view.data.as_mut().unwrap().meeting)
                    .processing
                    .status = ProcessingStatus::Queued;
                cx.notify();
            })
            .unwrap();
        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert!(tree.all("setup-words-tip").is_empty());
        assert!(!tip.exists());

        window
            .update(cx, |view, _, cx| {
                std::sync::Arc::make_mut(&mut view.data.as_mut().unwrap().meeting)
                    .processing
                    .status = ProcessingStatus::Done;
                cx.notify();
            })
            .unwrap();
        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert_eq!(tree.read(tree.find("setup-words-tip")).0, "Note");
        assert!(tip.exists());

        let reopened =
            cx.add_window(|window, cx| MeetingView::new(app, meeting.meeting, window, cx));
        cx.run_until_parked();
        reopened
            .update(cx, |view, _, cx| {
                view.set_tab(MeetingTab::Transcript, cx);
                view.word_tip_model =
                    Some((view.state.read(cx).config().profile.asr.clone(), Some(true)));
                cx.notify();
            })
            .unwrap();
        let tree = cx
            .update_window(reopened.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert!(tree.all("setup-words-tip").is_empty());
    }

    #[gpui::test]
    fn setup_word_tip_recovers_after_transient_catalog_error(cx: &mut TestAppContext) {
        let (window, app, _, _, _dir) = open_edited(cx, |meeting, _| {
            meeting.processing.status = ProcessingStatus::Done;
        });
        let asr = app.read_with(cx, |state, _| state.config().profile.asr.clone());
        app.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config
                .setup
                .completed_steps
                .push(super::super::setup::ASSISTANT_DONE.into());
            state.set_config(config, cx);
            state.model_catalog().update(cx, |catalog, cx| {
                catalog.set_error_for_tests("transient failure".into(), cx);
            });
        });
        window
            .update(cx, |view, _, cx| {
                view.set_tab(MeetingTab::Transcript, cx);
                cx.notify();
            })
            .unwrap();
        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert!(tree.all("setup-words-tip").is_empty());
        window
            .update(cx, |view, _, _| {
                assert_eq!(
                    view.word_tip_model,
                    Some((asr.clone(), None)),
                    "transient catalog error must not latch word_tip_model to Some(false)"
                );
            })
            .unwrap();

        let list = crate::model_catalog::parse_models_list(&serde_json::json!({
            "models": [{
                "id": asr,
                "roles": ["asr"],
                "runtime": "sherpa-onnx",
                "license": "Apache-2.0",
                "bytes": 1000,
                "state": "installed",
                "active_for": ["asr"],
                "accepts_hotwords": true,
            }]
        }));
        app.update(cx, |state, cx| {
            state.model_catalog().update(cx, |catalog, cx| {
                catalog.set_list_for_tests(list, cx);
            });
        });
        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        assert_eq!(tree.read(tree.find("setup-words-tip")).0, "Note");
    }

    /// MTG-53 and INS-01 in the accessibility tree GPUI builds (every node,
    /// `.role().aria_label()` ones and gpui-component's included): on every
    /// tab, every node of the meeting view has a name and none has the name
    /// of a node it sits in; the Transcript and Speakers lists are named
    /// apart from their tab panels; a tag is read from its own node and
    /// from its removal button.
    #[gpui::test]
    fn no_node_of_the_meeting_view_repeats_a_parents_name(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        let (window, _app, _lib, _s, _dir) = open_edited(cx, |m, s| {
            header_meeting(m, s);
            m.enrichment = Some(
                serde_json::from_value(json!({
                    "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                    "summary": "The team planned the beta.\n\nBia Example owns the launch.",
                    "decisions": [{"id": "d1", "text": "Ship the beta in December",
                                   "at_s": 5.0, "by_name": "Bia Example"}],
                    "actions": [{"id": "a1", "text": "Draft the plan", "at_s": 10.0}]
                }))
                .unwrap(),
            );
            m.template_results.push(
                serde_json::from_value(json!({
                    "template_id": "meeting-notes", "template_name": "Meeting notes",
                    "instructions_sha256": "00", "provider": "agent-a",
                    "created_at": "2026-11-15T00:00:00Z",
                    // A result headed with the template's own name.
                    "markdown": "# Meeting notes\n\nAna Example will draft the plan.\n\n\
                                 - Send the agenda\n- Book the room"
                }))
                .unwrap(),
            );
        });
        for tab in [
            MeetingTab::Transcript,
            MeetingTab::Speakers,
            MeetingTab::Overview,
            MeetingTab::Templates,
        ] {
            window
                .update(cx, |view, _, cx| view.set_tab(tab, cx))
                .unwrap();
            cx.run_until_parked();
            let tree = cx
                .update_window(window.into(), |_, window, cx| {
                    a11y_tree::draw_and_read(window, cx)
                })
                .unwrap();
            tree.assert_title("meeting-title");
            if tab == MeetingTab::Overview {
                assert_eq!(tree.read(tree.find("about-summary")), ("Button", "Summary"),);
                assert!(tree.all("overview-summary").is_empty());
            }
            let root = tree.find("meeting-view");
            assert_eq!(
                tree.read(root),
                ("Main", "Meeting: Synthetic sync"),
                "{tree:?}"
            );
            if matches!(tab, MeetingTab::Overview | MeetingTab::Templates) {
                assert_eq!(
                    tree.read(tree.find("meeting-about")),
                    ("Region", "About this meeting")
                );
            } else {
                assert!(tree.all("meeting-about").is_empty());
            }
            assert_eq!(
                tree.read(tree.find("meeting-rail")),
                ("Region", "Speakers and bookmarks")
            );
            let mut unnamed = tree.unnamed_under(root);
            // The adjacent Action items table contributes structural roles
            // whose text remains in named descendants.
            unnamed.retain(|node| {
                !matches!(
                    node.role.as_str(),
                    "RowGroup" | "Row" | "ColumnHeader" | "Cell"
                ) || node.children.is_empty()
            });
            assert!(
                unnamed.is_empty(),
                "{tab:?}: unnamed {unnamed:?} in {tree:?}"
            );
            let repeated = tree.names_repeated_from_ancestors(root);
            assert!(
                repeated.is_empty(),
                "{tab:?}: named as a parent {repeated:?} in {tree:?}"
            );
            assert_eq!(
                tree.read(tree.find("tag-0")),
                ("Label", "Tag: synthetic-tag")
            );
            assert_eq!(
                tree.read(tree.find("tag-remove-0")),
                ("Button", "Remove tag synthetic-tag")
            );
            let list = match tab {
                MeetingTab::Transcript => Some(("transcript", "Transcript lines")),
                MeetingTab::Speakers => Some(("speaker-list", "Meeting speakers")),
                _ => None,
            };
            if let Some((id, name)) = list {
                let list = tree.find(id);
                assert_eq!(tree.read(list), ("List", name));
                assert!(
                    std::iter::successors(tree.parent(list), |&a| tree.parent(a)).any(|a| a
                        == if id == "speaker-list" {
                            tree.find("meeting-rail")
                        } else {
                            root
                        }),
                    "{tree:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod lane_tests {
    use super::*;
    use crate::ui::a11y_tree::draw_and_read;
    use crate::ui::kit::dialog_gate::{click, draw};
    use gpui::{TestAppContext, VisualTestContext};

    use super::tests as fixture;

    pub(super) fn focused(vcx: &mut VisualTestContext, id: &str) -> bool {
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .iter()
                .any(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                        && node.focused() == Some(true)
                })
        })
    }

    #[gpui::test]
    fn completing_a_repeated_tag_prefix_preserves_the_middle_tag(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = fixture::open_edited(cx, |m, _| m.tags.clear());
        handle
            .update(cx, |view, window, cx| {
                view.data.as_mut().unwrap().library_tags = vec!["alphabet".into()];
                view.open_tag(window, cx);
                view.tag_input.update(cx, |input, cx| {
                    input.set_value("alpha, beta, alpha", window, cx)
                });
                view.tag_choice = Some(0);
                view.submit_tag(window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let tags = lib.load_meeting(&fixture.meeting).unwrap().tags;
        for expected in ["alpha", "beta", "alphabet"] {
            assert!(tags.iter().any(|tag| tag == expected), "{tags:?}");
        }
    }

    #[gpui::test]
    fn tag_draft_and_per_control_feedback_survive_competing_and_refused_writes(
        cx: &mut TestAppContext,
    ) {
        let (window, _, lib, synthetic, _dir) = fixture::open_edited(cx, |meeting, _| {
            meeting.tags = vec!["Planning".into(), "Release".into()];
            meeting.enrichment = Some(
                serde_json::from_value(json!({
                    "provider": "agent-a",
                    "created_at": "2026-11-15T00:00:00Z",
                    "actions": [{"id":"a1","text":"Send synthetic notes","at_s":10.0}]
                }))
                .unwrap(),
            );
        });
        window
            .update(cx, |view, window, cx| {
                view.open_tag(window, cx);
                view.tag_input.update(cx, |input, cx| {
                    input.set_value("  newly typed, another  ", window, cx)
                });
                view.busy = Some((EditTarget::Title, Key::MeetingWaitTitle));
                view.submit_tag(window, cx);
                assert_eq!(
                    view.edit_status.get(&EditTarget::Tags),
                    Some(&Notice::Failure(Key::MeetingWaitTitle))
                );
                assert_eq!(
                    view.tag_input.read(cx).value().as_str(),
                    "  newly typed, another  "
                );
            })
            .unwrap();
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-title-status")),
            ("Status", "Saving…")
        );
        assert_eq!(
            tree.read(tree.find("meeting-tags-status")),
            ("Alert", "Wait until the title is saved.")
        );
        assert!(tree.all("busy").is_empty());
        assert!(tree.all("notice").is_empty());
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.name == "Remove tag Planning"
                    && node.actions.contains(&"Click".to_owned()))
        );

        window
            .update(&mut visual, |view, window, cx| {
                view.busy = None;
                view.submit_tag(window, cx);
                view.tag_input.update(cx, |input, cx| {
                    input.set_value("text typed while saving", window, cx)
                });
            })
            .unwrap();
        visual.run_until_parked();
        assert!(
            lib.load_meeting(&synthetic.meeting)
                .unwrap()
                .tags
                .contains(&"newly typed".into())
        );
        window
            .update(&mut visual, |view, window, cx| {
                assert_eq!(
                    view.tag_input.read(cx).value().as_str(),
                    "text typed while saving"
                );
                assert!(view.tag_input.read(cx).focus_handle(cx).is_focused(window));
                assert_eq!(
                    view.edit_status.get(&EditTarget::Tags),
                    Some(&Notice::Done(Key::MeetingEditTagsSaved))
                );
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        draw(&mut visual);
        window
            .update(&mut visual, |view, window, cx| {
                let data = view.data.as_ref().unwrap();
                let shown =
                    action_rows_in(Locale::EnUs, &data.meeting, &data.people)[0].status_version;
                view.set_action_status("a1".into(), shown, ActionStatus::Done, window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        window
            .update(&mut visual, |view, _, _| {
                assert_eq!(
                    view.edit_status.get(&EditTarget::Action("a1".into())),
                    Some(&Notice::Done(Key::MeetingEditActionDone))
                );
                assert!(view.edit_status.contains_key(&EditTarget::Tags));
            })
            .unwrap();

        // The removed chip's successor receives keyboard focus.
        let first = lib
            .load_meeting(&synthetic.meeting)
            .unwrap()
            .effective_tags()[0]
            .clone();
        let next = lib
            .load_meeting(&synthetic.meeting)
            .unwrap()
            .effective_tags()[1]
            .clone();
        window
            .update(&mut visual, |view, window, cx| {
                view.tag_focus[&first].focus(window, cx);
                view.remove_tag(first, window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        draw(&mut visual);
        window
            .update(&mut visual, |view, window, _| {
                assert!(view.tag_focus[&next].is_focused(window))
            })
            .unwrap();

        // A durable refusal leaves the same draft, rather than just a busy refusal.
        std::fs::write(
            lib.meeting_dir(&synthetic.meeting)
                .unwrap()
                .join("meeting.json"),
            b"invalid json",
        )
        .unwrap();
        window
            .update(&mut visual, |view, window, cx| view.submit_tag(window, cx))
            .unwrap();
        visual.run_until_parked();
        window
            .update(&mut visual, |view, _, cx| {
                assert_eq!(
                    view.tag_input.read(cx).value().as_str(),
                    "text typed while saving"
                );
                assert!(matches!(
                    view.edit_status.get(&EditTarget::Tags),
                    Some(notice) if notice.kind() == StatusKind::Failed
                        && view.notice_text(notice, cx).starts_with("Couldn't add the tag.")
                ));
            })
            .unwrap();
    }

    #[gpui::test]
    fn row_commands_open_rename_and_tag_with_keyboard_cancellation(cx: &mut TestAppContext) {
        let (window, _, lib, synthetic, _dir) = fixture::open_edited(cx, |_, _| {});
        let mut reference = lib.load_meeting(&synthetic.meeting).unwrap();
        reference.id = MeetingId::random();
        reference.tags = vec!["Release".into()];
        lib.write(|tx| {
            tx.create_meeting_dir(&reference)?;
            tx.save_meeting(&reference)?;
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        window
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        draw(&mut visual);
        let center = fixture::meeting_control_bounds(&mut visual, "meeting-title").center();
        // GPUI's desktop gesture dispatch uses the mouse-down click count.
        visual.update(|window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    position: center,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 2,
                    first_mouse: false,
                }),
                cx,
            );
        });
        draw(&mut visual);
        window
            .update(&mut visual, |view, window, cx| {
                let input = &view
                    .rename
                    .as_ref()
                    .expect("double-click opens the editor")
                    .0;
                assert!(input.read(cx).focus_handle(cx).is_focused(window));
                input.update(cx, |input, cx| {
                    input.set_value("Synthetic draft", window, cx)
                });
            })
            .unwrap();
        draw(&mut visual);
        window
            .update(&mut visual, |view, window, cx| {
                view.rename_save_focus.focus(window, cx);
            })
            .unwrap();
        assert!(focused(&mut visual, "rename-save"));
        window
            .update(&mut visual, |view, _, cx| {
                view.busy = Some((EditTarget::Title, Key::MeetingWaitTitle));
                cx.notify();
            })
            .unwrap();
        assert!(focused(&mut visual, "rename-save"));
        visual.simulate_keystrokes("escape");
        window
            .update(&mut visual, |view, window, cx| {
                assert!(view.rename.is_none());
                assert!(view.title_focus.is_focused(window));
                view.busy = None;
                view.open_library_command(crate::views::library::RowCommand::AddTag, window, cx);
                assert!(view.tag_open);
                view.tag_input
                    .update(cx, |input, cx| input.set_value("PLANNING, re", window, cx));
                assert_eq!(view.tag_suggestions(cx), ["Release"]);
            })
            .unwrap();
        draw(&mut visual);
        visual.simulate_keystrokes("escape");
        window
            .update(&mut visual, |view, window, cx| {
                assert!(!view.tag_open);
                assert!(view.add_tag_focus.is_focused(window));
                view.open_library_command(crate::views::library::RowCommand::Rename, window, cx);
                assert!(view.rename.is_some());
            })
            .unwrap();
    }

    #[gpui::test]
    fn saved_notes_survive_tab_switch_undo_and_concurrent_changes(cx: &mut TestAppContext) {
        let (meeting, visual, _app, lib, synthetic, _dir) =
            fixture::open_edited_rooted(cx, |m, _| m.notes_body = None);
        let id = &synthetic.meeting;
        meeting.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Notes, cx);
            view.notes
                .input
                .update(cx, |i, cx| i.set_value("First draft", window, cx));
            view.set_tab(MeetingTab::Transcript, cx);
            view.set_tab(MeetingTab::Notes, cx);
            view.save_notes(window, cx);
        });
        visual.run_until_parked();
        assert_eq!(
            lib.load_meeting(id).unwrap().notes_body.as_deref(),
            Some("First draft")
        );
        meeting.update_in(visual, |v, w, cx| v.replay_edit(false, w, cx));
        visual.run_until_parked();
        assert!(lib.load_meeting(id).unwrap().notes_body.is_none());
        meeting.update_in(visual, |v, w, cx| {
            v.notes
                .input
                .update(cx, |i, cx| i.set_value("Unsaved", w, cx))
        });
        ops::with_index(&lib, |tx, index| {
            ops::set_meeting_notes(tx, index, id, Some("Another edit"), None)
        })
        .unwrap();
        meeting.update_in(visual, |v, w, cx| v.reload(w, cx));
        visual.run_until_parked();
        meeting.update_in(visual, |v, w, cx| v.save_notes(w, cx));
        visual.run_until_parked();
        assert_eq!(
            lib.load_meeting(id).unwrap().notes_body.as_deref(),
            Some("Another edit")
        );
        meeting.read_with(visual, |v, cx| {
            assert_eq!(v.notes.input.read(cx).value().as_str(), "Unsaved")
        });
    }

    #[gpui::test]
    fn adjacent_line_merge_restores_both_lines_on_undo(cx: &mut TestAppContext) {
        let (meeting, visual, _app, _lib, _s, _dir) = fixture::open_edited_rooted(cx, |_, _| {});
        let (before, third) = meeting.read_with(visual, |v, _| {
            let lines = &v.data.as_ref().unwrap().lines;
            (lines.len(), saved_transcript::line_speaker_key(&lines[2]))
        });
        meeting.update_in(visual, |v, w, cx| {
            v.set_tab(MeetingTab::Transcript, cx);
            // In a wide window the speaker rail can be active while the
            // transcript remains visible and accepts merge requests.
            v.set_tab(MeetingTab::Speakers, cx);
            assert_eq!(v.primary_tab, MeetingTab::Transcript);
            v.preview_merge(0, w, cx);
            assert_eq!(v.tab, MeetingTab::Transcript);
            assert!(v.merge_focus.is_focused(w));
            v.open_tag(w, cx);
            v.cancel_transient(w, cx);
            assert!(!v.tag_open && v.pending_merge.is_some());
            v.merge_focus.focus(w, cx);
            v.cancel_transient(w, cx);
            assert!(v.pending_merge.is_none());
            assert_eq!(v.focused_transcript_row(w), Some(0));
            v.preview_merge(0, w, cx);
            assert!(v.pending_merge.is_some());
            v.commit_merge(ops::MergeKeep::First, w, cx);
            // The focused button is gone even if the write later fails.
            assert_eq!(v.focused_transcript_row(w), Some(0));
            // A filter chosen while the merge is being saved stays.
            v.set_transcript_speaker(&third, w, cx);
        });
        visual.run_until_parked();
        meeting.read_with(visual, |v, _| {
            assert_eq!(v.transcript_speaker, third);
            assert!(
                v.last_notice().is_some_and(Notice::succeeded),
                "{:?}",
                v.last_notice()
            );
            assert!(v.data.as_ref().unwrap().lines.len() < before);
        });
        meeting.update_in(visual, |v, w, cx| v.replay_edit(false, w, cx));
        visual.run_until_parked();
        meeting.read_with(visual, |v, _| {
            assert_eq!(v.data.as_ref().unwrap().lines.len(), before)
        });
    }

    #[gpui::test]
    fn meeting_tag_history_excludes_a_write_after_the_edit(cx: &mut TestAppContext) {
        let (window, _, lib, synthetic, _dir) = fixture::open_edited(cx, |_, _| {});
        let id = synthetic.meeting.clone();
        window
            .update(cx, |view, window, cx| {
                view.run_reversible_write(
                    EditTarget::Tags,
                    history::Scope::Tags,
                    MeetingEditKind::AddTag,
                    Key::MeetingWaitTag,
                    window,
                    cx,
                    move |lib, _| {
                        let edit = edit_tags(lib, &id, &["Outline".to_owned()], &[])?;
                        edit_tags(lib, &id, &["Independent".to_owned()], &[])?;
                        Ok(edit)
                    },
                    |_, result, _, _| {
                        result.unwrap();
                        Notice::Done(Key::MeetingEditTagsSaved)
                    },
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, window, cx| view.replay_edit(false, window, cx))
            .unwrap();
        cx.run_until_parked();
        let tags = lib
            .load_meeting(&synthetic.meeting)
            .unwrap()
            .effective_tags();
        assert!(tags.iter().any(|tag| tag == "Independent"));
    }

    #[gpui::test]
    fn meeting_history_replays_tags_and_rejects_a_stale_edit(cx: &mut TestAppContext) {
        let (window, _, lib, synthetic, _dir) = fixture::open_edited(cx, |_, _| {});
        window
            .update(cx, |view, window, cx| {
                view.add_tags(vec!["Outline".to_owned()], window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let tags = || {
            lib.load_meeting(&synthetic.meeting)
                .unwrap()
                .effective_tags()
        };
        assert!(tags().iter().any(|tag| tag == "Outline"));
        window
            .update(cx, |view, window, cx| {
                assert_eq!(
                    view.menu_state(cx).unwrap().undo.unwrap().kind,
                    MeetingEditKind::AddTag
                );
                view.replay_edit(false, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(!tags().iter().any(|tag| tag == "Outline"));
        window
            .update(cx, |view, window, cx| {
                assert_eq!(
                    view.menu_state(cx).unwrap().redo.unwrap().kind,
                    MeetingEditKind::AddTag
                );
                view.replay_edit(true, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(tags().iter().any(|tag| tag == "Outline"));
        edit_tags(&lib, &synthetic.meeting, &["Independent".to_owned()], &[]).unwrap();
        window
            .update(cx, |view, window, cx| view.replay_edit(false, window, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(tags().iter().any(|tag| tag == "Outline"));
        assert!(tags().iter().any(|tag| tag == "Independent"));
        assert!(
            broscribe_core::index::Index::open(lib.root())
                .unwrap()
                .meeting_tags()
                .unwrap()
                .iter()
                .any(|(tag, _)| tag == "Independent")
        );
        window
            .update(cx, |view, _, cx| {
                let notice = &view.edit_status[&EditTarget::Tags];
                assert_eq!(notice.kind(), StatusKind::Failed);
                assert_eq!(
                    view.notice_text(notice, cx),
                    "This changed since. Nothing was undone."
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn export_modal_cancel_and_success_restore_the_export_opener(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let mut saved = lib.load_meeting(&synthetic.meeting).unwrap();
        app.update(cx, |state, cx| state.open_meeting(synthetic.meeting, cx));
        let (main, window) = fixture::meeting_test_shell(cx, app, gpui::size(px(1500.), px(650.)));
        let meeting = main.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = VisualTestContext::from_window(window, cx);
        click(&mut visual, "export-open", Role::Button);
        let tree = visual.update(draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role == "Dialog" && node.name == "Export meeting")
        );
        assert_eq!(
            tree.read(tree.find("export-meeting-description")).0,
            "Label"
        );
        assert!(focused(&mut visual, "export-section-0"));
        visual.simulate_keystrokes("escape");
        assert!(focused(&mut visual, "export-open"));
        assert!(!visual.update(|_, cx| meeting.read(cx).export_form().is_some()));

        click(&mut visual, "export-open", Role::Button);
        let form = visual.update(|_, cx| meeting.read(cx).export_form().unwrap().clone());
        visual.update(|_, cx| form.update(cx, |form, cx| form.toggle_section(0, cx)));
        let tree = visual.update(draw_and_read);
        assert!(tree.all("export-local-note").is_empty());
        assert_eq!(
            tree.read(tree.find("export-no-sections")).1,
            "Choose at least one section."
        );
        visual.update(|_, cx| {
            form.update(cx, |form, cx| {
                form.toggle_section(0, cx);
                form.export(cx);
            })
        });
        let out = dir.path().join("Synthetic export.md");
        // Refused notes reload the page behind the dialog, without a watcher.
        saved.notes_body = Some("Synthetic replacement".into());
        lib.write(|tx| tx.save_meeting(&saved)).unwrap();
        fixture::reply(
            dir.path(),
            json!({ "error": { "code": "notes_changed", "message": "changed" } }),
        );
        cx.simulate_new_path_selection({
            let out = out.clone();
            move |_| Some(out)
        });
        cx.run_until_parked();
        visual.update(|_, cx| {
            let page = meeting.read(cx);
            assert_eq!(
                page.data.as_ref().unwrap().meeting.notes_body,
                saved.notes_body
            );
            assert!(page.export_form().is_some());
        });
        fixture::reply(dir.path(), json!({ "sections":["transcript"] }));
        visual.update(|_, cx| form.update(cx, |form, cx| form.export(cx)));
        cx.simulate_new_path_selection(move |_| Some(out));
        cx.run_until_parked();
        draw(&mut visual);
        assert!(focused(&mut visual, "export-open"));
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("meeting-exported")),
            ("Status", "Exported “Synthetic export.md”.")
        );
        assert_eq!(tree.read(tree.find("show-export")).0, "Button");
        assert!(tree.all("export-form").is_empty());
    }

    #[gpui::test]
    fn recording_deletion_requires_confirmation_and_uses_the_previewed_fence(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let mut saved = lib.load_meeting(&synthetic.meeting).unwrap();
        fixture::with_recording(&mut saved, &synthetic);
        let recording = saved.recording.as_mut().unwrap();
        recording.handling = broscribe_core::schema::Handling::Move;
        std::fs::write(
            lib.meeting_dir(&saved.id).unwrap().join(&recording.path),
            b"synthetic",
        )
        .unwrap();
        lib.write(|tx| tx.save_meeting(&saved)).unwrap();
        fixture::reply(
            dir.path(),
            json!({
                "reason": "override", "recording_fence": "synthetic-fence",
                "meeting_title": saved.title, "meeting_started_at": saved.started_at,
                "moved_original": true
            }),
        );
        app.update(cx, |state, cx| state.open_meeting(saved.id.clone(), cx));
        let (main, window) = fixture::meeting_test_shell(cx, app, gpui::size(px(1100.), px(650.)));
        let meeting = main.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = VisualTestContext::from_window(window, cx);
        let open = |visual: &mut VisualTestContext| {
            visual.update(|window, cx| {
                meeting.update(cx, |view, cx| view.offer_delete_recording(window, cx))
            });
            visual.run_until_parked();
            draw(visual);
            assert!(focused(visual, "delete-recording-cancel"));
        };
        let command = format!(
            "--library {} --json retention delete-now {}",
            lib.root().display(),
            saved.id
        );
        let calls = || {
            std::fs::read_to_string(dir.path().join("args.log"))
                .unwrap()
                .lines()
                .filter(|line| line.starts_with(&command))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let dry_run = format!("{command} --dry-run --record-refusal");
        open(&mut visual);
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("delete-recording-only-copy"))
                .1
                .contains("This is your only copy.")
        );
        fixture::press_key(&mut visual, "enter");
        visual.run_until_parked();
        assert_eq!(calls().as_slice(), std::slice::from_ref(&dry_run));
        if visual.update(|window, cx| window.has_active_dialog(cx)) {
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
        draw(&mut visual);
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(visual.update(|window, cx| meeting.read(cx).delete_focus.is_focused(window)));

        open(&mut visual);
        fixture::reply(dir.path(), json!({"deleted": true}));
        visual.simulate_keystrokes("tab");
        assert!(focused(&mut visual, "delete-recording-confirm"));
        fixture::press_key(&mut visual, "space");
        visual.run_until_parked();
        assert_eq!(
            calls(),
            [
                dry_run.clone(),
                dry_run,
                format!("{command} --yes --expected-recording synthetic-fence"),
            ]
        );
    }

    #[gpui::test]
    fn deletion_rechecks_without_deleting_and_selects_the_next_library_row(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let mut older = lib.load_meeting(&synthetic.meeting).unwrap();
        older.id = MeetingId::random();
        older.title = Some("Second synthetic meeting".into());
        older.started_at -= chrono::TimeDelta::days(1);
        lib.write(|tx| {
            tx.create_meeting_dir(&older)?;
            tx.save_meeting(&older)?;
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
        app.update(cx, |state, cx| {
            state.open_meeting(synthetic.meeting.clone(), cx)
        });
        // The plan would be pending (a job still uses it): Try again.
        fixture::reply(
            dir.path(),
            json!({
                "state": "planned", "dry_run": true,
                "pending_summary": "1 item may still be in use.",
                "pending_details": "/synthetic/.queue/j-1 — may still be in use",
                "pending": { "advice": broscribe_core::cleanup::ADVICE },
            }),
        );
        let (main, window) =
            fixture::meeting_test_shell(cx, app.clone(), gpui::size(px(1100.), px(650.)));
        let meeting = main.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = VisualTestContext::from_window(window, cx);
        visual.update(|window, cx| {
            meeting.update(cx, |view, cx| {
                view.open_library_command(crate::views::library::RowCommand::Delete, window, cx)
            })
        });
        visual.run_until_parked();
        assert_eq!(
            visual
                .update(draw_and_read)
                .nodes
                .iter()
                .find(|node| node.element_id.as_deref() == Some("delete-recovery"))
                .unwrap()
                .name,
            "Try again"
        );
        assert!(focused(&mut visual, "delete-meeting-cancel"));
        fixture::reply(
            dir.path(),
            json!({"state":"planned","dry_run":true,"preview_confirmation":"synthetic-preview"}),
        );
        click(&mut visual, "delete-recovery", Role::Button);
        let command = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert_eq!(
            command
                .lines()
                .filter(|line| line.ends_with("--dry-run --record-refusal"))
                .count(),
            2
        );
        assert!(!command.contains("--yes"));
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("what-goes")), ("Heading", "What goes"));
        assert_eq!(
            tree.read(tree.find("what-stays")),
            ("Heading", "What stays")
        );
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args.log")).unwrap(),
            command
        );

        fixture::reply(
            dir.path(),
            json!({
                "state": "deleted",
                "dry_run": false,
                "left_in_place": [{"path": "/synthetic/shared.wav", "reason": "shared"}],
            }),
        );
        click(&mut visual, "delete-meeting-confirm", Role::Button);
        assert_eq!(
            app.read_with(cx, |state, _| state.route().clone()),
            Route::Meetings
        );
        // ACC-07: focus lands on the list, on the next row, not nowhere.
        visual.run_until_parked();
        visual.update(|window, cx| {
            let library = main.read(cx).library_view().clone();
            assert!(library.focus_handle(cx).contains_focused(window, cx));
            assert_eq!(library.read(cx).selected_meeting(), Some(&older.id));
        });
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("library-deleted-meeting"))
                .1
                .contains("were left in place")
        );
    }

    #[gpui::test]
    fn deleting_meeting_opened_before_library_loads_selects_removed_meetings_neighbour(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        // Build 4 meetings [A, B, C, D] newest-first; C is deleted before Meetings ever loads.
        let base = lib.load_meeting(&synthetic.meeting).unwrap();
        let make = |title: &str, days_ago: i64| {
            let mut m = base.clone();
            m.id = MeetingId::random();
            m.title = Some(title.into());
            m.started_at = base.started_at - chrono::TimeDelta::days(days_ago);
            m
        };
        let a = base.clone();
        let b = make("Meeting B", 1);
        let c = make("Meeting C", 2);
        let d = make("Meeting D", 3);
        lib.write(|tx| {
            for m in [&b, &c, &d] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
            }
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();

        // Connect a daemon with an active live recording so LibraryView already
        // has a `Now` row even though Meetings has not loaded yet.
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                std::sync::Arc::new(crate::daemon::SocketTransport::new(
                    dir.path().to_path_buf(),
                )),
                cx,
            )
        });
        app.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon.update(cx, |daemon, cx| {
            daemon.connected = true;
            daemon.panel.recording = Some(
                serde_json::from_value(json!({
                    "session_id": "s-live-delete",
                    "status": "recording",
                    "started_at": base.started_at,
                    "elapsed_s": 10.0,
                    "app": "zoom",
                    "title": "Active call",
                    "health": {"tracks": []}
                }))
                .unwrap(),
            );
            cx.notify();
        });

        app.update(cx, |state, cx| state.open_meeting(c.id.clone(), cx));
        fixture::reply(
            dir.path(),
            json!({"state":"planned","dry_run":true,"preview_confirmation":"synthetic-preview"}),
        );
        let (main, window) =
            fixture::meeting_test_shell(cx, app.clone(), gpui::size(px(1100.), px(650.)));
        let meeting = main.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let mut visual = VisualTestContext::from_window(window, cx);
        visual.run_until_parked();
        assert_eq!(
            app.read_with(&visual, |s, _| s.search().generation()),
            0,
            "Meetings query stays deferred while on Meeting C"
        );
        assert!(
            main.read_with(&visual, |m, cx| m.library_view().read(cx).has_meetings()),
            "active live recording already populates the Now row before Meetings loads"
        );

        visual.update(|window, cx| {
            meeting.update(cx, |view, cx| {
                view.open_library_command(crate::views::library::RowCommand::Delete, window, cx)
            })
        });
        visual.run_until_parked();

        // Remove C from the index just as real `broscribe delete --yes` does before navigating.
        broscribe_core::ops::with_index(&lib, |tx, index| {
            index.remove_meeting(tx, &c.id)?;
            Ok(())
        })
        .unwrap();
        fixture::reply(
            dir.path(),
            json!({"state":"deleted","dry_run":false,"left_in_place":[]}),
        );
        click(&mut visual, "delete-meeting-confirm", Role::Button);
        visual.run_until_parked();
        assert_eq!(
            app.read_with(&visual, |state, _| state.route().clone()),
            Route::Meetings
        );
        visual.update(|_, cx| {
            let library = main.read(cx).library_view().clone();
            assert_eq!(
                library.read(cx).selected_meeting(),
                Some(&d.id),
                "deleting C from [A, B, C, D] before Meetings loads must select neighbour D, not Now or A ({})",
                a.id
            );
        });
    }

    #[gpui::test]
    fn a_line_is_bookmarked_with_a_label_and_the_bookmark_removed(cx: &mut TestAppContext) {
        use broscribe_core::schema::Bookmark;
        use gpui::component::dialog::{Cancel, Confirm};
        use saved_transcript::Entry;
        let mark = |at_s: f64, label: &str| Bookmark {
            at_s,
            label: Some(label.into()),
        };
        let (meeting, visual, app, _dir) = fixture::open_edited_in_shell(cx, |m, _| {
            m.bookmarks = vec![mark(10., "First"), mark(40., "After the last line")];
        });
        // A Mac has no key for the line menu, so the line has its own.
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::MacOs, cx);
            cx.bind_keys(keys);
        });
        let lib = app.read_with(visual, |state, _| state.library().clone());
        let id = meeting.read_with(visual, |view, _| view.meeting_id.clone());
        let saved = || lib.load_meeting(&id).unwrap().bookmarks;
        let open = |visual: &mut VisualTestContext| {
            meeting.update_in(visual, |view, window, cx| {
                view.set_tab(MeetingTab::Transcript, cx);
                view.select_transcript_row(1, window, cx);
            });
            draw(visual);
            visual.simulate_keystrokes("b");
            draw(visual);
        };
        let asking = |visual: &mut VisualTestContext| {
            visual.run_until_parked();
            visual.update(|window, cx| window.has_active_dialog(cx))
        };
        open(visual);
        let required = ["Label (optional)", "Cancel", "Add bookmark"];
        kit::assert_tab_region(visual, "Bookmark dialog", "bookmark-body", &required);
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert_eq!(saved().len(), 2);

        // After a refused save the text stays, with the reason beside it.
        // Leaving takes the reason off the line.
        let status = |visual: &mut VisualTestContext, status| {
            lib.write(|tx| {
                tx.update_meeting(&id, |m| {
                    m.processing.status = status;
                    Ok(())
                })
            })
            .unwrap();
            visual.run_until_parked();
        };
        open(visual);
        visual.simulate_input("Second");
        status(visual, ProcessingStatus::Provisional);
        visual.simulate_keystrokes("enter");
        assert!(asking(visual));
        assert!(meeting.read_with(visual, |view, _| view.dialog_open()));
        let refused = visual.update(draw_and_read);
        assert!(!refused.all("bookmark-status").is_empty());
        assert!(refused.all("line-edit-status-1").is_empty());
        assert_eq!(saved().len(), 2);
        visual.simulate_keystrokes("escape");
        assert!(!asking(visual));
        assert!(meeting.read_with(visual, |view, _| view.edit_status.is_empty()));
        status(visual, ProcessingStatus::Done);
        meeting.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();

        // While it saves, the dialog can be neither left nor opened again.
        open(visual);
        visual.simulate_input("Second");
        visual.update(|window, cx| {
            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
            window.dispatch_action(Box::new(Cancel), cx);
        });
        meeting.update_in(visual, |view, window, cx| {
            assert!(view.busy.is_some());
            assert!(view.dialog_open() && window.has_active_dialog(cx));
        });
        assert!(!asking(visual));
        assert!(!meeting.read_with(visual, |view, _| view.dialog_open()));
        meeting.update_in(visual, |view, window, _| {
            assert_eq!(view.focused_transcript_row(window), Some(1));
        });
        let all = [
            mark(10., "First"),
            mark(10., "Second"),
            mark(40., "After the last line"),
        ];
        assert_eq!(saved(), all);

        // Only the first line's speaker is shown, and there is no recording.
        meeting.update_in(visual, |view, window, cx| {
            let line = &view.data.as_ref().unwrap().lines[0];
            let speaker = saved_transcript::line_speaker_key(line);
            view.set_transcript_speaker(&speaker, window, cx);
            assert!(matches!(view.playable(), Playable::Nothing));
        });
        for (index, button) in [(1, "marker-show-1"), (2, "marker-show-2")] {
            meeting.update_in(visual, |view, window, cx| {
                view.set_tab(MeetingTab::Overview, cx);
                view.focus_about(about::Section::Timeline, window, cx);
            });
            kit::dialog_gate::click(visual, button, gpui::Role::Button);
            meeting.update_in(visual, |view, window, _| {
                assert!(view.transcript_visible());
                let row = view.transcript_cursor.unwrap();
                assert_eq!(view.transcript_entries[row], Entry::Marker(index));
                assert!(view.transcript_rows[row].is_focused(window));
            });
        }

        kit::dialog_gate::click(visual, "marker-remove-1", gpui::Role::Button);
        visual.run_until_parked();
        assert_eq!(saved(), [all[0].clone(), all[2].clone()]);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("bookmarks-status")).1, "Saved.");
        for left in [&all[..], &[all[0].clone(), all[2].clone()][..]] {
            meeting.update_in(visual, |view, window, cx| {
                view.replay_edit(false, window, cx)
            });
            visual.run_until_parked();
            assert_eq!(saved(), left);
        }

        // B does nothing where the line menu has no entry for it.
        meeting.update_in(visual, |view, window, cx| {
            view.set_transcript_speaker("", window, cx);
            view.open_transcript_text_edit(0, window, cx);
            view.select_transcript_row(1, window, cx);
        });
        draw(visual);
        visual.simulate_keystrokes("b");
        assert!(!asking(visual));
        meeting.update_in(visual, |view, window, cx| view.cancel_line_edit(window, cx));
        visual.run_until_parked();

        // Saved, but the index refused it: a warning, for the Undo too.
        crate::test_support::reject_meeting_index_updates(&lib);
        let undo = meeting.read_with(visual, |view, _| view.undo_edits.len());
        meeting.update(visual, |view, cx| view.set_tab(MeetingTab::Overview, cx));
        kit::dialog_gate::click(visual, "marker-remove-0", gpui::Role::Button);
        visual.run_until_parked();
        assert_eq!(saved(), [all[2].clone()]);
        meeting.read_with(visual, |view, _| {
            assert_eq!(view.undo_edits.len(), undo + 1);
            let notice = &view.edit_status[&EditTarget::Bookmarks];
            assert_eq!(notice, &Notice::Done(Key::MeetingVoiceIndexFailed));
        });
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx)
        });
        visual.run_until_parked();
        assert_eq!(saved(), [all[0].clone(), all[2].clone()]);
        meeting.read_with(visual, |view, _| {
            assert_eq!((view.undo_edits.len(), view.redo_edits.len()), (undo, 1));
            let notice = &view.edit_status[&EditTarget::Bookmarks];
            assert_eq!(notice, &Notice::Done(Key::MeetingVoiceIndexFailed));
        });

        // Taken away elsewhere meanwhile: Redo says so and changes nothing.
        lib.write(|tx| {
            tx.update_meeting(&id, |m| {
                m.bookmarks.remove(0);
                Ok(())
            })
        })
        .unwrap();
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(true, window, cx)
        });
        visual.run_until_parked();
        assert_eq!(saved(), [all[2].clone()]);
        meeting.read_with(visual, |view, _| {
            assert!(view.redo_edits.is_empty());
            let notice = &view.edit_status[&EditTarget::Bookmarks];
            assert_eq!(notice, &Notice::Failure(Key::MeetingFailureRedoStale));
        });
    }

    #[gpui::test]
    fn an_unfinished_meeting_shows_its_bookmarks_but_does_not_change_them(cx: &mut TestAppContext) {
        let (meeting, visual, _app, _dir) = fixture::open_edited_in_shell(cx, |m, _| {
            m.processing.status = ProcessingStatus::Provisional;
            m.bookmarks = vec![broscribe_core::schema::Bookmark {
                at_s: 10.,
                label: None,
            }];
        });
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
            cx.bind_keys(keys);
        });
        meeting.update_in(visual, |view, window, cx| {
            view.focus_about(about::Section::Timeline, window, cx);
        });
        let tree = visual.update(draw_and_read);
        let remove = &tree.nodes[tree.find("marker-remove-0")];
        assert_eq!(
            remove.description,
            "Wait for this meeting to finish processing."
        );
        meeting.update_in(visual, |view, window, cx| {
            view.select_transcript_row(1, window, cx);
        });
        draw(visual);
        visual.simulate_keystrokes("b");
        draw(visual);
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[gpui::test]
    fn a_long_bookmark_wraps_in_the_list_and_in_the_transcript(cx: &mut TestAppContext) {
        let long = "A long synthetic label ".repeat(20);
        let (meeting, visual, _app, _dir) = fixture::open_edited_in_shell(cx, |m, _| {
            m.bookmarks = ["Short", &long, "Short"]
                .map(|label| ops::bookmark(1., Some(label)))
                .into();
        });
        meeting.update_in(visual, |view, window, cx| {
            view.focus_about(about::Section::Timeline, window, cx);
        });
        draw(visual);
        let tops = ["about-marker-0", "about-marker-1", "about-marker-2"]
            .map(|id| visual.debug_bounds(id).unwrap().top());
        assert!(tops[2] - tops[1] > (tops[1] - tops[0]) * 2., "{tops:?}");
        meeting.update(visual, |view, cx| view.set_tab(MeetingTab::Transcript, cx));
        draw(visual);
        let rows = meeting.read_with(visual, |view, _| {
            let first = view.transcript_item(0);
            [first, first + 1].map(|ix| view.transcript_list.bounds_for_item(ix).unwrap())
        });
        assert!(rows[1].size.height > rows[0].size.height, "{rows:?}");
    }

    #[gpui::test]
    fn playable_notes_start_at_the_same_left_edge_at_largest(cx: &mut TestAppContext) {
        use broscribe_core::schema::{Bookmark, Note};
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state(cx, dir.path());
        let id = &synthetic.meeting;
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        std::fs::write(lib.meeting_dir(id).unwrap().join("audio.m4a"), b"synthetic").unwrap();
        meeting.bookmarks = vec![Bookmark {
            at_s: 2.,
            label: Some("Short".into()),
        }];
        meeting.notes = vec![Note {
            at_s: 2.5,
            text: "A substantially longer synthetic note for the meeting".into(),
        }];
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        app.update(cx, |state, cx| state.open_meeting(id.clone(), cx));
        let (shell, window) = fixture::meeting_test_shell(
            cx,
            app.clone(),
            gpui::size(1440_u32.into(), 900_u32.into()),
        );
        let visual = &mut VisualTestContext::from_window(window, cx);
        fixture::shell_text_size(&app, visual, broscribe_core::config::ReadingSize::Largest);
        let view = shell.read_with(visual, |shell, _| shell.meeting_view().unwrap().clone());
        view.update_in(visual, |view, window, cx| {
            view.focus_about(about::Section::Timeline, window, cx);
        });
        draw(visual);
        let tree = visual.update(draw_and_read);
        tree.find("about-marker-0");
        tree.find("about-marker-1");
        assert!(
            tree.assert_button_label("overview-marker-0", "0:02")
                .name
                .contains("Short")
        );
        assert!(
            tree.assert_button_label("overview-marker-1", "0:02")
                .name
                .contains("A substantially longer synthetic note")
        );
        assert_eq!(
            visual.debug_bounds("about-marker-0").unwrap().left(),
            visual.debug_bounds("about-marker-1").unwrap().left()
        );
        for stop in [
            "overview-marker-0",
            "marker-show-0",
            "marker-remove-0",
            "overview-marker-1",
            "marker-show-1",
        ] {
            visual.simulate_keystrokes("tab");
            assert!(focused(visual, stop), "{stop}");
        }
    }

    #[gpui::test]
    fn marker_focus_follows_the_same_duplicate_after_an_earlier_insertion(cx: &mut TestAppContext) {
        use broscribe_core::schema::Bookmark;
        use saved_transcript::Entry;
        let mark = |at_s| Bookmark {
            at_s,
            label: Some("Note".into()),
        };
        let (handle, _, lib, f, _dir) = fixture::open_edited(cx, |meeting, _| {
            meeting.bookmarks = vec![mark(30.), mark(30.)];
        });
        handle
            .update(cx, |view, window, cx| {
                let row = view
                    .transcript_entries
                    .iter()
                    .position(|e| *e == Entry::Marker(1))
                    .unwrap();
                view.transcript_cursor = Some(row);
                view.transcript_rows[row].focus(window, cx);
            })
            .unwrap();
        lib.write(|tx| {
            let mut m = tx.load_meeting(&f.meeting)?;
            m.bookmarks.push(mark(10.));
            tx.save_meeting(&m)
        })
        .unwrap();
        handle
            .update(cx, |view, window, cx| view.reload(window, cx))
            .unwrap();
        cx.run_until_parked();
        handle
            .update(cx, |view, window, _| {
                let row = view.transcript_cursor.unwrap();
                assert_eq!(view.transcript_entries[row], Entry::Marker(2));
                assert_eq!(view.focused_transcript_row(window), Some(row));
            })
            .unwrap();
    }

    #[gpui::test]
    fn meeting_sections_markers_and_idle_position_restore_for_the_session(cx: &mut TestAppContext) {
        use broscribe_core::schema::{Bookmark, Note};
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::listing_cli(),
        );
        let mut meeting = lib.load_meeting(&synthetic.meeting).unwrap();
        meeting.bookmarks = vec![Bookmark {
            at_s: 2.,
            label: Some("Open question".into()),
        }];
        meeting.notes = vec![Note {
            at_s: 7.,
            text: "Read synthetic test".into(),
        }];
        meeting.segments.extend((10..100).map(|id| {
            broscribe_core::schema::Segment::new(
                id,
                "t0",
                Some(SpeakerId::new(id % 2 + 1).unwrap()),
                f64::from(id) * 5.,
                f64::from(id) * 5. + 2.,
                format!("Invented line {id}"),
            )
        }));
        meeting.duration_s = 510.;
        meeting.set_review_notes(ReviewSource::LivePreview, ["Check the notes".to_owned()]);
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        app.update(cx, |state, cx| {
            state.open_meeting(synthetic.meeting.clone(), cx)
        });
        let first = cx.add_window({
            let app = app.clone();
            let id = synthetic.meeting.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(first.into(), cx);
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("meeting-tabs")), ("TabList", "Meeting"));
        assert_eq!(
            tree.read(tree.find("meeting-rail")),
            ("Region", "Speakers and bookmarks")
        );
        assert_eq!(
            tree.read(tree.find("overview-review-note-0")),
            ("Note", "Check the notes")
        );
        assert!(tree.all("overview-new-review-notes").is_empty());
        assert_eq!(
            tree.read(tree.find("about-speakers")),
            ("Button", "Who spoke")
        );
        assert_eq!(
            tree.read(tree.find("about-timeline")).1,
            "Bookmarks and notes · 1 bookmark · 1 note"
        );

        meeting.set_review_notes(
            ReviewSource::LivePreview,
            [
                "Check the notes".to_owned(),
                "New synthetic review note".to_owned(),
            ],
        );
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        first
            .update(&mut visual, |view, window, cx| view.reload(window, cx))
            .unwrap();
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("overview-new-review-notes-1")),
            ("Status", "1 new review note")
        );
        first
            .update(&mut visual, |view, _, cx| {
                view.set_tab(MeetingTab::Transcript, cx);
                view.set_tab(MeetingTab::Overview, cx);
            })
            .unwrap();
        assert!(
            visual
                .update(draw_and_read)
                .all("overview-new-review-notes-1")
                .is_empty()
        );

        first
            .update(&mut visual, |view, window, cx| {
                let keys = crate::ui::keymap::key_bindings_for(
                    broscribe_platform::HostPlatform::Windows,
                    cx,
                );
                cx.bind_keys(keys);
                view.detail_focus.focus(window, cx);
            })
            .unwrap();
        visual.simulate_keystrokes("ctrl-tab");
        let tree = visual.update(draw_and_read);
        assert_eq!(
            first.read_with(&visual, |view, _| view.tab()).unwrap(),
            MeetingTab::Transcript
        );
        assert_eq!(
            tree.read(tree.find("marker-0")),
            ("Note", "Bookmark · 2 seconds · Open question")
        );
        first
            .update(&mut visual, |view, window, cx| {
                assert_eq!(
                    view.transcript_entries[0],
                    saved_transcript::Entry::Marker(0)
                );
                assert_eq!(
                    view.transcript_entries[2],
                    saved_transcript::Entry::Marker(1)
                );
                view.select_transcript_row(0, window, cx);
                view.seek(18., window, cx);
                view.transcript_list.scroll_to(gpui::ListOffset {
                    item_ix: 20,
                    offset_in_item: px(0.),
                });
            })
            .unwrap();
        // The header sits on the desk and the transcript in a card below it:
        // the card's edge lines up with the title, the lines sit inside it.
        let title = fixture::meeting_control_bounds(&mut visual, "meeting-title");
        let rail = visual.debug_bounds("meeting-rail").unwrap();
        let card = visual.debug_bounds("meeting-transcript-card").unwrap();
        let transcript = fixture::meeting_control_bounds(&mut visual, "transcript");
        assert_eq!(card.left(), title.left());
        assert!(card.right() <= rail.left());
        assert!(transcript.left() > card.left());
        draw(&mut visual);
        first
            .update(&mut visual, |view, window, _| {
                assert_eq!(view.transcript_list.logical_scroll_top().item_ix, 20);
                window.remove_window();
            })
            .unwrap();
        visual.run_until_parked();
        let reopened =
            cx.add_window(move |window, cx| MeetingView::new(app, synthetic.meeting, window, cx));
        cx.run_until_parked();
        reopened
            .update(cx, |view, _, _| {
                assert_eq!(view.tab, MeetingTab::Transcript);
                assert_eq!(view.playback.position_s, 18.);
                assert!(!view.playback.playing);
                assert_eq!(view.transcript_list.logical_scroll_top().item_ix, 20);
            })
            .unwrap();
    }

    #[gpui::test]
    fn r20_a_native_pause_after_finish_does_not_restart_the_meeting(cx: &mut TestAppContext) {
        let audio_dir = tempfile::tempdir().unwrap();
        let audio = audio_dir.path().join("audio.m4a");
        std::fs::write(&audio, b"synthetic").unwrap();
        let (_, app, _, _, _dir) = fixture::open_edited(cx, |meeting, synthetic| {
            fixture::with_recording(meeting, synthetic);
            let recording = meeting.recording.as_mut().unwrap();
            recording.handling = broscribe_core::schema::Handling::Reference;
            recording.path = audio;
            recording.sha256 = broscribe_core::schema::sha256_hex(b"synthetic");
        });
        let (main, window) =
            fixture::meeting_test_shell(cx, app.clone(), gpui::size(px(1400.), px(800.)));
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        let meeting = main.read_with(&visual, |main, _| main.meeting_view().unwrap().clone());
        visual.update(|window, cx| {
            window.activate_window();
            crate::menu::install_app_menu(Some(&app), |_, _| {}, cx);
        });
        meeting.update_in(&mut visual, |view, window, cx| {
            view.playback.loaded = true;
            view.playback.playing = true;
            view.detail_focus.focus(window, cx);
            cx.notify();
        });
        let pause = native_meeting_test_action(&mut visual, "Meeting", "Pause");
        visual.update(|window, cx| {
            meeting.update(cx, |view, _| {
                view.playback.loaded = false;
                view.playback.playing = false;
                view.playback.finished = true;
                view.playback.position_s = view.duration();
            });
            window.dispatch_action(pause, cx);
        });
        visual.run_until_parked();
        meeting.read_with(&visual, |view, _| {
            assert!(view.playback.finished && !view.playback.playing && !view.playback.preparing);
            assert_eq!(view.playback.position_s, view.duration());
        });
    }

    #[gpui::test]
    fn r20_native_history_does_not_replace_the_named_edit_with_another_of_the_same_name(
        cx: &mut TestAppContext,
    ) {
        let (_, app, lib, synthetic, _dir) = fixture::open_edited(cx, |_, _| {});
        let (main, window) =
            fixture::meeting_test_shell(cx, app.clone(), gpui::size(px(1400.), px(800.)));
        let mut visual = gpui::VisualTestContext::from_window(window, cx);
        let meeting = main.read_with(&visual, |main, _| main.meeting_view().unwrap().clone());
        visual.update(|window, cx| {
            window.activate_window();
            crate::menu::install_app_menu(Some(&app), |_, _| {}, cx);
        });
        let add_tag = |visual: &mut gpui::VisualTestContext, tag: &str| {
            meeting.update_in(visual, |view, window, cx| {
                view.detail_focus.focus(window, cx);
                view.add_tags(vec![tag.to_owned()], window, cx);
            });
            visual.run_until_parked();
        };
        let tags = || {
            lib.load_meeting(&synthetic.meeting)
                .unwrap()
                .effective_tags()
        };
        let dismiss_stale_history_alert = |visual: &mut gpui::VisualTestContext| {
            let tree = visual.update(draw_and_read);
            let alert = &tree.nodes[tree.find("command-notice")];
            assert_eq!(alert.role, "Alert");
            assert_eq!(
                alert.name,
                "Menu command unavailable. The meeting edit changed. Open the menu again to see what can be undone or redone."
            );
            assert!(!visual.has_pending_prompt());
            kit::dialog_gate::click(visual, "dismiss-command-notice", Role::Button);
            visual.run_until_parked();
        };
        add_tag(&mut visual, "First");
        let old = native_meeting_test_action(&mut visual, "Edit", "Undo Add Tag");
        add_tag(&mut visual, "Second");
        visual.update(|window, cx| window.dispatch_action(old, cx));
        visual.run_until_parked();
        assert!(tags().iter().any(|tag| tag == "Second"));
        dismiss_stale_history_alert(&mut visual);
        let current = native_meeting_test_action(&mut visual, "Edit", "Undo Add Tag");
        visual.update(|window, cx| window.dispatch_action(current, cx));
        visual.run_until_parked();
        assert!(!tags().iter().any(|tag| tag == "Second"));
        assert!(tags().iter().any(|tag| tag == "First"));

        let old_redo = native_meeting_test_action(&mut visual, "Edit", "Redo Add Tag");
        let undo_first = native_meeting_test_action(&mut visual, "Edit", "Undo Add Tag");
        visual.update(|window, cx| window.dispatch_action(undo_first, cx));
        visual.run_until_parked();
        visual.update(|window, cx| window.dispatch_action(old_redo, cx));
        visual.run_until_parked();
        assert!(!tags().iter().any(|tag| tag == "First" || tag == "Second"));
        dismiss_stale_history_alert(&mut visual);
        let redo_first = native_meeting_test_action(&mut visual, "Edit", "Redo Add Tag");
        visual.update(|window, cx| window.dispatch_action(redo_first, cx));
        visual.run_until_parked();
        assert!(tags().iter().any(|tag| tag == "First"));
        assert!(!tags().iter().any(|tag| tag == "Second"));
    }

    #[gpui::test]
    fn r20_native_copy_reads_the_focused_transcript_row(cx: &mut TestAppContext) {
        let (meeting, visual, app, _dir) = fixture::open_edited_in_shell(cx, |_, _| {});
        visual.update(|_, cx| crate::menu::install_app_menu(Some(&app), |_, _| {}, cx));
        meeting.update_in(visual, |view, window, cx| {
            view.select_transcript_row(0, window, cx)
        });
        let copy = native_meeting_test_action(visual, "Edit", "Copy");
        visual.simulate_keystrokes("down");
        visual.run_until_parked();
        let expected = visual.update(|window, cx| {
            let view = meeting.read(cx);
            assert_eq!(view.focused_transcript_row(window), Some(1));
            view.data.as_ref().unwrap().lines[1].text.clone()
        });
        visual.update(|window, cx| window.dispatch_action(copy, cx));
        visual.run_until_parked();
        let copied = visual.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap());
        assert!(copied.ends_with(&expected));
    }

    fn native_meeting_test_action(
        visual: &mut gpui::VisualTestContext,
        group: &str,
        label: &str,
    ) -> Box<dyn gpui::Action> {
        visual.run_until_parked();
        visual.update(|_, cx| {
            cx.get_menus()
                .unwrap()
                .into_iter()
                .find(|menu| menu.name == group)
                .unwrap()
                .items
                .into_iter()
                .find_map(|item| match item {
                    gpui::OwnedMenuItem::Action {
                        name,
                        action,
                        disabled: false,
                        ..
                    } if name == label => Some(action),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {group} → {label}"))
        })
    }

    #[test]
    fn meeting_menu_tracks_availability_and_playback() {
        let entries = |state| {
            command_menu(
                state,
                broscribe_platform::HostPlatform::MacOs,
                crate::i18n::Locale::EnUs,
            )
            .into_iter()
            .filter_map(|item| match item {
                gpui::MenuItem::Action { name, disabled, .. } => Some((name.to_string(), disabled)),
                _ => None,
            })
            .collect::<Vec<_>>()
        };
        assert!(entries(None).iter().all(|(_, disabled)| *disabled));
        let named = MeetingMenuState {
            find_matches: false,
            copy_line: false,
            audio: true,
            playing: true,
            has_lines: true,
            summary: true,
            transcribe_block: None,
            name_voices_block: Some(crate::i18n::Key::MenuReasonNoVoicesWaiting),
            recording_kept: false,
            recording_keep_reason: None,
            has_neighbour: [false, false],
            undo: None,
            redo: None,
            typing: false,
        };
        let unnamed = MeetingMenuState {
            name_voices_block: None,
            ..named
        };
        assert!(entries(Some(unnamed)).contains(&("Name Voices".into(), false)));
        let entries = entries(Some(named));
        assert_eq!(entries[3], ("Pause".into(), false));
        assert!(entries.contains(&("Name Voices".into(), true)));
        assert!(entries.contains(&("Regenerate Summary…".into(), false)));
        assert!(entries.contains(&("Show Recording in Finder".into(), false)));
        assert_eq!(entries.last().unwrap(), &("Delete Meeting".into(), false));
        assert!(
            entries
                .iter()
                .all(|(name, _)| !name.starts_with("Export") && !name.starts_with("Find"))
        );
    }

    #[gpui::test]
    fn inline_transcript_text_edit_saves_restores_cancels_and_undoes(cx: &mut TestAppContext) {
        let (meeting, visual, _app, lib, synthetic, _dir) =
            fixture::open_edited_rooted(cx, |_, _| {});
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::MacOs, cx);
            cx.bind_keys(keys);
        });
        let original = meeting.read_with(visual, |view, _| {
            view.data.as_ref().unwrap().lines[0].text.clone()
        });
        meeting.update_in(visual, |view, window, cx| {
            view.select_transcript_row(0, window, cx);
        });
        draw(visual);

        // E opens the inline text editor and marks the focus as typing.
        visual.simulate_keystrokes("e");
        visual.run_until_parked();
        draw(visual);
        visual.update(|window, cx| {
            let view = meeting.read(cx);
            assert!(view.line_edit.as_ref().is_some_and(|e| e.text().is_some()));
            let menu = view.menu_state_for_focus(window, cx).unwrap();
            assert!(menu.typing);
            assert!(menu.undo.is_none());
        });

        // Clearing the draft reveals the placeholder. A language change
        // should neither restore the original words nor leave the editor.
        let textarea = meeting.read_with(visual, |view, _| view.text_edit_textarea());
        textarea.update_in(visual, |input, window, cx| input.set_value("", window, cx));
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
                assert!(textarea.read(cx).value().is_empty());
                assert!(textarea.read(cx).focus_handle(cx).is_focused(window));
                assert!(
                    gpui::base::test_support::snapshots(window)
                        .iter()
                        .any(|node| {
                            node.placeholder() == Some(i18n::t_in(locale, Key::MeetingLineText))
                        }),
                    "{locale:?}"
                );
            });
        }

        // Escape cancels and returns focus to the transcript row.
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        draw(visual);
        visual.update(|window, cx| {
            let view = meeting.read(cx);
            assert!(view.line_edit.is_none());
            assert_eq!(view.focused_transcript_row(window), Some(0));
        });

        // Re-open, edit text, and save.
        visual.simulate_keystrokes("e");
        visual.run_until_parked();
        meeting.update_in(visual, |view, window, cx| {
            let textarea = view.text_edit_textarea();
            textarea.update(cx, |state, cx| {
                state.set_value("Corrected synthetic greeting", window, cx);
            });
            view.submit_transcript_text_edit(window, cx);
        });
        visual.run_until_parked();
        draw(visual);
        visual.update(|window, cx| {
            assert_eq!(meeting.read(cx).focused_transcript_row(window), Some(0));
        });

        meeting.read_with(visual, |view, _| {
            assert!(view.line_edit.is_none());
            let line = &view.data.as_ref().unwrap().lines[0];
            assert_eq!(line.text, "Corrected synthetic greeting");
            assert!(line.edited);
        });
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.read(tree.find("line-edited-0")), ("Label", "edited"));
        let saved = lib.load_meeting(&synthetic.meeting).unwrap();
        assert_eq!(saved.segments[0].text, "Corrected synthetic greeting");
        assert_eq!(
            saved.segments[0].original_text.as_deref(),
            Some(original.as_str())
        );

        // Meeting Undo reverts the text edit; Redo reapplies it.
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx);
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            let line = &view.data.as_ref().unwrap().lines[0];
            assert_eq!(line.text, original);
            assert!(!line.edited);
        });

        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(true, window, cx);
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            let line = &view.data.as_ref().unwrap().lines[0];
            assert_eq!(line.text, "Corrected synthetic greeting");
            assert!(line.edited);
        });

        // Restore original text from the inline editor clears the edited flag.
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(0, window, cx);
            view.restore_transcript_line_text(0, window, cx);
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            assert!(view.line_edit.is_none());
            let line = &view.data.as_ref().unwrap().lines[0];
            assert_eq!(line.text, original);
            assert!(!line.edited);
        });

        // Changing the speaker filter while an inline editor is open closes it so shortcuts stay active.
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(0, window, cx);
            assert!(view.line_edit.as_ref().is_some_and(|e| e.text().is_some()));
            view.set_transcript_speaker("S2", window, cx);
            assert!(view.line_edit.is_none());
            view.set_transcript_speaker("", window, cx);
        });
    }

    #[gpui::test]
    fn inline_transcript_split_creates_new_voice_moves_to_existing_cancels_and_undoes(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::Word;
        let (meeting, visual, _app, lib, synthetic, _dir) =
            fixture::open_edited_rooted(cx, |meeting, _| {
                meeting.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "synthetic", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "Follow up with {{S99}}."
                    }))
                    .unwrap(),
                );
                let words = ["Alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];
                let seg = &mut meeting.segments[0];
                seg.start = 5.0;
                seg.end = 11.0;
                seg.text = words.join(" ");
                seg.words = words
                    .iter()
                    .enumerate()
                    .map(|(i, w)| Word {
                        text: (*w).to_owned(),
                        start: 5.0 + i as f64,
                        end: 5.0 + i as f64 + 0.9,
                    })
                    .collect();
            });
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::MacOs, cx);
            cx.bind_keys(keys);
        });
        let initial_lines =
            meeting.read_with(visual, |view, _| view.data.as_ref().unwrap().lines.len());
        let initial_speakers = lib.load_meeting(&synthetic.meeting).unwrap().speakers.len();
        let existing_same_track = {
            let m = lib.load_meeting(&synthetic.meeting).unwrap();
            let track = m.segments[0].track.clone();
            let first_speaker = m.segments[0].speaker;
            m.speakers
                .iter()
                .find(|s| s.track == track && Some(s.id) != first_speaker)
                .map(|s| s.id)
                .expect("synthetic meeting has a second speaker on the same track")
        };

        meeting.update_in(visual, |view, window, cx| {
            view.select_transcript_row(0, window, cx);
        });
        draw(visual);

        // S opens the split editor; Escape cancels and returns focus to row 0.
        visual.simulate_keystrokes("s");
        visual.run_until_parked();
        draw(visual);
        meeting.update_in(visual, |view, window, cx| {
            let split = view.line_edit.as_mut().unwrap().split_mut().unwrap();
            assert_eq!(split.next_speaker, Some(100));
            let original = view.data().unwrap().clone();
            let mut exhausted = original.clone();
            std::sync::Arc::make_mut(&mut exhausted.meeting)
                .enrichment
                .as_mut()
                .unwrap()
                .summary = "{{S4294967295}}".into();
            view.apply_load(view.load_generation, Ok(exhausted), window, cx);
            assert_eq!(
                view.line_edit
                    .as_ref()
                    .unwrap()
                    .split()
                    .unwrap()
                    .next_speaker,
                None
            );
            view.submit_transcript_split_edit(window, cx);
            assert!(view.busy.is_none());
            view.apply_load(view.load_generation, Ok(original), window, cx);
        });

        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        draw(visual);
        visual.update(|window, cx| {
            let view = meeting.read(cx);
            assert!(view.line_edit.is_none());
            assert_eq!(view.focused_transcript_row(window), Some(0));
        });

        // Re-open, adjust split point with arrow keys, and split into a new
        // voice, which the filter on the line's own voice would hide.
        meeting.update_in(visual, |view, window, cx| {
            let key = saved_transcript::line_speaker_key(&view.data().unwrap().lines[0]);
            view.set_transcript_speaker(&key, window, cx);
            view.select_transcript_row(0, window, cx);
        });
        draw(visual);
        visual.simulate_keystrokes("s");
        visual.run_until_parked();
        draw(visual);
        let default_ix = meeting.read_with(visual, |view, _| {
            view.line_edit
                .as_ref()
                .unwrap()
                .split()
                .unwrap()
                .split_index
        });
        assert_eq!(default_ix, 3);
        visual.simulate_keystrokes("right");
        assert_eq!(
            meeting.read_with(visual, |view, _| {
                view.line_edit
                    .as_ref()
                    .unwrap()
                    .split()
                    .unwrap()
                    .split_index
            }),
            4
        );
        visual.simulate_keystrokes("left");
        assert_eq!(
            meeting.read_with(visual, |view, _| {
                view.line_edit
                    .as_ref()
                    .unwrap()
                    .split()
                    .unwrap()
                    .split_index
            }),
            3
        );

        meeting.update_in(visual, |view, window, cx| {
            view.submit_transcript_split_edit(window, cx);
        });
        visual.run_until_parked();
        draw(visual);

        visual.update(|window, cx| {
            let view = meeting.read(cx);
            assert!(view.line_edit.is_none());
            let lines = &view.data.as_ref().unwrap().lines;
            assert_eq!(lines.len(), initial_lines + 1);
            assert_eq!(lines[0].text, "Alpha bravo charlie");
            assert_eq!(lines[1].text, "delta echo foxtrot");
            assert_ne!(lines[0].speaker, lines[1].speaker);
            assert_eq!(lines[1].speaker.unwrap().number(), 100);
            assert_eq!(view.focused_transcript_row(window), Some(1));
        });
        assert_eq!(
            lib.load_meeting(&synthetic.meeting).unwrap().speakers.len(),
            initial_speakers + 1
        );

        // Undo reverts to the single line and removes the newly created speaker.
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx);
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            let lines = &view.data.as_ref().unwrap().lines;
            assert_eq!(lines.len(), initial_lines);
            assert_eq!(lines[0].text, "Alpha bravo charlie delta echo foxtrot");
        });
        assert_eq!(
            lib.load_meeting(&synthetic.meeting).unwrap().speakers.len(),
            initial_speakers
        );

        // Redo reapplies the split.
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(true, window, cx);
        });
        visual.run_until_parked();
        assert_eq!(
            meeting.read_with(visual, |view, _| view.data.as_ref().unwrap().lines.len()),
            initial_lines + 1
        );

        // Undo again, then split into an existing same-track speaker without creating a new one.
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx);
        });
        visual.run_until_parked();
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_split_edit(0, window, cx);
            view.line_edit
                .as_mut()
                .unwrap()
                .split_mut()
                .unwrap()
                .target_speaker = Some(existing_same_track);
            view.submit_transcript_split_edit(window, cx);
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            let lines = &view.data.as_ref().unwrap().lines;
            assert_eq!(lines[0].text, "Alpha bravo charlie");
            assert!(
                lines[1].text.starts_with("delta echo foxtrot"),
                "expected second part on existing speaker, got {:?}",
                lines[1].text
            );
            assert_eq!(lines[1].speaker, Some(existing_same_track));
        });
        let saved = lib.load_meeting(&synthetic.meeting).unwrap();
        assert_eq!(saved.speakers.len(), initial_speakers);
        assert_eq!(saved.segments[0].text, "Alpha bravo charlie");
        assert_eq!(saved.segments[1].text, "delta echo foxtrot");
        assert_eq!(saved.segments[1].speaker, Some(existing_same_track));
    }

    #[gpui::test]
    fn transcript_edit_keeps_undo_receipt_when_vector_scheduling_fails_and_can_retry(
        cx: &mut TestAppContext,
    ) {
        let (meeting, visual, _app, lib, synthetic, _dir) =
            fixture::open_edited_rooted(cx, |_, _| {});
        let original = lib.load_meeting(&synthetic.meeting).unwrap().segments[0]
            .text
            .clone();

        // Force `request_vectors` to fail by placing a regular file where its job
        // directory lives, without touching `meeting.json` or SQLite.
        let q = broscribe_core::queue::Queue::open(lib.root()).unwrap();
        let vector_job_id = broscribe_core::queue::JobId::for_key(
            broscribe_core::queue::VECTORS_KIND,
            synthetic.meeting.as_str(),
        );
        let blocker = q.job_dir(&vector_job_id);
        std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        if blocker.is_dir() {
            std::fs::remove_dir_all(&blocker).unwrap();
        }
        std::fs::write(&blocker, b"block-vector-job-dir").unwrap();

        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(0, window, cx);
            let textarea = view.text_edit_textarea();
            textarea.update(cx, |state, cx| {
                state.set_value("Corrected even without vectors", window, cx);
            });
            view.submit_transcript_text_edit(window, cx);
        });
        visual.run_until_parked();
        draw(visual);

        // Save succeeded, undo receipt is retained, and follow-up retry banner is shown.
        assert_eq!(
            lib.load_meeting(&synthetic.meeting).unwrap().segments[0].text,
            "Corrected even without vectors"
        );
        meeting.read_with(visual, |view, _| {
            assert!(view.line_edit.is_none());
            assert_eq!(view.undo_edits.len(), 1);
            assert!(
                view.vector_refresh_failed.is_some(),
                "expected follow-up vector failure banner"
            );
            assert_eq!(view.last_notice().unwrap().kind(), StatusKind::Failed);
        });
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        meeting.read_with(visual, |view, cx| {
            let text = view.notice_text(view.last_notice().unwrap(), cx);
            assert!(
                text.starts_with("Texte de la transcription enregistré. Impossible d’ajouter"),
                "{text}"
            );
        });

        // Undo while the vector blocker is STILL in place must revert the text,
        // move the receipt from Undo to Redo, and keep the follow-up retry banner.
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx);
        });
        visual.run_until_parked();
        draw(visual);
        assert_eq!(
            lib.load_meeting(&synthetic.meeting).unwrap().segments[0].text,
            original
        );
        meeting.read_with(visual, |view, _| {
            assert!(view.undo_edits.is_empty());
            assert_eq!(view.redo_edits.len(), 1);
            assert!(view.vector_refresh_failed.is_some());
            assert_eq!(view.last_notice().unwrap().kind(), StatusKind::Failed);
        });
        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        meeting.read_with(visual, |view, cx| {
            let text = view.notice_text(view.last_notice().unwrap(), cx);
            assert!(
                text.starts_with("Desfeito. Não foi possível colocar"),
                "{text}"
            );
        });

        // Clear the blocker and retry search refresh; both the banner and the row
        // error notice clear while Redo remains intact.
        std::fs::remove_file(&blocker).unwrap();
        meeting.update_in(visual, |view, window, cx| {
            view.retry_vector_refresh(window, cx);
        });
        visual.run_until_parked();
        draw(visual);

        meeting.read_with(visual, |view, cx| {
            assert!(view.vector_refresh_failed.is_none());
            assert!(!view.vector_refresh_retrying);
            assert_eq!(view.redo_edits.len(), 1);
            let notice = view.last_notice().unwrap();
            assert_eq!(notice.kind(), StatusKind::Done);
            assert_eq!(view.notice_text(notice, cx), "Desfeito.");
        });
        assert!(
            q.get(&vector_job_id).is_ok(),
            "retry should enqueue the meeting's vector refresh job"
        );

        // Redo still reapplies the edit cleanly.
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(true, window, cx);
        });
        visual.run_until_parked();
        assert_eq!(
            lib.load_meeting(&synthetic.meeting).unwrap().segments[0].text,
            "Corrected even without vectors"
        );
    }

    #[gpui::test]
    fn transcript_edit_completion_does_not_close_replacement_editor_on_another_line(
        cx: &mut TestAppContext,
    ) {
        let (meeting, visual, _app, lib, synthetic, _dir) =
            fixture::open_edited_rooted(cx, |_, _| {});
        let line1_ids = meeting.read_with(visual, |view, _| {
            let lines = &view.data.as_ref().unwrap().lines;
            assert!(lines.len() >= 2, "synthetic meeting must have >= 2 lines");
            lines[1].segment_ids.clone()
        });

        // Submit an edit on line 0, then cancel it and open a new editor on line 1
        // before line 0's background write completes.
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(0, window, cx);
            let textarea = view.text_edit_textarea();
            textarea.update(cx, |state, cx| {
                state.set_value("Line zero updated", window, cx);
            });
            view.submit_transcript_text_edit(window, cx);
            view.cancel_line_edit(window, cx);
            view.open_transcript_text_edit(1, window, cx);
            let textarea_b = view.text_edit_textarea();
            textarea_b.update(cx, |state, cx| {
                state.set_value("Line one draft preserved", window, cx);
            });
        });

        // Let line 0's write and reload finish.
        visual.run_until_parked();
        draw(visual);

        assert_eq!(
            lib.load_meeting(&synthetic.meeting).unwrap().segments[0].text,
            "Line zero updated"
        );
        meeting.read_with(visual, |view, cx| {
            assert_eq!(view.undo_edits.len(), 1);
            let edit = view
                .line_edit
                .as_ref()
                .filter(|e| e.text().is_some())
                .expect("line 1 editor must remain open");
            assert_eq!(edit.segment_ids, line1_ids);
            assert_eq!(
                edit.text().unwrap().textarea.read(cx).value().as_str(),
                "Line one draft preserved"
            );
        });
    }

    #[gpui::test]
    fn unrelated_meeting_change_during_in_flight_people_reload_does_not_drop_full_reload(
        cx: &mut TestAppContext,
    ) {
        let (meeting, visual, app, lib, synthetic, _dir) =
            fixture::open_edited_rooted(cx, |m, s| {
                m.speakers[0].person_id = Some(s.ana.clone());
                m.speakers[0].assignment = Assignment::Confirmed;
            });
        let person_id = synthetic.ana.clone();
        meeting.read_with(visual, |view, _| {
            let data = view.data.as_ref().unwrap();
            let before = data.people.display_name(&person_id);
            assert!(before.is_some(), "assigned person must be loaded initially");
            assert_ne!(before, Some("Renamed Participant"));
        });

        // Rename the assigned person on disk so a full reload is required to
        // refresh their display name in the open meeting.
        ops::with_index(&lib, |tx, index| {
            let mut person = tx.library().load_person(&person_id)?;
            person.name = "Renamed Participant".into();
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)
        })
        .unwrap();

        // Trigger people_changed (starts full reload N), then immediately
        // trigger an unrelated meetings_changed BEFORE reload N completes.
        // Without `full_reload_pending`, the probe for N+1 would cancel N with
        // `IndexMetadataOnly` and leave the old person name on screen forever.
        app.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    people: true,
                    ..Default::default()
                },
                cx,
            );
        });
        app.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            );
        });
        visual.run_until_parked();
        draw(visual);

        meeting.read_with(visual, |view, _| {
            assert!(!view.full_reload_pending);
            let data = view.data.as_ref().unwrap();
            assert_eq!(
                data.people.display_name(&person_id),
                Some("Renamed Participant"),
                "in-flight full reload must not be superseded by IndexMetadataOnly"
            );
        });
    }

    #[gpui::test]
    fn cross_meeting_recurring_voice_promotion_refreshes_open_meeting(cx: &mut TestAppContext) {
        use crate::views::person_picker::fixtures::sid;
        use broscribe_core::schema::{Centroid, Segment, Source, Speaker};

        let embed_model = broscribe_core::config::Config::default()
            .profile
            .speaker_embedding;
        let embed_model_setup = embed_model.clone();
        let (meeting, visual, app, lib, _synthetic, _dir) =
            fixture::open_edited_rooted(cx, |m, _| {
                // Add an unnamed short speaker (2.0 s < default 10 s minimum)
                // with a speaker centroid so it starts in `too_short`.
                let mut sp = Speaker::new(sid(9), "system");
                sp.talk_s = 2.0;
                sp.assignment = Assignment::None;
                sp.centroid = Some(Centroid::new(&embed_model_setup, &[0.0, 1.0, 0.0, 0.0], 1));
                m.speakers.push(sp);
                m.segments.push(Segment::new(
                    99,
                    "system",
                    Some(sid(9)),
                    50.0,
                    52.0,
                    "Brief remark",
                ));
            });

        // Initially S9 is too short to appear in `needs_names`.
        meeting.read_with(visual, |view, _| {
            let review = view.data.as_ref().unwrap().voice_review.as_ref().unwrap();
            assert!(
                review.too_short.contains(&sid(9)),
                "expected S9 in too_short initially: {review:?}"
            );
            assert!(!review.needs_names.contains(&sid(9)));
        });

        // Save a second meeting with the SAME recurring unnamed voice (9.0 s)
        // so combined speech (2.0 + 9.0 = 11.0 s >= 10 s) promotes S9 into
        // `needs_names` WITHOUT touching the open meeting's `meeting.json`.
        let mut second = Meeting::new(
            lib.new_meeting_id().unwrap(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        second.processing.status = ProcessingStatus::Done;
        let mut sp2 = Speaker::new(sid(1), "system");
        sp2.talk_s = 9.0;
        sp2.assignment = Assignment::None;
        sp2.centroid = Some(Centroid::new(&embed_model, &[0.0, 1.0, 0.0, 0.0], 1));
        second.speakers.push(sp2);
        second.segments.push(Segment::new(
            1,
            "system",
            Some(sid(1)),
            0.0,
            9.0,
            "Follow up remark",
        ));
        ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&second)?;
            tx.save_meeting(&second)?;
            index.upsert_meeting(tx, &second)
        })
        .unwrap();

        app.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            );
        });
        visual.run_until_parked();
        draw(visual);

        meeting.read_with(visual, |view, _| {
            let review = view.data.as_ref().unwrap().voice_review.as_ref().unwrap();
            assert!(
                review.needs_names.contains(&sid(9)),
                "recurring voice promotion in another meeting must promote S9 in open meeting: {review:?}"
            );
            assert!(!review.too_short.contains(&sid(9)));
        });
    }

    #[gpui::test]
    fn transcript_actions_work_after_using_the_speakers_rail(cx: &mut TestAppContext) {
        use broscribe_core::schema::Word;
        let (meeting, visual, _app, _lib, _s, _dir) =
            fixture::open_edited_rooted(cx, |meeting, _| {
                let segment = &mut meeting.segments[0];
                segment.text = "Alpha bravo".into();
                segment.words = [("Alpha", 5.0), ("bravo", 6.5)]
                    .map(|(text, start)| Word {
                        text: text.into(),
                        start,
                        end: start + 1.0,
                    })
                    .into();
            });
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
            cx.bind_keys(keys);
        });
        fixture::click_meeting_control(visual, "speaker-details-1");
        visual.simulate_keystrokes("escape");
        meeting.update_in(visual, |view, window, cx| {
            assert!(!view.stacked);
            assert_eq!(
                (view.tab, view.primary_tab),
                (MeetingTab::Speakers, MeetingTab::Transcript)
            );
            view.select_transcript_row(1, window, cx);
            assert!(view.detail_focus() == &view.transcript_rows[1]);
        });
        draw(visual);
        visual.simulate_keystrokes("shift-f10");
        let copy = fixture::menu_item(visual, "Copy line").center();
        visual.simulate_click(copy, gpui::Modifiers::none());
        visual.run_until_parked();
        let copied = visual.read_from_clipboard().and_then(|item| item.text());
        assert!(copied.is_some_and(|text| text.ends_with("line 2")));

        // A split hands focus to the new line, still beside the rail.
        meeting.update_in(visual, |view, window, cx| {
            assert_eq!(view.tab, MeetingTab::Speakers);
            view.open_transcript_split_edit(0, window, cx);
            view.submit_transcript_split_edit(window, cx);
        });
        visual.run_until_parked();
        meeting.update_in(visual, |view, window, _| {
            assert_eq!(view.data.as_ref().unwrap().lines[1].text, "bravo");
            assert_eq!(view.focused_transcript_row(window), Some(1));
        });
    }

    #[gpui::test]
    fn typed_line_text_survives_the_rail_a_regrouping_and_other_tabs(cx: &mut TestAppContext) {
        use crate::views::person_picker::fixtures;
        let (meeting, visual, _app, lib, s, _dir) = fixture::open_edited_rooted(cx, |_, _| {});
        let id = &s.meeting;
        let typed = |visual: &mut gpui::VisualTestContext| {
            meeting.read_with(visual, |view, cx| {
                let edit = view.line_edit.as_ref()?.text()?;
                Some(edit.textarea.read(cx).value().to_string())
            })
        };
        let kept = Some("Synthetic correction".to_owned());

        fixture::type_in_line(&meeting, visual, 0, "Synthetic correction");
        for control in ["speaker-details-1", "speaker-name-1"] {
            fixture::click_meeting_control(visual, control);
            assert_eq!(typed(visual), kept, "{control}");
            visual.simulate_keystrokes("escape");
        }
        // A background voice check groups two speakers.
        let fence = SpeakerFence::of(&lib.load_meeting(id).unwrap());
        ops::with_index(&lib, |tx, index| {
            ops::group_speakers(
                tx,
                index,
                id,
                fixtures::sid(1),
                &[fixtures::sid(3)],
                GroupOrigin::Auto { score: 0.9 },
                &fence,
                &fixtures::voice_model(),
                None,
            )
        })
        .unwrap();
        meeting.update_in(visual, |view, window, cx| view.reload(window, cx));
        visual.run_until_parked();
        assert_eq!(typed(visual), kept);
        meeting.update_in(visual, |view, window, cx| {
            assert_ne!(view.shown_fence(), Some(fence));
            view.submit_transcript_text_edit(window, cx);
            view.open_picker(NamingTarget::Speaker(fixtures::sid(1)), None, window, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let picker = meeting.read(cx).picker().unwrap().read(cx);
            assert!(picker.search_focused(window, cx), "the save took the focus");
        });
        assert_eq!(typed(visual), None);
        assert_eq!(
            lib.load_meeting(id).unwrap().segments[0].text,
            "Synthetic correction"
        );
        assert!(visual.update(|_, cx| pending_notes(cx)).is_none());

        fixture::type_in_line(&meeting, visual, 1, "Second correction");
        meeting.update(visual, |view, cx| view.set_tab(MeetingTab::Overview, cx));
        assert_eq!(typed(visual), None);
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id.clone()));
        meeting.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Transcript, cx);
            view.open_transcript_text_edit(1, window, cx);
        });
        assert_eq!(typed(visual).as_deref(), Some("Second correction"));
        // Cancel is a decision: nothing is kept.
        meeting.update_in(visual, |view, window, cx| view.cancel_line_edit(window, cx));
        assert!(visual.update(|_, cx| pending_notes(cx)).is_none());
    }

    #[gpui::test]
    fn replace_all_writes_what_it_counted_and_leaves_unsaved_line_text(cx: &mut TestAppContext) {
        let said = [
            "Acron ships. An acron!",
            "Call ACRON.",
            "Acrons wait for Acron.",
        ];
        let (meeting, visual, app, lib, s, _dir) = fixture::open_edited_rooted(cx, |meeting, _| {
            for (segment, text) in meeting.segments.iter_mut().zip(said) {
                segment.text = text.into();
            }
        });
        let saved = || {
            let segments = lib.load_meeting(&s.meeting).unwrap().segments;
            segments.into_iter().take(3).map(|segment| segment.text)
        };
        let counted = |visual: &mut VisualTestContext| {
            meeting.read_with(visual, |view, _| {
                (view.replacement.replaced, view.replacement.skipped)
            })
        };
        fixture::type_in_line(&meeting, visual, 1, "Call Acorn now.");
        meeting.update_in(visual, |view, window, cx| {
            view.open_find(window, cx);
            for (input, text) in [(&view.find_input, "acron"), (&view.replace_input, "Acorn")] {
                input.update(cx, |input, cx| input.replace_all(text, window, cx));
            }
        });
        visual.executor().advance_clock(Duration::from_millis(150));
        visual.run_until_parked();
        assert_eq!(counted(visual), (3, 1));

        // A click before Find catches up with its field writes nothing.
        for find in ["call", "acron"] {
            meeting.update_in(visual, |view, window, cx| {
                let input = view.find_input.clone();
                input.update(cx, |input, cx| input.set_value(find, window, cx));
                view.replace_all(window, cx);
                assert!(view.busy.is_none());
            });
        }
        assert_eq!(counted(visual), (3, 1));

        fixture::click_meeting_control(visual, "replace-all");
        visual.run_until_parked();
        assert!(saved().eq(["Acorn ships. An Acorn!", said[1], "Acrons wait for Acorn."]));
        meeting.update_in(visual, |view, _, cx| {
            let edit = view.line_edit.as_ref().unwrap().text().unwrap();
            assert_eq!(edit.textarea.read(cx).value().as_str(), "Call Acorn now.");
            assert_eq!(view.undo_edits.len(), 1);
            let notice = &view.edit_status[&EditTarget::Replace];
            assert_eq!(view.notice_text(notice, cx), "Replaced 3 matches.");
            // Closing the editor without Save or Cancel keeps its text and its line.
            view.set_tab(MeetingTab::Overview, cx);
            view.set_tab(MeetingTab::Transcript, cx);
            view.update_find(cx);
            assert!(view.line_edit.is_none() && view.line_text_unsaved(cx));
        });
        assert_eq!(counted(visual), (0, 1));

        // The new word reaches the Word list. Only an addition is announced.
        let data = app.read_with(visual, |state, _| state.paths().data_dir.clone());
        for (words, said) in [
            (&["acorn"][..], "Replaced 3 matches."),
            (&[], "Word added."),
        ] {
            // Another window added it meanwhile, then took it out again.
            let (config, ()) = Config::update(&data, |config| {
                config.hotwords = words.iter().map(|&word| word.to_owned()).collect();
                Ok(())
            })
            .unwrap();
            if words.is_empty() {
                app.update(visual, |state, cx| state.set_config(config, cx));
                visual.run_until_parked();
            }
            fixture::click_meeting_control(visual, "replace-add-word");
            visual.run_until_parked();
            meeting.read_with(visual, |view, cx| {
                let notice = &view.edit_status[&EditTarget::Replace];
                assert_eq!(view.notice_text(notice, cx), said);
            });
        }
        assert_eq!(Config::load(&data).unwrap().hotwords, ["Acorn"]);

        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx)
        });
        visual.run_until_parked();
        assert!(saved().eq(said));
        assert!(meeting.read_with(visual, |view, cx| view.line_text_unsaved(cx)));
        fixture::click_meeting_control(visual, "line-draft-discard-0");
        assert_eq!(counted(visual), (4, 0));

        meeting.update_in(visual, |view, window, cx| {
            view.replace_input.focus_handle(cx).focus(window, cx)
        });
        // The CLI corrects another line after the count: nothing is written.
        meeting.update_in(visual, |view, window, cx| {
            let input = view.find_input.clone();
            input.update(cx, |input, cx| input.set_value("acrons", window, cx));
            view.update_find(cx);
        });
        assert_eq!(counted(visual), (1, 0));
        let first = &lib.load_meeting(&s.meeting).unwrap().segments[0];
        let edit = ops::SegmentTextEdit {
            fingerprint: ops::segment_fingerprint(first),
            text: "Acron sails.".into(),
        };
        ops::with_index(&lib, |tx, index| {
            ops::edit_transcript_text(tx, index, &s.meeting, &[edit], None, None)
        })
        .unwrap();
        fixture::click_meeting_control(visual, "replace-all");
        visual.run_until_parked();
        assert!(saved().eq(["Acron sails.", said[1], said[2]]));
        assert_eq!(counted(visual), (1, 0));

        meeting.update(visual, |view, cx| {
            let changed = Notice::Failure(Key::MeetingReplaceChanged);
            assert_eq!(view.edit_status[&EditTarget::Replace], changed);
            assert_eq!(view.replace_reason(cx), Key::MeetingReplaceNone);
            view.find_query = "acron,".into();
            assert_eq!(view.replace_reason(cx), Key::MeetingReplaceRule);
        });
        visual.simulate_keystrokes("escape");
        assert!(!meeting.read_with(visual, |view, _| view.find_open));
    }

    #[gpui::test]
    fn text_typed_over_a_grouped_line_is_kept_until_it_is_saved(cx: &mut TestAppContext) {
        use crate::views::person_picker::fixtures;
        let (meeting, visual, _app, lib, s, _dir) =
            fixture::open_edited_rooted(cx, |meeting, _| {
                for segment in &mut meeting.segments[..2] {
                    segment.text = "Yes".into();
                }
            });
        let id = &s.meeting;
        let reload = |visual: &mut VisualTestContext| {
            meeting.update_in(visual, |view, window, cx| view.reload(window, cx));
            visual.run_until_parked();
        };
        let type_yes = |visual: &mut VisualTestContext| {
            meeting.update(visual, |view, _| {
                assert_eq!(view.data.as_ref().unwrap().lines[0].text, "Yes Yes");
            });
            fixture::type_in_line(&meeting, visual, 0, "Yes");
        };
        let fence = SpeakerFence::of(&lib.load_meeting(id).unwrap());
        ops::with_index(&lib, |tx, index| {
            ops::group_speakers(
                tx,
                index,
                id,
                fixtures::sid(1),
                &[fixtures::sid(2)],
                GroupOrigin::Auto { score: 0.9 },
                &fence,
                &fixtures::voice_model(),
                None,
            )
        })
        .unwrap();
        reload(visual);

        // The text is opened again during its save, which leaves the line one
        // segment.
        type_yes(visual);
        meeting.update_in(visual, |view, window, cx| {
            view.submit_transcript_text_edit(window, cx);
            view.set_tab(MeetingTab::Overview, cx);
            view.set_tab(MeetingTab::Transcript, cx);
            view.open_transcript_text_edit(0, window, cx);
            assert!(view.line_text_unsaved(cx));
        });
        visual.run_until_parked();
        meeting.read_with(visual, |view, _| {
            let line = &view.data.as_ref().unwrap().lines[0];
            assert_eq!((line.text.as_str(), line.segment_ids.len()), ("Yes", 1));
        });
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), None);
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx)
        });
        visual.run_until_parked();

        // Ungrouping leaves two lines that each say what was typed over both.
        type_yes(visual);
        let grouped = lib.load_meeting(id).unwrap();
        ops::with_index(&lib, |tx, index| {
            let group = &grouped.speaker_groups[0].id;
            ops::ungroup_speakers(tx, index, id, group, &SpeakerFence::of(&grouped))
        })
        .unwrap();
        reload(visual);
        assert_eq!(visual.update(|_, cx| pending_notes(cx)), Some(id.clone()));
        fixture::click_meeting_control(visual, "line-draft-copy-0");
        let copied = visual.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("Yes"));
    }

    #[gpui::test]
    fn splitting_a_line_keeps_the_text_typed_over_all_of_it(cx: &mut TestAppContext) {
        use broscribe_core::schema::Word;
        let (meeting, visual, _app, _lib, s, _dir) =
            fixture::open_edited_rooted(cx, |meeting, _| {
                let segment = &mut meeting.segments[0];
                segment.text = "Yes Yes".into();
                segment.words = [5.0, 6.5]
                    .map(|start| Word {
                        text: "Yes".into(),
                        start,
                        end: start + 1.0,
                    })
                    .into();
            });
        let pending = |visual: &mut VisualTestContext| visual.update(|_, cx| pending_notes(cx));
        fixture::type_in_line(&meeting, visual, 0, "Yes");
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_split_edit(0, window, cx);
            view.submit_transcript_split_edit(window, cx);
        });
        visual.run_until_parked();
        // The first half keeps the segment's number and says what was typed.
        meeting.read_with(visual, |view, _| {
            let lines = &view.data.as_ref().unwrap().lines;
            assert_eq!(
                (lines[0].text.as_str(), &lines[0].segment_ids),
                ("Yes", &vec![1])
            );
            assert_eq!(lines[1].text, "Yes");
        });
        assert_eq!(pending(visual), Some(s.meeting.clone()));
        meeting.update_in(visual, |view, window, cx| {
            view.replay_edit(false, window, cx)
        });
        visual.run_until_parked();
        assert_eq!(pending(visual), Some(s.meeting));
        fixture::click_meeting_control(visual, "line-draft-edit-0");
        meeting.read_with(visual, |view, cx| {
            let edit = view.line_edit.as_ref().unwrap().text().unwrap();
            assert_eq!(edit.current_text, "Yes Yes");
            assert_eq!(edit.textarea.read(cx).value().as_str(), "Yes");
        });
    }

    fn ten_lines(meeting: &mut Meeting, _: &crate::views::person_picker::fixtures::Synthetic) {
        for n in 4..=10_u32 {
            let mut segment = meeting.segments[n as usize % 3].clone();
            segment.id = n;
            segment.start = f64::from(n) * 5.0;
            segment.end = segment.start + 3.0;
            meeting.segments.push(segment);
        }
    }

    #[gpui::test]
    fn many_kept_lines_leave_the_transcript_its_room(cx: &mut TestAppContext) {
        let (meeting, visual, _app, _lib, _s, _dir) = fixture::open_edited_rooted(cx, ten_lines);
        for line in 0..10 {
            fixture::type_in_line(&meeting, visual, line, &format!("Correction {line}"));
        }
        meeting.update(visual, |view, cx| {
            view.set_tab(MeetingTab::Overview, cx);
            view.set_tab(MeetingTab::Transcript, cx);
        });
        crate::ui::kit::resize(visual, 960., 600.);
        draw(visual);
        meeting.read_with(visual, |view, _| assert!(!view.stacked));
        let list = visual.debug_bounds("transcript-list").unwrap();
        assert!(list.size.height > px(120.), "{list:?}");
        // Tab reaches the last one, and its editor opens where it can be seen.
        assert!(
            (0..80).any(|_| {
                visual.update(|window, cx| window.focus_next(cx));
                focused(visual, "line-draft-edit-9")
            }),
            "Tab never reached the last kept line"
        );
        fixture::click_meeting_control(visual, "line-draft-edit-9");
        let list = visual.debug_bounds("transcript-list").unwrap();
        let editor = visual.debug_bounds("line-text-editor-9").unwrap();
        let shown = list.intersect(&editor).size.height;
        assert!(shown > px(60.), "{editor:?} in {list:?}");
        meeting.update_in(visual, |view, window, cx| view.cancel_line_edit(window, cx));
        crate::ui::kit::resize(visual, 960., 900.);
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Kept lines",
            "line-drafts",
            &["Edit text at 0:05", "Edit text at 0:45"],
        );
    }

    #[gpui::test]
    fn a_narrower_window_keeps_the_pane_in_use(cx: &mut TestAppContext) {
        let (meeting, visual, _app, _lib, _s, _dir) = fixture::open_edited_rooted(cx, ten_lines);
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
            cx.bind_keys(keys);
        });
        // A line editor stays in view, although the list was never scrolled
        // and the narrow page starts at its header. It gets the rail's focus.
        crate::ui::kit::resize(visual, 1440., 1200.);
        fixture::click_meeting_control(visual, "speaker-details-1");
        visual.simulate_keystrokes("escape");
        fixture::type_in_line(&meeting, visual, 5, "Typed");
        let tree = visual.update(draw_and_read);
        assert_ne!(tree.read(tree.find("tab-1")).1, "Transcript");
        fixture::click_meeting_control(visual, "speaker-more-2");
        meeting.read_with(visual, |view, _| {
            assert_eq!(view.tab, MeetingTab::Speakers);
            assert_eq!(view.transcript_list.logical_scroll_top().item_ix, 0);
        });
        crate::ui::kit::resize(visual, 800., 600.);
        draw(visual);
        let list = visual.debug_bounds("transcript-list").unwrap();
        let editor = visual.debug_bounds("line-text-editor-5").unwrap();
        let shown = list.intersect(&editor).size.height;
        assert!(shown > px(60.), "{editor:?} in {list:?}");
        meeting.update_in(visual, |view, window, cx| {
            assert!(view.stacked && view.speaker_menu.is_none());
            let field = view.text_edit_textarea();
            assert!(field.read(cx).focus_handle(cx).is_focused(window));
            view.cancel_line_edit(window, cx);
        });

        // Notes stay while they are typed in, although the rail was used last.
        crate::ui::kit::resize(visual, 1440., 900.);
        draw(visual);
        meeting.update(visual, |view, cx| view.set_tab(MeetingTab::Notes, cx));
        fixture::click_meeting_control(visual, "speaker-details-1");
        visual.simulate_keystrokes("escape");
        let notes = meeting.update_in(visual, |view, window, cx| {
            assert_eq!(view.tab, MeetingTab::Speakers);
            let notes = view.notes.input.read(cx).focus_handle(cx);
            notes.focus(window, cx);
            notes
        });
        crate::ui::kit::resize(visual, 800., 900.);
        draw(visual);
        assert!(visual.debug_bounds("meeting-notes-card").is_some());
        assert!(visual.update(|window, _| notes.is_focused(window)));
        meeting.update(visual, |view, cx| view.set_tab(MeetingTab::Transcript, cx));

        // Menus close, and what opened them has the focus on screen.
        crate::ui::kit::resize(visual, 1440., 900.);
        fixture::click_meeting_control(visual, "speaker-more-2");
        crate::ui::kit::resize(visual, 800., 900.);
        assert!(focused(visual, "speaker-more-2"));
        assert!(meeting.read_with(visual, |view, _| view.speaker_menu.is_none()));

        crate::ui::kit::resize(visual, 1440., 900.);
        draw(visual);
        meeting.update_in(visual, |view, window, cx| {
            assert_eq!(view.tab, MeetingTab::Speakers);
            view.select_transcript_row(1, window, cx);
        });
        draw(visual);
        visual.simulate_keystrokes("shift-f10");
        assert!(meeting.read_with(visual, |view, _| view.transcript_menu.is_some()));
        crate::ui::kit::resize(visual, 800., 900.);
        draw(visual);
        meeting.update_in(visual, |view, window, _| {
            assert!(view.transcript_menu.is_none());
            assert_eq!(view.tab, MeetingTab::Transcript);
            assert_eq!(view.focused_transcript_row(window), Some(1));
        });

        // An editor on another line leaves the focused line selected.
        crate::ui::kit::resize(visual, 1440., 900.);
        draw(visual);
        fixture::type_in_line(&meeting, visual, 0, "Typed");
        meeting.update_in(visual, |view, window, cx| {
            view.select_transcript_row(1, window, cx)
        });
        draw(visual);
        crate::ui::kit::resize(visual, 800., 900.);
        draw(visual);
        let row = |visual: &mut VisualTestContext| {
            visual.update(|window, cx| meeting.read(cx).focused_transcript_row(window))
        };
        assert_eq!(row(visual), Some(1));
        visual.simulate_keystrokes("down");
        assert_eq!(row(visual), Some(2));
    }

    #[gpui::test]
    fn duplicate_segment_id_line_refuses_save_and_restore_without_rewriting_other_speaker(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::Segment;
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let (meeting, visual, _app, lib, s, _dir) =
            fixture::open_edited_rooted(cx, |meeting, _| {
                let mk = |id, speaker, start, end, text: &str, orig: Option<&str>| Segment {
                    original_text: orig.map(str::to_owned),
                    ..Segment::new(id, "system", Some(speaker), start, end, text)
                };
                meeting.segments = vec![
                    mk(7, s1, 1.0, 2.0, "Alpha", Some("Original Alpha")),
                    mk(7, s2, 3.0, 4.0, "Bravo", Some("Original Bravo")),
                    mk(8, s2, 4.0, 5.0, "tail", None),
                ];
            });

        // Second displayed line is S2 "Bravo tail" with segment_ids [7, 8].
        meeting.read_with(visual, |view, _| {
            let data = view.data.as_ref().unwrap();
            assert_eq!(data.lines.len(), 2);
            assert_eq!(data.lines[0].text, "Alpha");
            assert_eq!(data.lines[1].text, "Bravo tail");
            assert_eq!(data.lines[1].segment_ids, vec![7, 8]);
            // Reads keep first-match semantics.
            assert_eq!(data.line_segment_indices(&[7]), Some(vec![0]));
        });

        // Attempt to edit and save the second displayed line ("Bravo tail" -> "Charlie tail").
        let mut opened_for_edit = false;
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(1, window, cx);
            opened_for_edit = view.line_edit.is_some();
            if opened_for_edit {
                let textarea = view.text_edit_textarea();
                textarea.update(cx, |state, cx| {
                    state.set_value("Charlie tail", window, cx);
                });
                view.submit_transcript_text_edit(window, cx);
            }
        });
        visual.run_until_parked();
        assert!(
            !opened_for_edit,
            "duplicate-ID line must be refused when preparing a text edit"
        );
        let after_save = lib.load_meeting(&s.meeting).unwrap();
        assert_eq!(after_save.segments[0].text, "Alpha");
        assert_eq!(
            after_save.segments[0].original_text.as_deref(),
            Some("Original Alpha")
        );
        assert_eq!(after_save.segments[1].text, "Bravo");
        assert_eq!(
            after_save.segments[1].original_text.as_deref(),
            Some("Original Bravo")
        );
        assert_eq!(after_save.segments[2].text, "tail");

        // Attempt to restore the second displayed line.
        meeting.update_in(visual, |view, window, cx| {
            view.restore_transcript_line_text(1, window, cx);
        });
        visual.run_until_parked();
        let after_restore = lib.load_meeting(&s.meeting).unwrap();
        assert_eq!(after_restore.segments[0].text, "Alpha");
        assert_eq!(
            after_restore.segments[0].original_text.as_deref(),
            Some("Original Alpha")
        );
        assert_eq!(after_restore.segments[1].text, "Bravo");
        assert_eq!(
            after_restore.segments[1].original_text.as_deref(),
            Some("Original Bravo")
        );
        assert_eq!(after_restore.segments[2].text, "tail");

        // Split and merge preparation also refuse the duplicate-ID line.
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_split_edit(1, window, cx);
            assert!(view.line_edit.is_none());
            view.preview_merge(0, window, cx);
            assert!(view.pending_merge.is_none());
        });
    }

    #[gpui::test]
    fn mid_edit_duplicate_segment_id_refuses_save_and_preserves_draft(cx: &mut TestAppContext) {
        use broscribe_core::schema::Segment;
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let (meeting, visual, _app, lib, s, _dir) =
            fixture::open_edited_rooted(cx, |meeting, _| {
                let mk = |id, speaker, start, end, text: &str| {
                    Segment::new(id, "system", Some(speaker), start, end, text)
                };
                meeting.segments = vec![mk(7, s1, 1.0, 2.0, "Alpha"), mk(8, s2, 3.0, 4.0, "Bravo")];
            });

        // Open line 0 ("Alpha") while IDs are unique and type a draft.
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(0, window, cx);
            let textarea = view.text_edit_textarea();
            textarea.update(cx, |state, cx| {
                state.set_value("Edited Alpha draft", window, cx);
            });
        });

        // Introduce a duplicate segment ID 7 on disk before saving.
        lib.write(|tx| {
            let mut m = tx.load_meeting(&s.meeting)?;
            m.segments
                .push(Segment::new(7, "system", Some(s2), 5.0, 6.0, "Shadow"));
            tx.save_meeting(&m)
        })
        .unwrap();

        // Save must be refused under the write lock while preserving the user's draft.
        meeting.update_in(visual, |view, window, cx| {
            view.submit_transcript_text_edit(window, cx);
        });
        visual.run_until_parked();

        let saved = lib.load_meeting(&s.meeting).unwrap();
        assert_eq!(saved.segments[0].text, "Alpha");
        assert_eq!(saved.segments[2].text, "Shadow");
        meeting.read_with(visual, |view, cx| {
            let edit = view
                .line_edit
                .as_ref()
                .and_then(|e| e.text())
                .expect("refused save must keep the editor open with the user's draft");
            assert_eq!(
                edit.textarea.read(cx).value().as_str(),
                "Edited Alpha draft"
            );
            assert!(
                matches!(
                    view.edit_status.get(&EditTarget::Line(vec![7])),
                    Some(Notice::FailedWithCause(
                        Some(Key::MeetingFailureSaveText),
                        _
                    ))
                ),
                "expected save failure notice, got {:?}",
                view.edit_status.get(&EditTarget::Line(vec![7]))
            );
        });
    }

    #[gpui::test]
    fn refused_duplicate_id_draft_survives_tab_switch_and_reload(cx: &mut TestAppContext) {
        use broscribe_core::schema::Segment;
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let (meeting, visual, app, lib, s, _dir) = fixture::open_edited_rooted(cx, |meeting, _| {
            let mk = |id, speaker, start, end, text: &str| {
                Segment::new(id, "system", Some(speaker), start, end, text)
            };
            meeting.segments = vec![mk(7, s1, 1.0, 2.0, "No"), mk(8, s2, 3.0, 4.0, "Yes")];
        });

        // Open S1 ID 7 ("No") and type "Yes" (matching S2's text).
        meeting.update_in(visual, |view, window, cx| {
            view.open_transcript_text_edit(0, window, cx);
            let textarea = view.text_edit_textarea();
            textarea.update(cx, |state, cx| {
                state.set_value("Yes", window, cx);
            });
        });

        // Mutate S2's "Yes" segment to duplicate ID 7 on disk before saving.
        lib.write(|tx| {
            let mut m = tx.load_meeting(&s.meeting)?;
            m.segments[1].id = 7;
            tx.save_meeting(&m)
        })
        .unwrap();

        // Attempt Save -> refused under the write lock.
        meeting.update_in(visual, |view, window, cx| {
            view.submit_transcript_text_edit(window, cx);
        });
        visual.run_until_parked();
        assert_eq!(lib.load_meeting(&s.meeting).unwrap().segments[0].text, "No");

        // Switch away from the Transcript tab (keeping the draft in AppState) and reload.
        meeting.update_in(visual, |view, window, cx| {
            view.set_tab(MeetingTab::Notes, cx);
            assert!(
                view.line_edit.is_none(),
                "leaving Transcript tab should close the inline editor and stash the draft"
            );
            view.reload(window, cx);
        });
        visual.run_until_parked();

        // Reload must NOT clear S1's refused draft "Yes" by matching S2's duplicate-ID line.
        app.read_with(visual, |state, _| {
            let kept = state.line_drafts(&s.meeting).count();
            assert_eq!(
                kept, 1,
                "refused duplicate-ID draft must survive tab switch and reload"
            );
        });
    }
}
