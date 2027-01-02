//! Separate opt-in for one batch in a simulated presentation. Real hosts
//! never supply a destination. Only the recording host knows the journal.
use super::*;
use broscribe_core::{
    Library,
    config::VisualAppId,
    ledger::visual::{self, Excerpt, ExcerptKind, SelectionPreview},
    schema,
};
use broscribe_platform::visual_context::{Method, Slide};
use chrono::{DateTime, FixedOffset};
use gpui::{Div, Task};
use std::collections::BTreeSet;
use std::num::NonZeroU64;

#[derive(Clone)]
pub(super) struct Destination {
    pub library: Library,
    pub session: String,
    pub start: DateTime<FixedOffset>,
    pub expiry: DateTime<FixedOffset>,
}

pub(super) struct Review {
    destination: Destination,
    run: Option<Run>,
    saved: bool,
}

// While choosing, keep positions only. first_seen survives a refresh only
// when all cues still match. A method switch also needs a fresh decision.
struct Run {
    method: Method,
    first: Duration,
    page: FocusHandle,
    buttons: Vec<(&'static str, Key, Action)>,
    queued: Option<Action>,
    selected: BTreeSet<usize>,
    stage: Stage,
    lifetime: Arc<()>,
}

enum Stage {
    Choose(usize),
    Waiting { _task: Task<()> },
    Check(Box<SelectionPreview>, usize),
    Saved,
    Unconfirmed,
}

#[derive(Clone, Copy)]
enum Action {
    Next,
    Toggle,
    Review,
    Back,
    Save,
}

impl Review {
    pub(super) fn new(destination: Destination) -> Self {
        Self {
            destination,
            run: None,
            saved: false,
        }
    }

    pub(super) fn clear(&mut self) {
        // Forget all cue positions and pending actions on a transition.
        // A confirmed batch still occupies the recording's only save slot.
        self.saved |= self
            .run
            .take()
            .is_some_and(|run| matches!(run.stage, Stage::Saved));
    }

    // Pressing a button can redraw the panel before mouse-up. Keep only
    // controls for the last displayed page mounted, never its text. A
    // worker finishing in the meantime must not introduce a Save button.
    pub(super) fn pending(&self, cx: &Context<VisualSession>) -> Option<Div> {
        let run = self.run.as_ref()?;
        (!run.buttons.is_empty()).then(|| run.controls(cx))
    }

    pub(super) fn present(
        &mut self,
        scope: &Scope,
        method: Method,
        slide: &Slide,
        cx: &mut Context<VisualSession>,
    ) -> Div {
        if self.destination.expiry <= schema::now() {
            self.clear();
            return message(Key::VisualSelectionUnavailable, cx);
        }
        if slide.changed
            || self
                .run
                .as_ref()
                .is_some_and(|r| r.method != method || r.first != slide.first_seen)
        {
            self.clear();
        }
        if self.saved {
            return message(Key::VisualSelectionSaved, cx);
        }
        let run = self.run.get_or_insert_with(|| Run {
            method,
            first: slide.first_seen,
            page: cx.focus_handle(),
            buttons: Vec::new(),
            queued: None,
            selected: BTreeSet::new(),
            stage: Stage::Choose(0),
            lifetime: Arc::new(()),
        });
        let cues = &slide.cues;
        let items: Vec<_> = [
            (ExcerptKind::Title, cues.title.as_slice()),
            (ExcerptKind::Ticket, cues.tickets.as_slice()),
            (ExcerptKind::Row, cues.rows.as_slice()),
            (ExcerptKind::Code, cues.code.as_slice()),
        ]
        .into_iter()
        .flat_map(|(kind, texts)| texts.iter().map(move |text| (kind, text)))
        .collect();
        if let Some(action) = run.queued.take() {
            // Rotate the element namespace *and* the callback identity.
            // Neither half of a click may apply to another page.
            run.page = cx.focus_handle();
            match (&mut run.stage, action) {
                (Stage::Choose(at), Action::Next) => *at = (*at + 1) % items.len(),
                (Stage::Choose(at), Action::Toggle) => {
                    if !run.selected.remove(at) {
                        run.selected.insert(*at);
                    }
                }
                (Stage::Choose(_), Action::Review) if !run.selected.is_empty() => {
                    if let Some(batch) = run.batch(scope, slide.last_seen, &items) {
                        let dest = self.destination.clone();
                        run.submit(scope, dest.library, cx, move |tx| {
                            let Some(capture_ms) =
                                batch.first().and_then(|cue| NonZeroU64::new(cue.last_ms))
                            else {
                                return Ok(None);
                            };
                            Ok(SelectionPreview::prepare(
                                tx,
                                &dest.session,
                                dest.start,
                                capture_ms,
                                dest.expiry,
                                batch,
                            )?
                            .map(|p| Stage::Check(Box::new(p), 0)))
                        });
                    } else {
                        run.stage = Stage::Unconfirmed;
                    }
                }
                (Stage::Check(preview, at), Action::Next) if *at + 1 < preview.excerpts().len() => {
                    *at += 1
                }
                (Stage::Check(..), Action::Back) => run.stage = Stage::Choose(0),
                (Stage::Check(preview, at), Action::Save)
                    if *at + 1 == preview.excerpts().len() =>
                {
                    if let Stage::Check(preview, _) =
                        std::mem::replace(&mut run.stage, Stage::Unconfirmed)
                    {
                        run.submit(scope, self.destination.library.clone(), cx, move |tx| {
                            Ok(preview.confirm(tx)?.map(|_| Stage::Saved))
                        });
                    }
                }
                _ => {}
            }
        }
        run.render(&items, slide.last_seen, cx)
    }
}

impl Run {
    fn batch(
        &self,
        scope: &Scope,
        last: Duration,
        items: &[(ExcerptKind, &String)],
    ) -> Option<Vec<Excerpt>> {
        let app = VisualAppId::parse(&scope.target.app_id).ok()?;
        self.selected
            .iter()
            .map(|&index| {
                let &(kind, text) = items.get(index)?;
                Some(Excerpt {
                    id: NonZeroU64::new(index as u64 + 1)?,
                    revision: NonZeroU64::MIN,
                    app: app.clone(),
                    area: if scope.target.region.is_some() {
                        visual::Area::Region
                    } else {
                        visual::Area::Window
                    },
                    method: match self.method {
                        Method::Accessibility => visual::Method::Accessibility,
                        Method::LocalOcr => visual::Method::LocalOcr,
                    },
                    kind,
                    first_ms: self.first.as_millis().try_into().ok()?,
                    last_ms: last.as_millis().try_into().ok()?,
                    text: text.clone(),
                })
            })
            .collect()
    }

    fn submit(
        &mut self,
        scope: &Scope,
        library: Library,
        cx: &mut Context<VisualSession>,
        operation: impl FnOnce(&broscribe_core::WriteTx<'_>) -> broscribe_core::Result<Option<Stage>>
        + Send
        + 'static,
    ) {
        let session = scope.session.clone();
        let token = Arc::downgrade(&self.lifetime);
        let page = self.page.clone();
        let job = cx.background_executor().spawn(async move {
            if token.strong_count() == 0 || !session.settings_current() {
                return None;
            }
            library
                .write(|tx| {
                    // A write can queue behind a long-running library operation.
                    if token.strong_count() == 0 || !session.active() {
                        return Ok(None);
                    }
                    operation(tx)
                })
                .ok()
                .flatten()
        });
        self.stage = Stage::Waiting {
            _task: cx.spawn(async move |view, cx| {
                let result = job.await;
                let _ = view.update(cx, |view, cx| {
                    if let Some(run) = view.review_page(&page) {
                        run.stage = result.unwrap_or(Stage::Unconfirmed);
                        cx.notify();
                    }
                });
            }),
        };
    }

    fn render(
        &mut self,
        items: &[(ExcerptKind, &String)],
        last: Duration,
        cx: &Context<VisualSession>,
    ) -> Div {
        self.buttons.clear();
        let (kind, text, last, caption) = match &self.stage {
            Stage::Choose(at) => {
                let key = if self.selected.contains(at) {
                    Key::VisualSelectionRemove
                } else {
                    Key::VisualSelectionInclude
                };
                self.buttons.push(("cue-toggle", key, Action::Toggle));
                if items.len() > 1 {
                    self.buttons
                        .push(("cue-next", Key::VisualSelectionNext, Action::Next));
                }
                if !self.selected.is_empty() {
                    self.buttons
                        .push(("cue-review", Key::VisualSelectionReview, Action::Review));
                }
                let (kind, text) = items[*at];
                let caption = i18n::fmt(
                    Key::VisualSelectionPosition,
                    &[
                        ("at", &(at + 1).to_string()),
                        ("total", &items.len().to_string()),
                        ("count", &self.selected.len().to_string()),
                    ],
                    cx,
                );
                (kind, text, last, caption)
            }
            Stage::Check(preview, at) => {
                let cue = &preview.excerpts()[*at];
                let count = preview.excerpts().len();
                let caption = i18n::fmt(
                    Key::VisualSelectionDeadline,
                    &[
                        ("at", &(at + 1).to_string()),
                        ("total", &count.to_string()),
                        (
                            "time",
                            &crate::ui::format::local_date_time_in(
                                i18n::locale(cx),
                                &preview.expires_at(),
                            ),
                        ),
                    ],
                    cx,
                );
                self.buttons
                    .push(("cue-back", Key::VisualSelectionBack, Action::Back));
                self.buttons.push(if at + 1 == count {
                    ("cue-save", Key::VisualSelectionSave, Action::Save)
                } else {
                    ("cue-continue", Key::VisualSelectionNext, Action::Next)
                });
                (
                    cue.kind,
                    &cue.text,
                    Duration::from_millis(cue.last_ms),
                    caption,
                )
            }
            Stage::Waiting { .. } => return message(Key::VisualSelectionWaiting, cx),
            Stage::Saved => return message(Key::VisualSelectionSaved, cx),
            Stage::Unconfirmed => return message(Key::VisualSelectionUnavailable, cx),
        };
        let key = match kind {
            ExcerptKind::Title => Key::VisualSlideTitle,
            ExcerptKind::Ticket => Key::VisualSlideTickets,
            ExcerptKind::Row => Key::VisualSlideRows,
            ExcerptKind::Code => Key::VisualSlideCode,
        };
        let heading = presentation::slide_heading(self.method, self.first, last, cx);
        self.controls(cx)
            .child(
                text_line("cue-source", Role::Label, heading)
                    .min_w_0()
                    .text_role(TextRole::Label),
            )
            .child(
                text_line(
                    "cue-text",
                    Role::Label,
                    i18n::fmt(key, &[("text", text)], cx),
                )
                .min_w_0()
                .text_role(TextRole::Body),
            )
            .child(
                text_line("cue-position", Role::Label, caption)
                    .min_w_0()
                    .text_role(TextRole::Body),
            )
    }

    fn controls(&self, cx: &Context<VisualSession>) -> Div {
        let actions = div().flex().flex_wrap().gap_2().children(
            self.buttons
                .iter()
                .map(|&(id, key, action)| self.button(id, key, action, cx)),
        );
        div()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().id(&self.page).child(actions))
    }

    fn button(
        &self,
        id: &'static str,
        key: Key,
        action: Action,
        cx: &Context<VisualSession>,
    ) -> kit::Button {
        let page = self.page.clone();
        kit::Button::new(id)
            .label(i18n::t(key, cx))
            .on_click(cx.listener(move |view, event, window, cx| {
                cx.stop_propagation();
                if single_activation(event)
                    && window.window_handle().window_id() == view.owner
                    && view
                        .panel
                        .as_ref()
                        .is_some_and(|p| p.phase == Phase::Allowed && p.shown(window))
                    && let Some(run) = view.review_page(&page)
                    && run.queued.is_none()
                {
                    run.queued = Some(action);
                    cx.notify();
                }
            }))
    }
}

impl VisualSession {
    fn review_page(&mut self, page: &FocusHandle) -> Option<&mut Run> {
        self.preview
            .as_mut()?
            .review
            .as_mut()?
            .run
            .as_mut()
            .filter(|r| &r.page == page)
    }
}

fn message(key: Key, cx: &App) -> Div {
    div().min_w_0().flex_none().child(
        text_line("cue-result", Role::Label, i18n::t(key, cx))
            .min_w_0()
            .text_role(TextRole::Body),
    )
}
