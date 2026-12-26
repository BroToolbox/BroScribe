fn check_prefix(kept: bool, sample: bool) -> &'static str {
    match (kept, sample) {
        (true, true) => "identity-check/kept-sample",
        (false, true) => "identity-check/sample",
        (true, false) => "identity-check/kept",
        (false, false) => "identity-check",
    }
}

fn group_id(person: &PersonId, part: &str) -> SharedString {
    format!("identity-check-{part}/{person}").into()
}

fn naming_id(decision: &IdentityCheckDecision) -> SharedString {
    format!(
        "identity-check-naming/{}/{}",
        decision.meeting_id, decision.speaker_id
    )
    .into()
}

mod render;

use std::sync::Arc;

use broscribe_core::learning::LearningRequest;
use broscribe_core::ops::{
    CloserPerson, IdentityAlert, IdentityCheckDecision, IdentityCheckGroup, IdentityChecks,
    ReviewEdit, SampleOutlier, SampleOutlierDecision, SpeakerFence,
};
use broscribe_core::schema::{Assignment, VoiceprintKind};
use broscribe_core::{MeetingId, PersonId, Result, SpeakerId, WriteTx, config::Config};
use gpui::{
    AnyElement, Div, Entity, InteractiveElement as _, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    component::button::ButtonVariants as _,
};

use super::{
    ChoiceLabel, Context, Key, Locale, PersonChoice, PersonLabel, PersonPicker, PersonPickerEvent,
    ReviewText, ReviewView, Route, SharedString, VoiceTarget, button, div, i18n, kit, playback_of,
    review_failure_in, voice_in, voice_label_in,
};
use crate::ui::{kit::StatusKind, subheading, text_line};
use crate::views::meeting::{rename_confirmed_with_history, unconfirm_with_history};
use crate::views::people::{Clip, clip_of};

pub(super) type Snapshot = Option<Result<IdentityChecks>>;

/// Only successfully loaded checks can own a playing comparison sample.
pub(super) fn playable(snapshot: &Snapshot) -> Option<&IdentityChecks> {
    snapshot.as_ref()?.as_ref().ok()
}

pub(super) struct CheckNamingSession {
    pub(super) decision: IdentityCheckDecision,
    pub(super) speaker_fence: SpeakerFence,
    meeting_title: Option<String>,
    pub(super) generation: u64,
    pub(super) picker: Entity<PersonPicker>,
    pub(super) popover: crate::ui::naming_popover::NamingPopover,
    _subscription: Subscription,
}

struct IdentityWriteOutcome {
    history_label: Key,
    status: ReviewText,
    message: ReviewText,
    edit: Option<ReviewEdit>,
    learning: Option<LearningRequest>,
    recheck_focus: Option<(MeetingId, Option<String>)>,
}

impl ReviewView {
    pub(super) fn relabel_check_picker(&self, cx: &mut Context<Self>) {
        if let Some(session) = &self.check_naming {
            let label = voice_in(
                session.decision.speaker_id,
                session.meeting_title.as_deref(),
                cx,
            );
            session
                .picker
                .update(cx, |picker, cx| picker.set_label(label, cx));
        }
    }

    pub(super) fn has_actionable_identity_checks(&self) -> bool {
        match self.identity_checks.as_ref() {
            Some(Ok(checks)) => {
                !checks.groups.is_empty()
                    || checks.unreadable_meetings > 0
                    || checks.unreadable_profiles > 0
            }
            Some(Err(_)) => true,
            None => false,
        }
    }

    pub(super) fn stop_identity_check_sample(&mut self, cx: &mut Context<Self>) {
        if self
            .playback
            .active()
            .is_some_and(|key| key.starts_with("identity-check/"))
        {
            self.playback.stop(&self.state, cx);
        }
    }

    fn check_alert_visible(
        &self,
        decision: &IdentityCheckDecision,
        speaker_fence: &SpeakerFence,
    ) -> bool {
        if self.tab != super::ReviewTab::Identify || self.focus.is_some() {
            return false;
        }
        let Some(Ok(checks)) = self.identity_checks.as_ref() else {
            return false;
        };
        let matches = |alert: &IdentityAlert| {
            &alert.decision == decision && &alert.speaker_fence == speaker_fence
        };
        let in_open_group = self.open_identity_check.as_ref().is_some_and(|open| {
            checks
                .groups
                .iter()
                .find(|group| &group.person_id == open)
                .is_some_and(|group| {
                    group
                        .alert_indices
                        .iter()
                        .any(|&index| matches(&checks.alerts[index]))
                })
        });
        let in_kept = self.show_kept_identity_checks && checks.kept.iter().any(matches);
        in_open_group || in_kept
    }

    pub(super) fn check_naming_visible(&self) -> bool {
        self.check_naming.as_ref().is_some_and(|session| {
            self.check_alert_visible(&session.decision, &session.speaker_fence)
        })
    }

    /// Position `(group_index, group_count)` of the expanded group hosting the
    /// active `check_naming` session, if it lives inside `checks.groups`.
    pub(super) fn check_naming_group_index(&self) -> Option<(usize, usize)> {
        let session = self.check_naming.as_ref()?;
        let open = self.open_identity_check.as_ref()?;
        let Some(Ok(checks)) = self.identity_checks.as_ref() else {
            return None;
        };
        let ix = checks.groups.iter().position(|group| {
            &group.person_id == open
                && group.alert_indices.iter().any(|&index| {
                    let alert = &checks.alerts[index];
                    alert.decision == session.decision
                        && alert.speaker_fence == session.speaker_fence
                })
        })?;
        Some((ix, checks.groups.len()))
    }

    pub(super) fn cancel_check_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.check_naming.take() {
            session.popover.dismiss(window, cx);
            self.naming_generation += 1;
            cx.notify();
        }
    }

    pub(super) fn start_check_naming(
        &mut self,
        check: IdentityAlert,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        if !self.check_alert_visible(&check.decision, &check.speaker_fence) {
            self.report_stale_selection(cx);
            return;
        }
        self.playback.stop(&self.state, cx);
        self.cancel_naming(window, cx);
        self.stale_naming_popover = None;
        self.row_popup = None;
        self.naming_generation += 1;
        let generation = self.naming_generation;
        let decision = check.decision.clone();
        let label = voice_in(decision.speaker_id, check.meeting_title.as_deref(), cx);
        let picker = crate::ui::naming_popover::picker(self.state.clone(), label, None, window, cx);
        let lib = self.state.read(cx).library().clone();
        let target_meeting = decision.meeting_id.clone();
        let target_speaker = decision.speaker_id;
        let voice_task = cx.background_executor().spawn(async move {
            lib.load_meeting_without_words(&target_meeting)
                .ok()
                .and_then(|meeting| VoiceTarget::of(&meeting, target_speaker))
                .map(Arc::new)
        });
        cx.spawn(async move |view, cx| {
            let target = voice_task.await;
            let _ = view.update(cx, |this, cx| {
                if let Some(session) = this
                    .check_naming
                    .as_ref()
                    .filter(|s| s.generation == generation)
                    && target.is_some()
                {
                    session.picker.update(cx, |picker, cx| {
                        picker.set_voice_target(target, cx);
                    });
                }
            });
        })
        .detach();
        let opener = window
            .focused(cx)
            .unwrap_or_else(|| self.focus_handle.clone());
        let view = cx.weak_entity();
        let popover = crate::ui::naming_popover::NamingPopover::open(
            opener,
            &picker,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this
                        .check_naming
                        .as_ref()
                        .is_some_and(|session| session.generation == generation)
                    {
                        this.cancel_check_naming(window, cx);
                    }
                });
            },
            window,
            cx,
        );
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this: &mut Self, _, ev: &PersonPickerEvent, window, cx| match ev {
                PersonPickerEvent::Picked(choice) => {
                    this.choose_check_person(generation, choice.clone(), window, cx);
                }
                PersonPickerEvent::Cancelled => {
                    if this
                        .check_naming
                        .as_ref()
                        .is_some_and(|session| session.generation == generation)
                    {
                        this.cancel_check_naming(window, cx);
                    }
                }
            },
        );
        self.message = None;
        self.check_naming = Some(CheckNamingSession {
            decision,
            speaker_fence: check.speaker_fence,
            meeting_title: check.meeting_title,
            generation,
            picker,
            popover,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn choose_check_person(
        &mut self,
        generation: u64,
        choice: PersonChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self
            .check_naming
            .as_ref()
            .filter(|s| s.generation == generation)
        else {
            return;
        };
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        let decision = session.decision.clone();
        let fence = session.speaker_fence.clone();
        let meeting_title = session.meeting_title.clone();
        let person_ref = choice.person_ref().to_owned();
        let picked_name = match choice {
            PersonChoice::Typed(name) => ChoiceLabel::Person(PersonLabel::Name(name)),
            PersonChoice::Existing(id) => self
                .names
                .picked_profile(&id, session.picker.read(cx), None)
                .unwrap_or_else(|| ChoiceLabel::Person(self.names.label(&id, id.as_str()))),
        };
        session.popover.dismiss(window, cx);
        self.check_naming = None;
        self.naming_generation += 1;
        self.rename_identity_check(
            decision,
            fence,
            meeting_title,
            person_ref,
            picked_name,
            window,
            cx,
        );
    }

    fn check_naming_trigger(
        &self,
        decision: &IdentityCheckDecision,
        trigger: impl gpui::IntoElement,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        if let Some(session) = self
            .check_naming
            .as_ref()
            .filter(|session| &session.decision == decision)
        {
            let id = naming_id(decision);
            let voice = super::voice_name(decision.speaker_id, cx);
            session.popover.render(
                id.clone(),
                trigger,
                voice.clone(),
                kit::stack()
                    .child(crate::ui::heading(
                        SharedString::from(format!("{id}/voice")),
                        voice_in(decision.speaker_id, session.meeting_title.as_deref(), cx),
                    ))
                    .child(crate::ui::naming_popover::scope_note(
                        SharedString::from(format!("{id}/scope")),
                        i18n::fmt(Key::ReviewAllLines, &[("voice", &voice)], cx),
                    ))
                    .child(session.picker.clone()),
                window,
                cx,
            )
        } else {
            trigger.into_any_element()
        }
    }

    fn check_sample(
        &self,
        key: SharedString,
        label: &'static str,
        clip: Clip,
        cx: &Context<Self>,
    ) -> Div {
        let playing = self.playback.is_playing(&key) || self.playback.is_pending(&key);
        let playing_key = key.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                button(
                    key.clone(),
                    if playing {
                        i18n::t(Key::ReviewStopSample, cx)
                    } else {
                        label
                    },
                    !self.identity.saving,
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.cursor = Default::default();
                        let state = this.state.clone();
                        this.playback.toggle(
                            playing_key.clone(),
                            clip.clone(),
                            &state,
                            cx,
                            playback_of,
                        );
                    },
                )
                .outline(),
            )
            .children(crate::views::speaker_review::playback_status_line(
                SharedString::from(format!("identity-check-sample-status/{key}")),
                &key,
                &self.playback,
                cx,
            ))
    }

    fn run_identity_write(
        &mut self,
        pending_message: impl Into<ReviewText>,
        fail_prefix: Key,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> Result<IdentityWriteOutcome> + Send + 'static,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.begin_identity_edit(cx);
        self.cancel_naming(window, cx);
        self.message = Some(pending_message.into());
        self.message_kind = StatusKind::Pending;
        let task = cx.background_executor().spawn(async move { work() });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok(done) => {
                        if done.edit.is_some() {
                            this.identity
                                .remember(done.history_label, done.status, done.edit);
                        }
                        if let Some(focus) = done.recheck_focus {
                            this.recheck_focus = Some(focus);
                        }
                        this.message = Some(done.message);
                        this.message_kind = StatusKind::Done;
                        this.state.update(cx, |state, cx| {
                            if let Some(learning) = done.learning {
                                state.recheck_requested(learning, cx);
                            }
                            state.refresh_review_count(cx);
                        });
                    }
                    Err(e) => {
                        this.message = Some(ReviewText::failure(fail_prefix, &e));
                        this.message_kind = StatusKind::Failed;
                    }
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Runs `edit` as one step of the review history. The keys are the pending
    /// message, the failure and the history label; `done` gives the outcome
    /// kept in the history and the message shown.
    fn run_check_edit<T: 'static>(
        &mut self,
        [pending, failed, history_label]: [Key; 3],
        window: &mut Window,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut WriteTx<'_>, &Config) -> Result<T> + Send + 'static,
        done: impl FnOnce(T) -> (ReviewText, ReviewText) + Send + 'static,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        self.run_identity_write(pending, failed, window, cx, move || {
            let model = &config.profile.speaker_embedding;
            let (value, edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                broscribe_core::ops::record_review_edit(tx, index, model, |tx, _| edit(tx, &config))
            })?;
            let (status, message) = done(value);
            Ok(IdentityWriteOutcome {
                history_label,
                status,
                message,
                edit,
                learning: None,
                recheck_focus: None,
            })
        });
    }

    fn keep_identification(
        &mut self,
        decision: IdentityCheckDecision,
        label: CheckLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_check_edit(
            [Key::ReviewSaveId, Key::ReviewCannotKeep, Key::ReviewIdLabel],
            window,
            cx,
            move |tx, config| broscribe_core::ops::keep_identification(tx, &decision, config),
            move |()| {
                let kept = labelled_outcome(Key::ReviewIdKept, &label);
                (kept, Key::ReviewIdSaved.into())
            },
        );
    }

    fn keep_outlier_sample(
        &mut self,
        decision: SampleOutlierDecision,
        label: CheckLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_check_edit(
            [
                Key::ReviewSavingSample,
                Key::ReviewCannotKeepSample,
                Key::ReviewSampleLabel,
            ],
            window,
            cx,
            move |tx, config| broscribe_core::ops::keep_sample_outlier(tx, &decision, config),
            move |()| {
                let kept = labelled_outcome(Key::ReviewSampleKept, &label);
                (kept, Key::ReviewSampleSaved.into())
            },
        );
    }

    fn run_reopen(
        &mut self,
        label: CheckLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
        reopen: impl FnOnce(&mut WriteTx<'_>, &str) -> Result<usize> + Send + 'static,
    ) {
        self.run_check_edit(
            [
                Key::ReviewReopening,
                Key::ReviewCannotReopen,
                Key::ReviewReopenedLabel,
            ],
            window,
            cx,
            move |tx, config| reopen(tx, &config.profile.speaker_embedding),
            move |reopened| {
                let outcome = if reopened == 0 {
                    Key::ReviewAlreadyOpen.into()
                } else {
                    labelled_outcome(Key::ReviewReopened, &label)
                };
                (outcome.clone(), outcome)
            },
        );
    }

    fn reopen_identification(
        &mut self,
        person_id: PersonId,
        meeting_id: Option<MeetingId>,
        speaker_id: Option<SpeakerId>,
        label: CheckLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_reopen(label, window, cx, move |tx, model| {
            broscribe_core::ops::reopen_identification(
                tx,
                &person_id,
                meeting_id.as_ref(),
                speaker_id,
                model,
            )
        });
    }

    fn reopen_sample_outlier(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        label: CheckLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_reopen(label, window, cx, move |tx, model| {
            broscribe_core::ops::reopen_sample_outlier(tx, &person_id, &sample_id, model)
        });
    }

    fn unconfirm_identity_check(
        &mut self,
        decision: IdentityCheckDecision,
        fence: SpeakerFence,
        person_name: ChoiceLabel,
        label: CheckLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let thresholds = app.config().thresholds(&model);
        let cli = app.cli().clone();
        self.run_identity_write(
            Key::ReviewRemoving,
            Key::ReviewCannotRemove,
            window,
            cx,
            move || {
                let (outcome, after_name, edit) = unconfirm_with_history(
                    &lib,
                    &decision.meeting_id,
                    decision.speaker_id,
                    &decision.person_id,
                    &fence,
                    &model,
                    thresholds.as_ref(),
                    &cli,
                )?;
                let status = ReviewText::new(|locale| {
                    let person = person_name.text_in(locale);
                    let label = label.text_in(locale);
                    match (outcome.after.assignment, &after_name) {
                        (assignment @ (Assignment::Suggested | Assignment::Auto), Some(other)) => {
                            let key = if assignment == Assignment::Suggested {
                                Key::ReviewNowSuggested
                            } else {
                                Key::ReviewNowAuto
                            };
                            i18n::fmt_in(
                                locale,
                                key,
                                &[
                                    ("label", &label),
                                    ("person_name", &person),
                                    ("other", other.text_in(locale)),
                                ],
                            )
                        }
                        _ => i18n::fmt_in(
                            locale,
                            Key::ReviewToIdentify,
                            &[("label", &label), ("person_name", &person)],
                        ),
                    }
                });
                Ok(IdentityWriteOutcome {
                    history_label: Key::ReviewRemovedLabel,
                    status: status.clone(),
                    message: status,
                    edit,
                    learning: Some(outcome.learning),
                    recheck_focus: None,
                })
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn rename_identity_check(
        &mut self,
        decision: IdentityCheckDecision,
        fence: SpeakerFence,
        meeting_title: Option<String>,
        person_ref: String,
        picked_name: ChoiceLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let meeting_id = decision.meeting_id.clone();
        self.run_identity_write(
            ReviewText::new(|locale| {
                i18n::fmt_in(
                    locale,
                    Key::ReviewNamingAs,
                    &[("picked_name", &picked_name.text_in(locale))],
                )
            }),
            Key::ReviewCannotChange,
            window,
            cx,
            move || {
                let (naming, edit) = rename_confirmed_with_history(
                    &lib,
                    &decision.meeting_id,
                    decision.speaker_id,
                    &decision.person_id,
                    &fence,
                    &person_ref,
                    &model,
                )?;
                let status = ReviewText::new(|locale| {
                    let label =
                        voice_label_in(decision.speaker_id, meeting_title.as_deref(), locale);
                    // Keep the profile qualifier only while the saved name
                    // still matches the choice that was shown.
                    let saved = naming.person_name.text_in(locale);
                    let person = match &picked_name {
                        ChoiceLabel::Profile { id, peers }
                            if peers.get(id).is_some_and(|peer| {
                                super::conflict_base_in(locale, peer) == saved
                            }) =>
                        {
                            picked_name.text_in(locale)
                        }
                        _ => saved.to_owned(),
                    };
                    i18n::fmt_in(
                        locale,
                        Key::ReviewNewName,
                        &[("label", &label), ("person", &person)],
                    )
                });
                Ok(IdentityWriteOutcome {
                    history_label: Key::ReviewIdentification,
                    status: status.clone(),
                    message: status,
                    edit,
                    learning: Some(naming.learning),
                    recheck_focus: Some((meeting_id, meeting_title)),
                })
            },
        );
    }

    fn remove_outlier_sample(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        person_name: ChoiceLabel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        self.run_identity_write(
            Key::ReviewRemovingSample,
            Key::ReviewCannotRemoveSample,
            window,
            cx,
            move || {
                let (outcome, edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                    broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                        broscribe_core::ops::remove_voice_sample(tx, &person_id, &sample_id)
                    })
                })?;
                let status = ReviewText::new(|locale| {
                    i18n::fmt_in(
                        locale,
                        Key::ReviewRemovedSample,
                        &[("person_name", &person_name.text_in(locale))],
                    )
                });
                Ok(IdentityWriteOutcome {
                    history_label: Key::ReviewRemovedSampleLabel,
                    status: status.clone(),
                    message: status,
                    edit,
                    learning: Some(outcome.learning),
                    recheck_focus: None,
                })
            },
        );
    }
}

fn labelled_outcome(key: Key, label: &CheckLabel) -> ReviewText {
    ReviewText::new(|locale| i18n::fmt_in(locale, key, &[("label", &label.text_in(locale))]))
}

/// Only the source facts survive the row. A write can finish in another language.
#[derive(Clone)]
enum CheckLabel {
    Voice(SpeakerId, Option<String>),
    Sample {
        kind: VoiceprintKind,
        title: Option<String>,
        has_meeting: bool,
    },
}

impl CheckLabel {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Voice(speaker, title) => voice_label_in(*speaker, title.as_deref(), locale),
            Self::Sample {
                kind,
                title,
                has_meeting,
            } => {
                let kind = match kind {
                    VoiceprintKind::Enrollment => i18n::t_in(locale, Key::ReviewReading),
                    VoiceprintKind::Confirmation => i18n::t_in(locale, Key::ReviewByYou),
                    VoiceprintKind::LiveConfirmation => i18n::t_in(locale, Key::ReviewDuring),
                    VoiceprintKind::Hint => i18n::t_in(locale, Key::ReviewImport),
                    VoiceprintKind::Auto => i18n::t_in(locale, Key::ReviewAutomatic),
                    VoiceprintKind::Captions => i18n::t_in(locale, Key::ReviewCaptions),
                    VoiceprintKind::UiActivity => i18n::t_in(locale, Key::ReviewMeetingApp),
                };
                match title {
                    Some(title) if !title.trim().is_empty() => i18n::fmt_in(
                        locale,
                        Key::ReviewOriginTitle,
                        &[("kind", kind), ("title", title)],
                    ),
                    _ if *has_meeting => {
                        i18n::fmt_in(locale, Key::ReviewOriginUntitled, &[("kind", kind)])
                    }
                    _ => kind.to_owned(),
                }
            }
        }
    }
}
