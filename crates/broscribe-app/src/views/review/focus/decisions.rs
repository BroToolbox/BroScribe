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
    failed: Vec<String>,
    publications: BTreeMap<MeetingId, TranscriptRevision>,
}

#[derive(Default)]
struct RestoreResult {
    restored: usize,
    conflicts: usize,
    retry: Vec<RestoreOccurrence>,
    retry_cause: Option<String>,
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
        let staged = self.take_staged_name();
        let Some(row) = self.rows.iter().find(|row| row.key() == key) else {
            self.report_stale_selection(cx);
            return;
        };
        if let Some(staged) = staged
            && (staged.key != key || row.speaker_revision().as_ref() != Some(&staged.revision))
        {
            self.report_stale_selection(cx);
            return;
        }
        let person = if reject {
            let Some(person) = accept_target(&row.entry.item).cloned() else {
                return;
            };
            Some(person)
        } else {
            None
        };
        let group = if self.focus.is_some() {
            self.displayed_group(&key)
        } else {
            self.identification_for(&key).map(|preview| &preview.group)
        };
        let Some(group) = group.cloned() else {
            let action = person.map_or(Action::Dismiss(true), Action::Reject);
            self.run_with(
                key,
                speaker_label(&row.entry.item),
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
            self.message = Some("Select at least one meeting.".into());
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
        let label = speaker_label(&row.entry.item);
        let route = self.route_generation;
        self.clear_identity_preview();
        self.end_naming(cx);
        self.playback.stop(&self.state, cx);
        self.undo = None;
        self.message = None;
        self.identity.saving = true;
        cx.notify();

        let task = cx.background_executor().spawn(async move {
            let result = apply_group(&library, &config, &group, &selected, person.as_ref());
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
                            "Rejected the suggestion for"
                        } else {
                            "Set aside"
                        };
                        view.show_batch_result(action, count, &outcome.failed);
                        if !reject && count > 0 && view.route_generation == route {
                            view.focus_intend(&key, "Can’t tell");
                            view.offer_undo(key, label, fence, None, cx);
                            if let Some(undo) = &mut view.undo {
                                undo.group = Some(outcome.changed);
                            }
                        }
                    }
                    Err(error) => {
                        view.show_batch_error("Couldn't update the selected voices.", &error)
                    }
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
        self.identity.saving = true;
        self.message = None;
        cx.notify();
        let task = cx.background_executor().spawn(async move {
            ops::with_index(&lib, |tx, index| {
                let mut batch = RestoreResult::default();
                for receipt in receipts {
                    let (meeting, speaker) = (&receipt.key.0, receipt.key.1);
                    let result = tx.load_meeting(meeting).and_then(|current| {
                        ops::check_speaker_revision(&current, speaker, &receipt.revision)?;
                        ops::restore_review_dismissals(
                            tx,
                            index,
                            meeting,
                            speaker,
                            &receipt.fence,
                            &receipt.previous,
                        )
                    });
                    match result {
                        Ok(outcome) => batch.restored += usize::from(outcome.changed),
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
                            batch
                                .retry_cause
                                .get_or_insert_with(|| core_user_text(&error));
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
                        let voices =
                            |n: usize| crate::ui::format::count(n as u64, "voice", "voices");
                        let mut message = format!("Restored {}.", voices(batch.restored));
                        if batch.conflicts > 0 {
                            message.push_str(&format!(
                                " Skipped {} because the meeting or speaker changed.",
                                voices(batch.conflicts)
                            ));
                        }
                        if let Some(cause) = batch.retry_cause {
                            let heading =
                                format!("Couldn’t restore {}.", voices(batch.retry.len()));
                            message.push(' ');
                            message.push_str(&failure_text(&heading, &cause, ""));
                        }
                        if view
                            .undo
                            .as_ref()
                            .is_some_and(|undo| undo.generation == generation)
                        {
                            if batch.retry.is_empty() {
                                view.undo = None;
                            } else if let Some(undo) = &mut view.undo {
                                undo.group = Some(batch.retry);
                                message.push_str(" Choose Undo to retry.");
                            }
                        }
                        view.message = Some(message);
                    }
                    Err(error) => {
                        view.show_batch_error("Couldn't restore the selected voices.", &error)
                    }
                }
                view.refresh_after_group(cx);
            })
            .ok();
        })
        .detach();
    }

    fn show_batch_result(&mut self, action: &str, count: usize, failures: &[String]) {
        let changed = crate::ui::format::count(count as u64, "voice", "voices");
        self.message_kind = if failures.is_empty() {
            StatusKind::Done
        } else {
            StatusKind::Attention
        };
        self.message = Some(failures.first().map_or_else(
            || format!("{action} {changed}."),
            |first| {
                format!(
                    "{action} {changed}. {} could not be updated. {first}",
                    crate::ui::format::count(failures.len() as u64, "voice", "voices")
                )
            },
        ));
    }

    fn show_batch_error(&mut self, heading: &str, error: &broscribe_core::Error) {
        self.message_kind = StatusKind::Failed;
        self.message = Some(failure_text(heading, &core_user_text(error), ""));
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
) -> Result<BatchResult> {
    ops::with_index(lib, |tx, index| {
        // Check every selection against one canonical queue read under the
        // writer lock before any occurrence can change.
        group.validate(tx.library(), config)?;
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
                    previous_dismissals(&before, &outcome)
                };
                let after = tx.library().load_meeting(meeting)?;
                if person.is_some() && after == before {
                    return Ok(None);
                }
                let saved = after.speaker(speaker).ok_or_else(|| {
                    broscribe_core::Error::NotFound(
                        "A matching voice vanished while updating it.".into(),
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
                Err(error) => result.failed.push(core_user_text(&error)),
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
