//! Meeting edits that can be replayed against the same library field.

use super::*;
use crate::views::speaker_review::{DismissalTimes, group_dismissal_times};
use broscribe_core::lifecycle::{MeetingTitle, journal_root, restore_meeting_title_checked};
use broscribe_core::schema::{Action, Bookmark, Recording, RetentionOverride, UtterancePerson};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Scope {
    Title,
    Start,
    Tags,
    Action(String),
    Line {
        fingerprints: Vec<SegmentFingerprint>,
        fence: SpeakerFence,
    },
    Dismiss {
        speaker: SpeakerId,
        fence: SpeakerFence,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Value {
    Title(MeetingTitle),
    Start(ops::MeetingStart),
    Tags(Vec<String>, Vec<String>),
    Action(Box<Action>),
    Line(Vec<UtterancePerson>),
    Dismiss(DismissalTimes),
}

#[derive(Clone)]
pub(super) struct Step {
    pub(super) target: EditTarget,
    pub(super) kind: MeetingEditKind,
    id: u64,
    operation: Operation,
}

impl Step {
    fn new(target: EditTarget, kind: MeetingEditKind, operation: Operation) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            target,
            kind,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            operation,
        }
    }

    pub(super) fn menu_step(&self) -> MeetingEditMenuStep {
        MeetingEditMenuStep {
            id: self.id,
            kind: self.kind,
        }
    }
}

#[derive(Clone)]
enum Operation {
    Fields(FieldEdit),
    Identity(Box<ops::ReviewEdit>),
    RecordingKeep(Box<Recording>),
    /// How many were like it, and whether the edit removed it.
    Bookmark(Bookmark, usize, bool),
}

#[derive(Clone)]
pub(super) struct FieldEdit {
    scope: Scope,
    current: Value,
    restore: Value,
}

/// What to say about a saved date: `saved` or that the recording is kept, and
/// then what the save left unfinished.
pub(super) fn date_notice(outcome: &ops::StartOutcome, saved: Key) -> Notice {
    Notice::Saved {
        edit: SavedEdit::Date {
            saved: if outcome.recording_kept {
                Key::MeetingEditDateSavedKept
            } else {
                saved
            },
            suffix: saved_transcript::unfinished(&outcome.followup_warnings),
        },
        refresh_failed: false,
    }
}

fn changed() -> Error {
    Error::Service {
        code: "meeting_edit_changed",
        message: "The edited value changed.".into(),
    }
}

impl Scope {
    pub(super) fn read(&self, meeting: &Meeting) -> Result<Value> {
        Ok(match self {
            Self::Title => Value::Title(meeting.into()),
            Self::Start => Value::Start(meeting.into()),
            Self::Tags => Value::Tags(meeting.tags.clone(), meeting.tags_removed.clone()),
            Self::Action(id) => Value::Action(Box::new(
                meeting
                    .enrichment
                    .as_ref()
                    .and_then(|result| result.actions.iter().find(|action| &action.id == id))
                    .cloned()
                    .ok_or_else(changed)?,
            )),
            Self::Line {
                fingerprints,
                fence,
            } => {
                ops::check_speaker_fence(meeting, fence)?;
                // The replay must still refer to the same words and recording times.
                fn fp_key(fp: &SegmentFingerprint) -> (&str, u64, u64, &str) {
                    (
                        fp.track.as_str(),
                        fp.start.to_bits(),
                        fp.end.to_bits(),
                        fp.text_sha256.as_str(),
                    )
                }
                let spans: std::collections::HashSet<_> = fingerprints
                    .iter()
                    .map(|fp| (fp.track.as_str(), fp.start.to_bits(), fp.end.to_bits()))
                    .collect();
                let actual: Vec<_> = meeting
                    .segments
                    .iter()
                    .filter(|s| {
                        spans.contains(&(s.track.as_str(), s.start.to_bits(), s.end.to_bits()))
                    })
                    .map(ops::segment_fingerprint)
                    .collect();
                let actual_keys: std::collections::HashSet<_> = actual.iter().map(fp_key).collect();
                if !fingerprints
                    .iter()
                    .all(|fp| actual_keys.contains(&fp_key(fp)))
                {
                    return Err(changed());
                }
                let wanted: std::collections::HashSet<_> =
                    fingerprints.iter().map(fp_key).collect();
                Value::Line(
                    meeting
                        .utterance_people
                        .iter()
                        .filter(|o| {
                            wanted.contains(&(
                                o.track.as_str(),
                                o.start.to_bits(),
                                o.end.to_bits(),
                                o.text_sha256.as_str(),
                            ))
                        })
                        .cloned()
                        .collect(),
                )
            }
            Self::Dismiss { speaker, fence } => {
                ops::check_speaker_fence(meeting, fence)?;
                if meeting.speaker(*speaker).is_none() {
                    return Err(changed());
                }
                Value::Dismiss(group_dismissal_times(meeting, *speaker))
            }
        })
    }

    pub(super) fn load(&self, lib: &Library, id: &MeetingId) -> Result<Value> {
        self.read(&lib.load_meeting_without_words(id)?)
    }

    pub(super) fn record<T>(
        self,
        tx: &mut broscribe_core::WriteTx<'_>,
        id: &MeetingId,
        work: impl FnOnce(&mut broscribe_core::WriteTx<'_>) -> Result<T>,
    ) -> Result<(T, Option<FieldEdit>)> {
        let before = self.load(tx.library(), id).ok();
        let result = work(tx)?;
        let edit = before.and_then(|restore| {
            let current = self.load(tx.library(), id).ok()?;
            self.pair([restore, current])
        });
        Ok((result, edit))
    }

    fn pair(self, [restore, current]: [Value; 2]) -> Option<FieldEdit> {
        (current != restore).then_some(FieldEdit {
            scope: self,
            current,
            restore,
        })
    }

    /// Only the writer can supply these values. Missing or invalid receipts
    /// never authorize undo, even when the command itself succeeded.
    fn cli_edit(self, history: serde_json::Value) -> Option<FieldEdit> {
        let pair = match self {
            Self::Title => serde_json::from_value::<[MeetingTitle; 2]>(history)
                .ok()?
                .map(Value::Title),
            Self::Line { .. } => serde_json::from_value::<[Vec<UtterancePerson>; 2]>(history)
                .ok()?
                .map(Value::Line),
            _ => return None,
        };
        self.pair(pair)
    }

    pub(super) fn record_cli<T>(
        self,
        reply: std::result::Result<(T, serde_json::Value), CliError>,
    ) -> (std::result::Result<T, CliError>, Option<FieldEdit>) {
        match reply {
            Ok((value, history)) => (Ok(value), self.cli_edit(history)),
            Err(error) => (Err(error), None),
        }
    }
}

impl FieldEdit {
    fn check(&self, lib: &Library, id: &MeetingId) -> Result<()> {
        if self.scope.load(lib, id).ok().as_ref() == Some(&self.current) {
            Ok(())
        } else {
            Err(changed())
        }
    }

    /// The value afterwards, and for a date what its write did.
    fn apply(
        &self,
        lib: &Library,
        data_dir: &Path,
        id: &MeetingId,
    ) -> Result<(Value, Option<ops::StartOutcome>)> {
        if let Value::Title(title) = &self.restore {
            return restore_meeting_title_checked(lib, &journal_root(data_dir), id, title, || {
                self.check(lib, id)
            })
            .map(|title| (Value::Title(title), None));
        }
        ops::with_index_checked(
            lib,
            || self.check(lib, id),
            |tx, index| {
                match (&self.scope, &self.restore) {
                    (Scope::Tags, Value::Tags(tags, removed)) => {
                        let mut meeting = tx.library().load_meeting(id)?;
                        meeting.tags.clone_from(tags);
                        meeting.tags_removed.clone_from(removed);
                        meeting.updated_at = broscribe_core::schema::now();
                        tx.save_meeting(&meeting)?;
                        index.upsert_meeting(tx, &meeting)?;
                    }
                    (Scope::Start, Value::Start(start)) => {
                        let date = ops::set_meeting_start(tx, index, data_dir, id, start)?;
                        return Ok((Value::Start(start.clone()), Some(date)));
                    }
                    (Scope::Action(action), Value::Action(previous)) => {
                        // Summary regeneration preserves user-edited statuses.
                        // Undo must also restore who supplied the original.
                        ops::restore_action_status(
                            tx,
                            index,
                            id,
                            action,
                            previous.status,
                            previous.status_source,
                            previous.status_updated_at,
                        )?;
                    }
                    (Scope::Line { fingerprints, .. }, Value::Line(overlays)) => {
                        let person = overlays.first().map(|overlay| &overlay.person_id);
                        if let Some(person) = person {
                            if overlays.len() != fingerprints.len()
                                || overlays.iter().any(|overlay| &overlay.person_id != person)
                            {
                                return Err(changed());
                            }
                            tx.library().load_person(person)?;
                            if ops::forgotten_since(tx.library(), person.as_str())?
                                .is_some_and(|at| overlays.iter().any(|line| line.at <= at))
                            {
                                return Err(changed());
                            }
                        }
                        ops::set_utterance_people(
                            tx,
                            index,
                            id,
                            fingerprints,
                            person.map(PersonId::as_str),
                            &broscribe_core::config::Config::load_effective(data_dir)?
                                .0
                                .profile
                                .speaker_embedding,
                        )?;
                    }
                    (Scope::Dismiss { speaker, fence }, Value::Dismiss(members)) => {
                        if members.iter().all(|(_, at)| at.is_some()) {
                            // A fresh dismissal starts a new retention grace period.
                            ops::dismiss_review(tx, index, id, *speaker, fence)?;
                        } else {
                            ops::restore_review_dismissals(
                                tx, index, id, *speaker, fence, members,
                            )?;
                        }
                    }
                    _ => return Err(changed()),
                }
                Ok((self.scope.load(lib, id)?, None))
            },
        )
    }
}

fn replay_status(redo: bool) -> Key {
    if redo {
        Key::MeetingEditRedone
    } else {
        Key::MeetingEditUndone
    }
}

fn replay_stale(redo: bool) -> Notice {
    Notice::Failure(if redo {
        Key::MeetingFailureRedoStale
    } else {
        Key::MeetingFailureUndoStale
    })
}

fn replay_failed(redo: bool, error: &Error) -> Notice {
    let action = if redo {
        Key::MeetingFailureRedo
    } else {
        Key::MeetingFailureUndo
    };
    Notice::FailedWithCause(Some(action), MeetingCause::from_core(error))
}

impl MeetingView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_reversible_write<T: Send + 'static>(
        &mut self,
        target: EditTarget,
        scope: Scope,
        kind: MeetingEditKind,
        wait: Key,
        window: &Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Library, Scope) -> Result<(T, Option<FieldEdit>)> + Send + 'static,
        finish: impl FnOnce(&mut Self, Result<T>, &mut Window, &mut Context<Self>) -> Notice + 'static,
    ) {
        let history_target = target.clone();
        self.run_write_then(
            target,
            wait,
            window,
            cx,
            move |lib| work(lib, scope),
            move |view, result, window, cx| match result {
                Ok((result, edit)) => {
                    let mut notice = finish(view, Ok(result), window, cx);
                    if notice.succeeded()
                        && let Some(edit) = edit
                    {
                        let step = Step::new(history_target, kind, Operation::Fields(edit));
                        if let Notice::LineNamed { step: receipt, .. } = &mut notice {
                            *receipt = Some(step.menu_step());
                        }
                        view.undo_edits.push(step);
                        view.redo_edits.clear();
                    }
                    notice
                }
                Err(error) => finish(view, Err(error), window, cx),
            },
        );
    }

    pub(super) fn remember_identity(
        &mut self,
        target: EditTarget,
        kind: MeetingEditKind,
        edit: Option<ops::ReviewEdit>,
    ) -> Option<MeetingEditMenuStep> {
        let step = Step::new(target, kind, Operation::Identity(Box::new(edit?)));
        let receipt = step.menu_step();
        self.undo_edits.push(step);
        self.redo_edits.clear();
        Some(receipt)
    }

    pub(super) fn remember_bookmark(
        &mut self,
        target: EditTarget,
        mark: Bookmark,
        copies: usize,
        removed: bool,
    ) {
        let step = Step::new(
            target,
            MeetingEditKind::Bookmark,
            Operation::Bookmark(mark, copies, removed),
        );
        self.undo_edits.push(step);
        self.redo_edits.clear();
    }

    pub(super) fn remember_recording_keep(&mut self, kind: MeetingEditKind, recording: Recording) {
        self.undo_edits.push(Step::new(
            EditTarget::Recording,
            kind,
            Operation::RecordingKeep(Box::new(recording)),
        ));
        self.redo_edits.clear();
    }

    pub(super) fn replay_edit(&mut self, redo: bool, window: &Window, cx: &mut Context<Self>) {
        let step = if redo {
            self.redo_edits.last()
        } else {
            self.undo_edits.last()
        };
        let Some(mut step) = step.cloned() else {
            if !redo && let Some(naming) = self.latest_live_naming() {
                let id = self.meeting_id.clone();
                self.run_write_then(
                    EditTarget::Speaker(naming.speaker_id),
                    Key::MeetingWaitSave,
                    window,
                    cx,
                    move |lib| {
                        ops::with_index(lib, |tx, index| {
                            ops::undo_live_promotion(tx, index, &id, &naming)
                        })
                    },
                    |view, result, _, cx| match result {
                        Ok(_) => {
                            view.state.update(cx, |state, cx| {
                                state.kick_jobs(cx);
                                state.refresh_recheck(cx);
                            });
                            Notice::Done(Key::ReviewUndidLive)
                        }
                        Err(error) => {
                            Notice::FailedWithCause(None, MeetingCause::from_core(&error))
                        }
                    },
                );
                return;
            }
            cx.propagate();
            return;
        };
        if let Operation::RecordingKeep(expected) = &step.operation {
            let keep = expected.retention_override != Some(RetentionOverride::Keep);
            self.run_recording_keep(keep, (**expected).clone(), Some(redo), window, cx);
            return;
        }
        let id = self.meeting_id.clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        self.next_write_from_voice_review = matches!(
            &step.target,
            EditTarget::Speaker(speaker) if self.voice_review_owns_status(*speaker)
        );
        self.run_write_then(
            step.target.clone(),
            Key::MeetingWaitSave,
            window,
            cx,
            move |lib| {
                let mut warnings = Vec::new();
                let result = match &mut step.operation {
                    Operation::Fields(edit) => edit
                        .apply(lib, &data_dir, &id)
                        .map(|current| (Some(current), None)),
                    Operation::Identity(edit) => edit
                        .replay_with_followup(lib, redo)
                        .map(|vector_err| (None, vector_err)),
                    Operation::Bookmark(mark, like, removed) => {
                        ops::with_index(lib, |tx, index| {
                            let (remove, copies) = (*removed == redo, Some(*like));
                            warnings = ops::edit_bookmark(tx, index, &id, mark, remove, copies)?.2;
                            Ok((None, None))
                        })
                    }
                    Operation::RecordingKeep(_) => {
                        unreachable!("recording history uses its checked write")
                    }
                };
                Ok((step, result, warnings))
            },
            move |view, result, _, cx| {
                let (from, to) = if redo {
                    (&mut view.redo_edits, &mut view.undo_edits)
                } else {
                    (&mut view.undo_edits, &mut view.redo_edits)
                };
                let (mut step, result, warnings) = match result {
                    Ok(result) => result,
                    Err(error) => {
                        return Notice::FailedWithCause(None, MeetingCause::from_core(&error));
                    }
                };
                from.pop();
                match result {
                    Ok((current, vector_err)) => {
                        let mut date = None;
                        if let (Operation::Fields(edit), Some((current, outcome))) =
                            (&mut step.operation, current)
                        {
                            date = outcome;
                            // Replaying a field write can assign a new timestamp.
                            for other in from.iter_mut().chain(to.iter_mut()) {
                                if let Operation::Fields(other) = &mut other.operation
                                    && other.scope == edit.scope
                                    && other.current == edit.restore
                                {
                                    other.current = current.clone();
                                }
                            }
                            edit.restore = std::mem::replace(&mut edit.current, current);
                        }
                        let recheck = matches!(
                            step.operation,
                            Operation::Identity(_)
                                | Operation::Fields(FieldEdit {
                                    scope: Scope::Line { .. },
                                    ..
                                })
                        );
                        to.push(step);
                        if recheck {
                            view.state.update(cx, |state, cx| state.refresh_recheck(cx));
                        }
                        let base = replay_status(redo);
                        if vector_err.is_some() || recheck {
                            view.finish_vector_refresh(vector_err, SavedEdit::Message(base), cx)
                        } else if let Some(date) = date {
                            date_notice(&date, base)
                        } else {
                            Notice::Done(saved_transcript::unfinished(&warnings).unwrap_or(base))
                        }
                    }
                    Err(error)
                        if matches!(
                            error.code(),
                            "meeting_edit_changed" | "identity_edit_changed" | "bookmark_changed"
                        ) =>
                    {
                        replay_stale(redo)
                    }
                    Err(error) => {
                        if let Some(notice) = Notice::published_action_warning(&error) {
                            return notice;
                        }
                        from.push(step);
                        replay_failed(redo, &error)
                    }
                }
            },
        );
    }

    pub(super) fn finish_recording_keep_replay(
        &mut self,
        redo: bool,
        result: Result<Recording>,
    ) -> Notice {
        let (from, to) = if redo {
            (&mut self.redo_edits, &mut self.undo_edits)
        } else {
            (&mut self.undo_edits, &mut self.redo_edits)
        };
        match result {
            Ok(recording) => {
                let mut step = from.pop().expect("recording edit being replayed");
                step.operation = Operation::RecordingKeep(Box::new(recording));
                to.push(step);
                Notice::Done(replay_status(redo))
            }
            Err(error) if error.code() == "meeting_edit_changed" => {
                from.pop();
                replay_stale(redo)
            }
            Err(error) => replay_failed(redo, &error),
        }
    }

    fn latest_live_naming(&self) -> Option<broscribe_core::live_identity::LiveSpeakerNaming> {
        broscribe_core::live_identity::speaker_namings(&self.data.as_ref()?.meeting)
            .into_iter()
            .max_by_key(|naming| naming.promotion.at)
    }

    pub(super) fn speaker_history_buttons(&self, cx: &Context<Self>) -> gpui::Div {
        let locale = i18n::locale(cx);
        let render = |redo: bool, id, label: &'static str, step: Option<&Step>| {
            let live = !redo && step.is_none() && self.latest_live_naming().is_some();
            let action = if live {
                i18n::t(Key::ReviewUndoLive, cx).to_owned()
            } else {
                step.map_or_else(
                    || label.to_owned(),
                    |step| {
                        i18n::fmt_in(
                            locale,
                            if redo {
                                Key::MenuEditRedoNamed
                            } else {
                                Key::MenuEditUndoNamed
                            },
                            &[("step", step.kind.label_in(locale))],
                        )
                    },
                )
            };
            let hint = if step.is_some() || live {
                action.clone()
            } else if redo {
                i18n::t(Key::MenuReasonNothingToRedo, cx).to_owned()
            } else {
                i18n::t(Key::MenuReasonNothingToUndo, cx).to_owned()
            };
            button(
                id,
                label,
                self.busy.is_none() && (step.is_some() || live),
                cx,
                move |this: &mut Self, window, cx| this.replay_edit(redo, window, cx),
            )
            .small()
            .ghost()
            .icon(if redo {
                gpui::assets::IconName::Redo
            } else {
                gpui::assets::IconName::Undo
            })
            .accessibility_label(action)
            .tooltip(hint)
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(render(
                false,
                "speakers-undo",
                i18n::t(Key::MenuEditUndo, cx),
                self.undo_edits.last(),
            ))
            .child(render(
                true,
                "speakers-redo",
                i18n::t(Key::MenuEditRedo, cx),
                self.redo_edits.last(),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::lifecycle::{
        RECORD_MEETING_ID_FILE, SESSION_MANIFEST, SESSION_MANIFEST_VERSION, read_session_title,
        session_dir, set_meeting_title,
    };
    use broscribe_core::queue::{Queue, RECORD_PROVISIONAL_KIND};
    use broscribe_core::schema::{ProcessingStatus, Source, TitleSource};

    #[test]
    fn an_unfinished_save_is_added_to_what_happened_to_the_date() {
        let outcome = ops::StartOutcome {
            meeting_id: MeetingId::random(),
            started_at: broscribe_core::schema::now(),
            delete_after: None,
            recording_kept: true,
            followup_warnings: vec!["meeting_save_incomplete"],
        };
        let notice = date_notice(&outcome, Key::MeetingEditDateSaved);
        assert!(notice.succeeded(), "it has its Undo");
        let text = notice.text_in(Locale::EnUs, None, None, None);
        for key in [Key::MeetingEditDateSavedKept, Key::MeetingVoiceIncomplete] {
            assert!(text.contains(i18n::t_in(Locale::EnUs, key)), "{text}");
        }
    }

    #[test]
    fn undo_of_a_date_goes_back_to_what_the_write_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let at = |s| chrono::DateTime::parse_from_rfc3339(s).unwrap();
        let meeting = Meeting::new(
            MeetingId::random(),
            Source::Import,
            at("2026-05-01T09:00:00Z"),
        );
        ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        // Another program holds the library and changes the date first.
        let theirs = at("2026-04-01T09:00:00Z");
        let (locked, held) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                ops::with_index(&lib, |tx, index| {
                    locked.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(300));
                    ops::set_meeting_start(tx, index, dir.path(), &meeting.id, &theirs.into())
                })
                .unwrap();
            });
            held.recv().unwrap();
            let ours = at("2026-03-01T09:00:00Z");
            let (_, edit) = edit_start(&lib, dir.path(), &meeting.id, ours).unwrap();
            let edit = edit.unwrap();
            edit.apply(&lib, dir.path(), &meeting.id).unwrap();
        });
        assert_eq!(lib.load_meeting(&meeting.id).unwrap().started_at, theirs);
    }

    #[test]
    fn an_intervening_rename_cannot_be_undone_as_our_edit() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let mut meeting = Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.processing.status = ProcessingStatus::Done;
        meeting.set_user_title(Some("Original".into()));
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let journal = journal_root(dir.path());
        let (_, pair) = broscribe_core::lifecycle::set_meeting_title_with_history_checked(
            &lib,
            &journal,
            &meeting.id,
            "Our title",
            || Ok(()),
        )
        .unwrap();
        assert_eq!(pair[0], MeetingTitle::from(&meeting));
        set_meeting_title(&lib, &journal, &meeting.id, "External title").unwrap();
        let edit = Scope::Title.cli_edit(json!(pair)).unwrap();
        assert_eq!(
            edit.apply(&lib, dir.path(), &meeting.id)
                .unwrap_err()
                .code(),
            "meeting_edit_changed"
        );
        assert_eq!(
            lib.load_meeting(&meeting.id).unwrap().title.as_deref(),
            Some("External title")
        );
    }

    #[test]
    fn an_unchanged_or_absent_receipt_cannot_create_an_undo_step() {
        let meeting = Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        let line = Scope::Line {
            fingerprints: Vec::new(),
            fence: SpeakerFence::of(&meeting),
        };
        assert!(line.cli_edit(json!([[], []])).is_none());
        let title = MeetingTitle::from(&meeting);
        assert!(Scope::Title.cli_edit(json!([title, title])).is_none());
        assert!(Scope::Title.cli_edit(json!(null)).is_none());
    }

    #[test]
    fn rename_undo_and_redo_restore_exact_title_and_session_sidecar() {
        for (title, source, stamp) in [
            (None, None, None),
            (
                Some("Calendar title".into()),
                Some(TitleSource::Calendar),
                None,
            ),
            (Some("File title".into()), Some(TitleSource::File), None),
            (
                Some("Earlier chosen title".into()),
                Some(TitleSource::User),
                Some(chrono::DateTime::parse_from_rfc3339("2026-11-01T08:00:00Z").unwrap()),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let lib = Library::open(dir.path().join("library")).unwrap();
            let journal_root = journal_root(dir.path());
            let session = "s-synthetic";
            let journal = session_dir(&journal_root, session).unwrap();
            std::fs::create_dir_all(&journal).unwrap();
            let mut meeting = Meeting::new(
                MeetingId::random(),
                Source::Recording,
                broscribe_core::schema::now(),
            );
            std::fs::write(
                journal.join(SESSION_MANIFEST),
                serde_json::json!({
                    "version": SESSION_MANIFEST_VERSION,
                    "session_id": session, "started_at": meeting.started_at,
                    "meta": {"library_root": lib.root().canonicalize().unwrap()},
                })
                .to_string(),
            )
            .unwrap();
            meeting.source_id = Some(format!("recording:{session}"));
            meeting.processing.status = ProcessingStatus::Provisional;
            meeting.title = title;
            meeting.title_source = source;
            meeting.title_set_at = stamp;
            lib.write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                let queue = Queue::open(tx.root())?;
                let input = serde_json::json!({"session_id": session, "journal_dir": journal});
                let job = queue.enqueue(tx, RECORD_PROVISIONAL_KIND, "s-synthetic@mic0", input)?;
                broscribe_core::fsutil::write_atomic(
                    &queue.job_dir(&job).join(RECORD_MEETING_ID_FILE),
                    meeting.id.as_str().as_bytes(),
                )?;
                broscribe_core::ledger::Store::library(tx.root()).adopt(session, &meeting.id)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
            let scope = Scope::Title;
            let original = scope.read(&meeting).unwrap();
            set_meeting_title(&lib, &journal_root, &meeting.id, "Edited title").unwrap();
            let renamed = scope.load(&lib, &meeting.id).unwrap();
            let renamed_sidecar = read_session_title(&journal).unwrap().unwrap();
            let undo = FieldEdit {
                scope: scope.clone(),
                current: renamed.clone(),
                restore: original.clone(),
            };
            let undone = undo.apply(&lib, dir.path(), &meeting.id).unwrap();
            assert_eq!(undone.0, original);
            assert_eq!(scope.load(&lib, &meeting.id).unwrap(), original);
            let restored_sidecar = read_session_title(&journal).unwrap();
            assert_eq!(restored_sidecar.as_ref().map(|title| title.set_at), stamp);
            if let Some(restored) = restored_sidecar {
                assert_eq!(Some(restored.title), meeting.title);
            }

            let redo = FieldEdit {
                scope,
                current: original,
                restore: renamed.clone(),
            };
            let redone = redo.apply(&lib, dir.path(), &meeting.id).unwrap();
            assert_eq!(redone.0, renamed);
            assert_eq!(read_session_title(&journal).unwrap(), Some(renamed_sidecar));
        }
    }
}
