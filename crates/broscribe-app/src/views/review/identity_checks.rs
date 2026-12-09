mod render;

use broscribe_core::ops::{
    IdentityAlert, IdentityCheckDecision, IdentityCheckGroup, IdentityChecks,
};
use gpui::{
    Div, InteractiveElement as _, ParentElement as _, Role, StatefulInteractiveElement as _,
    Styled as _, component::button::ButtonVariants as _,
};

use super::{
    Context, ReviewView, Route, SharedString, button, core_user_text, div, failure_text, kit,
    label_of, playback_of,
};
use crate::ui::{format::count, kit::StatusKind, subheading, text_line};
use crate::views::people::{Clip, clip_of};

pub(super) type Snapshot = Option<std::result::Result<IdentityChecks, String>>;

impl ReviewView {
    pub(super) fn stop_identity_check_sample(&mut self, cx: &mut Context<Self>) {
        if self
            .playback
            .active()
            .is_some_and(|key| key.starts_with("identity-check/"))
        {
            self.playback.stop(&self.state, cx);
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

    fn keep_identification(&mut self, decision: IdentityCheckDecision, cx: &mut Context<Self>) {
        if self.saving.is_some() || self.identity.saving {
            self.wait_for_write(cx);
            return;
        }
        self.identity.saving = true;
        self.message = Some("Saving identification…".into());
        self.message_kind = StatusKind::Pending;
        self.playback.stop(&self.state, cx);
        let app = self.state.read(cx);
        let lib = app.library().clone();
        let config = app.config().clone();
        let task = cx.background_executor().spawn(async move {
            lib.write(|tx| broscribe_core::ops::keep_identification(tx, &decision, &config))
        });
        cx.spawn(async move |view, cx| {
            let result = task.await;
            view.update(cx, |this, cx| {
                this.identity.saving = false;
                match result {
                    Ok(()) => {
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
}
