mod render;

use std::sync::Arc;

use broscribe_core::ops::{
    IdentityAlert, IdentityCheckDecision, IdentityCheckGroup, IdentityChecks, SampleOutlier,
};
use broscribe_core::schema::{Assignment, VoiceprintKind};
use broscribe_core::{MeetingId, PersonId, SpeakerId};
use gpui::{
    AnyElement, Div, Entity, InteractiveElement as _, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    component::button::ButtonVariants as _,
};

use super::{
    Context, PersonChoice, PersonPicker, PersonPickerEvent, ReviewView, Route, SharedString,
    VoiceTarget, button, core_user_text, div, failure_text, kit, label_of, playback_of,
};
use crate::ui::{format::count, kit::StatusKind, subheading, text_line};
use crate::views::meeting::{rename_confirmed_with_history, unconfirm_with_history};
use crate::views::people::{Clip, clip_of};

pub(super) type Snapshot = Option<std::result::Result<IdentityChecks, String>>;

pub(super) struct CheckNamingSession {
    pub(super) decision: IdentityCheckDecision,
    pub(super) speaker_namespace: String,
    pub(super) label: String,
    pub(super) generation: u64,
    pub(super) picker: Entity<PersonPicker>,
    pub(super) popover: crate::ui::naming_popover::NamingPopover,
    _subscription: Subscription,
}

impl ReviewView {
    pub(super) fn has_actionable_identity_checks(&self) -> bool {
        match self.identity_checks.as_ref() {
            Some(Ok(checks)) => !checks.groups.is_empty() || checks.unreadable_meetings > 0,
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
        self.end_naming(cx);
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
            speaker_namespace: check.speaker_namespace,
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
        let namespace = session.speaker_namespace.clone();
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
        self.rename_identity_check(decision, namespace, label, person_ref, picked_name, cx);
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

    fn keep_identification(
        &mut self,
        decision: IdentityCheckDecision,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.end_naming(cx);
        self.message = Some("Saving identification…".into());
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        let model = config.profile.speaker_embedding.clone();
        let task = cx.background_executor().spawn(async move {
            broscribe_core::ops::with_index(&lib, |tx, index| {
                broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                    broscribe_core::ops::keep_identification(tx, &decision, &config)
                })
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok(((), edit)) => {
                        let outcome = format!("Identification kept for {label}.");
                        this.identity.remember("kept identification", outcome, edit);
                        this.message = Some("Identification kept.".into());
                        this.message_kind = StatusKind::Done;
                        this.state
                            .update(cx, |state, cx| state.refresh_review_count(cx));
                    }
                    Err(e) => {
                        this.message = Some(failure_text(
                            "Couldn't keep the identification.",
                            &core_user_text(&e),
                            "",
                        ));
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

    fn reopen_identification(
        &mut self,
        person_id: PersonId,
        meeting_id: Option<MeetingId>,
        speaker_id: Option<SpeakerId>,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.end_naming(cx);
        self.message = Some("Reopening check…".into());
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let task = cx.background_executor().spawn(async move {
            broscribe_core::ops::with_index(&lib, |tx, index| {
                broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                    broscribe_core::ops::reopen_identification(
                        tx,
                        &person_id,
                        meeting_id.as_ref(),
                        speaker_id,
                        &model,
                    )
                })
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok((reopened, edit)) => {
                        let outcome = if reopened == 0 {
                            "Check was already open.".into()
                        } else {
                            format!("Reopened check for {label}.")
                        };
                        this.identity
                            .remember("reopened check", outcome.clone(), edit);
                        this.message = Some(outcome);
                        this.message_kind = StatusKind::Done;
                        this.state
                            .update(cx, |state, cx| state.refresh_review_count(cx));
                    }
                    Err(e) => {
                        this.message = Some(failure_text(
                            "Couldn't reopen the check.",
                            &core_user_text(&e),
                            "",
                        ));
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

    fn unconfirm_identity_check(
        &mut self,
        decision: IdentityCheckDecision,
        speaker_namespace: String,
        person_name: String,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.end_naming(cx);
        self.message = Some("Removing identification…".into());
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let thresholds = app.config().thresholds(&model);
        let cli = app.cli().clone();
        let task = cx.background_executor().spawn(async move {
            unconfirm_with_history(
                &lib,
                &decision.meeting_id,
                decision.speaker_id,
                &decision.person_id,
                Some(&speaker_namespace),
                None,
                &model,
                thresholds.as_ref(),
                &cli,
            )
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok((outcome, after_name, edit)) => {
                        let status = match (outcome.after.assignment, after_name) {
                            (Assignment::Suggested, Some(other)) => format!(
                                "{label} is no longer {person_name}. Suggested as {other} in To identify."
                            ),
                            (Assignment::Auto, Some(other)) => format!(
                                "{label} is no longer {person_name}. Named automatically as {other}."
                            ),
                            _ => format!(
                                "{label} is no longer {person_name}. Returned to To identify."
                            ),
                        };
                        this.identity
                            .remember("removed identification", status.clone(), edit);
                        this.message = Some(status);
                        this.message_kind = StatusKind::Done;
                        this.state.update(cx, |state, cx| {
                            state.recheck_requested(outcome.learning, cx);
                            state.refresh_review_count(cx);
                        });
                    }
                    Err(e) => {
                        this.message = Some(failure_text(
                            "Couldn't remove the identification.",
                            &core_user_text(&e),
                            "",
                        ));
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

    fn rename_identity_check(
        &mut self,
        decision: IdentityCheckDecision,
        speaker_namespace: String,
        label: String,
        person_ref: String,
        picked_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.message = Some(format!("Naming as {picked_name}…"));
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let meeting_id = decision.meeting_id.clone();
        let task = cx.background_executor().spawn(async move {
            rename_confirmed_with_history(
                &lib,
                &decision.meeting_id,
                decision.speaker_id,
                &decision.person_id,
                &speaker_namespace,
                &person_ref,
                &model,
            )
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok((naming, edit)) => {
                        let status = format!(
                            "{label}: name changed to {}. Checking other speakers, this meeting first.",
                            naming.person_name
                        );
                        this.identity
                            .remember("identification", status.clone(), edit);
                        this.recheck_focus = Some((meeting_id, label));
                        this.message = Some(status);
                        this.message_kind = StatusKind::Done;
                        this.state.update(cx, |state, cx| {
                            state.recheck_requested(naming.learning, cx);
                            state.refresh_review_count(cx);
                        });
                    }
                    Err(e) => {
                        this.message = Some(failure_text(
                            "Couldn't change the identification.",
                            &core_user_text(&e),
                            "",
                        ));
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

    fn remove_outlier_sample(
        &mut self,
        person_id: PersonId,
        sample_id: String,
        person_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.end_naming(cx);
        self.message = Some("Removing voice sample…".into());
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let model = app.config().profile.speaker_embedding.clone();
        let task = cx.background_executor().spawn(async move {
            broscribe_core::ops::with_index(&lib, |tx, index| {
                broscribe_core::ops::record_review_edit(tx, index, &model, |tx, _| {
                    broscribe_core::ops::remove_voice_sample(tx, &person_id, &sample_id)
                })
            })
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok((outcome, edit)) => {
                        let status = format!(
                            "Removed voice sample from {person_name}. Checking other speakers."
                        );
                        this.identity
                            .remember("removed voice sample", status.clone(), edit);
                        this.message = Some(status);
                        this.message_kind = StatusKind::Done;
                        this.state.update(cx, |state, cx| {
                            state.recheck_requested(outcome.learning, cx);
                            state.refresh_review_count(cx);
                        });
                    }
                    Err(e) => {
                        this.message = Some(failure_text(
                            "Couldn't remove the voice sample.",
                            &core_user_text(&e),
                            "",
                        ));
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
}

pub(super) fn outlier_sample_label(sample: &SampleOutlier) -> String {
    let kind = match sample.source.kind {
        VoiceprintKind::Enrollment => "Your voice reading",
        VoiceprintKind::Confirmation => "Named by you",
        VoiceprintKind::LiveConfirmation => "Named while recording",
        VoiceprintKind::Hint => "From an import",
        VoiceprintKind::Auto => "Named automatically",
        VoiceprintKind::Captions => "Named from captions",
    };
    match &sample.meeting_title {
        Some(title) if !title.trim().is_empty() => format!("{kind} · “{title}”"),
        _ if sample.source.meeting_id.is_some() => format!("{kind} · untitled meeting"),
        _ => kind.to_owned(),
    }
}
