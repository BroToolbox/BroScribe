use super::*;
use broscribe_core::dictation::{DictationStore, Spelling};
use gpui::AppContext as _;

#[derive(Default)]
pub(super) struct Panel {
    pairs: Vec<Spelling>,
    message: Option<Key>,
    pending: Option<gpui::Task<()>>,
}

impl DictationView {
    fn load_spellings(&mut self, remove: Option<Spelling>, cx: &mut Context<Self>) {
        let panel = self.spellings.get_or_insert_default();
        if panel.pending.is_some() || remove.as_ref().is_some_and(|p| !panel.pairs.contains(p)) {
            return;
        }
        let store = DictationStore::new(&self.state.read(cx).paths().data_dir);
        let work = cx.background_spawn(async move {
            if let Some(pair) = remove {
                store.set_spelling(&pair, false)?;
            }
            store.spellings()
        });
        panel.pending = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = &mut this.spellings else {
                    return;
                };
                panel.pending = None;
                match result {
                    Ok(pairs) => {
                        panel.pairs = pairs;
                        panel.message = None;
                    }
                    Err(_) => {
                        panel.pairs.clear();
                        panel.message = Some(Key::DictationSpellingFailed);
                    }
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
                    this.load_spellings(None, cx);
                }
                cx.notify();
            },
        );
        let body = kit::stack().items_start().gap(kit::SPACE_2).child(toggle);
        let Some(panel) = &self.spellings else {
            return body;
        };
        let body = body.child(
            text_line(
                "dictation-spellings-help",
                Role::Label,
                i18n::t(Key::DictationSpellingHelp, cx),
            )
            .text_role(TextRole::Caption),
        );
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
        body.children(panel.pairs.iter().enumerate().map(|(index, pair)| {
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
                    this.load_spellings(Some(pair.clone()), cx);
                },
            )
        }))
    }
}
