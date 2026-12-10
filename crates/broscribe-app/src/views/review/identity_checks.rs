mod render;

use std::sync::Arc;

use broscribe_core::learning::LearningRequest;
use broscribe_core::ops::{
    IdentityAlert, IdentityCheckDecision, IdentityCheckGroup, IdentityChecks, ReviewEdit,
    SampleOutlier, SampleOutlierDecision, SpeakerFence,
};
use broscribe_core::schema::{Assignment, VoiceprintKind};
use broscribe_core::{MeetingId, PersonId, Result, SpeakerId};
use gpui::{
    AnyElement, Div, Entity, InteractiveElement as _, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    component::button::ButtonVariants as _,
};

use super::{
    Context, PersonChoice, PersonPicker, PersonPickerEvent, ReviewView, Route, SharedString,
    VoiceTarget, button, core_user_text, div, failure_text, kit, label_of, playback_of,
};
use crate::ui::{
    format::{closer_person_reason, count, identity_similarity_reason},
    kit::StatusKind,
    subheading, text_line,
};
use crate::views::meeting::{rename_confirmed_with_history, unconfirm_with_history};
use crate::views::people::{Clip, clip_of};

pub(super) type Snapshot = Option<std::result::Result<IdentityChecks, String>>;

pub(super) struct CheckNamingSession {
    pub(super) decision: IdentityCheckDecision,
    pub(super) speaker_fence: SpeakerFence,
    pub(super) label: String,
    pub(super) generation: u64,
    pub(super) picker: Entity<PersonPicker>,
    pub(super) popover: crate::ui::naming_popover::NamingPopover,
    _subscription: Subscription,
}

struct IdentityWriteOutcome {
    history_label: &'static str,
    status: String,
    message: String,
    edit: Option<ReviewEdit>,
    learning: Option<LearningRequest>,
    recheck_focus: Option<(MeetingId, String)>,
}

impl ReviewView {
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

    pub(super) fn cancel_check_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.check_naming.take() {
            session.popover.dismiss(window, cx);
            self.naming_generation += 1;
            cx.notify();
        }
    }

    fn start_check_naming(
        &mut self,
        check: IdentityAlert,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.cancel_naming(window, cx);
        self.row_popup = None;
        self.naming_generation += 1;
        let generation = self.naming_generation;
        let decision = check.decision.clone();
        let label = label_of(decision.speaker_id, check.meeting_title.as_deref());
        let picker =
            crate::ui::naming_popover::picker(self.state.clone(), label.clone(), None, window, cx);
        let lib = self.state.read(cx).library().clone();
        let target_meeting = decision.meeting_id.clone();
        let target_speaker = decision.speaker_id;
        let voice_task = cx.background_executor().spawn(async move {
            lib.load_meeting(&target_meeting)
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
            label,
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
        let label = session.label.clone();
        let person_ref = match &choice {
            PersonChoice::Existing(id) => id.as_str().to_owned(),
            PersonChoice::Typed(name) => name.clone(),
        };
        let picked_name = match &choice {
            PersonChoice::Typed(name) => name.clone(),
            PersonChoice::Existing(id) => session
                .picker
                .read(cx)
                .candidates()
                .find(|p| p.id == *id)
                .map_or_else(|| id.to_string(), |p| p.name.clone()),
        };
        session.popover.dismiss(window, cx);
        self.check_naming = None;
        self.naming_generation += 1;
        self.rename_identity_check(decision, fence, label, person_ref, picked_name, window, cx);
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
            let id = SharedString::from(format!(
                "identity-check-naming/{}/{}",
                decision.meeting_id, decision.speaker_id
            ));
            let voice = broscribe_core::render::voice_label(decision.speaker_id.number());
            session.popover.render(
                id.clone(),
                trigger,
                voice.clone(),
                kit::stack()
                    .child(crate::ui::heading(
                        SharedString::from(format!("{id}/voice")),
                        session.label.clone(),
                    ))
                    .child(crate::ui::naming_popover::scope_note(
                        SharedString::from(format!("{id}/scope")),
                        crate::ui::naming_popover::all_lines(&voice),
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
        let playing = self.playback.is_playing(&key);
        let playing_key = key.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                button(
                    key.clone(),
                    if playing { "Stop sample" } else { label },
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
            .children(self.playback.status_of(&key).map(|status| {
                kit::status_line(
                    SharedString::from(format!("identity-check-sample-status/{key}")),
                    StatusKind::Info,
                    status.to_owned(),
                    cx,
                )
            }))
    }

    fn run_identity_write(
        &mut self,
        pending_message: impl Into<String>,
        fail_prefix: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> Result<IdentityWriteOutcome> + Send + 'static,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.cancel_naming(window, cx);
        self.message = Some(pending_message.into());
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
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
                        this.message = Some(failure_text(fail_prefix, &core_user_text(&e), ""));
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

    fn keep_identification(
        &mut self,
        decision: IdentityCheckDecision,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        let model = config.profile.speaker_embedding.clone();
        self.run_identity_write(
            "Saving identification…",
            "Couldn't keep the identification.",
            window,
            cx,
            move || {
                let ((), edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                    broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                        broscribe_core::ops::keep_identification(tx, &decision, &config)
                    })
                })?;
                Ok(IdentityWriteOutcome {
                    history_label: "kept identification",
                    status: format!("Identification kept for {label}."),
                    message: "Identification kept.".into(),
                    edit,
                    learning: None,
                    recheck_focus: None,
                })
            },
        );
    }

    fn keep_outlier_sample(
        &mut self,
        decision: SampleOutlierDecision,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        let model = config.profile.speaker_embedding.clone();
        self.run_identity_write(
            "Keeping voice sample…",
            "Couldn't keep the voice sample.",
            window,
            cx,
            move || {
                let ((), edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                    broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                        broscribe_core::ops::keep_sample_outlier(tx, &decision, &config)
                    })
                })?;
                Ok(IdentityWriteOutcome {
                    history_label: "kept voice sample",
                    status: format!("Voice sample kept for {label}."),
                    message: "Voice sample kept.".into(),
                    edit,
                    learning: None,
                    recheck_focus: None,
                })
            },
        );
    }

    fn reopen_identification(
        &mut self,
        person_id: PersonId,
        meeting_id: Option<MeetingId>,
        speaker_id: Option<SpeakerId>,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        self.run_identity_write(
            "Reopening check…",
            "Couldn't reopen the check.",
            window,
            cx,
            move || {
                let (reopened, edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                    broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                        broscribe_core::ops::reopen_identification(
                            tx,
                            &person_id,
                            meeting_id.as_ref(),
                            speaker_id,
                            &model,
                        )
                    })
                })?;
                let outcome = if reopened == 0 {
                    "Check was already open.".into()
                } else {
                    format!("Reopened check for {label}.")
                };
                Ok(IdentityWriteOutcome {
                    history_label: "reopened check",
                    status: outcome.clone(),
                    message: outcome,
                    edit,
                    learning: None,
                    recheck_focus: None,
                })
            },
        );
    }

    fn reopen_sample_outlier(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        self.run_identity_write(
            "Reopening check…",
            "Couldn't reopen the check.",
            window,
            cx,
            move || {
                let (reopened, edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                    broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                        broscribe_core::ops::reopen_sample_outlier(
                            tx, &person_id, &sample_id, &model,
                        )
                    })
                })?;
                let outcome = if reopened == 0 {
                    "Check was already open.".into()
                } else {
                    format!("Reopened check for {label}.")
                };
                Ok(IdentityWriteOutcome {
                    history_label: "reopened check",
                    status: outcome.clone(),
                    message: outcome,
                    edit,
                    learning: None,
                    recheck_focus: None,
                })
            },
        );
    }

    fn unconfirm_identity_check(
        &mut self,
        decision: IdentityCheckDecision,
        fence: SpeakerFence,
        person_name: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let thresholds = app.config().thresholds(&model);
        let cli = app.cli().clone();
        self.run_identity_write(
            "Removing identification…",
            "Couldn't remove the identification.",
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
                let status = match (outcome.after.assignment, after_name) {
                    (Assignment::Suggested, Some(other)) => format!(
                        "{label} is no longer {person_name}. Suggested as {other} in To identify."
                    ),
                    (Assignment::Auto, Some(other)) => format!(
                        "{label} is no longer {person_name}. Named automatically as {other}."
                    ),
                    _ => format!("{label} is no longer {person_name}. Returned to To identify."),
                };
                Ok(IdentityWriteOutcome {
                    history_label: "removed identification",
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
        label: String,
        person_ref: String,
        picked_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let meeting_id = decision.meeting_id.clone();
        self.run_identity_write(
            format!("Naming as {picked_name}…"),
            "Couldn't change the identification.",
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
                let status = format!(
                    "{label}: name changed to {}. Checking other speakers, this meeting first.",
                    naming.person_name
                );
                Ok(IdentityWriteOutcome {
                    history_label: "identification",
                    status: status.clone(),
                    message: status,
                    edit,
                    learning: Some(naming.learning),
                    recheck_focus: Some((meeting_id, label)),
                })
            },
        );
    }

    fn remove_outlier_sample(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        person_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        self.run_identity_write(
            "Removing voice sample…",
            "Couldn't remove the voice sample.",
            window,
            cx,
            move || {
                let (outcome, edit) = broscribe_core::ops::with_index(&lib, |tx, index| {
                    broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                        broscribe_core::ops::remove_voice_sample(tx, &person_id, &sample_id)
                    })
                })?;
                let status =
                    format!("Removed voice sample from {person_name}. Checking other speakers.");
                Ok(IdentityWriteOutcome {
                    history_label: "removed voice sample",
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

pub(crate) fn outlier_sample_label(sample: &SampleOutlier) -> String {
    let kind = match sample.source.kind {
        VoiceprintKind::Enrollment => "Your voice reading",
        VoiceprintKind::Confirmation => "Named by you",
        VoiceprintKind::LiveConfirmation => "Named while recording",
        VoiceprintKind::Hint => "From an import",
        VoiceprintKind::Auto => "Named automatically",
        VoiceprintKind::Captions => "Named from captions",
        VoiceprintKind::UiActivity => "Named from meeting app",
    };
    match &sample.meeting_title {
        Some(title) if !title.trim().is_empty() => format!("{kind} · “{title}”"),
        _ if sample.source.meeting_id.is_some() => format!("{kind} · untitled meeting"),
        _ => kind.to_owned(),
    }
}
