//! One explicit retry at a time. Only the read-only preview is cancellable.
//! Saving is a local history edit and must finish even if the view goes away.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use broscribe_core::dictation::{
    DictationRetryPlan, DictationRetryPreview, DictationStage, DictationStore,
};
use gpui::AppContext as _;

use super::*;

pub(super) struct Retry {
    pub(super) input: DictationEntry,
    cancelled: Arc<AtomicBool>,
    step: Step,
}

enum Step {
    Checking,
    Ready(DictationRetryPlan),
    // Dropping the receiver closes stdin even if the CLI has only just
    // started. Let it stop its provider and remove any private files.
    Running {
        _stdin: std::sync::mpsc::Receiver<std::process::ChildStdin>,
    },
    Review(DictationRetryPreview),
    Saving,
}

impl Drop for Retry {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn failure(replay: bool, code: &str) -> Key {
    match (replay, code) {
        (false, "not_found" | "preview_changed") => Key::DictationRetryChanged,
        (false, "consent_required" | "unsupported") => Key::DictationRetryProvider,
        (false, "inference") => Key::DictationRetryNoReply,
        (false, _) => Key::DictationRetryFailed,
        (true, "not_found" | "preview_changed") => Key::DictationReplayChanged,
        (true, "daemon_unavailable" | "helper_outdated") => Key::DictationReplayAgent,
        (true, "busy" | "recording_active" | "dictation_preempted") => Key::DictationReplayBusy,
        (true, _) => Key::DictationReplayFailed,
    }
}

impl DictationView {
    fn retry_current(&self, input: &DictationEntry, cx: &App) -> bool {
        let max = self.state.read(cx).config().dictation.history_max;
        self.on_tab
            && self.controller(cx).is_some_and(|ctl| {
                let ctl = ctl.read(cx);
                (input.can_retry_text() || ctl.can_retranscribe(input, cx))
                    && ctl.recents().is_some_and(|entries| {
                        entries.iter().take(max.into()).any(|row| row == input)
                    })
            })
    }

    pub(super) fn drop_stale_actions(&mut self, cx: &App) {
        self.drop_stale_draft(cx);
        // A save reports its own outcome, even if a refresh wins the race.
        if let Some(retry) = &self.retry
            && !matches!(retry.step, Step::Saving)
            && !self.retry_current(&retry.input, cx)
        {
            self.recent_issue = Some(failure(!retry.input.can_retry_text(), "preview_changed"));
            self.retry = None;
        }
    }

    pub(super) fn cancel_retry(&mut self, cx: &mut Context<Self>) -> bool {
        if self
            .retry
            .as_ref()
            .is_some_and(|retry| !matches!(retry.step, Step::Saving))
        {
            self.retry = None;
            cx.notify();
            return true;
        }
        false
    }

    fn start_retry(&mut self, input: &DictationEntry, cx: &mut Context<Self>) {
        if self.retry.is_some() || !self.retry_current(input, cx) {
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.recent_issue = None;
        self.retry = Some(Retry {
            input: input.clone(),
            cancelled: cancelled.clone(),
            step: Step::Checking,
        });
        self.run_retry(&cancelled, cx);
    }

    fn run_retry(&mut self, attempt: &Arc<AtomicBool>, cx: &mut Context<Self>) {
        self.drop_stale_actions(cx);
        let Some(retry) = &mut self.retry else { return };
        if !Arc::ptr_eq(&retry.cancelled, attempt) {
            return;
        }
        let (send, stdin) = std::sync::mpsc::channel();
        let replay = !retry.input.can_retry_text();
        let plan = match retry.step {
            Step::Checking => {
                if replay || retry.input.rewrite_review.is_some() {
                    retry.step = Step::Running { _stdin: stdin };
                }
                None
            }
            Step::Ready(_) => {
                let Step::Ready(plan) =
                    std::mem::replace(&mut retry.step, Step::Running { _stdin: stdin })
                else {
                    unreachable!()
                };
                Some(plan)
            }
            _ => return,
        };
        let input = retry.input.clone();
        let cancelled = attempt.clone();
        let state = self.state.read(cx);
        let store = DictationStore::new(&state.paths().data_dir);
        let cli = state.cli().clone();
        cx.notify();
        let flag = cancelled.clone();
        let work = cx.background_spawn(async move {
            let failure = |code: &str| failure(replay, code);
            if let Some(review) = &input.rewrite_review {
                return store
                    .preview_retry(&input, &review.suggestion)
                    .map(Step::Review)
                    .map_err(|error| failure(error.code()));
            }
            if !replay && plan.is_none() {
                // Resolve recipients offline. Only the next, explicit action
                // is allowed to start a provider and send the saved input.
                let args =
                    ["dictate", "recents", "retry", input.id.as_str(), "--plan"].map(Into::into);
                let json = cli
                    .run_blocking_cancellable(&args, crate::jobs::ChildKind::Command, flag)
                    .map_err(|error| {
                        // A completed row has no pending step, so --plan
                        // reports invalid_input. Check what actually changed.
                        if error.code == "invalid_input"
                            && store.check_retry_input(&input).is_err_and(|e| {
                                e.code() == broscribe_core::confirmation::CHANGED_CODE
                            })
                        {
                            Key::DictationRetryChanged
                        } else {
                            failure(&error.code)
                        }
                    })?;
                let plan: DictationRetryPlan =
                    serde_json::from_value(json).map_err(|_| Key::DictationRetryFailed)?;
                if plan.providers.is_empty()
                    || plan.providers.iter().any(|name| name.trim().is_empty())
                    || plan.confirmation.is_empty()
                {
                    return Err(Key::DictationRetryFailed);
                }
                if store
                    .retry_revision(&input)
                    .map_err(|_| Key::DictationRetryFailed)?
                    != plan.revision
                {
                    return Err(Key::DictationRetryChanged);
                }
                return Ok(Step::Ready(plan));
            }
            let mut args = vec![
                "dictate".into(),
                "recents".into(),
                if replay { "retranscribe" } else { "retry" }.into(),
                input.id.as_str().into(),
                "--expect-revision".into(),
            ];
            let line = if let Some(plan) = plan {
                args.push("--plan-stdin".into());
                let mut line = serde_json::to_vec(&plan).map_err(|_| Key::DictationRetryFailed)?;
                line.push(b'\n');
                line
            } else {
                // Local replay takes only the displayed entry's 64-byte revision.
                store
                    .retry_revision(&input)
                    .map_err(|error| failure(error.code()))?
                    .into_bytes()
            };
            if flag.load(Ordering::Acquire) {
                return Err(failure("preview_changed"));
            }
            let json = cli
                .run_blocking_cooperative_stdin_if(
                    &args,
                    &line,
                    || !flag.load(Ordering::Acquire),
                    move |pipe| {
                        let _ = send.send(pipe);
                    },
                )
                .map_err(|error| failure(&error.code))?;
            let preview: DictationRetryPreview =
                serde_json::from_value(json).map_err(|_| failure("internal"))?;
            let expected = match (&preview.recognition, replay) {
                (Some(info), true) => store.preview_recognition(
                    &input.id,
                    &preview.after,
                    info.source_language.clone(),
                ),
                (None, false) => store.preview_retry(&input, &preview.after),
                _ => return Err(failure("preview_changed")),
            };
            if expected.map_err(|error| failure(error.code()))? != preview
                || preview.before != input.text
            {
                return Err(failure("preview_changed"));
            }
            Ok(Step::Review(preview))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                match result {
                    Ok(next) => {
                        if let Some(retry) = &mut this.retry {
                            retry.step = next;
                        }
                    }
                    Err(key) => {
                        this.retry = None;
                        this.recent_issue = Some(key);
                    }
                }
                if let Some(controller) = this.controller(cx) {
                    controller.update(cx, |ctl, cx| ctl.refresh_recents(cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_retry(&mut self, attempt: &Arc<AtomicBool>, cx: &mut Context<Self>) {
        self.drop_stale_actions(cx);
        let Some(controller) = self.controller(cx) else {
            return;
        };
        let Some(retry) = &mut self.retry else { return };
        if !Arc::ptr_eq(&retry.cancelled, attempt) || !matches!(retry.step, Step::Review(_)) {
            return;
        }
        let Step::Review(preview) = std::mem::replace(&mut retry.step, Step::Saving) else {
            unreachable!()
        };
        let attempt = attempt.clone();
        let state = self.state.read(cx);
        let store = DictationStore::new(&state.paths().data_dir);
        let write = state.cli().spawn(cx.background_executor(), async move {
            store.apply_retry(&preview.id, &preview).map_err(|error| {
                if error.code() == "preview_changed" {
                    failure(preview.recognition.is_some(), error.code())
                } else {
                    Key::DictationRetrySaveFailed
                }
            })
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = write.await;
            let _ = this.update(cx, |this, cx| {
                if attempt.load(Ordering::Acquire) {
                    return;
                }
                let Some(retry) = this.retry.take() else {
                    return;
                };
                match result {
                    Ok(saved) => {
                        this.copied = None;
                        controller.update(cx, |ctl, cx| ctl.retry_saved(&retry.input, saved, cx));
                    }
                    Err(key) => this.recent_issue = Some(key),
                }
                cx.notify();
            });
            controller.update(cx, |ctl, cx| ctl.refresh_recents(cx));
        })
        .detach();
    }

    pub(super) fn recovery_note(
        &self,
        index: usize,
        entry: &DictationEntry,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        let key = match &entry.stage {
            Some(DictationStage::Preview) => Key::DictationRetryPartial,
            None if matches!(
                entry.outcome,
                DictationDeliveryRecord::SavedOnly { reason: Some(_) }
            ) =>
            {
                Key::DictationRetryUnknown
            }
            _ if entry.original_text.is_none()
                && (entry.can_retry_text()
                    || entry.target_language.is_some()
                    || entry.ai_rewritten)
                && !self
                    .retry
                    .as_ref()
                    .is_some_and(|r| r.input == *entry && matches!(r.step, Step::Review(_))) =>
            {
                Key::DictationRetryOriginalMissing
            }
            _ => return None,
        };
        Some(
            text_line(
                ("dictation-recovery-note", index),
                Role::Label,
                i18n::t(key, cx),
            )
            .text_role(TextRole::Caption)
            .text_color(cx.theme().muted_foreground)
            .whitespace_normal(),
        )
    }

    pub(super) fn saved_label(
        &self,
        index: usize,
        entry: &DictationEntry,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        let retry = self.retry.as_ref()?;
        (retry.input == *entry && matches!(retry.step, Step::Review(_))).then(|| {
            text_line(
                ("dictation-retry-before", index),
                Role::Label,
                i18n::t(Key::DictationRetrySaved, cx),
            )
            .text_role(TextRole::Caption)
        })
    }

    pub(super) fn retry_row(
        &self,
        index: usize,
        entry: &DictationEntry,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        if index >= usize::from(self.state.read(cx).config().dictation.history_max) {
            return None;
        }
        let locale = i18n::locale(cx);
        let replay = !entry.can_retry_text();
        let (label, rewrite_next) = match &entry.stage {
            Some(DictationStage::AwaitingTranslation {
                target_language,
                rewrite_after,
            }) => (
                i18n::fmt_in(
                    locale,
                    Key::DictationRetryTranslate,
                    &[(
                        "language",
                        &crate::ui::format::language_display_name_in(locale, target_language),
                    )],
                ),
                *rewrite_after,
            ),
            Some(DictationStage::AwaitingRewrite) => {
                let key = if entry.rewrite_review.is_some() {
                    Key::DictationReviewRewrite
                } else {
                    Key::DictationRetryRewrite
                };
                (i18n::t_in(locale, key).into(), false)
            }
            _ if self
                .controller(cx)
                .is_some_and(|ctl| ctl.read(cx).can_retranscribe(entry, cx))
                || self
                    .retry
                    .as_ref()
                    .is_some_and(|retry| retry.input == *entry) =>
            {
                (i18n::t_in(locale, Key::DictationReplayAction).into(), false)
            }
            _ => return None,
        };
        let mut area = kit::stack().w_full().min_w_0().gap(kit::SPACE_2);
        let mut actions = div().flex().flex_wrap().items_center().gap(kit::SPACE_2);
        // Keep the other rows at their original height so the selected
        // row and its cancel button stay in view when a preview starts.
        let Some(retry) = self.retry.as_ref().filter(|retry| retry.input == *entry) else {
            let input = entry.clone();
            return Some(
                area.child(
                    actions
                        .child(kit::design_button(
                            ("dictation-retry", index),
                            label,
                            ActionStyle {
                                variant: ActionVariant::Link,
                                disabled_reason: self
                                    .retry
                                    .as_ref()
                                    .map(|_| i18n::t_in(locale, Key::DictationRetryBusy).into()),
                                ..ActionStyle::default()
                            },
                            cx,
                            move |this, window, cx| {
                                this.focus.focus(window, cx);
                                this.start_retry(&input, cx);
                            },
                        ))
                        .child(
                            text_line(
                                ("dictation-retry-send", index),
                                Role::Label,
                                i18n::t(
                                    if let Some(review) = &entry.rewrite_review {
                                        warning_key(review.warning)
                                    } else if replay {
                                        Key::DictationReplayLocal
                                    } else {
                                        Key::DictationRetrySend
                                    },
                                    cx,
                                ),
                            )
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground),
                        ),
                ),
            );
        };
        let status = ("dictation-retry-status", index);
        let mut dismiss = Key::CommonCancel;
        match &retry.step {
            Step::Ready(plan) => {
                area = area
                    .child(
                        text_line(("dictation-retry-step", index), Role::Label, label)
                            .text_role(TextRole::Caption)
                            .whitespace_normal(),
                    )
                    .child(
                        text_line(
                            ("dictation-retry-recipients", index),
                            Role::Label,
                            i18n::fmt_in(
                                locale,
                                Key::DictationRetryRecipients,
                                &[("providers", &plan.providers.join(", "))],
                            ),
                        )
                        .text_role(TextRole::Body)
                        .whitespace_normal(),
                    );
                let attempt = retry.cancelled.clone();
                actions = actions.child(kit::design_button(
                    ("dictation-retry-confirm", index),
                    i18n::t(Key::DictationRetryConfirm, cx),
                    ActionStyle::default(),
                    cx,
                    move |this, window, cx| {
                        this.focus.focus(window, cx);
                        this.run_retry(&attempt, cx);
                    },
                ));
            }
            Step::Checking | Step::Running { .. } => {
                area = area.child(kit::status_line(
                    status,
                    StatusKind::Pending,
                    i18n::t(
                        if matches!(retry.step, Step::Checking) {
                            Key::DictationRetryChecking
                        } else {
                            Key::DictationRetryRunning
                        },
                        cx,
                    ),
                    cx,
                ));
            }
            Step::Saving => {
                return Some(area.child(kit::status_line(
                    status,
                    StatusKind::Pending,
                    i18n::t(Key::DictationRetrySaving, cx),
                    cx,
                )));
            }
            Step::Review(preview) => {
                area = area
                    .child(
                        text_line(
                            ("dictation-retry-proposed", index),
                            Role::Label,
                            i18n::t(Key::DictationRetryProposed, cx),
                        )
                        .text_role(TextRole::Caption),
                    )
                    .child(
                        text_line(
                            ("dictation-retry-after", index),
                            Role::Label,
                            preview.after.clone(),
                        )
                        .whitespace_normal()
                        .text_role(TextRole::Body),
                    );
                if let Some(review) = &entry.rewrite_review {
                    area = area.child(kit::status_line(
                        status,
                        StatusKind::Attention,
                        i18n::t(warning_key(review.warning), cx),
                        cx,
                    ));
                }
                if rewrite_next {
                    area = area.child(kit::status_line(
                        status,
                        StatusKind::Info,
                        i18n::t(Key::DictationRetryNext, cx),
                        cx,
                    ));
                }
                if replay || entry.original_text.is_none() {
                    area = area.child(kit::status_line(
                        ("dictation-retry-no-original", index),
                        StatusKind::Attention,
                        i18n::t(
                            if replay {
                                Key::DictationReplayReplace
                            } else {
                                Key::DictationRetryNoOriginal
                            },
                            cx,
                        ),
                        cx,
                    ));
                }
                let attempt = retry.cancelled.clone();
                actions = actions.child(kit::design_button(
                    ("dictation-retry-apply", index),
                    i18n::t(Key::DictationRetryReplace, cx),
                    ActionStyle::default(),
                    cx,
                    move |this, window, cx| {
                        this.focus.focus(window, cx);
                        this.apply_retry(&attempt, cx);
                    },
                ));
                dismiss = Key::DictationRetryKeep;
            }
        }
        let attempt = retry.cancelled.clone();
        Some(area.child(actions.child(kit::text_action(
            ("dictation-retry-cancel", index),
            i18n::t(dismiss, cx),
            cx,
            move |this, window, cx| {
                if !attempt.load(Ordering::Acquire) {
                    this.focus.focus(window, cx);
                    this.cancel_retry(cx);
                }
            },
        ))))
    }
}
