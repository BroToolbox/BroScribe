//! Rows, status markers and headers shared by the redesigned surfaces.

use crate::i18n;
use crate::ui::format::integer_in;
use crate::ui::kit::Button;
use gpui::component::{ActiveTheme as _, button::ButtonVariants as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, ElementId, FocusHandle, FontWeight,
    HighlightStyle, Hsla, InteractiveElement as _, IntoElement, ParentElement, Role, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled, StyledText, Window, div, px, rems, svg,
};

use super::layout::*;
use super::{AvatarIdentity, AvatarSize, StatusKind, brand, selected_row};
use crate::ui::Spoken as _;
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};

/// A named design-system badge. Use this when the surrounding control
/// does not already include the badge words in its accessible name.
pub fn state_badge(
    id: impl Into<ElementId>,
    tone: super::BadgeTone,
    label: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let label = label.into();
    super::badge(tone, label.clone(), cx)
        .id(id)
        .spoken(Role::Label, label)
}

/// The four kinds of design-system meeting flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagKind {
    Attention,
    Failed,
    Pending,
    Done,
}

impl FlagKind {
    fn status(self) -> StatusKind {
        match self {
            Self::Attention => StatusKind::Attention,
            Self::Failed => StatusKind::Failed,
            Self::Pending => StatusKind::Pending,
            Self::Done => StatusKind::Done,
        }
    }
}

/// The design-system flag: a status glyph and its words. Flags describe
/// stored row state, so they are static text instead of live announcements.
/// A named design-system flag.
pub fn flag(
    id: impl Into<ElementId>,
    kind: FlagKind,
    words: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    selected_flag(id, kind, words, false, cx)
}

/// A named design-system flag that preserves AA contrast when placed on a
/// selected row (`selected == true`).
pub fn selected_flag(
    id: impl Into<ElementId>,
    kind: FlagKind,
    words: impl Into<SharedString>,
    selected: bool,
    cx: &App,
) -> Stateful<Div> {
    let words = words.into();
    flag_content(kind, words.clone(), selected, cx)
        .id(id)
        .spoken(Role::Label, words)
}

fn flag_content(kind: FlagKind, words: SharedString, selected: bool, cx: &App) -> Div {
    let status = kind.status();
    let colours = brand(cx);
    let (ink, pill) = if selected {
        match kind {
            FlagKind::Attention => (
                colours.warning,
                Some((colours.warning_soft, colours.warning_border)),
            ),
            FlagKind::Failed => (
                colours.danger,
                Some((colours.danger_soft, colours.danger_border)),
            ),
            FlagKind::Pending | FlagKind::Done => (colours.selected_foreground, None),
        }
    } else {
        let ink = match kind {
            FlagKind::Attention => colours.warning,
            FlagKind::Failed => colours.danger,
            FlagKind::Pending | FlagKind::Done => cx.theme().muted_foreground,
        };
        (ink, None)
    };
    div()
        .flex()
        .items_center()
        .gap(SPACE_1)
        .min_w_0()
        .max_w_full()
        .when_some(pill, |el, (bg, border)| {
            el.px(SPACE_2)
                .py(px(1.))
                .rounded_full()
                .border_1()
                .border_color(border)
                .bg(bg)
        })
        .text_role(TextRole::Caption)
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
        .child(small_glyph(status, ink))
        .child(div().min_w_0().whitespace_normal().child(words))
}

fn small_glyph(kind: StatusKind, ink: Hsla) -> impl IntoElement {
    svg()
        .path(kind.glyph_path())
        .size(SPACE_3)
        .flex_none()
        .text_color(ink)
}

/// The content of a selectable design-system meeting row.
pub struct MeetingRow<'a> {
    pub title: &'a str,
    pub facts: &'a [&'a str],
    pub flag: Option<(FlagKind, &'a str)>,
    pub people: &'a [AvatarIdentity<'a>],
    pub selected: bool,
    pub list_focused: bool,
}

/// The design-system meeting row: title and facts, with the flag above a
/// small participant stack. Use inside a named list box. Its focus handle
/// can also be used for the containing list's arrow navigation. Ring it
/// with [`super::focus_ring`] on the same handle: its focus is the kit ring,
/// never a fill (the fill is the selected row's).
pub fn meeting_row<V: 'static>(
    id: impl Into<ElementId>,
    row: MeetingRow<'_>,
    focus: &FocusHandle,
    cx: &Context<V>,
    activate: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Stateful<Div> {
    let title = SharedString::from(row.title.to_owned());
    let facts = row
        .facts
        .iter()
        .copied()
        .filter(|fact| !fact.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let mut description = facts.clone();
    for detail in row
        .flag
        .map(|(_, words)| SharedString::from(words.to_owned()))
        .into_iter()
        .chain(row.people.iter().map(|person| person.accessible_name(cx)))
    {
        if !description.is_empty() {
            description.push_str(" · ");
        }
        description.push_str(&detail);
    }
    selected_row(
        div()
            .id(id)
            .role(Role::ListBoxOption)
            .aria_label(title.clone())
            .aria_description(description)
            // Whether the row is a Tab stop is the handle's to say.
            .track_focus(focus)
            .w_full()
            .min_w_0()
            .rounded(RADIUS_CONTROL)
            .on_click(cx.listener(move |view, _, window, cx| {
                activate(view, window, cx);
                cx.stop_propagation();
            })),
        row.selected,
        row.list_focused,
        cx,
    )
    .child(meeting_row_content(&row, MeetingRowLayout::Flexible, cx))
}

/// Layout for the shared meeting-row body. Virtual lists reserve room for
/// bounded text. Compact rows put the status and avatars below the facts.
#[derive(Clone, Copy)]
pub enum MeetingRowLayout {
    Flexible,
    Virtual,
    VirtualCompact,
}

/// The title, facts, flag and avatars without an interaction wrapper. This
/// lets a virtual list keep its own keyboard focus and row menu.
pub fn meeting_row_content(row: &MeetingRow<'_>, layout: MeetingRowLayout, cx: &App) -> Div {
    let facts = row
        .facts
        .iter()
        .copied()
        .filter(|fact| !fact.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let metadata = if row.selected {
        brand(cx).selected_foreground
    } else {
        cx.theme().muted_foreground
    };
    let compact = matches!(layout, MeetingRowLayout::VirtualCompact);
    let bounded = !matches!(layout, MeetingRowLayout::Flexible);
    div()
        .flex()
        .min_w_0()
        .w_full()
        .gap(SPACE_3)
        .px(SPACE_4)
        .py(SPACE_3)
        .when(compact, |body| body.flex_col().items_start().gap(SPACE_1))
        .when(!compact, |body| body.items_center().justify_between())
        .when(!bounded, |body| body.flex_wrap())
        .child(
            div()
                .flex()
                .flex_col()
                .when(!compact, |column| {
                    column.flex_basis(rems(16.)).flex_grow(1.).flex_shrink(1.)
                })
                .when(compact, |column| column.w_full())
                .min_w_0()
                .gap(SPACE_HALF)
                .child(
                    div()
                        .debug_selector(|| "meeting-row-title".into())
                        .min_w_0()
                        .whitespace_normal()
                        .text_role(TextRole::Label)
                        .when(bounded, |title| title.line_clamp(2))
                        .when(row.selected, |title| {
                            title.font_weight(FontWeight::SEMIBOLD)
                        })
                        .child(row.title.to_owned()),
                )
                .when(!facts.is_empty(), |column| {
                    column.child(
                        div()
                            .debug_selector(|| "meeting-row-facts".into())
                            .min_w_0()
                            .whitespace_normal()
                            .text_role(TextRole::Caption)
                            .text_color(metadata)
                            .when(bounded, |line| tabular(line).line_clamp(2))
                            .child(facts),
                    )
                }),
        )
        .when(row.flag.is_some() || !row.people.is_empty(), |body| {
            body.child(
                div()
                    .debug_selector(|| "meeting-row-side".into())
                    .flex()
                    .when(!compact, |side| side.flex_col().items_end())
                    .when(compact, |side| side.flex_wrap().items_center())
                    .max_w_full()
                    .gap(SPACE_1)
                    .when_some(row.flag, |side, (kind, words)| {
                        side.child(flag_content(
                            kind,
                            words.to_owned().into(),
                            row.selected,
                            cx,
                        ))
                    })
                    .when(!row.people.is_empty(), |side| {
                        side.child(super::people::stack_marks(
                            row.people,
                            4,
                            AvatarSize::Sm,
                            cx,
                        ))
                    }),
            )
        })
}

/// A recent meeting on the desk. The whole card is one accessible button.
pub struct MeetingCard<'a> {
    pub title: &'a str,
    pub facts: &'a str,
    pub spoken_facts: &'a str,
    pub preview: Option<&'a str>,
    pub flag: Option<(FlagKind, &'a str)>,
    pub people: &'a [AvatarIdentity<'a>],
}

struct MeetingPreviewTooltip(SharedString);

impl gpui::Render for MeetingPreviewTooltip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Check every render as a layer can open while the hover is pending
        // or the tip is already visible.
        div().when(
            !gpui::base::GlobalState::is_in_deferred_context(cx),
            |root| {
                let viewport = window.viewport_size();
                root.child(
                    super::popover_surface(cx)
                        .id("meeting-preview-tooltip")
                        .debug_selector(|| "meeting-preview-tooltip".into())
                        .role(Role::Tooltip)
                        .max_w(viewport.width / 2.)
                        .max_h(viewport.height)
                        .overflow_hidden()
                        .p(SPACE_2)
                        .text_role(TextRole::Caption)
                        .whitespace_normal()
                        .child(self.0.clone()),
                )
            },
        )
    }
}

pub fn meeting_card<V: 'static>(
    id: impl Into<ElementId>,
    card: MeetingCard<'_>,
    cx: &Context<V>,
    activate: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    let id = id.into();
    let mut name = vec![
        i18n::fmt(i18n::Key::TodayRecentOpen, &[("title", card.title)], cx),
        card.spoken_facts.to_owned(),
    ];
    name.extend(
        card.people
            .iter()
            .map(|person| person.accessible_name(cx).to_string()),
    );
    name.extend(card.flag.map(|(_, words)| words.to_owned()));
    let button = super::on_button_press(
        Button::new(id.clone())
            .ghost()
            .accessibility_label(name.join(". "))
            .when_some(card.preview, |button, preview| {
                let preview = SharedString::from(preview.to_owned());
                gpui::StatefulInteractiveElement::tooltip(
                    button.aria_description(preview.clone()),
                    move |_, cx| cx.new(|_| MeetingPreviewTooltip(preview.clone())).into(),
                )
            }),
        cx,
        activate,
    );
    let title_id = id.clone();
    let body = div()
        .flex()
        .flex_col()
        .w_full()
        .h_full()
        .min_w_0()
        .gap(SPACE_1)
        .child(
            div()
                .debug_selector(move || format!("{title_id}-title"))
                .text_role(TextRole::Label)
                .font_weight(FontWeight::SEMIBOLD)
                .whitespace_normal()
                .child(card.title.to_owned()),
        )
        .child(
            div()
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .whitespace_normal()
                .child(card.facts.to_owned()),
        )
        .when_some(card.preview, |body, preview| {
            body.child(
                div()
                    .debug_selector(move || format!("{id}-preview"))
                    .text_role(TextRole::Body)
                    .whitespace_normal()
                    .line_clamp(2)
                    .text_ellipsis()
                    .child(preview.to_owned()),
            )
        })
        .when(card.flag.is_some() || !card.people.is_empty(), |body| {
            body.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(SPACE_2)
                    .mt_auto()
                    .pt(SPACE_1)
                    .when(!card.people.is_empty(), |foot| {
                        foot.child(super::people::stack_marks(
                            card.people,
                            4,
                            AvatarSize::Sm,
                            cx,
                        ))
                    })
                    .when_some(card.flag, |foot, (kind, words)| {
                        foot.child(flag_content(kind, words.to_owned().into(), false, cx))
                    }),
            )
        });
    super::as_card(button, cx)
        .w_full()
        .h_full()
        .min_w_0()
        .min_h(rems(9.5))
        .px(SPACE_4)
        .py(SPACE_3)
        .items_start()
        .focus_visible(crate::ui::kit::focus_halo(cx.theme().ring))
        .child(body)
}

fn notice_content(
    id: ElementId,
    kind: StatusKind,
    lead: SharedString,
    text: SharedString,
    cx: &App,
) -> Stateful<Div> {
    let words: SharedString = if lead.is_empty() {
        text
    } else if text.is_empty() {
        lead.clone()
    } else {
        format!("{lead} {text}").into()
    };
    let ink = if kind == StatusKind::Info {
        brand(cx).info
    } else {
        kind.colours(cx).0
    };
    let copy = StyledText::new(words.clone()).with_highlights((!lead.is_empty()).then_some((
        0..lead.len(),
        HighlightStyle {
            font_weight: Some(FontWeight::SEMIBOLD),
            ..HighlightStyle::default()
        },
    )));
    div()
        .id(id)
        .spoken(kind.role(), words)
        .flex()
        .flex_basis(rems(20.))
        .flex_grow(1.)
        .flex_shrink(1.)
        .items_start()
        .gap(SPACE_3)
        .min_w_0()
        .text_color(cx.theme().foreground)
        .text_role(TextRole::Body)
        .child(
            div()
                .mt(SPACE_HALF)
                .child(super::glyph(kind.glyph_path(), ink)),
        )
        .child(div().flex_1().min_w_0().whitespace_normal().child(copy))
}

/// The under-header design-system notice line. Its optional trailing
/// action wraps below the words when the available width gets small.
pub fn notice_line(
    id: impl Into<ElementId>,
    kind: StatusKind,
    lead: impl Into<SharedString>,
    text: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> Div {
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(SPACE_3)
        .gap_y(SPACE_1)
        .px(SPACE_3)
        .py(SPACE_2)
        .child(notice_content(
            id.into(),
            kind,
            lead.into(),
            text.into(),
            cx,
        ))
        .children(action)
}

/// The design-system app-wide banner below the toolbar, with a named
/// live line and a wrapping group of actions.
pub fn app_banner(
    id: impl Into<ElementId>,
    kind: StatusKind,
    lead: impl Into<SharedString>,
    text: impl Into<SharedString>,
    actions: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let line = notice_content(id.into(), kind, lead.into(), text.into(), cx);
    let mut actions = actions.into_iter().peekable();
    super::banner_frame(kind, line, true, cx).when(actions.peek().is_some(), |banner| {
        banner.child(
            div()
                .flex()
                .flex_wrap()
                .gap(SPACE_2)
                .max_w_full()
                .children(actions),
        )
    })
}

fn header_line(title: SharedString, count: Option<usize>, cx: &App) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .min_w_0()
        .gap_x(SPACE_2)
        .gap_y(SPACE_1)
        .child(
            div()
                .min_w_0()
                .text_role(TextRole::Subheading)
                .whitespace_normal()
                .child(title),
        )
        .when_some(count, |line, count| {
            line.child(
                div()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .child(integer_in(i18n::locale(cx), count)),
            )
        })
}

fn header_row(heading: impl IntoElement, actions: impl IntoIterator<Item = AnyElement>) -> Div {
    let mut actions = actions.into_iter().peekable();
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .min_h(CONTROL_SM)
        .gap(SPACE_2)
        .child(heading)
        .when(actions.peek().is_some(), |header| {
            header.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(SPACE_2)
                    .max_w_full()
                    .children(actions.map(super::focus_target)),
            )
        })
}

fn heading_name(title: &SharedString, count: Option<usize>, cx: &App) -> SharedString {
    count.map_or_else(
        || title.clone(),
        |count| format!("{title} ({})", integer_in(i18n::locale(cx), count)).into(),
    )
}

/// The design-system card header with a heading, optional count and
/// trailing actions separate from the heading's accessible name.
pub fn card_header(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    count: Option<usize>,
    actions: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let title = title.into();
    header_row(
        header_line(title.clone(), count, cx)
            .id(id)
            .spoken(Role::Heading, heading_name(&title, count, cx))
            .aria_level(2),
        actions,
    )
}

/// A card heading with secondary text and a trailing action.
pub fn card_header_with_caption(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    caption: Option<SharedString>,
    actions: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let id = id.into();
    let title = title.into();
    header_row(
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .min_w_0()
            .max_w_full()
            .gap(SPACE_2)
            .child(
                header_line(title.clone(), None, cx)
                    .id(id.clone())
                    .spoken(Role::Heading, title)
                    .aria_level(2),
            )
            .when_some(caption, |line, caption| {
                line.child(
                    crate::ui::text_line((id, "caption"), Role::Label, caption)
                        .min_w_0()
                        .max_w_full()
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground)
                        .whitespace_normal(),
                )
            }),
        actions,
    )
}

/// An expandable design-system section header. The caller owns expansion
/// and can construct the section's contents only while expanded.
pub fn section_disclosure<V: 'static>(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    count: Option<usize>,
    expanded: bool,
    cx: &Context<V>,
    toggle: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    let title = title.into();
    let button =
        super::disclosure_button(id, heading_name(&title, count, cx), expanded, cx, toggle);
    Styled::rounded(button, RADIUS_CONTROL)
        .h_auto()
        .min_h(CONTROL_SM)
        .max_w_full()
        .px(SPACE_1)
        .py(SPACE_HALF)
        .child(header_line(title, count, cx))
}

/// The design-system collapsible section. Its disclosure control is
/// separate from any trailing action, and collapsed contents leave the tree.
pub fn collapsible_section(
    disclosure: Button,
    actions: impl IntoIterator<Item = AnyElement>,
    expanded_content: Option<AnyElement>,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(SPACE_3)
        .child(header_row(super::focus_target(disclosure), actions))
        .children(expanded_content)
}
