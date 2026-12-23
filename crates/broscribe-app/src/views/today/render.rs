//! The responsive Today desk and shared rendering helpers.

mod library;
mod next;
mod now;

use broscribe_core::MeetingId;
use gpui::base::ElementExt as _;
use gpui::component::ActiveTheme as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Role, SharedString, Styled as _, Window, div,
};

use super::{Calendar, TodayView};
use crate::ui::kit;
use crate::ui::text_line;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    Stacked,
    Compact,
    Wide,
    ThreeCards,
}

impl Layout {
    fn at_width(width: f32) -> Self {
        if width >= 60. {
            Self::ThreeCards
        } else if width >= 52. {
            Self::Wide
        } else if width >= 40. {
            Self::Compact
        } else {
            Self::Stacked
        }
    }

    fn compact(self) -> bool {
        matches!(self, Self::Stacked | Self::Compact)
    }

    fn recent_columns(self) -> u16 {
        match self {
            Self::Stacked => 1,
            Self::Compact | Self::Wide => 2,
            Self::ThreeCards => 3,
        }
    }
}

impl Render for TodayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = self.state.read(cx).now().to_utc();
        self.dismiss_expired_policy(now, window, cx);
        self.sync_next(now, window, cx);
        let empty = self
            .rows
            .as_ref()
            .is_some_and(|rows| rows.recent.is_empty())
            && self.library_read.is_none()
            && self.index_problem.is_none();
        let compact_columns = self.layout == Layout::Compact
            && matches!(&self.calendar, Calendar::Current(calendar) if calendar.sources.is_empty() && calendar.events.is_empty());
        let wide = !self.layout.compact() || compact_columns;
        let padding = if self.layout.compact() {
            kit::SPACE_4
        } else {
            kit::DESK_PADDING
        };
        let gutter = if self.layout.compact() {
            kit::SPACE_3
        } else {
            kit::SPACE_6
        };
        let actions = self.actions(cx);
        let needs = self.needs(cx);
        let recent = self.recent(empty, cx);
        let next = self.next(now, window, cx);
        let layout = if wide && empty && needs.is_none() && actions.is_none() {
            div()
                .grid()
                .grid_cols(9)
                .gap(gutter)
                .items_start()
                .child(next.col_start(6).col_end(10).row_start(1))
                .child(recent.col_start(1).col_end(6).row_start(1))
        } else if compact_columns && actions.is_some() {
            let has_needs = needs.is_some();
            div()
                .grid()
                .grid_cols(9)
                .gap(gutter)
                .items_start()
                .child(next.col_start(1).col_end(5).row_start(1))
                .children(needs.map(|section| section.col_start(1).col_end(5).row_start(2)))
                .children(actions.map(|actions| {
                    actions
                        .col_start(5)
                        .col_end(10)
                        .row_start(1)
                        .row_end(if has_needs { 3 } else { 2 })
                }))
                .child(
                    recent
                        .col_span_full()
                        .row_start(if has_needs { 3 } else { 2 }),
                )
        } else if wide {
            let has_actions = actions.is_some();
            div()
                .grid()
                .grid_cols(9)
                .gap(gutter)
                .items_start()
                .child(next.col_start(1).col_end(5).row_start(1))
                .children(needs.map(|section| {
                    section
                        .col_start(5)
                        .col_end(10)
                        .row_start(1)
                        .row_end(if has_actions { 3 } else { 2 })
                }))
                .children(actions.map(|section| section.col_start(1).col_end(5).row_start(2)))
                .child(
                    recent
                        .col_span_full()
                        .row_start(if has_actions { 3 } else { 2 }),
                )
        } else {
            column(gutter)
                .child(next)
                .children(needs)
                .children(actions)
                .child(recent)
        };
        let view = cx.weak_entity();
        kit::scroll_y("today-page")
            .track_scroll(&self.scroll)
            .debug_selector(|| "today-page".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .on_prepaint(move |bounds, window, cx| {
                let layout = Layout::at_width(bounds.size.width / window.rem_size());
                if view
                    .upgrade()
                    .is_some_and(|view| view.read(cx).layout != layout)
                {
                    let view = view.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |view, cx| {
                            view.layout = layout;
                            cx.notify();
                        });
                    });
                }
            })
            .child(
                column(gutter)
                    .p(padding)
                    .child(self.now(empty, cx))
                    .child(layout),
            )
    }
}

impl TodayView {
    fn open_meeting(&self, id: MeetingId, cx: &mut Context<Self>) {
        self.state
            .update(cx, |state, cx| state.open_meeting(id, cx));
    }
}

fn row(id: impl Into<gpui::ElementId>, divided: bool, cx: &App) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_wrap()
        .items_center()
        .gap(kit::SPACE_3)
        .min_w_0()
        .px(kit::SPACE_4)
        .py(kit::SPACE_3)
        .when(divided, |row| {
            row.border_t_1().border_color(cx.theme().border)
        })
}

fn column(gap: gpui::Rems) -> Div {
    div().flex().flex_col().min_w_0().gap(gap)
}

fn label(id: impl Into<gpui::ElementId>, text: impl Into<SharedString>) -> gpui::Stateful<Div> {
    text_line(id, Role::Label, text)
        .text_role(TextRole::Label)
        .font_weight(FontWeight::SEMIBOLD)
        .whitespace_normal()
}

fn body(id: impl Into<gpui::ElementId>, text: impl Into<SharedString>) -> gpui::Stateful<Div> {
    text_line(id, Role::Label, text)
        .text_role(TextRole::Body)
        .whitespace_normal()
}

fn caption(
    id: impl Into<gpui::ElementId>,
    text: impl Into<SharedString>,
    cx: &App,
) -> gpui::Stateful<Div> {
    text_line(id, Role::Label, text)
        .text_role(TextRole::Caption)
        .text_color(cx.theme().muted_foreground)
        .whitespace_normal()
}

fn section(
    id: &'static str,
    title: &'static str,
    meta: Option<String>,
    action: Option<AnyElement>,
    cx: &App,
) -> Div {
    column(kit::SPACE_3)
        .debug_selector(move || format!("{id}-section"))
        .child(kit::card_header_with_caption(
            id,
            title,
            meta.map(Into::into),
            action,
            cx,
        ))
}
