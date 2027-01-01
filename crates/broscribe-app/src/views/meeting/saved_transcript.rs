//! The saved meeting's variable-height transcript, find bar and line actions.

use std::ffi::OsString;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::ui::format::{integer_in, language_display_name_in};
use crate::ui::select::{OptionItem, Picker};
use crate::views::export;
use broscribe_core::confirmation;
use broscribe_core::dictation::{DictationStore, Spelling};
use broscribe_core::names::fold_search_text;
use broscribe_core::schema::Bookmark;
use futures::channel::oneshot;
use gpui::assets::IconName;
use gpui::component::dialog::{Cancel, Confirm};
use gpui::component::input::Copy;
use gpui::{
    HighlightStyle, InteractiveText, ListAlignment, MouseButton, StyledText, UnderlineStyle,
};
use serde_json::json;

use super::*;
use crate::ui::kit::{InSet as _, SetSize as _, Textarea};
use gpui::component::input::TextareaState;

gpui::actions!(
    saved_transcript,
    [
        NameTranscriptLine,
        PlayTranscriptLine,
        EditTranscriptLine,
        SplitTranscriptLine,
        BookmarkTranscriptLine,
    ]
);

pub(crate) fn transcript_find_buttons(
    id: &'static str,
    disabled: bool,
    cx: &App,
) -> [(bool, Button); 2] {
    [
        (false, Key::MeetingTranscriptPrevious, IconName::ChevronUp),
        (true, Key::MeetingTranscriptNext, IconName::ChevronDown),
    ]
    .map(|(next, label, icon)| {
        let button = Button::new((id, usize::from(next)))
            .label(i18n::t(label, cx))
            .icon(icon)
            .ghost()
            .small();
        let reason = i18n::t(Key::MeetingTranscriptNoMatchesReason, cx);
        (next, kit::disable_with_reason(button, disabled, reason, cx))
    })
}

struct EditableLine {
    line: TranscriptLine,
    indices: Vec<usize>,
    fingerprints: Vec<ops::SegmentFingerprint>,
    fence: SpeakerFence,
}

pub(super) struct LineEdit {
    pub(super) generation: u64,
    pub(super) segment_ids: Vec<u32>,
    pub(super) fingerprints: Vec<ops::SegmentFingerprint>,
    pub(super) fence: SpeakerFence,
    pub(super) form_focus: gpui::FocusHandle,
    pub(super) opener: gpui::FocusHandle,
    pub(super) kind: LineEditKind,
}

pub(super) struct TextEdit {
    pub(super) line_start: f64,
    pub(super) line_end: f64,
    pub(super) current_text: String,
    pub(super) was_edited: bool,
    pub(super) textarea: Entity<TextareaState>,
    pub(super) _subscription: Subscription,
}

pub(super) struct SplitEdit {
    pub(super) slots: Vec<ops::LineWordSlot>,
    pub(super) split_index: usize,
    /// Includes IDs held by generated text. Only rescan on open or reload.
    pub(super) next_speaker: Option<u32>,
    /// `None` creates a new voice; `Some(id)` moves the second part to `id`.
    pub(super) target_speaker: Option<SpeakerId>,
}

pub(super) enum LineEditKind {
    Text(TextEdit),
    Split(SplitEdit),
}

impl LineEdit {
    pub(super) fn text(&self) -> Option<&TextEdit> {
        match &self.kind {
            LineEditKind::Text(text) => Some(text),
            LineEditKind::Split(_) => None,
        }
    }

    pub(super) fn split(&self) -> Option<&SplitEdit> {
        match &self.kind {
            LineEditKind::Split(split) => Some(split),
            LineEditKind::Text(_) => None,
        }
    }

    pub(super) fn split_mut(&mut self) -> Option<&mut SplitEdit> {
        match &mut self.kind {
            LineEditKind::Split(split) => Some(split),
            LineEditKind::Text(_) => None,
        }
    }

    /// The typed text, unless it says what the line already says.
    fn draft(&self, cx: &App) -> Option<LineDraft> {
        let edit = self.text()?;
        let text = edit.textarea.read(cx).value();
        let typed = text.trim();
        (!typed.is_empty() && typed != edit.current_text.trim()).then(|| LineDraft {
            segment_ids: self.segment_ids.clone(),
            fingerprints: self.fingerprints.clone(),
            start: edit.line_start,
            text: text.to_string(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn run_fenced_line_write<T>(
    lib: &broscribe_core::Library,
    id: &MeetingId,
    model: &str,
    segment_ids: &[u32],
    fingerprints: &[ops::SegmentFingerprint],
    fence: &SpeakerFence,
    changed: impl FnOnce(&T) -> bool,
    op: impl FnOnce(
        &mut broscribe_core::WriteTx<'_>,
        &mut broscribe_core::index::Index,
        &Meeting,
    ) -> Result<T>,
) -> Result<(T, Option<ops::ReviewEdit>, Option<Error>)> {
    ops::with_index(lib, |tx, index| {
        let (outcome, edit_receipt) = ops::record_review_edit(tx, index, model, |tx, index| {
            let before = tx.load_meeting(id)?;
            ops::check_speaker_fence(&before, fence)?;
            if !line_fingerprints_match(&before, segment_ids, fingerprints) {
                return Err(Error::InvalidInput(
                    crate::jobs::TRANSCRIPT_EDIT_CHANGED.into(),
                ));
            }
            op(tx, index, &before)
        })?;
        let vector_err = if changed(&outcome) {
            broscribe_core::queue::request_vectors(tx, id, None).err()
        } else {
            None
        };
        Ok((outcome, edit_receipt, vector_err))
    })
}

fn inline_editor_shell(
    id: (&'static str, usize),
    selector: String,
    form_focus: &gpui::FocusHandle,
    cx: &App,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || selector.clone())
        .track_focus(form_focus)
        .flex()
        .flex_col()
        .gap(kit::SPACE_2)
        .p(kit::SPACE_2)
        .mt(kit::SPACE_1)
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
}

/// Text from a line editor that closed without Save or Cancel. In memory
/// only, like [`NotesDraft`].
#[derive(Clone, PartialEq)]
pub(crate) struct LineDraft {
    segment_ids: Vec<u32>,
    fingerprints: Vec<ops::SegmentFingerprint>,
    start: f64,
    text: String,
}

impl LineDraft {
    /// Whether its own segments, still the same pieces of the recording,
    /// now say this and nothing else.
    pub(super) fn saved_in(&self, data: &MeetingData) -> bool {
        if self.segment_ids.len() != self.fingerprints.len() {
            return false;
        }
        let Some(indices) = data.unique_line_segment_indices(&self.segment_ids) else {
            return false;
        };
        let mut shown = Vec::new();
        for ((id, was), ix) in self.segment_ids.iter().zip(&self.fingerprints).zip(indices) {
            let Some(now) =
                data.meeting.segments.get(ix).filter(|now| {
                    (&now.track, now.start, now.end) == (&was.track, was.start, was.end)
                })
            else {
                return false;
            };
            // An edit can leave some of them empty, and no line shows those.
            if !now.text.is_empty() || now.original_text.is_none() {
                shown.push(*id);
            }
        }
        data.lines.iter().any(|line| {
            line.segment_ids == shown
                && line
                    .text
                    .split_whitespace()
                    .eq(self.text.split_whitespace())
        })
    }
}

pub(super) fn line_fingerprints_match(
    meeting: &Meeting,
    segment_ids: &[u32],
    fingerprints: &[ops::SegmentFingerprint],
) -> bool {
    segment_ids.len() == fingerprints.len()
        && ops::unique_line_fingerprints(meeting, segment_ids)
            .is_some_and(|actual| actual == fingerprints)
}

/// The shown line made of exactly these segments, with the same words.
pub(super) fn unchanged_line(
    data: &MeetingData,
    segment_ids: &[u32],
    fingerprints: &[ops::SegmentFingerprint],
) -> Option<usize> {
    data.lines
        .iter()
        .position(|line| line.segment_ids == segment_ids)
        .filter(|_| data.line_fingerprints_match(segment_ids, fingerprints))
}

const EDIT_PREVIEW_KEY: &str = "edit-preview-line";
const SPLIT_PREVIEW_FIRST_KEY: &str = "split-preview-first";
const SPLIT_PREVIEW_SECOND_KEY: &str = "split-preview-second";

/// What a saved edit left unfinished.
pub(super) fn unfinished(followup_warnings: &[&str]) -> Option<Key> {
    if followup_warnings.contains(&"meeting_save_incomplete") {
        Some(Key::MeetingVoiceIncomplete)
    } else if followup_warnings.contains(&"index_refresh_failed") {
        Some(Key::MeetingVoiceIndexFailed)
    } else if followup_warnings.contains(&"voice_refresh_pending") {
        Some(Key::MeetingVoiceRetry)
    } else {
        None
    }
}

/// The editor opens only for lines with at least two words. Keep both halves nonempty.
fn default_split_index(slots: &[ops::LineWordSlot]) -> usize {
    // If the line spans multiple segments, prefer the first segment boundary.
    let first_seg = slots[0].segment_id;
    if let Some(pos) = slots.iter().position(|slot| slot.segment_id != first_seg) {
        return pos;
    }
    // Otherwise prefer the word right after an internal sentence break.
    for (idx, slot) in slots.iter().enumerate().take(slots.len() - 1) {
        if slot.text.ends_with(['.', '?', '!']) {
            return idx + 1;
        }
    }
    slots.len() / 2
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyStatus {
    Line,
    Visible,
    Transcript,
}

#[derive(Clone)]
pub(super) struct LineClipTarget {
    segment_ids: Vec<u32>,
    fingerprints: Vec<ops::SegmentFingerprint>,
    recording_sha256: String,
    start: f64,
    end: f64,
    suggested_name: String,
}

#[derive(Clone, Default)]
pub(super) struct ClipCancel {
    state: Arc<Mutex<ClipCancelInner>>,
}

#[derive(Default)]
struct ClipCancelInner {
    requested: bool,
    stdin: Option<std::process::ChildStdin>,
}

impl ClipCancel {
    pub(super) fn attach(&self, pipe: std::process::ChildStdin) {
        let mut g = self.state.lock().unwrap();
        if g.requested {
            drop(pipe);
        } else {
            g.stdin = Some(pipe);
        }
    }

    pub(super) fn request(&self) {
        let mut g = self.state.lock().unwrap();
        g.requested = true;
        drop(g.stdin.take());
    }

    fn finish(&self) {
        let mut g = self.state.lock().unwrap();
        drop(g.stdin.take());
    }

    #[cfg(test)]
    pub(super) fn is_requested(&self) -> bool {
        self.state.lock().unwrap().requested
    }
}

pub(super) enum LineClipState {
    Confirm {
        target: LineClipTarget,
        picking: bool,
        error: Option<Key>,
    },
    Saving {
        start: f64,
        end: f64,
        cancel: ClipCancel,
        canceling: bool,
    },
    Saved(PathBuf),
    Notice(StatusKind, Key),
    FailedCli(CliError),
}

impl LineClipState {
    fn failed(key: Key) -> Self {
        Self::Notice(StatusKind::Failed, key)
    }
}

fn format_clock_tenths(seconds: f64) -> String {
    let tenths = if seconds.is_finite() {
        (seconds.max(0.0) * 10.0).round() as u64
    } else {
        0
    };
    let (whole, frac) = (tenths / 10, tenths % 10);
    if whole >= 3600 {
        format!(
            "{}:{:02}:{:02}.{frac}",
            whole / 3600,
            (whole / 60) % 60,
            whole % 60
        )
    } else {
        format!("{}:{:02}.{frac}", whole / 60, whole % 60)
    }
}

fn format_clip_bounds(start: f64, end: f64) -> (String, String) {
    let (from, to) = (format_clock(start), format_clock(end));
    if from == to {
        (format_clock_tenths(start), format_clock_tenths(end))
    } else {
        (from, to)
    }
}

fn suggested_clip_name(meeting: &Meeting, start: f64) -> String {
    let base = meeting
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(meeting.id.as_str());
    export::export_file_name_ext(&format!("{base}-{}", format_clock(start)), "wav")
}

fn clip_outside_profile(state: &AppState, path: &Path) -> bool {
    broscribe_core::export::outside_profile_parent(
        &state.paths().data_dir,
        state.library().root(),
        path,
    )
    .ok()
    .flatten()
    .is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Entry {
    Line(usize),
    Marker(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Marker {
    pub(super) at: f64,
    kind: Key,
    icon: &'static str,
    text: Option<String>,
}

pub(super) fn markers(meeting: &Meeting) -> Vec<Marker> {
    let mut markers: Vec<_> = meeting
        .bookmarks
        .iter()
        .map(|mark| Marker {
            at: mark.at_s,
            kind: Key::MeetingLineBookmark,
            icon: "icons/bookmark.svg",
            text: mark.label.clone(),
        })
        .chain(meeting.notes.iter().map(|note| Marker {
            at: note.at_s,
            kind: Key::MeetingLineNote,
            icon: "icons/sticky-note.svg",
            text: Some(note.text.clone()),
        }))
        .collect();
    markers.sort_by(|left, right| left.at.total_cmp(&right.at));
    markers
}

impl Marker {
    fn key(&self) -> (u64, bool, Option<&str>) {
        (self.at.to_bits(), self.is_note(), self.text.as_deref())
    }

    pub(super) fn is_note(&self) -> bool {
        self.kind == Key::MeetingLineNote
    }

    fn label(&self, locale: Locale, time: String) -> String {
        let mut words = format!("{} · {time}", i18n::t_in(locale, self.kind));
        if let Some(text) = self.text.as_deref().filter(|text| !text.is_empty()) {
            words.push_str(" · ");
            words.push_str(text);
        }
        words
    }

    fn content(&self, id: (&'static str, usize), cx: &Context<MeetingView>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        div()
            .flex()
            .w_full()
            .items_center()
            .gap_2()
            .child(kit::glyph(self.icon, cx.theme().muted_foreground))
            .child(
                div()
                    .id(id)
                    .flex_1()
                    .min_w_0()
                    .spoken(
                        Role::Note,
                        self.label(locale, spoken_position_in(locale, self.at)),
                    )
                    .text_role(TextRole::Caption)
                    .child(self.label(locale, format_clock(self.at))),
            )
    }
}

/// The disc before a line's speaker: their hue when the line names someone,
/// a dashed ring for an unnamed speaker (suggested or not).
fn line_disc(line: &TranscriptLine, data: &MeetingData) -> kit::Disc {
    if let Some(person) = line.person_id.as_ref().and_then(|id| data.people.get(id)) {
        return kit::Disc::for_person(Some(person));
    }
    let suggested = line.speaker.is_some_and(|id| {
        data.meeting
            .speakers
            .iter()
            .any(|speaker| speaker.id == id && speaker.suggestion.is_some())
    });
    if suggested {
        kit::Disc::Suggested
    } else {
        kit::Disc::Voice(None)
    }
}

fn unnamed_voice(line: &TranscriptLine) -> Option<SpeakerId> {
    line.speaker
        .filter(|_| line.person_id.is_none() && !line.overlapping_speech)
}

/// Translate only labels synthesized for unnamed voices. A person may
/// legitimately have a display name such as "Voice 2".
fn unnamed_voice_in(locale: Locale, meeting: &Meeting, id: SpeakerId) -> String {
    let voice = voice_label_in(locale, id);
    if broscribe_core::render::is_unnamed_microphone(meeting, id) {
        i18n::fmt_in(locale, Key::MeetingVoiceMic, &[("voice", &voice)])
    } else {
        voice
    }
}

fn line_label_in(locale: Locale, data: &MeetingData, line: &TranscriptLine) -> String {
    if line.is_unattributed() {
        return i18n::t_in(locale, Key::MeetingVoiceOverlap).to_owned();
    }
    if let Some(name) = line
        .person_id
        .as_ref()
        .and_then(|id| person_name_in(locale, &data.people, id))
    {
        return NameStyle::Plain.apply(name);
    }
    if line.overlapping_speech {
        return i18n::t_in(locale, Key::MeetingVoiceOverlap).to_owned();
    }
    if data.meeting.import_kind.is_meeting() && line.person_id.is_none() {
        return line.speaker.map_or_else(
            || i18n::t_in(locale, Key::MeetingVoiceUnknown).to_owned(),
            |id| unnamed_voice_in(locale, &data.meeting, id),
        );
    }
    line.speaker_display_name(NameStyle::Plain)
}

/// The line's label where no badge beside it marks a corrected overlap.
pub(super) fn qualified_label_in(
    locale: Locale,
    data: &MeetingData,
    line: &TranscriptLine,
) -> String {
    let label = line_label_in(locale, data, line);
    let overlap = i18n::t_in(locale, Key::MeetingVoiceOverlap);
    if line.overlapping_speech && label != overlap {
        format!("{label} ({overlap})")
    } else {
        label
    }
}

pub(super) fn line_speaker_key(line: &TranscriptLine) -> String {
    if line.is_unattributed() {
        transcript::OVERLAP_LABEL.to_owned()
    } else if let Some(person) = &line.person_id {
        person.to_string()
    } else if let Some(speaker) = line.speaker {
        speaker.to_string()
    } else {
        format!("label:{}", line.label)
    }
}

fn segment_ranges(line: &TranscriptLine, data: &MeetingData) -> Vec<(Range<usize>, f64, f64, u32)> {
    let mut offset = 0;
    line.segment_ids
        .iter()
        .filter_map(|id| {
            let segment = data.meeting.segments.get(*data.segment_indices.get(id)?)?;
            let text = segment.text.trim();
            if text.is_empty() {
                return None;
            }
            let end = offset + text.len();
            let bytes = offset..end;
            offset = end + 1;
            (end <= line.text.len()).then_some((bytes, segment.start, segment.end, *id))
        })
        .collect()
}

impl MeetingView {
    /// The transcript list, for the view to position it this frame.
    pub(super) fn place_transcript(&self) -> &ListState {
        self.transcript_placed.set(true);
        &self.transcript_list
    }

    pub(super) fn transcript_item(&self, row: usize) -> usize {
        row + usize::from(self.stacked)
    }

    pub(super) fn transcript_scroll_top(&self) -> gpui::ListOffset {
        let mut scroll = self.transcript_list.logical_scroll_top();
        if self.stacked && (scroll.item_ix == 0 || scroll.item_ix > self.transcript_rows.len()) {
            scroll.offset_in_item = gpui::Pixels::ZERO;
        }
        scroll.item_ix = scroll.item_ix.saturating_sub(usize::from(self.stacked));
        scroll
    }

    /// Gives unmeasured transcript rows a rough height estimate scaled to the
    /// active reading text size so scrolling upward from deep in a long
    /// transcript stays proportional without measuring all rows up front.
    pub(super) fn hint_transcript_row_heights(&self) {
        let _ = self
            .transcript_list
            .clone()
            .with_uniform_item_height((self.transcript_rem * 4.5).max(px(48.)));
    }

    pub(super) fn set_stacked(
        &mut self,
        stacked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if stacked == self.stacked {
            return;
        }
        // Menus were placed for the old layout.
        self.close_speaker_menu(window, cx);
        if let Some(menu) = self.transcript_menu.take() {
            menu.restore_focus(window, cx);
        }
        let scroll = self.transcript_list.logical_scroll_top();
        if stacked {
            self.transcript_list
                .splice_focusable(0..0, [Some(self.page_start_focus.clone())]);
            self.hint_transcript_row_heights();
        } else {
            self.transcript_list.splice(0..1, 0);
        }
        self.stacked = stacked;
        // An untouched meeting starts at the top, including its header.
        if scroll.item_ix == 0 && scroll.offset_in_item == gpui::Pixels::ZERO {
            self.place_transcript().scroll_to(scroll);
        }
        if stacked {
            self.keep_one_pane(window, cx);
            if !self.notes_visible() {
                self.interrupt_note(cx);
            }
        }
        self.sync_about_visibility(cx);
    }

    /// Of two panes the main one stays, unless the focus is in the rail and
    /// no line editor is open.
    fn keep_one_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let in_rail = self.rail_focus.contains_focused(window, cx);
        let editor = if let Some(edit) = &self.line_edit {
            let focus = edit.text().map_or_else(
                || edit.form_focus.clone(),
                |t| t.textarea.read(cx).focus_handle(cx),
            );
            let focused = edit.form_focus.contains_focused(window, cx);
            Some((edit.segment_ids[0], focus, focused))
        } else {
            let merge = self.pending_merge.as_ref();
            let focused = self.merge_has_focus(window, cx);
            merge.map(|(ids, _)| (ids[0], self.merge_focus.clone(), focused))
        };
        if in_rail && editor.is_none() {
            self.set_tab(MeetingTab::Speakers, cx);
        } else if self.tab == MeetingTab::Speakers
            && self.shown_wide
            // A name picker opened outside the rail stays open.
            && (editor.is_some() || self.naming.is_none())
        {
            self.set_tab(self.primary_tab, cx);
        }
        // Revealing the editor also selects its line, which must not leave a
        // focus that is elsewhere on the page.
        if let Some((segment, field, focused)) = editor
            && (in_rail || focused)
        {
            self.reveal_transcript_segment(segment, false, window, cx);
            if in_rail {
                field.focus(window, cx);
            }
        }
    }

    pub(super) fn new_transcript_list(cx: &Context<Self>) -> ListState {
        let list = kit::list_state(ListAlignment::Top, px(600.));
        let view = cx.weak_entity();
        list.set_scroll_handler(move |_, window, cx| {
            let view = view.clone();
            // GPUI computes the event's range from the old anchor. Read the
            // new anchor after it releases its mutable list borrow.
            window.defer(cx, move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    let next_following = this
                        .playback
                        .current_line
                        .and_then(|ix| this.transcript_row(ix))
                        .is_some_and(|row| !this.transcript_row_outside(row));
                    let mut changed = this.following_transcript != next_following;
                    this.following_transcript = next_following;
                    if this.naming.is_none()
                        && this.focused_entry(window).is_none()
                        && let Some(active) = this.active_transcript_row()
                        && this.transcript_row_outside(active)
                    {
                        let next_cursor = Some(this.transcript_scroll_top().item_ix);
                        if this.transcript_cursor != next_cursor {
                            this.transcript_cursor = next_cursor;
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
            });
        });
        list
    }

    pub(super) fn sync_transcript_rows(
        &mut self,
        lines: Option<&[TranscriptLine]>,
        markers: Vec<Marker>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.data.as_ref().map_or(&[][..], |data| &data.lines);
        if lines.is_some_and(|lines| old == lines) && self.timeline == markers {
            return;
        }
        self.snapshot_playback_away();
        let old = self.data.as_ref().map_or(&[][..], |data| &data.lines);
        let lines = lines.unwrap_or(old);
        if !self.transcript_speaker.is_empty()
            && !lines
                .iter()
                .any(|line| line_speaker_key(line) == self.transcript_speaker)
        {
            self.transcript_speaker.clear();
            if self.transcript_copy_status == Some(CopyStatus::Visible) {
                self.transcript_copy_status = None;
            }
        }
        let key = |entry: Entry, lines: &[TranscriptLine]| match entry {
            Entry::Line(ix) => lines[ix]
                .segment_ids
                .first()
                .copied()
                .map(|id| (false, id as usize)),
            Entry::Marker(ix) => Some((true, ix)),
        };
        let old_key = |ix: usize| {
            self.transcript_entries
                .get(ix)
                .and_then(|&entry| key(entry, old))
        };
        let offset = self.transcript_item(0);
        let scroll = self.transcript_list.logical_scroll_top();
        let top = scroll.item_ix.checked_sub(offset).and_then(old_key);
        let cursor = self.transcript_cursor.and_then(old_key);
        let focused = self
            .transcript_rows
            .iter()
            .position(|row| row.is_focused(window))
            .and_then(old_key);
        let old_entries = std::mem::take(&mut self.transcript_entries);
        let old_keys: Vec<Option<(bool, usize)>> =
            old_entries.iter().map(|&entry| key(entry, old)).collect();
        let old_markers = std::mem::replace(&mut self.timeline, markers);
        // A marker has no persisted ID. Match identical markers in their
        // original order, reserving fresh keys for newly inserted ones.
        let mut previous = HashMap::new();
        for (ix, marker) in old_markers.iter().enumerate().rev() {
            previous
                .entry(marker.key())
                .or_insert_with(Vec::new)
                .push(ix);
        }
        let marker_keys: Vec<_> = self
            .timeline
            .iter()
            .enumerate()
            .map(|(ix, marker)| {
                previous
                    .get_mut(&marker.key())
                    .and_then(Vec::pop)
                    .unwrap_or(old_markers.len() + ix)
            })
            .collect();
        let new_key = |entry| match entry {
            Entry::Marker(ix) => Some((true, marker_keys[ix])),
            Entry::Line(_) => key(entry, lines),
        };
        let mut saved = old_entries
            .iter()
            .copied()
            .zip(self.transcript_rows.drain(..))
            .filter_map(|(entry, handle)| Some((key(entry, old)?, handle)))
            .collect::<HashMap<_, _>>();
        let old_len = old_entries.len();
        self.transcript_line_rows.clear();
        let mut upcoming = self.timeline.iter().enumerate().peekable();
        for (ix, line) in lines.iter().enumerate() {
            while let Some((marker, _)) = upcoming.next_if(|(_, mark)| mark.at <= line.start) {
                self.transcript_entries.push(Entry::Marker(marker));
            }
            if self.transcript_speaker.is_empty()
                || line_speaker_key(line) == self.transcript_speaker
            {
                self.transcript_line_rows
                    .push(Some(self.transcript_entries.len()));
                self.transcript_entries.push(Entry::Line(ix));
            } else {
                self.transcript_line_rows.push(None);
            }
        }
        self.transcript_entries
            .extend(upcoming.map(|(ix, _)| Entry::Marker(ix)));
        let mut all_reused = true;
        self.transcript_rows = self
            .transcript_entries
            .iter()
            .map(|&entry| {
                if let Some(handle) = new_key(entry).and_then(|key| saved.remove(&key)) {
                    handle
                } else {
                    all_reused = false;
                    cx.focus_handle()
                }
            })
            .collect();
        let index_of = |row_key| {
            self.transcript_entries
                .iter()
                .position(|&entry| {
                    if new_key(entry) == Some(row_key) {
                        return true;
                    }
                    // Leaving comparison can put the anchor segment back
                    // inside a merged turn, after its first segment.
                    self.translation.comparing()
                        && !row_key.0
                        && matches!(entry, Entry::Line(ix) if lines[ix].segment_ids.contains(&(row_key.1 as u32)))
                })
        };
        let start = self.transcript_item(0);
        let same_shape = all_reused
            && old_len == self.transcript_entries.len()
            && old_keys
                .iter()
                .zip(&self.transcript_entries)
                .all(|(old_k, &new_entry)| old_k.is_some() && *old_k == new_key(new_entry));
        let mut invalidated = false;
        if same_shape {
            // Only remeasure rows whose content or marker actually changed
            // instead of splicing and re-measuring the entire transcript.
            for (row_ix, (&old_entry, &new_entry)) in
                old_entries.iter().zip(&self.transcript_entries).enumerate()
            {
                let changed = match (old_entry, new_entry) {
                    (Entry::Line(o), Entry::Line(n)) => old.get(o) != lines.get(n),
                    (Entry::Marker(o), Entry::Marker(n)) => {
                        old_markers.get(o) != self.timeline.get(n)
                    }
                    _ => true,
                };
                if changed {
                    let item_ix = start + row_ix;
                    self.transcript_list.remeasure_items(item_ix..item_ix + 1);
                    invalidated = true;
                }
            }
        } else {
            self.transcript_list.splice_focusable(
                start..start + old_len,
                self.transcript_rows.iter().cloned().map(Some),
            );
            self.hint_transcript_row_heights();
            invalidated = true;
        }
        if invalidated {
            self.transcript_invalidated = true;
            if self.playback_away_row.is_some() {
                self.playback_away_row = self
                    .playback
                    .current_line
                    .and_then(|ix| self.transcript_row(ix));
            }
        }
        self.transcript_cursor = cursor.and_then(index_of);
        if let Some(ix) = top.and_then(index_of) {
            self.place_transcript().scroll_to(gpui::ListOffset {
                item_ix: self.transcript_item(ix),
                offset_in_item: scroll.offset_in_item,
            });
        }
        if let Some(ix) = focused.and_then(index_of) {
            self.transcript_rows[ix].focus(window, cx);
        }
        self.transcript_menu = None;
    }

    pub(super) fn remeasure_transcript_line(&mut self, segment_ids: &[u32]) {
        let Some(data) = &self.data else {
            return;
        };
        let Some(ix) = data
            .lines
            .iter()
            .position(|line| line.segment_ids == segment_ids)
        else {
            return;
        };
        let Some(row) = self.transcript_row(ix) else {
            return;
        };
        self.snapshot_playback_away();
        self.transcript_invalidated = true;
        let item = self.transcript_item(row);
        self.transcript_list.remeasure_items(item..item + 1);
    }

    pub(super) fn snapshot_playback_away(&mut self) {
        let row = self
            .playback
            .playing
            .then_some(self.playback.current_line)
            .flatten()
            .and_then(|ix| self.transcript_row(ix));
        let away = match row {
            Some(row) => {
                let item = self.transcript_item(row);
                if self.transcript_invalidated
                    && self.playback_away_row == Some(row)
                    && self.transcript_list.item_is_above_viewport(item).is_none()
                {
                    self.playback_away
                } else {
                    self.transcript_row_outside(row)
                }
            }
            None => false,
        };
        self.playback_away = away;
        self.playback_away_row = row;
    }

    pub(super) fn stop_transcript_edit_previews(&mut self, cx: &mut Context<Self>) {
        if self.samples.active().is_some_and(|key| {
            matches!(
                key.as_ref(),
                EDIT_PREVIEW_KEY | SPLIT_PREVIEW_FIRST_KEY | SPLIT_PREVIEW_SECOND_KEY
            )
        }) {
            self.samples.stop(&self.state, cx);
        }
    }

    fn editable_line(&self, ix: usize, require_meeting: bool) -> Option<EditableLine> {
        let data = self.data.as_ref()?;
        if data.meeting.processing.status != ProcessingStatus::Done
            || (require_meeting && !data.meeting.import_kind.is_meeting())
        {
            return None;
        }
        let line = data.lines.get(ix)?.clone();
        let indices = data.unique_line_segment_indices(&line.segment_ids)?;
        let fingerprints = indices
            .iter()
            .map(|&idx| ops::segment_fingerprint(&data.meeting.segments[idx]))
            .collect();
        Some(EditableLine {
            line,
            indices,
            fingerprints,
            fence: SpeakerFence::of(&data.meeting),
        })
    }

    fn open_line_edit(
        &mut self,
        ix: usize,
        editable: EditableLine,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: impl FnOnce(
            TranscriptLine,
            &gpui::FocusHandle,
            &mut Self,
            &mut Window,
            &mut Context<Self>,
        ) -> LineEditKind,
    ) {
        self.spelling_review = None;
        self.dismiss_line_naming(window, cx);
        self.transcript_menu = None;
        self.keep_line_draft(cx);
        if let Some(prev) = self.line_edit.take() {
            self.stop_transcript_edit_previews(cx);
            self.remeasure_transcript_line(&prev.segment_ids);
        }
        let Some(row) = self.transcript_row(ix) else {
            return;
        };
        let already_visible = self.transcript_row_fully_visible(row);
        self.transcript_cursor = Some(row);
        self.following_transcript = false;
        let opener = self.transcript_rows[row].clone();
        let form_focus = cx.focus_handle();
        let segment_ids = editable.line.segment_ids.clone();
        let kind = build(editable.line, &form_focus, self, window, cx);
        self.edit_status
            .remove(&EditTarget::Line(segment_ids.clone()));
        let segs = segment_ids.clone();
        self.transcript_edit_generation = self.transcript_edit_generation.wrapping_add(1);
        self.line_edit = Some(LineEdit {
            generation: self.transcript_edit_generation,
            segment_ids,
            fingerprints: editable.fingerprints,
            fence: editable.fence,
            form_focus,
            opener,
            kind,
        });
        self.finish_opening_inline_editor(ix, &segs, already_visible);
        cx.notify();
    }

    pub(super) fn open_transcript_text_edit(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.active() {
            return;
        }
        self.close_merge(cx);
        let Some(editable) = self.editable_line(ix, false) else {
            return;
        };
        let segs = editable.line.segment_ids.clone();
        let fps = editable.fingerprints.clone();
        self.open_line_edit(ix, editable, window, cx, |line, _, this, window, cx| {
            let initial = this.state.update(cx, |state, _| {
                let kept = state
                    .line_drafts(&this.meeting_id)
                    .find(|draft| draft.segment_ids == segs && draft.fingerprints == fps)
                    .cloned()?;
                state.retain_line_drafts(&this.meeting_id, |draft| *draft != kept);
                Some(kept.text)
            });
            let initial = initial.unwrap_or_else(|| line.text.clone());
            let textarea = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(i18n::t(Key::MeetingLineText, cx))
                    .default_value(initial)
            });
            textarea.update(cx, |state, cx| state.focus(window, cx));
            let subscription = cx.subscribe_in(
                &textarea,
                window,
                |this, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::Change => {
                        this.update_replacement(cx);
                        cx.notify();
                    }
                    InputEvent::PressEnter {
                        secondary: true, ..
                    } => {
                        this.submit_transcript_text_edit(window, cx);
                    }
                    _ => {}
                },
            );
            LineEditKind::Text(TextEdit {
                line_start: line.start,
                line_end: line.end,
                current_text: line.text,
                was_edited: line.edited,
                textarea,
                _subscription: subscription,
            })
        });
    }

    /// Keeps changed text of the open line editor, before something other
    /// than Save or Cancel closes it.
    pub(super) fn keep_line_draft(&mut self, cx: &mut App) {
        if let Some(draft) = self.line_edit.as_ref().and_then(|edit| edit.draft(cx)) {
            let id = self.meeting_id.clone();
            self.state
                .update(cx, |state, _| state.keep_line_draft(id, draft));
        }
    }

    /// Whether a line editor, open or closed, holds unsaved text.
    pub(super) fn line_text_unsaved(&self, cx: &App) -> bool {
        let state = self.state.read(cx);
        state.line_drafts(&self.meeting_id).next().is_some()
            || self
                .line_edit
                .as_ref()
                .is_some_and(|edit| edit.draft(cx).is_some())
    }

    /// Kept line text, with a way back to its line while that is unchanged.
    pub(super) fn line_draft_rows(&self, cx: &Context<Self>) -> Option<kit::ScrollArea> {
        let data = self.data.as_ref();
        let can_edit = !self.translation.active()
            && data.is_some_and(|data| data.meeting.processing.status == ProcessingStatus::Done);
        let state = self.state.read(cx);
        let rows = state
            .line_drafts(&self.meeting_id)
            .enumerate()
            .map(|(n, draft)| {
                let line = data.and_then(|data| {
                    unchanged_line(data, &draft.segment_ids, &draft.fingerprints).filter(|_| {
                        data.unique_line_segment_indices(&draft.segment_ids)
                            .is_some()
                    })
                });
                let message = if line.is_some() || data.is_none() {
                    Key::MeetingLineUnsaved
                } else {
                    Key::MeetingLineUnsavedChanged
                };
                let time = format_clock(draft.start);
                let message = i18n::fmt(message, &[("time", &time)], cx);
                let copied = draft.text.clone();
                let edited = draft.clone();
                let discarded = draft.clone();
                div()
                    .id(("line-draft-row", n))
                    .role(Role::Group)
                    .aria_label(message.clone())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .px(kit::SPACE_3)
                    .py(kit::SPACE_1)
                    .child(kit::status_line(
                        ("line-draft", n),
                        StatusKind::Attention,
                        message,
                        cx,
                    ))
                    .when(line.is_some(), |row| {
                        row.child(
                            button(
                                ("line-draft-edit", n),
                                i18n::fmt(Key::MeetingLineEditAt, &[("time", &time)], cx),
                                can_edit,
                                cx,
                                move |this, window, cx| {
                                    let Some(ix) = this.data.as_ref().and_then(|data| {
                                        unchanged_line(
                                            data,
                                            &edited.segment_ids,
                                            &edited.fingerprints,
                                        )
                                    }) else {
                                        return;
                                    };
                                    let segment = edited.segment_ids[0];
                                    this.reveal_transcript_segment(segment, false, window, cx);
                                    this.open_transcript_text_edit(ix, window, cx);
                                },
                            )
                            .ghost()
                            .small(),
                        )
                    })
                    .child(
                        button(
                            ("line-draft-copy", n),
                            i18n::t(Key::MenuEditCopy, cx),
                            true,
                            cx,
                            move |this, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                                this.transcript_copy_status = Some(CopyStatus::Line);
                                cx.notify();
                            },
                        )
                        .ghost()
                        .small(),
                    )
                    .child(
                        button(
                            ("line-draft-discard", n),
                            i18n::t(Key::MeetingNotesDiscard, cx),
                            true,
                            cx,
                            move |this, window, cx| {
                                this.state.update(cx, |state, _| {
                                    state.retain_line_drafts(&this.meeting_id, |draft| {
                                        *draft != discarded
                                    })
                                });
                                this.detail_focus().clone().focus(window, cx);
                                this.update_replacement(cx);
                                cx.notify();
                            },
                        )
                        .ghost()
                        .small(),
                    )
            })
            .collect::<Vec<_>>();
        // Many kept lines must leave the transcript its room.
        (!rows.is_empty()).then(|| {
            kit::scroll_y("line-drafts")
                .max_h(rems(6.))
                .flex()
                .flex_col()
                .children(rows)
        })
    }

    pub(super) fn cancel_line_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_line_edit(true, window, cx);
    }

    pub(super) fn clear_line_edit(&mut self, cx: &mut Context<Self>) -> Option<gpui::FocusHandle> {
        let edit = self.line_edit.take()?;
        self.stop_transcript_edit_previews(cx);
        self.remeasure_transcript_line(&edit.segment_ids);
        self.resume_translation(cx);
        if edit.text().is_some() {
            self.update_replacement(cx);
        }
        cx.notify();
        Some(edit.opener)
    }

    pub(super) fn finish_line_edit(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(opener) = self.clear_line_edit(cx)
            && restore_focus
        {
            opener.focus(window, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_line_text_write(
        &mut self,
        segment_ids: Vec<u32>,
        fingerprints: Vec<ops::SegmentFingerprint>,
        fence: SpeakerFence,
        closing_generation: Option<u64>,
        edit: Option<(String, oneshot::Sender<()>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (wait_key, history_kind, saved_key, unchanged_key, failure_key) = if edit.is_some() {
            (
                Key::MeetingLineWaitEdit,
                MeetingEditKind::EditTranscript,
                Key::MeetingEditTextSaved,
                Key::MeetingLineUnchanged,
                Key::MeetingFailureSaveText,
            )
        } else {
            (
                Key::MeetingLineWaitRestore,
                MeetingEditKind::RestoreOriginalText,
                Key::MeetingEditTextRestored,
                Key::MeetingLineAlreadyOriginal,
                Key::MeetingFailureRestoreText,
            )
        };
        let id = self.meeting_id.clone();
        let model = self.model_and_thresholds(cx).0;
        let target = EditTarget::Line(segment_ids.clone());
        let history_target = target.clone();
        let first_segment = segment_ids.first().copied();
        let (draft, written) = match edit {
            Some((draft, written)) => (Some(draft), Some(written)),
            None => (None, None),
        };
        let spelling = draft.as_deref().and_then(|draft| {
            let text = self.line_edit.as_ref()?.text()?;
            Spelling::from_edit(text.current_text.trim(), draft)
        });
        self.run_write_then(
            target,
            wait_key,
            window,
            cx,
            move |lib| {
                run_fenced_line_write(
                    lib,
                    &id,
                    &model,
                    &segment_ids,
                    &fingerprints,
                    &fence,
                    |outcome: &ops::EditTextOutcome| outcome.changed,
                    |tx, index, before| {
                        let empty = || ops::EditTextOutcome {
                            meeting_id: id.clone(),
                            segments: Vec::new(),
                            changed: false,
                            followup_warnings: Vec::new(),
                        };
                        match draft {
                            Some(draft) => {
                                let edits =
                                    ops::plan_line_text_edits(before, &segment_ids, &draft)?;
                                if edits.is_empty() {
                                    return Ok(empty());
                                }
                                ops::edit_transcript_text(
                                    tx,
                                    index,
                                    &id,
                                    &edits,
                                    Some(&fence),
                                    Some(&model),
                                )
                            }
                            None => {
                                let fps =
                                    ops::plan_line_restore_fingerprints(before, &segment_ids)?;
                                if fps.is_empty() {
                                    return Ok(empty());
                                }
                                ops::restore_transcript_text(
                                    tx,
                                    index,
                                    &id,
                                    &fps,
                                    Some(&fence),
                                    Some(&model),
                                )
                            }
                        }
                    },
                )
                .inspect(|_| {
                    if let Some(written) = written {
                        let _ = written.send(());
                    }
                })
            },
            move |view, result, window, cx| match result {
                Ok((outcome, edit_receipt, vector_err)) => {
                    if let Some(gen_id) = closing_generation
                        && let Some(edit) = view
                            .line_edit
                            .as_ref()
                            .filter(|e| e.text().is_some() && e.generation == gen_id)
                    {
                        let had_focus = edit.form_focus.contains_focused(window, cx);
                        view.finish_line_edit(had_focus, window, cx);
                    }
                    view.remember_identity(history_target, history_kind, edit_receipt);
                    if outcome.changed {
                        let edit = match (unfinished(&outcome.followup_warnings), spelling) {
                            (None, Some(pair)) if vector_err.is_none() => {
                                // Joining words can empty later segments. Follow
                                // the surviving row without moving keyboard focus.
                                view.pending_focus_segment = first_segment.map(|id| (id, false));
                                SavedEdit::Corrected(pair)
                            }
                            (warning, _) => SavedEdit::Message(warning.unwrap_or(saved_key)),
                        };
                        view.finish_vector_refresh(vector_err, edit, cx)
                    } else {
                        Notice::Done(unchanged_key)
                    }
                }
                Err(e) => Notice::failed(failure_key, &e),
            },
        );
    }

    pub(super) fn submit_transcript_text_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.line_edit.as_ref().filter(|e| e.text().is_some()) else {
            return;
        };
        let Some(saving) = edit.draft(cx) else {
            return;
        };
        let draft = saving.text.trim().to_owned();
        let edit_generation = edit.generation;
        let segment_ids = edit.segment_ids.clone();
        let fingerprints = edit.fingerprints.clone();
        let fence = edit.fence.clone();
        // The editor, or the whole view, may close before the write ends.
        let (written, saved) = oneshot::channel();
        let state = self.state.downgrade();
        let meeting = self.meeting_id.clone();
        cx.spawn(async move |_, cx| {
            if saved.await.is_ok() {
                let _ = state.update(cx, |state, cx| {
                    state.retain_line_drafts(&meeting, |draft| *draft != saving);
                    cx.notify();
                });
            }
        })
        .detach();
        self.commit_line_text_write(
            segment_ids,
            fingerprints,
            fence,
            Some(edit_generation),
            Some((draft, written)),
            window,
            cx,
        );
    }

    pub(super) fn restore_transcript_line_text(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.active() {
            return;
        }
        let Some(editable) = self.editable_line(ix, false) else {
            return;
        };
        if !editable.line.edited
            || self.data.as_ref().is_none_or(|d| {
                ops::plan_line_restore_fingerprints(&d.meeting, &editable.line.segment_ids).is_err()
            })
        {
            return;
        }
        let closing_generation = self
            .line_edit
            .as_ref()
            .filter(|e| e.text().is_some() && e.segment_ids == editable.line.segment_ids)
            .map(|e| e.generation);
        self.commit_line_text_write(
            editable.line.segment_ids,
            editable.fingerprints,
            editable.fence,
            closing_generation,
            None,
            window,
            cx,
        );
    }

    pub(super) fn finish_vector_refresh(
        &mut self,
        vector_err: Option<Error>,
        edit: SavedEdit,
        cx: &mut Context<Self>,
    ) -> Notice {
        self.state.update(cx, |s, cx| s.kick_jobs(cx));
        let refresh_failed = vector_err.is_some();
        if refresh_failed {
            self.vector_refresh_failed = vector_err.as_ref().map(MeetingCause::from_core);
        } else {
            self.clear_refresh_failure();
        }
        Notice::Saved {
            edit,
            refresh_failed,
        }
    }

    fn clear_refresh_failure(&mut self) {
        // A refresh covers the whole meeting. Restore only saved notices
        // still displayed, leaving any subsequent messages untouched.
        self.vector_refresh_failed = None;
        for notice in self.edit_status.values_mut() {
            if let Notice::Saved { refresh_failed, .. } = notice {
                *refresh_failed = false;
            }
        }
    }

    pub(super) fn retry_vector_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.vector_refresh_retrying {
            return;
        }
        self.vector_refresh_retrying = true;
        cx.notify();
        let id = self.meeting_id.clone();
        let lib = self.state.read(cx).library().clone();
        let task = cx.background_executor().spawn(async move {
            lib.write(|tx| broscribe_core::queue::request_vectors(tx, &id, None))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |view, _, cx| {
                view.vector_refresh_retrying = false;
                match result {
                    Ok(_) => {
                        view.clear_refresh_failure();
                        view.state.update(cx, |s, cx| s.kick_jobs(cx));
                        view.emit_write_result(&Notice::Done(Key::MeetingEditIndexQueued), cx);
                    }
                    Err(err) => {
                        let cause = MeetingCause::from_core(&err);
                        view.vector_refresh_failed = Some(cause.clone());
                        view.emit_write_result(
                            &Notice::FailedWithCause(Some(Key::MeetingFailureRefreshRetry), cause),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn can_merge_lines(&self, data: &MeetingData, ix: usize) -> bool {
        !self.translation.active()
            && self.transcript_speaker.is_empty()
            && self.naming.is_none()
            && self.line_edit.is_none()
            && data.meeting.processing.status == ProcessingStatus::Done
            && data.meeting.import_kind.is_meeting()
            && data.lines.get(ix..=ix + 1).is_some_and(|lines| {
                let track = |line: &TranscriptLine| {
                    let ix = data.segment_indices.get(line.segment_ids.first()?)?;
                    data.meeting.segments.get(*ix).map(|segment| &segment.track)
                };
                track(&lines[0]).is_some_and(|first| Some(first) == track(&lines[1]))
                    && lines
                        .iter()
                        .all(|l| !l.overlapping_speech && l.speaker.is_some())
            })
    }

    pub(super) fn merge_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.merge_focus.is_focused(window) || self.merge_group_focus.contains_focused(window, cx)
    }

    pub(super) fn close_merge(&mut self, cx: &mut Context<Self>) {
        if let Some((ids, _)) = self.pending_merge.take() {
            self.remeasure_transcript_line(&ids);
            cx.notify();
        }
    }

    pub(super) fn dismiss_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_merge(cx);
        if let Some(row) = self.active_transcript_row() {
            self.select_entry(row, window, cx);
        } else {
            self.detail_focus.focus(window, cx);
        }
    }

    pub(super) fn preview_merge(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_merge(cx);
        let Some(data) = self
            .data
            .as_ref()
            .filter(|data| self.can_merge_lines(data, ix))
        else {
            return;
        };
        let ids = data.lines[ix].segment_ids.clone();
        let spec = ops::plan_line_merge(&data.meeting, &ids, ops::MergeKeep::First);
        // Never merge across a hidden line or a display boundary that disagrees
        // with the chronological runs used by the durable edit.
        let Some(spec) = spec.ok().filter(|spec| {
            data.unique_line_fingerprints_match(&ids, &spec.first)
                && data
                    .unique_line_fingerprints_match(&data.lines[ix + 1].segment_ids, &spec.second)
        }) else {
            self.edit_status
                .insert(EditTarget::Merge, Notice::Failure(Key::MeetingMergeFailed));
            cx.notify();
            return;
        };
        self.set_tab(MeetingTab::Transcript, cx);
        let already_visible = self
            .transcript_row(ix)
            .is_some_and(|row| self.transcript_row_fully_visible(row));
        self.pending_merge = Some((ids.clone(), spec));
        if let Some(row) = self.transcript_row(ix) {
            self.transcript_cursor = Some(row);
            self.merge_focus.focus(window, cx);
        }
        self.finish_opening_inline_editor(ix, &ids, already_visible);
        cx.notify();
    }

    pub(super) fn commit_merge(
        &mut self,
        keep: ops::MergeKeep,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.active() {
            return;
        }
        let Some((ids, mut spec)) = self.pending_merge.clone() else {
            return;
        };
        if self.busy.is_some() {
            return;
        }
        self.dismiss_merge(window, cx);
        spec.keep = keep;
        let model = self.model_and_thresholds(cx).0;
        let live = self.state.read(cx).config().live.clone();
        let id = self.meeting_id.clone();
        self.run_write_then(
            EditTarget::Merge,
            Key::MeetingWaitSave,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    let (outcome, receipt) =
                        ops::record_review_edit(tx, index, &model, |tx, index| {
                            ops::merge_transcript_lines(tx, index, &id, &spec, &model, &live)
                        })?;
                    let refresh = broscribe_core::queue::request_vectors(tx, &id, None).err();
                    Ok((outcome, receipt, refresh))
                })
            },
            move |view, result, _, cx| match result {
                Ok((outcome, receipt, refresh)) => {
                    // A filter chosen while this was saving stays.
                    let focus = view.transcript_speaker.is_empty();
                    view.pending_focus_segment = ids.first().copied().map(|id| (id, focus));
                    view.remember_identity(EditTarget::Merge, MeetingEditKind::MergeLines, receipt);
                    view.state.update(cx, |s, cx| s.refresh_recheck(cx));
                    let status =
                        unfinished(&outcome.followup_warnings).unwrap_or(Key::MeetingMergeSaved);
                    view.finish_vector_refresh(refresh, SavedEdit::Message(status), cx)
                }
                Err(err) => Notice::failed(Key::MeetingMergeFailed, &err),
            },
        );
    }

    pub(super) fn open_transcript_split_edit(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.active() {
            return;
        }
        self.close_merge(cx);
        let Some(editable) = self.editable_line(ix, true) else {
            return;
        };
        if editable.line.overlapping_speech {
            return;
        }
        let Some(data) = &self.data else { return };
        let slots = ops::line_word_slots_at(&data.meeting, &editable.indices);
        if slots.len() < 2 {
            return;
        }
        let next_speaker = ops::max_referenced_speaker_number(&data.meeting).checked_add(1);
        self.open_line_edit(ix, editable, window, cx, |_, form_focus, _, window, cx| {
            form_focus.focus(window, cx);
            let split_index = default_split_index(&slots);
            LineEditKind::Split(SplitEdit {
                slots,
                split_index,
                next_speaker,
                target_speaker: None,
            })
        });
    }

    fn set_split_index(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(edit) = self.line_edit.as_mut().and_then(LineEdit::split_mut) else {
            return;
        };
        let clamped = index.clamp(1, edit.slots.len() - 1);
        if edit.split_index != clamped {
            edit.split_index = clamped;
            self.stop_transcript_edit_previews(cx);
            cx.notify();
        }
    }

    fn set_split_target_speaker(
        &mut self,
        key: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.line_edit.as_mut().and_then(LineEdit::split_mut) else {
            return;
        };
        edit.target_speaker = if key.is_empty() {
            None
        } else {
            SpeakerId::parse(key).ok()
        };
        cx.notify();
    }

    pub(super) fn toggle_line_preview(
        &mut self,
        key: impl Into<SharedString>,
        start: f64,
        end: f64,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.sample_source() else {
            return;
        };
        if end <= start {
            return;
        }
        self.reference_voice_origin = None;
        self.prepare_sample_player(cx);
        self.samples.toggle(
            key.into(),
            Clip {
                source,
                start_s: start,
                end_s: end,
            },
            &self.state,
            cx,
            samples_of,
        );
    }

    fn toggle_edit_preview(&mut self, cx: &mut Context<Self>) {
        let Some((start, end)) = self
            .line_edit
            .as_ref()
            .and_then(LineEdit::text)
            .map(|e| (e.line_start, e.line_end))
        else {
            return;
        };
        self.toggle_line_preview(EDIT_PREVIEW_KEY, start, end, cx);
    }

    fn toggle_split_preview(&mut self, first_part: bool, cx: &mut Context<Self>) {
        let Some(edit) = self.line_edit.as_ref().and_then(LineEdit::split) else {
            return;
        };
        let (key, start, end) = if first_part {
            (
                SPLIT_PREVIEW_FIRST_KEY,
                edit.slots[0].start,
                edit.slots[edit.split_index - 1].end,
            )
        } else {
            (
                SPLIT_PREVIEW_SECOND_KEY,
                edit.slots[edit.split_index].start,
                edit.slots[edit.slots.len() - 1].end,
            )
        };
        self.toggle_line_preview(key, start, end, cx);
    }

    pub(super) fn submit_transcript_split_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = &self.line_edit else {
            return;
        };
        let Some(split) = edit.split() else {
            return;
        };
        if split.target_speaker.is_none() && split.next_speaker.is_none() {
            return;
        }
        let edit_generation = edit.generation;
        let segment_ids = edit.segment_ids.clone();
        let fingerprints = edit.fingerprints.clone();
        let split_index = split.split_index;
        let target_speaker = split.target_speaker;
        let fence = edit.fence.clone();
        let id = self.meeting_id.clone();
        let model = self.model_and_thresholds(cx).0;
        let target = EditTarget::Line(segment_ids.clone());
        let history_target = target.clone();
        self.run_write_then(
            target,
            Key::MeetingLineWaitSplit,
            window,
            cx,
            move |lib| {
                run_fenced_line_write(
                    lib,
                    &id,
                    &model,
                    &segment_ids,
                    &fingerprints,
                    &fence,
                    |_| true,
                    |tx, index, before| {
                        let speaker_target = match target_speaker {
                            Some(speaker_id) => ops::SplitSpeakerTarget::Speaker { speaker_id },
                            None => ops::SplitSpeakerTarget::NewSpeaker,
                        };
                        let mut spec = ops::plan_line_split(
                            before,
                            &segment_ids,
                            split_index,
                            speaker_target,
                        )?;
                        spec.fence = Some(fence.clone());
                        ops::split_transcript_line(tx, index, &id, &spec, &model)
                    },
                )
            },
            move |view, result, window, cx| match result {
                Ok((outcome, edit_receipt, vector_err)) => {
                    let current = view
                        .line_edit
                        .as_ref()
                        .filter(|e| e.split().is_some() && e.generation == edit_generation);
                    let closed_same = current.is_some();
                    let had_focus =
                        current.is_some_and(|e| e.form_focus.contains_focused(window, cx));
                    if closed_same {
                        view.finish_line_edit(false, window, cx);
                    }
                    let should_focus = had_focus
                        && !view.find_open
                        && view.transcript_visible()
                        && view.naming.is_none()
                        && view.rename.is_none();
                    if closed_same || view.line_edit.is_none() {
                        view.pending_focus_segment = outcome
                            .right_segment_ids
                            .first()
                            .copied()
                            .map(|seg_id| (seg_id, should_focus));
                    }
                    view.remember_identity(
                        history_target,
                        MeetingEditKind::SplitLine,
                        edit_receipt,
                    );
                    view.state.update(cx, |s, cx| s.refresh_recheck(cx));
                    let suffix = unfinished(&outcome.followup_warnings)
                        .or(outcome.reembed_queued.then_some(Key::MeetingVoiceUpdating));
                    view.finish_vector_refresh(
                        vector_err,
                        SavedEdit::Split {
                            time: format_clock(outcome.split_at_s),
                            speaker: outcome.new_speaker,
                            suffix,
                        },
                        cx,
                    )
                }
                Err(e) => Notice::failed(Key::MeetingFailureSplit, &e),
            },
        );
    }

    fn render_transcript_text_editor(
        &self,
        ix: usize,
        line: &TranscriptLine,
        edit: &LineEdit,
        text: &TextEdit,
        can_play: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let draft = text.textarea.read(cx).value();
        let trimmed = draft.trim();
        let saving = self.busy.as_ref().is_some_and(
            |(target, _)| matches!(target, EditTarget::Line(ids) if *ids == edit.segment_ids),
        );
        let can_save =
            !trimmed.is_empty() && trimmed != text.current_text.trim() && self.busy.is_none();
        let playing = self.samples.is_playing(EDIT_PREVIEW_KEY);
        let note = if text.was_edited {
            i18n::t(Key::MeetingLineEditedNote, cx)
        } else {
            i18n::t(Key::MeetingLineOriginalNote, cx)
        };
        kit::focus_context(
            inline_editor_shell(
                ("line-text-editor", ix),
                format!("line-text-editor-{ix}"),
                &edit.form_focus,
                cx,
            )
            .child(
                Textarea::new(&text.textarea)
                    .h(rems(4.5))
                    .aria_label(i18n::t(Key::MeetingLineEditText, cx))
                    .disabled(saving),
            )
            .child(
                text_line(("line-text-edit-note", ix), Role::Note, note)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(
                        button(
                            ("line-text-save", ix),
                            i18n::t(Key::ActionsSave, cx),
                            can_save,
                            cx,
                            |this, window, cx| this.submit_transcript_text_edit(window, cx),
                        )
                        .map(|button| kit::primary(button, !can_save, cx))
                        .small(),
                    )
                    .child(
                        button(
                            ("line-text-cancel", ix),
                            i18n::t(Key::CommonCancel, cx),
                            true,
                            cx,
                            |this, window, cx| this.cancel_line_edit(window, cx),
                        )
                        .ghost()
                        .small(),
                    )
                    .when(can_play && text.line_end > text.line_start, |bar| {
                        bar.child(
                            button(
                                ("line-text-play", ix),
                                if playing {
                                    i18n::t(Key::ReviewStop, cx)
                                } else {
                                    i18n::t(Key::MeetingLinePlay, cx)
                                },
                                true,
                                cx,
                                |this, _, cx| this.toggle_edit_preview(cx),
                            )
                            .icon(if playing {
                                crate::ui::icons::STOP
                            } else {
                                crate::ui::icons::PLAY
                            })
                            .ghost()
                            .small(),
                        )
                    })
                    .when(text.was_edited, |bar| {
                        bar.child(
                            button(
                                ("line-text-restore", ix),
                                i18n::t(Key::MeetingLineRestore, cx),
                                self.busy.is_none(),
                                cx,
                                move |this, window, cx| {
                                    this.restore_transcript_line_text(ix, window, cx)
                                },
                            )
                            .icon(IconName::Undo)
                            .outline()
                            .small(),
                        )
                    }),
            )
            .children(self.line_refusal(ix, line, cx)),
        )
        .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_transcript_split_editor(
        &self,
        ix: usize,
        line: &TranscriptLine,
        edit: &LineEdit,
        split: &SplitEdit,
        data: &MeetingData,
        can_play: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let split_at = split.slots[split.split_index].start;
        let line_track = line
            .segment_ids
            .first()
            .and_then(|id| data.segment_indices.get(id))
            .and_then(|&idx| data.meeting.segments.get(idx))
            .map(|seg| seg.track.as_str())
            .unwrap_or("");
        let mut speaker_options = Vec::new();
        if let Some(next_speaker_num) = split.next_speaker {
            speaker_options.push(OptionItem::new(
                "",
                i18n::fmt(
                    Key::MeetingVoiceNew,
                    &[(
                        "voice",
                        &crate::ui::format::voice_number_in(i18n::locale(cx), next_speaker_num),
                    )],
                    cx,
                ),
            ));
        }
        for row in &data.speakers {
            let same_track = data
                .meeting
                .speaker(row.id)
                .is_some_and(|s| s.track == line_track);
            if same_track && Some(row.id) != line.speaker {
                speaker_options.push(OptionItem::new(
                    row.id.to_string(),
                    row.label_in(i18n::locale(cx)),
                ));
            }
        }
        let selected_target = split
            .target_speaker
            .map_or_else(String::new, |id| id.to_string());
        let playing_first = self.samples.is_playing(SPLIT_PREVIEW_FIRST_KEY);
        let playing_second = self.samples.is_playing(SPLIT_PREVIEW_SECOND_KEY);

        let mut words_row = div()
            .id(("line-split-words", ix))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_1)
            .p(kit::SPACE_2)
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background);

        for (w_ix, slot) in split.slots.iter().enumerate() {
            if w_ix == split.split_index {
                words_row = words_row.child(
                    div()
                        .id(("split-marker", ix))
                        .flex()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .px(kit::SPACE_1)
                        .child(
                            div()
                                .w(px(2.))
                                .h(rems(1.25))
                                .rounded_full()
                                .bg(cx.theme().ring),
                        )
                        .child(kit::badge(
                            kit::BadgeTone::Suggested,
                            i18n::fmt(
                                Key::MeetingLineSplitMarker,
                                &[("time", &format_clock(slot.start))],
                                cx,
                            ),
                            cx,
                        )),
                );
            }
            if w_ix == 0 {
                words_row = words_row.child(
                    div()
                        .px(kit::SPACE_1)
                        .py(kit::SPACE_HALF)
                        .text_role(TextRole::Body)
                        .text_color(cx.theme().foreground)
                        .child(slot.text.clone()),
                );
            } else {
                let in_second = w_ix >= split.split_index;
                let word_btn = Button::new(("split-word", w_ix))
                    .label(slot.text.clone())
                    .accessibility_label(i18n::fmt(
                        Key::MeetingLineSplitBefore,
                        &[("word", &slot.text), ("time", &format_clock(slot.start))],
                        cx,
                    ))
                    .small()
                    .when_else(in_second, |b| b.outline().toggled(true), |b| b.ghost())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_split_index(w_ix, cx);
                        cx.stop_propagation();
                    }));
                words_row = words_row.child(word_btn);
            }
        }

        kit::focus_context(
            inline_editor_shell(
                ("line-split-editor", ix),
                format!("line-split-editor-{ix}"),
                &edit.form_focus,
                cx,
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let Some(current) = this
                    .line_edit
                    .as_ref()
                    .and_then(LineEdit::split)
                    .map(|e| e.split_index)
                else {
                    return;
                };
                match event.keystroke.key.as_str() {
                    "left" => {
                        this.set_split_index(current.saturating_sub(1), cx);
                        cx.stop_propagation();
                    }
                    "right" => {
                        this.set_split_index(current + 1, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .child(crate::ui::heading(
                ("line-split-heading", ix),
                i18n::fmt(
                    Key::MeetingLineSplitAt,
                    &[("time", &format_clock(split_at))],
                    cx,
                ),
            ))
            .child(
                text_line(
                    ("line-split-caption", ix),
                    Role::Note,
                    i18n::t(Key::MeetingLineSplitHelp, cx),
                )
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            )
            .child(words_row)
            .when(can_play, |panel| {
                panel.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(kit::SPACE_2)
                        .child(
                            button(
                                ("split-play-first", ix),
                                if playing_first {
                                    i18n::t(Key::MeetingLineStopFirst, cx)
                                } else {
                                    i18n::t(Key::MeetingLinePlayFirst, cx)
                                },
                                true,
                                cx,
                                |this, _, cx| this.toggle_split_preview(true, cx),
                            )
                            .icon(if playing_first {
                                crate::ui::icons::STOP
                            } else {
                                crate::ui::icons::PLAY
                            })
                            .ghost()
                            .small(),
                        )
                        .child(
                            button(
                                ("split-play-second", ix),
                                if playing_second {
                                    i18n::t(Key::MeetingLineStopSecond, cx)
                                } else {
                                    i18n::t(Key::MeetingLinePlaySecond, cx)
                                },
                                true,
                                cx,
                                |this, _, cx| this.toggle_split_preview(false, cx),
                            )
                            .icon(if playing_second {
                                crate::ui::icons::STOP
                            } else {
                                crate::ui::icons::PLAY
                            })
                            .ghost()
                            .small(),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(
                        text_line(
                            ("split-target-label", ix),
                            Role::Label,
                            i18n::t(Key::MeetingVoiceSecond, cx),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div().w(rems(13.)).min_w_0().child(
                            Picker::new(
                                ("split-target-picker", ix),
                                i18n::t(Key::MeetingVoiceSecond, cx),
                                speaker_options,
                                &selected_target,
                                cx,
                                Self::set_split_target_speaker,
                            )
                            .compact(),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(
                        button(
                            ("split-confirm", ix),
                            i18n::t(Key::MeetingLineSplitLine, cx),
                            self.busy.is_none()
                                && (split.target_speaker.is_some() || split.next_speaker.is_some()),
                            cx,
                            |this, window, cx| this.submit_transcript_split_edit(window, cx),
                        )
                        .map(|button| kit::primary(button, self.busy.is_some(), cx))
                        .small(),
                    )
                    .child(
                        button(
                            ("split-cancel", ix),
                            i18n::t(Key::CommonCancel, cx),
                            true,
                            cx,
                            |this, window, cx| this.cancel_line_edit(window, cx),
                        )
                        .ghost()
                        .small(),
                    ),
            )
            .children(self.line_refusal(ix, line, cx)),
        )
        .into_any_element()
    }

    pub(super) fn transcript_row(&self, line: usize) -> Option<usize> {
        self.transcript_line_rows.get(line).copied().flatten()
    }

    /// Whether `row`'s actual painted bounds (accounting for GPUI's list
    /// vertical padding `kit::RING_OUTSET`, which `bounds_for_item` omits) lie
    /// completely within the transcript list viewport.
    pub(super) fn transcript_row_fully_visible(&self, row: usize) -> bool {
        let list = &self.transcript_list;
        let viewport = list.viewport_bounds();
        if viewport.size.height <= gpui::Pixels::ZERO {
            return false;
        }
        let Some(bounds) = list.bounds_for_item(self.transcript_item(row)) else {
            return false;
        };
        // GPUI paints each item shifted down by `padding.top` (`kit::RING_OUTSET`)
        // while `bounds_for_item` omits vertical padding; the usable vertical
        // span inside the padded list is `[viewport.top, viewport.bottom - 2*pad]`.
        let pad = kit::RING_OUTSET;
        bounds.top() >= viewport.top() && bounds.bottom() + pad * 2. <= viewport.bottom()
    }

    /// Completes opening an inline editor (text edit, split, or merge preview):
    /// always remeasures the row for its expanded height; if the row was
    /// already fully visible, leaves `transcript_placed` unset so the row stays
    /// in place and `kit::focus_context` / kit focus reveal scrolls just enough
    /// to keep the whole editor card (including Save/Cancel) inside the
    /// viewport; if it was clipped or off-screen, reveals after remeasuring so
    /// the expanded editor anchors cleanly at the top.
    fn finish_opening_inline_editor(&mut self, ix: usize, segs: &[u32], already_visible: bool) {
        self.remeasure_transcript_line(segs);
        if !already_visible {
            self.reveal_transcript_line(ix);
        }
    }

    fn reveal_item(&self, item: usize) {
        let list = &self.transcript_list;
        if item >= list.item_count() {
            return;
        }
        let anchor_at_top = || {
            self.place_transcript().scroll_to(gpui::ListOffset {
                item_ix: item,
                offset_in_item: gpui::Pixels::ZERO,
            });
        };
        let viewport = list.viewport_bounds();
        if viewport.size.height <= gpui::Pixels::ZERO {
            anchor_at_top();
            return;
        }
        let top = list.logical_scroll_top();
        if item < top.item_ix {
            anchor_at_top();
            return;
        }
        if item == top.item_ix {
            if top.offset_in_item > gpui::Pixels::ZERO {
                anchor_at_top();
            }
            return;
        }
        let Some(bounds) = list.bounds_for_item(item) else {
            // Unmeasured row below the current scroll top: top-anchor directly
            // rather than trusting estimated heights across intervening rows.
            anchor_at_top();
            return;
        };
        let pad = kit::RING_OUTSET;
        let usable_height = (viewport.size.height - pad * 2.).max(gpui::Pixels::ZERO);
        if bounds.top() >= viewport.top() && bounds.bottom() + pad * 2. <= viewport.bottom() {
            // Already fully inside the padded viewport: leave scroll position
            // and kit focus-reveal state untouched.
            return;
        }
        if bounds.size.height >= usable_height || bounds.top() < viewport.top() {
            anchor_at_top();
            return;
        }
        // `scroll_to_reveal_item` walks backward by `viewport.size.height` from
        // `item`'s bottom to pick the scroll anchor. Only trust it when every
        // row spanning that trailing viewport window is already measured; if an
        // earlier jump left `item` measured while preceding rows stayed
        // unmeasured, estimated heights could push `item` below the viewport.
        let mut covered = bounds.size.height;
        let mut cursor = item;
        let mut window_measured = true;
        while covered < viewport.size.height && cursor > top.item_ix {
            cursor -= 1;
            match list.bounds_for_item(cursor) {
                Some(prev) => covered += prev.size.height,
                None => {
                    window_measured = false;
                    break;
                }
            }
        }
        if window_measured {
            self.place_transcript().scroll_to_reveal_item(item);
        } else {
            anchor_at_top();
        }
    }

    pub(super) fn reveal_transcript_line(&self, ix: usize) {
        if let Some(row) = self.transcript_row(ix) {
            self.reveal_item(self.transcript_item(row));
        }
    }

    pub(super) fn set_transcript_speaker(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.transcript_speaker == key {
            return;
        }
        self.keep_line_draft(cx);
        self.clear_line_edit(cx);
        self.close_merge(cx);
        self.dismiss_line_naming(window, cx);
        self.pending_focus_segment = self.pending_focus_segment.map(|(id, _)| (id, false));
        self.spelling_review = None;
        self.transcript_speaker = key.to_owned();
        if self.transcript_copy_status == Some(CopyStatus::Visible) {
            self.transcript_copy_status = None;
        }
        self.sync_transcript_rows(None, self.timeline.clone(), window, cx);
        self.prune_hidden_line_clip(cx);
        self.update_find(cx);
        cx.notify();
    }

    pub(super) fn transcript_row_outside(&self, ix: usize) -> bool {
        if self.transcript_list.viewport_bounds().size.height <= gpui::Pixels::ZERO {
            return false;
        }
        let item = self.transcript_item(ix);
        let top = self.transcript_list.logical_scroll_top();
        if top.item_ix == item
            && top.offset_in_item <= gpui::Pixels::ZERO
            && self.transcript_list.item_is_above_viewport(item).is_none()
        {
            return false;
        }
        self.transcript_list.item_is_above_viewport(item) != Some(false)
            || self.transcript_list.item_is_below_viewport(item) != Some(false)
    }

    pub(super) fn active_transcript_row(&self) -> Option<usize> {
        let last = self.transcript_rows.len().checked_sub(1)?;
        Some(
            self.transcript_cursor
                .or(self
                    .playback
                    .current_line
                    .and_then(|ix| self.transcript_row(ix)))
                .unwrap_or(0)
                .min(last),
        )
    }

    pub(super) fn select_transcript_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.unhidden_row(ix, window, cx) {
            self.select_entry(row, window, cx);
        }
    }

    /// The row of a line the user asked for, without a speaker filter that
    /// hides it.
    pub(super) fn unhidden_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        if self.transcript_row(ix).is_none() {
            self.set_transcript_speaker("", window, cx);
        }
        self.transcript_row(ix)
    }

    pub(super) fn select_entry(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.overview.focused_source = None;
        self.transcript_cursor = Some(ix);
        self.reveal_item(self.transcript_item(ix));
        self.transcript_rows[ix].focus(window, cx);
        cx.notify();
    }

    fn focused_entry(&self, window: &Window) -> Option<usize> {
        self.active_transcript_row()
            .filter(|&ix| self.transcript_rows[ix].is_focused(window))
    }

    pub(crate) fn focused_transcript_row(&self, window: &Window) -> Option<usize> {
        match self.transcript_entries[self.focused_entry(window)?] {
            Entry::Line(ix) => Some(ix),
            Entry::Marker(_) => None,
        }
    }

    fn source_in_line<'a>(
        &self,
        line: &TranscriptLine,
        data: &'a MeetingData,
    ) -> Option<&'a broscribe_core::schema::Segment> {
        let (id, _) = self.overview.focused_source.as_ref()?;
        if !line.segment_ids.contains(id) {
            return None;
        }
        data.meeting.segments.get(*data.segment_indices.get(id)?)
    }

    pub(super) fn focused_playback_position(&self, window: &Window) -> Option<f64> {
        match self.transcript_entries[self.focused_entry(window)?] {
            Entry::Line(ix) => {
                let data = self.data.as_ref()?;
                let line = &data.lines[ix];
                Some(
                    self.source_in_line(line, data)
                        .map_or(line.start, |s| s.start),
                )
            }
            Entry::Marker(ix) => Some(self.timeline[ix].at),
        }
    }

    pub(super) fn reveal_find_bar(&self) {
        if self.stacked {
            self.place_transcript().scroll_to(gpui::ListOffset {
                item_ix: 0,
                offset_in_item: gpui::Pixels::ZERO,
            });
        }
    }

    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.spelling_review = None;
        self.set_tab(MeetingTab::Transcript, cx);
        self.find_open = true;
        self.reveal_find_bar();
        self.find_input.read(cx).focus_handle(cx).focus(window, cx);
        self.update_find(cx);
    }

    pub(super) fn schedule_find(&mut self, cx: &mut Context<Self>) {
        if !self.find_open {
            return;
        }
        let timer = cx.background_executor().timer(Duration::from_millis(150));
        self.find_debounce = Some(cx.spawn(async move |view, cx| {
            timer.await;
            view.update(cx, |this, cx| this.update_find(cx)).ok();
        }));
    }

    pub(super) fn update_find(&mut self, cx: &mut Context<Self>) {
        let query = fold_search_text(self.find_input.read(cx).value().trim());
        let same_query = query == self.find_query;
        self.find_query = query;
        let previous = self
            .find_index
            .and_then(|ix| self.find_hits.get(ix))
            .copied();
        self.find_hits.clear();
        if !self.find_query.is_empty()
            && let Some(data) = &self.data
        {
            #[derive(Hash, PartialEq, Eq)]
            struct LabelKey<'a> {
                speaker: Option<broscribe_core::SpeakerId>,
                person_id: Option<&'a broscribe_core::PersonId>,
                line_person: Option<&'a broscribe_core::PersonId>,
                overlapping_speech: bool,
                label: &'a str,
            }
            let locale = i18n::locale(cx);
            // Memoize folded speaker labels per distinct label key so Meeting
            // Find folds each unique speaker once instead of once per line.
            let mut label_matches: HashMap<LabelKey<'_>, bool> = HashMap::new();
            self.find_hits.extend(
                data.lines
                    .iter()
                    .zip(&self.transcript_line_rows)
                    .enumerate()
                    .filter_map(|(ix, (line, row))| {
                        if row.is_none() {
                            return None;
                        }
                        let text_hit = data.folded_line_texts.get(ix).is_some_and(|original| {
                            self.translation
                                .folded_text(ix, original)
                                .contains(&self.find_query)
                                || (self.translation.comparing()
                                    && original.contains(&self.find_query))
                        });
                        if text_hit {
                            return Some(ix);
                        }
                        let key = LabelKey {
                            speaker: line.speaker,
                            person_id: line.person_id.as_ref(),
                            line_person: line.line_person.as_ref(),
                            overlapping_speech: line.overlapping_speech,
                            label: &line.label,
                        };
                        let label_hit = *label_matches.entry(key).or_insert_with(|| {
                            fold_search_text(&line_label_in(locale, data, line))
                                .contains(&self.find_query)
                        });
                        label_hit.then_some(ix)
                    }),
            );
        }
        self.find_index = previous.and_then(|ix| self.find_hits.iter().position(|hit| *hit == ix));
        if self.find_index.is_none() {
            if same_query
                && let Some(prev) = previous
                && !self.find_hits.is_empty()
                && self.find_open
            {
                let index =
                    self.find_hits.partition_point(|hit| *hit < prev) % self.find_hits.len();
                self.select_find_hit(index);
            } else {
                self.step_find(true, cx);
            }
        }
        self.update_replacement(cx);
        cx.notify();
    }

    /// Whether one of the Find bar's fields has the focus.
    pub(super) fn find_focused(&self, window: &Window, cx: &App) -> bool {
        self.find_open
            && [&self.find_input, &self.replace_input]
                .into_iter()
                .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Plans Replace all in the lines Find found. A translation is read-only,
    /// and typed text that isn't saved must keep the line it was typed over:
    /// matches there are only counted.
    pub(super) fn update_replacement(&mut self, cx: &App) {
        self.replacement = Default::default();
        let (find, whole_words) = (&self.find_query, self.replace_whole_words);
        let with = self.replace_input.read(cx).value();
        let Ok(with) = ops::validate_replacement(find, &with) else {
            return;
        };
        let Some(data) = self
            .data
            .as_ref()
            .filter(|data| data.meeting.processing.status == ProcessingStatus::Done)
        else {
            return;
        };
        let count = |text: &str| ops::replacement_matches(text, find, &with, whole_words).len();
        let hits = self.find_hits.iter().map(|&ix| (ix, &data.lines[ix]));
        if self.translation.active() {
            self.replacement.skipped = hits
                .map(|(ix, line)| {
                    if self.translation.comparing() {
                        count(&line.text) + self.translation.translated(ix).map_or(0, count)
                    } else {
                        count(self.translation.text(ix, &line.text))
                    }
                })
                .sum();
            return;
        }
        let open = self.line_edit.as_ref().and_then(|edit| edit.draft(cx));
        let kept = self.state.read(cx).line_drafts(&self.meeting_id);
        let typed: Vec<u32> = kept
            .chain(&open)
            .flat_map(|draft| draft.segment_ids.clone())
            .collect();
        let (unsaved, free): (Vec<_>, Vec<_>) = hits
            .map(|(_, line)| line)
            .partition(|line| line.segment_ids.iter().any(|id| typed.contains(id)));
        self.replacement =
            ops::plan_text_replacement(&data.meeting, free, find, &with, whole_words)
                .unwrap_or_default();
        self.replacement.skipped += unsaved.iter().map(|line| count(&line.text)).sum::<usize>();
    }

    /// Why Replace all has nothing to write.
    pub(super) fn replace_reason(&self, cx: &App) -> Key {
        let with = self.replace_input.read(cx).value();
        let done = |data: &MeetingData| data.meeting.processing.status == ProcessingStatus::Done;
        if !self.data.as_ref().is_some_and(done) {
            Key::MenuReasonMeetingProcessing
        } else if ops::validate_replacement(&self.find_query, &with).is_err() {
            Key::MeetingReplaceRule
        } else {
            Key::MeetingReplaceNone
        }
    }

    /// Writes the counted edits at once, as one Undo step.
    pub(super) fn replace_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Find waits a moment after typing. If the count shown is not for the
        // words now typed, show the new one and write nothing.
        let shown = self.replacement.clone();
        self.update_find(cx);
        let Some(meeting) = self.data.as_ref().map(|data| data.meeting.clone()) else {
            return;
        };
        if shown.edits.is_empty() || shown != self.replacement {
            return;
        }
        let count = shown.replaced as u64;
        let typed = self.replace_input.read(cx).value();
        let Ok(word) = ops::validate_replacement(&self.find_query, &typed) else {
            return;
        };
        if self.spelling_review.is_some() {
            return;
        }
        self.commit_replacements(
            count,
            Some(word),
            move |current| {
                if shown.revision(&meeting)? != shown.revision(current)? {
                    return Err(confirmation::changed());
                }
                Ok(shown.edits)
            },
            window,
            cx,
        );
    }

    /// Both Find and local spellings publish one reversible transcript edit.
    /// Only an explicit Replace all can offer a word for the provider list.
    pub(super) fn commit_replacements(
        &mut self,
        count: u64,
        word: Option<String>,
        prepare: impl FnOnce(&Meeting) -> Result<Vec<ops::SegmentTextEdit>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = &self.data else { return };
        let fence = SpeakerFence::of(&data.meeting);
        let changed = if word.is_some() {
            Key::MeetingReplaceChanged
        } else {
            Key::DictationSpellingChanged
        };
        let id = self.meeting_id.clone();
        let model = self.model_and_thresholds(cx).0;
        self.run_write_then(
            EditTarget::Replace,
            Key::MeetingLineWaitEdit,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    let edits = prepare(&tx.load_meeting(&id)?)?;
                    let (outcome, receipt) =
                        ops::record_review_edit(tx, index, &model, |tx, index| {
                            ops::edit_transcript_text(
                                tx,
                                index,
                                &id,
                                &edits,
                                Some(&fence),
                                Some(&model),
                            )
                        })?;
                    let refresh = broscribe_core::queue::request_vectors(tx, &id, None).err();
                    Ok((outcome, receipt, refresh))
                })
            },
            move |view, result, _, cx| match result {
                Ok((outcome, receipt, refresh)) => {
                    view.remember_identity(
                        EditTarget::Replace,
                        MeetingEditKind::EditTranscript,
                        receipt,
                    );
                    let edit = SavedEdit::Replaced {
                        count,
                        word,
                        suffix: unfinished(&outcome.followup_warnings),
                    };
                    view.finish_vector_refresh(refresh, edit, cx)
                }
                Err(e) if e.code() == confirmation::CHANGED_CODE => Notice::Failure(changed),
                Err(e) => Notice::failed(Key::MeetingFailureSaveText, &e),
            },
        );
    }

    /// The result of Replace all, with an offer to help the next transcription.
    pub(super) fn replace_status(&self, cx: &Context<Self>) -> Option<Div> {
        let status = self.edit_line(&EditTarget::Replace, "meeting-replace-status", cx)?;
        let word = self.replaced_word().filter(|word| {
            let folded = word.to_lowercase();
            let saved = &self.state.read(cx).config().hotwords;
            !saved.iter().any(|w| w.trim().to_lowercase() == folded)
        });
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .px(kit::SPACE_3)
                .py(kit::SPACE_1)
                .child(status)
                .when_some(word, |row, word| {
                    row.child(
                        button(
                            "replace-add-word",
                            i18n::fmt(Key::MeetingReplaceAddWord, &[("word", &word)], cx),
                            true,
                            cx,
                            move |this, window, cx| {
                                this.add_replaced_word(word.clone(), window, cx)
                            },
                        )
                        .ghost()
                        .small(),
                    )
                }),
        )
    }

    /// The correction whose result is shown.
    fn replaced_word(&self) -> Option<String> {
        match self.edit_status.get(&EditTarget::Replace)? {
            Notice::Saved {
                edit: SavedEdit::Replaced { word, .. },
                ..
            } => word.clone(),
            _ => None,
        }
    }

    fn add_replaced_word(&mut self, word: String, window: &mut Window, cx: &mut Context<Self>) {
        let save = crate::views::settings::add_words(&self.state, vec![word.clone()], cx);
        self.detail_focus.focus(window, cx);
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, |this, cx| {
                let notice = match result {
                    Ok(1) => Notice::Done(Key::SettingsSpeechWordSaved),
                    // It was already there, and the offer goes.
                    Ok(_) => return,
                    Err(_) => Notice::Failure(Key::SettingsSpeechWordSaveFailed),
                };
                // Another replacement may have its own result by now.
                if this.replaced_word() == Some(word) {
                    this.edit_status.insert(EditTarget::Replace, notice);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn select_find_hit(&mut self, index: usize) {
        self.find_index = Some(index);
        self.show_match(self.find_hits[index]);
    }

    pub(super) fn show_match(&mut self, ix: usize) {
        self.following_transcript = false;
        self.transcript_cursor = self.transcript_row(ix);
        self.reveal_transcript_line(ix);
    }

    pub(crate) fn step_find(&mut self, next: bool, cx: &mut Context<Self>) {
        if !self.find_open {
            return;
        }
        let len = self.find_hits.len();
        if len > 0 {
            let index = match (self.find_index, next) {
                (Some(index), true) => (index + 1) % len,
                (Some(index), false) => (index + len - 1) % len,
                (None, true) => 0,
                (None, false) => len - 1,
            };
            self.select_find_hit(index);
        }
        cx.notify();
    }

    pub(crate) fn step_find_command(
        &mut self,
        next: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.find_open && self.spelling_review.is_none() && !self.find_hits.is_empty() {
            self.set_tab(MeetingTab::Transcript, cx);
            self.step_find(next, cx);
            if !self.find_focused(window, cx)
                && let Some(ix) = self.active_transcript_row()
            {
                self.select_entry(ix, window, cx);
            }
        }
    }

    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.spelling_review = None;
        self.find_open = false;
        self.find_debounce = None;
        self.find_query.clear();
        self.find_hits.clear();
        self.find_index = None;
        for input in [&self.find_input, &self.replace_input] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.replacement = Default::default();
        self.edit_status.remove(&EditTarget::Replace);
        if let Some(ix) = self.active_transcript_row() {
            self.select_entry(ix, window, cx);
        }
        cx.notify();
    }

    /// Opens the action form with this line's words and its place.
    pub(super) fn new_line_action(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(data) = &self.data else { return };
        let Some(line) = data.lines.get(ix) else {
            return;
        };
        // A turn too long for the form leaves its text to the user.
        let words = Some(line.text.trim())
            .filter(|words| words.chars().count() <= broscribe_core::manual_actions::MAX_TEXT);
        let event = crate::state::AppEvent::NewMeetingAction {
            meeting: data.meeting.id.clone(),
            line: Some(crate::state::ActionDraft {
                text: words.unwrap_or_default().to_owned(),
                start: Some(line.start),
            }),
        };
        self.state.update(cx, |_, cx| cx.emit(event));
    }

    fn copy_line(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(data) = self.data.as_ref()
            && let Some(line) = data.lines.get(ix)
        {
            let name = qualified_label_in(i18n::locale(cx), data, line);
            let words = self.translation.copy_text(ix, &line.text, i18n::locale(cx));
            let text = if name.is_empty() {
                format!("{} {}", format_clock(line.start), words)
            } else {
                format!("{} {name}: {}", format_clock(line.start), words)
            };
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.transcript_copy_status = Some(CopyStatus::Line);
            cx.notify();
        }
    }

    pub(super) fn set_line_clip(&mut self, next: Option<LineClipState>, cx: &mut Context<Self>) {
        self.line_clip_generation += 1;
        self.line_clip = next;
        cx.notify();
    }

    pub(super) fn clear_uncommitted_line_clip(&mut self, cx: &mut Context<Self>) {
        if self.line_clip.is_some() && !self.is_saving_clip() {
            self.set_line_clip(None, cx);
        }
    }

    pub(super) fn prune_hidden_line_clip(&mut self, cx: &mut Context<Self>) {
        if let Some(LineClipState::Confirm { target, .. }) = &self.line_clip
            && !self.clip_target_still_current(target)
        {
            self.set_line_clip(None, cx);
        }
    }

    fn is_saving_clip(&self) -> bool {
        matches!(self.line_clip, Some(LineClipState::Saving { .. }))
    }

    pub(super) fn open_line_clip(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_saving_clip() || self.transcript_row(ix).is_none() {
            return;
        }
        let Some((data, sha256, line)) = (!self.translation.active())
            .then_some(self.data.as_ref())
            .flatten()
            .and_then(|d| match &d.audio {
                AudioSource::Available { sha256, .. } => d.lines.get(ix).map(|l| (d, sha256, l)),
                _ => None,
            })
            .filter(|(_, _, l)| {
                l.start.is_finite() && l.end.is_finite() && l.start >= 0.0 && l.end > l.start
            })
        else {
            return;
        };
        let Some(fingerprints) = data.unique_line_fingerprints(&line.segment_ids) else {
            self.set_line_clip(Some(LineClipState::failed(Key::MeetingClipChanged)), cx);
            return;
        };
        let target = LineClipTarget {
            segment_ids: line.segment_ids.clone(),
            fingerprints,
            recording_sha256: sha256.clone(),
            start: line.start,
            end: line.end,
            suggested_name: suggested_clip_name(&data.meeting, line.start),
        };
        self.set_line_clip(
            Some(LineClipState::Confirm {
                target,
                picking: false,
                error: None,
            }),
            cx,
        );
        self.clip_focus.focus(window, cx);
    }

    fn clip_target_still_current(&self, target: &LineClipTarget) -> bool {
        !self.translation.active()
            && self.data.as_ref().is_some_and(|data| {
                matches!(
                    &data.audio,
                    AudioSource::Available { sha256, .. } if sha256 == &target.recording_sha256
                ) && data.unique_line_fingerprints_match(&target.segment_ids, &target.fingerprints)
                    && data
                        .lines
                        .iter()
                        .position(|line| line.segment_ids == target.segment_ids)
                        .is_some_and(|ix| self.transcript_row(ix).is_some())
            })
    }

    fn restore_line_clip_confirm(
        &mut self,
        target: LineClipTarget,
        error: Option<Key>,
        cx: &mut Context<Self>,
    ) {
        let next = if self.clip_target_still_current(&target) {
            Some(LineClipState::Confirm {
                target,
                picking: false,
                error,
            })
        } else {
            error.map(LineClipState::failed)
        };
        self.set_line_clip(next, cx);
    }

    pub(super) fn choose_line_clip_path(&mut self, cx: &mut Context<Self>) {
        let Some(LineClipState::Confirm {
            target, picking, ..
        }) = self.line_clip.as_ref()
        else {
            return;
        };
        if *picking {
            return;
        }
        let target = target.clone();
        if !self.clip_target_still_current(&target) {
            self.set_line_clip(Some(LineClipState::failed(Key::MeetingClipChanged)), cx);
            return;
        }
        let picked = export::choose_export_path(self.state.read(cx), &target.suggested_name, cx);
        self.line_clip_generation += 1;
        let generation = self.line_clip_generation;
        if let Some(LineClipState::Confirm { picking, error, .. }) = self.line_clip.as_mut() {
            *picking = true;
            *error = None;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let choice = picked.await;
            let _ = this.update(cx, |this, cx| {
                if this.line_clip_generation != generation {
                    return;
                }
                match choice {
                    Ok(Some(path)) => this.start_line_clip_save(target, path, cx),
                    Ok(None) => this.restore_line_clip_confirm(target, None, cx),
                    Err(export::ExportError::NoFolder) => {
                        this.restore_line_clip_confirm(target, Some(Key::ExportNoFolder), cx)
                    }
                    Err(_) => {
                        this.restore_line_clip_confirm(target, Some(Key::ExportSaveDialog), cx)
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn start_line_clip_save(
        &mut self,
        target: LineClipTarget,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.read(cx);
        if !self.clip_target_still_current(&target) {
            self.set_line_clip(Some(LineClipState::failed(Key::MeetingClipChanged)), cx);
            return;
        }
        let retry_error = if !clip_outside_profile(state, &path) {
            Some(Key::MeetingClipOutside)
        } else if path.to_str().is_none() {
            Some(Key::ExportInvalidName)
        } else if path.symlink_metadata().is_ok() {
            Some(Key::MeetingClipExists)
        } else {
            None
        };
        if let Some(key) = retry_error {
            self.set_line_clip(
                Some(LineClipState::Confirm {
                    target,
                    picking: false,
                    error: Some(key),
                }),
                cx,
            );
            return;
        }
        let checks: Vec<_> = target
            .segment_ids
            .iter()
            .zip(&target.fingerprints)
            .map(|(&id, fp)| json!({ "id": id, "fingerprint": fp }))
            .collect();
        let mut spec = json!({
            "out": path.to_str().expect("checked UTF-8"),
            "recording_sha256": target.recording_sha256,
            "expect_segments": checks,
            "cancel_on_stdin_eof": true,
        })
        .to_string();
        spec.push('\n');
        let start = if target.start == 0.0 {
            0.0
        } else {
            target.start
        };
        let (from_arg, to_arg) = (start.to_string(), target.end.to_string());
        let args = [
            "meeting",
            "clip",
            self.meeting_id.as_str(),
            "--from",
            &from_arg,
            "--to",
            &to_arg,
            "--spec-stdin",
        ]
        .map(OsString::from)
        .to_vec();
        let cli = state.cli().clone();
        let data_dir = state.paths().data_dir.clone();
        let library = state.library().root().to_path_buf();
        let cancel = ClipCancel::default();
        self.set_line_clip(
            Some(LineClipState::Saving {
                start,
                end: target.end,
                cancel: cancel.clone(),
                canceling: false,
            }),
            cx,
        );
        let generation = self.line_clip_generation;
        let work = cx.background_executor().spawn(async move {
            let res = cli.run_blocking_cooperative_stdin(&args, spec.as_bytes(), |pipe| {
                cancel.attach(pipe);
            });
            cancel.finish();
            res
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let saved_path = result.as_ref().ok().map(|val| {
                val["path"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| path.clone())
            });
            let _ = this.update(cx, |this, cx| {
                if this.line_clip_generation != generation {
                    return;
                }
                match result {
                    Ok(_) => this.set_line_clip(
                        Some(LineClipState::Saved(saved_path.clone().expect("ok result"))),
                        cx,
                    ),
                    Err(e) => match e.code.as_str() {
                        "cancelled" => this.set_line_clip(
                            Some(LineClipState::Notice(
                                StatusKind::Attention,
                                Key::MeetingClipCanceled,
                            )),
                            cx,
                        ),
                        "recording_changed" | "line_changed" | "not_found" => this.set_line_clip(
                            Some(LineClipState::failed(Key::MeetingClipChanged)),
                            cx,
                        ),
                        "already_exists" => {
                            this.restore_line_clip_confirm(target, Some(Key::MeetingClipExists), cx)
                        }
                        "destination_inside_profile" => this.restore_line_clip_confirm(
                            target,
                            Some(Key::MeetingClipOutside),
                            cx,
                        ),
                        _ => this.set_line_clip(Some(LineClipState::FailedCli(e)), cx),
                    },
                }
            });
            if let Some(saved_path) = saved_path {
                let bg = cx.background_executor().clone();
                if let Some(config) =
                    export::remember_export_dir(data_dir, library, saved_path, bg).await
                {
                    let _ = this.update(cx, |this, cx| {
                        this.state
                            .update(cx, |s, cx| s.apply_saved_config(config, cx));
                    });
                }
            }
        })
        .detach();
    }

    pub(super) fn cancel_line_clip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(LineClipState::Saving {
            cancel, canceling, ..
        }) = self.line_clip.as_mut()
        {
            if !*canceling {
                *canceling = true;
                cancel.request();
                cx.notify();
            }
            return;
        }
        if self.line_clip.is_none() {
            return;
        }
        self.set_line_clip(None, cx);
        if let Some(row) = self.active_transcript_row() {
            self.select_entry(row, window, cx);
        } else {
            self.detail_focus.focus(window, cx);
        }
    }

    pub(super) fn line_clip_panel(&self, cx: &Context<Self>) -> Option<Stateful<Div>> {
        let state = self.line_clip.as_ref()?;
        let locale = i18n::locale(cx);
        let range = |k, s, e| {
            let (from, to) = format_clip_bounds(s, e);
            i18n::fmt_in(locale, k, &[("from", &from), ("to", &to)])
        };
        let (dismiss_id, dismiss_key, dismiss_enabled) = match state {
            LineClipState::Saving { canceling, .. } => {
                ("line-clip-cancel", Key::CommonCancel, !*canceling)
            }
            LineClipState::Confirm { .. } => ("line-clip-cancel", Key::CommonCancel, true),
            _ => ("line-clip-dismiss", Key::CommonDismiss, true),
        };
        let (kind, text, action) = match state {
            LineClipState::Confirm {
                target,
                picking,
                error,
            } => {
                let label = i18n::t_in(locale, Key::MeetingClipChoose);
                let btn = kit::button("line-clip-choose", label, !*picking, cx, |this, _, cx| {
                    this.choose_line_clip_path(cx)
                })
                .map(|b| kit::primary(b, *picking, cx))
                .small()
                .into_any_element();
                let (kind, text) = match error {
                    Some(key) => (StatusKind::Failed, i18n::t_in(locale, *key).to_owned()),
                    None => (
                        StatusKind::Info,
                        range(Key::MeetingClipConfirm, target.start, target.end),
                    ),
                };
                (kind, text, Some(btn))
            }
            LineClipState::Saving { start, end, .. } => (
                StatusKind::Pending,
                range(Key::MeetingClipSaving, *start, *end),
                None,
            ),
            LineClipState::Saved(path) => {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                let reveal_path = path.clone();
                let btn = Button::new("line-clip-reveal")
                    .label(i18n::reveal_label(NativePlatform::host_platform(), cx))
                    .ghost()
                    .small()
                    .on_click(move |_, _, cx| export::reveal_file(&reveal_path, cx))
                    .into_any_element();
                (
                    StatusKind::Done,
                    i18n::fmt_in(locale, Key::MeetingClipSaved, &[("file", &file)]),
                    Some(btn),
                )
            }
            LineClipState::Notice(kind, key) => (*kind, i18n::t_in(locale, *key).to_owned(), None),
            LineClipState::FailedCli(err) => (
                StatusKind::Failed,
                crate::jobs::failure_text(
                    i18n::t_in(locale, Key::MeetingClipFailed),
                    &err.user_text_in(locale),
                    "",
                ),
                None,
            ),
        };
        let dismiss = button(
            dismiss_id,
            i18n::t_in(locale, dismiss_key),
            dismiss_enabled,
            cx,
            Self::cancel_line_clip,
        );
        Some(
            div()
                .id("line-clip-panel")
                .role(Role::Group)
                .aria_label(i18n::t_in(locale, Key::MeetingLineSaveClip))
                .track_focus(&self.clip_focus)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .px(kit::SPACE_3)
                .py(kit::SPACE_2)
                .child(kit::status_line("line-clip-status", kind, text, cx))
                .children(action)
                .child(dismiss.ghost().small()),
        )
    }

    fn format_transcript_lines(
        &self,
        data: &MeetingData,
        indices: impl Iterator<Item = usize>,
        locale: Locale,
    ) -> String {
        indices
            .filter_map(|ix| data.lines.get(ix).map(|line| (ix, line)))
            .map(|(ix, line)| {
                transcript::format_line(
                    line.start,
                    &qualified_label_in(locale, data, line),
                    &self.translation.copy_text(ix, &line.text, locale),
                    NameStyle::Raw,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn copy_visible_lines(&mut self, cx: &mut Context<Self>) {
        if self.transcript_speaker.is_empty() {
            return;
        }
        let Some(data) = self.data.as_ref() else {
            return;
        };
        let text = self.format_transcript_lines(
            data,
            self.transcript_entries
                .iter()
                .filter_map(|entry| match *entry {
                    Entry::Line(ix) => Some(ix),
                    Entry::Marker(_) => None,
                }),
            i18n::locale(cx),
        );
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.transcript_copy_status = Some(CopyStatus::Visible);
        cx.notify();
    }

    pub(crate) fn copy_transcript(&mut self, cx: &mut Context<Self>) {
        if let Some(data) = self.data.as_ref().filter(|data| !data.lines.is_empty()) {
            if self.translation.active() {
                let text =
                    self.format_transcript_lines(data, 0..data.lines.len(), i18n::locale(cx));
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.transcript_copy_status = Some(CopyStatus::Transcript);
                cx.notify();
                return;
            }
            // Keep the plain export's turn boundaries, including overlap and line corrections.
            let locale = i18n::locale(cx);
            let attribution = ops::effective_attribution(&data.meeting);
            let text =
                broscribe_core::render::transcript_turns(&data.meeting, &attribution, &data.people)
                    .into_iter()
                    .map(|turn| {
                        let label = if !data.meeting.import_kind.is_meeting() {
                            String::new()
                        } else if let Some(id) = turn
                            .speaker
                            .filter(|_| turn.person_id.is_none() && !turn.overlapping_speech)
                        {
                            unnamed_voice_in(locale, &data.meeting, id)
                        } else if turn.speaker.is_none()
                            && turn.person_id.is_none()
                            && !turn.overlapping_speech
                        {
                            i18n::t_in(locale, Key::MeetingVoiceUnknown).to_owned()
                        } else {
                            let name = if turn.overlapping_speech
                                && turn.name == transcript::OVERLAP_LABEL
                            {
                                None
                            } else {
                                turn.person_id
                                    .as_ref()
                                    .and_then(|id| person_name_in(locale, &data.people, id))
                            };
                            // Just like the plain export, sanitize the name before
                            // appending the overlap marker, never the line's words.
                            let plain = NameStyle::Plain.apply(name.unwrap_or(&turn.name));
                            if !turn.overlapping_speech {
                                plain
                            } else if plain == transcript::OVERLAP_LABEL {
                                i18n::t_in(locale, Key::MeetingVoiceOverlap).to_owned()
                            } else {
                                format!(
                                    "{} ({})",
                                    plain,
                                    i18n::t_in(locale, Key::MeetingVoiceOverlap)
                                )
                            }
                        };
                        transcript::format_line(turn.start, &label, &turn.text, NameStyle::Raw)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.transcript_copy_status = Some(CopyStatus::Transcript);
            cx.notify();
        }
    }

    pub(super) fn transcript_tools(&self, cx: &Context<Self>) -> Stateful<Div> {
        let meeting = self
            .data
            .as_ref()
            .filter(|d| d.meeting.import_kind.is_meeting());
        let lines = meeting.map_or(&[][..], |data| data.lines.as_slice());
        let locale = i18n::locale(cx);
        let speaker = i18n::t_in(locale, Key::MeetingTranscriptSpeaker);
        let mut options =
            Vec::with_capacity(1 + meeting.map_or(0, |data| data.transcript_speaker_keys.len()));
        options.push(OptionItem::new(
            "",
            i18n::t_in(locale, Key::ActionsEveryone),
        ));
        let mut selected_label = None;
        if let Some(data) = meeting {
            for (key, line_ix) in &data.transcript_speaker_keys {
                let Some(line) = data.lines.get(*line_ix) else {
                    continue;
                };
                let label = line_label_in(locale, data, line);
                if key == &self.transcript_speaker {
                    selected_label = Some(label.clone());
                }
                options.push(OptionItem::new(key.clone(), label));
            }
        }
        div()
            .id("transcript-tools")
            .debug_selector(|| "transcript-tools".into())
            .role(Role::Toolbar)
            .aria_label(i18n::t_in(locale, Key::MeetingTranscriptTools))
            .key_context("FindBar MeetingControls")
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(kit::SPACE_3)
            .gap_y(kit::SPACE_2)
            .px(kit::SPACE_3)
            .py(kit::SPACE_2)
            .when(!self.find_open, |el| {
                el.child(kit::design_button(
                    "find-transcript-open",
                    i18n::t_in(locale, Key::MeetingTranscriptFind),
                    kit::ActionStyle {
                        size: kit::ActionSize::Small,
                        before: Some(crate::ui::icons::SEARCH),
                        ..Default::default()
                    },
                    cx,
                    Self::open_find,
                ))
            })
            .when(meeting.is_some() && !self.translation.active(), |tools| {
                tools
                    .child(
                        button(
                            "review-passages",
                            i18n::t_in(locale, Key::MeetingPassagesTitle),
                            true,
                            cx,
                            Self::present_passages,
                        )
                        .small(),
                    )
                    .child(
                        button(
                            "ask-interval",
                            i18n::t_in(locale, Key::MeetingAskOpen),
                            true,
                            cx,
                            Self::present_question,
                        )
                        .small(),
                    )
            })
            .when(meeting.is_some(), |tools| {
                tools.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(kit::SPACE_1)
                        .max_w_full()
                        .child(
                            text_line("transcript-speaker-label", Role::Label, speaker)
                                .text_role(TextRole::Caption)
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div().w(rems(11.)).min_w_0().child(
                                Picker::new(
                                    "transcript-speaker-filter",
                                    speaker,
                                    options,
                                    &self.transcript_speaker,
                                    cx,
                                    Self::set_transcript_speaker,
                                )
                                .compact(),
                            ),
                        ),
                )
            })
            .when_some(
                self.data.as_ref().filter(|data| {
                    !data.lines.is_empty()
                        && data.meeting.processing.status == ProcessingStatus::Done
                }),
                |tools, data| tools.child(self.language_picker(data, cx)),
            )
            .when_some(selected_label.as_deref(), |tools, label| {
                let count = self
                    .transcript_line_rows
                    .iter()
                    .filter(|row| row.is_some())
                    .count();
                tools
                    .child(kit::status_line(
                        "transcript-speaker-status",
                        StatusKind::Info,
                        i18n::fmt_plural_in(
                            locale,
                            i18n::PluralKey::MeetingTranscriptShown,
                            lines.len() as u64,
                            &[("shown", &integer_in(locale, count)), ("speaker", label)],
                        ),
                        cx,
                    ))
                    .when(count > 0, |tools| {
                        tools.child(
                            button(
                                "transcript-copy-visible",
                                i18n::t_in(locale, Key::MeetingTranscriptCopyVisible),
                                true,
                                cx,
                                |this, _, cx| this.copy_visible_lines(cx),
                            )
                            .ghost()
                            .small(),
                        )
                    })
                    .child(
                        button(
                            "transcript-show-all",
                            i18n::t_in(locale, Key::MeetingTranscriptShowAll),
                            true,
                            cx,
                            |this, window, cx| {
                                this.set_transcript_speaker("", window, cx);
                            },
                        )
                        .ghost()
                        .small(),
                    )
            })
            // The tab list has a single Tab stop. Keep the direct keyboard
            // jump from a long transcript to its summary controls.
            .when(self.stacked, |tools| {
                tools.child(
                    button(
                        "show-meeting-about",
                        self.about_label(cx),
                        true,
                        cx,
                        |this, window, cx| {
                            this.focus_about(super::about::Section::Summary, window, cx);
                        },
                    )
                    .small()
                    .ghost(),
                )
            })
            .when(self.find_open && self.spelling_review.is_none(), |el| {
                let status = self
                    .find_index
                    .map(|ix| {
                        i18n::fmt_in(
                            locale,
                            Key::ReviewSampleAt,
                            &[
                                ("i", &integer_in(locale, ix + 1)),
                                ("total", &integer_in(locale, self.find_hits.len())),
                            ],
                        )
                    })
                    .or_else(|| {
                        (!self.find_query.is_empty())
                            .then(|| i18n::t_in(locale, Key::SelectNoMatches).to_owned())
                    });
                el.child(
                    div().w(rems(15.)).max_w_full().child(
                        Input::new(&self.find_input)
                            .prefix(crate::ui::icons::icon(crate::ui::icons::SEARCH))
                            .cleanable(true)
                            .aria_label(i18n::t_in(locale, Key::MeetingTranscriptFindInTranscript)),
                    ),
                )
                .children(
                    transcript_find_buttons("find-transcript-step", self.find_hits.is_empty(), cx)
                        .map(|(next, button)| {
                            button.on_click(
                                cx.listener(move |this, _, _, cx| this.step_find(next, cx)),
                            )
                        }),
                )
                .child(
                    Button::new("find-transcript-close")
                        .icon(crate::ui::icons::DISMISS)
                        .accessibility_label(i18n::t_in(locale, Key::MeetingFindClose))
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                )
                .children(status.map(|text| {
                    kit::status_line("find-transcript-status", StatusKind::Info, text, cx)
                }))
                .child(
                    div().w(rems(15.)).max_w_full().child(
                        Input::new(&self.replace_input)
                            .cleanable(true)
                            .aria_label(i18n::t_in(locale, Key::MeetingReplaceWith)),
                    ),
                )
                .child(
                    kit::Checkbox::new("replace-whole-words")
                        .label(i18n::t_in(locale, Key::MeetingReplaceWholeWords))
                        .checked(self.replace_whole_words)
                        .on_change(cx.listener(|this, checked, _, cx| {
                            this.replace_whole_words = *checked;
                            this.update_replacement(cx);
                            cx.notify();
                        })),
                )
                .child(kit::disable_with_reason(
                    button(
                        "replace-all",
                        i18n::fmt_in(
                            locale,
                            Key::MeetingReplaceAll,
                            &[("count", &integer_in(locale, self.replacement.replaced))],
                        ),
                        true,
                        cx,
                        Self::replace_all,
                    )
                    .small(),
                    self.replacement.replaced == 0,
                    i18n::t_in(locale, self.replace_reason(cx)),
                    cx,
                ))
                .child(kit::disable_with_reason(
                    button(
                        "transcript-spellings",
                        i18n::t_in(locale, Key::DictationSpellingReview),
                        true,
                        cx,
                        Self::review_spellings,
                    )
                    .ghost()
                    .small(),
                    !self.can_review_spellings(cx),
                    i18n::t_in(locale, Key::DictationSpellingUnavailable),
                    cx,
                ))
                .when(self.replacement.skipped > 0, |el| {
                    let skipped = i18n::plural_in(
                        locale,
                        i18n::PluralKey::MeetingReplaceSkipped,
                        self.replacement.skipped as u64,
                    );
                    el.child(kit::status_line(
                        "replace-skipped",
                        StatusKind::Info,
                        skipped,
                        cx,
                    ))
                })
            })
            .when(
                !self.find_open && selected_label.is_none() && !lines.is_empty(),
                |tools| {
                    tools.child(
                        text_line(
                            "transcript-line-count",
                            Role::Label,
                            i18n::plural_in(
                                locale,
                                i18n::PluralKey::MeetingTranscriptLines,
                                lines.len() as u64,
                            ),
                        )
                        .ml_auto()
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                    )
                },
            )
    }

    fn on_transcript_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self.focused_entry(window) else {
            return;
        };
        if event.keystroke.modifiers.modified() {
            return;
        }
        let last = self.transcript_rows.len() - 1;
        let next = match event.keystroke.key.as_str() {
            "up" => current.saturating_sub(1),
            "down" => (current + 1).min(last),
            "home" => 0,
            "end" => last,
            "pageup" | "pagedown" => {
                let top = self.transcript_scroll_top().item_ix;
                let end = (top..=last)
                    .find(|&ix| {
                        self.transcript_list
                            .item_is_below_viewport(self.transcript_item(ix))
                            != Some(false)
                    })
                    .unwrap_or(last + 1);
                let page = end.saturating_sub(top).max(1);
                if event.keystroke.key == "pageup" {
                    current.saturating_sub(page)
                } else {
                    (current + page).min(last)
                }
            }
            _ => return,
        };
        self.following_transcript = self
            .playback
            .current_line
            .and_then(|ix| self.transcript_row(ix))
            == Some(next);
        self.select_entry(next, window, cx);
        cx.stop_propagation();
    }

    fn play_transcript_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(start) = self
            .data
            .as_ref()
            .and_then(|data| data.lines.get(ix))
            .map(|line| line.start)
        {
            self.select_transcript_row(ix, window, cx);
            self.play_from(start, window, cx);
        }
    }

    pub(super) fn open_transcript_menu(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.translation.active() {
            return;
        }
        let Some(data) = &self.data else { return };
        let Some(line) = data.lines.get(ix) else {
            return;
        };
        let can_play = !matches!(self.playable(), Playable::Nothing);
        let can_save_clip = matches!(data.audio, AudioSource::Available { .. })
            && line.start.is_finite()
            && line.end.is_finite()
            && line.start >= 0.0
            && line.end > line.start;
        let saving_clip = self.is_saving_clip();
        let can_edit_meeting = self.finished();
        let has_speakers = data.meeting.import_kind.is_meeting();
        let can_split = has_speakers
            && can_edit_meeting
            && !line.overlapping_speech
            && data
                .line_segment_indices(&line.segment_ids)
                .is_some_and(|indices| ops::line_word_slots_at(&data.meeting, &indices).len() >= 2);
        let can_merge = self.can_merge_lines(data, ix);
        let line_edited = line.edited;
        let can_add_action =
            self.busy.is_none() && data.meeting.processing.status != ProcessingStatus::Provisional;
        let speaker = line.speaker;
        let name_label = speaker.map(|speaker| {
            if data.speakers.iter().any(|row| {
                row.id == speaker
                    && !matches!(row.assignment, Assignment::None | Assignment::Suggested)
            }) {
                i18n::t(Key::MeetingVoiceChange, cx)
            } else {
                i18n::t(Key::MeetingLineNameSpeaker, cx)
            }
        });
        let speaker_label = line_label_in(i18n::locale(cx), data, line);
        let speaker_filter = i18n::fmt(Key::MeetingVoiceFilter, &[("speaker", &speaker_label)], cx);
        let shown_line = std::rc::Rc::new(line.clone());
        let fence = SpeakerFence::of(&data.meeting);
        let start = line.start;
        let clear = line_restore_label(line, cx);
        self.select_transcript_row(ix, window, cx);
        self.following_transcript = false;
        let Some(row) = self.transcript_row(ix) else {
            return;
        };
        let viewport = self.transcript_list.viewport_bounds();
        let position = self
            .transcript_list
            .bounds_for_item(self.transcript_item(row))
            .map_or_else(
                || viewport.origin,
                |bounds| {
                    gpui::point(
                        bounds.left(),
                        bounds.bottom().clamp(viewport.top(), viewport.bottom()),
                    )
                },
            );
        let view = cx.weak_entity();
        let command =
            |label: SharedString, run: fn(&mut Self, usize, &mut Window, &mut Context<Self>)| {
                let view = view.clone();
                let shown_line = shown_line.clone();
                let fence = fence.clone();
                kit::MenuItem::new(label).on_click(move |window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.transcript_visible()
                            && !this.translation.active()
                            && (!this.embedded || this.on_current_meeting(cx))
                            && this.shown_fence().as_ref() == Some(&fence)
                            && this.data.as_ref().and_then(|data| data.lines.get(ix))
                                == Some(shown_line.as_ref())
                        {
                            run(this, ix, window, cx);
                        }
                    });
                })
            };
        let focus = self.transcript_rows[row].clone();
        // Named for its line, as the design's line menu is.
        let locale = i18n::locale(cx);
        let name = i18n::fmt(Key::MeetingLineMenu, &[("time", &format_clock(start))], cx);
        self.transcript_menu = Some(kit::RowPopup::open(
            position,
            &focus,
            name,
            window,
            cx,
            |menu| {
                menu.width(gpui::rems(17.))
                    .when(can_play, |menu| {
                        menu.item(
                            command(
                                i18n::t_in(locale, Key::MeetingLinePlayHere).into(),
                                Self::play_transcript_row,
                            )
                            .icon(IconName::Play)
                            .shortcut_for(PlayTranscriptLine),
                        )
                    })
                    .when_some(name_label, |menu, label| {
                        menu.item(
                            command(label.into(), |this, ix, window, cx| {
                                this.open_line_naming(
                                    ix,
                                    Some(NamingScope::SpeakerLines),
                                    window,
                                    cx,
                                )
                            })
                            .icon(IconName::User)
                            .shortcut_for(NameTranscriptLine),
                        )
                    })
                    .when(has_speakers, |menu| {
                        menu.item(
                            command(
                                i18n::t_in(locale, Key::MeetingLineNameOnly).into(),
                                |this, ix, window, cx| {
                                    this.open_line_naming(
                                        ix,
                                        Some(NamingScope::ThisLine),
                                        window,
                                        cx,
                                    )
                                },
                            )
                            .icon(IconName::Pencil),
                        )
                    })
                    .when_some(clear, |menu, label| {
                        menu.item(command(label, Self::clear_line).icon(IconName::Undo))
                    })
                    .when(can_edit_meeting, |menu| {
                        menu.separator()
                            .item(
                                command(
                                    i18n::t_in(locale, Key::MeetingLineMenuEdit).into(),
                                    Self::open_transcript_text_edit,
                                )
                                .icon(IconName::Pencil)
                                .shortcut_for(EditTranscriptLine),
                            )
                            .when(line_edited, |menu| {
                                menu.item(
                                    command(
                                        i18n::t_in(locale, Key::MeetingLineMenuRestore).into(),
                                        Self::restore_transcript_line_text,
                                    )
                                    .icon(IconName::Undo),
                                )
                            })
                            .when(can_merge, |menu| {
                                menu.item(command(
                                    i18n::t_in(locale, Key::MeetingMergeTitle).into(),
                                    Self::preview_merge,
                                ))
                            })
                            .when(can_split, |menu| {
                                menu.item(
                                    command(
                                        i18n::t_in(locale, Key::MeetingLineMenuSplit).into(),
                                        Self::open_transcript_split_edit,
                                    )
                                    .icon(IconName::Users)
                                    .shortcut_for(SplitTranscriptLine),
                                )
                            })
                    })
                    .separator()
                    .when(can_add_action, |menu| {
                        menu.item(
                            command(
                                i18n::t_in(locale, Key::MeetingLineAction).into(),
                                |this, ix, _, cx| this.new_line_action(ix, cx),
                            )
                            .icon(crate::ui::icons::ADD),
                        )
                    })
                    .item(
                        command(
                            i18n::t_in(locale, Key::ShortcutsLabelAddBookmark).into(),
                            Self::bookmark_line,
                        )
                        .icon(IconName::Bookmark)
                        .shortcut_for(BookmarkTranscriptLine)
                        .disabled(!can_edit_meeting)
                        .when(!can_edit_meeting, |item| {
                            item.detail(i18n::t_in(locale, Key::ActionsMeetingBusy))
                        }),
                    )
                    .when(has_speakers, |menu| {
                        menu.item(
                            command(speaker_filter.into(), |this, ix, window, cx| {
                                let key = line_speaker_key(&this.data.as_ref().unwrap().lines[ix]);
                                this.set_transcript_speaker(&key, window, cx);
                            })
                            .icon(IconName::ListFilter),
                        )
                    })
                    .item(
                        command(
                            i18n::t_in(locale, Key::MeetingLineCopy).into(),
                            |this, ix, _, cx| this.copy_line(ix, cx),
                        )
                        .icon(IconName::Copy)
                        .shortcut_for(gpui::component::input::Copy),
                    )
                    .when(can_save_clip, |menu| {
                        menu.item(
                            command(
                                i18n::t_in(locale, Key::MeetingLineSaveClip).into(),
                                Self::open_line_clip,
                            )
                            .icon(IconName::Download)
                            .disabled(saving_clip)
                            .when(saving_clip, |item| {
                                item.detail(i18n::t_in(locale, Key::MenuReasonMeetingBusy))
                            }),
                        )
                    })
            },
            |this, _, cx| {
                this.transcript_menu = None;
                cx.notify();
            },
        ));
        cx.notify();
    }

    pub(super) fn dismiss_line_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let line_open = self
            .naming
            .as_ref()
            .is_some_and(|session| session.line().is_some());
        self.end_naming(cx);
        if line_open && let Some(ix) = self.active_transcript_row() {
            self.select_entry(ix, window, cx);
            // An outside press can focus the surface behind the popup while
            // the same event is still being dispatched.
            let view = cx.weak_entity();
            let generation = self.naming_generation;
            window.defer(cx, move |window, cx| {
                if let Some(view) = view.upgrade() {
                    let view = view.read(cx);
                    if view.transcript_visible()
                        && view.naming_generation == generation
                        && view.active_transcript_row() == Some(ix)
                        && view.state.read(cx).route().selected_meeting() == Some(&view.meeting_id)
                    {
                        let focus = view.transcript_rows[ix].clone();
                        focus.focus(window, cx);
                    }
                }
            });
        }
    }

    fn line_naming_panel(
        &self,
        ix: usize,
        line: &TranscriptLine,
        session: &NamingSession,
        cx: &Context<Self>,
    ) -> AnyElement {
        let locale = i18n::locale(cx);
        let scope = self.naming_scope();
        let mut group = kit::ChoiceGroup::new(
            kit::choice_row(),
            ("line-scope", ix),
            i18n::t(Key::MeetingVoiceScope, cx),
        );
        if let Some(speaker) = session.speaker() {
            let label = i18n::fmt_in(
                locale,
                Key::ReviewAllLines,
                &[("voice", &voice_label_in(locale, speaker))],
            );
            group = group.option(kit::radio_option(
                ("scope-speaker", ix),
                label,
                scope == Some(NamingScope::SpeakerLines),
                true,
                cx,
                |this, _, cx| this.set_naming_scope(NamingScope::SpeakerLines, cx),
            ));
        }
        group = group.option(kit::radio_option(
            ("scope-line", ix),
            i18n::t_in(locale, Key::MeetingVoiceThisLine),
            scope == Some(NamingScope::ThisLine),
            true,
            cx,
            |this, _, cx| this.set_naming_scope(NamingScope::ThisLine, cx),
        ));
        let body = kit::scroll_y("line-naming-content")
            .debug_selector(|| "line-naming-content".into())
            .w_full()
            .max_w(rems(24.))
            .max_h(rems(26.))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(crate::ui::heading(
                        ("line-naming-heading", ix),
                        i18n::fmt(
                            Key::MeetingVoiceWhoAt,
                            &[("time", &format_clock(line.start))],
                            cx,
                        ),
                    ))
                    .child(kit::focus_target(
                        button(
                            "person-picker-cancel",
                            i18n::t(Key::CommonCancel, cx),
                            true,
                            cx,
                            |this, window, cx| this.dismiss_line_naming(window, cx),
                        )
                        .small()
                        .ghost()
                        .accessibility_label(i18n::t(Key::ReviewPickerCancelName, cx)),
                    )),
            )
            .child(group)
            .children(session.speaker().map(|speaker| {
                text_line(
                    ("line-voice-note", ix),
                    Role::Note,
                    i18n::fmt_in(
                        locale,
                        Key::MeetingVoiceClosest,
                        &[("voice", &voice_label_in(locale, speaker))],
                    ),
                )
                .text_role(TextRole::Caption)
            }))
            .children(line_restore_label(line, cx).map(|label| {
                button(
                    ("line-clear", ix),
                    label,
                    true,
                    cx,
                    move |this, window, cx| this.clear_line(ix, window, cx),
                )
                .small()
            }))
            .child(session.picker.clone())
            .children(self.line_refusal(ix, line, cx));
        body.p(kit::SPACE_3)
            .bg(cx.theme().muted)
            .rounded(kit::RADIUS_INSET)
            .into_any_element()
    }

    fn line_refusal(
        &self,
        ix: usize,
        line: &TranscriptLine,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.bookmark_dialog.is_some() {
            return None;
        }
        let target = EditTarget::Line(line.segment_ids.clone());
        let status = self.naming_edit_line(target.clone(), ("line-edit-status", ix), cx)?;
        let Some(pair) = self.offered_spelling(&target).cloned() else {
            return Some(status);
        };
        let label = i18n::fmt(
            Key::DictationSpellingRemember,
            &[("heard", &pair.heard), ("written", &pair.written)],
            cx,
        );
        Some(
            kit::stack()
                .items_start()
                .child(status)
                .child(kit::text_action(
                    ("line-remember-spelling", ix),
                    label,
                    cx,
                    move |this, window, cx| {
                        if this.offered_spelling(&target) == Some(&pair) {
                            this.detail_focus.focus(window, cx);
                            this.remember_spelling(target.clone(), pair.clone(), cx);
                        }
                    },
                ))
                .into_any_element(),
        )
    }

    fn offered_spelling(&self, target: &EditTarget) -> Option<&Spelling> {
        if self.busy.is_some()
            || self.last_edit.as_ref() != Some(target)
            || self.spelling_saves.contains(target)
        {
            return None;
        }
        match self.edit_status.get(target)? {
            Notice::Saved {
                edit: SavedEdit::Corrected(pair),
                ..
            } => Some(pair),
            _ => None,
        }
    }

    fn remember_spelling(&mut self, target: EditTarget, pair: Spelling, cx: &mut Context<Self>) {
        if !self.spelling_saves.insert(target.clone()) {
            return;
        }
        let store = DictationStore::new(&self.state.read(cx).paths().data_dir);
        let save = cx.background_spawn(async move { store.set_spelling(&pair, true) });
        self.edit_status
            .insert(target.clone(), Notice::Done(Key::ReviewSaving));
        if let EditTarget::Line(ids) = &target {
            self.remeasure_transcript_line(ids);
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, |view, cx| {
                view.spelling_saves.remove(&target);
                if view.edit_status.get(&target) != Some(&Notice::Done(Key::ReviewSaving)) {
                    if let EditTarget::Line(ids) = &target {
                        view.remeasure_transcript_line(ids);
                    }
                    cx.notify();
                    return;
                }
                let notice = match result {
                    Ok(_) => Notice::Done(Key::DictationSpellingSaved),
                    Err(e) if e.code() == "spelling_conflict" => {
                        Notice::Failure(Key::DictationSpellingConflict)
                    }
                    Err(e) if e.code() == "spelling_limit" => {
                        Notice::Failure(Key::DictationSpellingLimit)
                    }
                    Err(_) => Notice::Failure(Key::DictationSpellingFailed),
                };
                view.edit_status.insert(target.clone(), notice);
                if let EditTarget::Line(ids) = target {
                    view.remeasure_transcript_line(&ids);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn overview_timeline(&self, cx: &Context<Self>) -> Option<Div> {
        let status = self.edit_line(&EditTarget::Bookmarks, "bookmarks-status", cx);
        let busy = !self.finished();
        (!self.timeline.is_empty() || status.is_some()).then(|| {
            let list = div()
                .id("overview-timeline")
                .flex()
                .flex_col()
                .gap_2()
                .role(Role::List)
                .aria_label(i18n::t(Key::MeetingAboutTimeline, cx))
                .children(self.timeline.iter().enumerate().map(|(index, marker)| {
                    let at = marker.at;
                    let locale = i18n::locale(cx);
                    let kind = i18n::t_in(locale, marker.kind);
                    let spoken = spoken_position_in(locale, at);
                    let stamp = format_clock(at);
                    let name = marker.label(locale, spoken.clone());
                    let action = |button: Button, icon, verb| {
                        let verb = i18n::t_in(locale, verb);
                        let name = format!("{verb} · {name}");
                        let button = button.icon(icon).ghost().small().tooltip(verb);
                        button.accessibility_label(name)
                    };
                    let show = button(("marker-show", index), "", true, cx, move |this, w, cx| {
                        this.show_marker(index, w, cx);
                    });
                    let remove = (!marker.is_note()).then(|| {
                        let mark = ops::bookmark(at, marker.text.as_deref());
                        let trash = button(
                            ("marker-remove", index),
                            "",
                            true,
                            cx,
                            move |this, w, cx| {
                                this.edit_bookmark(EditTarget::Bookmarks, mark.clone(), w, cx);
                            },
                        );
                        let remove = action(trash, IconName::Trash, Key::PanelControlsRemove);
                        let reason = i18n::t_in(locale, Key::ActionsMeetingBusy);
                        kit::disable_with_reason(remove, busy, reason, cx)
                    });
                    let time = if matches!(self.playable(), Playable::Nothing) {
                        div()
                            .text_role(TextRole::Caption)
                            .child(stamp)
                            .into_any_element()
                    } else {
                        kit::text_action(
                            ("overview-marker", index),
                            stamp.clone(),
                            cx,
                            move |this, window, cx| {
                                this.play_from(at, window, cx);
                            },
                        )
                        .accessibility_label(i18n::fmt(
                            Key::MeetingLinePlayMarker,
                            &[
                                ("time", &stamp),
                                ("kind", kind),
                                (
                                    "text",
                                    &marker
                                        .text
                                        .as_deref()
                                        .filter(|text| !text.is_empty())
                                        .map_or_else(String::new, |text| format!(" · {text}")),
                                ),
                            ],
                            cx,
                        ))
                        .tooltip(i18n::fmt(
                            Key::MeetingLinePlayFrom,
                            &[("time", &spoken)],
                            cx,
                        ))
                        .into_any_element()
                    };
                    div()
                        .id(("about-marker-row", index))
                        .role(Role::ListItem)
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(kit::SPACE_2)
                        .child(kit::glyph(marker.icon, cx.theme().muted_foreground))
                        .child(
                            div()
                                .id(("about-marker", index))
                                .debug_selector(move || format!("about-marker-{index}"))
                                .spoken(Role::Note, name.clone())
                                .flex_grow(1.)
                                .text_role(TextRole::Caption)
                                .text_color(cx.theme().muted_foreground)
                                .child(kind),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .ml_auto()
                                .child(time)
                                .child(action(
                                    show,
                                    IconName::List,
                                    Key::MeetingVoiceShowTranscript,
                                ))
                                .children(remove),
                        )
                        // Its own line: a label can be as long as a sentence.
                        .children(marker.text.as_ref().map(|text| {
                            let text = div().text_role(TextRole::Body).child(text.clone());
                            text.w_full().pl(kit::SPACE_6)
                        }))
                }));
            kit::stack().items_stretch().child(list).children(status)
        })
    }

    fn finished(&self) -> bool {
        self.data
            .as_ref()
            .is_some_and(|data| data.meeting.processing.status == ProcessingStatus::Done)
    }

    /// Shows the marker's own row, whatever else is at that time. Never plays.
    fn show_marker(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let marker = Entry::Marker(index);
        if let Some(row) = self.transcript_entries.iter().position(|e| *e == marker) {
            self.set_tab(MeetingTab::Transcript, cx);
            self.following_transcript = false;
            self.select_entry(row, window, cx);
        }
    }

    /// Asks for the optional label of a bookmark at this line. The dialog
    /// keeps the text, and cannot be left, until its save has ended.
    pub(super) fn bookmark_line(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let editing = self.line_edit.is_some();
        let open = self.dialog_open() || window.has_active_dialog(cx);
        if open || editing || self.translation.active() || !self.finished() {
            return;
        }
        let Some(line) = self.data.as_ref().and_then(|data| data.lines.get(ix)) else {
            return;
        };
        let at = line.start;
        let target = EditTarget::Line(line.segment_ids.clone());
        self.edit_status.remove(&target);
        // Where the focus returns to.
        self.select_transcript_row(ix, window, cx);
        let input = cx.new(|cx| InputState::new(window, cx));
        let view = cx.weak_entity();
        let focus = input.focus_handle(cx);
        self.bookmark_dialog = Some(window.open_dialog(cx, move |dialog, window, cx| {
            let locale = i18n::locale(cx);
            let add = i18n::t_in(locale, Key::ShortcutsLabelAddBookmark);
            let (saving, status) = view
                .update(cx, |view, cx| {
                    let saving = view.busy.as_ref().is_some_and(|(busy, _)| *busy == target);
                    (saving, view.edit_line(&target, "bookmark-status", cx))
                })
                .unwrap_or_default();
            let field = kit::field(
                "bookmark-label-title",
                i18n::t_in(locale, Key::MeetingBookmarkLabel),
                None,
                |label| Input::new(&input).aria_label(label).disabled(saving),
                cx,
            );
            let (save, left, closed) = (view.clone(), view.clone(), view.clone());
            let (target, line, input) = (target.clone(), target.clone(), input.clone());
            dialog
                // BroScribe's dialogs stand on the popover ground, not the desk.
                .bg(cx.theme().popover)
                .title(kit::dialog_heading("bookmark-heading", add))
                .width(window.rem_size() * 27.5)
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .on_ok(move |_, window, cx| {
                    let mark = ops::bookmark(at, Some(&input.read(cx).value()));
                    let _ = save.update(cx, |view, cx| {
                        view.edit_bookmark(target.clone(), mark, window, cx)
                    });
                    false
                })
                // The save may have started after this was drawn.
                .on_cancel(move |_, _, cx| left.upgrade().is_none_or(|v| v.read(cx).busy.is_none()))
                .on_close(move |_, _, cx| {
                    let _ = closed.update(cx, |view, cx| {
                        view.bookmark_dialog = None;
                        view.edit_status.remove(&line);
                        cx.notify();
                    });
                })
                .scroll_body("bookmark-body", field.children(status))
                .footer(kit::confirm_actions(
                    Button::new("bookmark-cancel")
                        .label(i18n::t_in(locale, Key::CommonCancel))
                        .outline()
                        .on_click(|_, window, cx| window.dispatch_action(Box::new(Cancel), cx)),
                    kit::primary(Button::new("bookmark-save").label(add), false, cx).on_click(
                        |_, window, cx| {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx)
                        },
                    ),
                    cx,
                ))
        }));
        focus.focus(window, cx);
    }

    /// Adds a bookmark at a line, or removes it from the list of them.
    fn edit_bookmark(
        &mut self,
        target: EditTarget,
        mark: Bookmark,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.meeting_id.clone();
        let remove = target == EditTarget::Bookmarks;
        let history_target = target.clone();
        let own = self.bookmark_dialog;
        self.run_write_then(
            target,
            Key::MeetingWaitSave,
            window,
            cx,
            move |lib| {
                ops::with_index(lib, |tx, index| {
                    ops::edit_bookmark(tx, index, &id, &mark, remove, None)
                })
            },
            move |view, result, window, cx| match result {
                Ok((mark, copies, warnings)) => {
                    view.remember_bookmark(history_target, mark, copies, remove);
                    if remove {
                        // The button that had the focus goes with its row.
                        view.about_section_focus[about::Section::Timeline as usize]
                            .focus(window, cx);
                    } else if let Some(dialog) = view.bookmark_dialog.take_if(|id| Some(*id) == own)
                    {
                        window.close_dialog_by_id(dialog, cx);
                    }
                    let saved = Key::SettingsSummariesInstructionsSaved;
                    Notice::Done(unfinished(&warnings).unwrap_or(saved))
                }
                Err(e) => Notice::failed(Key::PeopleEditSaveFailed, &e),
            },
        );
    }

    fn line_live_names(
        &self,
        ix: usize,
        line: &TranscriptLine,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        data.live_review
            .iter()
            .filter_map(|item| {
                let decision = item.decision;
                let segments = self.live_review_segments.get(&decision)?;
                if !line.segment_ids.iter().any(|id| segments.contains(id)) {
                    return None;
                }
                let name = item
                    .person_id
                    .as_ref()
                    .and_then(|person| person_name_in(i18n::locale(cx), &data.people, person));
                let caption = name.map_or_else(
                    || i18n::t(Key::MeetingLineLiveUnapplied, cx).to_owned(),
                    |name| i18n::fmt(Key::MeetingLineLiveNameUnapplied, &[("name", name)], cx),
                );
                let name_action = name.map(|name| {
                    button(
                        ("line-apply-live-name", decision),
                        i18n::fmt(Key::MeetingVoiceNameAs, &[("name", name)], cx),
                        true,
                        cx,
                        move |this, window, cx| {
                            this.select_transcript_row(ix, window, cx);
                            this.apply_live_review(decision, window, cx);
                        },
                    )
                    .ghost()
                    .small()
                    .tab_stop(false)
                });
                Some(
                    div()
                        .id(("line-live-name-group", decision))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            kit::status_line_role(
                                ("line-live-name", decision),
                                kit::StatusKind::Attention,
                                Role::Note,
                                caption,
                                cx,
                            )
                            .text_color(cx.theme().foreground)
                            .debug_selector(move || format!("line-live-name-{decision}")),
                        )
                        .children(name_action)
                        .child(
                            button(
                                ("line-leave-live-name", decision),
                                i18n::t(Key::MeetingLineLeave, cx),
                                true,
                                cx,
                                move |this, window, cx| {
                                    this.select_transcript_row(ix, window, cx);
                                    this.leave_live_review(decision, window, cx);
                                },
                            )
                            .ghost()
                            .small()
                            .tab_stop(false),
                        )
                        .children(self.edit_line(
                            &EditTarget::LiveReview(decision),
                            ("line-live-review-status", decision),
                            cx,
                        ))
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn marker_row(
        &self,
        row: usize,
        index: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let marker = &self.timeline[index];
        let at = marker.at;
        let focus = &self.transcript_rows[row];
        let selected = self.active_transcript_row() == Some(row);
        let can_play = !matches!(self.playable(), Playable::Nothing);
        kit::list_row(
            ("marker-item", index),
            selected,
            focus.is_focused(window) && window.last_input_was_keyboard(),
            cx,
        )
        .role(Role::ListItem)
        .aria_label(i18n::fmt(
            Key::MeetingLineMarker,
            &[("index", &integer_in(i18n::locale(cx), index + 1))],
            cx,
        ))
        .aria_selected(selected)
        .in_set(row, self.transcript_entries.len())
        .track_focus(&focus.clone().tab_index(0).tab_stop(selected))
        .min_h(rems(1.75))
        .child(marker.content(("marker", index), cx))
        .when(can_play, |el| {
            el.aria_description(i18n::t(Key::MeetingLinePlayFromPosition, cx))
                .aria_keyshortcuts("Enter")
        })
        .on_click(
            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                if !event.is_keyboard() {
                    this.select_entry(row, window, cx);
                    if can_play {
                        this.play_from(at, window, cx);
                    }
                }
            }),
        )
        .into_any_element()
    }

    fn bilingual_words(&self, ix: usize, original: &str, cx: &Context<Self>) -> Div {
        let locale = i18n::locale(cx);
        let column = |id: &'static str, language: String, words: &str, unavailable: bool| {
            div()
                .id((id, ix))
                .debug_selector(move || format!("{id}-{ix}"))
                .flex()
                .flex_col()
                .flex_basis(rems(16.))
                .flex_grow(1.)
                .min_w_0()
                .child(
                    div()
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground)
                        .child(language),
                )
                .child(if unavailable {
                    div()
                        .text_role(TextRole::Body)
                        .text_color(cx.theme().muted_foreground)
                        .child(words.to_owned())
                } else {
                    div().text_role(TextRole::Reading).child(find_highlight(
                        words,
                        &self.find_query,
                        cx,
                    ))
                })
        };
        div()
            .flex()
            .flex_wrap()
            .w_full()
            .gap_x(kit::SPACE_4)
            .gap_y(kit::SPACE_2)
            .child(column(
                "comparison-original",
                i18n::t_in(locale, Key::MeetingTranslationOriginal).to_owned(),
                original,
                false,
            ))
            .child(column(
                "comparison-target",
                language_display_name_in(locale, self.translation.language()),
                self.translation.comparison_text(ix, locale),
                self.translation.translated(ix).is_none(),
            ))
    }

    fn render_transcript_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.transcript_row_builds.record();
        let Some(data) = &self.data else {
            return div().into_any_element();
        };
        let row_ix = ix;
        let ix = match self.transcript_entries[row_ix] {
            Entry::Line(ix) => ix,
            Entry::Marker(index) => return self.marker_row(row_ix, index, window, cx),
        };
        let line = &data.lines[ix];
        let current = self.playback.current_line == Some(ix)
            && (self.playback.loaded
                || self.playback.preparing
                || self.playback.pending_start.is_some());
        let focus = &self.transcript_rows[row_ix];
        let focused = focus.is_focused(window);
        let selected = self.active_transcript_row() == Some(row_ix);
        let found = self.find_hits.binary_search(&ix).is_ok();
        let current_hit = self.find_index.and_then(|index| self.find_hits.get(index)) == Some(&ix);
        let library_match = self
            .library_match
            .as_ref()
            .filter(|(segment, _)| line.segment_ids.contains(segment));
        let can_play = !matches!(self.playable(), Playable::Nothing);
        if self.translation.active() {
            let locale = i18n::locale(cx);
            let words = self.translation.copy_text(ix, &line.text, locale);
            let name = qualified_label_in(locale, data, line);
            let mut label = format!("{} {name}", format_clock(line.start));
            if current && self.playback.playing {
                label.push_str(" · ");
                label.push_str(i18n::t(Key::MeetingLinePlaying, cx));
            }
            let row = kit::list_row(
                ("line-item", ix),
                current || selected,
                focused && window.last_input_was_keyboard(),
                cx,
            )
            .spoken(Role::ListItem, format!("{label} {words}"))
            .aria_selected(selected)
            .when(can_play, |row| {
                row.aria_description(i18n::t(Key::MeetingTranscriptPlayFromLine, cx))
                    .aria_keyshortcuts("Enter")
            })
            .in_set(row_ix, self.transcript_entries.len())
            .track_focus(&focus.clone().tab_index(0).tab_stop(selected))
            .py(kit::SPACE_2)
            .flex_col()
            .items_start()
            .child(div().text_role(TextRole::Caption).child(label))
            .child(if self.translation.comparing() {
                self.bilingual_words(ix, &line.text, cx)
            } else {
                div().text_role(TextRole::Reading).child(find_highlight(
                    &words,
                    &self.find_query,
                    cx,
                ))
            })
            .on_click(
                cx.listener(move |this, _, window, cx| this.play_transcript_row(ix, window, cx)),
            );
            return row.into_any_element();
        }
        let can_edit_meeting = data.meeting.processing.status == ProcessingStatus::Done;
        let active_edit = self
            .line_edit
            .as_ref()
            .filter(|e| e.segment_ids == line.segment_ids);
        let inline_editor_open = active_edit.is_some();
        let has_speakers = data.meeting.import_kind.is_meeting();
        let can_split = has_speakers
            && can_edit_meeting
            && !inline_editor_open
            && !line.overlapping_speech
            && line.text.split_whitespace().nth(1).is_some();
        let unknown = unnamed_voice(line).is_some();
        let label = line_label_in(i18n::locale(cx), data, line);
        let spoken_time = spoken_position_in(i18n::locale(cx), line.start);
        let correction = match (line.line_person.is_some(), line.overlapping_speech) {
            (true, true) => i18n::t(Key::MeetingVoiceCorrectedOverlap, cx),
            (true, false) => i18n::t(Key::MeetingVoiceCorrected, cx),
            (false, _) => "",
        };
        let found_word = if current_hit || library_match.is_some() {
            format!("{} ", i18n::t(Key::MeetingVoiceFound, cx))
        } else {
            String::new()
        };
        let playing = if current && self.playback.playing {
            format!("{} ", i18n::t(Key::MeetingVoicePlaying, cx))
        } else {
            String::new()
        };
        let described = if has_speakers {
            i18n::fmt(
                Key::MeetingVoiceLine,
                &[
                    ("found", &found_word),
                    ("playing", &playing),
                    ("label", &label),
                    ("time", &spoken_time),
                    ("correction", correction),
                    ("text", &line.text),
                ],
                cx,
            )
        } else {
            i18n::fmt(
                Key::MeetingLineRecording,
                &[
                    ("found", &found_word),
                    ("playing", &playing),
                    ("time", &spoken_time),
                    ("text", &line.text),
                ],
                cx,
            )
        };
        let muted = kit::row_metadata_colour(current || selected, cx);
        let ring = cx.theme().ring;
        let mono = cx.theme().mono_font_family.clone();
        let session = self
            .naming
            .as_ref()
            .filter(|n| n.line() == Some(line.segment_ids.as_slice()));
        let suggested = line
            .speaker
            .and_then(|speaker| {
                data.speakers
                    .iter()
                    .find(|row| row.id == speaker && row.assignment == Assignment::Suggested)
            })
            .and_then(|row| row.proposal.as_ref());
        let badge = if line.is_unattributed() {
            Some((
                kit::BadgeTone::Unresolved,
                i18n::t(Key::MeetingVoiceOverlap, cx).to_owned(),
            ))
        } else if unknown {
            suggested.map_or_else(
                || Some((kit::BadgeTone::Voice, label.clone())),
                |proposal| {
                    Some((
                        kit::BadgeTone::Suggested,
                        format!(
                            "{} · {}",
                            i18n::t(Key::ReviewSuggested, cx),
                            proposal.name_in(i18n::locale(cx))
                        ),
                    ))
                },
            )
        } else if has_speakers && line.person_id.is_none() && line.speaker.is_none() {
            Some((kit::BadgeTone::Unresolved, label.clone()))
        } else {
            None
        };
        let unnamed = line.person_id.is_none();
        let show_name =
            unnamed || session.is_some() || (focused && window.last_input_was_keyboard());
        let name_label = if unnamed && suggested.is_none() {
            i18n::t(Key::MeetingVoiceWho, cx)
        } else {
            i18n::t(Key::ReviewName, cx)
        };
        let name = kit::design_button(
            ("line-name", ix),
            name_label,
            kit::ActionStyle {
                variant: kit::ActionVariant::Link,
                size: kit::ActionSize::Small,
                ..Default::default()
            },
            cx,
            move |this, window, cx| {
                this.open_line_naming(ix, None, window, cx);
            },
        )
        .tab_index(-1)
        .tab_stop(false)
        .accessibility_label(format!("{name_label} {}", format_clock(line.start)))
        .tooltip(i18n::fmt(
            Key::MeetingVoiceNameAt,
            &[("time", &spoken_time)],
            cx,
        ));
        let actions = div()
            .id(("line-actions", ix))
            .debug_selector(move || format!("line-actions-{ix}"))
            .min_w_0()
            .max_w_full()
            .when(!unnamed, |actions| actions.ml_auto())
            .when(!show_name, |actions| {
                actions
                    .opacity(0.)
                    .group_hover("transcript-line", |style| style.opacity(1.))
            })
            .child(name)
            .map(|actions| {
                #[cfg(test)]
                let actions = gpui::base::TestSupportExt::test_support(actions);
                actions
            });
        let edit_actions = (can_edit_meeting && !inline_editor_open).then(|| {
            let show_edit = focused && window.last_input_was_keyboard();
            let edit_btn = kit::design_button(
                ("line-edit", ix),
                i18n::t(Key::PeopleStateEdit, cx),
                kit::ActionStyle {
                    variant: kit::ActionVariant::Link,
                    size: kit::ActionSize::Small,
                    ..Default::default()
                },
                cx,
                move |this, window, cx| {
                    this.open_transcript_text_edit(ix, window, cx);
                    cx.stop_propagation();
                },
            )
            .tab_index(-1)
            .tab_stop(false)
            .accessibility_label(i18n::fmt(
                Key::MeetingLineEditLabel,
                &[("time", &format_clock(line.start))],
                cx,
            ))
            .tooltip(i18n::fmt(
                Key::MeetingLineEditAt,
                &[("time", &spoken_time)],
                cx,
            ));
            let split_btn = can_split.then(|| {
                kit::design_button(
                    ("line-split", ix),
                    i18n::t(Key::MeetingLineSplit, cx),
                    kit::ActionStyle {
                        variant: kit::ActionVariant::Link,
                        size: kit::ActionSize::Small,
                        ..Default::default()
                    },
                    cx,
                    move |this, window, cx| {
                        this.open_transcript_split_edit(ix, window, cx);
                        cx.stop_propagation();
                    },
                )
                .tab_index(-1)
                .tab_stop(false)
                .accessibility_label(i18n::fmt(
                    Key::MeetingLineSplitLabel,
                    &[("time", &format_clock(line.start))],
                    cx,
                ))
                .tooltip(i18n::fmt(
                    Key::MeetingLineSplitAt,
                    &[("time", &spoken_time)],
                    cx,
                ))
            });
            div()
                .id(("line-edit-actions", ix))
                .debug_selector(move || format!("line-edit-actions-{ix}"))
                .flex()
                .items_center()
                .gap(kit::SPACE_1)
                .when(unnamed, |el| el.ml_auto())
                .when(!show_edit, |el| {
                    el.opacity(0.)
                        .group_hover("transcript-line", |style| style.opacity(1.))
                })
                .child(edit_btn)
                .children(split_btn)
                .when(self.can_merge_lines(data, ix), |actions| {
                    actions.child(
                        kit::design_button(
                            ("line-merge", ix),
                            i18n::t(Key::MeetingMergeShort, cx),
                            kit::ActionStyle {
                                variant: kit::ActionVariant::Link,
                                size: kit::ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            move |this, window, cx| {
                                this.preview_merge(ix, window, cx);
                                cx.stop_propagation();
                            },
                        )
                        .tab_index(-1)
                        .tab_stop(false)
                        .tooltip(i18n::t(Key::MeetingMergeTitle, cx)),
                    )
                })
        });
        let (header_edits, inline_edits) = if has_speakers {
            (edit_actions, None)
        } else {
            (None, edit_actions)
        };
        let show_header = has_speakers
            || (current && self.playback.playing)
            || current_hit
            || library_match.is_some()
            || line.edited;
        let highlights = |text: &str| find_highlight(text, &self.find_query, cx);
        let name_text = if found {
            highlights(&label).into_any_element()
        } else {
            label.into_any_element()
        };
        let source = self.source_in_line(line, data);
        let words = if (can_play || source.is_some()) && line.segment_ids.len() > 1 {
            let ranges = segment_ranges(line, data);
            let playing = (current && self.playback.playing)
                .then(|| {
                    ranges.iter().rev().find(|(_, start, end, _)| {
                        *start <= self.playback.position_s && self.playback.position_s < *end
                    })
                })
                .flatten();
            let cited = source.and_then(|s| ranges.iter().find(|(_, _, _, id)| *id == s.id));
            let mut highlighted = if found {
                broscribe_core::names::folded_match_ranges(&line.text, &self.find_query)
                    .into_iter()
                    .map(|range| (range, find_style(cx)))
                    .collect()
            } else if let Some((_, words)) = library_match {
                crate::ui::rich_text::word_highlights(&line.text, words, cx)
            } else {
                Vec::new()
            };
            for ((range, ..), style) in cited
                .into_iter()
                .map(|r| (r, find_style(cx)))
                .chain(playing.map(|r| (r, highlight_style(cx.theme().selection))))
            {
                highlighted
                    .retain(|(other, _)| other.end <= range.start || other.start >= range.end);
                highlighted.push((range.clone(), style));
                highlighted.sort_by_key(|(range, _)| range.start);
            }
            let text = StyledText::new(line.text.clone()).with_highlights(highlighted);
            if !can_play {
                text.into_any_element()
            } else {
                let view = cx.weak_entity();
                let segments = line.segment_ids.clone();
                InteractiveText::new(("seek-segment-text", ix), text)
                    .on_click(
                        ranges.iter().map(|(range, ..)| range.clone()).collect(),
                        move |part, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                if this.transcript_menu.is_none()
                                    && this
                                        .data
                                        .as_ref()
                                        .and_then(|data| data.lines.get(ix))
                                        .is_some_and(|line| line.segment_ids == segments)
                                {
                                    cx.stop_propagation();
                                    this.select_transcript_row(ix, window, cx);
                                    this.play_from(ranges[part].1, window, cx);
                                }
                            });
                        },
                    )
                    .into_any_element()
            }
        } else if found {
            highlights(&line.text).into_any_element()
        } else if let Some((_, words)) = library_match {
            crate::ui::rich_text::highlight_words(&line.text, words, cx).into_any_element()
        } else {
            line.text.clone().into_any_element()
        };
        let row = kit::list_row(
            ("line-item", ix),
            current || selected,
            focused && window.last_input_was_keyboard(),
            cx,
        )
        .spoken(Role::ListItem, described)
        .aria_selected(selected)
        .in_set(row_ix, self.transcript_entries.len())
        .when(can_play, |row| {
            row.aria_description(i18n::t(Key::MeetingTranscriptPlayFromLine, cx))
                .aria_keyshortcuts("Enter")
        })
        .when_some(source, |row, segment| {
            row.aria_description(format!(
                "{} · {}",
                spoken_position_in(i18n::locale(cx), segment.start),
                segment.text
            ))
        })
        .track_focus(
            &focus
                .clone()
                .tab_index(0)
                .tab_stop(selected && session.is_none()),
        )
        .group("transcript-line")
        .py(kit::SPACE_2)
        .gap(kit::SPACE_2)
        .items_start()
        .text_role(TextRole::Reading)
        .when(
            current_hit
                || library_match.is_some()
                || self
                    .reviewed_line
                    .is_some_and(|id| line.segment_ids.contains(&id)),
            |row| row.border_1().border_color(ring),
        )
        .on_click(
            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                if !event.is_keyboard() && !inline_editor_open {
                    this.play_transcript_row(ix, window, cx);
                }
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _, window, cx| {
                this.open_transcript_menu(ix, window, cx);
                cx.stop_propagation();
            }),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                if event.modifiers.control
                    && NativePlatform::host_platform() == broscribe_platform::HostPlatform::MacOs
                {
                    this.open_transcript_menu(ix, window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }),
        )
        .child(
            tabular(div())
                .id(("line-time", ix))
                .font_family(mono)
                .text_role(TextRole::Mono)
                .w(rems(if data.meeting.duration_s >= 3600. {
                    4.25
                } else {
                    3.
                }))
                .flex_none()
                .when(show_header, |time| time.pt(kit::SPACE_1))
                .text_color(muted)
                .child(format_clock(line.start))
                .map(|time| {
                    #[cfg(test)]
                    let time = gpui::base::TestSupportExt::test_support(time);
                    time
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .when(show_header, |column| column.gap(kit::SPACE_HALF))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .when(show_header, |header| header.min_h(kit::CONTROL_SM))
                        .gap_x(kit::SPACE_2)
                        .gap_y(kit::SPACE_HALF)
                        .items_center()
                        .when_some(badge, |header, (tone, words)| {
                            header.child(kit::badge(tone, words, cx))
                        })
                        .when(!unknown && line.person_id.is_some(), |header| {
                            header.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(kit::SPACE_1)
                                    .min_w_0()
                                    .max_w_full()
                                    .child(
                                        kit::speaker_disc(line_disc(line, data), cx)
                                            .debug_selector(move || format!("line-disc-{ix}")),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_role(TextRole::Label)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(name_text),
                                    ),
                            )
                        })
                        .when(current && self.playback.playing, |header| {
                            header.child(kit::badge(
                                kit::BadgeTone::Quiet,
                                i18n::t(Key::MeetingLinePlaying, cx),
                                cx,
                            ))
                        })
                        .when(current_hit || library_match.is_some(), |header| {
                            header.child(kit::badge(
                                kit::BadgeTone::Quiet,
                                i18n::t(Key::MeetingLineFound, cx),
                                cx,
                            ))
                        })
                        .when(line.line_person.is_some(), |el| {
                            let tip: SharedString = match line.speaker {
                                Some(speaker) => i18n::fmt(
                                    Key::MeetingVoiceCorrection,
                                    &[("voice", &voice_label_in(i18n::locale(cx), speaker))],
                                    cx,
                                ),
                                None => i18n::t(Key::MeetingVoiceOnlyLine, cx).to_owned(),
                            }
                            .into();
                            el.child(
                                div()
                                    .id(("line-corrected", ix))
                                    .spoken(Role::Label, i18n::t(Key::MeetingLineCorrected, cx))
                                    .child(kit::badge(
                                        kit::BadgeTone::Neutral,
                                        i18n::t(Key::MeetingLineCorrected, cx),
                                        cx,
                                    ))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tip.clone()).build(window, cx)
                                    }),
                            )
                        })
                        .when(line.edited, |el| {
                            el.child(
                                div()
                                    .id(("line-edited", ix))
                                    .spoken(Role::Label, i18n::t(Key::MeetingLineEdited, cx))
                                    .child(kit::badge(
                                        kit::BadgeTone::Neutral,
                                        i18n::t(Key::MeetingLineEdited, cx),
                                        cx,
                                    ))
                                    .tooltip(|window, cx| {
                                        Tooltip::new(i18n::t(Key::MeetingLineEditedTip, cx))
                                            .build(window, cx)
                                    }),
                            )
                        })
                        .when(
                            line.overlapping_speech && line.line_person.is_some(),
                            |el| {
                                el.child(
                                    text_line(
                                        ("line-overlap", ix),
                                        Role::Label,
                                        i18n::t(Key::MeetingVoiceOverlap, cx),
                                    )
                                    .text_role(TextRole::Caption)
                                    .text_color(muted),
                                )
                            },
                        )
                        .when(has_speakers, |header| header.child(actions))
                        .children(header_edits),
                )
                .child(if let Some(edit) = active_edit {
                    match &edit.kind {
                        LineEditKind::Text(text) => {
                            self.render_transcript_text_editor(ix, line, edit, text, can_play, cx)
                        }
                        LineEditKind::Split(split) => self.render_transcript_split_editor(
                            ix, line, edit, split, data, can_play, cx,
                        ),
                    }
                } else {
                    div()
                        .id(("line-words", ix))
                        .child(words)
                        .map(|words| {
                            #[cfg(test)]
                            let words = gpui::base::TestSupportExt::test_support(words);
                            words
                        })
                        .into_any_element()
                })
                .when(
                    self.pending_merge
                        .as_ref()
                        .is_some_and(|(ids, _)| *ids == line.segment_ids),
                    |row| {
                        row.child(kit::focus_context(
                            div()
                                .track_focus(&self.merge_group_focus)
                                .flex()
                                .flex_wrap()
                                .gap(kit::SPACE_2)
                                .child(
                                    button(
                                        ("line-merge-first", ix),
                                        format!(
                                            "{} · {}",
                                            i18n::t(Key::MeetingMergeFirst, cx),
                                            line_label_in(i18n::locale(cx), data, line)
                                        ),
                                        self.busy.is_none(),
                                        cx,
                                        |this, window, cx| {
                                            this.commit_merge(ops::MergeKeep::First, window, cx)
                                        },
                                    )
                                    .track_focus(&self.merge_focus)
                                    .small(),
                                )
                                .child(
                                    button(
                                        ("line-merge-second", ix),
                                        format!(
                                            "{} · {}",
                                            i18n::t(Key::MeetingMergeSecond, cx),
                                            line_label_in(
                                                i18n::locale(cx),
                                                data,
                                                &data.lines[ix + 1]
                                            )
                                        ),
                                        self.busy.is_none(),
                                        cx,
                                        |this, window, cx| {
                                            this.commit_merge(ops::MergeKeep::Second, window, cx)
                                        },
                                    )
                                    .small(),
                                )
                                .child(
                                    button(
                                        ("line-merge-cancel", ix),
                                        i18n::t(Key::CommonCancel, cx),
                                        true,
                                        cx,
                                        Self::dismiss_merge,
                                    )
                                    .small()
                                    .ghost(),
                                ),
                        ))
                    },
                )
                .children(self.line_live_names(ix, line, cx))
                .when(session.is_none() && !inline_editor_open, |el| {
                    el.children(self.line_refusal(ix, line, cx))
                }),
        );
        let row = row.children(inline_edits);
        #[cfg(test)]
        let row = gpui::base::TestSupportExt::test_support(row);
        if let Some(session) = session {
            div()
                .w_full()
                .flex()
                .flex_col()
                .min_w_0()
                .child(kit::focus_target(row))
                .child(self.line_naming_panel(ix, line, session, cx))
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }

    pub(super) fn empty_transcript(&self, data: &MeetingData, cx: &App) -> Option<AnyElement> {
        self.transcript_entries.is_empty().then(|| {
            let key = if data.meeting.processing.status == ProcessingStatus::Done {
                if data.meeting.import_kind.is_meeting() {
                    Key::MeetingTranscriptEmptyMeeting
                } else {
                    Key::MeetingTranscriptEmptyRecording
                }
            } else {
                Key::MeetingTranscriptProcessing
            };
            text_line("transcript-empty", Role::Status, i18n::t(key, cx))
                .p(kit::SPACE_4)
                .text_role(TextRole::Caption)
                .into_any_element()
        })
    }

    pub(super) fn transcript(&self, cx: &Context<Self>) -> AnyElement {
        let menu = self.transcript_menu.as_ref().map(|open| open.render());
        let away = self.playback_away;
        let stacked = self.stacked;
        let selected_item = self
            .active_transcript_row()
            .map(|row| self.transcript_item(row));
        let has_speakers = self
            .data
            .as_ref()
            .is_some_and(|d| d.meeting.import_kind.is_meeting());
        let list = div()
            .id("transcript")
            .debug_selector(|| "transcript-list".into())
            .role(if self.stacked {
                Role::Region
            } else {
                Role::List
            })
            .aria_label(i18n::t(
                if !self.stacked {
                    Key::MeetingTranscriptList
                } else if has_speakers {
                    Key::MeetingTranscriptMeetingContent
                } else {
                    Key::MeetingTranscriptRecordingContent
                },
                cx,
            ))
            .set_size(self.transcript_entries.len())
            .aria_keyshortcuts(if self.translation.active() {
                "ArrowUp ArrowDown Home End PageUp PageDown Enter"
            } else if has_speakers {
                "ArrowUp ArrowDown Home End PageUp PageDown Enter N E S B"
            } else {
                "ArrowUp ArrowDown Home End PageUp PageDown Enter E B"
            })
            .key_context("Transcript")
            .relative()
            .flex_1()
            .min_h_0()
            .on_action(cx.listener(|this, _: &NameTranscriptLine, window, cx| {
                if this.line_edit.is_none()
                    && let Some(ix) = this.focused_transcript_row(window)
                {
                    this.start_line_naming(ix, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &EditTranscriptLine, window, cx| {
                if this.line_edit.is_none()
                    && let Some(ix) = this.focused_transcript_row(window)
                {
                    this.open_transcript_text_edit(ix, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &SplitTranscriptLine, window, cx| {
                if this.line_edit.is_none()
                    && let Some(ix) = this.focused_transcript_row(window)
                {
                    this.open_transcript_split_edit(ix, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &BookmarkTranscriptLine, window, cx| {
                if let Some(ix) = this.focused_transcript_row(window) {
                    this.bookmark_line(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PlayTranscriptLine, window, cx| {
                if this.line_edit.is_none()
                    && let Some(at) = this.focused_playback_position(window)
                {
                    this.play_from(at, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Copy, window, cx| {
                if let Some(ix) = this.focused_transcript_row(window) {
                    this.copy_line(ix, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &kit::OpenRowMenu, window, cx| {
                if let Some(ix) = this.focused_transcript_row(window) {
                    this.open_transcript_menu(ix, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_key_down(
                cx.listener(|this, event, window, cx| this.on_transcript_key(event, window, cx)),
            )
            .child(
                kit::virtual_list(
                    "transcript-rows",
                    &self.transcript_list,
                    cx.processor(|this, item, window, cx| {
                        if this.stacked && item == 0 {
                            // The page's own controls reveal as usual;
                            // only transcript rows reveal themselves.
                            return kit::focus_list_item(
                                "transcript-page-start",
                                &this.transcript_list,
                                this.stacked_page_start(window, cx),
                            )
                            .suspend_reveal(this.transcript_placed.get())
                            .into_any_element();
                        }
                        let row = this.render_transcript_row(
                            item - usize::from(this.stacked),
                            window,
                            cx,
                        );
                        if this.stacked {
                            div().px(kit::SPACE_2).child(row).into_any_element()
                        } else {
                            row
                        }
                    }),
                )
                // The view restores, follows playback and jumps to matches
                // and sections by placing the list; in such a frame the kit
                // leaves the list where the view put it. Otherwise focus on
                // a row (Tab, the arrow keys) is revealed by the kit like
                // any list's.
                .placed_by_view(self.transcript_placed.take())
                // Tab passes the selected row (the transcript's one stop)
                // and, stacked, the page's header, even when
                // a long transcript keeps them out of view.
                .tab_items(move |item| Some(item) == selected_item || stacked && item == 0)
                .size_full()
                // Match scroll_y on the other tabs, including ring clearance.
                .py(kit::RING_OUTSET),
            )
            .children(menu)
            .map(|list| {
                #[cfg(test)]
                let list = gpui::base::TestSupportExt::test_support(list);
                list
            });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(list)
            .when(away, |body| {
                // Keep the return action outside the viewport so it cannot
                // cover the current row or the controls above the transcript.
                body.child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_end()
                        .px(kit::SPACE_4)
                        .py(kit::SPACE_2)
                        .child(
                            kit::wrapping_action(
                                Button::new("transcript-back-current")
                                    .icon(crate::ui::icons::DISCLOSURE_OPEN)
                                    .outline()
                                    .small(),
                                i18n::t(Key::MeetingTranscriptBackToCurrent, cx),
                                kit::CONTROL_SM,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    if let Some(ix) = this.playback.current_line {
                                        this.following_transcript = true;
                                        this.select_transcript_row(ix, window, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            )),
                        ),
                )
            })
            .relative()
            .into_any_element()
    }
}

fn line_restore_label(line: &TranscriptLine, cx: &App) -> Option<SharedString> {
    line.line_person.as_ref()?;
    Some(match line.speaker {
        Some(speaker) => i18n::fmt(
            Key::MeetingVoiceUseAgain,
            &[("voice", &voice_label_in(i18n::locale(cx), speaker))],
            cx,
        )
        .into(),
        None => i18n::t(Key::MeetingVoiceUseSpeaker, cx).into(),
    })
}

fn find_highlight(text: &str, query: &str, cx: &App) -> StyledText {
    let ranges = broscribe_core::names::folded_match_ranges(text, query);
    let style = find_style(cx);
    StyledText::new(text.to_owned())
        .with_highlights(ranges.into_iter().map(|range: Range<usize>| (range, style)))
}

/// A find hit in the transcript: the find yellow with its ink, underlined.
fn find_style(cx: &App) -> HighlightStyle {
    let colours = crate::ui::brand::brand(cx);
    HighlightStyle {
        color: Some(colours.find_foreground),
        ..highlight_style(colours.find)
    }
}

fn highlight_style(background: gpui::Hsla) -> HighlightStyle {
    HighlightStyle {
        background_color: Some(background),
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: None,
            wavy: false,
        }),
        ..Default::default()
    }
}

// Empty in the app. The headless fixture counts actual list processor calls.
#[derive(Default)]
pub(super) struct RowBuildCount {
    #[cfg(test)]
    count: usize,
}

impl RowBuildCount {
    fn record(&mut self) {
        #[cfg(test)]
        {
            self.count += 1;
        }
    }

    #[cfg(test)]
    pub(super) fn reset(&mut self) {
        self.count = 0;
    }

    #[cfg(test)]
    pub(super) fn get(&self) -> usize {
        self.count
    }
}
