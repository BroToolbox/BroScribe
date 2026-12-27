use std::collections::BTreeMap;

use broscribe_core::ops::IdentityOccurrence;
use broscribe_core::publication::TranscriptRevision;

use super::*;

#[derive(Clone)]
pub(in crate::views::review) struct RestoreOccurrence {
    key: RowKey,
    fence: SpeakerFence,
    revision: String,
    previous: DismissalTimes,
}

struct BatchResult {
    changed: Vec<RestoreOccurrence>,
    failed: Vec<broscribe_core::Error>,
    publications: BTreeMap<MeetingId, TranscriptRevision>,
}

#[derive(Default)]
struct RestoreResult {
    restored: usize,
    first_restored: Option<RowKey>,
    conflicts: usize,
    retry: Vec<RestoreOccurrence>,
    retry_cause: Option<broscribe_core::Error>,
}

impl RestoreResult {
    fn message_in(&self, locale: Locale, can_retry: bool) -> String {
        let counted = |key, n: usize| {
            let voices = i18n::plural_in(locale, PluralKey::ReviewVoices, n as u64);
            i18n::fmt_in(locale, key, &[("count", &voices)])
        };
        let mut message = counted(Key::ReviewBatchRestored, self.restored);
        if self.conflicts > 0 {
            message.push(' ');
            message.push_str(&counted(Key::ReviewBatchSkipped, self.conflicts));
        }
        if let Some(cause) = &self.retry_cause {
            message.push(' ');
            message.push_str(&failure_text(
                &counted(Key::ReviewBatchFailed, self.retry.len()),
                &review_cause_in(locale, cause),
                "",
            ));
        }
        if can_retry && !self.retry.is_empty() {
            message.push(' ');
            message.push_str(i18n::t_in(locale, Key::ReviewBatchRetry));
        }
        message
    }
}

impl ReviewView {
    pub(in crate::views::review::focus) fn focus_group_decision(
        &mut self,
        reject: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.focus_row().map(ReviewRow::key) else {
            return;
        };
        self.decide_voice(key, reject, cx);
    }

    pub(in crate::views::review) fn decide_voice(
        &mut self,
        key: RowKey,
        reject: bool,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        let Some(ix) = self.rows.iter().position(|row| row.key() == key) else {
            self.report_stale_selection(cx);
            return;
        };
        // The R shortcut can arrive even when there is no suggestion to reject.
        let person = if reject {
            let Some(person) = accept_target(&self.rows[ix].entry.item).cloned() else {
                return;
            };
            Some(person)
        } else {
            None
        };
        let staged = self.take_staged_name();
        let row = &self.rows[ix];
        if let Some(staged) = staged
            && (staged.key != key || row.speaker_revision().as_ref() != Some(&staged.revision))
        {
            self.report_stale_selection(cx);
            return;
        }
        let group = if self.focus.is_some() {
            self.displayed_group(&key)
        } else {
            self.identification_for(&key).map(|preview| &preview.group)
        };
        let Some(group) = group.cloned() else {
            let action = person.map_or(Action::Dismiss(true), Action::Reject);
            self.run_with(
                key,
                row.entry.item.meeting_title.clone(),
                row.fence.clone(),
                action,
                row.speaker_revision(),
                cx,
            );
            return;
        };
        let selected: Vec<_> = if let Some(preview) = self.identification_for(&key) {
            preview.selected().cloned().collect()
        } else {
            group
                .members
                .iter()
                .filter(|(occurrence, _)| self.focus_includes(&key, &occurrence.meeting_id))
                .map(|(occurrence, _)| occurrence.clone())
                .collect()
        };
        if selected.is_empty() {
            self.message_kind = StatusKind::Info;
            self.message = Some(Key::ReviewSelectMeeting.into());
            cx.notify();
            return;
        }

        let Some(fence) = row.fence.clone() else {
            return;
        };
        let app = self.state.read(cx);
        let library = app.library().clone();
        let config = app.config().clone();
        let cli = app.cli().clone();
        let meeting_title = row.entry.item.meeting_title.clone();
        let route = self.route_generation;
        let session = self.focus_generation;
        self.clear_identity_preview(cx);
        self.end_naming(cx);
        self.begin_identity_edit(cx);
        self.message = None;
        cx.notify();

        let locale = i18n::locale(cx);
        let task = cx.background_executor().spawn(async move {
            let result = apply_group(
                &library,
                &config,
                &group,
                &selected,
                person.as_ref(),
                locale,
            );
            if reject && let Ok(outcome) = &result {
                crate::views::apply_retention_after_edit(&cli, outcome.publications.values());
            }
            result
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |view, cx| {
                view.identity.saving = false;
                match result {
                    Ok(outcome) => {
                        let count = outcome.changed.len();
                        let action = if reject {
                            Key::ReviewRejectBatch
                        } else {
                            Key::ReviewDeferBatch
                        };
                        view.show_batch_result(action, count, &outcome.failed);
                        if !reject && count > 0 && view.route_generation == route {
                            view.focus_intend(session, &key, Outcome::CantTell);
                            view.offer_undo(key, meeting_title, fence, None, cx);
                            if let Some(undo) = &mut view.undo {
                                undo.group = Some(outcome.changed);
                            }
                        }
                    }
                    Err(error) => view.show_batch_error(Key::ReviewBatchError, &error),
                }
                view.clear_focus_selection();
                view.refresh_after_group(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(in crate::views::review) fn restore_group(
        &mut self,
        generation: u64,
        receipts: Vec<RestoreOccurrence>,
        cx: &mut Context<Self>,
    ) {
        let lib = self.state.read(cx).library().clone();
        self.playback.stop(&self.state, cx);
        // Keep the offer until we know which occurrences need a retry.
        self.identity.saving = true;
        self.message = None;
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            ops::with_index(&lib, |tx, index| {
                let mut batch = RestoreResult::default();
                for receipt in receipts {
                    let (meeting, speaker) = (&receipt.key.0, receipt.key.1);
                    let result = apply_review_dismissal(
                        tx,
                        index,
                        meeting,
                        speaker,
                        &receipt.fence,
                        Some(&receipt.revision),
                        ReviewDismissal::Replay(&receipt.previous),
                    )
                    .map(|(_, outcome)| outcome);
                    match result {
                        Ok(outcome) => {
                            if outcome.changed {
                                batch.restored += 1;
                                if !outcome.dismissed {
                                    batch.first_restored.get_or_insert(receipt.key);
                                }
                            }
                        }
                        Err(error)
                            if matches!(
                                error.code(),
                                "speaker_changed"
                                    | "speakers_regrouped"
                                    | "speakers_reanalysed"
                                    | "not_found"
                            ) =>
                        {
                            batch.conflicts += 1
                        }
                        Err(error) => {
                            batch.retry_cause.get_or_insert(error);
                            batch.retry.push(receipt);
                        }
                    }
                }
                Ok(batch)
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |view, cx| {
                view.identity.saving = false;
                match result {
                    Ok(batch) => {
                        view.message_kind = if batch.conflicts == 0 && batch.retry.is_empty() {
                            StatusKind::Done
                        } else {
                            StatusKind::Attention
                        };
                        let current = view
                            .undo
                            .as_ref()
                            .is_some_and(|undo| undo.generation == generation);
                        view.message =
                            Some(ReviewText::new(|locale| batch.message_in(locale, current)));
                        if current {
                            view.reselect = batch.first_restored;
                            if batch.retry.is_empty() {
                                view.undo = None;
                            } else if let Some(undo) = &mut view.undo {
                                undo.group = Some(batch.retry);
                            }
                        }
                    }
                    Err(error) => view.show_batch_error(Key::ReviewBatchRestoreError, &error),
                }
                view.refresh_after_group(cx);
            })
            .ok();
        })
        .detach();
    }

    fn show_batch_result(&mut self, action: Key, count: usize, failures: &[broscribe_core::Error]) {
        self.message_kind = if failures.is_empty() {
            StatusKind::Done
        } else {
            StatusKind::Attention
        };
        self.message = Some(ReviewText::new(|locale| {
            let action = i18n::t_in(locale, action);
            let changed = i18n::plural_in(locale, PluralKey::ReviewVoices, count as u64);
            let Some(first) = failures.first() else {
                return format!("{action} {changed}.");
            };
            let failed = i18n::plural_in(locale, PluralKey::ReviewVoices, failures.len() as u64);
            i18n::fmt_in(
                locale,
                Key::ReviewBatchPartial,
                &[
                    ("action", action),
                    ("changed", &changed),
                    ("count", &failed),
                    ("first", &review_cause_in(locale, first)),
                ],
            )
        }));
    }

    fn show_batch_error(&mut self, heading: Key, error: &broscribe_core::Error) {
        self.message_kind = StatusKind::Failed;
        self.message = Some(ReviewText::failure(heading, error));
    }

    fn refresh_after_group(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.kick_jobs(cx);
            state.refresh_review_count(cx);
        });
        self.reload(cx);
    }
}

fn apply_group(
    lib: &Library,
    config: &Config,
    group: &identity::Group,
    selected: &[IdentityOccurrence],
    person: Option<&PersonId>,
    locale: Locale,
) -> Result<BatchResult> {
    ops::with_index(lib, |tx, index| {
        // Check every selection against the queue as it is under the writer
        // lock before any occurrence can change.
        group.validate(tx.library(), index, config, locale)?;
        let model = &config.profile.speaker_embedding;
        let thresholds = config.thresholds(model);
        let mut result = BatchResult {
            changed: Vec::new(),
            failed: Vec::new(),
            publications: BTreeMap::new(),
        };
        for occurrence in selected {
            let (meeting, speaker) = occurrence.key();
            let change = (|| {
                let before = tx.library().load_meeting(meeting)?;
                let fence = SpeakerFence::of(&before);
                let previous = if let Some(person) = person {
                    reject_occurrence(
                        tx,
                        index,
                        meeting,
                        speaker,
                        person,
                        model,
                        thresholds.as_ref(),
                    )?;
                    Vec::new()
                } else {
                    let outcome = ops::dismiss_review(tx, index, meeting, speaker, &fence)?;
                    group_dismissal_times(&before, outcome.speaker_id)
                };
                let after = tx.library().load_meeting(meeting)?;
                if person.is_some() && after == before {
                    return Ok(None);
                }
                let saved = after.speaker(speaker).ok_or_else(|| {
                    broscribe_core::Error::NotFound(
                        i18n::t_in(locale, Key::ReviewMissingVoice).into(),
                    )
                })?;
                if person.is_some() {
                    result
                        .publications
                        .insert(meeting.clone(), TranscriptRevision::capture(&after)?);
                }
                Ok(Some(RestoreOccurrence {
                    key: (meeting.clone(), speaker),
                    fence: SpeakerFence::of(&after),
                    revision: ops::speaker_revision(&after, saved),
                    previous,
                }))
            })();
            match change {
                Ok(Some(receipt)) => result.changed.push(receipt),
                Ok(None) => {}
                Err(error) => result.failed.push(error),
            }
        }
        Ok(result)
    })
}

pub(in crate::views::review) fn reject_occurrence(
    tx: &mut broscribe_core::WriteTx<'_>,
    index: &mut broscribe_core::index::Index,
    meeting: &MeetingId,
    speaker: SpeakerId,
    person: &PersonId,
    model: &str,
    thresholds: Option<&broscribe_core::config::Thresholds>,
) -> Result<()> {
    let rejected = ops::reject_suggestion(
        tx,
        index,
        meeting,
        speaker,
        Some(person.as_str()),
        model,
        thresholds,
    )?;
    if !rejected.separated.is_empty() {
        broscribe_core::queue::request_vectors(tx, meeting, None)?;
    }
    Ok(())
}
