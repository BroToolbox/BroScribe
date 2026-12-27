//! Identify recurring voices and compare duplicate profiles in the review queue.
mod render;

use std::collections::{HashMap, HashSet};

use crate::ui::kit::Checkbox;
use broscribe_core::index::Index;
use broscribe_core::ops::{
    IdentifyBatch, IdentityGroup, IdentityOccurrence, MergePeople, PersonDuplicate,
    PersonMergePreview, PersonPair,
};
use gpui::{Div, base::Disableable as _};

use super::*;
use crate::views::people::{self, Clip};

#[derive(Default)]
pub(super) struct Snapshot {
    pub groups: HashMap<RowKey, Arc<Group>>,
    pub duplicates: Vec<PersonDuplicate>,
    pub pending: Option<MergePeople>,
    pub group_error: Option<broscribe_core::Error>,
    pub duplicate_error: Option<broscribe_core::Error>,
}

#[derive(Debug)]
pub(super) struct Group {
    pub(super) members: Vec<(IdentityOccurrence, Option<Clip>)>,
    pub(super) meeting_members: Vec<Vec<usize>>,
}

impl Group {
    fn new(members: Vec<(IdentityOccurrence, Option<Clip>)>) -> Self {
        let mut positions = HashMap::new();
        let mut meeting_members: Vec<Vec<usize>> = Vec::new();
        for (ix, (occurrence, _)) in members.iter().enumerate() {
            let position = *positions.entry(&occurrence.meeting_id).or_insert_with(|| {
                meeting_members.push(Vec::new());
                meeting_members.len() - 1
            });
            meeting_members[position].push(ix);
        }
        Self {
            members,
            meeting_members,
        }
    }

    pub(super) fn same_selection(shown: Option<&Self>, current: Option<&Self>) -> bool {
        match (shown, current) {
            (Some(shown), Some(current)) => shown.matches(current.members.iter().map(|(o, _)| o)),
            (None, None) => true,
            _ => false,
        }
    }

    fn matches<'a>(&self, current: impl ExactSizeIterator<Item = &'a IdentityOccurrence>) -> bool {
        current.len() == self.members.len()
            && current.zip(&self.members).all(|(current, (shown, _))| {
                current.key() == shown.key() && current.revision == shown.revision
            })
    }

    pub(super) fn validate(
        &self,
        lib: &Library,
        index: &Index,
        config: &Config,
        locale: Locale,
    ) -> Result<()> {
        let model = &config.profile.speaker_embedding;
        if ops::any_review_group(
            &mut ops::ReviewFiles::new(lib),
            index,
            self.members.iter().map(|(shown, _)| &shown.meeting_id),
            model,
            config.thresholds(model).as_ref(),
            |group| self.matches(group.occurrences.iter()),
        )? {
            Ok(())
        } else {
            Err(broscribe_core::Error::Service {
                code: "review_selection_changed",
                message: i18n::t_in(locale, Key::ReviewMatchesChanged).into(),
            })
        }
    }

    pub(super) fn caption(&self, cx: &App) -> String {
        if self.meeting_count() == 1 {
            i18n::plural(PluralKey::ReviewMatching, self.members.len() as u64, cx)
        } else {
            i18n::plural(PluralKey::ReviewMeetings, self.meeting_count() as u64, cx)
        }
    }

    /// Whether this voice was heard in `meeting`.
    pub(super) fn has_meeting(&self, meeting: &MeetingId) -> bool {
        self.members.iter().any(|(o, _)| &o.meeting_id == meeting)
    }

    /// How many distinct meetings the voice was heard in.
    pub(super) fn meeting_count(&self) -> usize {
        self.meeting_members.len()
    }
}

impl Snapshot {
    pub fn apply_groups(&mut self, groups: Result<Vec<IdentityGroup>>, rows: &mut Vec<ReviewRow>) {
        let groups = match groups {
            Ok(groups) => groups,
            Err(e) => {
                self.group_error = Some(e);
                return;
            }
        };
        let mut ranks = HashMap::new();
        let mut folded = HashSet::new();
        let clips: HashMap<_, _> = rows
            .iter()
            .map(|row| {
                let clip = row
                    .source
                    .as_ref()
                    .zip(row.samples.first())
                    .map(|(source, sample)| clip_of(source, sample));
                (row.key(), clip)
            })
            .collect();
        for (rank, group) in groups.into_iter().enumerate() {
            let mut members = group.occurrences.into_iter().filter_map(|occurrence| {
                let key = (occurrence.meeting_id.clone(), occurrence.speaker_id);
                let clip = clips.get(&key)?.clone();
                Some((occurrence, clip))
            });
            let Some(first) = members.next() else {
                continue;
            };
            let key = (first.0.meeting_id.clone(), first.0.speaker_id);
            ranks.insert(key.clone(), rank);
            let members: Vec<_> = std::iter::once(first).chain(members).collect();
            if members.len() > 1 {
                folded.extend(
                    members
                        .iter()
                        .skip(1)
                        .map(|(o, _)| (o.meeting_id.clone(), o.speaker_id)),
                );
                self.groups.insert(key, Arc::new(Group::new(members)));
            }
        }
        rows.retain(|row| !folded.contains(&row.key()));
        rows.sort_by_key(|row| ranks.get(&row.key()).copied().unwrap_or(usize::MAX));
    }
}

pub(super) struct Identification {
    pub(super) key: RowKey,
    choice: PersonChoice,
    label: ChoiceLabel,
    pub(super) group: Arc<Group>,
    chosen: Vec<bool>,
}

impl Identification {
    pub(super) fn person(&self) -> Option<&PersonId> {
        match &self.choice {
            PersonChoice::Existing(id) => Some(id),
            PersonChoice::Typed(_) => None,
        }
    }

    pub(super) fn eligible(&self, ix: usize) -> bool {
        self.group.members[ix].0.allows(self.person())
    }

    pub(super) fn chosen(&self, ix: usize) -> bool {
        self.chosen[ix]
    }

    pub(super) fn selected(&self) -> impl Iterator<Item = &IdentityOccurrence> {
        self.group
            .members
            .iter()
            .zip(&self.chosen)
            .filter_map(|((occurrence, _), chosen)| chosen.then_some(occurrence))
    }

    pub(super) fn selected_meeting_count(&self) -> usize {
        self.group
            .meeting_members
            .iter()
            .filter(|indices| indices.iter().any(|&ix| self.chosen(ix)))
            .count()
    }
}

pub(super) struct MergeSelection {
    preview: PersonMergePreview,
    keep: PersonId,
    similarity: Option<(f32, usize)>,
}

#[derive(Default)]
pub(super) struct ReviewIdentity {
    pub snapshot: Snapshot,
    pub saving: bool,
    pub identify: Option<Identification>,
    undo_edits: Vec<HistoryEntry>,
    redo_edits: Vec<HistoryEntry>,
    edit_generation: u64,
    pub(super) merge: Option<MergeSelection>,
    pub(super) manual_merge: Option<PersonMergePreview>,
    pub(super) comparing: bool,
    manual_merge_request: u64,
}

impl ReviewIdentity {
    pub fn clear_preview(&mut self) {
        self.merge = None;
        self.manual_merge = None;
        self.comparing = false;
        self.manual_merge_request += 1;
    }
}

fn merge_profile_name(locale: Locale, id: &PersonId, name: &str, other: &str) -> String {
    if name.eq_ignore_ascii_case(other) {
        profile_name_in(locale, id, name)
    } else {
        name.to_owned()
    }
}

#[derive(Clone)]
struct HistoryEntry {
    generation: u64,
    label: Key,
    outcome: ReviewText,
    edit: HistoryEdit,
}

#[derive(Clone)]
enum HistoryEdit {
    Identity(Box<ops::ReviewEdit>),
    Short(ops::BulkDismiss),
}

const HISTORY_LIMIT: usize = 20;

impl ReviewIdentity {
    pub(super) fn can_replay(&self, redo: bool) -> bool {
        !self.saving
            && if redo {
                !self.redo_edits.is_empty()
            } else {
                !self.undo_edits.is_empty()
            }
    }

    pub(super) fn remember(
        &mut self,
        label: Key,
        outcome: ReviewText,
        edit: Option<ops::ReviewEdit>,
    ) -> u64 {
        self.push(
            label,
            outcome,
            edit.map(|edit| HistoryEdit::Identity(Box::new(edit))),
        )
    }

    pub(super) fn remember_short(&mut self, receipt: ops::BulkDismiss) {
        if !receipt.is_empty() {
            self.push(
                Key::ReviewShortHistory,
                Key::ReviewShortDone.into(),
                Some(HistoryEdit::Short(receipt)),
            );
        }
    }

    fn push(&mut self, label: Key, outcome: ReviewText, edit: Option<HistoryEdit>) -> u64 {
        self.redo_edits.clear();
        // A successful identification can lack a reversible edit. Its session
        // result must still have a distinct ID from the previous decision.
        self.edit_generation += 1;
        if let Some(edit) = edit {
            self.push_entry(
                HistoryEntry {
                    generation: self.edit_generation,
                    label,
                    outcome,
                    edit,
                },
                false,
            );
        }
        self.edit_generation
    }

    fn push_entry(&mut self, entry: HistoryEntry, into_redo: bool) {
        if into_redo {
            self.redo_edits.push(entry);
        } else {
            self.undo_edits.push(entry);
        }
        // Partial bulk replay leaves both a retry and an opposite receipt.
        // Keep both stack tops and discard the oldest applied edit first.
        while self.undo_edits.len() + self.redo_edits.len() > HISTORY_LIMIT {
            if self.undo_edits.len() > 1 {
                self.undo_edits.remove(0);
            } else {
                self.redo_edits.remove(0);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum ReplayTarget {
    Edit(u64),
    Recording(RecordedSpeakerNaming),
}

enum Write {
    Identify(IdentifyBatch, Arc<Group>),
    Merge(MergePeople),
    ResumeMerge(MergePeople),
    Separate(PersonPair, String),
}

impl ReviewView {
    pub(crate) fn preview_people_merge(&mut self, pair: PersonPair, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.select_tab(ReviewTab::Duplicates, cx);
        self.scroll.set_offset(gpui::Point::default());
        self.clear_identity_preview(cx);
        self.playback.stop(&self.state, cx);
        self.end_naming(cx);
        self.row_popup = None;
        let request = self.identity.manual_merge_request;
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        self.message = None;
        self.identity.comparing = true;
        let work = cx
            .background_executor()
            .spawn(async move { ops::preview_person_merge(&lib, &pair, &model) });
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |view, cx| {
                if view.identity.manual_merge_request != request {
                    return;
                }
                view.identity.comparing = false;
                match result {
                    Ok(preview) => {
                        view.identity.merge = Some(MergeSelection {
                            keep: preview.keep.clone(),
                            preview: preview.clone(),
                            similarity: None,
                        });
                        view.identity.manual_merge = Some(preview);
                    }
                    Err(error) => {
                        view.message = Some(ReviewText::failure(Key::ReviewCannotCompare, &error));
                        view.message_kind = StatusKind::Failed;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn identification_for(&self, key: &RowKey) -> Option<&Identification> {
        self.identity
            .identify
            .as_ref()
            .filter(|preview| &preview.key == key)
    }

    pub(super) fn preview_identification(
        &mut self,
        key: RowKey,
        group: Arc<Group>,
        choice: PersonChoice,
        name: Option<ChoiceLabel>,
        cx: &mut Context<Self>,
    ) {
        let (label, person) = match &choice {
            PersonChoice::Typed(name) => (PersonLabel::Name(name.clone()), None),
            PersonChoice::Existing(id) => {
                let label = self
                    .rows
                    .iter()
                    .find(|row| row.key() == key)
                    .filter(|row| accept_target(&row.entry.item) == Some(id))
                    .and_then(|row| proposal(&row.entry.item))
                    .map(|(_, name, _)| name);
                (self.names.label(id, label.unwrap_or_default()), Some(id))
            }
        };
        let chosen = group
            .members
            .iter()
            .map(|(o, _)| o.allows(person) && self.focus_includes(&key, &o.meeting_id))
            .collect();
        self.set_identification(
            Some(Identification {
                key,
                choice,
                label: name.unwrap_or(ChoiceLabel::Person(label)),
                group,
                chosen,
            }),
            cx,
        );
        cx.notify();
    }

    pub(super) fn set_preview_meeting(&mut self, key: &RowKey, meeting: &MeetingId, include: bool) {
        let Some(preview) = self
            .identity
            .identify
            .as_mut()
            .filter(|preview| &preview.key == key)
        else {
            return;
        };
        for (ix, (occurrence, _)) in preview.group.members.iter().enumerate() {
            if &occurrence.meeting_id == meeting {
                preview.chosen[ix] = include && preview.eligible(ix);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn select_identification(&mut self, key: &RowKey) {
        let preview = self
            .identity
            .identify
            .as_mut()
            .expect("identification preview");
        for ((occurrence, _), chosen) in preview.group.members.iter().zip(&mut preview.chosen) {
            *chosen = occurrence.meeting_id == key.0 && occurrence.speaker_id == key.1;
        }
    }

    pub(super) fn save_identification(&mut self, cx: &mut Context<Self>) {
        let Some(preview) = self.identity.identify.as_ref() else {
            return;
        };
        let occurrences: Vec<_> = preview.selected().cloned().collect();
        if occurrences.is_empty() {
            self.message_kind = StatusKind::Info;
            self.message = Some(Key::ReviewEligible.into());
            cx.notify();
            return;
        }
        let person = preview.choice.person_ref().into();
        self.write_identity(
            Write::Identify(
                IdentifyBatch {
                    person,
                    occurrences,
                },
                preview.group.clone(),
            ),
            cx,
        );
    }

    fn confirm_merge(
        &mut self,
        merge: MergePeople,
        kept: PersonLabel,
        removed: PersonLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let success_focus = self.selected_list_focus().clone();
        let keep = merge.keep.clone();
        let source = merge.source.clone();
        let view = cx.weak_entity();
        kit::confirm_dialog(
            self.duplicate_merge_focus.clone(),
            window,
            cx,
            move |cx| {
                let locale = i18n::locale(cx);
                let left = kept.text_in(locale);
                let right = removed.text_in(locale);
                let kept = merge_profile_name(locale, &keep, left, right);
                let removed = merge_profile_name(locale, &source, right, left);
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line("duplicate-merge-title", i18n::t(Key::ReviewMergeTitle, cx)),
                    "duplicate-merge-body",
                    "duplicate-merge-footer",
                    "duplicate-merge-no",
                    kit::confirm_line("duplicate-merge-yes", i18n::t(Key::ReviewMerge, cx)),
                );
                spec.goes = vec![kit::confirm_line(
                    "duplicate-merge-removed",
                    i18n::fmt(Key::ReviewMergeRemoved, &[("removed", &removed)], cx),
                )];
                spec.changes = vec![kit::confirm_line(
                    "duplicate-merge-kept",
                    i18n::fmt(Key::ReviewMergeKept, &[("kept", &kept)], cx),
                )];
                spec.irreversible = false;
                spec.success_focus = Some(success_focus.clone());
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                view.update(cx, |this, cx| {
                    this.write_identity(Write::Merge(merge.clone()), cx)
                })
                .is_ok()
            },
        );
    }

    fn write_identity(&mut self, write: Write, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.begin_identity_edit(cx);
        self.message = None;
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        let model = config.profile.speaker_embedding.clone();
        let thresholds = config.thresholds(&model);
        let merging = matches!(write, Write::Merge(_));
        let focus_generation = self.focus_generation;
        let focus = match &write {
            Write::Identify(batch, _) => batch.occurrences.first().map(|occurrence| {
                (
                    occurrence.meeting_id.clone(),
                    occurrence.meeting_title.clone(),
                )
            }),
            Write::Merge(_) | Write::ResumeMerge(_) | Write::Separate(..) => None,
        };
        let selected = self
            .identity
            .identify
            .as_ref()
            .map(|identification| identification.key.clone());
        let locale = i18n::locale(cx);
        let task = cx.background_executor().spawn(async move {
            let thresholds = thresholds.as_ref();
            ops::with_index(&lib, |tx, index| {
                if let Write::ResumeMerge(spec) = &write
                    && ops::pending_person_merge(tx.library())?.as_ref() != Some(spec)
                {
                    return Err(broscribe_core::Error::Service {
                        code: "review_pending_merge_changed",
                        message: i18n::t_in(locale, Key::ReviewPendingChanged).into(),
                    });
                }
                ops::record_review_edit(tx, index, &model, |tx, index| match write {
                    Write::Identify(batch, group) => {
                        group.validate(tx.library(), index, &config, locale)?;
                        ops::identify_batch(tx, index, &batch, &model, thresholds).map(|result| {
                            let learning = result.named.last().map(|named| named.learning.clone());
                            let named_meetings: Vec<_> = result
                                .named
                                .iter()
                                .filter_map(|named| named.learning.source_meeting.clone())
                                .collect();
                            // The CLI's display name alone cannot distinguish an
                            // unnamed self profile from someone literally named "Me".
                            let person = if tx
                                .library()
                                .load_person(&result.person_id)
                                .is_ok_and(|person| person.is_self && person.name.trim().is_empty())
                            {
                                PersonLabel::Me
                            } else {
                                PersonLabel::Name(result.person_name)
                            };
                            let outcome = focus::Outcome::Linked {
                                person,
                                meetings: result.meeting_count,
                                skipped: result.skipped_conflicts.len(),
                            };
                            let warning = result
                                .named
                                .iter()
                                .find_map(crate::views::meeting::naming_warning);
                            let kind = if warning.is_some() || result.error.is_some() {
                                StatusKind::Attention
                            } else {
                                StatusKind::Done
                            };
                            let message = ReviewText::new(|locale| {
                                let mut message = outcome.text_in(locale);
                                if result.error.is_some() {
                                    let count = i18n::plural_in(
                                        locale,
                                        PluralKey::ReviewVoices,
                                        result.incomplete.len() as u64,
                                    );
                                    message.push(' ');
                                    message.push_str(&i18n::fmt_in(
                                        locale,
                                        Key::ReviewShortUnverified,
                                        &[("count", &count)],
                                    ));
                                }
                                if let Some(warning) = warning {
                                    message.push(' ');
                                    message.push_str(i18n::t_in(locale, warning));
                                }
                                message
                            });
                            (
                                Key::ReviewIdentification,
                                message,
                                learning,
                                true,
                                Some((outcome, named_meetings)),
                                kind,
                            )
                        })
                    }
                    Write::Merge(spec) | Write::ResumeMerge(spec) => {
                        ops::merge_people(tx, index, &spec, &model, thresholds).map(|result| {
                            let message = ReviewText::new(|locale| {
                                let meetings = i18n::plural_in(
                                    locale,
                                    PluralKey::ReviewMeetings,
                                    result.meetings_changed as u64,
                                );
                                let mut message = i18n::fmt_in(
                                    locale,
                                    Key::ReviewMerged,
                                    &[("meetings", &meetings)],
                                );
                                if !result.left_in_place.is_empty() {
                                    let files = i18n::plural_in(
                                        locale,
                                        PluralKey::ReviewFiles,
                                        result.left_in_place.len() as u64,
                                    );
                                    message.push(' ');
                                    message.push_str(&i18n::fmt_in(
                                        locale,
                                        Key::ReviewLeftFiles,
                                        &[("files", &files)],
                                    ));
                                }
                                message
                            });
                            (
                                Key::ReviewMergeLabel,
                                message,
                                None,
                                true,
                                None,
                                StatusKind::Done,
                            )
                        })
                    }
                    Write::Separate(pair, revision) => {
                        if !ops::person_duplicates(tx.library(), &model, thresholds)?
                            .iter()
                            .any(|candidate| {
                                candidate.pair == pair && candidate.revision == revision
                            })
                        {
                            return Err(broscribe_core::Error::Service {
                                code: "review_duplicate_changed",
                                message: i18n::t_in(locale, Key::ReviewDuplicateChanged).into(),
                            });
                        }
                        ops::dismiss_person_duplicate(tx, &pair).map(|()| {
                            (
                                Key::ReviewDifferentLabel,
                                Key::ReviewSeparated.into(),
                                None,
                                false,
                                None,
                                StatusKind::Done,
                            )
                        })
                    }
                })
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |view, cx| {
                view.identity.saving = false;
                match result {
                    Ok(((label, message, learning, changed, named, kind), edit)) => {
                        let generation = view.identity.remember(label, message.clone(), edit);
                        if let Some(key) = &selected
                            && let Some((outcome, named)) = named
                            && !named.is_empty()
                        {
                            view.focus_named(focus_generation, generation, key, outcome, named);
                        }
                        view.clear_identity_preview(cx);
                        // The checked group is out of date once some of it is named.
                        view.clear_focus_selection();
                        view.message = Some(message);
                        view.message_kind = kind;
                        if let Some(focus) = focus {
                            view.recheck_focus = Some(focus);
                            view.recheck_hidden = None;
                        }
                        view.state.update(cx, |state, cx| {
                            if let Some(request) = learning {
                                state.recheck_requested(request, cx);
                            } else if changed {
                                state.kick_jobs(cx);
                            }
                            state.refresh_review_count(cx);
                        });
                    }
                    Err(e) => {
                        if e.code() == "review_selection_changed" {
                            view.clear_focus_selection();
                            view.clear_identity_preview(cx);
                        } else if merging && e.code() == "invalid_input" {
                            view.clear_identity_preview(cx);
                        }
                        view.message_kind = StatusKind::Failed;
                        view.message = Some(ReviewText::failure(Key::ReviewDecisionError, &e));
                    }
                }
                view.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn replay_target(&self, redo: bool) -> Option<ReplayTarget> {
        let stack = if redo {
            &self.identity.redo_edits
        } else {
            &self.identity.undo_edits
        };
        stack
            .last()
            .map(|entry| ReplayTarget::Edit(entry.generation))
            .or_else(|| {
                (!redo)
                    .then(|| self.latest_live_naming.clone().map(ReplayTarget::Recording))
                    .flatten()
            })
    }

    pub(super) fn replay_shown(
        &mut self,
        redo: bool,
        shown: &ReplayTarget,
        cx: &mut Context<Self>,
    ) {
        if self.replay_target(redo).as_ref() == Some(shown) {
            self.replay_identity(redo, cx);
        } else {
            self.report_stale_selection(cx);
        }
    }

    pub(super) fn replay_identity(&mut self, redo: bool, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        let from = if redo {
            &mut self.identity.redo_edits
        } else {
            &mut self.identity.undo_edits
        };
        let Some(mut entry) = from.pop() else {
            if !redo && let Some(entry) = self.latest_live_naming.clone() {
                self.undo_recording_name(entry, cx);
            }
            return;
        };
        if let HistoryEdit::Short(receipt) = entry.edit {
            self.replay_short(receipt, entry.label, redo, cx);
            return;
        }
        self.begin_identity_edit(cx);
        self.clear_identity_preview(cx);
        self.end_naming(cx);
        self.message_kind = StatusKind::Pending;
        self.message = Some(
            if redo {
                Key::ReviewRedoing
            } else {
                Key::ReviewUndoing
            }
            .into(),
        );
        let lib = self.state.read(cx).library().clone();
        let task = cx.background_executor().spawn(async move {
            let HistoryEdit::Identity(edit) = &mut entry.edit else {
                unreachable!("handled above")
            };
            let result = edit.replay(&lib, redo);
            (entry, result)
        });
        cx.spawn(async move |view, cx| {
            let (entry, result) = task.await;
            view.update(cx, |view, cx| {
                view.identity.saving = false;
                let label = entry.label;
                match result {
                    Ok(()) => {
                        if let Some(focus) = &mut view.focus {
                            focus.replay_name(entry.generation, redo);
                        }
                        view.identity.push_entry(entry, !redo);
                        view.message_kind = StatusKind::Done;
                        let key = if redo {
                            Key::ReviewRedid
                        } else {
                            Key::ReviewUndid
                        };
                        view.message = Some(ReviewText::new(|locale| {
                            i18n::fmt_in(locale, key, &[("label", i18n::t_in(locale, label))])
                        }));
                        view.state.update(cx, |state, cx| {
                            state.kick_jobs(cx);
                            state.refresh_recheck(cx);
                            state.refresh_review_count(cx);
                        });
                    }
                    Err(e) => {
                        if e.code() != "identity_edit_changed" {
                            view.identity.push_entry(entry, redo);
                        }
                        view.message_kind = StatusKind::Failed;
                        view.message = Some(ReviewText::failure(
                            if redo {
                                Key::ReviewRedoError
                            } else {
                                Key::ReviewUndoError
                            },
                            &e,
                        ));
                    }
                }
                view.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn replay_short(
        &mut self,
        mut receipt: ops::BulkDismiss,
        label: Key,
        redo: bool,
        cx: &mut Context<Self>,
    ) {
        self.begin_identity_edit(cx);
        self.end_naming(cx);
        self.message_kind = StatusKind::Pending;
        self.message = Some(
            if redo {
                Key::ReviewRedoing
            } else {
                Key::ReviewUndoing
            }
            .into(),
        );
        let state = self.state.read(cx);
        let lib = state.library().clone();
        let data_dir = state.paths().data_dir.clone();
        let task = cx.background_executor().spawn(async move {
            let result = Config::load_effective(&data_dir)
                .and_then(|(config, _)| receipt.replay(&lib, &config, redo));
            (receipt, result)
        });
        cx.spawn(async move |view, cx| {
            let (receipt, result) = task.await;
            view.update(cx, |view, cx| {
                view.identity.saving = false;
                let mut keep = |edit: ops::BulkDismiss, into_redo| {
                    if !edit.is_empty() {
                        view.identity.edit_generation += 1;
                        view.identity.push_entry(
                            HistoryEntry {
                                generation: view.identity.edit_generation,
                                label,
                                outcome: Key::ReviewShortDone.into(),
                                edit: HistoryEdit::Short(edit),
                            },
                            into_redo,
                        );
                    }
                };
                keep(receipt, redo);
                match result {
                    Ok((outcome, opposite)) => {
                        keep(opposite, !redo);
                        view.finish_short_decision(redo, &outcome, cx);
                    }
                    Err(error) => {
                        view.message_kind = StatusKind::Failed;
                        view.message = Some(ReviewText::failure(
                            if redo {
                                Key::ReviewRedoDismissError
                            } else {
                                Key::ReviewUndoDismissError
                            },
                            &error,
                        ));
                        view.reload(cx);
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn undo_recording_name(&mut self, entry: super::RecordedSpeakerNaming, cx: &mut Context<Self>) {
        self.begin_identity_edit(cx);
        self.message_kind = StatusKind::Pending;
        self.message = Some(Key::ReviewUndoing.into());
        let lib = self.state.read(cx).library().clone();
        let task = cx.background_executor().spawn(async move {
            ops::with_index(&lib, |tx, index| {
                ops::undo_live_promotion(tx, index, &entry.meeting_id, &entry.naming)
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |view, cx| {
                view.identity.saving = false;
                let (kind, text) = match result {
                    Ok(_) => {
                        view.state.update(cx, |state, cx| {
                            state.kick_jobs(cx);
                            state.refresh_recheck(cx);
                            state.refresh_review_count(cx);
                        });
                        (StatusKind::Done, Key::ReviewUndidLive.into())
                    }
                    Err(error) => (
                        StatusKind::Failed,
                        ReviewText::failure(Key::ReviewUndoError, &error),
                    ),
                };
                view.message_kind = kind;
                view.message = Some(text);
                view.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::kit::dialog_gate::{click, draw};
    use crate::views::person_picker::fixtures::{self, sid};
    use broscribe_core::schema::Source;
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn explicitly_selected_profiles_use_the_review_confirmation_and_undo(cx: &mut TestAppContext) {
        use crate::views::retention_fixtures::{due_recording, retention_args, retention_cli};
        use gpui::component::Root;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, fixture) =
            fixtures::state_with_fake_cli(cx, dir.path(), retention_cli(dir.path()));
        let other = MeetingId::random();
        let audio = [&fixture.meeting, &other].map(|id| due_recording(&lib, id));
        ops::with_index(&lib, |tx, index| {
            let mut meeting = tx.load_meeting(&fixture.meeting)?;
            for id in [&fixture.ana, &fixture.jose] {
                let person = tx.library().load_person(id)?;
                meeting
                    .participants
                    .push(broscribe_core::schema::Participant {
                        person_id: Some(person.id),
                        name: Some(person.name),
                        ..Default::default()
                    });
            }
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let untouched = lib.load_meeting(&other).unwrap();
        cx.update(|cx| cx.bind_keys(crate::ui::keymap::key_bindings(cx)));
        app.update(cx, |state, cx| state.open_review(cx));
        let mut view = None;
        let window = cx.add_window(|window, cx| {
            let entity = cx.new(|cx| ReviewView::new(app.clone(), window, cx));
            view = Some(entity.clone());
            Root::new(entity, window, cx)
        });
        let view = view.unwrap();
        cx.run_until_parked();
        let pair = PersonPair::new(fixture.ana, fixture.jose);
        view.update(cx, |view, cx| {
            assert!(view.identity.snapshot.duplicates.is_empty());
            view.preview_people_merge(pair.clone(), cx);
            assert!(view.identity.comparing);
            view.select_tab(ReviewTab::Dismissed, cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert!(!view.identity.comparing);
            assert!(view.identity.manual_merge.is_none());
            assert_eq!(view.tab, ReviewTab::Dismissed);
            view.preview_people_merge(pair.clone(), cx);
            assert_eq!(view.tab, ReviewTab::Duplicates);
        });
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        draw(&mut visual);
        let keep = view.update(&mut visual, |view, _| {
            view.identity.manual_merge.as_ref().unwrap().keep.clone()
        });
        let source = if keep == pair.0 { pair.1 } else { pair.0 };
        assert!(lib.load_person(&source).is_ok());
        click(&mut visual, "duplicate-confirm-0", Role::Button);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let dialog = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .unwrap();
            assert!(dialog.description.contains("Keep the profile for"));
            assert!(dialog.description.contains("will be removed"));
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|id| id.to_string() == "duplicate-merge-no")
                            && node.focused() == Some(true)
                    })
            );
        });
        assert!(lib.load_person(&source).is_ok());
        click(&mut visual, "duplicate-merge-yes", Role::Button);
        visual.run_until_parked();
        assert!(lib.load_person(&source).is_err());
        let merged = lib.load_meeting(&fixture.meeting).unwrap();
        assert!(
            merged
                .participants
                .iter()
                .any(|entry| entry.person_id.as_ref() == Some(&keep))
        );
        assert!(
            merged
                .participants
                .iter()
                .all(|entry| entry.person_id.as_ref() != Some(&source))
        );
        click(&mut visual, "review-identity-undo", Role::Button);
        visual.run_until_parked();
        assert!(lib.load_person(&source).is_ok());
        assert_eq!(lib.load_meeting(&other).unwrap(), untouched);
        assert!(retention_args(dir.path()).is_empty());
        assert!(audio.iter().all(|path| path.is_file()));
    }

    #[gpui::test]
    fn merge_comparison_keeps_the_reviewed_profiles_across_a_refresh(cx: &mut TestAppContext) {
        use gpui::component::Root;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, fixture) = fixtures::state(cx, dir.path());
        for person in [&fixture.ana, &fixture.jose] {
            fixtures::enroll(&lib, person, &fixtures::voice(1.0));
        }
        app.update(cx, |state, cx| state.open_review_duplicates(cx));
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| ReviewView::new(app.clone(), window, cx));
            entity = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(1000.)));
        view.update(&mut visual, |view, cx| {
            view.rows.clear();
            view.primary_len = 0;
            assert_eq!(view.identity.snapshot.duplicates.len(), 1);
            cx.notify();
        });
        click(&mut visual, "duplicate-review-1", Role::Button);
        let metrics = |visual: &mut VisualTestContext| {
            let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
            tree.read(tree.find("duplicate-voice-1")).1.to_owned()
        };
        let original = metrics(&mut visual);
        let mut person = lib.load_person(&fixture.jose).unwrap();
        person.name = "José Updated".into();
        ops::with_index(&lib, |tx, index| {
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)
        })
        .unwrap();
        let mut fresh = load_review(&lib).unwrap();
        fresh.identity.duplicates[0].meeting_count += 1;
        let revision = fresh.identity.duplicates[0].revision.clone();
        view.update(&mut visual, |view, cx| {
            view.apply_rows(view.generation, Ok(fresh), cx);
            view.rows.clear();
            view.primary_len = 0;
            let shown = &view.identity.merge.as_ref().unwrap().preview;
            assert_ne!(shown.revision, revision);
            assert!(!shown.names.contains(&person.name));
        });
        assert_eq!(metrics(&mut visual), original);
        click(&mut visual, "duplicate-confirm-1", Role::Button);
        click(&mut visual, "duplicate-merge-yes", Role::Button);
        visual.run_until_parked();
        assert!(lib.load_person(&fixture.ana).is_ok());
        assert!(lib.load_person(&fixture.jose).is_ok());
        view.update(&mut visual, |view, _| {
            assert!(view.identity.merge.is_none());
            assert!(
                view.message()
                    .unwrap()
                    .contains("duplicate suggestion changed")
            );
        });
    }

    #[gpui::test]
    fn stale_separation_and_resume_cannot_write_against_changed_profiles(cx: &mut TestAppContext) {
        use super::super::tests::open_review_with;

        let (window, _, lib, fixture, _dir) = open_review_with(cx, |lib, fixture| {
            for person in [&fixture.ana, &fixture.jose] {
                fixtures::enroll(lib, person, &fixtures::voice(1.0));
            }
        });
        let duplicate = window
            .update(cx, |view, _, _| {
                view.identity.snapshot.duplicates[0].clone()
            })
            .unwrap();
        let mut person = lib.load_person(&fixture.jose).unwrap();
        person.name = "José Updated".into();
        lib.write(|tx| tx.save_person(&person)).unwrap();
        window
            .update(cx, |view, _, cx| {
                view.write_identity(
                    Write::Separate(duplicate.pair.clone(), duplicate.revision),
                    cx,
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |view, _, _| {
                assert!(
                    view.message()
                        .unwrap()
                        .contains("duplicate suggestion changed")
                );
            })
            .unwrap();

        // The current duplicate would be a valid fresh merge, but there is
        // no longer a matching pending operation to resume.
        let current = load_review(&lib).unwrap().identity.duplicates.remove(0);
        let spec = MergePeople {
            source: if current.keep == current.pair.0 {
                current.pair.1
            } else {
                current.pair.0
            },
            keep: current.keep,
            revision: current.revision,
        };
        window
            .update(cx, |view, _, cx| {
                view.write_identity(Write::ResumeMerge(spec), cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert!(lib.load_person(&fixture.ana).is_ok());
        assert!(lib.load_person(&fixture.jose).is_ok());
        window
            .update(cx, |view, _, _| {
                assert!(view.message().unwrap().contains("pending merge changed"));
            })
            .unwrap();
    }

    #[test]
    fn a_split_bulk_history_keeps_the_retry_and_opposite_within_the_limit() {
        let mut history = ReviewIdentity::default();
        let push = |history: &mut ReviewIdentity| {
            history.push(
                Key::ReviewShortHistory,
                Key::ReviewShortDone.into(),
                Some(HistoryEdit::Short(ops::BulkDismiss::default())),
            )
        };
        for _ in 0..HISTORY_LIMIT {
            push(&mut history);
        }
        let retry = history.undo_edits.last().unwrap().generation;
        // A partial undo keeps the retry and sends the successful subset to Redo.
        let mut opposite = history.undo_edits.last().unwrap().clone();
        history.edit_generation += 1;
        opposite.generation = history.edit_generation;
        history.push_entry(opposite, true);
        assert_eq!(history.undo_edits.last().unwrap().generation, retry);
        assert_eq!(history.redo_edits.last().unwrap().generation, retry + 1);
        let successful = history.redo_edits.pop().unwrap();
        history.push_entry(successful, false);
        assert_eq!(history.undo_edits.len(), HISTORY_LIMIT);
        push(&mut history);
        assert_eq!(history.undo_edits.len(), HISTORY_LIMIT);
    }

    #[gpui::test]
    fn an_old_history_control_cannot_undo_the_next_decision(cx: &mut TestAppContext) {
        use super::super::tests::open_review;

        let (window, _, lib, fixture, _dir) = open_review(cx);
        let record = |other: PersonId| {
            let pair = PersonPair::new(fixture.ana.clone(), other);
            ops::with_index(&lib, |tx, index| {
                ops::record_review_edit(tx, index, &fixtures::voice_model(), |tx, _| {
                    ops::dismiss_person_duplicate(tx, &pair)
                })
            })
            .unwrap()
            .1
        };
        let first = record(fixture.jose);
        let second = record(fixture.ana_other);
        window
            .update(cx, |view, _, cx| {
                assert!(first.is_some() && second.is_some());
                view.identity.remember(
                    Key::ReviewDifferentLabel,
                    Key::ReviewSeparated.into(),
                    first,
                );
                let shown = view.replay_target(false).unwrap();
                view.identity.remember(
                    Key::ReviewDifferentLabel,
                    Key::ReviewSeparated.into(),
                    second,
                );
                view.replay_shown(false, &shown, cx);
                assert!(!view.identity.saving);
                assert_eq!(view.identity.undo_edits.len(), 2);
                assert!(view.message().unwrap().contains("selection changed"));
            })
            .unwrap();
    }

    #[gpui::test]
    fn merge_confirmation_is_safe_on_enter_and_restores_focus_on_escape(cx: &mut TestAppContext) {
        use gpui::base::test_support::snapshots;
        use gpui::component::{Root, WindowExt as _};

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, fixture) = fixtures::state(cx, dir.path());
        cx.update(|cx| cx.bind_keys(crate::ui::keymap::key_bindings(cx)));
        let pair = PersonPair::new(fixture.ana.clone(), fixture.jose.clone());
        let keep_side = usize::from(pair.1 == fixture.ana);
        let mut names = ["José Example".into(), "José Example".into()];
        names[keep_side] = "Ana Example".into();
        let duplicate = PersonDuplicate {
            pair,
            names,
            companies: [None, None],
            roles: [None, None],
            keep: fixture.ana.clone(),
            keep_locked: false,
            samples: [None, None],
            sample_clips: [None, None],
            score: 0.97,
            meeting_count: 2,
            revision: "fixture".into(),
        };

        for identify in [false, true] {
            app.update(cx, |state, cx| {
                if identify {
                    state.open_identify(None, cx);
                } else {
                    state.open_review_duplicates(cx);
                }
            });
            let mut view = None;
            let window = cx.add_window(|window, cx| {
                let entity = cx.new(|cx| ReviewView::new(app.clone(), window, cx));
                view = Some(entity.clone());
                Root::new(entity, window, cx)
            });
            let view = view.unwrap();
            cx.run_until_parked();
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_resize(gpui::size(px(900.), px(1000.)));
            view.update(&mut visual, |view, cx| {
                view.rows.clear();
                view.primary_len = 0;
                let mut candidate = duplicate.clone();
                if identify {
                    view.names.unnamed_self = Some(fixture.ana.clone());
                    candidate.names[1 - keep_side] = "Moi".into();
                }
                view.identity.snapshot.duplicates = vec![candidate];
                cx.notify();
            });
            // Review reserves row zero for the pair explicitly chosen in People.
            let ix = usize::from(!identify);
            click(&mut visual, &format!("duplicate-review-{ix}"), Role::Button);
            let cancel_focused = |visual: &mut VisualTestContext| {
                visual.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    let dialog = tree
                        .nodes
                        .iter()
                        .find(|node| node.role == "AlertDialog")
                        .unwrap();
                    let locale = i18n::locale(cx);
                    let kept = if identify {
                        i18n::t_in(locale, Key::PeopleListMe)
                    } else {
                        "Ana Example"
                    };
                    let removed = if identify { "Moi" } else { "José Example" };
                    let distinguish = |name: &str, id: &PersonId| {
                        if kept == removed {
                            profile_name_in(locale, id, name)
                        } else {
                            name.to_owned()
                        }
                    };
                    assert!(dialog.description.contains(&i18n::fmt(
                        Key::ReviewMergeKept,
                        &[("kept", &distinguish(kept, &fixture.ana))],
                        cx
                    )));
                    assert!(dialog.description.contains(&i18n::fmt(
                        Key::ReviewMergeRemoved,
                        &[("removed", &distinguish(removed, &fixture.jose))],
                        cx
                    )));
                    assert!(snapshots(window).iter().any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|id| id.to_string() == "duplicate-merge-no")
                            && node.focused() == Some(true)
                    }));
                });
            };
            for key in ["enter", "escape"] {
                click(
                    &mut visual,
                    &format!("duplicate-confirm-{ix}"),
                    Role::Button,
                );
                for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
                    visual.update(|_, cx| {
                        i18n::apply_locale(locale, cx);
                    });
                    cancel_focused(&mut visual);
                }
                // Enter activates the focused Cancel button on key release.
                crate::ui::transient_editors::check::press(&mut visual, key);
                visual.run_until_parked();
                draw(&mut visual);
                assert!(lib.load_person(&fixture.jose).is_ok());
                visual.update(|window, cx| {
                    assert!(!window.has_active_dialog(cx), "{key}");
                    let view = view.read(cx);
                    assert!(view.duplicate_merge_focus.is_focused(window), "{key}");
                    assert_eq!(view.focus.is_some(), identify);
                    assert!(view.message.is_none());
                });
            }
        }
    }

    #[gpui::test]
    fn matching_voices_are_previewed_before_a_single_confirmation(cx: &mut TestAppContext) {
        let second = MeetingId::random();
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, fixture) = fixtures::state(cx, dir.path());
        let mut first = lib.load_meeting(&fixture.meeting).unwrap();
        fixtures::set_voice(&mut first, 1, &[1.0, 0.0]);
        first.speakers[0].talk_s = 45.0;
        let mut other = Meeting::new(second.clone(), Source::Import, first.started_at);
        other.title = Some("A different meeting".into());
        other.processing = first.processing.clone();
        other.speakers = vec![first.speakers[0].clone()];
        other.speakers[0].talk_s = 5.0;
        other.segments = vec![first.segments[0].clone()];
        ops::with_index(&lib, |tx, index| {
            tx.save_meeting(&first)?;
            index.upsert_meeting(tx, &first)?;
            tx.create_meeting_dir(&other)?;
            tx.save_meeting(&other)?;
            index.upsert_meeting(tx, &other)
        })
        .unwrap();
        app.update(cx, |state, cx| state.open_review(cx));
        let (review, visual) = kit::root_window(cx, 1280., 1080., |window, cx| {
            cx.new(|cx| ReviewView::new(app.clone(), window, cx))
        });
        visual.update(|window, cx| {
            review.update(cx, |view, cx| {
                view.focus_handle.focus(window, cx);
                let key = view.rows[0].key();
                assert_eq!(view.identity.snapshot.groups[&key].meeting_count(), 2);
                view.preview_identification(
                    key.clone(),
                    view.identity.snapshot.groups[&key].clone(),
                    PersonChoice::Existing(fixture.ana.clone()),
                    Some(ChoiceLabel::Person(PersonLabel::Name(
                        "Ana Silva".to_owned(),
                    ))),
                    cx,
                );
            })
        });
        for id in [&fixture.meeting, &second] {
            assert_eq!(
                lib.load_meeting(id)
                    .unwrap()
                    .speaker(sid(1))
                    .unwrap()
                    .assignment,
                Assignment::None
            );
        }
        draw(visual);
        // Returning to the preview must also retarget the row shortcuts.
        visual.simulate_keystrokes("down");
        assert_eq!(review.read_with(visual, |view, _| view.selected), 1);
        assert!(kit::tab_to(visual, "Link Ana Silva in 2 meetings"));
        assert_eq!(review.read_with(visual, |view, _| view.selected), 0);
        click(visual, "identify-confirm", Role::Button);
        for id in [&fixture.meeting, &second] {
            let meeting = lib.load_meeting(id).unwrap();
            let speaker = meeting.speaker(sid(1)).unwrap();
            assert_eq!(speaker.assignment, Assignment::Confirmed);
            assert_eq!(speaker.person_id.as_ref(), Some(&fixture.ana));
        }
    }
}
