//! The controller holds the ordinary result while the original panel
//! compares it. Only an explicit copy can bring a spelling out of the panel.

use super::*;
use broscribe_core::dictation::DictationStage;
use broscribe_platform::visual_context::SessionId;

const REVIEW_LIMIT: Duration = Duration::from_secs(60);

pub(super) struct Review {
    selection: SessionId,
    pub(super) capture: Option<CaptureOwner>,
    pub(super) entry: Option<Box<DictationEntry>>,
}

impl Session {
    pub(super) fn begin_spelling_review(&mut self, cx: &mut Context<DictationController>) -> bool {
        let Some(review) = self.spelling.as_mut() else {
            return false;
        };
        let Some(capture) = self.visual_capture.take() else {
            return false;
        };
        if self.phase != Phase::Listening
            || !review.selection.active()
            || !capture.begin_review(Instant::now() + REVIEW_LIMIT)
        {
            return false;
        }
        review.capture = Some(capture);
        let serial = self.serial;
        let timeout = cx.background_executor().timer(REVIEW_LIMIT);
        cx.spawn(async move |this, cx| {
            timeout.await;
            let _ = this.update(cx, |controller, _| {
                if let Some(session) = controller.session.as_mut().filter(|s| s.serial == serial)
                    && let Some(review) = &mut session.spelling
                {
                    // Dropping the owner closes the panel, even if the
                    // worker or the application has stopped sending events.
                    review.capture = None;
                }
            });
        })
        .detach();
        true
    }

    pub(super) fn reviewing_spelling(&self) -> bool {
        self.spelling.as_ref().is_some_and(|r| {
            r.selection.active() && r.capture.as_ref().is_some_and(CaptureOwner::reviewing)
        })
    }

    pub(super) fn can_review_spelling(&self, id: &DictationId, entry: &DictationEntry) -> bool {
        self.reviewing_spelling()
            && self.phase == Phase::Writing
            && !self.literal
            && self.started.as_ref() == Some(id)
            && &entry.id == id
            && entry.stage == Some(DictationStage::Finished)
            && entry.rewrite_review.is_none()
            && matches!(
                entry.outcome,
                DictationDeliveryRecord::SavedOnly { reason: None }
            )
    }
}

impl DictationController {
    pub(crate) fn request_spelling(&mut self, selection: &SessionId) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        if session.phase != Phase::Listening
            || session.visual_prompt.is_none()
            || !session
                .visual_capture
                .as_ref()
                .is_some_and(CaptureOwner::requested_terms)
            || !selection.active()
            || session.spelling.is_some()
        {
            return false;
        }
        // The recording limit can close the panel before the app even
        // hears about Stop. Losing the panel must never turn Paste back on.
        session.review_copy_only = true;
        session.spelling = Some(Review {
            selection: selection.clone(),
            capture: None,
            entry: None,
        });
        true
    }

    pub(crate) fn withdraw_spelling(&mut self, selection: &SessionId) {
        if let Some(session) = &mut self.session
            && session.phase == Phase::Listening
            && session
                .spelling
                .as_ref()
                .is_some_and(|r| &r.selection == selection)
        {
            session.spelling = None;
            session.review_copy_only = false;
        }
    }

    pub(crate) fn spelling_entry(&self, selection: &SessionId) -> Option<&DictationEntry> {
        let session = self.session.as_ref()?;
        let review = session.spelling.as_ref()?;
        if self.shortcut_interrupted
            || &review.selection != selection
            || !session.reviewing_spelling()
        {
            return None;
        }
        review.entry.as_deref()
    }

    pub(crate) fn finish_spelling(
        &mut self,
        selection: &SessionId,
        copy: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.spelling_entry(selection).is_none() {
            return;
        }
        if let Some(session) = &mut self.session
            && let Some(entry) = session.spelling.take().and_then(|r| r.entry)
        {
            let serial = session.serial;
            self.complete(serial, *entry, copy, cx);
        }
    }
}
