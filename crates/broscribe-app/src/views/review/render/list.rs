use super::*;
use crate::ui::kit::SetSize as _;

// Keep short queues in the desk flow. Larger queues have a bounded,
// variable-height viewport so offscreen actions aren't built or painted.
pub(in crate::views::review) const VIRTUAL_QUEUE_MIN: usize = 8;

/// Which rows of a long review list hold Tab stops, so Tab reaches them
/// when they are scrolled out of view (`kit::VirtualList::tab_items`).
#[derive(Clone, Copy)]
pub(in crate::views::review) enum RowStops {
    /// Every row has its own controls.
    Every,
    /// Only the selected row's controls are stops (the list's selection
    /// moves with the arrow keys); `None` when no row of this list is
    /// selected.
    Selected(Option<usize>),
    /// No row holds a stop.
    None,
}

impl ReviewView {
    pub(in crate::views::review) fn virtual_waiting_list(
        &self,
        index: usize,
    ) -> Option<(&gpui::ListState, usize)> {
        let (count, list, local) = if self.tab == ReviewTab::Dismissed {
            (self.dismissed.len(), &self.dismissed_list, index)
        } else if index >= self.primary_len {
            (
                self.visible_waiting_len() - self.primary_len,
                &self.short_list,
                index - self.primary_len,
            )
        } else {
            (self.primary_len, &self.queue_list, index)
        };
        (count >= VIRTUAL_QUEUE_MIN && local < count).then_some((list, local))
    }

    pub(in crate::views::review) fn list_rows(
        &self,
        list: &gpui::ListState,
        (count, stops): (usize, RowStops),
        window: &Window,
        cx: &Context<Self>,
        render: impl Fn(&Self, usize, &Window, &Context<Self>) -> AnyElement + 'static,
    ) -> Vec<AnyElement> {
        if count < VIRTUAL_QUEUE_MIN {
            return (0..count)
                .map(|ix| kit::focus_target(render(self, ix, window, cx)).into_any_element())
                .collect();
        }
        if list.item_count() != count {
            list.reset(count);
        }
        let height = (window.viewport_size().height * 0.62).max(window.rem_size() * 6.);
        let rows = kit::virtual_list(
            "review-rows",
            list,
            cx.processor(move |this, ix, window, cx| {
                kit::focus_target(render(this, ix, window, cx)).into_any_element()
            }),
        );
        let rows = match stops {
            RowStops::Every => rows.tab_items(|_| true),
            RowStops::Selected(selected) => rows.tab_items(move |ix| Some(ix) == selected),
            RowStops::None => rows,
        }
        .w_full()
        .h(height)
        .into_any_element();
        vec![rows]
    }

    pub(in crate::views::review) fn secondary_list_keys(
        &self,
        list: &gpui::ListState,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let key = review_key(&event.keystroke)?;
        let count = list.item_count();
        if count < VIRTUAL_QUEUE_MIN {
            return None;
        }
        let index = list.logical_scroll_top().item_ix;
        let target = match key {
            ReviewKey::First => 0,
            ReviewKey::Last => count - 1,
            ReviewKey::PageUp => index.saturating_sub(5),
            ReviewKey::PageDown => (index + 5).min(count - 1),
            _ => return None,
        };
        list.scroll_to(gpui::ListOffset {
            item_ix: target,
            offset_in_item: gpui::Pixels::ZERO,
        });
        cx.stop_propagation();
        cx.notify();
        Some(target)
    }

    pub(super) fn queue_rows(
        &self,
        dismissed: bool,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let count = if dismissed {
            self.dismissed.len()
        } else {
            self.primary_len
        };
        let list = if dismissed {
            &self.dismissed_list
        } else {
            &self.queue_list
        };
        let selected = if dismissed {
            self.dismissed_selection
        } else {
            self.selected
        };
        let stops = RowStops::Selected((selected < count).then_some(selected));
        self.list_rows(
            list,
            (count, stops),
            window,
            cx,
            move |this, ix, window, cx| this.queue_row(dismissed, ix, focused, window, cx),
        )
    }

    fn queue_row(
        &self,
        dismissed: bool,
        ix: usize,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        if dismissed {
            self.render_dismissed(ix, &self.dismissed[ix], focused, window, cx)
                .into_any_element()
        } else {
            let row = &self.rows[ix];
            let heading = (row.entry.identity_conflict.is_some()
                && (ix == 0 || self.rows[ix - 1].entry.identity_conflict.is_none()))
            .then(|| {
                kit::card_header(
                    "review-speaker-conflicts-heading",
                    i18n::t(Key::ReviewConflicts, cx),
                    None,
                    [],
                    cx,
                )
                .px(kit::SPACE_3)
                .py(kit::SPACE_2)
            });
            let rendered = self.render_waiting(ix, row, focused, window, cx);
            if let Some(heading) = heading {
                div().child(heading).child(rendered).into_any_element()
            } else {
                rendered.into_any_element()
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::views::review) enum QueueSection {
    Waiting,
    Short,
    Dismissed,
}

impl ReviewView {
    pub(in crate::views::review) fn review_list(
        &self,
        content: impl IntoIterator<Item = AnyElement>,
        has_rows: bool,
        kind: QueueSection,
        show_focus: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (label, focus, bounds) = match kind {
            QueueSection::Short => (
                i18n::t(Key::ReviewShortVoices, cx),
                &self.short_focus,
                &self.short_row_bounds,
            ),
            QueueSection::Dismissed => (
                i18n::t(Key::ReviewDismissedList, cx),
                &self.dismissed_focus,
                &self.dismissed_row_bounds,
            ),
            QueueSection::Waiting => (
                i18n::t(Key::ReviewWaitingList, cx),
                &self.focus_handle,
                &self.row_bounds,
            ),
        };
        let dismissed = matches!(kind, QueueSection::Dismissed);
        // The rows this list box owns (each row's place counts within it).
        let rows = match kind {
            QueueSection::Waiting => self.primary_len,
            QueueSection::Short => self.visible_waiting_len() - self.primary_len,
            QueueSection::Dismissed => self.dismissed.len(),
        };
        let snapshot = self.displayed_snapshot();
        let undo = self.undo.as_ref().map(|undo| undo.generation);
        let focus = focus.clone();
        let list = div()
            .id(match kind {
                QueueSection::Waiting => "review-list",
                QueueSection::Short => "review-short-list",
                QueueSection::Dismissed => "review-dismissed-list",
            })
            .role(Role::ListBox)
            .aria_label(label)
            .set_size(rows)
            .aria_keyshortcuts(if dismissed {
                "Enter ArrowUp ArrowDown ArrowLeft ArrowRight Space Home End PageUp PageDown"
            } else {
                "Enter R N D ArrowUp ArrowDown ArrowLeft ArrowRight Space Home End PageUp PageDown"
            })
            .track_focus(&focus.clone().tab_index(0).tab_stop(true))
            .track_scroll(bounds)
            .key_context("ReviewQueue")
            .flex()
            .flex_col()
            .flex_none()
            .when(has_rows, |list| {
                list.on_action(cx.listener(move |this, _: &OpenRowMenu, window, cx| {
                    if this.require_displayed_snapshot(snapshot, cx) {
                        this.open_selected_menu(window, cx);
                    }
                    cx.stop_propagation();
                }))
            })
            .on_action(cx.listener(move |this, _: &Undo, window, cx| {
                if let Some(generation) = undo
                    && this.undo_has_focus(window, cx)
                {
                    this.undo_shown(generation, cx);
                    this.focus_selected_list(window, cx);
                    cx.stop_propagation();
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(move |this, _: &Decide, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Accept, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &Reject, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Reject, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &Name, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Name, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &Dismiss, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Dismiss, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &PlaySample, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Play, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &PreviousSample, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Previous, window, cx)
            }))
            .on_action(cx.listener(move |this, _: &NextSample, window, cx| {
                this.dispatch_key(snapshot, ReviewKey::Next, window, cx)
            }))
            .capture_key_down(cx.listener(move |this, ev, window, cx| {
                this.handle_key(snapshot, ev, window, cx);
            }))
            .gap(kit::SPACE_3)
            .children(content);
        // The list box is one Tab stop; arrow keys move its selection. Its
        // focus is a ring around it; the selected row has the fill.
        let list = if show_focus {
            kit::focus_ring(&focus, list).into_any_element()
        } else {
            list.into_any_element()
        };
        kit::focus_target(list).into_any_element()
    }
}
