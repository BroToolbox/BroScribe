use super::*;
use crate::ui::format::integer_in;
use broscribe_core::dictation::{
    DictationStore, GlossaryPreview, GlossaryStatus, SavedSpelling, Spelling, SpellingSelection,
};
use gpui::{AppContext as _, PathPromptOptions};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct Panel {
    pairs: Vec<SavedSpelling>,
    message: Option<Key>,
    pending: Option<gpui::Task<()>>,
    review: Option<Review>,
}

struct Review {
    path: PathBuf,
    preview: GlossaryPreview,
    selected: BTreeSet<usize>,
}

enum Action {
    Open,
    Remove(Spelling),
    Preview(PathBuf),
    Approve(PathBuf, SpellingSelection),
    Undo(String),
}

impl DictationView {
    fn load_spellings(&mut self, action: Action, cx: &mut Context<Self>) {
        let panel = self.spellings.get_or_insert_default();
        if panel.pending.is_some()
            || matches!(&action, Action::Remove(pair) if !panel.pairs.iter().any(|saved| &saved.pair == pair))
        {
            return;
        }
        let store = DictationStore::new(&self.state.read(cx).paths().data_dir);
        let work = cx.background_spawn(async move {
            let mut review = None;
            match action {
                Action::Open => {}
                Action::Remove(pair) => {
                    store
                        .set_spelling(&pair, false)
                        .map_err(|_| Key::DictationSpellingFailed)?;
                }
                Action::Preview(path) => {
                    let preview = store
                        .preview_glossary(&path)
                        .map_err(|_| Key::GlossaryInvalidFile)?;
                    review = Some(Review {
                        path,
                        preview,
                        selected: BTreeSet::new(),
                    });
                }
                Action::Approve(path, choice) => {
                    store
                        .import_glossary(&path, &choice)
                        .map_err(|e| match e.code() {
                            "spelling_limit" => Key::DictationSpellingLimit,
                            "preview_changed" => Key::GlossaryChanged,
                            _ => Key::DictationSpellingFailed,
                        })?;
                }
                Action::Undo(batch) => {
                    store
                        .undo_glossary(&batch)
                        .map_err(|_| Key::DictationSpellingFailed)?;
                }
            }
            store
                .saved_spellings()
                .map(|pairs| (pairs, review))
                .map_err(|_| Key::DictationSpellingFailed)
        });
        panel.review = None;
        panel.pending = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = &mut this.spellings else {
                    return;
                };
                panel.pending = None;
                match result {
                    Ok((pairs, review)) => {
                        panel.pairs = pairs;
                        panel.review = review;
                        panel.message = None;
                    }
                    Err(key) => {
                        panel.pairs.clear();
                        panel.message = Some(key);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn choose_glossary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.spellings.as_mut().filter(|p| p.pending.is_none()) else {
            return;
        };
        self.focus.focus(window, cx);
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(i18n::t(Key::GlossaryPreview, cx).into()),
        });
        panel.pending = Some(cx.spawn(async move |this, cx| {
            let picked = paths.await;
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = &mut this.spellings else {
                    return;
                };
                panel.pending = None;
                match picked {
                    Ok(Ok(Some(paths))) if paths.len() == 1 => {
                        this.load_spellings(Action::Preview(paths[0].clone()), cx);
                    }
                    Ok(Ok(_)) => {}
                    _ => panel.message = Some(Key::GlossaryInvalidFile),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn spellings_panel(&self, cx: &Context<Self>) -> gpui::Div {
        let toggle = kit::text_action(
            "dictation-spellings",
            i18n::t(
                if self.spellings.is_some() {
                    Key::DictationSpellingHide
                } else {
                    Key::DictationSpellingShow
                },
                cx,
            ),
            cx,
            |this, _, cx| {
                if this.spellings.take().is_none() {
                    this.load_spellings(Action::Open, cx);
                }
                cx.notify();
            },
        );
        let body = kit::stack().items_start().gap(kit::SPACE_2).child(toggle);
        let Some(panel) = &self.spellings else {
            return body;
        };
        let mut body = body.child(
            text_line(
                "dictation-spellings-help",
                Role::Label,
                i18n::t(Key::DictationSpellingHelp, cx),
            )
            .text_role(TextRole::Caption),
        );
        if let Some(review) = &panel.review {
            return body.child(review.render(cx));
        }
        if panel.pending.is_none() {
            body = body
                .child(
                    text_line("glossary-help", Role::Label, i18n::t(Key::GlossaryHelp, cx))
                        .text_role(TextRole::Caption),
                )
                .child(kit::text_action(
                    "glossary-choose",
                    i18n::t(Key::GlossaryPreview, cx),
                    cx,
                    Self::choose_glossary,
                ));
        }
        if panel.pending.is_some() || panel.message.is_some() || panel.pairs.is_empty() {
            let (kind, key) = if panel.pending.is_some() {
                (StatusKind::Pending, Key::CommonLoading)
            } else if let Some(key) = panel.message {
                (StatusKind::Failed, key)
            } else {
                (StatusKind::Info, Key::DictationSpellingEmpty)
            };
            return body.child(kit::status_line(
                "dictation-spellings-status",
                kind,
                i18n::t(key, cx),
                cx,
            ));
        }
        // Imports append adjacent rules. Individual removals preserve order.
        for (index, group) in panel.pairs.chunk_by(|a, b| a.batch == b.batch).enumerate() {
            if let Some(batch) = group[0].batch.clone() {
                let label = i18n::fmt(
                    Key::GlossaryUndo,
                    &[
                        ("heard", &group[0].pair.heard),
                        ("count", &integer_in(i18n::locale(cx), group.len())),
                    ],
                    cx,
                );
                body = body.child(kit::text_action(
                    ("glossary-undo", index),
                    label,
                    cx,
                    move |this, window, cx| {
                        this.focus.focus(window, cx);
                        this.load_spellings(Action::Undo(batch.clone()), cx);
                    },
                ));
            }
        }
        body.children(panel.pairs.iter().enumerate().map(|(index, saved)| {
            let pair = &saved.pair;
            let label = i18n::fmt(
                Key::DictationSpellingRemove,
                &[("heard", &pair.heard), ("written", &pair.written)],
                cx,
            );
            let pair = pair.clone();
            kit::text_action(
                ("dictation-spelling-remove", index),
                label,
                cx,
                move |this, window, cx| {
                    this.focus.focus(window, cx);
                    this.load_spellings(Action::Remove(pair.clone()), cx);
                },
            )
        }))
    }
}

impl Review {
    fn render(&self, cx: &Context<DictationView>) -> gpui::Div {
        let locale = i18n::locale(cx);
        let intro = i18n::fmt(
            Key::GlossaryReview,
            &[("count", &integer_in(locale, self.preview.available))],
            cx,
        );
        let mut body = kit::stack()
            .items_start()
            .gap(kit::SPACE_2)
            .w_full()
            .child(text_line("glossary-intro", Role::Label, intro));
        for row in &self.preview.rows {
            let line = row.line;
            let number = integer_in(locale, line);
            let Some(pair) = &row.pair else {
                body = body.child(text_line(
                    ("glossary-invalid", line),
                    Role::Label,
                    i18n::fmt(Key::GlossaryInvalid, &[("line", &number)], cx),
                ));
                continue;
            };
            let key = match row.status {
                GlossaryStatus::Conflict => Key::GlossaryConflict,
                GlossaryStatus::Duplicate => Key::GlossaryDuplicate,
                GlossaryStatus::New if self.selected.contains(&line) => Key::GlossaryDeselect,
                GlossaryStatus::New => Key::GlossarySelect,
                GlossaryStatus::Invalid => continue,
            };
            let label = i18n::fmt(
                key,
                &[
                    ("line", &number),
                    ("heard", &pair.heard),
                    ("written", &pair.written),
                ],
                cx,
            );
            if row.status != GlossaryStatus::New {
                body = body.child(text_line(("glossary-skip", line), Role::Label, label));
                continue;
            }
            body = body.child(kit::text_action(
                ("glossary-line", line),
                label,
                cx,
                move |this, _, cx| {
                    if let Some(review) = this.spellings.as_mut().and_then(|p| p.review.as_mut()) {
                        if !review.selected.remove(&line) {
                            review.selected.insert(line);
                        }
                        cx.notify();
                    }
                },
            ));
        }
        let disabled = if self.selected.is_empty() {
            Some(i18n::t(Key::GlossaryChoose, cx).into())
        } else if self.selected.len() > self.preview.available {
            Some(i18n::t(Key::GlossaryTooMany, cx).into())
        } else {
            None
        };
        let approve = i18n::fmt(
            Key::GlossaryApprove,
            &[("count", &integer_in(locale, self.selected.len()))],
            cx,
        );
        let revision = self.preview.revision.clone();
        let selected = self.selected.clone();
        body.child(
            div()
                .flex()
                .flex_wrap()
                .gap(kit::SPACE_2)
                .child(kit::design_button(
                    "glossary-approve",
                    approve,
                    ActionStyle {
                        variant: ActionVariant::Primary,
                        disabled_reason: disabled,
                        ..ActionStyle::default()
                    },
                    cx,
                    move |this, window, cx| {
                        if let Some(review) =
                            this.spellings.as_mut().and_then(|p| p.review.as_mut())
                            && review.preview.revision == revision
                            && review.selected == selected
                        {
                            let choice = SpellingSelection {
                                revision: revision.clone(),
                                selected: selected.clone(),
                            };
                            let path = review.path.clone();
                            this.focus.focus(window, cx);
                            this.load_spellings(Action::Approve(path, choice), cx);
                        }
                    },
                ))
                .child(kit::text_action(
                    "glossary-cancel",
                    i18n::t(Key::CommonCancel, cx),
                    cx,
                    |this, window, cx| {
                        if let Some(panel) = &mut this.spellings {
                            panel.review = None;
                            this.focus.focus(window, cx);
                            cx.notify();
                        }
                    },
                )),
        )
    }
}
