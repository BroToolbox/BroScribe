//! One explicit opt-in after preview, then a separate action on the
//! difference. No terms, proposal or clipboard text cached across draws.

use super::*;
use crate::dictation::DictationController;
use broscribe_platform::visual_context::{DictationSample, SpellingPreview};

#[derive(PartialEq)]
enum Step {
    Reading,
    Offer,
    Requested,
    Proposed,
    CopyRequested,
    Confirming,
}

pub(super) struct Controls {
    pub(super) controller: gpui::WeakEntity<DictationController>,
    _result: Subscription,
    step: Step,
}

impl Controls {
    pub(super) fn new(
        controller: &Entity<DictationController>,
        selection: SessionId,
        cx: &mut Context<VisualSession>,
    ) -> Self {
        Self {
            step: Step::Reading,
            controller: controller.downgrade(),
            _result: cx.observe(controller, move |_, controller, cx| {
                if controller.read(cx).spelling_entry(&selection).is_some() {
                    cx.notify();
                }
            }),
        }
    }

    pub(super) fn offer(&mut self) {
        if self.step == Step::Reading {
            self.step = Step::Offer;
        }
    }

    pub(super) fn action(&self) -> Option<Key> {
        match self.step {
            Step::Offer => Some(Key::VisualReviewSpelling),
            Step::Proposed => Some(Key::VisualCopySpelling),
            _ => None,
        }
    }

    pub(super) fn requested(&self) -> bool {
        !matches!(self.step, Step::Reading | Step::Offer)
    }

    pub(super) fn copy_requested(&self) -> bool {
        self.step == Step::CopyRequested
    }

    pub(super) fn confirm_copy(&mut self) {
        if self.copy_requested() {
            self.step = Step::Confirming;
        }
    }
}

impl VisualSession {
    pub(super) fn wake_on_check(&mut self, cx: &mut Context<Self>) {
        if let Some((ready, remaining)) = self
            .reader
            .as_mut()
            .and_then(ContextReader::take_dictation_update)
        {
            let timeout = cx.background_executor().timer(remaining);
            self.redraw = Some(cx.spawn(async move |view, cx| {
                let _ = futures::future::select(ready, timeout).await;
                let _ = view.update(cx, |_, cx| cx.notify());
            }));
        }
    }

    pub(super) fn spelling_action(
        &mut self,
        id: &FocusHandle,
        action: Key,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self
            .panel
            .as_ref()
            .filter(|p| p.one_shot() && &p.safe == id)
        else {
            return;
        };
        let Some(controls) = self
            .spelling
            .as_mut()
            .filter(|c| c.action() == Some(action))
        else {
            return;
        };
        if !panel.shown(window) || window.window_handle().window_id() != self.owner {
            self.revoke(window, cx);
            return;
        }
        if controls.step == Step::Proposed {
            // Defer copying to a checked presentation of this exact result.
            controls.step = Step::CopyRequested;
        } else if let Some(controller) = controls.controller.upgrade()
            && controller.update(cx, |ctl, _| ctl.request_spelling(&panel.scope.session))
        {
            controls.step = Step::Requested;
        } else {
            self.revoke(window, cx);
            return;
        }
        // The activated button disappears. Keep Escape on the card and
        // don't give a future Copy action the focus from Review.
        panel.safe.focus(window, cx);
        cx.notify();
    }

    pub(super) fn spelling_line(
        &mut self,
        controller: &Entity<DictationController>,
        live: Live<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let panel = self.panel.as_ref()?;
        if !panel.shown(window)
            || panel.requests.as_ref() != live.requests
            || !live.may_offer(&panel.scope)
        {
            self.revoke(window, cx);
            return None;
        }
        let selection = &panel.scope.session;
        let entry = controller.read(cx).spelling_entry(selection)?;
        let sample = DictationSample {
            session: selection,
            // Only confirmed, nonliteral completions qualify for review.
            speech_confirmed: true,
            literal: false,
            recognized: entry.original_text.as_deref().unwrap_or(&entry.text),
            processed: &entry.text,
        };
        let controls = self.spelling.as_mut()?;
        // Consume any in-flight presentation while the independent editor
        // check runs. Never let a redraw alone approve a clipboard write.
        let copy = match self.reader.as_mut()?.preview_spelling(live, sample) {
            SpellingPreview::Inactive => {
                self.revoke(window, cx);
                return None;
            }
            SpellingPreview::Pending => {
                self.wake_on_check(cx);
                return None;
            }
            SpellingPreview::NoChange => None,
            SpellingPreview::Change(_) if controls.copy_requested() => return None,
            SpellingPreview::Change(diff) if controls.step == Step::Confirming => {
                Some([diff.prefix, diff.after, diff.suffix].concat())
            }
            SpellingPreview::Change(diff) => {
                controls.step = Step::Proposed;
                return Some(i18n::fmt(
                    Key::VisualSpelling,
                    &[("before", diff.before), ("after", diff.after)],
                    cx,
                ));
            }
        };
        controller.update(cx, |ctl, cx| ctl.finish_spelling(selection, copy, cx));
        self.revoke(window, cx);
        None
    }
}
