//! One explicit retry at a time. Only the read-only preview is cancellable.
//! Saving is a local history edit and must finish even if the view goes away.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use broscribe_core::dictation::{DictationRetryPreview, DictationStage, DictationStore};
use gpui::AppContext as _;

use super::*;

pub(super) struct Retry {
    pub(super) input: DictationEntry,
    cancelled: Arc<AtomicBool>,
    step: Step,
}

enum Step {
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

fn failure(code: &str) -> Key {
    match code {
        "not_found" | "preview_changed" => Key::DictationRetryChanged,
        "consent_required" | "unsupported" => Key::DictationRetryProvider,
        _ => Key::DictationRetryFailed,
    }
}

impl DictationView {
    fn retry_current(&self, input: &DictationEntry, cx: &App) -> bool {
        let max = self.state.read(cx).config().dictation.history_max;
        self.on_tab
            && self.controller(cx).is_some_and(|ctl| {
                ctl.read(cx)
                    .recents()
                    .is_some_and(|entries| entries.iter().take(max.into()).any(|row| row == input))
            })
    }

    pub(super) fn drop_stale_retry(&mut self, cx: &App) {
        // A save reports its own outcome, even if a refresh wins the race.
        if let Some(retry) = &self.retry
            && !matches!(retry.step, Step::Saving)
            && !self.retry_current(&retry.input, cx)
        {
            self.retry_issue = Some(Key::DictationRetryChanged);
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
        let state = self.state.read(cx);
        let store = DictationStore::new(&state.paths().data_dir);
        let cli = state.cli().clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (send, stdin) = std::sync::mpsc::channel();
        self.retry_issue = None;
        self.retry = Some(Retry {
            input: input.clone(),
            cancelled: cancelled.clone(),
            step: Step::Running { _stdin: stdin },
        });
        cx.notify();
        let input = input.clone();
        let flag = cancelled.clone();
        let work = cx.background_spawn(async move {
            let args = [
                "dictate".into(),
                "recents".into(),
                "retry".into(),
                input.id.as_str().into(),
                "--expect-revision".into(),
            ];
            let revision = store
                .retry_revision(&input)
                .map_err(|_| Key::DictationRetryFailed)?;
            if flag.load(Ordering::Acquire) {
                return Err(Key::DictationRetryChanged);
            }
            let json = cli
                .run_blocking_cooperative_stdin(&args, revision.as_bytes(), move |pipe| {
                    let _ = send.send(pipe);
                })
                .map_err(|error| failure(&error.code))?;
            let preview: DictationRetryPreview =
                serde_json::from_value(json).map_err(|_| Key::DictationRetryFailed)?;
            if store
                .preview_retry(&input, &preview.after)
                .map_err(|error| failure(error.code()))?
                != preview
            {
                return Err(Key::DictationRetryChanged);
            }
            Ok(preview)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                match result {
                    Ok(preview) => {
                        if let Some(retry) = &mut this.retry {
                            retry.step = Step::Review(preview);
                        }
                    }
                    Err(key) => {
                        this.retry = None;
                        this.retry_issue = Some(key);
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
        self.drop_stale_retry(cx);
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
                    Key::DictationRetryChanged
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
                    Err(key) => this.retry_issue = Some(key),
                }
                cx.notify();
            });
            controller.update(cx, |ctl, cx| ctl.refresh_recents(cx));
        })
        .detach();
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
                (i18n::t_in(locale, Key::DictationRetryRewrite).into(), false)
            }
            _ => return None,
        };
        let mut area = kit::stack().w_full().min_w_0().gap(kit::SPACE_2);
        let mut actions = div().flex().flex_wrap().items_center().gap(kit::SPACE_2);
        let Some(retry) = &self.retry else {
            let input = entry.clone();
            return Some(
                area.child(
                    actions
                        .child(kit::text_action(
                            ("dictation-retry", index),
                            label,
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
                                i18n::t(Key::DictationRetrySend, cx),
                            )
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground),
                        ),
                ),
            );
        };
        if retry.input != *entry {
            return None;
        }
        let status = ("dictation-retry-status", index);
        let mut dismiss = Key::CommonCancel;
        match &retry.step {
            Step::Running { .. } => {
                area = area.child(kit::status_line(
                    status,
                    StatusKind::Pending,
                    i18n::t(Key::DictationRetryRunning, cx),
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
                if rewrite_next {
                    area = area.child(kit::status_line(
                        status,
                        StatusKind::Info,
                        i18n::t(Key::DictationRetryNext, cx),
                        cx,
                    ));
                }
                if entry.original_text.is_none() {
                    area = area.child(kit::status_line(
                        ("dictation-retry-no-original", index),
                        StatusKind::Attention,
                        i18n::t(Key::DictationRetryNoOriginal, cx),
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
