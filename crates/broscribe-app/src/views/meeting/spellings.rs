//! Explicit, per-occurrence review in Find. Opening a transcript never reads
//! local spellings and no occurrence is selected by default.
use super::*;
use crate::ui::format::integer_in;
use broscribe_core::dictation::{DictationStore, SpellingReview, SpellingSelection};
use std::rc::Rc;

pub(super) enum Panel {
    Loading {
        _task: Task<()>,
    },
    Ready {
        review: SpellingReview,
        index: usize,
        selected: BTreeSet<usize>,
        frame: Rc<()>,
    },
}

#[derive(Clone, Copy)]
enum Action {
    Previous,
    Next,
    Toggle,
    Apply,
    Cancel,
}

impl MeetingView {
    pub(super) fn can_review_spellings(&self, cx: &App) -> bool {
        self.find_open
            && self.busy.is_none()
            && self.transcript_speaker.is_empty()
            && !self.translation.active()
            && self.line_edit.is_none()
            && !self.line_text_unsaved(cx)
            && self
                .data
                .as_ref()
                .is_some_and(|d| d.meeting.processing.status == ProcessingStatus::Done)
    }

    pub(super) fn review_spellings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.spelling_review.is_some() || !self.can_review_spellings(cx) {
            return;
        }
        let Some(data) = &self.data else { return };
        let meeting = data.meeting.clone();
        let store = DictationStore::new(&self.state.read(cx).paths().data_dir);
        self.edit_status.remove(&EditTarget::Replace);
        self.detail_focus.focus(window, cx);
        let request = cx.background_spawn(async move { store.review_spellings(&meeting) });
        let task = cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |view, cx| {
                view.spelling_review = None;
                cx.notify();
                if !view.can_review_spellings(cx) {
                    return;
                }
                let notice = match result {
                    Ok(review) if !review.occurrences.is_empty() => {
                        view.spelling_review = Some(Panel::Ready {
                            review,
                            index: 0,
                            selected: BTreeSet::new(),
                            frame: Rc::new(()),
                        });
                        view.show_spelling_match();
                        return;
                    }
                    Ok(_) => Notice::Done(Key::DictationSpellingNone),
                    Err(e) if e.code() == "spelling_matches_limit" => {
                        Notice::Failure(Key::DictationSpellingMany)
                    }
                    Err(_) => Notice::Failure(Key::DictationSpellingFailed),
                };
                view.edit_status.insert(EditTarget::Replace, notice);
            });
        });
        self.spelling_review = Some(Panel::Loading { _task: task });
        cx.notify();
    }

    fn show_spelling_match(&mut self) {
        let Some(Panel::Ready { review, index, .. }) = &self.spelling_review else {
            return;
        };
        let id = review.occurrences[*index].segment_id;
        if let Some(ix) = self
            .data
            .as_ref()
            .and_then(|d| d.lines.iter().position(|l| l.segment_ids.contains(&id)))
        {
            self.show_match(ix);
        }
    }

    fn spelling_action(
        &mut self,
        action: Action,
        shown: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let available = self.can_review_spellings(cx);
        let Some(Panel::Ready {
            review,
            index,
            selected,
            frame,
        }) = &mut self.spelling_review
        else {
            return;
        };
        // A delayed press must act only on the exact match and selection shown.
        if !Rc::ptr_eq(frame, shown) {
            return;
        }
        *frame = Rc::new(());
        match action {
            Action::Previous => *index = index.saturating_sub(1),
            Action::Next => *index = (*index + 1).min(review.occurrences.len() - 1),
            Action::Toggle => {
                let n = review.occurrences[*index].number;
                if !selected.remove(&n) {
                    selected.insert(n);
                }
            }
            Action::Cancel => self.open_find(window, cx),
            Action::Apply if available && !selected.is_empty() => {
                let selection = SpellingSelection {
                    revision: review.revision.clone(),
                    selected: std::mem::take(selected),
                };
                self.spelling_review = None;
                self.reveal_find_bar();
                self.detail_focus.focus(window, cx);
                let store = DictationStore::new(&self.state.read(cx).paths().data_dir);
                self.commit_replacements(
                    selection.selected.len() as u64,
                    None,
                    move |meeting| store.spelling_edits(meeting, &selection),
                    window,
                    cx,
                );
            }
            Action::Apply => {}
        }
        if matches!(action, Action::Previous | Action::Next) {
            self.show_spelling_match();
        }
        cx.notify();
    }

    pub(super) fn spelling_panel(&self, cx: &Context<Self>) -> Option<Div> {
        let locale = i18n::locale(cx);
        let Panel::Ready {
            review,
            index,
            selected,
            frame,
        } = self.spelling_review.as_ref()?
        else {
            return Some(div().child(kit::status_line(
                "spelling-loading",
                StatusKind::Pending,
                i18n::t_in(locale, Key::CommonLoading),
                cx,
            )));
        };
        let hit = &review.occurrences[*index];
        let label = i18n::fmt_in(
            locale,
            Key::DictationSpellingMatch,
            &[
                ("i", &integer_in(locale, hit.number)),
                ("total", &integer_in(locale, review.occurrences.len())),
                ("time", &format_clock(hit.at_s)),
                ("heard", &hit.heard),
                ("written", &hit.written),
            ],
        );
        let text = format!("{label}  {}[{}]{}", hit.prefix, hit.heard, hit.suffix);
        let toggle = if selected.contains(&hit.number) {
            Key::DictationSpellingDeselect
        } else {
            Key::DictationSpellingSelect
        };
        let apply = i18n::fmt_in(
            locale,
            Key::DictationSpellingApply,
            &[("count", &integer_in(locale, selected.len()))],
        );
        let control = |id: &'static str, label: String, enabled, action| {
            let shown = frame.clone();
            button(id, label, enabled, cx, move |this, window, cx| {
                this.spelling_action(action, &shown, window, cx)
            })
            .small()
        };
        Some(
            kit::stack()
                .px(kit::SPACE_3)
                .py(kit::SPACE_1)
                .w_full()
                .child(text_line("spelling-context", Role::Label, text).w_full())
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(kit::SPACE_2)
                        .child(
                            control(
                                "spelling-prev",
                                i18n::t_in(locale, Key::MeetingTranscriptPrevious).into(),
                                *index > 0,
                                Action::Previous,
                            )
                            .ghost(),
                        )
                        .child(
                            control(
                                "spelling-next",
                                i18n::t_in(locale, Key::MeetingTranscriptNext).into(),
                                hit.number < review.occurrences.len(),
                                Action::Next,
                            )
                            .ghost(),
                        )
                        .child(control(
                            "spelling-toggle",
                            i18n::t_in(locale, toggle).into(),
                            true,
                            Action::Toggle,
                        ))
                        .child(control(
                            "spelling-apply",
                            apply,
                            !selected.is_empty() && self.can_review_spellings(cx),
                            Action::Apply,
                        ))
                        .child(
                            control(
                                "spelling-cancel",
                                i18n::t_in(locale, Key::CommonCancel).into(),
                                true,
                                Action::Cancel,
                            )
                            .ghost(),
                        ),
                ),
        )
    }
}
