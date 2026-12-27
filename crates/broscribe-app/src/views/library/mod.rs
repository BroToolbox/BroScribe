//! The library view (design §4): meetings grouped by period or match in a
//! virtualized list, a search box with person / tag / app / source / date filters,
//! import progress rows and, for an empty library, a drop zone.
//!
//! Searches go through [`AppState::search_meetings`] ([`pages`]: index
//! keyset pages on the background executor, superseded reads cancelled);
//! typing is debounced. The list grows as the reader approaches the end
//! or presses Down on the last row. A refresh after library changes
//! reads as far as listed and keeps the selected meeting and the typed
//! filters. The app list for the app filter is read from the index on the
//! background executor and reloaded when meetings change. Rows are sized in
//! rems, so they follow the reading size. Dropping files anywhere on the
//! window is handled by the shell, which routes to
//! the import dialog.
//!
//! Mounting: create once with [`LibraryView::new`] and render it for
//! [`crate::state::Route::Meetings`]; subscribe to [`LibraryEvent`] to open a
//! meeting (`LibraryEvent::SelectMeeting`).

pub mod pages;
mod render;
pub(crate) use render::waiting_phase_badge_and_status;
pub(crate) use render::{IndexBanner, render};

use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::ui::format::{
    LocalDay, date_heading_in, full_month, integer_in, local_day, month_day_year, start_of_day,
};
use crate::ui::kit::{DateField, DateFieldEvent};
use crate::ui::select::OptionItem;
use crate::views::activity::{
    PendingPhase, PendingRecordingRow, pending_recordings, stopped_phase_in,
};
use broscribe_core::index::{Index, MeetingHit, MeetingOrder, SearchQuery};
use broscribe_core::schema::Source;
use broscribe_core::{Error, MeetingId, Result};
use chrono::{DateTime, Datelike as _, Days, FixedOffset, Local, NaiveDate};
use gpui::component::VirtualListScrollHandle;
use gpui::component::input::{InputEvent, InputState};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    PathPromptOptions, Pixels, Point, ScrollStrategy, SharedString, Size, StyledText, Subscription,
    Task, Window, actions, point, px,
};

use crate::jobs::{ChildKind, CliError, failure_text, sentence};
use crate::state::{AppState, Route};
use crate::ui::kit;
use crate::views::import_sheet::{ImportRuns, pick_import_paths};
use crate::views::library::pages::{Load, SearchError, TranscriptError};

actions!(
    library,
    [
        /// Opens a files-only picker to import audio or video recordings.
        ImportRecordings,
        /// Opens a folder picker to import recordings from one or more folders.
        ImportFolder,
    ]
);

/// `PathPromptOptions` for choosing recording files ("Import recordings…").
pub fn import_recordings_options() -> PathPromptOptions {
    import_main_options(false)
}

/// `PathPromptOptions` for choosing folders ("Import folder…").
pub fn import_folder_options() -> PathPromptOptions {
    PathPromptOptions {
        files: false,
        ..import_main_options(true)
    }
}

/// `PathPromptOptions` for the main "Import…" button: mixed files and folders
/// when the platform supports it (macOS), files-only otherwise (Windows, Linux).
pub fn import_main_options(can_select_mixed: bool) -> PathPromptOptions {
    PathPromptOptions {
        files: true,
        directories: can_select_mixed,
        multiple: true,
        // Window callers supply the action in the active locale when opening.
        prompt: Some(i18n::t_in(Locale::EnUs, Key::ShortcutsGroupImport).into()),
    }
}

/// A failed transcript page leaves earlier matches in place. A failed
/// first read still has metadata results, so say which fields were searched.
fn transcript_error_message(locale: Locale, cause: &str, retry_more: bool) -> String {
    let mut cause = sentence(cause);
    if cause.is_empty() {
        cause = i18n::t_in(locale, Key::LibrarySearchUnanswered).to_owned();
    }
    if retry_more {
        failure_text(
            i18n::t_in(locale, Key::LibrarySearchMoreTranscripts),
            &cause,
            "",
        )
    } else {
        failure_text(
            i18n::t_in(locale, Key::LibrarySearchTranscripts),
            &cause,
            i18n::t_in(locale, Key::LibrarySearchMetadata),
        )
    }
}

/// Delay between the last keystroke and the search.
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);
const INITIAL_LOAD_DELAY: Duration = Duration::from_millis(300);
const PAGE_THRESHOLD: usize = 20;

/// Emitted for the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryEvent {
    FocusSearch,
    SelectMeeting {
        id: MeetingId,
        segment: Option<u32>,
        action: Option<RowCommand>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowCommand {
    Rename,
    TranscribeAgain,
    AddTag,
    Export,
    Delete,
}

/// One row of the virtualized list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryRow {
    /// A day header ("Today", "Yesterday", "Friday, 13 November 2026").
    Day(SharedString),
    /// Index into the search results.
    Meeting(usize),
    Now,
}

fn meeting_title(title: Option<&str>, locale: Locale) -> &str {
    title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NowRow {
    session: String,
    title: Option<String>,
    app: Option<String>,
    status: broscribe_ipc::RecordingStatus,
}

impl NowRow {
    /// Stopped recordings, including interrupted stops, project into Waiting.
    fn from_panel(panel: &crate::views::panel::PanelModel) -> Option<Self> {
        let active = panel.recording.as_ref()?;
        Some(Self {
            session: active.session_id.clone(),
            title: active.shown_title().map(str::to_owned),
            app: active.app.clone(),
            status: active.status,
        })
    }
}

/// Progress-free snapshot of pending recordings for the Meetings `Waiting`
/// group (K42: value-compared without `fraction` so progress ticks never
/// repaint Meetings).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WaitingSnapshot {
    rows: Vec<PendingRecordingRow>,
}

impl WaitingSnapshot {
    fn from_state(state: &AppState, cx: &App) -> Self {
        let locale = i18n::locale(cx);
        let mut rows = pending_recordings(state, cx);
        let feed = state.activity().read(cx);
        let feed_has_daemon = feed.daemon_activity().is_some();
        if !feed_has_daemon
            && let Some(daemon) = state.daemon().map(|d| d.read(cx))
            && daemon.connected
            && !daemon.agent_library().elsewhere()
            && daemon.panel.missed_updates.is_none()
        {
            let covered: std::collections::HashSet<String> =
                rows.iter().map(|r| r.session_id.clone()).collect();
            let model = &daemon.panel;
            let saved_sessions: std::collections::HashSet<&str> = model
                .saved
                .iter()
                .map(|saved| saved.session_id.as_str())
                .collect();
            let issues_by_session: std::collections::HashMap<&str, &broscribe_ipc::JournalIssue> =
                model
                    .journal_issues
                    .iter()
                    .map(|issue| (issue.session_id.as_str(), issue))
                    .collect();
            let capture_active = model.recording.is_some();
            for stopped in &model.stopped {
                if saved_sessions.contains(stopped.session_id.as_str()) {
                    continue;
                }
                if covered.contains(&stopped.session_id) {
                    if let Some(reason) = stopped.stop_reason.as_ref()
                        && let Some(existing) =
                            rows.iter_mut().find(|r| r.session_id == stopped.session_id)
                        && existing.stop_reason.is_none()
                    {
                        existing.stop_reason = Some(reason.clone());
                    }
                    continue;
                }
                let issue = issues_by_session.get(stopped.session_id.as_str()).copied();
                let (phase, conflict_paths) = stopped_phase_in(
                    &stopped.state,
                    issue,
                    model.job_running,
                    capture_active,
                    locale,
                );
                if matches!(
                    phase,
                    PendingPhase::Failed {
                        retryable: true,
                        ..
                    }
                ) {
                    let final_job_id = broscribe_core::queue::JobId::for_key(
                        broscribe_core::queue::RECORD_FINAL_KIND,
                        &stopped.session_id,
                    )
                    .to_string();
                    if !feed.can_project_daemon_failure(&final_job_id)
                        || feed.is_suppressed_failure(&final_job_id, None)
                        || state.has_dismissed_job_failure(&final_job_id)
                    {
                        continue;
                    }
                }
                rows.push(PendingRecordingRow {
                    session_id: stopped.session_id.clone(),
                    title: meeting_title(stopped.title.as_deref(), locale).to_owned(),
                    phase,
                    display_time: Some(stopped.stopped_at.fixed_offset()),
                    stop_reason: stopped.stop_reason.clone(),
                    conflict_paths,
                    meeting_id: state
                        .activity()
                        .read(cx)
                        .session_meeting(&stopped.session_id)
                        .cloned(),
                    actions_authorized: false,
                });
            }
        }
        Self { rows }
    }
}

/// Whether a waiting row carries an interrupted-stop warning (`LIB-F09`) that
/// must remain visible even while filters are active.
pub(super) fn waiting_stop_warning(row: &PendingRecordingRow) -> Option<Key> {
    if matches!(row.phase, PendingPhase::Discarding { .. }) {
        return None;
    }
    let reason = broscribe_ipc::recording_words::interrupted_stop(row.stop_reason.as_deref())?;
    (reason != "start_failed").then(|| crate::notify::stop_reason_key(reason))
}

/// The filters next to the search box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryFilters {
    pub text: String,
    pub person: String,
    pub tag: String,
    pub topic: String,
    pub app: Option<String>,
    pub source: Option<Source>,
    pub date: Option<DateFilter>,
    pub needs_names: Option<bool>,
    pub has_summary: Option<bool>,
    pub order: MeetingOrder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateFilter {
    Today,
    Week,
    Month,
    Year,
    Custom(NaiveDate, NaiveDate),
}

impl DateFilter {
    const PRESETS: [(Self, &str, Key); 4] = [
        (Self::Today, "today", Key::FormatToday),
        (Self::Week, "week", Key::ActionsLastWeek),
        (Self::Month, "month", Key::ActionsLastMonth),
        (Self::Year, "year", Key::LibraryFilterYear),
    ];

    fn presets(locale: Locale) -> impl Fn(NaiveDate) -> Vec<(SharedString, NaiveDate, NaiveDate)> {
        move |today| {
            Self::PRESETS
                .iter()
                .map(|(date, _, key)| {
                    let (start, end) = date.dates(today);
                    (i18n::t_in(locale, *key).into(), start, end)
                })
                .collect()
        }
    }

    fn dates(self, today: NaiveDate) -> (NaiveDate, NaiveDate) {
        let start = match self {
            Self::Today => today,
            Self::Week => today - Days::new(6),
            Self::Month => today - Days::new(29),
            Self::Year => NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap(),
            Self::Custom(start, end) => return (start, end),
        };
        (start, today)
    }

    fn display(self, locale: Locale) -> String {
        match self {
            Self::Custom(start, end) => format!(
                "{} – {}",
                month_day_year(locale, start),
                month_day_year(locale, end)
            ),
            _ => {
                let (_, _, key) = Self::PRESETS
                    .iter()
                    .find(|(value, _, _)| *value == self)
                    .unwrap();
                i18n::t_in(locale, *key).to_owned()
            }
        }
    }

    fn bounds(
        self,
        today: NaiveDate,
    ) -> (Option<DateTime<FixedOffset>>, Option<DateTime<FixedOffset>>) {
        let (start, end) = self.dates(today);
        (start_of_day(start), end.succ_opt().and_then(start_of_day))
    }
}

impl LibraryFilters {
    /// The index query for these filters: blank fields are no filter.
    pub fn query(&self) -> SearchQuery {
        let (since, until) = self
            .date
            .map(|date| date.bounds(Local::now().date_naive()))
            .unwrap_or_default();
        SearchQuery {
            text: non_blank(&self.text),
            prefix: true,
            person: non_blank(&self.person),
            tag: non_blank(&self.tag),
            topic: non_blank(&self.topic),
            app: self.app.as_deref().and_then(non_blank),
            source: self.source,
            needs_names: self.needs_names,
            has_summary: self.has_summary,
            meeting_order: self.order,
            since,
            until,
            ..SearchQuery::default()
        }
    }

    /// Whether any filter or text is set (an empty result then means "no
    /// match" rather than "empty library").
    pub fn is_filtering(&self) -> bool {
        let q = self.query();
        q.text.is_some()
            || q.person.is_some()
            || q.tag.is_some()
            || q.topic.is_some()
            || q.app.is_some()
            || q.source.is_some()
            || self.date.is_some()
            || q.needs_names.is_some()
            || q.has_summary.is_some()
    }
}

fn non_blank(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

/// Groups chronologically ordered hits by local calendar period.
fn group_by_day_in(hits: &[MeetingHit], today: NaiveDate, locale: Locale) -> Vec<LibraryRow> {
    let mut rows = Vec::with_capacity(hits.len() + hits.len().min(64));
    let mut current: Option<String> = None;
    for (i, hit) in hits.iter().enumerate() {
        let day = hit.started_at.with_timezone(&Local).date_naive();
        let age = (today - day).num_days();
        let heading = match age {
            0..=1 => date_heading_in(locale, day, today),
            2..=7 => i18n::t_in(locale, Key::LibraryListPreviousWeek).into(),
            8..=30 => i18n::t_in(locale, Key::LibraryListPreviousMonth).into(),
            _ => {
                let mut month = full_month(locale, day.month0() as usize).to_owned();
                // All supported month names start with an ASCII letter.
                if let Some(first) = month.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                if day.year() == today.year() {
                    month
                } else {
                    i18n::fmt_in(
                        locale,
                        Key::LibraryListMonthYear,
                        &[("month", &month), ("year", &day.format("%Y").to_string())],
                    )
                }
            }
        };
        if current.as_deref() != Some(&heading) {
            rows.push(LibraryRow::Day(heading.clone().into()));
            current = Some(heading);
        }
        rows.push(LibraryRow::Meeting(i));
    }
    rows
}

/// A snippet without the index's `**` match markers.
pub fn plain_snippet(snippet: &str) -> String {
    snippet.replace("**", "")
}

pub(crate) fn snippet_position(speaker: &str, start: f64) -> String {
    let time = crate::ui::format::format_clock(start);
    if speaker.is_empty() {
        time
    } else {
        format!("{speaker} · {time}")
    }
}

/// Search returns a distinct display label for synthesized numbered voices
/// and for names with control characters. Keep real names (including names
/// that look like voice labels) and the empty speaker of non-meeting audio.
pub(crate) fn search_speaker_in(
    locale: Locale,
    id: Option<broscribe_core::SpeakerId>,
    raw: &str,
    display: Option<&str>,
) -> String {
    use broscribe_core::render::{NameStyle, display_speaker_label, voice_label};
    if raw == broscribe_core::transcript::OVERLAP_LABEL {
        return i18n::t_in(locale, Key::MeetingVoiceOverlap).to_owned();
    }
    let plain = NameStyle::Plain.apply(raw);
    if let (Some(id), Some(display)) = (id, display)
        && display != plain
    {
        let voice = crate::ui::format::voice_label_in(locale, id);
        if display == voice_label(id.number()) {
            return voice;
        }
        if display == display_speaker_label(raw, Some(id), NameStyle::Plain) {
            return i18n::fmt_in(locale, Key::MeetingVoiceMic, &[("voice", &voice)]);
        }
    }
    display.map_or(plain, |name| NameStyle::Plain.apply(name))
}

pub(crate) fn spoken_snippet(locale: Locale, speaker: &str, start: f64, snippet: &str) -> String {
    let time = crate::ui::format::spoken_position_in(locale, start);
    let text = plain_snippet(snippet);
    if speaker.is_empty() {
        format!("{time}, {text}")
    } else {
        i18n::fmt_in(
            locale,
            Key::LibraryRowSnippet,
            &[("speaker", speaker), ("time", &time), ("text", &text)],
        )
    }
}

pub(crate) fn highlighted_snippet(prefix: &str, snippet: &str, cx: &App) -> StyledText {
    let hit = crate::ui::rich_text::find_hit_style(cx);
    let mut text = prefix.to_owned();
    let mut highlights = Vec::new();
    let mut remainder = snippet;
    while let Some((before, after)) = remainder.split_once("**") {
        text.push_str(before);
        let Some((matched, rest)) = after.split_once("**") else {
            text.push_str("**");
            text.push_str(after);
            remainder = "";
            break;
        };
        let start = text.len();
        text.push_str(matched);
        highlights.push((start..text.len(), hit));
        remainder = rest;
    }
    text.push_str(remainder);
    StyledText::new(text).with_highlights(highlights)
}

/// Projects search results into headings and rows. When active capture or
/// visible `Waiting` rows exist, deduplicates **provisional** recording drafts
/// matching `hidden_sessions` in ONE single forward pass (O(M log M + W))
/// while preserving already-published meetings (`provisional_session_id == None`).
fn project_rows(
    search: &pages::MeetingSearch,
    now: Option<&NowRow>,
    hidden_sessions: &std::collections::HashSet<&str>,
    day: NaiveDate,
    locale: Locale,
) -> Vec<LibraryRow> {
    let results = search.results();
    let rows = if search.query().text.is_some() {
        let mut rows = Vec::new();
        let metadata = search.metadata_count();
        for (label, range) in [
            (Key::LibraryListMetadataMatches, 0..metadata),
            (Key::LibraryListTranscriptMatches, metadata..results.len()),
        ] {
            if !range.is_empty() {
                rows.push(LibraryRow::Day(i18n::t_in(locale, label).into()));
                rows.extend(range.map(LibraryRow::Meeting));
            }
        }
        rows
    } else {
        group_by_day_in(results, day, locale)
    };
    if now.is_none() && hidden_sessions.is_empty() {
        return rows;
    }
    let mut projected = Vec::with_capacity(rows.len() + if now.is_some() { 2 } else { 0 });
    if now.is_some() {
        projected.push(LibraryRow::Day(
            i18n::t_in(locale, Key::LibraryListNow).into(),
        ));
        projected.push(LibraryRow::Now);
    }
    let mut pending_day: Option<LibraryRow> = None;
    for row in rows {
        match row {
            LibraryRow::Day(_) => {
                pending_day = Some(row);
            }
            LibraryRow::Meeting(i) => {
                let is_hidden_provisional = search
                    .recording_session(&results[i].meeting_id)
                    .is_some_and(|sid| hidden_sessions.contains(sid));
                if !is_hidden_provisional {
                    if let Some(day_row) = pending_day.take() {
                        projected.push(day_row);
                    }
                    projected.push(LibraryRow::Meeting(i));
                }
            }
            other => {
                if let Some(day_row) = pending_day.take() {
                    projected.push(day_row);
                }
                projected.push(other);
            }
        }
    }
    projected
}

/// Next selectable (meeting) row from `from` in direction `down`; `None`
/// when there is none.
pub fn next_meeting_row(rows: &[LibraryRow], from: Option<usize>, down: bool) -> Option<usize> {
    let is_meeting =
        |i: &usize| matches!(rows.get(*i), Some(LibraryRow::Meeting(_) | LibraryRow::Now));
    match (from, down) {
        (None, true) => (0..rows.len()).find(is_meeting),
        (None, false) => (0..rows.len()).rev().find(is_meeting),
        (Some(i), true) => (i + 1..rows.len()).find(is_meeting),
        (Some(i), false) => (0..i).rev().find(is_meeting),
    }
}

/// The row showing meeting `id`, if listed.
pub fn meeting_row(rows: &[LibraryRow], hits: &[MeetingHit], id: &MeetingId) -> Option<usize> {
    rows.iter().position(|row| {
        matches!(row, LibraryRow::Meeting(i) if hits.get(*i).is_some_and(|h| h.meeting_id == *id))
    })
}

fn search_failure_in(locale: Locale, cause: &str) -> String {
    failure_text(i18n::t_in(locale, Key::LibrarySearchFailed), cause, "")
}

#[cfg(test)]
pub fn search_failure(cause: &str) -> String {
    search_failure_in(Locale::EnUs, cause)
}

/// The status line above the list: how many meetings are listed, whether
/// more match, and what is being read.
fn summary_in(count: usize, loading: Option<Load>, more: bool, locale: Locale) -> String {
    if loading == Some(Load::Search) {
        return i18n::t_in(locale, Key::LibraryListSearching).into();
    }
    if more {
        i18n::fmt_in(
            locale,
            Key::LibraryListMoreMatches,
            &[("count", &integer_in(locale, count))],
        )
    } else {
        i18n::plural_in(locale, PluralKey::LibraryListMatchCount, count as u64)
    }
}

/// What the view last showed of the search, so state notifications that
/// change none of it (job progress) repaint nothing.
#[derive(Debug)]
struct Shown {
    locale: Locale,
    /// The local day the headings count from.
    day: LocalDay,
    revision: u64,
    filtering: bool,
    loading: Option<Load>,
    error: Option<SearchError>,
    index_missing: bool,
    transcript_error: Option<TranscriptError>,
    more: bool,
}

#[derive(Default, PartialEq)]
struct FilterChoices {
    apps: Vec<String>,
    app_names: BTreeMap<String, String>,
    people: std::sync::Arc<[OptionItem]>,
    // Index into this snapshot only. A saved name such as "Me" stays literal.
    unnamed_self: Option<usize>,
    tags: Vec<(String, u32)>,
    tag_options_locale: Option<Locale>,
    tag_options: std::sync::Arc<[OptionItem]>,
}

impl FilterChoices {
    fn read(lib: &broscribe_core::Library, data_dir: &Path) -> Result<Self> {
        let app_names = broscribe_core::detected_apps::names(data_dir);
        let index = match Index::open_readonly(lib.root()) {
            Ok(index) => index,
            Err(Error::NotFound(_)) if !Index::path(lib.root()).exists() => {
                return Ok(Self {
                    app_names,
                    ..Self::default()
                });
            }
            Err(e) => return Err(e),
        };
        let people = index.list_person_profiles()?;
        let unnamed_self = people
            .iter()
            .position(|p| p.is_self && p.name.trim().is_empty());
        let people: std::sync::Arc<[OptionItem]> = people
            .into_iter()
            .map(|person| {
                OptionItem::new(person.id.to_string(), person.name)
                    .detail(person.emails.first().cloned())
                    .search_terms(person.aliases.into_iter().chain(person.emails))
            })
            .collect::<Vec<_>>()
            .into();
        Ok(Self {
            apps: index.meeting_apps()?,
            app_names,
            people,
            unnamed_self,
            tags: index.meeting_tags()?,
            tag_options_locale: None,
            tag_options: std::sync::Arc::from([]),
        })
    }

    fn build_tag_options(tags: &[(String, u32)], locale: Locale) -> std::sync::Arc<[OptionItem]> {
        tags.iter()
            .map(|(tag, count)| {
                let meetings =
                    i18n::plural_in(locale, PluralKey::LibraryListMeetingCount, (*count).into());
                OptionItem::new(tag.clone(), format!("{tag}, {meetings}"))
            })
            .collect::<Vec<_>>()
            .into()
    }

    fn relabel_self(&mut self, locale: Locale) {
        if let Some(index) = self.unnamed_self {
            let mut people = self.people.to_vec();
            people[index].label = i18n::t_in(locale, Key::PeopleListMe).into();
            self.people = std::sync::Arc::from(people);
        }
        if self.tag_options_locale != Some(locale) {
            self.tag_options = Self::build_tag_options(&self.tags, locale);
            self.tag_options_locale = Some(locale);
        }
    }

    fn tag_options(&self, locale: Locale) -> std::sync::Arc<[OptionItem]> {
        if self.tag_options_locale == Some(locale) {
            std::sync::Arc::clone(&self.tag_options)
        } else {
            Self::build_tag_options(&self.tags, locale)
        }
    }

    fn app_name(&self, id: &str) -> String {
        self.app_names
            .get(&id.to_ascii_lowercase())
            .cloned()
            .unwrap_or_else(|| {
                let mut chars = id.chars();
                chars
                    .next()
                    .map(|first| format!("{}{}", first.to_uppercase(), chars.as_str()))
                    .unwrap_or_default()
            })
    }

    fn person_name(&self, id: &str) -> String {
        self.people
            .iter()
            .find(|person| person.value == id)
            .map_or_else(|| id.to_owned(), |person| person.label.to_string())
    }
}

pub struct LibraryView {
    state: Entity<AppState>,
    search_input: Entity<InputState>,
    filters: LibraryFilters,
    choices: FilterChoices,
    choices_generation: u64,
    date_picker: Entity<DateField>,
    custom_date_open: bool,
    rows: Vec<LibraryRow>,
    positions: Vec<usize>,
    set_size: usize,
    now: Option<NowRow>,
    waiting: WaitingSnapshot,
    waiting_focus: FocusHandle,
    daemon_connected: bool,
    row_menu: Option<kit::RowPopup>,
    row_menu_lookup: Option<Task<()>>,
    index_repair: Option<IndexRepair>,
    index_repair_seq: u64,
    index_rebuilt_announcement: Option<u64>,
    probed_meetings_revision: Option<(u64, u64)>,
    shown: Option<Shown>,
    seen_revisions: Option<(u64, u64, u64)>,
    /// The selected row and the meeting it shows (kept across refreshes).
    selected: Option<usize>,
    embedded: bool,
    filters_open: bool,
    focus_first_filter: bool,
    selected_id: Option<MeetingId>,
    pending_delete_selection: Option<(MeetingId, [Option<MeetingId>; 2])>,
    scroll: VirtualListScrollHandle,
    sizes: Rc<Vec<Size<Pixels>>>,
    measured: Option<(Pixels, bool, bool)>,
    /// Focus handle on the library root: the node the import actions are
    /// dispatched on from the empty state's button, even while focus is
    /// outside the library. A click on the root itself never takes focus.
    view_focus: FocusHandle,
    focus: FocusHandle,
    pending_search: Option<Task<()>>,
    pending_scroll: Option<(SearchQuery, ListPosition)>,
    /// Where the last frame showed the list.
    drawn: Option<(SearchQuery, ListPosition)>,
    focus_results: bool,
    initial_load: Option<Task<()>>,
    show_loading: bool,
    runs: Entity<ImportRuns>,
    import_details: bool,
    import_focus: FocusHandle,
    import_list_state: gpui::ListState,
    import_list_ids: Vec<u64>,
    import_list_stamp: Option<(u64, Locale)>,
    missing_models: Option<(usize, u64)>,
    models_check_pending: bool,
    waiting_dirty: bool,
    sync_dirty: bool,
    covered_by_settings: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LibraryEvent> for LibraryView {}

enum IndexRepair {
    Pending,
    Failed { error: CliError, healthy_at: u64 },
}

impl IndexRepair {
    fn status(&self, locale: Locale) -> (kit::StatusKind, String) {
        let words = |key| i18n::t_in(locale, key);
        match self {
            Self::Pending => (
                kit::StatusKind::Pending,
                words(Key::LibraryIndexRebuilding).into(),
            ),
            Self::Failed { error, .. } => (
                kit::StatusKind::Failed,
                failure_text(
                    words(Key::LibraryIndexFailed),
                    &error.user_text_in(locale),
                    "",
                ),
            ),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexBannerState {
    missing: bool,
    needs_repair: bool,
    status: Option<(kit::StatusKind, String)>,
    rebuilt_announcement: Option<u64>,
}

impl IndexBannerState {
    pub(crate) fn is_shown(&self) -> bool {
        self.missing || self.needs_repair || self.status.is_some()
    }

    pub(crate) fn has_controls(&self) -> bool {
        (self.missing || self.needs_repair)
            && !self
                .status
                .as_ref()
                .is_some_and(|(kind, _)| *kind == kit::StatusKind::Pending)
    }
}

#[derive(Clone)]
pub(crate) struct LibraryPlace {
    filters: LibraryFilters,
    selected: Option<MeetingId>,
    position: ListPosition,
}

#[derive(Clone, Default)]
struct ListPosition {
    offset: Point<Pixels>,
    anchor: Option<ScrollAnchor>,
    loaded: usize,
}

#[derive(Clone)]
struct ScrollAnchor {
    meeting: MeetingId,
    /// The row's top relative to the viewport top. Negative if clipped.
    inset: Pixels,
}

impl LibraryPlace {
    /// The place without its text, from the top of that longer list.
    pub(crate) fn forget_text(&mut self) {
        if !std::mem::take(&mut self.filters.text).trim().is_empty() {
            self.position = ListPosition::default();
        }
    }

    pub(crate) fn replace_deleted_selection(&mut self, deleted: &MeetingId, list: &LibraryView) {
        if self.selected.as_ref() == Some(deleted) {
            self.selected = list.selected_id.clone();
        }
    }
}

impl Focusable for LibraryView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LibraryView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_embedded(state, false, window, cx)
    }

    pub(crate) fn new_embedded(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_embedded(state, true, window, cx)
    }

    fn new_with_embedded(
        state: Entity<AppState>,
        embedded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let current = state.read(cx).search().query().clone();
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::LibraryListSearchPlaceholder, cx))
                .default_value(current.text.clone().unwrap_or_default())
        });
        let date_picker = cx.new(|cx| {
            let locale = i18n::locale(cx);
            DateField::range(
                "library-date-range",
                i18n::t_in(locale, Key::LibraryFilterRange),
                i18n::t_in(locale, Key::LibraryFilterDates),
                window,
                cx,
            )
            .presets(DateFilter::presets(locale))
        });
        let date = current.since.zip(current.until).and_then(|(since, until)| {
            Some(DateFilter::Custom(
                since.with_timezone(&Local).date_naive(),
                until.with_timezone(&Local).date_naive().pred_opt()?,
            ))
        });
        let runs = ImportRuns::global(cx);
        let activity = state.read(cx).activity().clone();
        let model_catalog = state.read(cx).model_catalog().clone();
        let mut subscriptions = vec![
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this, window, cx| {
                let locale = i18n::locale(cx);
                this.choices.relabel_self(locale);
                this.date_picker.update(cx, |picker, cx| {
                    picker.relabel_range(
                        i18n::t_in(locale, Key::LibraryFilterRange),
                        i18n::t_in(locale, Key::LibraryFilterDates),
                        DateFilter::presets(locale),
                        cx,
                    );
                });
                // RowPopup captures labels when opened. Retire a stale menu
                // and restore focus to the selected meeting.
                if this.row_menu.is_some() {
                    this.close_row_menu(window, cx);
                }
                this.search_input.update(cx, |input, cx| {
                    input.set_placeholder(i18n::t(Key::LibraryListSearchPlaceholder, cx), window, cx)
                });
                this.sync_with_window(Some(window), None, cx);
            }),
            cx.observe_in(&state, window, |this, _, window, cx| {
                let waiting_for_list = !this.has_meetings() && this.view_focus.is_focused(window);
                this.sync_with_window(Some(window), None, cx);
                this.sync_missing_models(cx);
                if waiting_for_list && this.has_meetings() && this.view_focus.is_focused(window) {
                    this.focus_list(window, cx);
                }
                if this.focus_results && this.state.read(cx).search().loading().is_none() {
                    this.focus_results = false;
                    if this.search_has_focus(window, cx) {
                        this.focus_first_result(window, cx);
                    }
                }
            }),
            cx.observe_in(&activity, window, |this, _, window, cx| {
                this.sync_waiting(Some(window), cx);
            }),
            cx.observe(&model_catalog, |this, _, cx| {
                this.sync_missing_models(cx);
            }),
            cx.subscribe_in(&state, window, |_, _, event: &crate::state::AppEvent, window, cx| {
                if matches!(event, crate::state::AppEvent::FocusImports(target) if *target == window.window_handle().window_id()) {
                    let library = cx.weak_entity();
                    window.defer(cx, move |window, cx| {
                        let _ = library.update(cx, |this, cx| this.focus_imports(window, cx));
                    });
                }
            }),
            cx.observe(&runs, |_, _, cx| cx.notify()),
            cx.subscribe(&search_input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.schedule_search(cx);
                }
            }),
            cx.subscribe(&date_picker, |this, picker, _: &DateFieldEvent, cx| {
                match picker.read(cx).date(cx) {
                    kit::DateSelection::Range(Some((start, end))) => this.filters.date = Some(DateFilter::Custom(start, end)),
                    // Clear: no dates, so no date filter (round 15,
                    // R15C-1: the button said "Choose dates" while the old
                    // range still hid meetings). The empty field stays for
                    // the next range, with focus on it.
                    kit::DateSelection::Range(None) => {
                        this.filters.date = None;
                        this.custom_date_open = true;
                    }
                    kit::DateSelection::Single(_) => return,
                }
                this.search_now(cx);
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    if this.is_visible(cx) {
                        this.models_check_pending = false;
                        this.check_transcription_models(true, cx);
                    } else {
                        this.models_check_pending = true;
                    }
                }
            }),
        ];
        if let Some(daemon) = state.read(cx).daemon().cloned() {
            let mut updates = daemon.read(cx).activity_updates();
            subscriptions.push(
                cx.observe_in(&daemon, window, move |this, daemon, window, cx| {
                    if updates.changed(daemon.read(cx)) {
                        if this.is_visible(cx) {
                            this.sync_with_window(Some(window), None, cx);
                        } else {
                            this.sync_dirty = true;
                            this.waiting_dirty = true;
                        }
                    }
                }),
            );
        }
        let mut view = Self {
            state,
            search_input,
            filters: LibraryFilters {
                person: current.person.unwrap_or_default(),
                tag: current.tag.unwrap_or_default(),
                topic: current.topic.unwrap_or_default(),
                app: current.app,
                source: current.source,
                date,
                needs_names: current.needs_names,
                has_summary: current.has_summary,
                order: current.meeting_order,
                ..LibraryFilters::default()
            },
            choices: FilterChoices::default(),
            choices_generation: 0,
            date_picker,
            custom_date_open: false,
            rows: Vec::new(),
            positions: Vec::new(),
            set_size: 0,
            now: None,
            waiting: WaitingSnapshot::default(),
            waiting_focus: cx.focus_handle(),
            daemon_connected: false,
            row_menu: None,
            row_menu_lookup: None,
            index_repair: None,
            index_repair_seq: 0,
            index_rebuilt_announcement: None,
            probed_meetings_revision: None,
            shown: None,
            seen_revisions: None,
            selected: None,
            embedded,
            filters_open: false,
            focus_first_filter: false,
            selected_id: None,
            pending_delete_selection: None,
            scroll: VirtualListScrollHandle::new(),
            sizes: Rc::default(),
            measured: None,
            view_focus: cx.focus_handle(),
            focus: cx.focus_handle(),
            pending_search: None,
            pending_scroll: None,
            drawn: None,
            focus_results: false,
            initial_load: None,
            show_loading: false,
            runs,
            import_details: true,
            import_focus: cx.focus_handle(),
            import_list_state: kit::list_state(gpui::ListAlignment::Top, px(160.))
                .with_uniform_item_height(px(36.)),
            import_list_ids: Vec::new(),
            import_list_stamp: None,
            missing_models: None,
            models_check_pending: false,
            waiting_dirty: false,
            sync_dirty: false,
            covered_by_settings: false,
            _subscriptions: subscriptions,
        };
        // The list box that takes focus by keyboard shows its selected
        // meeting: Enter, Rename and Delete act on it, which must not happen
        // out of view (round 14, council R14B-1: Tab back after the wheel
        // left it 2,880 px away). A press chooses the meeting it lands on.
        let shown =
            kit::on_keyboard_focus(&view.focus.clone(), window, cx, |this: &mut Self, _, cx| {
                if let Some(row) = this.selected {
                    this.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                    cx.notify();
                }
            });
        view._subscriptions.push(shown);
        if embedded {
            // The window before this one may have closed under Settings, or the
            // caller may immediately cover Meetings with Settings. Uncover now
            // and defer any pending/initial search by one foreground turn so
            // direct reopen into Settings runs 0 hidden Meetings searches.
            let initial_query =
                (view.state.read(cx).search().generation() == 0).then(|| view.filters(cx).query());
            view.state.update(cx, |state, cx| {
                state.uncover_search_for_window_open(initial_query, cx);
            });
        } else {
            if view.state.read(cx).search().generation() == 0 {
                view.search_now(cx);
            }
            view.state
                .update(cx, |state, cx| state.cover_search(false, cx));
        }
        view.sync_with_window(Some(window), None, cx);
        view.check_transcription_models(false, cx);
        view
    }

    fn is_visible(&self, cx: &App) -> bool {
        !self.covered_by_settings
            && (!self.embedded
                || matches!(
                    self.state.read(cx).route(),
                    Route::Meetings | Route::LibraryPerson { .. }
                ))
    }

    pub(crate) fn set_covered_by_settings(
        &mut self,
        covered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.covered_by_settings == covered {
            return;
        }
        self.covered_by_settings = covered;
        self.state
            .update(cx, |state, cx| state.cover_search(covered, cx));
        if !covered && self.is_visible(cx) {
            self.on_enter_route(window, cx);
        }
    }

    pub(crate) fn on_enter_route(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_visible(cx) {
            return;
        }
        if self.sync_dirty {
            self.sync_dirty = false;
            self.waiting_dirty = false;
            self.sync_with_window(Some(window), None, cx);
        } else if self.waiting_dirty {
            self.waiting_dirty = false;
            self.sync_waiting(Some(window), cx);
        }
        if self.models_check_pending {
            self.models_check_pending = false;
            self.check_transcription_models(true, cx);
        }
        self.follow_day(cx);
    }

    /// Moves the headings and the date filters to the local day. A range of
    /// chosen dates keeps its dates.
    pub(crate) fn follow_day(&mut self, cx: &mut Context<Self>) {
        if !self.is_visible(cx) {
            return;
        }
        let filters = self.filters.query();
        let search = self.state.read(cx).search().query();
        if (filters.since, filters.until) != (search.since, search.until) {
            self.search_now(cx);
        }
        if self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.day != local_day())
        {
            self.sync_with_window(None, None, cx);
        }
    }

    fn sync_missing_models(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let profile = &state.config().profile;
        let catalog = state.model_catalog().read(cx);
        if !catalog.loaded() {
            return;
        }
        let next = if catalog.error().is_some() || !catalog.list_matches_profile(profile) {
            None
        } else {
            let missing = catalog.list().missing_profile_models();
            (!missing.is_empty())
                .then(|| (missing.len(), missing.iter().map(|row| row.bytes).sum()))
        };
        if next != self.missing_models {
            self.missing_models = next;
            cx.notify();
        }
    }

    fn check_transcription_models(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.sync_missing_models(cx);
        let catalog = self.state.read(cx).model_catalog().clone();
        catalog.update(cx, |catalog, cx| {
            if refresh {
                catalog.schedule_refresh(cx);
            } else {
                catalog.ensure_loaded(cx);
            }
        });
    }

    /// The filters as currently entered.
    pub fn filters(&self, cx: &App) -> LibraryFilters {
        LibraryFilters {
            text: self.search_input.read(cx).value().to_string(),
            ..self.filters.clone()
        }
    }

    pub fn rows(&self) -> &[LibraryRow] {
        &self.rows
    }

    /// The selected meeting, kept while it stays listed.
    #[cfg(test)]
    pub fn selected_meeting(&self) -> Option<&MeetingId> {
        self.selected_id.as_ref()
    }

    pub(crate) fn place(&self, cx: &App) -> LibraryPlace {
        let filters = self.filters(cx);
        let position = self
            .pending_scroll
            .as_ref()
            .filter(|(query, _)| *query == filters.query())
            .map_or_else(|| self.list_position(cx), |(_, position)| position.clone());
        LibraryPlace {
            filters,
            selected: self.selected_id.clone(),
            position,
        }
    }

    fn list_position(&self, cx: &App) -> ListPosition {
        let offset = self.scroll.base_handle().offset();
        let mut inset = offset.y;
        let anchor = self.measured.and_then(|_| {
            self.sizes.iter().enumerate().find_map(|(row, size)| {
                let top = inset;
                inset += size.height;
                let meeting = (inset > px(0.))
                    .then(|| self.row_meeting(row, cx))
                    .flatten()?;
                Some(ScrollAnchor {
                    meeting,
                    inset: top,
                })
            })
        });
        let loaded = self.state.read(cx).search().results().len();
        ListPosition {
            offset,
            anchor,
            loaded,
        }
    }

    pub(crate) fn restore_place(
        &mut self,
        place: LibraryPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = place.filters.query();
        let restore_filters = self.filters(cx) != place.filters;
        self.selected_id = place.selected;
        self.pending_delete_selection = None;
        if restore_filters {
            self.filters = place.filters;
            self.clear_custom_date(window, cx);
            if let Some(DateFilter::Custom(start, end)) = self.filters.date {
                self.date_picker.update(cx, |picker, cx| {
                    picker.set_date(kit::DateSelection::Range(Some((start, end))), window, cx);
                });
            }
            let text = std::mem::take(&mut self.filters.text);
            self.search_input.update(cx, |input, cx| {
                input.set_value(text, window, cx);
            });
        }
        let search = self.state.read(cx).search();
        let start = restore_filters || search.query() != &query;
        self.selected = if start || !search.lists_current_query() {
            None
        } else {
            self.selected_id
                .as_ref()
                .and_then(|id| meeting_row(&self.rows, search.results(), id))
        };
        // A saved offset can be clamped by an earlier query or by a page
        // that ends before the saved row. Wait until both rows and sizes
        // describe the part of the restored query that contains the anchor.
        self.pending_scroll = Some((query, place.position));
        if start {
            self.search_now(cx);
        } else {
            self.page_towards_scroll_anchor(cx);
        }
        cx.notify();
    }

    fn pending_scroll_anchor(
        &self,
        search: &pages::MeetingSearch,
    ) -> Option<(&ListPosition, Option<usize>)> {
        let (query, position) = self.pending_scroll.as_ref()?;
        if query != search.query() || !search.lists_current_query() {
            return None;
        }
        let row = position
            .anchor
            .as_ref()
            .and_then(|anchor| meeting_row(&self.rows, search.results(), &anchor.meeting));
        Some((position, row))
    }

    fn needs_more_for_scroll(
        search: &pages::MeetingSearch,
        position: &ListPosition,
        row: Option<usize>,
    ) -> bool {
        search.has_more()
            && row.is_none()
            && (position.anchor.is_some()
                || (position.offset.y < px(0.) && search.results().len() < position.loaded))
    }

    fn page_towards_scroll_anchor(&self, cx: &mut Context<Self>) {
        let search = self.state.read(cx).search();
        if let Some((position, row)) = self.pending_scroll_anchor(search)
            && Self::needs_more_for_scroll(search, position, row)
        {
            // The restored viewport may be near the start of this page,
            // so the ordinary near-end paging trigger may never fire.
            self.defer_load_more(cx);
        }
    }

    fn restore_pending_scroll(&mut self, cx: &App) {
        let search = self.state.read(cx).search();
        let Some((position, row)) = self.pending_scroll_anchor(search) else {
            return;
        };
        if Self::needs_more_for_scroll(search, position, row) {
            return;
        }
        let mut offset = position.offset;
        if let Some((row, anchor)) = row.zip(position.anchor.as_ref()) {
            let top = self.sizes[..row]
                .iter()
                .fold(px(0.), |y, size| y + size.height);
            offset.y = anchor.inset - top;
        }
        self.scroll.base_handle().set_offset(offset);
        self.pending_scroll = None;
    }

    #[cfg(test)]
    pub(crate) fn test_search_input(&self) -> &Entity<InputState> {
        &self.search_input
    }

    #[cfg(test)]
    pub(crate) fn test_scroll(&self) -> &gpui::ScrollHandle {
        self.scroll.base_handle()
    }

    pub(crate) fn list_focus(&self, cx: &App) -> FocusHandle {
        if self.has_meetings() {
            self.focus.clone()
        } else if !self.visible_waiting(cx).is_empty() {
            self.waiting_focus.clone()
        } else {
            self.view_focus.clone()
        }
    }

    pub(crate) fn index_banner_state(&self, cx: &App) -> IndexBannerState {
        let search = self.state.read(cx).search();
        IndexBannerState {
            missing: search.index_missing(),
            needs_repair: search
                .error()
                .is_some_and(|error| error.code == "index_repair"),
            status: self
                .index_repair
                .as_ref()
                .map(|repair| repair.status(i18n::locale(cx))),
            rebuilt_announcement: self.index_rebuilt_announcement,
        }
    }

    pub(crate) fn has_meetings(&self) -> bool {
        !self.rows.is_empty()
    }

    pub(crate) fn select_after_deleting(
        &mut self,
        id: &MeetingId,
        neighbours: [Option<MeetingId>; 2],
        cx: &mut Context<Self>,
    ) {
        let search = self.state.read(cx).search();
        let row = meeting_row(&self.rows, search.results(), id);
        if row.is_none() && !search.lists_current_query() {
            self.pending_delete_selection = Some((id.clone(), neighbours));
            self.selected = None;
            self.selected_id = None;
            cx.notify();
            return;
        }
        self.pending_delete_selection = None;
        let row = row.or(self.selected);
        let next = next_meeting_row(&self.rows, row, true)
            .or_else(|| row.and_then(|row| next_meeting_row(&self.rows, Some(row), false)));
        self.selected = next;
        self.selected_id = next.and_then(|row| self.row_meeting(row, cx));
        cx.notify();
    }

    pub(crate) fn focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(row) = self.selected {
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
        self.list_focus(cx).focus(window, cx);
    }

    pub fn apps(&self) -> &[String] {
        &self.choices.apps
    }

    /// Opens the list from its top with only the filter that `set` chooses.
    fn show_filtered(
        &mut self,
        set: impl FnOnce(&mut LibraryFilters),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_filters(window, cx);
        self.selected = None;
        self.selected_id = None;
        self.pending_delete_selection = None;
        self.scroll.base_handle().set_offset(point(px(0.), px(0.)));
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        set(&mut self.filters);
        self.search_now(cx);
    }

    pub(crate) fn show_person_meetings(
        &mut self,
        person: &broscribe_core::PersonId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_filtered(|filters| filters.person = person.to_string(), window, cx);
    }

    pub(crate) fn show_without_summary(
        &mut self,
        today: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_filtered(
            |filters| {
                filters.date = today.then_some(DateFilter::Today);
                filters.has_summary = Some(false);
            },
            window,
            cx,
        );
        self.focus_list(window, cx);
    }

    /// Applies an exact tag result from global Search to the Meetings list.
    pub(crate) fn show_tag_meetings(
        &mut self,
        tag: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_filtered(|filters| filters.tag = tag, window, cx);
    }

    /// Opens Meetings filtered to meetings whose topics contain `topic`.
    pub(crate) fn show_topic_meetings(
        &mut self,
        topic: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_filtered(|filters| filters.topic = topic, window, cx);
        self.focus_list(window, cx);
    }

    pub fn set_app_filter(&mut self, app: Option<String>, cx: &mut Context<Self>) {
        if self.filters.app != app {
            self.filters.app = app;
            self.search_now(cx);
        }
    }

    pub fn set_source_filter(&mut self, source: Option<Source>, cx: &mut Context<Self>) {
        if self.filters.source != source {
            self.filters.source = source;
            self.search_now(cx);
        }
    }

    /// Searches after [`SEARCH_DEBOUNCE`] unless more typing arrives
    /// (replacing the task cancels the previous timer).
    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        if non_blank(&self.search_input.read(cx).value())
            == self.state.read(cx).search().query().text
        {
            self.pending_search = None;
            return;
        }
        self.pending_search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            this.update(cx, |this, cx| this.search_now(cx)).ok();
        }));
    }

    /// Runs the search for the current filters immediately.
    pub fn search_now(&mut self, cx: &mut Context<Self>) {
        self.pending_search = None;
        let query = self.filters(cx).query();
        if self
            .pending_scroll
            .as_ref()
            .is_some_and(|(pending, _)| pending != &query)
        {
            self.pending_scroll = None;
        }
        self.state
            .update(cx, |state, cx| state.search_meetings(query, cx));
    }

    pub(crate) fn is_composing(&self, cx: &App) -> bool {
        self.search_input.read(cx).is_composing()
    }

    /// Without a search to undo, the list stays as it is.
    pub(crate) fn clear_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_results = false;
        self.pending_search = None;
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        if self.state.read(cx).search().query().text.is_some() {
            self.search_now(cx);
        }
    }

    fn retry_search(&mut self, cx: &mut Context<Self>) {
        if self.filters(cx).query() == *self.state.read(cx).search().query() {
            self.pending_search = None;
            self.state.update(cx, |state, cx| state.rerun_search(cx));
        } else {
            self.search_now(cx);
        }
    }

    pub(super) fn visible_waiting(&self, cx: &App) -> Vec<&PendingRecordingRow> {
        let search = self.state.read(cx).search();
        let filtering = search.query().text.is_some() || self.filters.is_filtering();
        if !filtering {
            return self.waiting.rows.iter().collect();
        }
        self.waiting
            .rows
            .iter()
            .filter(|row| waiting_stop_warning(row).is_some())
            .collect()
    }

    fn empty_library(&self, cx: &App) -> bool {
        let search = self.state.read(cx).search();
        search.results().is_empty()
            && search.loading() != Some(Load::Search)
            && search.error().is_none()
            && search.transcript_error().is_none()
            && !search.index_missing()
            && self.now.is_none()
            && self.visible_waiting(cx).is_empty()
            && search.query().text.is_none()
            && !self.filters.is_filtering()
    }

    /// Lists the next page of the search, if there is one.
    pub fn load_more(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.load_more_meetings(cx);
        });
    }

    fn defer_load_more(&self, cx: &mut Context<Self>) {
        let search = self.state.read(cx).search();
        if !search.has_more()
            || search.loading().is_some()
            || search.error().is_some()
            || search.transcript_error().is_some()
        {
            return;
        }
        let generation = search.generation();
        let view = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = view.update(cx, |view, cx| {
                if view.state.read(cx).search().generation() == generation {
                    view.load_more(cx);
                }
            });
        });
    }

    /// "Try again" beside a transcript failure: the failed page through
    /// Load more when it failed there and is still next, otherwise the
    /// search from its first page.
    fn retry_transcripts(&mut self, cx: &mut Context<Self>) {
        let search = self.state.read(cx).search();
        let more = search.has_more() && search.transcript_error().is_some_and(|e| e.retry_more);
        if more {
            self.load_more(cx);
        } else {
            self.retry_search(cx);
        }
    }

    /// Value-comparing observer for the Activity feed (K42): ignores progress
    /// ticks and repaints Meetings only when the progress-free `WaitingSnapshot`
    /// actually changes. Defers projection while `LibraryView` is off-screen
    /// (flushed on `on_enter_route`) and passes the computed snapshot into
    /// `sync_with_window` so it is never computed twice.
    fn sync_waiting(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if !self.is_visible(cx) {
            self.waiting_dirty = true;
            return;
        }
        self.waiting_dirty = false;
        let next = WaitingSnapshot::from_state(self.state.read(cx), cx);
        if next == self.waiting {
            return;
        }
        self.sync_with_window(window, Some(next), cx);
    }

    /// Follows the state: rebuilds rows when the results changed (keeping
    /// the selected meeting where it is still listed), reloads the app list
    /// when meetings changed, and repaints only when what it shows changed.
    fn sync_with_window(
        &mut self,
        window: Option<&mut Window>,
        precomputed_waiting: Option<WaitingSnapshot>,
        cx: &mut Context<Self>,
    ) {
        let visible = self.is_visible(cx);
        let state = self.state.read(cx);
        let revisions = (
            state.meetings_revision(),
            state.people_revision(),
            state.config().revision(),
        );
        let search = state.search();
        let daemon = state.daemon().map(|daemon| daemon.read(cx));
        let connected = daemon.is_some_and(|daemon| daemon.connected);
        let now = daemon
            .filter(|daemon| daemon.connected && !daemon.agent_library().elsewhere())
            .and_then(|daemon| NowRow::from_panel(&daemon.panel));
        let (waiting, waiting_changed) = match precomputed_waiting {
            Some(next) => {
                let changed = next != self.waiting;
                (next, changed)
            }
            None if visible => {
                self.waiting_dirty = false;
                let next = WaitingSnapshot::from_state(state, cx);
                let changed = next != self.waiting;
                (next, changed)
            }
            None => {
                self.waiting_dirty = true;
                (self.waiting.clone(), false)
            }
        };
        let now_changed = now != self.now || connected != self.daemon_connected;
        let (revision, loading, error, transcript_error, more) = (
            search.revision(),
            search.loading(),
            search.error(),
            search.transcript_error(),
            search.has_more(),
        );
        let healthy_gen = search.healthy_index_generation();
        let search_has_index_problem = search.has_index_problem();
        let deferred_refresh = state.search_refresh_pending();
        let probe_id = state.index_health_probe_id();
        let filtering = search.query().text.is_some() || self.filters.is_filtering();
        let locale = i18n::locale(cx);
        let locale_changed = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.locale != locale);
        let today = local_day();
        let day_changed = self.shown.as_ref().is_some_and(|shown| shown.day != today);
        // A refresh presents the same settled UI until any result changes.
        let visible_loading = loading.filter(|load| *load != Load::Refresh);
        let unchanged = self.shown.as_ref().is_some_and(|shown| {
            !now_changed
                && !waiting_changed
                && !locale_changed
                && !day_changed
                && shown.revision == revision
                && shown.filtering == filtering
                && shown.loading == visible_loading
                && shown.error.as_ref() == error
                && shown.index_missing == search.index_missing()
                && shown.transcript_error.as_ref() == transcript_error
                && shown.more == more
        });
        let rebuild = self.now != now
            || waiting_changed
            || locale_changed
            || day_changed
            || self.shown.as_ref().map(|shown| shown.revision) != Some(revision)
            || self.shown.as_ref().map(|shown| shown.filtering) != Some(filtering);
        let shown = (!unchanged).then(|| Shown {
            locale,
            day: today,
            revision,
            filtering,
            loading: visible_loading,
            error: error.cloned(),
            index_missing: search.index_missing(),
            transcript_error: transcript_error.cloned(),
            more,
        });
        let now_selected =
            self.selected.and_then(|row| self.rows.get(row)) == Some(&LibraryRow::Now);
        let same_session = self
            .now
            .as_ref()
            .zip(now.as_ref())
            .is_some_and(|(old, new)| old.session == new.session);
        let had_rows = !self.rows.is_empty();
        self.now = now;
        self.waiting = waiting;
        self.daemon_connected = connected;
        if rebuild {
            let hits = search.results();
            let filtering = search.query().text.is_some() || self.filters.is_filtering();
            let mut hidden_sessions: std::collections::HashSet<&str> =
                std::collections::HashSet::new();
            if let Some(now) = self.now.as_ref() {
                hidden_sessions.insert(now.session.as_str());
            }
            for row in &self.waiting.rows {
                if !filtering || waiting_stop_warning(row).is_some() {
                    hidden_sessions.insert(row.session_id.as_str());
                }
            }
            self.rows = project_rows(search, self.now.as_ref(), &hidden_sessions, today.0, locale);
            if self.pending_scroll.is_none()
                && search.lists_current_query()
                && let Some((query, mut position)) = self.drawn.take()
            {
                let offset = self.scroll.base_handle().offset();
                if query != *search.query() {
                    // Another list is read from its first row.
                    self.scroll.base_handle().set_offset(Point::default());
                } else if offset.y < px(0.)
                    && let Some(anchor) = &mut position.anchor
                    && meeting_row(&self.rows, hits, &anchor.meeting).is_some()
                {
                    // Rows added or removed above must not move what is read.
                    anchor.inset += offset.y - position.offset.y;
                    self.pending_scroll = Some((query, position));
                }
            }
            self.measured = None;
            self.set_size = 0;
            // Each meeting's index among the meetings, from 0 (see
            // `kit::InSet`); a day heading is not in the set.
            self.positions = self
                .rows
                .iter()
                .map(|row| {
                    let index = self.set_size;
                    if !matches!(row, LibraryRow::Day(_)) {
                        self.set_size += 1;
                    }
                    index
                })
                .collect();
            self.selected = self
                .selected_id
                .as_ref()
                .and_then(|id| meeting_row(&self.rows, hits, id))
                .or_else(|| (now_selected && same_session).then_some(1))
                .or_else(|| {
                    (now_selected && !same_session).then(|| {
                        self.rows
                            .iter()
                            .position(|row| matches!(row, LibraryRow::Meeting(_)))
                    })?
                });
            let meeting_at = |row| match self.rows.get(row) {
                Some(LibraryRow::Meeting(i)) => hits.get(*i).map(|hit| hit.meeting_id.clone()),
                _ => None,
            };
            // Only rewrite `selected_id` when NowRow was selected and vanished:
            // preserving `selected_id` across ordinary rebuilds lets
            // `restore_place` find a meeting once its page loads.
            if now_selected && !same_session {
                self.selected_id = self.selected.and_then(meeting_at);
            }
            if search.lists_current_query()
                && let Some((deleted_id, neighbours)) = self.pending_delete_selection.take()
            {
                let row = meeting_row(&self.rows, hits, &deleted_id);
                self.selected = neighbours
                    .iter()
                    .flatten()
                    .find_map(|id| meeting_row(&self.rows, hits, id))
                    .or_else(|| next_meeting_row(&self.rows, row, true))
                    .or_else(|| row.and_then(|row| next_meeting_row(&self.rows, Some(row), false)));
                self.selected_id = self.selected.and_then(meeting_at);
            }
        }
        if loading.is_none() && error.is_some() {
            self.pending_delete_selection = None;
        }
        if loading == Some(Load::Search) && search.results().is_empty() {
            if self.initial_load.is_none() && !self.show_loading {
                self.initial_load = Some(cx.spawn(async move |view, cx| {
                    cx.background_executor().timer(INITIAL_LOAD_DELAY).await;
                    let _ = view.update(cx, |view, cx| {
                        view.initial_load = None;
                        if view.state.read(cx).search().loading() == Some(Load::Search)
                            && view.state.read(cx).search().results().is_empty()
                        {
                            view.show_loading = true;
                            cx.notify();
                        }
                    });
                }));
            }
        } else {
            self.initial_load = None;
            self.show_loading = false;
        }
        if self
            .pending_scroll
            .as_ref()
            .is_some_and(|(query, _)| query != search.query())
        {
            self.pending_scroll = None;
        }
        self.page_towards_scroll_anchor(cx);
        // If the ListBox just vanished (e.g., NowRow moved to Waiting and
        // no meetings remain) while it held keyboard focus, hand focus off
        // cleanly to Waiting or the library container.
        if let Some(window) = window {
            let waiting_visible = !self.visible_waiting(cx).is_empty();
            if rebuild
                && had_rows
                && self.rows.is_empty()
                && self.focus.contains_focused(window, cx)
            {
                if waiting_visible {
                    self.waiting_focus.focus(window, cx);
                } else {
                    self.view_focus.focus(window, cx);
                }
            } else if !waiting_visible && self.waiting_focus.is_focused(window) {
                if !self.rows.is_empty() {
                    self.focus.focus(window, cx);
                } else {
                    self.view_focus.focus(window, cx);
                }
            }
        }
        if self.seen_revisions != Some(revisions) {
            if visible {
                self.seen_revisions = Some(revisions);
                self.reload_choices(cx);
            } else {
                self.sync_dirty = true;
            }
        }
        let mut repair_cleared = false;
        if let Some(IndexRepair::Failed { healthy_at, .. }) = self.index_repair {
            if healthy_gen > healthy_at && !search_has_index_problem {
                self.index_repair = None;
                self.probed_meetings_revision = None;
                repair_cleared = true;
            } else if deferred_refresh
                && !search_has_index_problem
                && self.probed_meetings_revision != Some((revisions.0, probe_id))
                && let Some(id) = self
                    .state
                    .update(cx, |state, cx| state.probe_index_health_if_hidden(true, cx))
            {
                self.probed_meetings_revision = Some((revisions.0, id));
            }
        }
        if let Some(shown) = shown {
            self.shown = Some(shown);
            cx.notify();
        } else if repair_cleared {
            cx.notify();
        }
    }

    fn reload_choices(&mut self, cx: &mut Context<Self>) {
        self.choices_generation += 1;
        let generation = self.choices_generation;
        let library = self.state.read(cx).library().clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                FilterChoices::read(&library, &data_dir)
            });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if generation != this.choices_generation {
                    return;
                }
                match result {
                    Ok(mut choices) => {
                        choices.relabel_self(i18n::locale(cx));
                        if this.choices != choices {
                            this.choices = choices;
                            cx.notify();
                        }
                    }
                    Err(e) => tracing::warn!(code = e.code(), "reading library filter choices"),
                }
            })
            .ok();
        })
        .detach();
    }

    /// The meeting shown by `row`, if it shows one.
    fn row_meeting(&self, row: usize, cx: &App) -> Option<MeetingId> {
        let Some(LibraryRow::Meeting(i)) = self.rows.get(row) else {
            return None;
        };
        self.state
            .read(cx)
            .search()
            .results()
            .get(*i)
            .map(|h| h.meeting_id.clone())
    }

    fn open_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.rows.get(row) == Some(&LibraryRow::Now) {
            let present = self.state.read(cx).daemon().and_then(|daemon| {
                let daemon = daemon.read(cx);
                daemon
                    .connected
                    .then(|| NowRow::from_panel(&daemon.panel))
                    .flatten()
            });
            if self
                .now
                .as_ref()
                .zip(present.as_ref())
                .is_some_and(|(shown, current)| shown.session == current.session)
            {
                self.select(Some(row), cx);
                window.dispatch_action(Box::new(crate::menu::ShowRecordingControls), cx);
            }
            return;
        }
        if let Some(id) = self.row_meeting(row, cx) {
            let segment = self
                .state
                .read(cx)
                .search()
                .transcript_match(&id)
                .and_then(|hit| hit.segment);
            self.select(Some(row), cx);
            cx.emit(LibraryEvent::SelectMeeting {
                id,
                segment,
                action: None,
            });
        }
    }

    fn run_row_command(
        &mut self,
        id: &MeetingId,
        action: Option<RowCommand>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An open menu is bound to the row it was opened on. If a refresh
        // removed it, do not apply a command to the new selection.
        let Some(row) = meeting_row(&self.rows, self.state.read(cx).search().results(), id) else {
            return;
        };
        self.focus.focus(window, cx);
        if action.is_none() {
            self.open_row(row, window, cx);
            return;
        }
        self.select(Some(row), cx);
        cx.emit(LibraryEvent::SelectMeeting {
            id: id.clone(),
            segment: None,
            action,
        });
    }

    fn open_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, id)) = self.selected.zip(self.selected_id.clone()) else {
            return;
        };
        let scroll = self.scroll.base_handle();
        let viewport = scroll.bounds();
        // The virtual list lays out only mounted rows. Its base handle has
        // no child bounds indexed by logical row.
        let bottom = self
            .sizes
            .iter()
            .take(row + 1)
            .fold(viewport.top() + scroll.offset().y, |y, size| {
                y + size.height
            });
        let position = point(
            viewport.right() - window.rem_size() * kit::SPACE_4.0,
            bottom.max(viewport.top()).min(viewport.bottom()),
        );
        self.open_row_menu_at(id, position, window, cx);
    }

    fn open_row_menu_at(
        &mut self,
        id: MeetingId,
        origin: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_row_menu(window, cx);
        // Named as the row's More button is ("Actions for …").
        let state = self.state.read(cx);
        let hit = state
            .search()
            .results()
            .iter()
            .find(|hit| hit.meeting_id == id);
        let title = hit.and_then(|hit| hit.title.clone());
        let retry = hit.is_some_and(|hit| {
            hit.processing_status == broscribe_core::schema::ProcessingStatus::Failed
        });
        if !retry {
            self.show_row_menu(origin, (id, title), None, window, cx);
            return;
        }

        // Check the library files on demand. A reference can disappear
        // without the indexed meeting row changing.
        let library = state.library().clone();
        let route = state.route().clone();
        let opener = window.focused(cx);
        let meeting = id.clone();
        let lookup = cx.background_executor().spawn(async move {
            library
                .load_meeting_without_words(&meeting)
                .is_ok_and(|meeting| broscribe_core::ops::recording_available(&library, &meeting))
        });
        self.row_menu_lookup = Some(cx.spawn_in(window, async move |view, cx| {
            let available = lookup.await;
            let _ = view.update_in(cx, |view, window, cx| {
                view.row_menu_lookup = None;
                if view.selected_id.as_ref() == Some(&id)
                    && view.state.read(cx).route() == &route
                    && window.focused(cx) == opener
                {
                    view.show_row_menu(origin, (id, title), Some(available), window, cx);
                }
            });
        }));
    }

    fn show_row_menu(
        &mut self,
        origin: Point<Pixels>,
        (id, title): (MeetingId, Option<String>),
        retry_available: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let locale = crate::i18n::locale(cx);
        self.row_menu = Some(kit::RowPopup::open(
            origin,
            &self.focus,
            crate::i18n::fmt_in(
                locale,
                crate::i18n::Key::LibraryRowActions,
                &[("title", meeting_title(title.as_deref(), locale))],
            ),
            window,
            cx,
            |menu| Self::row_menu_items(menu, this, id, retry_available, locale),
            Self::close_row_menu,
        ));
        cx.notify();
    }

    fn close_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.row_menu_lookup = None;
        if let Some(open) = self.row_menu.take() {
            open.restore_focus(window, cx);
            cx.notify();
        }
    }

    fn select(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        if let Some(row) = row {
            self.pending_delete_selection = None;
            self.selected = Some(row);
            self.selected_id = self.row_meeting(row, cx);
            self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn on_list_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The platform keymap already binds this on Windows and Linux.
        // Keep the same keyboard path in the list on macOS.
        if ev.keystroke.key == "f10"
            && ev.keystroke.modifiers
                == (gpui::Modifiers {
                    shift: true,
                    ..gpui::Modifiers::none()
                })
        {
            self.open_row_menu(window, cx);
            cx.stop_propagation();
            return;
        }
        if ev.keystroke.modifiers.modified() {
            return;
        }
        match ev.keystroke.key.as_str() {
            "down" => {
                match next_meeting_row(&self.rows, self.selected, true) {
                    Some(next) => self.select(Some(next), cx),
                    // Past the last row: the next page, if any.
                    None => self.load_more(cx),
                }
            }
            "up" => {
                let prev = next_meeting_row(&self.rows, self.selected, false);
                self.select(prev, cx);
            }
            "home" => {
                let first = next_meeting_row(&self.rows, None, true);
                self.select(first, cx);
                // Show the top of the list, the first day's heading too.
                self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
            "end" => {
                let last = next_meeting_row(&self.rows, None, false);
                self.select(last, cx);
            }
            "pageup" | "pagedown" => {
                let down = ev.keystroke.key == "pagedown";
                let mut row = self.selected;
                let scroll = self.scroll.base_handle();
                let viewport = scroll.bounds().size.height;
                let top = -scroll.offset().y;
                let mut origin = px(0.);
                let mut fully_visible = 0;
                for (index, size) in self.sizes.iter().enumerate() {
                    let end = origin + size.height;
                    if end > top + viewport {
                        break;
                    }
                    if origin >= top && !matches!(self.rows[index], LibraryRow::Day(_)) {
                        fully_visible += 1;
                    }
                    origin = end;
                }
                for _ in 0..fully_visible.max(1) {
                    let Some(next) = next_meeting_row(&self.rows, row, down) else {
                        break;
                    };
                    row = Some(next);
                }
                self.select(row, cx);
            }
            "escape" if self.embedded => cx.emit(LibraryEvent::FocusSearch),
            "escape" => self.focus_search(window, cx),
            "enter" | "space" => {
                if let Some(row) = self.selected {
                    self.open_row(row, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_search_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The keywords-only button inside the field answers its own keys.
        if event.keystroke.modifiers.modified() || !self.search_has_focus(window, cx) {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" if !self.search_input.read(cx).value().is_empty() => {
                self.clear_text(window, cx);
            }
            "escape" | "down" | "enter" => {
                if self.pending_search.is_some() {
                    self.search_now(cx);
                }
                if self.state.read(cx).search().loading() == Some(Load::Search) {
                    self.focus_results = true;
                } else {
                    self.focus_first_result(window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    fn focus_first_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = next_meeting_row(&self.rows, None, true);
        self.select(first, cx);
        self.focus_list(window, cx);
    }

    pub(crate) fn search_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.search_input
            .read(cx)
            .focus_handle(cx)
            .contains_focused(window, cx)
    }

    /// Opens a native path picker with `options` and routes chosen paths to
    /// the import sheet.
    fn open_import_picker(&mut self, mut options: PathPromptOptions, cx: &mut Context<Self>) {
        options.prompt = Some(crate::i18n::t(crate::i18n::Key::ShortcutsGroupImport, cx).into());
        let picked = pick_import_paths(options, cx);
        cx.spawn(async move |_, cx| match picked.await {
            Ok(Some(paths)) if !paths.is_empty() => {
                cx.update(|cx| ImportRuns::request_dialog(paths, cx))
            }
            Err(e) => tracing::warn!("open panel: {e}"),
            _ => {}
        })
        .detach();
    }

    /// Each visit starts with a meeting that will be saved to the library.
    fn choose_import(&mut self, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.navigate(Route::Import, cx));
    }

    /// Files-only picker ([`ImportRecordings`]).
    pub(crate) fn choose_recordings(&mut self, cx: &mut Context<Self>) {
        self.open_import_picker(import_recordings_options(), cx);
    }

    /// Folders-only picker (`ImportFolder`).
    pub(crate) fn choose_folder(&mut self, cx: &mut Context<Self>) {
        self.open_import_picker(import_folder_options(), cx);
    }

    pub(crate) fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.empty_library(cx) {
            return;
        }
        self.search_input.update(cx, |input, cx| {
            input.focus_handle(cx).focus(window, cx);
            input.select_all(window, cx);
        });
    }

    fn filter_values(&self, cx: &gpui::App) -> [Option<String>; 8] {
        let locale = i18n::locale(cx);
        let t = |key| i18n::t_in(locale, key);
        let value = |key, text: &str| {
            i18n::fmt_in(
                locale,
                Key::LibraryFilterValue,
                &[("label", t(key)), ("value", text)],
            )
        };
        [
            non_blank(&self.filters.person)
                .map(|person| value(Key::LibraryFilterPerson, &self.choices.person_name(&person))),
            non_blank(&self.filters.tag).map(|tag| value(Key::MeetingHeaderTag, &tag)),
            self.filters
                .app
                .as_deref()
                .map(|app| value(Key::LibraryFilterApp, &self.choices.app_name(app))),
            self.filters.source.map(|source| {
                value(
                    Key::MeetingSource,
                    t(match source {
                        Source::Recording => Key::MeetingRecorded,
                        Source::Import => Key::MeetingImported,
                    }),
                )
            }),
            self.filters
                .date
                .map(|date| value(Key::ImportDate, &date.display(locale))),
            self.filters.needs_names.map(|active| {
                t(if active {
                    Key::LibraryFilterNeedsNames
                } else {
                    Key::LibraryFilterNamed
                })
                .into()
            }),
            self.filters.has_summary.map(|active| {
                t(if active {
                    Key::LibraryHasSummary
                } else {
                    Key::LibraryNoSummary
                })
                .into()
            }),
            non_blank(&self.filters.topic)
                .map(|topic| value(Key::LibraryFilterTopicContains, &topic)),
        ]
    }

    fn reset_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filters = LibraryFilters {
            order: self.filters.order,
            ..LibraryFilters::default()
        };
        self.clear_custom_date(window, cx);
    }

    fn clear_custom_date(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.custom_date_open = false;
        self.date_picker.update(cx, |picker, cx| {
            picker.set_date(kit::DateSelection::Range(None), window, cx);
        });
    }

    pub(crate) fn focus_imports(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.import_details = true;
        self.import_focus.focus(window, cx);
        cx.notify();
    }

    fn repair_index(&mut self, cx: &mut Context<Self>) {
        if matches!(self.index_repair, Some(IndexRepair::Pending)) {
            return;
        }
        let dispatched_healthy_gen = self.state.read(cx).search().healthy_index_generation();
        self.index_repair = Some(IndexRepair::Pending);
        self.index_rebuilt_announcement = None;
        self.probed_meetings_revision = None;
        cx.notify();
        let task = self.state.read(cx).run_cli(
            crate::views::settings::args(["library", "repair", "--only", "index", "--yes"]),
            ChildKind::Command,
            cx,
        );
        cx.spawn(async move |view, cx| {
            let result = task.await;
            let _ = view.update(cx, |view, cx| {
                view.index_repair = match result {
                    Ok(_) => {
                        view.index_repair_seq += 1;
                        view.index_rebuilt_announcement = Some(view.index_repair_seq);
                        view.state.update(cx, |state, cx| state.refresh_all(cx));
                        None
                    }
                    Err(error) => {
                        let search = view.state.read(cx).search();
                        let current_healthy_gen = search.healthy_index_generation();
                        if current_healthy_gen > dispatched_healthy_gen
                            && !search.has_index_problem()
                        {
                            None
                        } else {
                            Some(IndexRepair::Failed {
                                error,
                                healthy_at: current_healthy_gen,
                            })
                        }
                    }
                };
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use broscribe_core::index::MetadataMatch;
    use broscribe_core::schema::ProcessingStatus;
    use chrono::{DateTime, FixedOffset, TimeZone as _};
    use gpui::{Render, Role, px, size};

    use super::*;

    fn hit(id: &str, at: DateTime<FixedOffset>) -> MeetingHit {
        MeetingHit {
            meeting_id: MeetingId::parse(id).unwrap(),
            title: Some(id.into()),
            started_at: at,
            duration_s: 60.0,
            tags: Vec::new(),
            snippet: None,
            processing_status: ProcessingStatus::Done,
            participant_count: 0,
            row: Default::default(),
            provisional_session_id: None,
            metadata_match: None,
            matched_person: None,
            source: Source::Import,
            app: None,
        }
    }

    fn local(y: i32, m: u32, d: u32, h: u32) -> DateTime<FixedOffset> {
        Local
            .with_ymd_and_hms(y, m, d, h, 0, 0)
            .earliest()
            .unwrap()
            .fixed_offset()
    }

    #[test]
    fn groups_meetings_by_local_day() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 14).unwrap();
        let hits = [
            hit("m-00000a", local(2026, 11, 14, 9)),
            hit("m-00000b", local(2026, 11, 14, 8)),
            hit("m-00000c", local(2026, 11, 13, 15)),
            hit("m-00000d", local(2026, 11, 10, 10)),
            hit("m-00000e", local(2026, 10, 28, 10)),
            hit("m-00000f", local(2026, 10, 8, 10)),
            hit("m-000007", local(2025, 11, 8, 10)),
        ];
        let rows = group_by_day_in(&hits, today, Locale::EnUs);
        assert_eq!(
            rows,
            vec![
                LibraryRow::Day("Today".into()),
                LibraryRow::Meeting(0),
                LibraryRow::Meeting(1),
                LibraryRow::Day("Yesterday".into()),
                LibraryRow::Meeting(2),
                LibraryRow::Day("Previous 7 days".into()),
                LibraryRow::Meeting(3),
                LibraryRow::Day("Previous 30 days".into()),
                LibraryRow::Meeting(4),
                LibraryRow::Day("October".into()),
                LibraryRow::Meeting(5),
                LibraryRow::Day("November 2025".into()),
                LibraryRow::Meeting(6),
            ]
        );
        assert!(group_by_day_in(&[], today, Locale::EnUs).is_empty());
        for (locale, month, previous) in [
            (Locale::FrFr, "Octobre", "Novembre 2025"),
            (Locale::PtBr, "Outubro", "Novembro de 2025"),
        ] {
            let rows = group_by_day_in(&hits[5..], today, locale);
            assert_eq!(rows[0], LibraryRow::Day(month.into()));
            assert_eq!(rows[2], LibraryRow::Day(previous.into()));
        }
    }

    #[test]
    fn keyboard_navigation_skips_day_headers() {
        let rows = vec![
            LibraryRow::Day("Today".into()),
            LibraryRow::Meeting(0),
            LibraryRow::Day("Yesterday".into()),
            LibraryRow::Meeting(1),
        ];
        assert_eq!(next_meeting_row(&rows, None, true), Some(1));
        assert_eq!(next_meeting_row(&rows, Some(1), true), Some(3));
        assert_eq!(next_meeting_row(&rows, Some(3), true), None);
        assert_eq!(next_meeting_row(&rows, Some(3), false), Some(1));
        assert_eq!(next_meeting_row(&rows, Some(1), false), None);
        assert_eq!(next_meeting_row(&rows, None, false), Some(3));
        assert_eq!(next_meeting_row(&[], None, true), None);
    }

    #[test]
    fn blank_filters_are_no_filter() {
        let filters = LibraryFilters {
            text: "  ".into(),
            person: " Ana ".into(),
            tag: String::new(),
            app: Some(" ".into()),
            source: None,
            date: None,
            ..LibraryFilters::default()
        };
        let q = filters.query();
        assert_eq!(q.text, None);
        assert_eq!(q.person.as_deref(), Some("Ana"));
        assert_eq!(q.tag, None);
        assert_eq!(q.app, None);
        assert!(filters.is_filtering());
        assert!(!LibraryFilters::default().is_filtering());
        let by_source = LibraryFilters {
            source: Some(Source::Recording),
            ..LibraryFilters::default()
        };
        assert_eq!(by_source.query().source, Some(Source::Recording));
        assert!(by_source.is_filtering());
    }

    #[test]
    fn date_filters_bound_whole_local_days() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 23).unwrap();
        assert_eq!(DateFilter::Week.dates(today).0.day(), 17);
        assert_eq!(DateFilter::Month.dates(today).0.day(), 25);
        assert_eq!(DateFilter::Year.dates(today).0.ordinal(), 1);
        let range = DateFilter::Custom(today, today.succ_opt().unwrap());
        assert_eq!(range.display(Locale::EnUs), "Nov 23, 2026 – Nov 24, 2026");
        assert_eq!(
            range.display(Locale::PtBr),
            "23 de nov. de 2026 – 24 de nov. de 2026"
        );
        assert_eq!(range.display(Locale::FrFr), "23 nov. 2026 – 24 nov. 2026");
        let (since, until) = DateFilter::Custom(today, today).bounds(today);
        assert_eq!(since.unwrap().with_timezone(&Local).date_naive(), today);
        assert_eq!(
            until.unwrap().with_timezone(&Local).date_naive(),
            today.succ_opt().unwrap()
        );
    }

    #[gpui::test]
    fn library_filters_use_index_choices_and_remove_tokens(cx: &mut gpui::TestAppContext) {
        use broscribe_core::index::PersonSummary;
        use gpui::component::searchable_list::SearchableListItem as _;

        let (_dir, lib, state, window, view, ids) = setup_library_test(cx, &["Synthetic sync"]);
        let id = &ids[0];
        let person_id = broscribe_core::PersonId::random();
        let mut me = broscribe_core::schema::Person::new(broscribe_core::PersonId::random(), "");
        me.is_self = true;
        me.aliases.push("Orbit".into());
        let mut meeting = lib.load_meeting(id).unwrap();
        meeting.app = Some("teams".into());
        meeting.tags = vec!["synthetic".into()];
        meeting.processing.status = ProcessingStatus::Failed;
        meeting
            .participants
            .push(broscribe_core::schema::Participant {
                person_id: Some(person_id.clone()),
                name: Some("Évora Sample".into()),
                ..Default::default()
            });
        broscribe_core::ops::with_index(&lib, |tx, index| {
            let mut person = broscribe_core::schema::Person::new(person_id.clone(), "Évora Sample");
            person.aliases.push("Tavi".into());
            person.emails.push("tavi@example.invalid".into());
            tx.save_person(&me)?;
            index.upsert_person(tx, &me)?;
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        state.update(cx, |state, cx| state.refresh_all(cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| {
                let index = Index::open_readonly(lib.root()).unwrap();
                let people: Vec<PersonSummary> = index.list_people().unwrap();
                assert!(people.iter().any(|entry| entry.id == person_id));
                assert_eq!(index.meeting_tags().unwrap(), [("synthetic".into(), 1)]);
                assert_eq!(view.choices.app_name("teams"), "Microsoft Teams");
                assert_eq!(view.choices.app_name("quartz"), "Quartz");
                let person = view
                    .choices
                    .people
                    .iter()
                    .find(|p| p.value == person_id.as_str())
                    .unwrap();
                let own = view
                    .choices
                    .people
                    .iter()
                    .find(|p| p.value == me.id.as_str())
                    .unwrap();
                assert!(own.matches("orbit"));
                assert!(own.label.as_ref() == "Me", "unnamed profile needs a label");
                assert!(person.matches("evora tavi"));
                assert!(person.matches("example.invalid"));
                assert_eq!(person.value, person_id.as_str());
                assert_eq!(
                    view.choices.tag_options(i18n::locale(cx))[0].label.as_ref(),
                    "synthetic, 1 meeting"
                );
                view.filters.person = person_id.to_string();
                view.filters.tag = "synthetic".into();
                view.filters.date = Some(DateFilter::Today);
                view.filters.app = Some("teams".into());
                view.filters.source = Some(Source::Import);
                view.search_now(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(800.), px(800.)));
        visual.update(|window, cx| {
            let search = state.read(cx).search();
            assert_eq!(search.query().person.as_deref(), Some(person_id.as_str()));
            assert_eq!(search.query().app.as_deref(), Some("teams"));
            assert_eq!(search.query().tag.as_deref(), Some("synthetic"));
            assert_eq!(search.query().source, Some(Source::Import));
            assert!(search.query().since.is_some() && search.query().until.is_some());
            assert_eq!(search.results()[0].participant_count, 1);
            assert_eq!(
                search.results()[0].processing_status,
                ProcessingStatus::Failed
            );
            let participant_hit = Index::open_readonly(lib.root())
                .unwrap()
                .search_meetings(&SearchQuery {
                    text: Some("evora".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(
                participant_hit[0].matched_person.as_deref(),
                Some("Évora Sample")
            );
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-import-button");
            tree.find("library-filter-tokens");
            assert_eq!(tree.read(tree.find("library-summary")).1, "1 match");
            assert_eq!(
                tree.read(tree.find("library-filter-token-0")).1,
                "Remove filter Person: Évora Sample"
            );
            let (_, row) = tree.read(tree.find("library-meeting-1"));
            assert!(
                row.contains("with Évora Sample, 1 person, Imported file, Couldn't transcribe"),
                "{row}"
            );
        });
        let trigger = visual.debug_bounds("library-open-filters").unwrap();
        visual.simulate_click(trigger.center(), gpui::Modifiers::none());
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for (id, title) in [
                ("person", "Person"),
                ("tag", "Tag"),
                ("app", "App"),
                ("source", "Source"),
                ("date", "Date"),
            ] {
                assert_eq!(tree.read(tree.find(&format!("filter-{id}-label"))).1, title);
            }
        });
        visual.simulate_keystrokes("escape");
        let generation = state.read_with(&visual, |s, _| s.search().generation());
        for (locale, person, date, tag, myself) in [
            (
                Locale::PtBr,
                "Remover filtro Pessoa: Évora Sample",
                "Data: Hoje",
                "synthetic, 1 reunião",
                "Eu",
            ),
            (
                Locale::FrFr,
                "Supprimer le filtre Personne : Évora Sample",
                "Date : Aujourd’hui",
                "synthetic, 1 réunion",
                "Moi",
            ),
        ] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("library-filter-token-0")).1, person);
                assert!(
                    tree.read(tree.find("library-filter-token-4"))
                        .1
                        .ends_with(date)
                );
                assert_eq!(
                    view.read(cx).choices.tag_options(locale)[0].label.as_ref(),
                    tag
                );
                assert!(view.read(cx).choices.person_name(me.id.as_str()) == myself);
                assert_eq!(state.read(cx).search().generation(), generation);
            });
        }
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        visual.refresh().unwrap();
        let remove = visual.debug_bounds("library-filter-token-0").unwrap();
        visual.simulate_click(remove.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(state.read_with(&visual, |state, _| state.search().query().person.is_none()));
        visual.refresh().unwrap();
        let clear = visual.debug_bounds("clear-library-filters").unwrap();
        visual.simulate_click(clear.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(!view.read_with(&visual, |view, cx| view.filters(cx).is_filtering()));
    }

    #[gpui::test]
    fn scoped_search_matches_transcript_only_inside_current_filters(cx: &mut gpui::TestAppContext) {
        use broscribe_core::schema::Segment;
        use std::sync::{Arc, Mutex};

        let captured_query = Arc::new(Mutex::new(None::<Vec<u8>>));
        let reply_slot = Arc::new(Mutex::new(None::<serde_json::Value>));
        let query_for_cli = Arc::clone(&captured_query);
        let reply_for_cli = Arc::clone(&reply_slot);
        let (_dir, lib, state, window, _, ids) = setup_library_test_with_fake_cli(
            cx,
            &["Synthetic planning", "Synthetic review"],
            move |_| {
                move |req, _| {
                    if req.words().iter().any(|w| w == "search") {
                        *query_for_cli.lock().unwrap() =
                            Some(req.stdin.unwrap_or_default().to_vec());
                        return Ok(reply_for_cli
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| serde_json::json!({})));
                    }
                    Ok(serde_json::json!({}))
                }
            },
        );
        for (i, id) in ids.iter().enumerate() {
            let mut meeting = lib.load_meeting(id).unwrap();
            meeting
                .tags
                .push(if i == 0 { "inside" } else { "outside" }.into());
            meeting.processing.status = ProcessingStatus::Done;
            meeting.segments.push(Segment {
                original_text: None,
                id: 0,
                start: 0.,
                end: 1.,
                text: "orbit".into(),
                track: "mic".into(),
                speaker: None,
                words: vec![],
                speech_overlap: vec![],
            });
            broscribe_core::ops::with_index(&lib, |tx, index| {
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        }
        let index = Index::open_readonly(lib.root()).unwrap();
        let text_query = SearchQuery {
            text: Some("orbit".into()),
            ..Default::default()
        };
        assert!(index.search_meetings(&text_query).unwrap().is_empty());
        let hits = index.search(&text_query).unwrap();
        assert_eq!(hits.len(), 2);
        *reply_slot.lock().unwrap() = Some(serde_json::json!({"results": hits}));
        crate::test_support::open_meetings(&state, cx);
        window
            .update(cx, |view, window, cx| {
                view.embedded = true;
                view.show_tag_meetings("inside".into(), window, cx);
            })
            .unwrap();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes.iter().any(|node| {
                    node.role == "TextInput" && node.name == "Search within filters"
                })
            );
        });
        window
            .update(&mut visual, |view, window, cx| {
                view.focus_search(window, cx)
            })
            .unwrap();
        visual.simulate_input("orbit");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        let sent: serde_json::Value =
            serde_json::from_slice(captured_query.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(sent["query"], "orbit");
        assert_eq!(sent["tag"], "inside");
        state.read_with(&visual, |state, _| {
            let search = state.search();
            assert_eq!(state.route(), &crate::state::Route::Meetings);
            assert_eq!(search.results().len(), 1);
            assert_eq!(search.results()[0].meeting_id, ids[0]);
            assert!(search.transcript_match(&ids[0]).is_some());
        });
    }

    #[gpui::test]
    fn clicking_meeting_topic_opens_filtered_meetings_and_restores_on_back(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::schema::{Enrichment, Participant, Segment};
        use std::sync::{Arc, Mutex};

        let captured_query = Arc::new(Mutex::new(None::<Vec<u8>>));
        let reply_slot = Arc::new(Mutex::new(None::<serde_json::Value>));
        let query_for_cli = Arc::clone(&captured_query);
        let reply_for_cli = Arc::clone(&reply_slot);
        let (_dir, lib, state, _, _, ids) = setup_library_test_with_fake_cli(
            cx,
            &["Alpha sync", "Beta sync", "Gamma sync"],
            move |_| {
                move |req, _| {
                    if req.words().iter().any(|w| w == "search") {
                        *query_for_cli.lock().unwrap() =
                            Some(req.stdin.unwrap_or_default().to_vec());
                        return Ok(reply_for_cli
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| serde_json::json!({})));
                    }
                    Ok(serde_json::json!({}))
                }
            },
        );
        let ana =
            broscribe_core::schema::Person::new(broscribe_core::PersonId::random(), "Ana Example");
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.save_person(&ana)?;
            index.upsert_person(tx, &ana)
        })
        .unwrap();
        let now = broscribe_core::schema::now();
        let special_topic = "Q4 100% / C++ & 'café'";
        let topics = [
            vec![
                "   ".to_owned(),
                "Renewal pricing".to_owned(),
                special_topic.to_owned(),
            ],
            vec!["Enterprise renewal pricing Q4".to_owned()],
            vec!["Release notes".to_owned()],
        ];
        for (i, id) in ids.iter().enumerate() {
            let mut meeting = lib.load_meeting(id).unwrap();
            meeting.processing.status = ProcessingStatus::Done;
            meeting.started_at = if i == 1 {
                now - chrono::TimeDelta::days(10)
            } else {
                now
            };
            if i != 1 {
                meeting.participants.push(Participant {
                    name: Some("Ana Example".into()),
                    person_id: Some(ana.id.clone()),
                    ..Participant::default()
                });
            }
            meeting.enrichment = Some(
                serde_json::from_value::<Enrichment>(serde_json::json!({
                    "provider": "synthetic",
                    "created_at": now,
                    "summary": "Synthetic recap.",
                    "topics": topics[i],
                }))
                .unwrap(),
            );
            meeting.segments.push(Segment {
                original_text: None,
                id: 0,
                start: 0.,
                end: 1.,
                text: "orbit".into(),
                track: "mic".into(),
                speaker: None,
                words: vec![],
                speech_overlap: vec![],
            });
            broscribe_core::ops::with_index(&lib, |tx, index| {
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        }
        let index = Index::open_readonly(lib.root()).unwrap();
        let all_orbit = index
            .search(&SearchQuery {
                text: Some("orbit".into()),
                ..Default::default()
            })
            .unwrap();
        *reply_slot.lock().unwrap() = Some(serde_json::json!({"results": all_orbit}));

        state.update(cx, |s, cx| {
            s.navigate(crate::state::Route::meeting(ids[0].clone()), cx)
        });
        let (main, visual) = crate::ui::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(1200., 900.).map(px));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let meeting = main.read(cx).meeting_view().unwrap().clone();
            meeting.update(cx, |view, cx| view.open_about_topics_for_test(cx));
        });
        let point = visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("overview-topic-link-0")),
                (
                    "Link",
                    "Show meetings with topics containing Renewal pricing"
                )
            );
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == "overview-topic-link-0")
                })
                .expect("topic link bounds")
                .bounds()
                .center()
        });
        visual.simulate_click(point, gpui::Modifiers::none());
        visual.run_until_parked();

        // Topic-only match lists both Alpha (exact) and Beta (substring), and creates no user tag.
        assert!(lib.load_meeting(&ids[0]).unwrap().tags.is_empty());
        assert!(lib.load_meeting(&ids[1]).unwrap().tags.is_empty());
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &crate::state::Route::Meetings);
            let found: Vec<_> = state
                .search()
                .results()
                .iter()
                .map(|h| h.meeting_id.clone())
                .collect();
            assert_eq!(found, vec![ids[0].clone(), ids[1].clone()]);
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-filter-value-7")).1,
                "Topic contains: Renewal pricing"
            );
            assert_eq!(
                tree.read(tree.find("library-filter-token-7")).1,
                "Remove filter Topic contains: Renewal pricing"
            );
        });

        // Combining topic with person + date filters AND transcript search forwards topic on stdin.
        let list = main.read_with(visual, |main, _| main.library_view().clone());
        list.update_in(visual, |view, window, cx| {
            view.filters.person = ana.id.to_string();
            view.filters.date = Some(DateFilter::Today);
            view.focus_search(window, cx);
            view.search_now(cx);
        });
        visual.run_until_parked();
        state.read_with(visual, |state, _| {
            let found: Vec<_> = state
                .search()
                .results()
                .iter()
                .map(|h| h.meeting_id.clone())
                .collect();
            assert_eq!(found, vec![ids[0].clone()]);
        });
        visual.simulate_input("orbit");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        let sent: serde_json::Value =
            serde_json::from_slice(captured_query.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_eq!(sent["topic"], "Renewal pricing");
        assert_eq!(sent["query"], "orbit");

        // Back returns to the meeting; Forward restores the topic-filtered list.
        visual.dispatch_action(crate::menu::NavigateBack);
        visual.run_until_parked();
        assert_eq!(
            state.read_with(visual, |state, _| state.route().selected_meeting().cloned()),
            Some(ids[0].clone())
        );
        visual.dispatch_action(crate::menu::NavigateForward);
        visual.run_until_parked();
        assert_eq!(
            list.read_with(visual, |view, cx| view.filters(cx).topic),
            "Renewal pricing"
        );

        // Removing the topic token clears only the topic filter.
        list.update_in(visual, |view, window, cx| {
            view.filters.person.clear();
            view.filters.date = None;
            view.search_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            view.search_now(cx);
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
        let remove = visual.debug_bounds("library-filter-token-7").unwrap();
        visual.simulate_click(remove.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(list.read_with(visual, |view, cx| view.filters(cx).topic.is_empty()));
        assert_eq!(
            state.read_with(visual, |state, _| state.search().results().len()),
            3
        );

        // Special-character topic chip escapes SQL LIKE wildcards, punctuation, quotes, and accents.
        state.update(visual, |s, cx| {
            s.navigate(crate::state::Route::meeting(ids[0].clone()), cx)
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            let meeting = main.read(cx).meeting_view().unwrap().clone();
            meeting.update(cx, |view, cx| view.open_about_topics_for_test(cx));
        });
        let special_point = visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("overview-topic-link-2").is_empty(),
                "whitespace-only topic must be filtered out"
            );
            assert_eq!(
                tree.read(tree.find("overview-topic-link-1")),
                (
                    "Link",
                    "Show meetings with topics containing Q4 100% / C++ & 'café'"
                )
            );
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == "overview-topic-link-1")
                })
                .expect("special topic link bounds")
                .bounds()
                .center()
        });
        visual.simulate_click(special_point, gpui::Modifiers::none());
        visual.run_until_parked();
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &crate::state::Route::Meetings);
            let found: Vec<_> = state
                .search()
                .results()
                .iter()
                .map(|h| h.meeting_id.clone())
                .collect();
            assert_eq!(found, vec![ids[0].clone()]);
        });
    }

    fn largest_meetings_window<'a>(
        state: &Entity<AppState>,
        cx: &'a mut gpui::TestAppContext,
    ) -> (Entity<LibraryView>, &'a mut gpui::VisualTestContext) {
        use broscribe_core::config::{Config, ReadingSize};
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();
        let (config, ()) = Config::update(&data_dir, |config| {
            config.appearance.reading_size = ReadingSize::Largest;
            Ok(())
        })
        .unwrap();
        state.update(cx, |state, cx| state.set_config(config, cx));
        crate::test_support::open_meetings(state, cx);
        let (main, visual) = crate::ui::u56_tests::root_shell(state, cx);
        // Keep the unrelated recorder-offline banner out of these measurements.
        let library = visual.update(|_, cx| {
            main.update(cx, |main, cx| {
                main.mark_recorder_connected(cx);
                main.library_view().clone()
            })
        });
        visual.run_until_parked();
        assert_eq!(visual.update(|window, _| window.rem_size()), px(32.));
        (library, visual)
    }

    #[gpui::test]
    fn largest_meetings_shows_the_first_complete_row_below_the_filters(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &["Synthetic workshop"]);
        let (library, visual) = largest_meetings_window(&state, cx);
        visual.simulate_resize(size(1440., 900.).map(px));
        visual.run_until_parked();
        visual.refresh().unwrap();
        let filters = visual.debug_bounds("library-open-filters").unwrap();
        let sort = visual.debug_bounds("library-sort-control").unwrap();
        let search = visual.debug_bounds("library-search-control").unwrap();
        let bar = visual.debug_bounds("library-filter-bar").unwrap();
        let viewport = visual.debug_bounds("library-meetings-viewport").unwrap();
        let row = visual.debug_bounds("library-meeting-1").unwrap();
        assert!(filters.right() <= search.left());
        assert!(search.right() <= sort.left());
        assert!(search.top() < sort.bottom() && sort.top() < search.bottom());
        assert!(bar.bottom() <= viewport.top());
        assert!(viewport.top() <= row.top() && row.bottom() <= viewport.bottom());
        visual.simulate_resize(size(880., 720.).map(px));
        for source in [None, Some(Source::Import)] {
            if source.is_some() {
                visual.update(|_, cx| {
                    library.update(cx, |view, cx| {
                        view.filters.source = source;
                        view.search_now(cx);
                    })
                });
                visual.run_until_parked();
            }
            for locale in Locale::ALL {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    library.update(cx, |view, cx| view.focus_list(window, cx));
                });
                visual.run_until_parked();
                visual.refresh().unwrap();
                let toolbar = visual.debug_bounds("main-toolbar").unwrap();
                let filters = visual.debug_bounds("library-open-filters").unwrap();
                let search = visual.debug_bounds("library-search-control").unwrap();
                let sort = visual.debug_bounds("library-sort-control").unwrap();
                let viewport = visual.debug_bounds("library-meetings-viewport").unwrap();
                let row = visual.debug_bounds("library-meeting-1").unwrap();
                assert!(
                    toolbar.bottom() <= filters.top() && toolbar.bottom() <= search.top(),
                    "Filters and search must clear the toolbar ({locale:?}, {source:?})"
                );
                assert!(
                    filters.right() <= search.left(),
                    "Filters and search must fit side by side ({locale:?})"
                );
                assert!(search.bottom() <= sort.top());
                assert!(sort.bottom() <= viewport.top());
                assert!(viewport.top() <= row.top() && row.bottom() <= viewport.bottom());
            }
        }
    }

    #[gpui::test]
    fn meeting_rows_show_indexed_participants_and_boolean_filters_at_largest_size(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::schema::{Enrichment, Participant, Person, Speaker};
        use serde_json::json;

        let title = "Synthetic planning session for the next series of astronomy workshops";
        let (_dir, lib, state, window, _, ids) =
            setup_library_test(cx, &[title, "Synthetic agenda"]);
        let mut meeting = lib.load_meeting(&ids[0]).unwrap();
        let person = Person::new(broscribe_core::PersonId::random(), "Nori Example");
        meeting.participants.push(Participant {
            person_id: Some(person.id.clone()),
            ..Default::default()
        });
        meeting.processing.status = ProcessingStatus::Done;
        for (number, duration) in [(1, 4.0), (2, 1.0)] {
            let speaker = broscribe_core::SpeakerId::new(number).unwrap();
            let mut voice = Speaker::new(speaker, "system");
            voice.talk_s = duration;
            meeting.speakers.push(voice);
            meeting.segments.push(broscribe_core::schema::Segment {
                original_text: None,
                id: number,
                track: "system".into(),
                speaker: Some(speaker),
                start: f64::from(number) * 5.0,
                end: f64::from(number) * 5.0 + duration,
                text: "Synthetic voice.".into(),
                words: Vec::new(),
                speech_overlap: Vec::new(),
            });
        }
        let enrichment: Enrichment = serde_json::from_value(json!({
            "provider": "fixture",
            "created_at": meeting.started_at,
            "revision": "fixture",
            "summary": "Synthetic agenda recorded."
        }))
        .unwrap();
        meeting.enrichment = Some(enrichment);
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        state.update(cx, |state, cx| state.refresh_all(cx));
        cx.run_until_parked();

        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(1560.), px(1100.)));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("library-summary")).1, "2 meetings");
            assert_eq!(
                tree.read(tree.find("filter-needs-names")),
                ("CheckBox", "Needs names")
            );
            assert_eq!(
                tree.read(tree.find("filter-has-summary")),
                ("CheckBox", "Has a summary")
            );
        });
        for selector in [
            "filter-needs-names",
            "filter-no-summary",
            "filter-has-summary",
        ] {
            let check = visual.debug_bounds(selector).unwrap();
            visual.simulate_click(check.center(), gpui::Modifiers::none());
            visual.run_until_parked();
            visual.refresh().unwrap();
            if selector == "filter-no-summary" {
                visual.update(|_, cx| {
                    assert_eq!(state.read(cx).search().query().has_summary, Some(false))
                });
            }
        }
        // Make the content narrow enough that the status and avatars stack.
        visual.simulate_resize(size(1200., 1100.).map(px));
        visual.update(|window, _| {
            window.set_rem_size(window.rem_size() * 2.);
            window.refresh();
        });
        visual.refresh().unwrap();
        let trigger = visual.debug_bounds("library-open-filters").unwrap();
        visual.simulate_click(trigger.center(), gpui::Modifiers::none());
        visual.refresh().unwrap();
        // The same applied filters are exposed in the compact menu.
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let filters = tree.assert_button_label("library-open-filters", "Filters");
            assert_eq!(filters.name, "Filters, 2 active");
            assert_eq!(filters.description, "2 active filters");
            assert_eq!(tree.read(tree.find("filter-needs-names")).1, "Needs names");
            assert_eq!(
                tree.read(tree.find("filter-has-summary")).1,
                "Has a summary"
            );
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.refresh().unwrap();
        visual.update(|window, cx| {
            let search = state.read(cx).search();
            assert_eq!(search.results().len(), 1);
            assert_eq!(search.query().needs_names, Some(true));
            assert_eq!(search.query().has_summary, Some(true));
            assert_eq!(search.results()[0].row.unnamed_voice_count, Some(1));
            assert_eq!(search.results()[0].row.short_voice_count, Some(1));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (role, name) = tree.read(tree.find("library-meeting-1"));
            assert_eq!(role, "ListBoxOption");
            assert!(
                name.contains("1 speaker to check, Participants: Nori Example"),
                "{name}"
            );
            assert_eq!(
                tree.read(tree.find("library-row-more-1")),
                ("Button", format!("Actions for {title}").as_str())
            );
            assert_eq!(
                tree.read(tree.find("library-filter-token-5")).1,
                "Remove filter Needs names"
            );
            assert_eq!(
                tree.read(tree.find("library-filter-token-6")).1,
                "Remove filter Has a summary"
            );
        });
        let row = visual.debug_bounds("library-meeting-1").unwrap();
        let title_bounds = visual.debug_bounds("meeting-row-title").unwrap();
        let facts = visual.debug_bounds("meeting-row-facts").unwrap();
        let side = visual.debug_bounds("meeting-row-side").unwrap();
        assert!(title_bounds.bottom() <= facts.top());
        assert!(facts.bottom() <= side.top());
        assert!(side.bottom() <= row.bottom());
    }

    #[gpui::test]
    fn library_empty_refresh_keeps_its_content_and_toolbar(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, state, window, view, _) = setup_library_test(cx, &[]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| {
            state.update(cx, |state, cx| state.rerun_search(cx));
            assert_eq!(state.read(cx).search().loading(), Some(Load::Refresh));
            assert!(view.read(cx).empty_library(cx));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-empty-title");
            tree.find("library-import-button");
            assert!(tree.all("library-open-filters").is_empty());
            assert!(tree.all("library-summary").is_empty());
            assert!(!view.read(cx).show_loading);
        });
        visual.run_until_parked();
        assert!(view.read_with(&visual, |view, cx| view.empty_library(cx)));
        state.update(&mut visual, |state, cx| {
            let watcher = broscribe_platform::fakes::FakeLibraryWatcher::default();
            state.attach_watcher(&watcher, cx).unwrap();
            let generation = state.search().generation();
            state.window_activated(cx);
            assert_eq!(state.search().generation(), generation);
        });
    }

    #[gpui::test]
    fn first_load_shows_static_placeholders_only_after_three_hundred_ms(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, lib, state, window, view, _) = setup_library_test(cx, &[]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let job = state.update(&mut visual, |state, cx| state.hold_search_for_test(cx));
        visual.run_until_parked();
        let executor = visual.update(|_, cx| cx.background_executor().clone());
        executor.advance_clock(Duration::from_millis(299));
        visual.refresh().unwrap();
        assert!(
            visual
                .debug_bounds("library-loading-placeholders")
                .is_none()
        );
        executor.advance_clock(Duration::from_millis(1));
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(
            visual
                .debug_bounds("library-loading-placeholders")
                .is_some()
        );
        assert!(named_nodes(&mut visual, window, &view).contains(&(
            "library-summary".into(),
            Role::Status,
            "Loading meetings…".into(),
        )));
        let generation = job.generation();
        let outcome = state.read_with(&visual, |state, _| {
            job.run(lib.root(), state.cli(), state.config())
        });
        state.update(&mut visual, |state, cx| {
            state.apply_search(generation, outcome, cx)
        });
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(
            visual
                .debug_bounds("library-loading-placeholders")
                .is_none()
        );
    }

    #[gpui::test]
    fn library_typing_waits_for_the_debounce_before_replacing_rows(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, state, window, view, ids) =
            setup_library_test(cx, &["Zephyr review", "Synthetic orbit"]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let generation = state.read_with(&visual, |state, _| state.search().generation());
        visual.update(|window, cx| view.update(cx, |view, cx| view.focus_search(window, cx)));
        visual.refresh().unwrap();
        visual.simulate_input("zep");
        visual.run_until_parked();
        let executor = visual.update(|_, cx| cx.background_executor().clone());
        executor.advance_clock(Duration::from_millis(100));
        visual.simulate_input("hyr");
        visual.run_until_parked();
        executor.advance_clock(SEARCH_DEBOUNCE - Duration::from_millis(1));
        visual.run_until_parked();
        state.read_with(&visual, |state, _| {
            assert_eq!(state.search().generation(), generation);
            assert_eq!(state.search().results().len(), 2);
        });
        executor.advance_clock(Duration::from_millis(1));
        visual.run_until_parked();
        state.read_with(&visual, |state, _| {
            assert_eq!(state.search().generation(), generation + 1);
            assert_eq!(state.search().query().text.as_deref(), Some("zephyr"));
            assert_eq!(state.search().results()[0].meeting_id, ids[0]);
        });
    }

    #[gpui::test]
    fn library_keyboard_uses_one_list_stop_and_variable_sizes(cx: &mut gpui::TestAppContext) {
        let titles = vec!["Synthetic session"; 120];
        let (_dir, _lib, state, window, view, _) = setup_library_test(cx, &titles);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(600.), px(880.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.measure_rows(window, cx);
                let old = view.sizes[1].height;
                window.set_rem_size(window.rem_size() * 1.5);
                view.measure_rows(window, cx);
                assert_eq!(view.sizes[1].height, old * 1.5);
                assert!(view.sizes[0].height < view.sizes[1].height);
                view.focus_search(window, cx);
            });
        });
        visual.refresh().unwrap();
        visual.simulate_keystrokes("down");
        assert_eq!(view.read_with(&visual, |view, _| view.selected), Some(1));
        let selection = |window: &mut Window, cx: &mut App| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let active = tree["active_descendant_focus"].as_str().unwrap();
            (
                tree["nodes"][active]["aria"]["position_in_set"]
                    .as_u64()
                    .unwrap(),
                tree["nodes"][active]["aria"]["size_of_set"]
                    .as_u64()
                    .unwrap(),
            )
        };
        // Places count from 0, as AccessKit does (round 14, R14C-1): the
        // first meeting is 0, read as "1 of 100".
        assert_eq!(visual.update(selection), (0, 100));
        visual.simulate_keystrokes("down");
        assert_eq!(visual.update(selection), (1, 100));
        visual.simulate_keystrokes("up");
        assert_eq!(visual.update(selection), (0, 100));
        visual.simulate_keystrokes("pagedown");
        assert!(view.read_with(&visual, |view, _| view.selected.unwrap()) > 2);
        visual.simulate_keystrokes("pageup home down up");
        assert_eq!(view.read_with(&visual, |view, _| view.selected), Some(1));
        visual.update(|window, cx| {
            assert!(view.focus_handle(cx).is_focused(window));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list = tree.find("library-meetings");
            assert_eq!(tree.nodes[list].size_of_set, Some(100), "the list's size");
            assert!(
                tree.nodes
                    .iter()
                    .filter(|node| node.role == "ListBoxOption")
                    .count()
                    < 30
            );
        });
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| assert!(view.read(cx).search_has_focus(window, cx)));
        visual.simulate_keystrokes("enter end");
        visual.run_until_parked();
        visual.refresh().unwrap();
        visual.run_until_parked();
        assert_eq!(
            state.read_with(&visual, |state, _| state.search().results().len()),
            120
        );
    }

    #[test]
    fn snippet_markers_are_removed() {
        assert_eq!(plain_snippet("the **budget** review"), "the budget review");
    }

    #[test]
    fn rows_are_found_by_meeting_and_the_summary_names_paging() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 14).unwrap();
        let hits = [
            hit("m-00000a", local(2026, 11, 14, 9)),
            hit("m-00000b", local(2026, 11, 13, 8)),
        ];
        let rows = group_by_day_in(&hits, today, Locale::EnUs);
        let id = |s: &str| MeetingId::parse(s).unwrap();
        assert_eq!(meeting_row(&rows, &hits, &id("m-00000a")), Some(1));
        assert_eq!(meeting_row(&rows, &hits, &id("m-00000b")), Some(3));
        assert_eq!(meeting_row(&rows, &hits, &id("m-00000c")), None);

        assert_eq!(
            summary_in(0, Some(Load::Search), false, Locale::EnUs),
            "Searching…"
        );
        assert_eq!(summary_in(0, None, false, Locale::EnUs), "0 matches");
        assert_eq!(summary_in(1, None, false, Locale::EnUs), "1 match");
        assert_eq!(summary_in(100, None, true, Locale::EnUs), "100+ matches");
        assert_eq!(
            summary_in(100, Some(Load::More), true, Locale::EnUs),
            "100+ matches"
        );
        assert_eq!(
            summary_in(3, Some(Load::Search), false, Locale::EnUs),
            "Searching…"
        );
        assert_eq!(
            summary_in(3, Some(Load::Refresh), false, Locale::EnUs),
            "3 matches"
        );
    }

    /// The imports box is a plain group; each import is its own live line,
    /// an Alert once it failed (§4.2: every Status is live).
    #[gpui::test]
    fn import_lines_are_live_inside_a_plain_group(cx: &mut gpui::TestAppContext) {
        use broscribe_core::Library;
        use broscribe_core::config::Config;
        use broscribe_core::schema::Handling;

        use crate::ui::spoken_log;
        use crate::views::import_sheet::ImportRequest;

        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir.path()),
                    Config::default(),
                    Library::open(dir.path().join("lib")).unwrap(),
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let runs = cx.update(ImportRuns::global);
        state.update(cx, |s, cx| {
            let request = ImportRequest {
                kind: broscribe_core::schema::ImportKind::Meeting,
                path: "/synthetic/standup.m4a".into(),
                handling: Handling::Copy,
                language: None,
                title: None,
                date: None,
                participants: Vec::new(),
                manifest: false,
            };
            s.start_imports(vec![request], &runs, cx);
        });
        let window = cx.add_window(|window, cx| LibraryView::new(state.clone(), window, cx));
        // The CLI does not exist: the import fails.
        cx.run_until_parked();
        let id = runs.read_with(cx, |r, _| r.runs()[0].id);
        window
            .update(cx, |view, _, cx| {
                view.import_details = true;
                let imports = view.import_rows(cx).expect("the imports box");
                assert_eq!(gpui::Element::a11y_role(&imports), Some(Role::Group));
            })
            .unwrap();
        let named = cx
            .update_window(window.into(), |_, window, cx| {
                spoken_log::while_building(|| window.draw(cx).clear(cx)).1
            })
            .unwrap();
        let (line, role, text) = named
            .iter()
            .find(|(line, _, _)| line == &format!("library-import-{id}"))
            .unwrap();
        assert_eq!(
            (line.as_str(), *role),
            (format!("library-import-{id}").as_str(), Role::Alert)
        );
        assert_eq!(
            text,
            "Couldn't import standup.m4a. BroScribe's command-line tool couldn't start."
        );
    }

    /// WRT-04, WRT-08: a failed import is its own Failed line (an Alert) in
    /// the imports box, beside its Dismiss, never a row that only changes
    /// colour; a refused source inside the library and a folder's partial
    /// failure are said in words, never with a path or a code.
    #[gpui::test]
    fn import_failures_are_their_own_alerts_without_a_path_or_a_code(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::Library;
        use broscribe_core::config::Config;
        use broscribe_core::schema::Handling;
        use std::sync::{Arc, Mutex};

        use crate::ui::spoken_log;
        use crate::views::import_sheet::ImportRequest;

        const PRIVATE: &str = "/Users/synthetic-private/Library/BroScribe";
        const CODE: &str = "zz_synthetic_code_4q1";
        let dir = tempfile::tempdir().unwrap();
        // `import` answers with the configured JSON and exit code; anything
        // else answers nothing.
        let response = Arc::new(Mutex::new((serde_json::Value::Null, 0i32)));
        let response_for_cli = Arc::clone(&response);
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    crate::test_support::test_paths(dir.path()),
                    Config::default(),
                    Library::open(dir.path().join("lib")).unwrap(),
                    move |req, _| {
                        if req.joined().contains("import") {
                            let (answer_json, code) = response_for_cli.lock().unwrap().clone();
                            return crate::test_support::cli_result_raw(
                                code,
                                answer_json.to_string().as_bytes(),
                            );
                        }
                        crate::test_support::cli_result_raw(0, b"")
                    },
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let runs = cx.update(ImportRuns::global);
        let window = cx.add_window(|window, cx| LibraryView::new(state.clone(), window, cx));
        let refused = format!(
            "invalid input: {}",
            broscribe_pipeline::import::LIBRARY_SOURCE_REFUSED
        );
        let refused_with_paths = format!(
            "invalid input: {PRIVATE}/.queue/j-1/audio.wav is inside the library folder \
             {PRIVATE}, in a folder the library manages; move it out of there before importing it"
        );
        let partial = serde_json::json!({
            "imported": [{"meeting_id": "m-7f3a2c"}],
            "failed": [{
                "path": format!("{PRIVATE}/inbox/b.wav"),
                "code": CODE,
                "message": format!("invalid input: {PRIVATE}/inbox/b.wav is not a recording"),
            }],
        });
        for (answer_json, code, line, kind) in [
            (
                serde_json::json!({"error": {"code": "invalid_input", "message": refused}}),
                1,
                "Couldn't import audio.wav. It is inside the library folder, in a folder the \
                 library manages; move it out of the library folder before importing it.",
                Role::Alert,
            ),
            (
                serde_json::json!({"error": {"code": "invalid_input", "message": refused_with_paths}}),
                1,
                "Couldn't import audio.wav. audio.wav is inside the library folder BroScribe, in \
                 a folder the library manages; move it out of there before importing it.",
                Role::Alert,
            ),
            (
                partial,
                0,
                "From inbox: 1 imported, 1 couldn’t be read. b.wav is not a recording.",
                Role::Status,
            ),
        ] {
            *response.lock().unwrap() = (answer_json, code);
            let path = if code == 0 {
                format!("{PRIVATE}/inbox")
            } else {
                format!("{PRIVATE}/.queue/j-1/audio.wav")
            };
            state.update(cx, |s, cx| {
                let request = ImportRequest {
                    kind: broscribe_core::schema::ImportKind::Meeting,
                    path: path.into(),
                    handling: Handling::Copy,
                    language: None,
                    title: None,
                    date: None,
                    participants: Vec::new(),
                    manifest: false,
                };
                s.start_imports(vec![request], &runs, cx);
            });
            cx.run_until_parked();
            let id = runs.read_with(cx, |r, _| r.runs().last().unwrap().id);
            window
                .update(cx, |view, _, cx| {
                    view.import_details = true;
                    let imports = view.import_rows(cx).expect("the imports box");
                    assert_eq!(gpui::Element::a11y_role(&imports), Some(Role::Group));
                })
                .unwrap();
            let named = cx
                .update_window(window.into(), |_, window, cx| {
                    spoken_log::while_building(|| window.draw(cx).clear(cx)).1
                })
                .unwrap();
            let own = format!("library-import-{id}");
            let (_, role, text) = named
                .iter()
                .find(|(node, ..)| *node == own)
                .expect("the import's own line");
            assert_eq!((*role, text.as_str()), (kind, line));
            for (_, _, text) in &named {
                for raw in ["/Users", "synthetic-private", CODE, "invalid input"] {
                    assert!(!text.contains(raw), "{raw} rendered: {text}");
                }
            }
        }
    }

    #[gpui::test]
    fn a_refresh_keeps_the_selection_and_unrelated_progress_repaints_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::Cell;
        use std::rc::Rc;

        use broscribe_core::Library;
        use broscribe_core::config::Config;
        use broscribe_core::schema::Meeting;

        let index_meeting = |lib: &Library, title: &str, minutes_ago: i64| {
            let started = broscribe_core::schema::now() - chrono::TimeDelta::minutes(minutes_ago);
            let mut meeting = Meeting::new(MeetingId::random(), Source::Import, started);
            meeting.title = Some(title.into());
            broscribe_core::ops::with_index(lib, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)?;
                Ok(())
            })
            .unwrap();
            meeting.id
        };
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        index_meeting(&lib, "Synthetic one", 30);
        let picked = index_meeting(&lib, "Synthetic two", 20);
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir.path()),
                    Config::default(),
                    Library::open(dir.path().join("lib")).unwrap(),
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| LibraryView::new(state.clone(), window, cx));
        let view = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        cx.run_until_parked();
        let row = view.read_with(cx, |view, cx| {
            meeting_row(view.rows(), view.state.read(cx).search().results(), &picked).unwrap()
        });
        view.update(cx, |view, cx| view.select(Some(row), cx));
        // The user is typing a search that has not settled yet.
        window
            .update(cx, |view, window, cx| {
                view.search_input
                    .update(cx, |input, cx| input.set_value("draft", window, cx));
            })
            .unwrap();
        let repaints = Rc::new(Cell::new(0));
        let _watch = cx.update(|cx| {
            let repaints = repaints.clone();
            cx.observe(&view, move |_, _| repaints.set(repaints.get() + 1))
        });

        // Progress that changes nothing the library shows.
        state.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(repaints.get(), 0);

        // A newer meeting arrives and the list is read again: the selected
        // meeting stays selected on its new row; the typed filter stays.
        index_meeting(&lib, "Synthetic newest", 0);
        state.update(cx, |s, cx| s.rerun_search(cx));
        cx.run_until_parked();
        assert!(repaints.get() > 0);
        view.read_with(cx, |view, cx| {
            let hits = view.state.read(cx).search().results();
            assert_eq!(hits.len(), 3);
            assert_eq!(view.selected_meeting(), Some(&picked));
            assert_eq!(view.selected, meeting_row(view.rows(), hits, &picked));
            assert_ne!(view.selected, Some(row), "the row moved");
            assert_eq!(view.search_input.read(cx).value().to_string(), "draft");
        });
    }

    #[test]
    fn import_picker_options_split_files_and_folders_by_platform_capability() {
        let mixed = import_main_options(true);
        assert!(mixed.files && mixed.directories && mixed.multiple);
        assert_eq!(mixed.prompt.as_deref(), Some("Import"));

        let split = import_main_options(false);
        assert!(split.files && !split.directories && split.multiple);
        assert_eq!(split.prompt.as_deref(), Some("Import"));

        let files = import_recordings_options();
        assert!(files.files && !files.directories && files.multiple);
        assert_eq!(files.prompt.as_deref(), Some("Import"));

        let folders = import_folder_options();
        assert!(!folders.files && folders.directories && folders.multiple);
        assert_eq!(folders.prompt.as_deref(), Some("Import"));
    }

    #[test]
    fn only_generated_speaker_labels_follow_the_locale() {
        let id = Some(broscribe_core::SpeakerId::new(2).unwrap());
        assert_eq!(
            search_speaker_in(Locale::PtBr, id, "Speaker 2", Some("Voice 2")),
            "Voz 2"
        );
        assert_eq!(
            search_speaker_in(Locale::FrFr, id, "Unknown (mic)", Some("Voice 2 (mic)")),
            "Voix 2 (micro)"
        );
        for name in ["Speaker 2", "Voice 2", "Unknown (mic)", ""] {
            assert_eq!(search_speaker_in(Locale::FrFr, id, name, None), name);
        }
        assert_eq!(
            search_speaker_in(Locale::FrFr, id, "Voice\n2", Some("Voice 2")),
            "Voice 2"
        );
    }

    #[test]
    fn transcript_error_lines_capitalise_the_cause_and_never_show_a_code() {
        assert_eq!(
            transcript_error_message(Locale::EnUs, "index is busy.", false),
            "Couldn't search transcripts. Index is busy. Showing matches in titles, people and tags."
        );
        assert_eq!(
            transcript_error_message(Locale::EnUs, "  ", false),
            "Couldn't search transcripts. The search tool didn't answer. Showing matches in titles, people and tags."
        );
        assert_eq!(
            transcript_error_message(Locale::EnUs, "index is busy", true),
            "Couldn't load more transcript matches. Index is busy."
        );
        assert_eq!(
            transcript_error_message(Locale::EnUs, "", true),
            "Couldn't load more transcript matches. The search tool didn't answer."
        );
    }

    /// In a short Meetings window, the page scrolls to the imports box and
    /// the run list scrolls within it. At both sizes, Tab and Shift+Tab also
    /// reveal each filter token's Remove control.
    #[gpui::test]
    fn r13_meetings_tokens_and_imports_tab_reveal_their_controls(cx: &mut gpui::TestAppContext) {
        use crate::views::import_sheet::ImportRequest;
        use broscribe_core::schema::Handling;

        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &["Synthetic workshop"]);
        let runs = cx.update(ImportRuns::global);
        state.update(cx, |state, cx| {
            let requests = (0..5)
                .map(|i| ImportRequest {
                    kind: broscribe_core::schema::ImportKind::Meeting,
                    path: format!("/synthetic/standup-{i}.m4a").into(),
                    handling: Handling::Copy,
                    language: None,
                    title: None,
                    date: None,
                    participants: Vec::new(),
                    manifest: false,
                })
                .collect();
            state.start_imports(requests, &runs, cx);
        });
        let (view, visual) = crate::ui::kit::root_window(cx, 900., 560., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        view.update(visual, |view, cx| {
            view.filters.tag = "synthetic-tag-with-a-long-name".into();
            view.filters.person = "synthetic-person".into();
            view.filters.source = Some(Source::Import);
            view.filters.needs_names = Some(true);
            view.filters.has_summary = Some(false);
            view.import_details = true;
            cx.notify();
        });
        // Cramped, the page itself scrolls and still reveals every control.
        for size in [
            broscribe_core::config::ReadingSize::Standard,
            broscribe_core::config::ReadingSize::Largest,
        ] {
            crate::ui::kit::use_text_size(visual, size);
            crate::ui::kit::assert_tab_regions(
                visual,
                &format!("Meetings page at {size:?}"),
                &[
                    "library-filter-tokens",
                    "library-import-run-list",
                    "library",
                ],
                &[
                    "Remove filter Tag",
                    "Remove filter Source",
                    "Remove filter No summary",
                    "Dismiss",
                    "Import meeting…",
                    "Meetings",
                ],
            );
        }
    }

    /// Round 13: the filter popover's fields scroll in two thirds of the
    /// window; Tab reveals each field at both sizes in a short window.
    #[gpui::test]
    fn r13_meetings_filter_popover_tab_reveals_every_field(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &["Synthetic workshop"]);
        let (view, visual) = crate::ui::kit::root_window(cx, 900., 480., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        view.update(visual, |view, cx| {
            view.filters_open = true;
            cx.notify();
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Filter popover",
            "library-filter-fields",
            &[],
        );
    }

    /// The empty library's page scrolls; its actions stay reachable, and
    /// the meeting rows (arrow keys, not Tab) never take Tab focus.
    #[gpui::test]
    fn r13_meetings_empty_page_and_rows_keep_tab_focus_visible(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &[]);
        let (_, visual) = crate::ui::kit::root_window(cx, 640., 360., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Empty Meetings",
            "library-empty-scroll",
            &[],
        );
        let titles = (0..30)
            .map(|i| format!("Synthetic meeting {i}"))
            .collect::<Vec<_>>();
        let titles = titles.iter().map(String::as_str).collect::<Vec<_>>();
        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &titles);
        let (_, visual) = crate::ui::kit::root_window(cx, 900., 560., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        for size in [
            broscribe_core::config::ReadingSize::Standard,
            broscribe_core::config::ReadingSize::Largest,
        ] {
            crate::ui::kit::use_text_size(visual, size);
            // The rows move with the arrow keys from the list box.
            crate::ui::kit::assert_owned_region(
                visual,
                &format!("Meeting rows at {size:?}"),
                "library-meetings-list",
                "Meetings",
                &["end"],
                &["home"],
            );
        }
    }

    /// Wheel the Meetings list far down, the pointer over it; return its
    /// scroll handle and where the pointer is.
    fn wheel_far_down(
        view: &Entity<LibraryView>,
        visual: &mut gpui::VisualTestContext,
    ) -> (gpui::ScrollHandle, gpui::Point<gpui::Pixels>) {
        let scroll = view.read_with(visual, |view, _| view.scroll.base_handle().clone());
        let position = scroll.bounds().center();
        visual.simulate_mouse_move(position, None, gpui::Modifiers::none());
        for _ in 0..6 {
            visual.simulate_event(gpui::ScrollEvent {
                position,
                delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-480.))),
                ..Default::default()
            });
            crate::ui::kit::dialog_gate::draw(visual);
        }
        assert!(scroll.offset().y < px(-300.), "the wheel moved the list");
        (scroll, position)
    }

    /// Round 14, council (R14B-1): the person selects the first meeting,
    /// Tabs away, wheels the list far down and Tabs back. The list box took
    /// focus with its selection 2,880 px out of view, unannounced, while
    /// Enter, Rename and Delete act on it. Focus now brings the selected
    /// meeting into view, where it is the active descendant.
    #[gpui::test]
    fn r14_meetings_list_shows_its_selection_when_tab_returns(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit;
        let names = (0..70)
            .map(|i| format!("Synthetic meeting {i}"))
            .collect::<Vec<_>>();
        let names = names.iter().map(String::as_str).collect::<Vec<_>>();
        let (_dir, _, state, _, _, _) = setup_library_test(cx, &names);
        let (view, visual) = kit::root_window(cx, 900., 650., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Standard);
        view.update_in(visual, |view, window, cx| view.focus_list(window, cx));
        visual.simulate_keystrokes("home tab");
        kit::dialog_gate::draw(visual);
        let selected = view.read_with(visual, |view, _| view.selected);
        assert!(selected.is_some());
        assert!(visual.update(|window, cx| !view.read(cx).focus.is_focused(window)));
        wheel_far_down(&view, visual);
        assert!(kit::tab_to(visual, "Meetings"));
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| {
            assert!(view.read(cx).focus.is_focused(window));
            assert_eq!(view.read(cx).selected, selected, "the selection stays");
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            assert!(
                tree["active_descendant_focus"].is_string(),
                "the selected meeting is in view and announced"
            );
        });
    }

    /// Round 15, council (R15C-1): Clear in the custom range's calendar
    /// put the button back to "Choose dates" but the search kept the old
    /// range, so meetings outside it stayed hidden. Clear removes the date
    /// filter: a meeting the range excluded comes back.
    #[gpui::test]
    fn r15_clearing_the_custom_range_brings_back_what_it_hid(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit;
        let (_dir, lib, state, _, _, _) = setup_library_test(cx, &["Synthetic today"]);
        let mut old = broscribe_core::schema::Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now() - chrono::TimeDelta::days(400),
        );
        old.title = Some("Synthetic last year".into());
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&old)?;
            tx.save_meeting(&old)?;
            index.upsert_meeting(tx, &old)
        })
        .unwrap();
        state.update(cx, |state, cx| state.refresh_all(cx));
        cx.run_until_parked();
        let (view, visual) = kit::root_window(cx, 1200., 800., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        // A key pressed and released: buttons act on the release.
        fn press(visual: &mut gpui::VisualTestContext, key: &'static str) {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            visual.simulate_event(gpui::KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            visual.simulate_event(gpui::KeyUpEvent { keystroke });
            visual.run_until_parked();
        }
        let shows_old = |visual: &mut gpui::VisualTestContext| {
            visual.run_until_parked();
            state.read_with(visual, |state, _| {
                state
                    .search()
                    .results()
                    .iter()
                    .any(|hit| hit.meeting_id == old.id)
            })
        };
        assert!(shows_old(visual), "no filter: every meeting");
        let picker = view.update_in(visual, |view, window, cx| {
            view.custom_date_open = true;
            view.date_picker
                .update(cx, |picker, cx| picker.open(window, cx));
            cx.notify();
            view.date_picker.clone()
        });
        visual.run_until_parked();
        assert!(kit::tab_to(visual, "Today"), "the range's presets");
        press(visual, "enter");
        assert!(!shows_old(visual), "the range hides last year's meeting");
        visual.update(|window, cx| picker.update(cx, |picker, cx| picker.open(window, cx)));
        visual.run_until_parked();
        assert!(kit::tab_to(visual, "Clear"));
        press(visual, "enter");
        assert!(shows_old(visual), "Clear brings it back");
        view.read_with(visual, |view, _| assert_eq!(view.filters.date, None));
    }

    #[gpui::test]
    fn filter_date_preset_and_clear_reset_custom_date_picker(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit;

        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &["Synthetic sync"]);
        let (view, visual) = kit::root_window(cx, 1280., 800., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        let choose_date_option = |visual: &mut gpui::VisualTestContext, option: &str| {
            let trigger = visual.update(|window, cx| {
                let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|n| {
                        n.path()
                            .iter()
                            .any(|part| part.to_string() == "filter-date")
                            && n.role() == Some(Role::ComboBox)
                    })
                    .expect("filter-date combobox")
                    .bounds()
            });
            visual.simulate_click(trigger.center(), gpui::Modifiers::none());
            visual.run_until_parked();
            let item = visual.update(|window, cx| {
                let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|n| n.role() == Some(Role::ListItem) && n.label() == Some(option))
                    .unwrap_or_else(|| panic!("date option {option:?}"))
                    .bounds()
            });
            visual.simulate_click(item.center(), gpui::Modifiers::none());
            visual.run_until_parked();
        };

        let start = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        let apply_custom = |visual: &mut gpui::VisualTestContext| {
            view.update_in(visual, |view, window, cx| {
                view.custom_date_open = true;
                view.filters.date = Some(DateFilter::Custom(start, end));
                view.date_picker.update(cx, |picker, cx| {
                    picker.set_date(kit::DateSelection::Range(Some((start, end))), window, cx);
                });
                view.search_now(cx);
            });
            visual.run_until_parked();
        };

        // 1. Custom -> preset ("Today") clears the stored custom range.
        apply_custom(visual);
        choose_date_option(visual, "Today");
        view.read_with(visual, |view, cx| {
            assert_eq!(view.filters.date, Some(DateFilter::Today));
            assert!(!view.custom_date_open);
            assert_eq!(
                view.date_picker.read(cx).date(cx),
                kit::DateSelection::Range(None),
                "switching from Custom to a preset must reset date_picker"
            );
        });
        // Reopening Custom shows an empty range instead of the stale custom dates.
        choose_date_option(visual, "Custom range…");
        view.read_with(visual, |view, cx| {
            assert!(view.custom_date_open);
            assert_eq!(view.filters.date, Some(DateFilter::Today));
            assert_eq!(
                view.date_picker.read(cx).date(cx),
                kit::DateSelection::Range(None),
                "reopening Custom after a preset must not display stale custom dates"
            );
        });

        // 2. Custom -> clearing the filter-date picker (Any time) clears both
        // filters.date and date_picker.
        apply_custom(visual);
        let clear_bounds = visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|n| {
                    n.path()
                        .iter()
                        .any(|part| part.to_string() == "filter-date")
                        && n.role() == Some(Role::Button)
                })
                .expect("filter-date clear button")
                .bounds()
        });
        visual.simulate_click(clear_bounds.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        view.read_with(visual, |view, cx| {
            assert_eq!(view.filters.date, None);
            assert!(!view.custom_date_open);
            assert_eq!(
                view.date_picker.read(cx).date(cx),
                kit::DateSelection::Range(None),
                "clearing to Any time must reset date_picker"
            );
        });
        choose_date_option(visual, "Custom range…");
        view.read_with(visual, |view, cx| {
            assert!(view.custom_date_open);
            assert_eq!(view.filters.date, None);
            assert_eq!(
                view.date_picker.read(cx).date(cx),
                kit::DateSelection::Range(None)
            );
        });
    }

    /// Round 15, council (Fable #1): the R14B-1 reveal ran whenever the
    /// list box took focus, and a press on a row gives it focus too. With
    /// focus outside and the selected meeting wheeled out of view, the
    /// press scrolled the list back to the selection before the release,
    /// and the click opened nothing (a real click spans several frames).
    /// The reveal is for focus that arrives by keyboard: a press, released
    /// in the same frame or frames later, opens the meeting under the
    /// pointer and the list stays where the wheel left it.
    #[gpui::test]
    fn r15_a_click_after_the_wheel_opens_the_meeting_it_lands_on(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit;
        for frames in [0usize, 2] {
            let names = (0..70)
                .map(|i| format!("Synthetic meeting {i}"))
                .collect::<Vec<_>>();
            let names = names.iter().map(String::as_str).collect::<Vec<_>>();
            let (_dir, _, state, _, _, _) = setup_library_test(cx, &names);
            let (view, visual) = kit::root_window(cx, 900., 650., |window, cx| {
                cx.new(|cx| LibraryView::new(state.clone(), window, cx))
            });
            kit::use_text_size(visual, broscribe_core::config::ReadingSize::Standard);
            let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let _subscription = visual.update(|_, cx| {
                let events = events.clone();
                cx.subscribe(&view, move |_, event: &LibraryEvent, _| {
                    events.borrow_mut().push(event.clone())
                })
            });
            // The first meeting selected, then focus elsewhere.
            view.update_in(visual, |view, window, cx| view.focus_list(window, cx));
            visual.simulate_keystrokes("home tab");
            kit::dialog_gate::draw(visual);
            assert!(visual.update(|window, cx| !view.read(cx).focus.is_focused(window)));
            let (scroll, position) = wheel_far_down(&view, visual);
            let before = scroll.offset().y;
            visual.simulate_mouse_down(position, gpui::MouseButton::Left, gpui::Modifiers::none());
            for _ in 0..frames {
                kit::dialog_gate::draw(visual);
            }
            visual.simulate_mouse_up(position, gpui::MouseButton::Left, gpui::Modifiers::none());
            kit::dialog_gate::draw(visual);
            let opened = events
                .borrow()
                .iter()
                .filter(|event| matches!(event, LibraryEvent::SelectMeeting { .. }))
                .count();
            assert_eq!(
                opened, 1,
                "{frames} frames: the click opens the meeting under it"
            );
            assert_eq!(
                scroll.offset().y,
                before,
                "{frames} frames: the list stays where the wheel left it"
            );
            assert_ne!(
                view.read_with(visual, |view, _| view.selected),
                Some(0),
                "{frames} frames: the pressed meeting is the selection"
            );
        }
    }

    fn setup_library_test(
        cx: &mut gpui::TestAppContext,
        titles: &[&str],
    ) -> (
        tempfile::TempDir,
        broscribe_core::Library,
        Entity<AppState>,
        gpui::WindowHandle<LibraryView>,
        Entity<LibraryView>,
        Vec<MeetingId>,
    ) {
        setup_library_test_with_init(cx, titles, |dir, paths, config, lib, _| {
            crate::test_support::app_init(paths, config, lib, dir.join("no-such-cli"))
        })
    }

    /// A library of `titles` (newest first) in a window, backed by an in-process
    /// fake CLI built from the seeded meeting IDs.
    fn setup_library_test_with_fake_cli<H>(
        cx: &mut gpui::TestAppContext,
        titles: &[&str],
        make_handler: impl FnOnce(&[MeetingId]) -> H,
    ) -> (
        tempfile::TempDir,
        broscribe_core::Library,
        Entity<AppState>,
        gpui::WindowHandle<LibraryView>,
        Entity<LibraryView>,
        Vec<MeetingId>,
    )
    where
        H: crate::test_support::FakeCliFn,
    {
        setup_library_test_with_init(cx, titles, |_, paths, config, lib, ids| {
            crate::test_support::app_init_fake(paths, config, lib, make_handler(ids))
        })
    }

    fn setup_library_test_with_init(
        cx: &mut gpui::TestAppContext,
        titles: &[&str],
        make_init: impl FnOnce(
            &std::path::Path,
            broscribe_platform::ResolvedPaths,
            broscribe_core::config::Config,
            broscribe_core::Library,
            &[MeetingId],
        ) -> crate::state::AppStateInit,
    ) -> (
        tempfile::TempDir,
        broscribe_core::Library,
        Entity<AppState>,
        gpui::WindowHandle<LibraryView>,
        Entity<LibraryView>,
        Vec<MeetingId>,
    ) {
        use broscribe_core::Library;
        use broscribe_core::config::Config;
        use broscribe_core::schema::Meeting;

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let mut ids = Vec::new();
        for (i, title) in titles.iter().enumerate() {
            let started =
                broscribe_core::schema::now() - chrono::TimeDelta::minutes((i as i64) + 1);
            let mut meeting = Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, started);
            meeting.title = Some((*title).into());
            broscribe_core::ops::with_index(&lib, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)?;
                Ok(())
            })
            .unwrap();
            ids.push(meeting.id);
        }
        let init = make_init(
            dir.path(),
            crate::test_support::test_paths(dir.path()),
            Config::default(),
            Library::open(dir.path().join("lib")).unwrap(),
            &ids,
        );
        let state = cx.new(|cx| AppState::new(init, cx));
        state.update(cx, |state, cx| state.navigate(Route::Meetings, cx));
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|window, cx| LibraryView::new(state.clone(), window, cx));
        let view = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        cx.run_until_parked();
        (dir, lib, state, window, view, ids)
    }

    /// A window left open past midnight, or taken to another time zone, still
    /// has the bounds and headings of the day before.
    #[gpui::test]
    fn headings_and_date_filters_follow_the_local_day(cx: &mut gpui::TestAppContext) {
        let (_dir, lib, state, window, _, ids) = setup_library_test(cx, &["Synthetic call"]);
        let (today, offset) = local_day();
        let mut meeting = lib.load_meeting(&ids[0]).unwrap();
        meeting.started_at = start_of_day(today).unwrap();
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let yesterday = today.pred_opt().unwrap();
        for date in [
            None,
            Some(DateFilter::Today),
            Some(DateFilter::Week),
            Some(DateFilter::Year),
            Some(DateFilter::Custom(yesterday, today)),
        ] {
            let bounds = |today| date.map_or((None, None), |date| date.bounds(today));
            let current = bounds(today);
            let later =
                |at: Option<DateTime<FixedOffset>>| at.map(|at| at + chrono::TimeDelta::hours(1));
            for (day, (since, until)) in [
                ((yesterday, offset), bounds(yesterday)),
                ((today, None), (later(current.0), later(current.1))),
            ] {
                window
                    .update(cx, |view, _, cx| {
                        view.filters.date = date;
                        view.selected_id = Some(ids[0].clone());
                        let query = SearchQuery {
                            since,
                            until,
                            ..SearchQuery::default()
                        };
                        state.update(cx, |state, cx| state.search_meetings(query, cx));
                    })
                    .unwrap();
                cx.run_until_parked();
                let searches = state.read_with(cx, |state, _| state.search().generation());
                window
                    .update(cx, |view, _, cx| {
                        view.shown.as_mut().unwrap().day = day;
                        view.rows = vec![LibraryRow::Day("The day before".into())];
                        view.follow_day(cx);
                    })
                    .unwrap();
                cx.run_until_parked();
                window
                    .update(cx, |view, _, cx| {
                        let search = state.read(cx).search();
                        let query = search.query();
                        let case = format!("{date:?} from {day:?}");
                        assert_eq!((query.since, query.until), current, "{case}");
                        // Chosen dates only need another read in another zone.
                        let read = search.generation() != searches;
                        assert_eq!(read, (since, until) != current, "{case}");
                        assert_eq!(
                            view.rows,
                            [LibraryRow::Day("Today".into()), LibraryRow::Meeting(0)],
                            "{case}"
                        );
                        assert_eq!(view.selected, Some(1), "{case}");
                    })
                    .unwrap();
            }
        }
    }

    fn take_prompt_options(
        vcx: &mut gpui::VisualTestContext,
        response: Option<Vec<std::path::PathBuf>>,
    ) -> (bool, bool, bool, Option<String>) {
        use std::cell::RefCell;
        use std::rc::Rc;

        assert!(vcx.did_prompt_for_paths(), "expected a path prompt");
        let captured = Rc::new(RefCell::new(None));
        let out = captured.clone();
        vcx.simulate_path_prompt_response(move |opts| {
            *out.borrow_mut() = Some((
                opts.files,
                opts.directories,
                opts.multiple,
                opts.prompt.as_ref().map(ToString::to_string),
            ));
            response
        });
        vcx.run_until_parked();
        captured.borrow_mut().take().unwrap()
    }

    fn assert_import_picker_actions(
        vcx: &mut gpui::VisualTestContext,
        window: gpui::WindowHandle<LibraryView>,
        view: &Entity<LibraryView>,
    ) {
        // ImportRecordings action uses files-only options.
        vcx.update_window(window.into(), |_, window, cx| {
            let focus = view.read(cx).view_focus.clone();
            focus.focus(window, cx);
            window.dispatch_action(Box::new(ImportRecordings), cx);
        })
        .unwrap();
        assert_eq!(
            take_prompt_options(vcx, None),
            (true, false, true, Some("Import".into()))
        );

        // ImportFolder action uses folders-only options.
        vcx.update_window(window.into(), |_, window, cx| {
            let focus = view.read(cx).view_focus.clone();
            focus.focus(window, cx);
            window.dispatch_action(Box::new(ImportFolder), cx);
        })
        .unwrap();
        assert_eq!(
            take_prompt_options(vcx, None),
            (false, true, true, Some("Import".into()))
        );

        // Dropdown menu items dispatch ImportRecordings and ImportFolder.
        let split = vcx.debug_bounds("library-import").unwrap();
        let caret = gpui::point(split.right() - px(6.), split.center().y);
        vcx.simulate_click(caret, gpui::Modifiers::none());
        vcx.refresh().unwrap();
        // The menu opens on its first command, as the design's menus do.
        vcx.simulate_keystrokes("enter");
        assert_eq!(
            take_prompt_options(vcx, None),
            (true, false, true, Some("Import".into()))
        );

        vcx.simulate_click(caret, gpui::Modifiers::none());
        vcx.refresh().unwrap();
        vcx.simulate_keystrokes("down enter");
        assert_eq!(
            take_prompt_options(vcx, None),
            (false, true, true, Some("Import".into()))
        );
    }

    #[gpui::test]
    fn import_picker_options_with_mixed_platform_support(cx: &mut gpui::TestAppContext) {
        cx.set_can_select_mixed_files_and_dirs(true);
        let (_dir, _lib, state, window, view, _ids) = setup_library_test(cx, &[]);
        crate::test_support::open_meetings(&state, cx);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();

        let main_btn = vcx.debug_bounds("library-import-button").unwrap();
        vcx.simulate_click(main_btn.center(), gpui::Modifiers::none());
        assert_eq!(
            state.read_with(&vcx, |s, _| s.route().clone()),
            Route::Import
        );
        state.update(&mut vcx, |s, cx| s.navigate(Route::Meetings, cx));
        vcx.run_until_parked();

        // Empty-state "Choose files…" button uses files-only options.
        let choose_btn = vcx.debug_bounds("library-choose").unwrap();
        vcx.simulate_click(choose_btn.center(), gpui::Modifiers::none());
        assert_eq!(
            take_prompt_options(&mut vcx, None),
            (true, false, true, Some("Import".into()))
        );

        assert_import_picker_actions(&mut vcx, window, &view);
    }

    #[gpui::test]
    fn import_picker_options_without_mixed_platform_support(cx: &mut gpui::TestAppContext) {
        cx.set_can_select_mixed_files_and_dirs(false);
        let (_dir, _lib, _state, window, view, _ids) = setup_library_test(cx, &[]);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();

        assert_import_picker_actions(&mut vcx, window, &view);
    }

    #[gpui::test]
    fn failed_transcript_search_shows_metadata_hits_attention_line_and_retry(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, _lib, state, window, view, ids) =
            setup_library_test(cx, &["Alpha sync", "Budget review"]);
        let alpha = ids[0].clone();
        let budget = ids[1].clone();
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();

        // Query A (unfiltered) lists both Alpha sync and Budget review.
        view.read_with(&vcx, |view, cx| {
            let hits = view.state.read(cx).search().results();
            assert_eq!(hits.len(), 2);
            assert!(meeting_row(view.rows(), hits, &alpha).is_some());
            assert!(meeting_row(view.rows(), hits, &budget).is_some());
        });

        // Query B ("budget"): CLI binary is missing so transcript search fails,
        // while metadata search finds Budget review.
        vcx.update_window(window.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.search_input
                    .update(cx, |input, cx| input.set_value("budget", window, cx));
                view.search_now(cx);
            });
        })
        .unwrap();
        vcx.run_until_parked();
        vcx.refresh().unwrap();

        // Query A's Alpha sync is gone; only Query B's Budget review is listed.
        view.read_with(&vcx, |view, cx| {
            let search = view.state.read(cx).search();
            let hits = search.results();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].meeting_id, budget);
            assert!(meeting_row(view.rows(), hits, &alpha).is_none());
            assert!(meeting_row(view.rows(), hits, &budget).is_some());
            assert_eq!(search.error(), None);
            assert!(search.transcript_error().is_some());
        });

        // Renders StatusKind::Attention (Role::Status) with the exact wording
        // and no fatal Alert line.
        let named = vcx
            .update_window(window.into(), |_, window, cx| {
                view.update(cx, |view, cx| {
                    crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
            })
            .unwrap();
        let (_, role, text) = named
            .iter()
            .find(|(id, ..)| id == "library-transcript-error")
            .expect("transcript error status line rendered");
        assert_eq!(*role, Role::Status);
        assert!(
            text.starts_with("Couldn't search transcripts. ")
                && text.ends_with(". Showing matches in titles, people and tags."),
            "{text}"
        );
        assert!(named.iter().all(|(id, ..)| id != "library-search-error"));

        // Clicking "Try again" triggers search_now (bumps search generation).
        let gen_before = state.read_with(&vcx, |s, _| s.search().generation());
        let retry_btn = vcx.debug_bounds("library-transcript-retry").unwrap();
        vcx.simulate_click(retry_btn.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        assert!(
            state.read_with(&vcx, |s, _| s.search().generation()) > gen_before,
            "Try again must re-run search_now"
        );
    }

    fn remove_index_files(lib_root: &std::path::Path) {
        let index = Index::path(lib_root);
        let _ = std::fs::remove_file(&index);
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = index.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
        }
    }

    #[gpui::test]
    fn total_search_failure_clears_previous_rows_and_shows_alert(cx: &mut gpui::TestAppContext) {
        let (_dir, lib, _state, window, view, ids) = setup_library_test(cx, &["Alpha sync"]);
        let alpha = ids[0].clone();
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();

        view.read_with(&vcx, |view, cx| {
            let hits = view.state.read(cx).search().results();
            assert!(meeting_row(view.rows(), hits, &alpha).is_some());
        });

        // Replace the index with an unrecognized foreign SQLite database so
        // search hits a non-rebuildable failure alert rather than the repair banner.
        remove_index_files(lib.root());
        {
            let conn = rusqlite::Connection::open(Index::path(lib.root())).unwrap();
            conn.execute_batch("CREATE TABLE foreign_data(x INTEGER);")
                .unwrap();
        }
        vcx.update_window(window.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.search_input
                    .update(cx, |input, cx| input.set_value("beta", window, cx));
                view.search_now(cx);
            });
        })
        .unwrap();
        vcx.run_until_parked();
        vcx.refresh().unwrap();

        view.read_with(&vcx, |view, cx| {
            let search = view.state.read(cx).search();
            assert!(search.results().is_empty());
            assert!(view.rows().is_empty(), "old query rows must be cleared");
            assert!(search.error().is_some());
            assert_eq!(search.transcript_error(), None);
        });

        let named = vcx
            .update_window(window.into(), |_, window, cx| {
                view.update(cx, |view, cx| {
                    crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
                })
            })
            .unwrap();
        let (_, role, text) = named
            .iter()
            .find(|(id, ..)| id == "library-search-error")
            .expect("search failure alert rendered");
        assert_eq!(*role, Role::Alert);
        assert!(text.starts_with("Couldn't search the library. "), "{text}");
        assert!(!text.contains("Search failed"), "{text}");
        assert!(named.iter().all(|(id, ..)| id != "library-no-match"));
        assert!(
            named
                .iter()
                .all(|(id, ..)| id != "library-transcript-error")
        );
        remove_index_files(lib.root());
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        let retry = vcx.debug_bounds("library-search-retry").unwrap();
        vcx.simulate_click(retry.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let view = view.read(cx);
            assert!(view.search_has_focus(window, cx));
            let search = view.state.read(cx).search();
            assert!(search.error().is_none());
            assert!(search.results().is_empty());
        });
    }

    #[gpui::test]
    fn missing_index_shows_rebuild_without_scrolling_at_largest(cx: &mut gpui::TestAppContext) {
        let (_dir, lib, state, _, _, _) = setup_library_test(cx, &["Synthetic orbit"]);
        remove_index_files(lib.root());
        state.update(cx, |state, cx| state.rerun_search(cx));
        let (_, visual) = largest_meetings_window(&state, cx);
        visual.simulate_resize(size(880., 720.).map(px));
        for locale in Locale::ALL {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            visual.refresh().unwrap();
            let banners = visual.debug_bounds("app-banners").unwrap();
            let button = visual.debug_bounds("library-index-repair").unwrap();
            assert!(
                banners.top() <= button.top() && button.bottom() <= banners.bottom(),
                "Rebuild must fit in the banner ({locale:?})"
            );
        }
    }

    #[gpui::test]
    fn missing_index_offers_rebuild_and_keeps_meeting_files(cx: &mut gpui::TestAppContext) {
        let (_dir, lib, state, window, view, ids) = setup_library_test(cx, &["Synthetic orbit"]);
        remove_index_files(lib.root());
        state.update(cx, |state, cx| state.rerun_search(cx));
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| {
            assert!(state.read(cx).search().index_missing());
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-empty-title").is_empty());
            assert_eq!(
                tree.read(tree.find("library-index-repair")).1,
                "Rebuild index"
            );
            assert_eq!(
                tree.read(tree.find("library-index-attention")).1,
                "The library index is missing. Your meetings are safe in their folders."
            );
            assert!(lib.load_meeting(&ids[0]).is_ok());
            view.update(cx, |view, cx| view.repair_index(cx));
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Pending)
            ));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("library-index-status"))
                    .1
                    .starts_with("Couldn't rebuild the index.")
            );
            i18n::apply_locale(Locale::FrFr, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-index-repair")).1,
                "Reconstruire l’index"
            );
            let status = tree.read(tree.find("library-index-status")).1;
            assert!(
                status.starts_with("Impossible de reconstruire l’index."),
                "{status}"
            );
            assert!(!status.contains("no-such-cli"));
        });
    }

    #[gpui::test]
    fn index_repair_clears_banner_on_success_and_on_external_recovery(
        cx: &mut gpui::TestAppContext,
    ) {
        // 1. Successful repair clears index_repair to None so no "Index rebuilt"
        // banner stays pinned across pages.
        let (_dir, lib, state, window, view, _) =
            setup_library_test_with_init(cx, &["Synthetic orbit"], |_, paths, config, lib, _| {
                let repair_lib = lib.clone();
                crate::test_support::app_init_fake(paths, config, lib, move |_, _| {
                    repair_lib.write(|tx| Index::rebuild(tx)).unwrap();
                    crate::test_support::cli_result_json(serde_json::json!({"repaired": true}))
                })
            });
        remove_index_files(lib.root());
        state.update(cx, |state, cx| state.rerun_search(cx));
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|_, cx| {
            assert!(state.read(cx).search().index_missing());
            view.update(cx, |view, cx| view.repair_index(cx));
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Pending)
            ));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(
                view.read(cx).index_repair.is_none(),
                "successful repair must clear index_repair"
            );
            assert!(
                !view.read(cx).index_banner_state(cx).is_shown(),
                "no index banner should remain after a successful repair"
            );
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-index-status").is_empty());
            assert!(tree.all("library-index-attention").is_empty());
        });

        // 2. A failed repair stays visible while the index is broken, then clears
        // automatically once the index is repaired elsewhere and search settles.
        let (_dir2, lib2, state2, window2, view2, _) =
            setup_library_test(cx, &["Synthetic recovery"]);
        remove_index_files(lib2.root());
        state2.update(cx, |state, cx| state.rerun_search(cx));
        cx.run_until_parked();
        let mut visual2 = gpui::VisualTestContext::from_window(window2.into(), cx);
        visual2.update(|_, cx| {
            view2.update(cx, |view, cx| view.repair_index(cx));
        });
        visual2.run_until_parked();
        visual2.update(|window, cx| {
            assert!(matches!(
                view2.read(cx).index_repair,
                Some(IndexRepair::Failed { .. })
            ));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-index-status");
        });
        // Starting a new query (which clears index_missing/error) and cancelling
        // it without a completed read must NOT clear IndexRepair::Failed.
        state2.update(&mut visual2, |state, cx| {
            let _held = state.hold_search_query_for_test(
                SearchQuery {
                    text: Some("synthetic".into()),
                    ..SearchQuery::default()
                },
                cx,
            );
            state.navigate(crate::state::Route::Today, cx);
            state.rerun_search_if_visible(cx);
        });
        visual2.run_until_parked();
        visual2.update(|_, cx| {
            assert!(
                matches!(view2.read(cx).index_repair, Some(IndexRepair::Failed { .. })),
                "cancelling a search without a confirmed healthy read must not clear IndexRepair::Failed"
            );
        });
        state2.update(&mut visual2, |state, cx| {
            state.navigate(crate::state::Route::Meetings, cx);
        });
        visual2.run_until_parked();
        // Repair externally (simulating Today, Settings, or CLI) and refresh.
        lib2.write(|tx| Index::rebuild(tx)).unwrap();
        state2.update(&mut visual2, |state, cx| state.refresh_all(cx));
        visual2.run_until_parked();
        visual2.update(|window, cx| {
            assert!(
                view2.read(cx).index_repair.is_none(),
                "settled healthy search must clear an obsolete repair failure"
            );
            assert!(!view2.read(cx).index_banner_state(cx).is_shown());
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-index-status").is_empty());
            assert!(tree.all("library-index-attention").is_empty());
        });
    }

    #[gpui::test]
    fn off_route_index_repair_clears_shell_banners_and_announces_success_once(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::Library;
        use broscribe_core::config::Config;
        use broscribe_core::schema::Meeting;
        use broscribe_platform::AnnouncementPriority;
        use broscribe_platform::fakes::{FakeAnnouncer, FakeMicCapture, FakeSystemInfo};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui::install_announcer(announcer.clone(), cx);
        });

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let meeting = Meeting::new(
            lib.new_meeting_id().unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();

        let paths = crate::test_support::test_paths(dir.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let fail_cli = Arc::new(AtomicBool::new(true));
        let fail_for_cli = Arc::clone(&fail_cli);
        let lib_for_cli = lib.clone();
        let init = crate::test_support::app_init_fake(
            paths,
            Config::default(),
            lib.clone(),
            move |_, _| {
                if fail_for_cli.load(Ordering::SeqCst) {
                    Err(crate::jobs::CliError::new(
                        "repair_failed",
                        "synthetic repair failure",
                    ))
                } else {
                    lib_for_cli.write(|tx| Index::rebuild(tx)).unwrap();
                    crate::test_support::cli_result_json(serde_json::json!({"repaired": true}))
                }
            },
        );
        let state = cx.new(|cx| AppState::new(init, cx));
        state.update(cx, |s, cx| s.navigate(crate::state::Route::Meetings, cx));
        let (_, visual) = cx.add_window_view({
            let state = state.clone();
            move |window, cx| {
                let main = cx.new(|cx| {
                    crate::ui::MainWindow::new(
                        state,
                        crate::views::setup::SetupDeps {
                            mic: Arc::new(FakeMicCapture::new(16_000)),
                            system: Arc::new(FakeSystemInfo::default()),
                        },
                        window,
                        cx,
                    )
                });
                gpui::component::Root::new(main, window, cx)
            }
        });
        visual.simulate_resize(size(px(1280.), px(800.)));
        visual.run_until_parked();

        // 1. Detect missing index on Meetings, fail the banner repair, navigate
        // to Today, then repair there and stay on Today: BOTH shell banner
        // nodes must disappear without revisiting Meetings.
        remove_index_files(lib.root());
        state.update(visual, |s, cx| s.rerun_search(cx));
        visual.run_until_parked();
        crate::ui::kit::dialog_gate::click(visual, "library-index-repair", Role::Button);
        visual.run_until_parked();
        state.update(visual, |s, cx| s.navigate(crate::state::Route::Today, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &crate::state::Route::Today);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-index-attention");
            tree.find("library-index-status");
        });
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        state.update(visual, |s, cx| s.refresh_all(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &crate::state::Route::Today);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("library-index-attention").is_empty(),
                "off-route repair must clear the shell missing-index banner while staying on Today"
            );
            assert!(
                tree.all("library-index-status").is_empty(),
                "off-route repair must clear the shell repair-failure banner while staying on Today"
            );
        });

        // 2. Retrying via the global shell banner while staying on Today must
        // clear the attention banner, speak MaintenanceDoneRebuild once, stay
        // quiet on subsequent redraws, and leave no permanent banner.
        remove_index_files(lib.root());
        state.update(visual, |s, cx| {
            s.navigate(crate::state::Route::Meetings, cx);
            s.rerun_search(cx);
        });
        visual.run_until_parked();
        state.update(visual, |s, cx| s.navigate(crate::state::Route::Today, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-index-attention");
        });
        visual.run_until_parked();
        announcer.take();

        fail_cli.store(false, Ordering::SeqCst);
        crate::ui::kit::dialog_gate::click(visual, "library-index-repair", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &crate::state::Route::Today);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-index-attention").is_empty());
            assert!(tree.all("library-index-status").is_empty());
        });
        visual.run_until_parked();
        let spoken = announcer.take();
        let rebuilt_count = spoken
            .iter()
            .filter(|(text, priority)| {
                text == "Index rebuilt" && *priority == AnnouncementPriority::Medium
            })
            .count();
        assert_eq!(
            rebuilt_count, 1,
            "successful index rebuild must be announced once: {spoken:?}"
        );

        // Subsequent redraws (and locale changes) stay quiet with no permanent banner.
        for _ in 0..2 {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("library-index-attention").is_empty());
                assert!(tree.all("library-index-status").is_empty());
            });
            visual.run_until_parked();
        }
        visual.update(|window, cx| {
            i18n::apply_locale(Locale::FrFr, cx);
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        visual.run_until_parked();
        let later = announcer.take();
        assert!(
            !later
                .iter()
                .any(|(text, _)| text == "Index rebuilt" || text == "Index reconstruit"),
            "subsequent redraws and locale changes must stay quiet: {later:?}"
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
    }

    #[gpui::test]
    fn late_repair_failure_after_healthy_refresh_does_not_pin_banner(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::{Arc, Mutex};

        let (release_cli, cli_gate) = futures::channel::oneshot::channel::<()>();
        let gate_slot = Arc::new(Mutex::new(Some(cli_gate)));
        let (_dir, lib, state, window, view, _) = setup_library_test_with_init(
            cx,
            &["Synthetic late failure"],
            move |_, paths, config, lib, _| {
                let mut init = crate::test_support::app_init_fake(paths, config, lib, |_, _| {
                    Err(crate::jobs::CliError::new(
                        "repair_failed",
                        "late synthetic failure after index write",
                    ))
                });
                let gate_slot = Arc::clone(&gate_slot);
                init.cli = init.cli.with_test_gate(move |args| {
                    if args.iter().any(|arg| arg == "repair") {
                        gate_slot.lock().unwrap().take()
                    } else {
                        None
                    }
                });
                init
            },
        );
        remove_index_files(lib.root());
        state.update(cx, |state, cx| state.rerun_search(cx));
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|_, cx| {
            assert!(state.read(cx).search().index_missing());
            view.update(cx, |view, cx| view.repair_index(cx));
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Pending)
            ));
        });
        visual.run_until_parked();

        // While the banner repair CLI is still pending, an external/watcher
        // refresh confirms the index is healthy on Meetings.
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        state.update(&mut visual, |state, cx| state.refresh_all(cx));
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(!state.read(cx).search().index_missing());
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Pending)
            ));
        });

        // Delivering the late CLI failure after that healthy confirmation must
        // not pin IndexRepair::Failed over the healthy index.
        let _ = release_cli.send(());
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(
                view.read(cx).index_repair.is_none(),
                "late CLI failure after post-dispatch healthy read must not pin failure banner"
            );
            assert!(!view.read(cx).index_banner_state(cx).is_shown());
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-index-status").is_empty());
            assert!(tree.all("library-index-attention").is_empty());
        });
    }

    #[gpui::test]
    fn unrelated_query_error_does_not_veto_off_route_repair_clear(cx: &mut gpui::TestAppContext) {
        let (_dir, lib, state, window, view, _) =
            setup_library_test(cx, &["Synthetic unrelated error"]);
        remove_index_files(lib.root());
        state.update(cx, |state, cx| state.rerun_search(cx));
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|_, cx| {
            view.update(cx, |view, cx| view.repair_index(cx));
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Failed { .. })
            ));
        });

        // Navigate off-route to Today with a preserved non-index query error
        // (library_changed): IndexRepair::Failed stays active while the index
        // is still broken, and cancellation alone still does not clear it.
        state.update(&mut visual, |state, cx| {
            let _held = state.hold_search_query_for_test(
                SearchQuery {
                    text: Some("synthetic".into()),
                    ..SearchQuery::default()
                },
                cx,
            );
            state.navigate(crate::state::Route::Today, cx);
            state.rerun_search_if_visible(cx);
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(
                matches!(view.read(cx).index_repair, Some(IndexRepair::Failed { .. })),
                "cancelling a search alone must not clear IndexRepair::Failed"
            );
        });
        state.update(&mut visual, |state, cx| {
            state.set_library_changed_search_error_for_test(cx);
            state.refresh_all(cx);
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert_eq!(
                state.read(cx).search().error().map(|e| e.code),
                Some("library_changed")
            );
            assert!(
                matches!(view.read(cx).index_repair, Some(IndexRepair::Failed { .. })),
                "unresolved failure must stay while index is still missing"
            );
        });

        // Once the index is rebuilt and confirmed healthy off-route, a
        // same-revision unforced refresh (toggling keywords-only while the
        // forced probe is in flight) must preserve that probe rather than
        // cancelling it and leaving IndexRepair::Failed pinned, and the old
        // library_changed query error stays intact without vetoing clearing.
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        let (rebuilt_rev, release_probe) = state.update(&mut visual, |state, cx| {
            let release = state.hold_next_index_health_probe();
            state.refresh_all(cx);
            (state.meetings_revision(), release)
        });
        visual.run_until_parked();
        assert!(
            !release_probe.is_canceled(),
            "forced health probe must remain waiting on the hold channel"
        );
        state.update(&mut visual, |state, cx| {
            assert!(state.search().query().text.is_some());
            state.set_keywords_only(true, cx);
        });
        visual.run_until_parked();
        assert!(
            !release_probe.is_canceled(),
            "same-revision unforced refresh must not cancel the in-flight forced probe"
        );
        let _ = release_probe.send(());
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &crate::state::Route::Today);
            assert_eq!(state.read(cx).meetings_revision(), rebuilt_rev);
            assert_eq!(
                state.read(cx).search().error().map(|e| e.code),
                Some("library_changed")
            );
            assert!(
                view.read(cx).index_repair.is_none(),
                "confirmed healthy probe must retire repair failure despite unrelated query error"
            );
            assert!(!view.read(cx).index_banner_state(cx).is_shown());
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-index-status").is_empty());
            assert!(tree.all("library-index-attention").is_empty());
        });
    }

    #[gpui::test]
    fn stale_probe_rejected_during_upgrade_check_and_forced_probe_retries_when_ready(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, lib, state, window, view, _) =
            setup_library_test(cx, &["Synthetic probe fence"]);
        remove_index_files(lib.root());
        state.update(cx, |state, cx| state.rerun_search(cx));
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);

        // Part 1: Start an off-route healthy probe at rev1, hold it after
        // Index::health reads Ok(healthy), then remove the index again and
        // trigger refresh_all during an index-upgrade check (advancing
        // meetings_revision to rev2). Releasing the stale probe must not clear
        // index_missing.
        state.update(&mut visual, |state, cx| {
            state.navigate(crate::state::Route::Today, cx);
        });
        visual.run_until_parked();
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        let healthy_snapshot = Index::health(lib.root()).unwrap();
        let (rev1, release_stale_probe) = state.update(&mut visual, |state, cx| {
            state.set_index_upgrade_for_test(crate::state::IndexUpgrade::Ready, cx);
            let release = state.hold_next_index_health_probe();
            state.refresh_all(cx);
            (state.meetings_revision(), release)
        });
        // Run background Index::health to completion; the probe task now sits
        // paused at the hold channel with Ok(healthy) from rev1.
        visual.run_until_parked();
        assert!(
            !release_stale_probe.is_canceled(),
            "held probe task must still be waiting on the gate"
        );
        assert!(
            state.read_with(&visual, |s, _| s.search().index_missing()),
            "held probe has not applied yet"
        );

        // Index goes missing again; refresh_all enters IndexUpgrade::Checking
        // and advances meetings_revision before returning early in the probe.
        remove_index_files(lib.root());
        state.update(&mut visual, |state, cx| {
            state.set_index_upgrade_for_test(crate::state::IndexUpgrade::Idle, cx);
            state.refresh_all(cx);
            assert!(state.index_upgrade().progress_key().is_some());
            assert!(state.meetings_revision() > rev1);
            // Direct stale-revision delivery must also be fenced by meetings_revision.
            state.apply_index_health_probe_for_test(rev1, healthy_snapshot, cx);
        });
        let _ = release_stale_probe.send(());
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(
                state.read(cx).search().index_missing(),
                "stale healthy probe from rev1 must not clear newer missing-index warning"
            );
        });

        // Part 2: Forced off-route probe skipped during IndexUpgrade::Checking
        // must not latch probed_meetings_revision, so once checking finishes it
        // runs and clears IndexRepair::Failed.
        visual.update(|_, cx| {
            view.update(cx, |view, cx| view.repair_index(cx));
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Failed { .. })
            ));
        });
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        state.update(&mut visual, |state, cx| {
            state.set_library_changed_search_error_for_test(cx);
            state.set_index_upgrade_for_test(crate::state::IndexUpgrade::Checking, cx);
            state.refresh_all(cx);
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(
                view.read(cx).probed_meetings_revision.is_none(),
                "skipped forced probe during Checking must not latch probed_meetings_revision"
            );
            assert!(matches!(
                view.read(cx).index_repair,
                Some(IndexRepair::Failed { .. })
            ));
        });
        state.update(&mut visual, |state, cx| {
            state.set_index_upgrade_for_test(crate::state::IndexUpgrade::Ready, cx);
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(
                view.read(cx).index_repair.is_none(),
                "deferred forced probe must run once Checking finishes and clear IndexRepair::Failed"
            );
            assert!(!view.read(cx).index_banner_state(cx).is_shown());
        });
    }

    #[gpui::test]
    fn grouped_search_keeps_speaker_position_and_exact_segment(cx: &mut gpui::TestAppContext) {
        use std::{cell::RefCell, rc::Rc};

        let (_dir, _lib, state, window, view, ids) = setup_library_test_with_fake_cli(
            cx,
            &["Zephyr review", "Synthetic orbit"],
            |ids| {
                let result = serde_json::json!({"results": [{
                    "meeting_id": ids[1], "snippet": "The **zephyr** draft",
                    "speaker_id": "S2", "speaker_name": "Unknown (mic)", "speaker_display_name": "Voice 2 (mic)",
                    "start": 763, "segment_id": 12
                }]});
                move |_, _| crate::test_support::cli_result_json(result.clone())
            },
        );
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        type_search(&mut visual, window, &view, "zephyr");
        let events = Rc::new(RefCell::new(Vec::new()));
        let _sub = visual.update(|_, cx| {
            let events = events.clone();
            cx.subscribe(&view, move |_, event: &LibraryEvent, _| {
                events.borrow_mut().push(event.clone())
            })
        });
        visual.update(|window, cx| {
            let search = state.read(cx).search();
            assert_eq!(
                search.results()[0].metadata_match,
                Some(MetadataMatch::Title)
            );
            assert_eq!(search.transcript_match(&ids[1]).unwrap().segment, Some(12));
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-day-0")).1,
                "Title, people or tags"
            );
            assert_eq!(tree.read(tree.find("library-day-2")).1, "In transcripts");
            assert!(tree.read(tree.find("library-meeting-3")).1.contains(
                "match in transcript: Voice 2 (mic) at 12 minutes 43 seconds, The zephyr draft"
            ));
            view.update(cx, |view, cx| view.focus_list(window, cx));
            i18n::apply_locale(Locale::FrFr, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.read(tree.find("library-meeting-1")).1.contains("Résultat dans le titre"));
            assert!(tree.read(tree.find("library-meeting-3")).1.contains(
                "résultat dans la transcription : Voix 2 (micro) à 12 minutes 43 secondes, The zephyr draft"
            ));
        });
        visual.simulate_keystrokes("end space");
        assert!(
            matches!(events.borrow().last(), Some(LibraryEvent::SelectMeeting {
            id, segment: Some(12), ..
        }) if id == &ids[1])
        );

        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        type_search(&mut visual, window, &view, "saturn");
        view.update(&mut visual, |view, cx| {
            view.set_app_filter(Some("zoom".into()), cx)
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-no-match-title")).1,
                "No results for “saturn”"
            );
            assert_eq!(
                tree.read(tree.find("library-no-match-filters")).1,
                "Filtered by App: Zoom."
            );
            tree.find("library-clear-search");
            tree.find("library-clear-no-match-filters");
            assert!(tree.all("library-summary").is_empty());
        });
    }

    #[gpui::test]
    fn failed_row_offers_retry_only_while_the_recording_is_available(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::schema::{Handling, Recording, RecordingState};
        use std::{cell::RefCell, rc::Rc};

        let (dir, lib, state, window, view, ids) = setup_library_test(cx, &["Synthetic orbit"]);
        let path = dir.path().join("synthetic.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let mut meeting = lib.load_meeting(&ids[0]).unwrap();
        meeting.processing.status = ProcessingStatus::Failed;
        meeting.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Reference,
            path: path.clone(),
            original_path: None,
            sha256: String::new(),
            bytes: 9,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        state.update(cx, |state, cx| state.refresh_all(cx));
        cx.run_until_parked();

        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let events = Rc::new(RefCell::new(Vec::new()));
        let _subscription = visual.update(|window, cx| {
            cx.bind_keys(crate::ui::keymap::key_bindings_for(
                broscribe_platform::HostPlatform::Windows,
                cx,
            ));
            view.update(cx, |view, cx| view.focus_list(window, cx));
            let events = events.clone();
            cx.subscribe(&view, move |_, event: &LibraryEvent, _| {
                events.borrow_mut().push(event.clone());
            })
        });
        visual.simulate_keystrokes("down shift-f10");
        visual.run_until_parked();
        let reason = |visual: &mut gpui::VisualTestContext| {
            visual
                .update(crate::ui::a11y_tree::draw_and_read)
                .nodes
                .into_iter()
                .find(|node| node.role == "MenuItem" && node.name == "Try transcribing again…")
                .unwrap()
                .description
        };
        assert!(reason(&mut visual).is_empty());
        visual.simulate_keystrokes("down enter");
        assert!(matches!(
            events.borrow().last(),
            Some(LibraryEvent::SelectMeeting { id, action: Some(RowCommand::TranscribeAgain), .. })
                if id == &meeting.id
        ));
        events.borrow_mut().clear();

        // The file disappeared outside BroScribe, so the index and saved
        // metadata still describe an available recording.
        std::fs::remove_file(path).unwrap();
        visual.simulate_keystrokes("shift-f10");
        visual.run_until_parked();
        assert_eq!(reason(&mut visual), "The recording is unavailable.");
        visual.simulate_keystrokes("down enter");
        assert!(events.borrow().is_empty());
    }

    #[gpui::test]
    fn library_row_menu_keyboard_targets_the_same_meeting_and_requests_confirmation(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::RefCell, rc::Rc};
        let (_dir, _lib, _state, window, view, ids) = setup_library_test(cx, &["Synthetic orbit"]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let events = Rc::new(RefCell::new(Vec::new()));
        let _sub = visual.update(|window, cx| {
            view.update(cx, |view, cx| view.focus_list(window, cx));
            let events = events.clone();
            cx.subscribe(&view, move |_, event: &LibraryEvent, _| {
                events.borrow_mut().push(event.clone())
            })
        });
        visual.simulate_keystrokes("down shift-f10");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let commands: Vec<_> = tree
                .nodes
                .iter()
                .filter(|node| node.role == "MenuItem")
                .map(|node| node.name.as_str())
                .collect();
            let reveal = crate::i18n::reveal_label_in(
                crate::i18n::Locale::EnUs,
                broscribe_platform_native::NativePlatform::host_platform(),
            );
            for label in [
                "Open",
                "Rename",
                "Add tag…",
                "Export…",
                reveal,
                "Delete meeting",
            ] {
                assert!(commands.contains(&label), "{commands:?}");
            }
        });
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            assert!(view.focus_handle(cx).is_focused(window));
            assert!(view.read(cx).row_menu.is_none());
            cx.bind_keys(crate::ui::keymap::key_bindings_for(
                broscribe_platform::HostPlatform::Windows,
                cx,
            ));
        });
        visual.refresh().unwrap();
        let more = visual.debug_bounds("library-row-more-1").unwrap();
        visual.simulate_click(more.center(), gpui::Modifiers::none());
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "MenuItem" && node.name == "Open")
            );
        });
        // End reaches the last command (the design's menus stop at their
        // ends rather than wrap).
        visual.simulate_keystrokes("escape shift-f10 end enter");
        visual.run_until_parked();
        assert!(
            matches!(events.borrow().last(), Some(LibraryEvent::SelectMeeting {
            id, action: Some(RowCommand::Delete), ..
        }) if id == &ids[0])
        );
    }

    /// Round 16 (focus part 6): a meeting's menu is the same named menu
    /// whether Shift+F10, a right click on the row or the row's More button
    /// opens it; its commands are named and counted from 0 and its last
    /// group stands after a separator, not after a command with no name.
    #[gpui::test]
    fn r16_library_row_menu_is_one_named_menu_by_keyboard_and_pointer(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, _lib, _state, window, view, _ids) = setup_library_test(cx, &["Synthetic orbit"]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|_, cx| {
            let keys =
                crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
            cx.bind_keys(keys);
        });
        let reveal = crate::i18n::reveal_label_in(
            crate::i18n::Locale::EnUs,
            broscribe_platform_native::NativePlatform::host_platform(),
        );
        let commands = [
            "Open",
            "Rename",
            "Export…",
            "Add tag…",
            reveal,
            "Delete meeting",
        ];
        let assert_open = |visual: &mut gpui::VisualTestContext, how: &str| {
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.assert_menu("Actions for Synthetic orbit"),
                    commands,
                    "{how}"
                );
                assert!(
                    gpui::base::test_support::texts(window)
                        .iter()
                        .any(|text| text.text() == "F2")
                );
                assert_eq!(
                    tree.nodes
                        .iter()
                        .filter(|node| node.role == "Splitter")
                        .count(),
                    1,
                    "{how}: {tree:?}"
                );
            });
        };
        visual.update(|window, cx| view.update(cx, |view, cx| view.focus_list(window, cx)));
        visual.simulate_keystrokes("down shift-f10");
        assert_open(&mut visual, "Shift+F10");
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            assert!(view.focus_handle(cx).is_focused(window));
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let row = visual.debug_bounds("library-meeting-1").unwrap();
        visual.simulate_event(gpui::MouseDownEvent {
            position: row.center(),
            button: gpui::MouseButton::Right,
            modifiers: gpui::Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        });
        visual.simulate_event(gpui::MouseUpEvent {
            position: row.center(),
            button: gpui::MouseButton::Right,
            modifiers: gpui::Modifiers::none(),
            click_count: 1,
        });
        visual.run_until_parked();
        assert_open(&mut visual, "a right click");
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let more = visual.debug_bounds("library-row-more-1").unwrap();
        visual.simulate_click(more.center(), gpui::Modifiers::none());
        assert_open(&mut visual, "the More button");
    }

    fn attach_detached_daemon(
        cx: &mut gpui::TestAppContext,
        dir: &std::path::Path,
        state: &Entity<AppState>,
    ) -> Entity<crate::daemon::DaemonClient> {
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                std::sync::Arc::new(crate::daemon::SocketTransport::new(dir.to_path_buf())),
                cx,
            )
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon
    }

    fn library_state_with_daemon(
        cx: &mut gpui::TestAppContext,
        dir: &std::path::Path,
        lib: broscribe_core::Library,
    ) -> (Entity<AppState>, Entity<crate::daemon::DaemonClient>) {
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    crate::test_support::test_paths(dir),
                    broscribe_core::config::Config::default(),
                    lib,
                    dir.join("no-cli"),
                ),
                cx,
            )
        });
        let daemon = attach_detached_daemon(cx, dir, &state);
        (state, daemon)
    }

    #[gpui::test]
    fn library_now_uses_the_journal_session_and_deduplicates_its_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_ipc::{RecordingState, StoppedRecording, StoppedRecordingState};
        let (dir, lib, state, _, _, _) = setup_library_test(cx, &[]);
        let session = "synthetic-session";
        let mut draft = broscribe_core::schema::Meeting::new(
            MeetingId::random(),
            Source::Recording,
            broscribe_core::schema::now(),
        );
        draft.title = Some("Synthetic draft".into());
        draft.source_id = Some(format!("recording:{session}"));
        draft.processing.status = ProcessingStatus::Provisional;
        let daemon = attach_detached_daemon(cx, dir.path(), &state);
        let window = cx.add_window(|window, cx| LibraryView::new(state.clone(), window, cx));
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        daemon.update(&mut visual, |daemon, cx| {
            daemon.connected = true;
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let primary = kit::painted_primary_actions(window, cx);
            assert_eq!(primary, ["library-start-recording"]);
            assert_eq!(
                tree.read(tree.find("library-start-recording")).1,
                "Start recording"
            );
            assert_eq!(
                tree.read(tree.find("library-choose")).1,
                "Import recordings…"
            );
        });
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&draft)?;
            tx.save_meeting(&draft)?;
            index.upsert_meeting(tx, &draft)
        })
        .unwrap();
        state.update(&mut visual, |state, cx| state.rerun_search(cx));
        daemon.update(&mut visual, |daemon, cx| {
            let active: RecordingState = serde_json::from_value(serde_json::json!({
                "session_id":session, "status":"recording", "started_at":draft.started_at,
                "elapsed_s":25.0, "app":"zoom", "title":"Synthetic draft",
                "calendar_title":"Synthetic sync", "health":{"tracks":[]}
            }))
            .unwrap();
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("library-day-0")).1, "Now");
            assert_eq!(
                tree.read(tree.find("library-now")).1,
                "Synthetic sync, Recording, Zoom"
            );
            assert_eq!(
                tree.nodes
                    .iter()
                    .filter(|node| node.role == "ListBoxOption")
                    .count(),
                1
            );
        });
        daemon.update(&mut visual, |daemon, cx| {
            let recording = daemon.panel.recording.as_mut().unwrap();
            recording.status = broscribe_ipc::RecordingStatus::Paused;
            // Its calendar was switched off.
            recording.calendar_title = None;
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-now")).1,
                "Synthetic draft, Paused, Zoom"
            );
            i18n::apply_locale(Locale::FrFr, cx);
        });
        daemon.update(&mut visual, |daemon, cx| {
            daemon.panel.recording.as_mut().unwrap().title = None;
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-now")).1,
                "Réunion sans titre, En pause, Zoom"
            );
            i18n::apply_locale(Locale::EnUs, cx);
        });
        daemon.update(&mut visual, |daemon, cx| {
            daemon.panel.recording = None;
            daemon.panel.stopped.push(StoppedRecording {
                session_id: session.into(),
                title: Some("Synthetic draft".into()),
                tags: vec![],
                stopped_at: chrono::Utc::now(),
                stop_reason: Some("disk_low".into()),
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-now").is_empty());
            let waiting_text = tree
                .read(tree.find(&format!("library-waiting-{session}")))
                .1;
            assert!(
                waiting_text.contains("Synthetic draft")
                    && waiting_text.contains("Stopped early")
                    && waiting_text.contains("The disk is almost full"),
                "expected interrupted stop in Waiting node, got: {waiting_text:?}"
            );
            assert!(tree.all("library-meetings").is_empty());
        });
        daemon.update(&mut visual, |daemon, cx| {
            daemon.panel.stopped.clear();
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-now").is_empty());
            tree.find("library-meeting-1");
        });
    }

    /// The nodes the view names when it renders now: `(id, role, text)`.
    fn named_nodes(
        vcx: &mut gpui::VisualTestContext,
        window: gpui::WindowHandle<LibraryView>,
        view: &Entity<LibraryView>,
    ) -> Vec<(String, Role, String)> {
        vcx.update_window(window.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                crate::ui::spoken_log::while_building(|| Render::render(view, window, cx)).1
            })
        })
        .unwrap()
    }

    fn type_search(
        vcx: &mut gpui::VisualTestContext,
        window: gpui::WindowHandle<LibraryView>,
        view: &Entity<LibraryView>,
        text: &str,
    ) {
        vcx.update_window(window.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.search_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                view.search_now(cx);
            });
        })
        .unwrap();
        vcx.run_until_parked();
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn empty_transcript_pages_still_offer_the_next_meeting(cx: &mut gpui::TestAppContext) {
        use serde_json::json;

        let (_dir, lib, state, window, view, ids) =
            setup_library_test_with_fake_cli(cx, &["Recording", "Planning"], |ids| {
                let audio = ids[0].clone();
                let meeting = ids[1].clone();
                move |req, _| {
                    let args = req.full_joined();
                    let page = if args.contains("--cursor c3") {
                        json!({"results": [{"meeting_id": meeting, "snippet": "**zephyr**"}]})
                    } else {
                        let next = if args.contains("--cursor c2") {
                            "c3"
                        } else {
                            "c2"
                        };
                        json!({"results": [{"meeting_id": audio}], "next_cursor": next})
                    };
                    crate::test_support::cli_result_json(page)
                }
            });
        let mut audio = lib.load_meeting(&ids[0]).unwrap();
        audio.import_kind = broscribe_core::schema::ImportKind::OtherAudio;
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.save_meeting(&audio)?;
            index.upsert_meeting(tx, &audio)
        })
        .unwrap();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        view.update(&mut visual, |view, _| {
            view.filters.has_summary = Some(false)
        });
        type_search(&mut visual, window, &view, "zephyr");
        state.read_with(&visual, |state, _| {
            assert!(state.search().results().is_empty());
            assert!(state.search().has_more());
        });
        crate::ui::kit::dialog_gate::click(&mut visual, "library-waiting-load-more", Role::Button);
        state.read_with(&visual, |state, _| {
            assert_eq!(state.search().results()[0].meeting_id, ids[1]);
        });
    }

    #[gpui::test]
    fn no_title_match_with_a_failed_transcript_search_doesnt_claim_no_meeting_matches(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, _lib, _state, window, view, _ids) = setup_library_test(cx, &["Alpha sync"]);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();

        // No title, person or tag matches, and the transcript search fails
        // (the CLI is missing).
        type_search(&mut vcx, window, &view, "zephyr");
        view.read_with(&vcx, |view, cx| {
            let search = view.state.read(cx).search();
            assert!(search.results().is_empty());
            assert!(search.transcript_error().is_some());
        });

        let named = named_nodes(&mut vcx, window, &view);
        let text_of = |id: &str| {
            named
                .iter()
                .find(|(node, ..)| node == id)
                .map(|(_, role, text)| (*role, text.clone()))
        };
        let (role, text) = text_of("library-transcript-error").expect("Attention line");
        assert_eq!(role, Role::Status);
        assert!(text.starts_with("Couldn't search transcripts. "), "{text}");
        assert_eq!(
            text_of("library-no-match"),
            Some((Role::Status, "No titles, people or tags match.".to_owned()))
        );
        assert!(
            named
                .iter()
                .all(|(_, _, text)| text != "No meetings match these filters."),
            "{named:?}"
        );
        assert!(text_of("library-search-error").is_none());
        assert!(text_of("library-drop-zone").is_none());
    }

    #[gpui::test]
    fn an_empty_library_without_an_agent_makes_import_primary(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, _state, window, _view, _ids) = setup_library_test(cx, &[]);
        cx.update(crate::ui::theme::init);
        cx.run_until_parked();
        let actions = cx
            .update_window(window.into(), |_, window, cx| {
                kit::painted_primary_actions(window, cx)
            })
            .unwrap();
        assert_eq!(actions, ["library-choose"]);
    }

    #[gpui::test]
    fn library_draws_one_title_and_level_two_periods_with_spoken_durations(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, _lib, _state, window, _view, _ids) = setup_library_test(cx, &["Synthetic sync"]);
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.assert_title("library-title");
            tree.assert_heading("library-day-0", 2);
            let (_, row) = tree.read(tree.find("library-meeting-1"));
            assert!(row.starts_with("Synthetic sync, "));
            assert!(row.contains(" at "));
            assert!(row.contains("seconds") || row.contains("minute"), "{row}");
            assert!(row.ends_with("Imported file, Queued"), "{row}");
        })
        .unwrap();
    }

    #[gpui::test]
    fn meetings_list_updates_copy_when_locale_changes(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, _state, window, _view, _ids) = setup_library_test(cx, &["Synthetic sync"]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(880.), px(720.)));
        for (locale, search, placeholder, filters, sort, dates, summary, row_status) in [
            (
                Locale::EnUs,
                "Search within filters",
                "Search within filters",
                "Filters",
                "Sort",
                ["Today", "Yesterday"],
                "1 meeting",
                "Imported file, Queued",
            ),
            (
                Locale::FrFr,
                "Rechercher dans les filtres",
                "Rechercher",
                "Filtres",
                "Trier",
                ["Aujourd’hui", "Hier"],
                "1 réunion",
                "Fichier importé, En file d’attente",
            ),
            (
                Locale::PtBr,
                "Buscar nos filtros",
                "Buscar nos filtros",
                "Filtros",
                "Ordenar",
                ["Hoje", "Ontem"],
                "1 reunião",
                "Arquivo importado, Na fila",
            ),
        ] {
            visual.update(|_, cx| {
                i18n::apply_locale(locale, cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(
                    gpui::base::test_support::snapshots(window)
                        .iter()
                        .any(|node| node.placeholder() == Some(placeholder)),
                    "expected search placeholder {placeholder:?}",
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "TextInput" && node.name == search)
                );
                tree.assert_button_label("library-open-filters", filters);
                assert_eq!(tree.read(tree.find("filter-sort")).1, sort);
                let (_, day) = tree.read(tree.find("library-day-0"));
                assert!(dates.contains(&day), "{day}");
                assert_eq!(tree.read(tree.find("library-summary")).1, summary);
                let (_, row) = tree.read(tree.find("library-meeting-1"));
                assert!(row.starts_with("Synthetic sync, "), "{row}");
                assert!(row.ends_with(row_status), "{row}");
            });
        }
    }

    #[gpui::test]
    fn a_click_on_blank_library_space_keeps_focus_where_it_was(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, _state, window, view, _ids) = setup_library_test(cx, &["Alpha sync"]);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();
        vcx.update_window(window.into(), |_, window, cx| {
            let focus = view.read(cx).focus.clone();
            focus.focus(window, cx);
        })
        .unwrap();
        vcx.run_until_parked();

        // The root's padding: blank space.
        vcx.simulate_click(gpui::point(px(4.), px(4.)), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update_window(window.into(), |_, window, cx| {
            let view = view.read(cx);
            assert!(view.focus.is_focused(window), "the list keeps focus");
            assert!(!view.view_focus.is_focused(window));
        })
        .unwrap();

        // The import actions still reach the library from the list.
        vcx.update_window(window.into(), |_, window, cx| {
            window.dispatch_action(Box::new(ImportFolder), cx);
        })
        .unwrap();
        assert_eq!(
            take_prompt_options(&mut vcx, None),
            (false, true, true, Some("Import".into()))
        );
    }

    /// WRT-04: what the view renders for failed transcript searches never
    /// holds the CLI's code, a private path from its message or a system
    /// error number, whatever the code (a refusal, the CLI's `io`).
    #[gpui::test]
    fn rendered_failures_never_show_a_code_or_a_path(cx: &mut gpui::TestAppContext) {
        use std::sync::{Arc, Mutex};

        const CODE: &str = "zz_synthetic_code_7f3";
        let answer_slot = Arc::new(Mutex::new(String::new()));
        let answer_for_cli = Arc::clone(&answer_slot);
        let (_dir, _lib, _state, window, view, _) =
            setup_library_test_with_fake_cli(cx, &["Zephyr roadmap"], |_| {
                move |_, _| {
                    crate::test_support::cli_result_raw(
                        1,
                        answer_for_cli.lock().unwrap().as_bytes(),
                    )
                }
            });
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        for (query, answer, cause) in [
            (
                "zephyr",
                format!(r#"{{"error":{{"code":"{CODE}","message":"the transcript index is busy"}}}}"#),
                "The transcript index is busy.",
            ),
            (
                "roadmap",
                r#"{"error":{"code":"io","message":"/synthetic/private/Zephyr title/index.db: Permission denied (os error 13)"}}"#
                    .to_owned(),
                "BroScribe couldn't read or write a file.",
            ),
        ] {
            *answer_slot.lock().unwrap() = answer;
            type_search(&mut vcx, window, &view, query);
            vcx.run_until_parked();
            vcx.refresh().unwrap();
            let named = named_nodes(&mut vcx, window, &view);
            let (_, _, line) = named
                .iter()
                .find(|(id, ..)| id == "library-transcript-error")
                .expect("the failure is rendered");
            assert_eq!(
                line,
                &format!(
                    "Couldn't search transcripts. {cause} Showing matches in titles, people \
                     and tags."
                )
            );
            for (_, _, text) in &named {
                for raw in [CODE, "/synthetic", "os error", "Permission denied", "(io)"] {
                    assert!(!text.contains(raw), "{raw} rendered: {text}");
                }
            }
        }
    }

    #[gpui::test]
    fn a_refresh_keeps_the_first_visible_meeting_in_place(cx: &mut gpui::TestAppContext) {
        let titles: Vec<_> = (0..40).map(|n| format!("Synthetic {n}")).collect();
        let titles: Vec<_> = titles.iter().map(String::as_str).collect();
        let (_dir, lib, state, window, view, ids) = setup_library_test(cx, &titles);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();
        view.update(&mut vcx, |view, cx| {
            view.select(next_meeting_row(&view.rows, None, true), cx);
        });
        vcx.refresh().unwrap();
        view.update(&mut vcx, |view, cx| {
            let offset = point(px(0.), px(-1234.));
            view.scroll.base_handle().set_offset(offset);
            cx.notify();
        });
        vcx.refresh().unwrap();
        let place = |vcx: &mut gpui::VisualTestContext| {
            vcx.run_until_parked();
            vcx.refresh().unwrap();
            view.read_with(vcx, |view, cx| {
                let anchor = view.list_position(cx).anchor.unwrap();
                (anchor.meeting, anchor.inset)
            })
        };
        let before = place(&mut vcx);
        assert_ne!(before.0, ids[0]);

        let newest = broscribe_core::schema::Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now() + chrono::TimeDelta::days(2),
        );
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&newest)?;
            tx.save_meeting(&newest)?;
            index.upsert_meeting(tx, &newest)
        })
        .unwrap();
        state.update(&mut vcx, |state, cx| state.rerun_search(cx));
        assert_eq!(place(&mut vcx), before);
        let first = view.read_with(&vcx, |view, cx| {
            view.state.read(cx).search().results()[0].meeting_id.clone()
        });
        assert_eq!(first, newest.id);

        broscribe_core::ops::with_index(&lib, |tx, index| index.remove_meeting(tx, &newest.id))
            .unwrap();
        state.update(&mut vcx, |state, cx| state.rerun_search(cx));
        assert_eq!(place(&mut vcx), before);

        // Back at the top while it is read: the newest meeting shows.
        let offset =
            |vcx: &gpui::VisualTestContext| view.read_with(vcx, |v, _| v.test_scroll().offset());
        broscribe_core::ops::with_index(&lib, |tx, index| index.upsert_meeting(tx, &newest))
            .unwrap();
        state.update(&mut vcx, |state, cx| state.rerun_search(cx));
        view.read_with(&vcx, |view, _| {
            view.test_scroll().set_offset(Point::default())
        });
        assert_eq!(place(&mut vcx).0, newest.id);
        assert_eq!(offset(&vcx), Point::default());
    }

    #[gpui::test]
    fn a_new_search_starts_at_its_first_row(cx: &mut gpui::TestAppContext) {
        let titles: Vec<_> = (0..40).map(|n| format!("Synthetic {n}")).collect();
        let titles: Vec<_> = titles.iter().map(String::as_str).collect();
        let (_dir, _lib, state, window, view, _ids) = setup_library_test(cx, &titles);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();
        view.update(&mut vcx, |view, cx| {
            let offset = point(px(0.), px(-1234.));
            view.test_scroll().set_offset(offset);
            cx.notify();
        });
        vcx.refresh().unwrap();

        // The new list holds the same meetings, the one on screen included,
        // and a frame is drawn while it loads.
        view.update(&mut vcx, |view, cx| {
            view.set_source_filter(Some(Source::Import), cx);
            assert_eq!(view.state.read(cx).search().loading(), Some(Load::Search));
        });
        vcx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        vcx.run_until_parked();
        vcx.refresh().unwrap();
        assert_eq!(state.read_with(&vcx, |s, _| s.search().results().len()), 40);
        let offset = view.read_with(&vcx, |view, _| view.test_scroll().offset());
        assert_eq!(offset, Point::default());
    }

    /// A transcript page that fails during Load more: the meetings stay,
    /// the line says so, and Try again reads the failed page, not the first.
    #[gpui::test]
    fn try_again_after_a_failed_load_more_reads_the_failed_transcript_page(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let fail = Arc::new(AtomicBool::new(true));
        let log_for_cli = Arc::clone(&log);
        let fail_for_cli = Arc::clone(&fail);
        let (_dir, _lib, state, window, view, ids) = setup_library_test_with_fake_cli(
            cx,
            &["Zephyr roadmap", "Weekly sync", "Planning"],
            move |ids| {
                let (weekly, planning) = (ids[1].to_string(), ids[2].to_string());
                // Page 1 finds the weekly sync, pages 2-5 nothing; page 6 fails
                // while `fail` is set, and then finds the planning meeting. Its
                // message is empty.
                let page = |results: &str, next: Option<&str>| {
                    let next = next
                        .map(|c| format!(r#","next_cursor":"{c}""#))
                        .unwrap_or_default();
                    format!(
                        r#"{{"results":[{results}],"revision":{{"instance":"x","revision":1}}{next}}}"#
                    )
                };
                let hit = |id: &str| format!(r#"{{"meeting_id":"{id}","snippet":"**zephyr**"}}"#);
                let p1 = page(&hit(&weekly), Some("c2"));
                let p6 = page(&hit(&planning), None);
                let empty_pages: Vec<(String, String)> = (2..=5)
                    .map(|n| {
                        (
                            format!("--cursor c{n}"),
                            page("", Some(&format!("c{}", n + 1))),
                        )
                    })
                    .collect();
                move |req, _| {
                    let joined = req.full_joined();
                    log_for_cli.lock().unwrap().push(joined.clone());
                    if joined.contains("--cursor c6") {
                        if fail_for_cli.load(Ordering::SeqCst) {
                            return crate::test_support::cli_result_raw(
                                0,
                                br#"{"error":{"code":"internal","message":""}}"#,
                            );
                        }
                        return crate::test_support::cli_result_raw(0, p6.as_bytes());
                    }
                    for (cursor, body) in &empty_pages {
                        if joined.contains(cursor) {
                            return crate::test_support::cli_result_raw(0, body.as_bytes());
                        }
                    }
                    crate::test_support::cli_result_raw(0, p1.as_bytes())
                }
            },
        );
        let (weekly, planning) = (ids[1].to_string(), ids[2].to_string());

        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.refresh().unwrap();
        type_search(&mut vcx, window, &view, "zephyr");
        let listed = |vcx: &mut gpui::VisualTestContext| {
            state.read_with(vcx, |s, _| {
                s.search()
                    .results()
                    .iter()
                    .map(|h| h.meeting_id.to_string())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(listed(&mut vcx), [ids[0].to_string(), weekly.clone()]);
        assert!(state.read_with(&vcx, |s, _| s.search().has_more()));

        view.update(&mut vcx, |view, cx| view.load_more(cx));
        vcx.run_until_parked();
        vcx.refresh().unwrap();
        assert_eq!(listed(&mut vcx), [ids[0].to_string(), weekly.clone()]);
        assert!(state.read_with(&vcx, |s, _| s.search().has_more()));
        let named = named_nodes(&mut vcx, window, &view);
        let (_, role, text) = named
            .iter()
            .find(|(id, ..)| id == "library-transcript-error")
            .expect("Attention line");
        assert_eq!(*role, Role::Status);
        assert_eq!(
            text,
            "Couldn't load more transcript matches. The search tool didn't answer."
        );

        fail.store(false, Ordering::SeqCst);
        let calls = log.lock().unwrap().len();
        let retry = vcx.debug_bounds("library-transcript-retry").unwrap();
        vcx.simulate_click(retry.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        assert_eq!(listed(&mut vcx), [ids[0].to_string(), weekly, planning]);
        assert!(state.read_with(&vcx, |s, _| s.search().transcript_error().is_none()));
        let log_entries = log.lock().unwrap();
        let retried: Vec<&str> = log_entries.iter().skip(calls).map(String::as_str).collect();
        assert_eq!(retried.len(), 1, "{retried:?}");
        assert!(retried[0].contains("--cursor c6"), "{retried:?}");
        drop(log_entries);

        // A refresh that fails keeps its pages for the next try.
        fail.store(true, Ordering::SeqCst);
        state.update(&mut vcx, |state, cx| state.rerun_search(cx));
        vcx.run_until_parked();
        assert_eq!(listed(&mut vcx), [ids[0].to_string()]);
        fail.store(false, Ordering::SeqCst);
        view.update(&mut vcx, |view, cx| {
            view.retry_transcripts(cx);
            let search = view.state.read(cx).search();
            assert_eq!(search.loading(), Some(Load::Refresh));
        });
        vcx.run_until_parked();
        assert_eq!(listed(&mut vcx).len(), 3);
    }

    #[gpui::test]
    fn p3c_meetings_waiting_feed_transitions_zero_progress_repaints_and_see_activity(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityCopyMeta, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
        };
        use broscribe_core::queue::RECORD_FINAL_KIND;
        use broscribe_ipc::{RecordingState, StoppedRecording, StoppedRecordingState};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("library")).unwrap();
        lib.write(|tx| broscribe_core::index::Index::rebuild(tx))
            .unwrap();
        let (state, daemon) = library_state_with_daemon(cx, dir.path(), lib.clone());
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
        });

        let (view, visual) =
            cx.add_window_view(|window, cx| LibraryView::new(state.clone(), window, cx));
        visual.run_until_parked();

        // 1. Feed-only transition populates Waiting, and progress-only ticks
        //    emit ZERO LibraryView repaints (K42).
        let activity = state.read_with(visual, |s, _| s.activity().clone());
        let notify_count = Arc::new(AtomicUsize::new(0));
        let counter = notify_count.clone();
        let _sub = visual.update(|_, cx| {
            cx.observe(&view, move |_, _| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        let make_feed_item = |fraction: Option<f64>| ActivityItem {
            id: "record-final:s-feed".into(),
            kind: ActivityKind::Transcription,
            label: "Saving · Feed workshop".into(),
            meeting: None,
            target: Some("Feed workshop".into()),
            state: ActivityState::Running,
            confirmation: None,
            progress: ActivityProgress {
                fraction,
                words: String::new(),
            },
            started_at: chrono::Utc::now().fixed_offset(),
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: vec![],
            expires_at: None,
            related_meetings: vec![],
            import_path: None,
            session_id: Some("s-feed".into()),
            missing_model_id: None,
            copy_meta: Some(ActivityCopyMeta {
                job_kind: Some(RECORD_FINAL_KIND.into()),
                ..Default::default()
            }),
        };
        activity.update(visual, |feed, cx| {
            feed.set_local_items("p3c-test", vec![make_feed_item(Some(0.1))], cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let text = tree.read(tree.find("library-waiting-s-feed")).1;
            assert!(text.contains("Feed workshop"), "{text}");
            assert!(text.contains("Transcribing…"), "{text}");
            assert!(tree.all("library-meetings").is_empty());
            assert!(tree.all("library-summary").is_empty());
        });
        let after_enter = notify_count.load(Ordering::SeqCst);
        for pct in [0.2, 0.5, 0.85] {
            activity.update(visual, |feed, cx| {
                feed.set_local_items("p3c-test", vec![make_feed_item(Some(pct))], cx);
            });
            visual.run_until_parked();
        }
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            after_enter,
            "progress-only ticks must cause ZERO Meetings repaints"
        );

        // 2. Clicking "See activity" navigates to Route::Activity.
        visual.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        let see_activity = visual.debug_bounds("library-waiting-see-activity").unwrap();
        visual.simulate_click(see_activity.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        state.read_with(visual, |s, _| {
            assert_eq!(s.route(), &crate::state::Route::Activity);
        });

        // 3. Stop-reason matrix: start_failed, disk_low (LIB-F09 visible even
        //    under filters), normal stop, and Discarding.
        activity.update(visual, |feed, cx| {
            feed.set_local_items("p3c-test", vec![], cx);
        });
        daemon.update(visual, |daemon, cx| {
            daemon.panel.stopped = vec![
                StoppedRecording {
                    session_id: "s-start-failed".into(),
                    title: Some("Start failed call".into()),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: Some("start_failed".into()),
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 0 },
                },
                StoppedRecording {
                    session_id: "s-disk-low".into(),
                    title: Some("Low disk call".into()),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: Some("disk_low".into()),
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 1 },
                },
                StoppedRecording {
                    session_id: "s-normal".into(),
                    title: Some("Normal call".into()),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: Some("user".into()),
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 2 },
                },
                StoppedRecording {
                    session_id: "s-discard".into(),
                    title: Some("Discarding call".into()),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: Some("disk_low".into()),
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Discarding {
                        inspection_error: None,
                    },
                },
            ];
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree
                    .read(tree.find("library-waiting-s-start-failed"))
                    .1
                    .contains("Stopped early")
            );
            assert!(
                tree.read(tree.find("library-waiting-s-disk-low"))
                    .1
                    .contains("Stopped early")
            );
            assert!(
                !tree
                    .read(tree.find("library-waiting-s-normal"))
                    .1
                    .contains("Stopped early")
            );
            assert!(
                !tree
                    .read(tree.find("library-waiting-s-discard"))
                    .1
                    .contains("Stopped early")
            );
        });

        // Under active filter: LIB-F09 warning (disk_low) stays visible while
        // non-interrupted waiting rows hide.
        view.update(visual, |view, cx| {
            view.filters.has_summary = Some(true);
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-waiting-s-disk-low");
            assert!(tree.all("library-waiting-s-normal").is_empty());
            assert!(tree.all("library-waiting-s-start-failed").is_empty());
            assert!(tree.all("library-waiting-s-discard").is_empty());
        });

        // 4. Waiting-only NowRow -> Waiting focus handoff: when no meetings
        //    exist, ListBox vanishes and focus hands off cleanly from self.focus
        //    to self.waiting_focus!
        view.update(visual, |view, cx| {
            view.filters.has_summary = None;
            cx.notify();
        });
        daemon.update(visual, |daemon, cx| {
            daemon.panel.stopped.clear();
            let active: RecordingState = serde_json::from_value(serde_json::json!({
                "session_id": "s-handoff",
                "status": "recording",
                "started_at": chrono::Utc::now().fixed_offset(),
                "elapsed_s": 5.0,
                "app": "zoom",
                "title": "Handoff call",
                "health": {"tracks": []}
            }))
            .unwrap();
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        visual.run_until_parked();
        view.update_in(visual, |view, window, cx| {
            view.select(Some(1), cx);
            view.focus.focus(window, cx);
            assert!(view.focus.is_focused(window));
        });
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording = None;
            daemon.panel.stopped.push(StoppedRecording {
                session_id: "s-handoff".into(),
                title: Some("Handoff call".into()),
                tags: vec![],
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
            cx.notify();
        });
        visual.run_until_parked();
        view.update_in(visual, |view, window, _| {
            assert!(view.rows.is_empty());
            assert!(
                view.waiting_focus.is_focused(window),
                "focus must move from vanished ListBox to first Waiting row"
            );
        });
    }

    #[gpui::test]
    fn p3c_meetings_waiting_deduplicates_provisional_only_and_keeps_published_meetings(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::schema::{Meeting, ProcessingStatus, Source};
        use broscribe_ipc::{RecordingState, StoppedRecording, StoppedRecordingState};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("library")).unwrap();
        let now = chrono::Utc::now().fixed_offset();

        // 1. Provisional draft linked to session "s-prov".
        let mut provisional = Meeting::new(MeetingId::random(), Source::Recording, now);
        provisional.title = Some("Provisional draft".into());
        provisional.source_id = Some("recording:s-prov".into());
        provisional.processing.status = ProcessingStatus::Provisional;

        // 2. Already-published meeting linked to session "s-pub" (provisional_session_id == None).
        let mut published = Meeting::new(MeetingId::random(), Source::Recording, now);
        published.title = Some("Published awaiting verification".into());
        published.source_id = Some("recording:s-pub".into());
        published.processing.status = ProcessingStatus::Done;
        let published_id = published.id.clone();

        broscribe_core::ops::with_index(&lib, |tx, index| {
            for m in [&provisional, &published] {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            Ok(())
        })
        .unwrap();

        let (state, daemon) = library_state_with_daemon(cx, dir.path(), lib.clone());
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
            daemon.panel.stopped = vec![
                StoppedRecording {
                    session_id: "s-prov".into(),
                    title: Some("Provisional draft".into()),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: None,
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 0 },
                },
                StoppedRecording {
                    session_id: "s-pub".into(),
                    title: Some("Published awaiting verification".into()),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: None,
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 1 },
                },
            ];
        });

        let (view, visual) =
            cx.add_window_view(|window, cx| LibraryView::new(state.clone(), window, cx));
        visual.run_until_parked();

        // Provisional draft is deduplicated from the meetings list, while the
        // already-published meeting stays separately visible & openable alongside
        // its Waiting verification row!
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("library-waiting-s-prov");
            tree.find("library-waiting-s-pub");
            let options: Vec<_> = tree
                .nodes
                .iter()
                .filter(|n| n.role == "ListBoxOption")
                .map(|n| n.name.as_str())
                .collect();
            assert_eq!(
                options.len(),
                1,
                "only published meeting should be in ListBox: {options:?}"
            );
            assert!(
                options[0].contains("Published awaiting verification"),
                "{options:?}"
            );
            assert_eq!(tree.read(tree.find("library-summary")).1, "1 meeting");
        });

        // Clicking the published meeting row emits LibraryEvent::SelectMeeting cleanly.
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let opened_ref = opened.clone();
        let _sub = visual.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &LibraryEvent, _| {
                if let LibraryEvent::SelectMeeting { id, .. } = event {
                    opened_ref.borrow_mut().push(id.clone());
                }
            })
        });
        view.update_in(visual, |view, window, cx| {
            let row = meeting_row(
                &view.rows,
                view.state.read(cx).search().results(),
                &published_id,
            )
            .expect("published meeting row");
            view.open_row(row, window, cx);
        });
        visual.run_until_parked();
        assert_eq!(*opened.borrow(), vec![published_id.clone()]);

        // NowRow -> Waiting handoff: when Now is selected & focused and transitions
        // to Waiting while a meeting exists, selection moves to the first Meeting.
        daemon.update(visual, |daemon, cx| {
            let active: RecordingState = serde_json::from_value(serde_json::json!({
                "session_id": "s-live",
                "status": "recording",
                "started_at": now,
                "elapsed_s": 10.0,
                "app": "zoom",
                "title": "Active call",
                "health": {"tracks": []}
            }))
            .unwrap();
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        visual.run_until_parked();
        view.update_in(visual, |view, window, cx| {
            view.select(Some(1), cx); // LibraryRow::Now
            view.focus.focus(window, cx);
        });
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording = None;
            daemon.panel.stopped.push(StoppedRecording {
                session_id: "s-live".into(),
                title: Some("Active call".into()),
                tags: vec![],
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
            cx.notify();
        });
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            assert_eq!(view.selected_meeting(), Some(&published_id));
        });
    }

    #[gpui::test]
    fn p3c_meetings_restore_place_survives_waiting_rebuild_and_filtered_focus_never_targets_unmounted_waiting(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_core::schema::{Meeting, ProcessingStatus, Source};
        use broscribe_ipc::{RecordingState, StoppedRecording, StoppedRecordingState};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("library")).unwrap();
        let now = chrono::Utc::now().fixed_offset();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now);
        meeting.title = Some("Page one meeting".into());
        meeting.processing.status = ProcessingStatus::Done;
        let page2_id = MeetingId::random();
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();

        let (state, daemon) = library_state_with_daemon(cx, dir.path(), lib.clone());
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
        });

        let (view, visual) =
            cx.add_window_view(|window, cx| LibraryView::new(state.clone(), window, cx));
        visual.run_until_parked();

        // 1. Opus H1: restore_place with a selected meeting not yet on page 1
        //    must keep `selected_id` across a Waiting rebuild!
        let mut place = view.read_with(visual, |v, cx| v.place(cx));
        place.selected = Some(page2_id.clone());
        view.update_in(visual, |v, window, cx| v.restore_place(place, window, cx));
        daemon.update(visual, |daemon, cx| {
            daemon.panel.stopped.push(StoppedRecording {
                session_id: "s-normal-waiting".into(),
                title: Some("Normal waiting call".into()),
                tags: vec![],
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
            cx.notify();
        });
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert_eq!(
                v.selected_meeting(),
                Some(&page2_id),
                "ordinary Waiting rebuild must not clobber restored page-2 selected_id"
            );
        });

        // 2. Astra M3 / Opus M2: when filters hide ALL non-warning waiting rows
        //    and the last NowRow vanishes while ListBox holds focus, focus hands
        //    off to view_focus (NOT unmounted waiting_focus!), and list_focus(cx)
        //    returns view_focus.
        view.update(visual, |v, cx| {
            v.filters.has_summary = Some(true);
            v.search_now(cx);
        });
        daemon.update(visual, |daemon, cx| {
            let active: RecordingState = serde_json::from_value(serde_json::json!({
                "session_id": "s-live-filtered",
                "status": "recording",
                "started_at": now,
                "elapsed_s": 5.0,
                "app": "zoom",
                "title": "Filtered live call",
                "health": {"tracks": []}
            }))
            .unwrap();
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        visual.run_until_parked();
        view.update_in(visual, |v, window, cx| {
            v.select(Some(1), cx);
            v.focus.focus(window, cx);
            assert!(v.focus.is_focused(window));
        });
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording = None;
            cx.notify();
        });
        visual.run_until_parked();
        view.update_in(visual, |v, window, cx| {
            assert!(v.rows.is_empty());
            assert!(v.visible_waiting(cx).is_empty());
            assert!(
                v.view_focus.is_focused(window),
                "filtered-out Waiting must not steal focus to an unmounted handle"
            );
            assert_eq!(v.list_focus(cx), v.view_focus);
        });

        // Clearing a text search restored by Back must reveal Waiting again.
        view.update_in(visual, |v, window, cx| {
            let mut place = v.place(cx);
            place.filters = LibraryFilters {
                text: "page".into(),
                ..Default::default()
            };
            v.restore_place(place, window, cx);
            assert!(v.visible_waiting(cx).is_empty());
            v.clear_text(window, cx);
            assert_eq!(v.visible_waiting(cx).len(), 1);
        });
    }

    #[gpui::test]
    fn p3c_meetings_waiting_list_tab_reveals_controls(cx: &mut gpui::TestAppContext) {
        use broscribe_ipc::{StoppedRecording, StoppedRecordingState};

        let (dir, _lib, state, _, _, _) = setup_library_test(cx, &["Synthetic workshop"]);
        let daemon = attach_detached_daemon(cx, dir.path(), &state);
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
            daemon.panel.stopped = (0..8)
                .map(|i| StoppedRecording {
                    session_id: format!("s-backlog-{i}"),
                    title: Some(format!("Waiting call {i}")),
                    tags: vec![],
                    stopped_at: chrono::Utc::now(),
                    stop_reason: Some("disk_low".into()),
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: i },
                })
                .collect();
        });
        let (_view, visual) = crate::ui::kit::root_window(cx, 900., 560., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        visual.run_until_parked();
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Waiting",
            "library-waiting-list",
            &["Recording controls"],
        );
    }

    /// The filter choices come from every person and the app list on disk.
    #[gpui::test]
    fn a_hidden_library_reads_its_filter_choices_when_it_is_shown(cx: &mut gpui::TestAppContext) {
        let (_dir, _lib, state, window, view, _) = setup_library_test(cx, &["Synthetic call"]);
        view.update(cx, |view, _| view.embedded = true);
        state.update(cx, |state, cx| {
            state.navigate(crate::state::Route::Today, cx)
        });
        cx.run_until_parked();
        let reads = |cx: &mut gpui::TestAppContext| view.read_with(cx, |v, _| v.choices_generation);
        let before = reads(cx);
        for _ in 0..3 {
            state.update(cx, |state, cx| state.refresh_all(cx));
            cx.run_until_parked();
        }
        assert_eq!(reads(cx), before, "hidden");
        state.update(cx, |state, cx| {
            state.navigate(crate::state::Route::Meetings, cx)
        });
        window
            .update(cx, |view, window, cx| view.on_enter_route(window, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(reads(cx), before + 1, "shown again");
    }

    #[gpui::test]
    fn missing_models_banner_clears_when_profile_changes_before_catalog_refresh(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_dir, _lib, state, _, _, _) = setup_library_test(cx, &["Synthetic call"]);
        let (view, visual) = crate::ui::kit::root_window(cx, 900., 560., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        visual.run_until_parked();
        let (asr, fp) = state.read_with(visual, |s, _| {
            (
                s.config().profile.asr.clone(),
                s.config().profile.speech_profile_fingerprint(),
            )
        });
        let list = crate::model_catalog::parse_models_list(&serde_json::json!({
            "profile_models": [asr],
            "speech_profile_fingerprint": fp,
            "models": [{
                "id": asr,
                "roles": ["asr"],
                "runtime": "sherpa-onnx",
                "license": "Apache-2.0",
                "bytes": 123_456,
                "state": "missing",
                "active_for": ["asr"],
            }]
        }));
        state.update(visual, |state, cx| {
            state.model_catalog().update(cx, |catalog, cx| {
                catalog.set_list_for_tests(list, cx);
            });
        });
        view.read_with(visual, |v, _| {
            assert_eq!(v.missing_models, Some((1, 123_456)));
        });

        // Switching the active profile before the refreshed catalog returns
        // must clear the stale missing-models banner immediately.
        state.update(visual, |state, cx| {
            let mut next = state.config().clone();
            next.profile.asr = "whisper-base".into();
            state.set_config(next, cx);
        });
        view.read_with(visual, |v, _| {
            assert_eq!(
                v.missing_models, None,
                "stale profile banner must clear until catalog matches active profile"
            );
        });
    }

    #[gpui::test]
    fn f33_no_summary_filter_offers_library_wide_batch_shortcut(cx: &mut gpui::TestAppContext) {
        let (_dir, lib, state, _, _, _) =
            setup_library_test(cx, &["Quarterly review", "Weekly sync"]);
        // Add a tag to the first meeting so we verify the shortcut discloses
        // whole-library scope even when another filter narrows the list.
        let ids = lib.list_meeting_ids().unwrap();
        lib.write(|tx| {
            let mut first = tx.load_meeting(&ids[0])?;
            first.tags.push("project-alpha".into());
            tx.save_meeting(&first)?;
            broscribe_core::index::Index::open(tx.root())?.upsert_meeting(tx, &first)
        })
        .unwrap();
        state.update(cx, |state, cx| state.refresh_all(cx));
        cx.run_until_parked();

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = opened.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&state, move |_, event, _| {
                if let crate::state::AppEvent::OpenSummarySettings(section) = event {
                    sink.borrow_mut().push(*section);
                }
            })
        });

        let (view, visual) = crate::ui::kit::root_window(cx, 1280., 760., |window, cx| {
            cx.new(|cx| LibraryView::new(state.clone(), window, cx))
        });
        visual.run_until_parked();
        visual.refresh().unwrap();

        // Hidden while No summary filter is off.
        assert!(
            visual.debug_bounds("library-summarize-missing").is_none(),
            "shortcut must not appear without No summary filter"
        );

        // Turn on No summary AND narrow by tag: button still appears and discloses whole library.
        view.update(visual, |view, cx| {
            view.filters.has_summary = Some(false);
            view.filters.tag = "project-alpha".into();
            view.search_now(cx);
        });
        visual.run_until_parked();
        visual.refresh().unwrap();

        let button = visual
            .debug_bounds("library-summarize-missing")
            .expect("shortcut button visible for No summary results");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let label = tree.read(tree.find("library-summarize-missing")).1;
            assert!(
                label.contains("whole library"),
                "shortcut must disclose library-wide scope: {label}"
            );
        });

        visual.simulate_click(button.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert_eq!(
            opened.borrow().as_slice(),
            &[crate::state::SummarySettingsSection::BulkSummaries]
        );
    }
}
