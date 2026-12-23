//! The BroScribe design system's components, built from GPUI elements and
//! the theme: badges, status lines, tag chips, confirmation boxes, the level
//! meter, the visor and the mascot. They only style; ids, roles and spoken
//! names stay with the callers (UI26: a state is always words and a role,
//! never colour alone). Pending lines update their elapsed time while visible.

use std::time::{Duration, Instant};

use broscribe_platform::DialogButtonOrder;
use broscribe_platform_native::NativePlatform;
use gpui::component::button::ButtonVariants as _;
use gpui::component::dialog::{Cancel, DialogEntrance};
use gpui::component::empty::Empty;
use gpui::component::progress::Progress;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, FocusHandle, FontWeight, HighlightStyle, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Rems, RenderOnce, Role,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, StyledText, Subscription,
    Task, Window, div, img, linear_color_stop, linear_gradient, px, rems, svg,
};

use super::Spoken as _;
use super::assets;
use super::brand::brand;
use super::type_scale::{TextRole, TextRoleExt as _};

mod actions;
mod controls;
mod date_field;
#[cfg(test)]
mod focus_harness;
#[cfg(test)]
mod focus_probe_tests;
mod focus_ring;
mod focus_scroll;
mod layers;
mod layout;
mod list_tab;
mod menu;
mod people;
#[cfg(test)]
mod redesign_tests;
mod surfaces;

pub use actions::*;
pub use controls::{Button, Checkbox, Input, Switch, Textarea};
pub(crate) use date_field::{DateField, DateFieldEvent, DateSelection};
#[cfg(test)]
pub(crate) use focus_harness::{
    assert_named_choices, assert_owned_region, assert_tab_region, assert_tab_region_after,
    assert_tab_region_at_both_sizes, assert_tab_regions, assert_tab_stops, assert_text_region,
    focused_node, resize, root_window, tab_to, use_text_size, wheel_to_edge,
};
pub(crate) use focus_ring::{control_focus_ring, focus_ring};
pub(crate) use focus_scroll::{
    LIST_OVERDRAW, RING_OUTSET, ScrollArea, focus_context, focus_list_item, focus_target,
    list_state, reveal_active_row_start, scroll_y, show_list_item, vertical_scrollbar,
    virtual_list, virtual_rows,
};
pub use layers::*;
pub use layout::*;
pub(crate) use list_tab::{a11y_host, layered, name_enclosing, named_layer as popover_layer};
#[cfg(test)]
pub(crate) use menu::assert_menu_scrollbar_is_painted;
pub use menu::{
    ContextMenuArea, Menu, MenuButton, MenuItem, MenuItems, OpensContextMenu, OpensMenu, RowPopup,
};
pub use people::*;
pub use surfaces::*;

pub const CONTROL_GAP: Rems = SPACE_2;
pub const GROUP_GAP: Rems = SPACE_3;

gpui::actions!(rows, [OpenRowMenu]);

pub fn stack() -> Div {
    div().flex().flex_col().items_start().gap(CONTROL_GAP)
}

/// A natural-width action bound to a view. Use Medium for view actions and
/// Small inside rows. Reserve primary for one action per region. Use a danger
/// outline to ask for confirmation and solid danger on the confirming action.
pub fn button<V: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    cx: &Context<V>,
    on_press: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    on_button_press(
        disable_action(Button::new(id).label(label), !enabled, cx),
        cx,
        on_press,
    )
}

fn on_button_press<V: 'static>(
    button: Button,
    cx: &Context<V>,
    on_press: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    button
        .self_start()
        .on_click(cx.listener(move |this, _, window, cx| {
            on_press(this, window, cx);
            cx.stop_propagation();
        }))
}

/// The one primary action of a region: violet, carrying the primary shadow
/// in light (none in dark). Disabled, it is muted: the muted fill and the
/// secondary ink at full opacity, without the shadow, never a faded violet.
/// Pass the same `disabled` the button is given.
#[expect(clippy::disallowed_methods, reason = "the one caller")]
pub fn primary(button: Button, disabled: bool, cx: &App) -> Button {
    let theme = cx.theme();
    let (muted, label) = (theme.muted, theme.muted_foreground);
    button.primary().map(|button| {
        if disabled {
            button.bg(muted).border_color(muted).text_color(label)
        } else {
            button.shadow(brand(cx).primary_shadow())
        }
    })
}

// The solid danger style is for the action inside a confirmation.
fn confirm_danger_style(button: Button) -> Button {
    button.danger()
}

/// The record dot a Start recording button carries before its label: the
/// muted label's colour when disabled, the label's own colour on a
/// primary button, and the recording red on a secondary one. Decorative:
/// the label says what the button does.
pub fn record_dot(on_primary: bool, disabled: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let colour = match (on_primary, disabled) {
        (_, true) => theme.muted_foreground,
        (true, false) => theme.primary_foreground,
        (false, false) => brand(cx).recording,
    };
    div()
        .debug_selector(|| "record-dot".into())
        .flex_none()
        .size(rems(0.5))
        .rounded_full()
        .bg(colour)
}

/// Keep an inert button in keyboard traversal so its accessibility
/// description is discoverable. The pinned component skips disabled buttons
/// unless GPUI's element-level tab stop is set explicitly.
pub fn disable_action(button: Button, disabled: bool, cx: &App) -> Button {
    button.disabled(disabled).when(disabled, |button| {
        gpui::InteractiveElement::tab_index(button, 0)
            .focus_visible(disabled_action_focus(cx.theme().ring))
    })
}

/// A borderless disabled button still needs a painted edge when reached by Tab.
fn disabled_action_focus(ring: Hsla) -> impl Fn(gpui::StyleRefinement) -> gpui::StyleRefinement {
    move |style| style.border_1().border_color(ring)
}

/// Preserve a disabled action's explanation on hover and in its accessible description.
pub fn disable_with_reason(
    button: Button,
    disabled: bool,
    reason: impl Into<SharedString>,
    cx: &App,
) -> Button {
    disable_action(button, disabled, cx).when(disabled, |button| button.tooltip(reason))
}

type ChooseRadio = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) struct ChoiceOption {
    id: ElementId,
    label: SharedString,
    checked: bool,
    allow_reselect: bool,
    accessibility_label: Option<SharedString>,
    disabled: bool,
    dimmed: bool,
    focus: Option<FocusHandle>,
    choose: ChooseRadio,
    trailing: Option<AnyElement>,
    details: Option<AnyElement>,
    footnote: Option<AnyElement>,
    card_icon: Option<gpui::assets::IconName>,
}

impl ChoiceOption {
    /// A whole-card radio with a leading icon and a wrapping description.
    pub(crate) fn card_icon(mut self, icon: gpui::assets::IconName) -> Self {
        self.card_icon = Some(icon);
        self
    }

    pub(crate) fn details(mut self, element: impl IntoElement) -> Self {
        self.details = Some(element.into_any_element());
        self
    }

    pub(crate) fn footnote(mut self, element: impl IntoElement) -> Self {
        self.footnote = Some(element.into_any_element());
        self
    }

    pub(crate) fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_any_element());
        self
    }

    pub(crate) fn accessibility_label(mut self, label: impl Into<SharedString>) -> Self {
        self.accessibility_label = Some(label.into());
        self
    }

    pub(crate) fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(crate) fn dimmed(mut self, dimmed: bool) -> Self {
        self.dimmed = dimmed;
        self
    }

    pub(crate) fn track_focus(mut self, focus: &FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }

    pub(crate) fn allow_reselect(mut self, allow: bool) -> Self {
        self.allow_reselect = allow;
        self
    }
}

pub(crate) fn choice(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    choose: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> ChoiceOption {
    ChoiceOption {
        id: id.into(),
        label: label.into(),
        checked,
        allow_reselect: false,
        accessibility_label: None,
        disabled: false,
        dimmed: false,
        focus: None,
        choose: std::rc::Rc::new(move |window, cx| choose(&true, window, cx)),
        trailing: None,
        details: None,
        footnote: None,
        card_icon: None,
    }
}

pub(crate) fn radio_option<V: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    checked: bool,
    enabled: bool,
    cx: &Context<V>,
    choose_option: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> ChoiceOption {
    choice(
        id,
        label,
        checked,
        cx.listener(move |this, _: &bool, window, cx| {
            choose_option(this, window, cx);
        }),
    )
    .disabled(!enabled)
}

/// The space between radios that stand side by side: clearly more than
/// between a radio's circle and its own label (`SPACE_2`), so each circle
/// reads as its own label's. With less, the circle before "Standard" read
/// as if it were Small's (round 15, council: Fable #3).
pub(crate) const OPTION_GAP: Rems = SPACE_6;

/// The layout of a [`ChoiceGroup`] whose options stand side by side,
/// wrapping onto further lines when the row is full.
pub(crate) fn choice_row() -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_start()
        .gap_x(OPTION_GAP)
        .gap_y(SPACE_2)
}

#[derive(IntoElement)]
pub(crate) struct ChoiceGroup {
    id: ElementId,
    group: Stateful<Div>,
    label: SharedString,
    options: Vec<ChoiceOption>,
    fit_options: bool,
    segmented: bool,
    always_radios: bool,
    divided_rows: bool,
}

impl ChoiceGroup {
    pub(crate) fn new(
        layout: Div,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
    ) -> Self {
        let id = id.into();
        let label = label.into();
        Self {
            group: layout
                .id(id.clone())
                .role(Role::RadioGroup)
                .aria_label(label.clone()),
            id,
            label,
            options: Vec::new(),
            fit_options: false,
            segmented: false,
            always_radios: false,
            divided_rows: false,
        }
    }

    /// Give every option room in one row, allowing its label to wrap.
    pub(crate) fn fit_options(mut self) -> Self {
        self.fit_options = true;
        self
    }

    /// Present short, mutually exclusive choices as adjacent toggle buttons.
    /// Use the same radio semantics and roving focus as the ordinary group.
    pub(crate) fn segmented(mut self) -> Self {
        self.segmented = true;
        self
    }

    /// Always render options as radios even when there are more than five,
    /// preserving rich details, trailing badges, accessibility labels, and dimming.
    pub(crate) fn always_radios(mut self) -> Self {
        self.always_radios = true;
        self
    }

    /// Render each option as a padded row separated by horizontal borders inside
    /// a settings card.
    pub(crate) fn divided_rows(mut self) -> Self {
        self.divided_rows = true;
        self
    }

    pub(crate) fn option(mut self, option: ChoiceOption) -> Self {
        self.options.push(option);
        self
    }
}

impl RenderOnce for ChoiceGroup {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        if !self.always_radios && self.options.len() > 5 {
            return self.long_list().into_any_element();
        }
        let selected = self.options.iter().position(|option| option.checked);
        let tab_stop = selected
            .filter(|&index| !self.options[index].disabled)
            .or_else(|| self.options.iter().position(|option| !option.disabled));
        let size = self.options.len();
        let mut enabled = Vec::with_capacity(size);
        // Construct each component in the group's namespace. The Radio and
        // the arrow handler use the same keyed focus handle for that option.
        let radios = window.with_element_namespace(self.id, |window| {
            self.options
                .into_iter()
                .enumerate()
                .map(|(index, mut option)| {
                    let focus = window
                        .use_keyed_state(option.id.clone(), cx, |_, cx| {
                            option.focus.take().unwrap_or_else(|| cx.focus_handle())
                        })
                        .read(cx)
                        .clone();
                    if !option.disabled {
                        enabled.push((index, focus.clone(), option.choose.clone()));
                    }
                    if self.segmented {
                        return segmented_choice(option, &focus, index, size, tab_stop, cx);
                    }
                    let dimmed = option.dimmed;
                    let footnote = option.footnote.take();
                    let radio = choice_radio(
                        option.id.clone(),
                        &mut option,
                        &focus,
                        (index, size),
                        tab_stop == Some(index),
                        self.fit_options,
                        cx,
                    );
                    let radio = focus_target(radio).into_any_element();
                    let row = if let Some(trailing) = option.trailing {
                        // No wider than the group: the label wraps before the
                        // trailing control runs past the surface's edge.
                        div()
                            .flex()
                            .items_center()
                            .gap(CONTROL_GAP)
                            .w_full()
                            .min_w_0()
                            .child(
                                div()
                                    .min_w_0()
                                    .when(self.fit_options, |el| el.flex_1())
                                    .when(!self.fit_options, |el| el.flex_shrink(1.))
                                    .child(radio),
                            )
                            .child(trailing)
                            .into_any_element()
                    } else {
                        radio
                    };
                    let row = if let Some(footnote) = footnote {
                        div()
                            .flex()
                            .flex_col()
                            .gap(SPACE_1)
                            .w_full()
                            .min_w_0()
                            .child(row)
                            .child(div().pl(rems(1.5)).min_w_0().child(footnote))
                            .into_any_element()
                    } else {
                        row
                    };
                    let row = if dimmed {
                        div()
                            .w_full()
                            .min_w_0()
                            .max_w_full()
                            .opacity(0.75)
                            .child(row)
                            .into_any_element()
                    } else {
                        row
                    };
                    if self.divided_rows {
                        div()
                            .w_full()
                            .min_w_0()
                            .px(SPACE_4)
                            .py(SPACE_3)
                            .when(index > 0, |el| {
                                el.border_t_1().border_color(cx.theme().border)
                            })
                            .child(row)
                            .into_any_element()
                    } else {
                        row
                    }
                })
                .collect::<Vec<_>>()
        });
        let group = self
            .group
            .set_size(size)
            .when(self.segmented, |group| {
                group
                    .gap(SPACE_HALF)
                    .p(SPACE_HALF)
                    .rounded(RADIUS_CONTROL)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(brand(cx).card)
            })
            .on_key_down(move |event, window, cx| {
                radio_keys(event, &enabled, tab_stop, window, cx);
            })
            .children(radios);
        #[cfg(test)]
        let group = gpui::base::TestSupportExt::test_support(group);
        group.into_any_element()
    }
}

/// One option of a [`ChoiceGroup`]: the headless radio with the design's
/// indicator and its label beside it. The label takes the room the
/// indicator leaves and wraps there. (The toolkit's radio set its label in
/// a column as wide as the whole radio, beside the indicator; GPUI measures
/// text unwrapped at its smallest, so the column could not shrink and a long
/// label ran past the radio by the indicator's width, cut at a narrow
/// surface's edge: "BroScribe learns th".) Its focus is the kit ring.
fn choice_radio(
    id: ElementId,
    option: &mut ChoiceOption,
    focus: &FocusHandle,
    (index, size): (usize, usize),
    tab_stop: bool,
    fit: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let checked = option.checked;
    let disabled = option.disabled;
    let (border, fill) = if checked {
        (theme.primary, theme.primary)
    } else {
        (theme.input, theme.background)
    };
    let (border, fill) = if disabled {
        (border.opacity(0.5), fill.opacity(0.5))
    } else {
        (border, fill)
    };
    let indicator = div()
        .flex_none()
        .size(rems(1.))
        // Centred on the label's first line, as it wraps.
        .mt(rems(0.125))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(fill)
        .flex()
        .items_center()
        .justify_center()
        .when(checked, |dot| {
            dot.child(
                gpui::component::Icon::new(gpui::component::IconName::Check)
                    .size(rems(0.75))
                    .text_color(theme.primary_foreground),
            )
        });
    let label = option.label.clone();
    let choose = option.choose.clone();
    let allow_reselect = option.allow_reselect && checked && !disabled;
    let reselect_click = choose.clone();
    #[expect(clippy::disallowed_methods, reason = "the kit's radios")]
    let radio = gpui::base::Radio::new(id)
        .accessibility_label(
            option
                .accessibility_label
                .clone()
                .unwrap_or_else(|| option.label.clone()),
        )
        .checked(checked)
        .disabled(disabled)
        .track_focus(focus)
        .tab_stop(tab_stop)
        // Counted from 1, unlike `InSet`: the toolkit takes one off for AccessKit.
        .set_position(index + 1, size)
        .on_change(move |_, _, window, cx| choose(window, cx))
        .when(allow_reselect, |radio| {
            radio.on_click(move |_, window, cx| reselect_click(window, cx))
        })
        .flex()
        .items_start()
        .gap_2()
        .min_w_0()
        // The toolkit radio's size: body text.
        .text_role(TextRole::Body)
        .rounded(RADIUS_SMALL)
        .when(fit, |radio| radio.flex_1())
        .when(!fit, |radio| radio.max_w_full())
        .when(option.card_icon.is_none(), |el| el.child(indicator))
        .when_some(option.card_icon, |el, icon| {
            el.flex_1()
                .min_w(rems(13.75))
                .p(SPACE_3)
                .rounded(RADIUS_INSET)
                .border_1()
                .border_color(theme.border)
                .when(checked, |el| {
                    el.border_2()
                        .border_color(brand(cx).primary)
                        .bg(brand(cx).surface_inset)
                })
                .child(crate::ui::icons::icon(icon).size(rems(1.125)))
        })
        .child(
            div()
                .flex_auto()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .debug_selector(move || format!("choice-label: {label}"))
                        .when(option.card_icon.is_some(), |el| {
                            el.font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(disabled, |label| label.text_color(theme.muted_foreground))
                        .child(option.label.clone()),
                )
                .children(option.details.take()),
        );
    focus_ring(focus, radio)
        .rounded(if option.card_icon.is_some() {
            RADIUS_INSET
        } else {
            RADIUS_SMALL
        })
        .into_any_element()
}

fn segmented_choice(
    option: ChoiceOption,
    focus: &FocusHandle,
    index: usize,
    size: usize,
    tab_stop: Option<usize>,
    cx: &App,
) -> AnyElement {
    let colours = brand(cx);
    let theme = cx.theme();
    let hover = theme.muted;
    let allow_reselect = option.allow_reselect && option.checked && !option.disabled;
    let choose = option.choose;
    let reselect_click = choose.clone();
    #[expect(clippy::disallowed_methods, reason = "the kit's radios")]
    let radio = gpui::base::Radio::new(option.id)
        .accessibility_label(
            option
                .accessibility_label
                .unwrap_or_else(|| option.label.clone()),
        )
        .checked(option.checked)
        .disabled(option.disabled)
        .track_focus(focus)
        .tab_stop(tab_stop == Some(index))
        // Counted from 1, as in `choice_radio`.
        .set_position(index + 1, size)
        .on_change(move |_, _, window, cx| choose(window, cx))
        .when(allow_reselect, |radio| {
            radio.on_click(move |_, window, cx| reselect_click(window, cx))
        })
        .flex()
        .items_center()
        .min_h(CONTROL_SM)
        .px(SPACE_3)
        .rounded(RADIUS_SMALL)
        .text_role(TextRole::Label)
        .when(!option.checked, |radio| {
            radio.hover(move |style| style.bg(hover))
        })
        .when(option.checked, |radio| {
            radio
                .bg(colours.accent_soft)
                .text_color(colours.accent_ink)
                .font_weight(FontWeight::SEMIBOLD)
        })
        .child(option.label);
    // Focus is a ring; the fill is the chosen option's.
    focus_target(focus_ring(focus, radio).rounded(RADIUS_SMALL)).into_any_element()
}

impl ChoiceGroup {
    fn long_list(self) -> super::select::Picker {
        use super::select::{OptionItem, Picker};

        let selected = self
            .options
            .iter()
            .find(|option| option.checked)
            .map(|option| option.id.to_string())
            .unwrap_or_default();
        let items = self
            .options
            .iter()
            .map(|option| {
                let mut item = OptionItem::new(option.id.to_string(), option.label.clone());
                item.disabled = option.disabled;
                item
            })
            .collect();
        let disabled = self.options.iter().all(|option| option.disabled);
        Picker::with_handler(
            self.id,
            self.label,
            items,
            selected,
            std::rc::Rc::new(move |value, window, cx| {
                if let Some(option) = self
                    .options
                    .iter()
                    .find(|option| !option.disabled && option.id.to_string() == value)
                {
                    (option.choose)(window, cx);
                }
            }),
        )
        .disabled(disabled)
    }
}

fn radio_keys(
    event: &gpui::KeyDownEvent,
    options: &[(usize, FocusHandle, ChooseRadio)],
    tab_stop: Option<usize>,
    window: &mut Window,
    cx: &mut App,
) {
    if event.keystroke.modifiers.modified() || options.len() < 2 {
        return;
    }
    let step = match event.keystroke.key.as_str() {
        "left" | "up" => options.len() - 1,
        "right" | "down" => 1,
        _ => return,
    };
    let Some(current) = options
        .iter()
        .position(|(_, focus, _)| focus.is_focused(window))
    else {
        return;
    };
    let (next, focus, choose) = &options[(current + step) % options.len()];
    focus.focus(window, cx);
    if Some(*next) != tab_stop {
        choose(window, cx);
    }
    cx.stop_propagation();
}

/// Run `reveal` when `focus` arrives by keyboard (Tab, Shift+Tab, a
/// shortcut that moves focus): a list box that acts on its selection shows
/// it then, so Enter never acts out of view (round 14, R14B-1). A press on
/// a row focuses the list too, but it chooses the row it lands on;
/// revealing the old selection then scrolled the list under the pointer
/// between press and release, and the click opened nothing (round 15,
/// council: Fable #1).
pub(crate) fn on_keyboard_focus<V: 'static>(
    focus: &FocusHandle,
    window: &mut Window,
    cx: &mut Context<V>,
    mut reveal: impl FnMut(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Subscription {
    cx.on_focus(focus, window, move |this, window, cx| {
        if window.last_input_was_keyboard() {
            reveal(this, window, cx);
        }
    })
}

/// An item's place in its list, group or tab list for assistive technology.
/// `index` counts from 0: GPUI hands it to AccessKit as is, and AccessKit's
/// position is an index, which its Linux and Windows adapters turn into the
/// 1-based number a screen reader speaks (passing 1-based positions made the
/// first row "2", the last one past the end). Those adapters read the set's
/// size from the container, not the item: give the container
/// [`SetSize::set_size`] too.
pub(crate) trait InSet: gpui::StatefulInteractiveElement + Sized {
    #[expect(clippy::disallowed_methods, reason = "the one caller")]
    fn in_set(self, index: usize, count: usize) -> Self {
        self.aria_position_in_set(index).aria_size_of_set(count)
    }
}

impl<E: gpui::StatefulInteractiveElement + Sized> InSet for E {}

/// The number of items in the list, group or tab list this container owns
/// (see [`InSet`]).
pub(crate) trait SetSize: gpui::StatefulInteractiveElement + Sized {
    #[expect(clippy::disallowed_methods, reason = "the one caller")]
    fn set_size(self, count: usize) -> Self {
        self.aria_size_of_set(count)
    }
}

impl<E: gpui::StatefulInteractiveElement + Sized> SetSize for E {}

/// Keyboard focus on a custom focusable element tints its own border; the
/// ring around it is [`focus_ring`]'s (or [`control_focus_ring`]'s). Never a
/// shadow or a background: GPUI paints a box shadow under the whole
/// element, so on one with no opaque fill the focus colour filled it and
/// read as a selection. GPUI components apply their own theme-backed ring.
pub fn focus_halo(ring: Hsla) -> impl Fn(gpui::StyleRefinement) -> gpui::StyleRefinement {
    move |style| style.border_color(ring)
}

/// Marks that [`bind_text_keys`] ran (the Tab-through harness checks it).
pub(crate) struct TextKeysBound;
impl gpui::Global for TextKeysBound {}

/// Multi-line fields take no indentation key: Tab and Shift+Tab leave the
/// field through the root's focus traversal (and any modal focus trap), as
/// in a single-line field (WCAG 2.1.2). Every multi-line input in the app is
/// a prompt or a word list, where a tab character means nothing. Call after
/// `gpui::init`, which binds the toolkit's indentation keys: an unbinding
/// only removes bindings registered before it. Also binds Tab in kit
/// virtual lists, which move it through items that are not drawn.
pub(crate) fn bind_text_keys(cx: &mut App) {
    cx.set_global(TextKeysBound);
    use gpui::Action as _;
    use gpui::component::input::{Indent, IndentInline, Outdent, OutdentInline};

    let (indent, outdent) = if cx.platform_info().is_mac() {
        ("cmd-]", "cmd-[")
    } else {
        ("ctrl-]", "ctrl-[")
    };
    list_tab::bind_keys(cx);
    menu::bind_keys(cx);
    cx.bind_keys(
        [
            ("tab", IndentInline.name()),
            ("shift-tab", OutdentInline.name()),
            (indent, Indent.name()),
            (outdent, Outdent.name()),
        ]
        .map(|(key, action)| {
            gpui::KeyBinding::new(key, gpui::Unbind(action.into()), Some("Input"))
        }),
    );
}

pub fn title_tooltip(
    title: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
    let title = title.into();
    move |window, cx| gpui::component::tooltip::Tooltip::new(title.clone()).build(window, cx)
}

/// A named GPUI tab list with the shared selection and focus styles.
pub fn tabs(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    labels: impl IntoIterator<Item = SharedString>,
    selected: usize,
    on_select: impl Fn(&usize, &mut Window, &mut App) + 'static,
    cx: &App,
) -> gpui::base::Tabs {
    tabs_with_names(
        id,
        name,
        labels.into_iter().map(|label| (label.clone(), label)),
        selected,
        on_select,
        cx,
    )
}

pub fn tabs_with_names(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    labels: impl IntoIterator<Item = (SharedString, SharedString)>,
    selected: usize,
    on_select: impl Fn(&usize, &mut Window, &mut App) + 'static,
    cx: &App,
) -> gpui::base::Tabs {
    tabs_with_content(id, name, labels, selected, on_select, cx)
}

pub(crate) fn tabs_with_content<E: IntoElement>(
    id: impl Into<ElementId>,
    name: impl Into<SharedString>,
    content: impl IntoIterator<Item = (E, SharedString)>,
    selected: usize,
    on_select: impl Fn(&usize, &mut Window, &mut App) + 'static,
    cx: &App,
) -> gpui::base::Tabs {
    let on_select = std::rc::Rc::new(on_select);
    let theme = cx.theme();
    let colours = brand(cx);
    let selected_fill = colours.accent_soft;
    let selected_ink = colours.accent_ink;
    let resting_ink = theme.muted_foreground;
    gpui::base::Tabs::new(id)
        .aria_label(name)
        .flex()
        .flex_wrap()
        .gap_1()
        .children(
            content
                .into_iter()
                .enumerate()
                .map(|(index, (content, name))| {
                    let on_select = on_select.clone();
                    let tab = gpui::base::Tab::new(("tab", index))
                        .accessibility_label(name)
                        .selected(index == selected)
                        .px_3()
                        .py_1()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .text_color(resting_ink)
                        .styles(|styles| {
                            styles.selected(|style| {
                                style
                                    .bg(selected_fill)
                                    .text_color(selected_ink)
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                        })
                        .focus_visible(focus_halo(cx.theme().ring))
                        .child(content)
                        .on_click(move |_, window, cx| on_select(&index, window, cx));
                    // Focus is a ring; the fill is the selected tab's.
                    control_focus_ring(tab).rounded(theme.radius)
                }),
        )
}

/// A card on the desk: every block of content (color.css "Desk and
/// cards"). The card ground, a 1px border, the 16px card radius and the card
/// shadow (soft in light, a 1px line in dark). No padding: callers pad or
/// put strips edge to edge. A card grows with its content; never give one a
/// fixed height for text.
pub fn desk_card(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    as_card(div().id(id).flex().flex_col(), cx)
}

/// Gives an existing element the card's ground, edge, radius and shadow, so
/// a pane keeps its ID, role and focus while it becomes a card.
pub fn as_card<E: gpui::Styled>(element: E, cx: &App) -> E {
    let colours = brand(cx);
    element
        .bg(colours.card)
        .border_1()
        .border_color(cx.theme().border)
        .rounded(RADIUS_CARD)
        .shadow(colours.card_shadow())
}

/// Gives an existing element the inset look: a box inside a card.
pub fn as_inset<E: gpui::Styled>(element: E, cx: &App) -> E {
    element.bg(brand(cx).surface_inset).rounded(RADIUS_INSET)
}

/// What an AI provider wrote, apart from the transcript: an inset box with
/// a 1px edge and a 3px violet rule on its leading edge. The caller keeps
/// the caution line that says, in words, that an AI wrote it
/// ([`super::brand::Brand::ai_foreground`]).
pub fn as_ai_result<E: gpui::Styled + gpui::ParentElement>(element: E, cx: &App) -> E {
    let theme = cx.theme();
    let rule = brand(cx).ai_border;
    let radius = RADIUS_INSET;
    as_inset(element, cx)
        .relative()
        .border_1()
        .border_color(theme.border)
        .py_3()
        .pr_3()
        .pl_4()
        .child(
            div()
                .debug_selector(|| "ai-rule".into())
                .absolute()
                .left(px(-1.))
                .top(px(-1.))
                .bottom(px(-1.))
                .w(px(3.))
                .rounded_l(radius)
                .bg(rule),
        )
}

/// A box inside a card: the desk colour, the smaller radius, no shadow.
pub fn inset(cx: &App) -> Div {
    as_inset(div(), cx)
}

/// A padded box inside a card, for a passage, a sample or a comparison.
pub fn inset_box(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    as_inset(div().id(id).flex().flex_col().gap_2().p_4(), cx)
}

/// How far cards sit from the window edge.
pub const DESK_PADDING: Rems = SPACE_6;

/// A padded card for a standalone form, group or result.
pub fn card(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    desk_card(id, cx).gap_2().p_4()
}

/// A sidebar item: the selected one uses `sidebar_selected`, selected text
/// and semibold weight (plus a 3px bar in light mode); the others are quiet
/// and take the muted hover. A focused item (the keyboard cursor) carries the
/// focus ring. The caller marks the icon with [`sidebar_icon_colour`].
pub fn sidebar_item(row: Stateful<Div>, selected: bool, focused: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let colours = brand(cx);
    let hover = theme.secondary_hover;
    let active = theme.secondary_active;
    let ring = theme.ring;
    let bar = theme.primary;
    let dark = theme.mode.is_dark();
    let radius = RADIUS_CONTROL;
    row.relative()
        .rounded(radius)
        .aria_selected(selected)
        .text_color(theme.foreground)
        .when(!selected, |row| {
            row.hover(move |style| style.bg(hover))
                .active(move |style| style.bg(active))
        })
        .when(selected, |row| {
            row.bg(colours.sidebar_selected)
                .text_color(colours.selected_foreground)
                .font_weight(FontWeight::SEMIBOLD)
                .when(!dark, |row| {
                    row.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_1()
                            .bottom_1()
                            .w(px(3.))
                            .rounded_full()
                            .bg(bar),
                    )
                })
        })
        .when(focused, |row| {
            row.child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius)
                    .border_2()
                    .border_color(ring),
            )
        })
}

/// A sidebar icon's colour: violet for the current item (`primary` in light,
/// `accent_ink` in dark), secondary ink for the rest.
pub fn sidebar_icon_colour(selected: bool, cx: &App) -> Hsla {
    if selected {
        if cx.theme().mode.is_dark() {
            brand(cx).accent_ink
        } else {
            cx.theme().primary
        }
    } else {
        cx.theme().muted_foreground
    }
}

/// Selection belongs to the row even when a descendant has focus. A
/// selected row is marked by more than its tint: a 3px violet bar on its
/// leading edge, and a 2px inset border while the list has focus.
pub fn selected_row(
    row: Stateful<Div>,
    selected: bool,
    list_focused: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let active = theme.list_active;
    let foreground = theme.foreground;
    let border = theme.list_active_border;
    // Violet, or the accent colour on macOS (HIG: selection follows it).
    let bar = brand(cx).selection_mark;
    row.relative()
        .aria_selected(selected)
        .when(!selected, |row| {
            let hover = theme.list_hover;
            row.hover(move |style| style.bg(hover))
        })
        .active(move |style| style.bg(active))
        .when(selected, |row| {
            row.bg(active)
                .text_color(foreground)
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(theme.radius)
                        .when(list_focused, |line| line.border_2().border_color(border)),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_1()
                        .bottom_1()
                        .w(px(3.))
                        .rounded_full()
                        .bg(bar),
                )
        })
}

/// A full-width row with a stable minimum height and three reusable slots.
pub fn list_row(
    id: impl Into<ElementId>,
    selected: bool,
    list_focused: bool,
    cx: &App,
) -> Stateful<Div> {
    selected_row(
        div()
            .id(id)
            .w_full()
            .min_h(rems(2.))
            .flex()
            .gap(GROUP_GAP)
            .rounded(cx.theme().radius)
            .px_2(),
        selected,
        list_focused,
        cx,
    )
}

pub fn row_leading(width: Rems, content: impl IntoElement) -> Div {
    div().w(width).flex_none().overflow_hidden().child(content)
}

pub fn row_body(
    title: impl Into<SharedString>,
    detail: Option<impl Into<SharedString>>,
    selected: bool,
    cx: &App,
) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .child(
            div()
                .truncate()
                .text_role(TextRole::Label)
                .when(selected, |line| line.font_weight(FontWeight::SEMIBOLD))
                .child(title.into()),
        )
        .when_some(detail, |body, detail| {
            body.min_h(rems(3.5))
                .flex()
                .flex_col()
                .justify_center()
                .child(
                    div()
                        .truncate()
                        .text_role(TextRole::Caption)
                        .text_color(row_metadata_colour(selected, cx))
                        .child(detail.into()),
                )
        })
}

pub fn row_trailing(content: impl IntoElement) -> Div {
    div()
        .flex_none()
        .flex()
        .justify_end()
        .text_right()
        .child(content)
}

pub fn row_metadata_colour(selected: bool, cx: &App) -> Hsla {
    if selected {
        cx.theme().foreground
    } else {
        cx.theme().muted_foreground
    }
}

pub fn section(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    first: bool,
    content: Div,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(CONTROL_GAP)
        .when(!first, |section| section.mt_6())
        .child(super::heading(id, title))
        .child(content.flex().flex_col().gap(GROUP_GAP))
}

/// The label is supplied to the control constructor for its accessible name.
pub fn field<C: IntoElement>(
    label_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    help: Option<(ElementId, SharedString)>,
    control: impl FnOnce(SharedString) -> C,
    cx: &App,
) -> Div {
    let label = label.into();
    let visible = super::text_line(label_id, Role::Label, label.clone()).text_role(TextRole::Label);
    field_layout(visible, help, control(label), cx)
}

/// A setting group that is useful in heading navigation. Its control still
/// receives the same label as its accessible name.
pub(crate) fn field_heading<C: IntoElement>(
    label_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    help: Option<(ElementId, SharedString)>,
    control: impl FnOnce(SharedString) -> C,
    cx: &App,
) -> Div {
    let label = label.into();
    field_layout(
        super::subheading(label_id, label.clone()),
        help,
        control(label),
        cx,
    )
}

fn field_layout(
    label: Stateful<Div>,
    help: Option<(ElementId, SharedString)>,
    control: impl IntoElement,
    cx: &App,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(label)
        .child(focus_target(control))
        .when_some(help, |field, (id, text)| {
            field.child(
                super::text_line(id, Role::Label, text)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
            )
        })
}

/// A setting with a trailing control. Narrow layouts wrap at the label's
/// minimum width. Large text can put every control below its caption.
pub fn field_row<C: IntoElement>(
    label_id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    help: Option<(ElementId, SharedString)>,
    vertical: bool,
    control: impl FnOnce(SharedString) -> C,
    cx: &App,
) -> Div {
    let label = label.into();
    let leading = div()
        .flex()
        .flex_col()
        .gap_1()
        .when_else(
            vertical,
            |leading| leading.w_full().min_w_0().flex_none(),
            |leading| leading.flex_1().min_w(rems(15.)),
        )
        .child(super::text_line(label_id, Role::Label, label.clone()).text_role(TextRole::Label))
        .when_some(help, |field, (id, text)| {
            let help = super::text_line(id, Role::Label, text)
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground);
            #[cfg(test)]
            let help = gpui::base::TestSupportExt::test_support(help);
            field.child(help)
        });
    div()
        .flex()
        .gap(CONTROL_GAP)
        .w_full()
        .when(vertical, |row| row.flex_col().items_start())
        .when(!vertical, |row| row.flex_wrap().items_center())
        .child(leading)
        .child(
            div()
                .flex_none()
                .max_w_full()
                .child(focus_target(control(label))),
        )
}

pub const EMPTY_MASCOT_SIZE: f32 = 128.;
pub const ABOUT_TILE_SIZE: f32 = 64.;

/// The first action is the region's primary. A second action is an outline.
pub fn empty_state(
    title_id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    body: Stateful<Div>,
    show_mascot: bool,
    primary: Option<Button>,
    secondary: Option<Button>,
    cx: &App,
) -> Empty {
    Empty::new()
        .gap(CONTROL_GAP)
        .p_4()
        .border_0()
        .when(show_mascot, |el| {
            el.child(bro_face(Face::Ready, px(ABOUT_TILE_SIZE), true, cx))
        })
        .child(super::heading(title_id, title))
        .child(
            body.max_w(rems(28.))
                .text_role(TextRole::Body)
                .text_color(cx.theme().muted_foreground),
        )
        .when(primary.is_some() || secondary.is_some(), |el| {
            el.child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap(CONTROL_GAP)
                    .children(primary.map(|button| self::primary(button, false, cx)))
                    .children(secondary.map(Button::outline)),
            )
        })
}

pub fn disclosure<V: 'static>(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    open: bool,
    cx: &Context<V>,
    toggle: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    let title = title.into();
    disclosure_button(id, title.clone(), open, cx, toggle).label(title)
}

pub(crate) fn disclosure_button<V: 'static>(
    id: impl Into<ElementId>,
    name: SharedString,
    open: bool,
    cx: &Context<V>,
    toggle: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    use super::icons;
    on_button_press(Button::new(id), cx, toggle)
        .ghost()
        .accessibility_label(name)
        .icon(icons::icon(if open {
            icons::DISCLOSURE_OPEN
        } else {
            icons::DISCLOSURE_CLOSED
        }))
        .aria_expanded(open)
}

/// Who a disc stands for. Only the disc carries a person's colour; names
/// stay in the foreground ink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Disc {
    /// A known person: a solid disc in their stored hue (1 to 7).
    Person(u8),
    /// You: a slate disc, so it never reads as a button.
    Me,
    /// A suggested person, not confirmed: a transparent dashed ring.
    Suggested,
    /// A voice nobody named: a dashed ring, with its letter where it has one.
    Voice(Option<SharedString>),
}

impl Disc {
    /// The disc for `person`, or for an unnamed voice when there is none.
    pub(crate) fn for_person(person: Option<&broscribe_core::schema::Person>) -> Self {
        match person {
            Some(person) if person.is_self => Self::Me,
            Some(person) => Self::Person(person.hue()),
            None => Self::Voice(None),
        }
    }
}

/// The disc's ground, initials colour and whether its edge is dashed.
fn disc_style(disc: &Disc, cx: &App) -> (Option<Hsla>, Hsla, bool) {
    let colours = brand(cx);
    match disc {
        Disc::Person(hue) => (Some(colours.person_hue(*hue)), colours.on_person, false),
        Disc::Me => (Some(colours.me), colours.on_person, false),
        Disc::Suggested | Disc::Voice(_) => (None, cx.theme().foreground, true),
    }
}

/// The 1 rem disc before a speaker's name in a transcript. The surrounding
/// line names the speaker.
pub(crate) fn speaker_disc(disc: Disc, cx: &App) -> Div {
    people::avatar_visual(
        div().size(rems(1.)),
        &disc,
        RADIUS_CONTROL,
        SPACE_HALF / 2.,
        cx,
    )
}

/// How a badge reads beside a transcript line or a speaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    /// A neutral fact: *Voice 2*, *corrected*, a participant.
    Neutral,
    /// Settled by the user: *Named by you · Ana Example*. Done teal with a
    /// check, not the primary violet, so it never looks like a button.
    Strong,
    /// Offered, not settled: *Suggested · Ana Example*. Dashed, like every
    /// unconfirmed mark.
    Suggested,
    /// A failure pill on Activity rows and the sidebar failure count badge
    /// (glyph-free soft danger fill, danger border and AA danger text).
    Failed,
    /// A decision needs attention, or a line is undecided: *Unresolved*.
    /// The warning-soft fill with the attention triangle.
    Attention,
    /// Provisional: *Preview*.
    Outline,
    /// A preview from the live transcription.
    Preview,
    /// Overlapping speech or another unresolved identity.
    Unresolved,
    /// A voice with a stable number or letter.
    Voice,
    /// A confirmed identity.
    Named,
    /// A subdued fact.
    Quiet,
    /// A probable match awaiting confirmation.
    Likely,
}

/// A small pill of words (decorative: the caller's row already carries the
/// words as its name, so a badge adds no node of its own).
pub fn badge(tone: BadgeTone, text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    let colours = brand(cx);
    let (bg, fg, border) = match tone {
        BadgeTone::Neutral => (theme.muted, theme.foreground, theme.muted),
        BadgeTone::Preview => (theme.muted, theme.foreground, theme.input),
        BadgeTone::Strong | BadgeTone::Named => (
            colours.success_soft,
            colours.success,
            colours.success_border,
        ),
        BadgeTone::Suggested => (gpui::transparent_black(), theme.foreground, theme.input),
        BadgeTone::Failed => (colours.danger_soft, theme.danger, colours.danger_border),
        BadgeTone::Attention | BadgeTone::Unresolved => {
            (colours.warning_soft, theme.warning, theme.warning)
        }
        BadgeTone::Outline => (theme.background, theme.muted_foreground, theme.input),
        BadgeTone::Voice => (gpui::transparent_black(), theme.foreground, theme.input),
        BadgeTone::Quiet => (
            gpui::transparent_black(),
            theme.muted_foreground,
            theme.border,
        ),
        BadgeTone::Likely => (colours.selected, colours.selected_foreground, theme.input),
    };
    let dashed = matches!(
        tone,
        BadgeTone::Outline
            | BadgeTone::Suggested
            | BadgeTone::Preview
            | BadgeTone::Unresolved
            | BadgeTone::Voice
            | BadgeTone::Likely
    );
    div()
        .flex_none()
        .max_w_full()
        .min_h(CONTROL_XS)
        .py_0p5()
        .px_2()
        .flex()
        .items_center()
        .rounded_full()
        .border_1()
        .border_color(if dashed {
            gpui::transparent_black()
        } else {
            border
        })
        .when(dashed, |badge| {
            badge.relative().child(
                div()
                    .absolute()
                    .inset_0()
                    .size_full()
                    .debug_selector(|| "badge-dashed-edge".into())
                    .child(layout::dashed_pill(border, SPACE_HALF / 2.)),
            )
        })
        .bg(bg)
        .text_color(fg)
        .text_role(TextRole::Micro)
        .gap_1()
        .when(tone == BadgeTone::Strong, |badge| {
            badge.child(
                div()
                    .debug_selector(|| "badge-glyph-strong".into())
                    .flex()
                    .items_center()
                    .child(super::icons::icon(super::icons::DONE).size(rems(0.75))),
            )
        })
        .when(tone == BadgeTone::Attention, |badge| {
            badge.child(
                div()
                    .debug_selector(|| "badge-glyph-attention".into())
                    .flex()
                    .items_center()
                    .child(
                        svg()
                            .path(StatusKind::Attention.glyph_path())
                            .flex_none()
                            .size(rems(0.75))
                            .text_color(fg),
                    ),
            )
        })
        .child(div().min_w_0().whitespace_normal().child(text.into()))
}

/// A sidebar count of decisions waiting (the Review count): amber with dark
/// text, semibold. Decorative like [`badge`]: the item's name says the count.
pub fn count_badge(count: usize, cx: &App) -> Div {
    let colours = brand(cx);
    badge(BadgeTone::Neutral, count.to_string(), cx)
        .border_color(colours.badge)
        .bg(colours.badge)
        .text_color(colours.badge_foreground)
        .font_weight(FontWeight::SEMIBOLD)
}

/// What a status line says about the control beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    /// A neutral note about the current view.
    Info,
    /// Waiting for an answer (dashed ring).
    Pending,
    /// Done (check).
    Done,
    /// Needs a decision, nothing lost (a triangle with `!`, warning colour).
    Attention,
    /// Failed (a circle with ×, danger colour); announced as an alert.
    Failed,
    /// Paused (two bars).
    Paused,
}

impl StatusKind {
    /// The role the line is announced with.
    pub fn role(self) -> Role {
        match self {
            Self::Failed => Role::Alert,
            _ => Role::Status,
        }
    }

    pub(crate) fn glyph_path(self) -> &'static str {
        match self {
            Self::Info => "icons/info.svg",
            Self::Pending => assets::STATUS_PENDING,
            Self::Done => assets::STATUS_DONE,
            Self::Attention => assets::STATUS_ATTENTION,
            Self::Failed => assets::STATUS_FAILED,
            Self::Paused => assets::STATUS_PAUSED,
        }
    }

    fn colours(self, cx: &App) -> (Hsla, Hsla) {
        let theme = cx.theme();
        match self {
            Self::Info | Self::Pending | Self::Paused => {
                (theme.muted_foreground, theme.muted_foreground)
            }
            Self::Done => (theme.success, theme.foreground),
            Self::Attention => (theme.warning, theme.warning),
            Self::Failed => (theme.danger, theme.danger),
        }
    }
}

/// A one-rem single-ink glyph from the brand files, painted in `colour`.
pub fn glyph(path: &'static str, colour: Hsla) -> impl IntoElement {
    svg()
        .path(path)
        .flex_none()
        .size(rems(1.))
        .text_color(colour)
}

/// A one-line answer beside a control: its glyph and words, named by the
/// words with `kind`'s role (`Status`, or `Alert` for a failure).
pub fn status_line(
    id: impl Into<ElementId>,
    kind: StatusKind,
    text: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    status_line_role(id, kind, kind.role(), text, cx)
}

// Native labels ellipsize. Keep the whole action visible when a
// translation needs a second line at larger reading sizes.
pub(crate) fn wrapping_action(
    button: Button,
    label: impl Into<SharedString>,
    minimum: Rems,
) -> Button {
    let label = label.into();
    button
        .accessibility_label(label.clone())
        .min_w_0()
        .max_w_full()
        .h_auto()
        .min_h(minimum)
        .py(SPACE_1)
        .child(div().min_w_0().whitespace_normal().child(label))
}

pub(crate) fn start_recovery_button(
    id: impl Into<ElementId>,
    refusal: &crate::daemon::StartRefusal,
    state: &gpui::Entity<crate::state::AppState>,
    cx: &App,
) -> Option<Button> {
    use crate::i18n::{self, Key};
    use crate::state::{AppEvent, SettingsPage};
    use broscribe_ipc::recording_words::StartRecovery;
    let (key, event) = match refusal.recovery? {
        StartRecovery::Storage => (
            Key::RecordRecoveryStorage,
            Some(AppEvent::OpenSettings(Some(SettingsPage::Storage))),
        ),
        StartRecovery::Setup => (Key::RecordRecoverySetup, Some(AppEvent::ShowSetup)),
        StartRecovery::Updates => (
            Key::RecordRecoveryUpdates,
            Some(AppEvent::OpenSettings(Some(SettingsPage::Updates))),
        ),
        StartRecovery::Recording => (
            Key::RecordRecoveryRecording,
            Some(AppEvent::OpenSettings(Some(SettingsPage::Recording))),
        ),
        StartRecovery::MicrophonePrivacy => (
            Key::RecordRecoveryMicPrivacy,
            Some(AppEvent::OpenMicrophonePrivacy),
        ),
        StartRecovery::CopyDetails => (Key::CommonCopyDetails, None),
    };
    let state = state.clone();
    let code = refusal.code.clone();
    Some(
        wrapping_action(
            Button::new(id).outline().small(),
            i18n::t(key, cx),
            CONTROL_SM,
        )
        .on_click(move |_, _, cx| {
            if let Some(event) = &event {
                state.update(cx, |_, cx| cx.emit(event.clone()));
            } else {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(i18n::fmt(
                    Key::RecordRecoveryCopyMessage,
                    &[("code", &code)],
                    cx,
                )));
            }
        }),
    )
}

pub(crate) fn capture_access_warnings<'a>(
    access: broscribe_ipc::CaptureAccess,
    recording: Option<broscribe_ipc::RecordingStatus>,
    state: &'a gpui::Entity<crate::state::AppState>,
    cx: &'a App,
) -> impl Iterator<Item = Stateful<Div>> + 'a {
    use crate::i18n::{self, Key};
    use crate::state::AppEvent;
    use broscribe_ipc::{RecordingStatus, Track};
    [Track::Mic, Track::System]
        .into_iter()
        .filter(move |track| access.denied(*track))
        .map(move |track| {
            let (sentence_key, a11y_key, event) = match track {
                Track::Mic => (
                    match recording {
                        Some(RecordingStatus::Recording) => Key::RecordAccessMicRecording,
                        Some(RecordingStatus::Paused) => Key::RecordAccessMicPaused,
                        None => Key::RecordAccessMicIdle,
                    },
                    Key::RecordAccessOpenSettingsMic,
                    AppEvent::OpenMicrophonePrivacy,
                ),
                Track::System => (
                    match recording {
                        Some(RecordingStatus::Recording) => Key::RecordAccessSystemRecording,
                        Some(RecordingStatus::Paused) => Key::RecordAccessSystemPaused,
                        None => Key::RecordAccessSystemIdle,
                    },
                    Key::RecordAccessOpenSettingsSystem,
                    AppEvent::OpenSystemAudioPrivacy,
                ),
            };
            let text = i18n::t(sentence_key, cx);
            let state = state.clone();
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .min_w_0()
                .w_full()
                .gap_2()
                .child(
                    status_line_role(
                        ("capture-access", track.index()),
                        StatusKind::Attention,
                        if recording.is_some() {
                            Role::Alert
                        } else {
                            Role::Status
                        },
                        text,
                        cx,
                    )
                    .debug_selector(|| "capture-access-message".into()),
                )
                .child(
                    wrapping_action(
                        Button::new(("open-capture-privacy", track.index()))
                            .outline()
                            .small(),
                        i18n::t(Key::RecordAccessOpenSettings, cx),
                        CONTROL_SM,
                    )
                    .accessibility_label(i18n::t(a11y_key, cx))
                    .on_click(move |_, _, cx| state.update(cx, |_, cx| cx.emit(event.clone()))),
                )
                .id(("capture-access-row", track.index()))
        })
}

/// An interrupting warning can use Alert while keeping the warning glyph
/// and colour. Its countdown belongs in a separate non-live timer.
pub fn status_line_role(
    id: impl Into<ElementId>,
    kind: StatusKind,
    role: Role,
    text: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    status_words(id, kind, role, text, false, None, cx)
}

/// A static status, or a wait with its own clock or progress indicator.
pub fn status_without_wait_clock(
    id: impl Into<ElementId>,
    kind: StatusKind,
    text: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    status_words(id, kind, kind.role(), text, true, None, cx)
}

fn status_words(
    id: impl Into<ElementId>,
    kind: StatusKind,
    role: Role,
    text: impl Into<SharedString>,
    external_clock: bool,
    mark: Option<Hsla>,
    cx: &App,
) -> Stateful<Div> {
    let text = text.into();
    let (kind_mark, words) = kind.colours(cx);
    let mark = mark.unwrap_or(kind_mark);
    div()
        .id(id)
        .spoken(role, text.clone())
        .flex()
        .flex_wrap()
        .items_start()
        .min_w_0()
        .max_w_full()
        .gap_1()
        .text_role(TextRole::Caption)
        .text_color(words)
        .child(glyph(kind.glyph_path(), mark))
        .map(|el| {
            if kind == StatusKind::Failed {
                el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(gpui::base::SelectableText::new("status-copy", text)),
                )
            } else {
                el.child(div().flex_1().min_w_0().whitespace_normal().child(text))
            }
        })
        .when(kind == StatusKind::Pending && !external_clock, |el| {
            el.child(PendingElapsed)
        })
}

const SHOW_WAIT_AFTER: Duration = Duration::from_secs(2);

#[derive(IntoElement)]
struct PendingElapsed;

struct WaitClock {
    started: Instant,
    ticker: Option<Task<()>>,
    line_visible: bool,
    window_visible: bool,
    _visibility: Subscription,
}

impl WaitClock {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut clock = Self {
            started: cx.background_executor().now(),
            ticker: None,
            line_visible: true,
            window_visible: window.is_visible(),
            _visibility: cx.observe_window_visibility(window, |clock, visibility, _, cx| {
                clock.window_visible = visibility.is_visible();
                clock.sync_ticker(cx);
                if clock.window_visible {
                    cx.notify();
                }
            }),
        };
        clock.sync_ticker(cx);
        clock
    }

    fn sync_ticker(&mut self, cx: &mut Context<Self>) {
        if !self.window_visible || !self.line_visible {
            self.ticker = None;
        } else if self.ticker.is_none() {
            let elapsed = cx
                .background_executor()
                .now()
                .saturating_duration_since(self.started);
            let mut delay = SHOW_WAIT_AFTER
                .checked_sub(elapsed)
                .filter(|remaining| !remaining.is_zero())
                .unwrap_or(Duration::from_secs(1));
            self.ticker = Some(cx.spawn(async move |clock, cx| {
                loop {
                    cx.background_executor().timer(delay).await;
                    if clock.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                    delay = Duration::from_secs(1);
                }
            }));
        }
    }
}

impl RenderOnce for PendingElapsed {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let clock = window.use_keyed_state("pending-clock", cx, WaitClock::new);
        let elapsed = cx
            .background_executor()
            .now()
            .saturating_duration_since(clock.read(cx).started);
        // The anchor lays out beside the wait text even before the timer
        // appears. Stop updating elapsed time if that line is scrolled out.
        let anchor = gpui::canvas(
            move |bounds, window, cx| {
                let clip = window.content_mask().bounds;
                let visible = bounds.origin.y >= clip.top() && bounds.origin.y < clip.bottom();
                clock.update(cx, |clock, cx| {
                    if clock.line_visible != visible {
                        clock.line_visible = visible;
                        clock.sync_ticker(cx);
                    }
                });
            },
            |_, _, _, _| {},
        );
        div()
            .relative()
            .min_w_0()
            .max_w_full()
            .child(anchor.absolute().top_0().left_0())
            .when(elapsed >= SHOW_WAIT_AFTER, |el| {
                let seconds = elapsed.as_secs();
                let locale = crate::i18n::locale(cx);
                el.child(super::timer_line(
                    "pending-elapsed",
                    crate::i18n::t_in(locale, crate::i18n::Key::StatusPendingWaitingTime),
                    super::format::spoken_seconds_in(locale, seconds),
                    super::format_clock(seconds as f64),
                ))
                .when(seconds >= 30, |el| {
                    el.child(
                        super::text_line(
                            "pending-help",
                            Role::Label,
                            crate::i18n::t_in(locale, crate::i18n::Key::StatusPendingHelp),
                        )
                        .text_role(TextRole::Caption),
                    )
                })
            })
    }
}

/// A banner's fill and edge: attention, failure and information on their
/// soft fills with their borders; every other kind on the neutral muted
/// ground. The words and the glyph still say which it is.
pub(crate) fn banner_colours(kind: StatusKind, cx: &App) -> (Hsla, Hsla) {
    let colours = brand(cx);
    match kind {
        StatusKind::Attention => (colours.warning_soft, colours.warning_border),
        StatusKind::Failed => (colours.danger_soft, colours.danger_border),
        StatusKind::Info => (colours.info_soft, colours.info_border),
        StatusKind::Pending | StatusKind::Done | StatusKind::Paused => {
            let muted = cx.theme().muted;
            (muted, muted)
        }
    }
}

/// A notice about a region, on its state's fill ([`banner_colours`]); an
/// information banner's glyph is in the information ink.
pub fn banner(
    id: impl Into<ElementId>,
    kind: StatusKind,
    role: Role,
    text: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let text = text.into();
    let theme = cx.theme();
    let line = if role == Role::Note {
        super::text_line(id, Role::Note, text).text_role(TextRole::Caption)
    } else {
        let mark = (kind == StatusKind::Info).then(|| brand(cx).info);
        status_words(id, kind, role, text, false, mark, cx).text_color(theme.foreground)
    }
    // Wrap inside the row instead of keeping one line's width; the row's
    // actions move below once less than the basis is left.
    .flex_grow(1.)
    .flex_shrink(1.)
    .flex_basis(rems(16.))
    .min_w_0();
    #[cfg(test)]
    let line = gpui::base::TestSupportExt::test_support(line);
    banner_frame(kind, line, false, cx)
}

fn banner_frame(kind: StatusKind, line: impl IntoElement, app_wide: bool, cx: &App) -> Div {
    let (fill, edge) = banner_colours(kind, cx);
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(CONTROL_GAP)
        .py(SPACE_2)
        .when_else(
            app_wide,
            |banner| banner.px(SPACE_4).border_b_1(),
            |banner| {
                banner
                    .justify_between()
                    .px(SPACE_3)
                    .rounded(cx.theme().radius)
                    .border_1()
            },
        )
        .border_color(edge)
        .bg(fill)
        .child(line)
}

/// A failed list read with a retry action bound to that list.
pub fn retry_line<V: 'static>(
    id: &'static str,
    failure: impl Into<SharedString>,
    cx: &Context<V>,
    retry: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Div {
    retry_line_with_id(id, format!("{id}-retry"), failure, cx, retry)
}

pub fn retry_line_with_id<V: 'static>(
    id: impl Into<ElementId>,
    retry_id: impl Into<ElementId>,
    failure: impl Into<SharedString>,
    cx: &Context<V>,
    retry: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Div {
    let failure = failure.into();
    let retry_id = retry_id.into();
    let selector = retry_id.to_string();
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(CONTROL_GAP)
        .child(status_line(id, StatusKind::Failed, failure.clone(), cx))
        .child(
            button(
                retry_id,
                crate::i18n::t(crate::i18n::Key::CommonTryAgain, cx),
                true,
                cx,
                retry,
            )
            .debug_selector(move || selector.clone())
            .ghost()
            .small()
            .accessibility_label(crate::i18n::fmt(
                crate::i18n::Key::CommonRetryFailure,
                &[("failure", &failure)],
                cx,
            )),
        )
}

/// Determinate progress. Callers supply the reported fraction and omit the
/// bar while the total is unknown.
pub fn progress(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    fraction: f32,
) -> Progress {
    Progress::new(id)
        .accessibility_label(label)
        .value(fraction * 100.)
        .w_full()
        .max_w(rems(15.))
}

/// Width of a [`fact_row`]'s label column, in rems.
pub const FACT_LABEL_REMS: f32 = 8.;

/// The narrowest a [`fact_row`]'s value may be beside its label, in rems:
/// with less than the label column plus this (32 rem) available, the label
/// sits above the value instead.
pub const FACT_VALUE_REMS: f32 = 24.;

/// One label–value pair ("Library folder", "/ux/TEST-library"): a single
/// `Role::Label` node named "Library folder: /ux/TEST-library", so the pair
/// is read as one line. The label is a muted caption in an 8 rem column
/// beside the value, which wraps; with less than 32 rem available the value
/// wraps under the label instead (a flex wrap, so it follows the text size
/// without measuring the window). An empty value shows a muted "None" and
/// is spoken "None". Neither part writes a node of its own.
pub fn fact_row(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    fact(id.into(), label.into(), value.into(), false, cx)
}

/// A [`fact_row`] whose value is a path or an identifier, set in the
/// theme's monospace family.
pub fn fact_row_mono(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    fact(id.into(), label.into(), value.into(), true, cx)
}

fn fact(
    id: ElementId,
    label: SharedString,
    value: SharedString,
    mono: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let empty = value.trim().is_empty();
    let shown: SharedString = if empty {
        crate::i18n::t(crate::i18n::Key::CommonEmptyValue, cx).into()
    } else {
        value
    };
    // Test builds look the parts up by these; elsewhere they cost nothing.
    let selector = id.to_string();
    let value_selector = selector.clone();
    let spoken = if crate::i18n::locale(cx) == crate::i18n::Locale::FrFr {
        format!("{label}\u{00a0}: {shown}")
    } else {
        format!("{label}: {shown}")
    };
    div()
        .id(id)
        .spoken(Role::Label, spoken)
        .flex()
        .flex_row()
        .flex_wrap()
        .w_full()
        .child(
            div()
                .debug_selector(move || format!("{selector}-label"))
                .flex_none()
                .w(rems(FACT_LABEL_REMS))
                .pr_2()
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .debug_selector(move || format!("{value_selector}-value"))
                .flex_grow_1()
                .flex_shrink_1()
                .flex_basis(rems(FACT_VALUE_REMS))
                .min_w_0()
                .text_role(if mono { TextRole::Mono } else { TextRole::Body })
                .when(mono, |el| el.font_family(theme.mono_font_family.clone()))
                .when(empty, |el| el.text_color(theme.muted_foreground))
                .child(shown),
        )
}

/// A user's tag as a chip on the muted fill; the caller adds the
/// remove button, if any, as a child.
pub fn tag_chip(content: impl IntoElement, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex_none()
        .min_h(rems(1.5))
        .py_0p5()
        .pl_2()
        .pr_1()
        .flex()
        .items_center()
        .gap_1()
        .rounded(theme.radius_lg)
        .bg(theme.muted)
        .text_color(theme.foreground)
        .text_role(TextRole::Caption)
        .child(content)
}

/// The tone of a confirmation: what its edge says before anyone reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmTone {
    /// Irreversible: discard, delete, forget.
    Danger,
    /// A consequence to accept: a licence, an update step, a provider.
    Warning,
}

/// The frame of an inline confirmation: a `radius-lg` card on the popover
/// ground, its edge in the tone's colour. The caller adds the question,
/// what goes and what stays, and the buttons (safe choice focused).
pub fn confirm_box(tone: ConfirmTone, cx: &App) -> Div {
    let theme = cx.theme();
    let edge = match tone {
        ConfirmTone::Danger => theme.danger,
        ConfirmTone::Warning => theme.warning,
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(edge)
        .bg(theme.popover)
}

/// Places a confirmation's safe (`Cancel`) and action buttons at the trailing
/// end in the platform's dialog button order (SYS-151): `[safe, act]` on macOS
/// and Linux (`CancelFirst`), `[act, safe]` on Windows (`ActionFirst`). Focus
/// assignment stays with the caller so Cancel remains focused regardless of
/// visual order.
pub fn confirm_actions(safe: Button, act: Button, _cx: &App) -> Div {
    // At large text in a narrow window the pair wraps rather than pushing
    // a button past the window's edge.
    let row = h_flex()
        .flex_wrap()
        .max_w_full()
        .justify_end()
        .gap(GROUP_GAP);
    match NativePlatform::dialog_button_order() {
        DialogButtonOrder::CancelFirst => row.child(safe).child(act),
        DialogButtonOrder::ActionFirst => row.child(act).child(safe),
    }
}

pub type ConfirmLine = (ElementId, SharedString);

pub fn confirm_line(id: impl Into<ElementId>, text: impl Into<SharedString>) -> ConfirmLine {
    (id.into(), text.into())
}

/// Content and stable IDs for one irreversible action. Build the spec again
/// on a redraw when a dry run or a write can change the available actions.
type ConfirmRecovery = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone)]
pub struct ConfirmSpec {
    pub title: ConfirmLine,
    pub scroll_title: bool,
    pub body_id: &'static str,
    pub footer_id: &'static str,
    pub cancel_id: &'static str,
    pub cancel_key: crate::i18n::Key,
    pub action: ConfirmLine,
    pub warning: Option<ConfirmLine>,
    pub goes_key: crate::i18n::Key,
    pub goes: Vec<ConfirmLine>,
    pub changes: Vec<ConfirmLine>,
    pub stays: Vec<ConfirmLine>,
    pub headings: [&'static str; 3],
    pub caveat: Option<ConfirmLine>,
    pub primary_action: bool,
    pub irreversible: bool,
    pub irreversible_id: &'static str,
    pub status: Option<(ConfirmLine, StatusKind)>,
    pub status_wait_clock: bool,
    /// Choices required before confirming, kept outside the scrolling explanation.
    pub footer_controls: Option<gpui::AnyView>,
    pub recovery: Vec<(ConfirmLine, ConfirmRecovery)>,
    pub copy_details: Option<SharedString>,
    pub action_enabled: bool,
    pub action_visible: bool,
    pub success_focus: Option<FocusHandle>,
    pub cancel_enabled: bool,
}

impl ConfirmSpec {
    pub fn new(
        title: ConfirmLine,
        body_id: &'static str,
        footer_id: &'static str,
        cancel_id: &'static str,
        action: ConfirmLine,
    ) -> Self {
        Self {
            title,
            scroll_title: false,
            body_id,
            footer_id,
            cancel_id,
            cancel_key: crate::i18n::Key::CommonCancel,
            action,
            warning: None,
            goes_key: crate::i18n::Key::ConfirmWhatGoes,
            goes: Vec::new(),
            changes: Vec::new(),
            stays: Vec::new(),
            headings: ["what-goes", "what-changes", "what-stays"],
            caveat: None,
            primary_action: false,
            irreversible: true,
            irreversible_id: "confirmation-irreversible",
            status: None,
            status_wait_clock: true,
            footer_controls: None,
            recovery: Vec::new(),
            copy_details: None,
            action_enabled: true,
            action_visible: true,
            success_focus: None,
            cancel_enabled: true,
        }
    }

    /// Whether the dialog says its action was refused: a failure, with the
    /// action unavailable or gone. The consequences (the warning, what goes,
    /// changes and stays, the caveat, that it can't be undone) describe that
    /// action, so a refusal states none of them: "Nothing was deleted" over
    /// "This can't be undone" contradicted itself (round 15, K7). While the
    /// action is offered or under way, they stay.
    fn refused(&self) -> bool {
        matches!(self.status, Some((_, StatusKind::Failed)))
            && (!self.action_enabled || !self.action_visible)
    }

    fn description(&self, locale: crate::i18n::Locale) -> String {
        let consequences = !self.refused();
        let lines = consequences.then_some(
            self.warning
                .iter()
                .chain(&self.goes)
                .chain(&self.changes)
                .chain(&self.stays)
                .chain(&self.caveat),
        );
        self.status
            .iter()
            .map(|(line, _)| line)
            .chain(lines.into_iter().flatten())
            .map(|(_, text)| text.as_ref())
            .chain(
                (consequences && self.irreversible).then_some(crate::i18n::t_in(
                    locale,
                    crate::i18n::Key::ConfirmIrreversible,
                )),
            )
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The heading of a dialog the toolkit draws (`open_dialog`,
/// `open_alert_dialog`), which also names that dialog. The toolkit's Dialog
/// and AlertDialog take no accessible name, so a screen reader announced
/// the run options, the import and the shortcuts as "dialog" and nothing
/// more (round 15, K6). A dialog something else already named keeps its
/// name.
pub(crate) fn dialog_heading(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
) -> Stateful<Div> {
    let title = title.into();
    described_dialog_heading(super::heading(id, title.clone()), title, None)
}

/// [`dialog_heading`] for a `heading` of any level, with the `description`
/// a screen reader reads when the dialog opens.
pub(crate) fn described_dialog_heading<E: gpui::StatefulInteractiveElement>(
    heading: E,
    name: impl Into<SharedString>,
    description: Option<String>,
) -> E {
    let name = name.into();
    heading.a11y_synthetic_children(move |builder| {
        let role = if builder.ancestor_node(Role::AlertDialog).is_some() {
            Role::AlertDialog
        } else {
            Role::Dialog
        };
        if let Some(dialog) = builder.ancestor_node(role)
            && dialog.label().is_none()
        {
            dialog.set_label(name.to_string());
            if let Some(description) = description {
                dialog.set_description(description);
            }
        }
    })
}

/// Adds the trailing close button to the title of a dismissible dialog.
/// Turn off the component's built-in close button when using this title.
pub(crate) fn dialog_title_with_close(heading: impl IntoElement) -> Div {
    h_flex()
        .items_start()
        .gap(CONTROL_GAP)
        .child(div().min_w_0().flex_1().child(heading))
        .child(div().flex_none().p(RING_OUTSET).child(DialogCloseButton))
}

#[derive(gpui::IntoElement)]
struct DialogCloseButton;

impl RenderOnce for DialogCloseButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = window
            .use_keyed_state("dialog-close-button", cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        Button::new("close")
            .small()
            .ghost()
            .icon(crate::ui::icons::DISMISS)
            .accessibility_label(crate::i18n::t(crate::i18n::Key::CommonClose, cx))
            .track_focus(&focus)
            // Keep the close button after the body and footer in the Tab order.
            .tab_index(1)
            .on_click(move |_, window, cx| focus.dispatch_action(&Cancel, window, cx))
    }
}

fn cancel_on_secondary_dot(ev: &gpui::KeyDownEvent, window: &mut Window, cx: &mut App) {
    if ev.keystroke.key == "." && ev.keystroke.modifiers.secondary(cx) {
        cx.stop_propagation();
        window.dispatch_action(Box::new(Cancel), cx);
    }
}

/// Opens the platform-ordered AlertDialog. Returning true from a callback
/// closes it. A pending write can keep it open until its result arrives.
pub fn confirm_dialog(
    opener: FocusHandle,
    window: &mut Window,
    cx: &mut App,
    spec: impl Fn(&App) -> Option<ConfirmSpec> + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) -> bool + Clone + 'static,
    on_confirm: impl Fn(&mut Window, &mut App) -> bool + Clone + 'static,
) {
    opener.focus(window, cx);
    let cancel_focus = cx.focus_handle();
    let action_focus = cx.focus_handle();
    let initial_focus = std::cell::Cell::new(true);
    window.open_alert_dialog(cx, move |alert, window, cx| {
        // BroScribe's dialogs stand on the popover ground, not the desk.
        let alert = alert.bg(cx.theme().popover);
        let Some(spec) = spec(cx) else {
            return alert.on_ok(|_, _, _| false).footer(div());
        };
        if initial_focus.replace(false) {
            cancel_focus.focus(window, cx);
        }
        let description = spec.description(crate::i18n::locale(cx));
        let consequences = !spec.refused();
        let what_goes = crate::i18n::t(spec.goes_key, cx);
        let what_changes = crate::i18n::t(crate::i18n::Key::ConfirmWhatChanges, cx);
        let what_stays = crate::i18n::t(crate::i18n::Key::ConfirmWhatStays, cx);
        let (warning, lists, caveat) = if consequences {
            (
                spec.warning,
                [
                    (what_goes, spec.goes),
                    (what_changes, spec.changes),
                    (what_stays, spec.stays),
                ],
                spec.caveat,
            )
        } else {
            (
                None,
                [
                    (what_goes, Vec::new()),
                    (what_changes, Vec::new()),
                    (what_stays, Vec::new()),
                ],
                None,
            )
        };
        // Give the recovery labels room before they need another row.
        let dialog_width = if spec.copy_details.is_some() {
            (window.rem_size() * 25.)
                .min(window.viewport_size().width - SPACE_3.to_pixels(window.rem_size()))
        } else {
            // The design's dialog width, 27.5 rem: in pixels the text at
            // Largest had half the room (the window caps it).
            window.rem_size() * 27.5
        };
        let disabled_reason = spec.status.as_ref().map(|((_, words), _)| words.clone());
        let title = spec.title.1.clone();
        use gpui::base::TestTextExt as _;
        let scroll_title_id = spec.title.0.clone();
        let heading = described_dialog_heading(
            super::heading(spec.title.0, spec.title.1)
                .when(spec.scroll_title, |heading| {
                    heading
                        .flex_none()
                        .min_w_0()
                        .whitespace_normal()
                        .debug_selector(move || scroll_title_id.to_string())
                })
                .when(!spec.scroll_title, |heading| {
                    heading
                        .line_clamp(2)
                        .text_ellipsis()
                        .tooltip(title_tooltip(title.clone()))
                })
                .test_text(title.clone()),
            title,
            Some(description),
        );
        let (header, scroll_heading) = if spec.scroll_title {
            (None, Some(heading))
        } else {
            (Some(heading), None)
        };
        let body = div()
            .id(spec.body_id)
            .flex()
            .flex_col()
            .gap(CONTROL_GAP)
            .on_key_down(cancel_on_secondary_dot)
            .children(scroll_heading)
            .when_some(warning, |el, (id, words)| {
                el.child(status_line_role(
                    id,
                    StatusKind::Attention,
                    Role::Alert,
                    words,
                    cx,
                ))
            })
            .children(
                lists
                    .into_iter()
                    .zip(spec.headings)
                    .filter(|((_, lines), _)| !lines.is_empty())
                    .map(|((title, lines), id)| {
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(super::heading(id, title))
                            .children(lines.into_iter().map(|(id, words)| {
                                super::text_line(id, Role::Label, words).text_role(TextRole::Body)
                            }))
                    }),
            )
            .when_some(caveat, |el, (id, words)| {
                let selector = id.to_string();
                el.child(
                    super::text_line(id, Role::Label, words)
                        .debug_selector(move || selector.clone())
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .when_some(spec.status, |el, ((id, words), kind)| {
                let selector = id.to_string();
                let status = if spec.status_wait_clock {
                    status_line(id, kind, words, cx)
                } else {
                    status_without_wait_clock(id, kind, words, cx)
                };
                el.child(status.debug_selector(move || selector.clone()))
            })
            .when(consequences && spec.irreversible, |body| {
                body.child(
                    super::text_line(
                        spec.irreversible_id,
                        Role::Label,
                        crate::i18n::t(crate::i18n::Key::ConfirmIrreversible, cx),
                    )
                    .debug_selector(move || spec.irreversible_id.into())
                    .text_role(TextRole::Body),
                )
            });
        let on_escape = on_cancel.clone();
        let opener_on_cancel = opener.clone();
        let opener_on_action = spec.success_focus.unwrap_or_else(|| opener.clone());
        let opener_on_close = opener.clone();
        let on_cancel = on_cancel.clone();
        let on_confirm = on_confirm.clone();
        let cancel_id = spec.cancel_id;
        let safe = Button::new(cancel_id)
            .debug_selector(move || cancel_id.to_owned())
            .label(crate::i18n::t(spec.cancel_key, cx))
            .outline()
            .track_focus(&cancel_focus.clone().tab_stop(spec.cancel_enabled))
            .map(|button| disable_action(button, !spec.cancel_enabled, cx))
            .on_click(move |_, window, cx| {
                if on_cancel(window, cx) {
                    window.close_dialog(cx);
                    opener_on_cancel.focus(window, cx);
                }
            });
        let action_id = spec.action.0.to_string();
        // At large text a translated action can be wider than a row on its own.
        let action = wrapping_action(Button::new(spec.action.0), spec.action.1, CONTROL_MD)
            .debug_selector(move || action_id.clone())
            .track_focus(&action_focus.clone().tab_stop(spec.action_enabled))
            .map(|button| {
                if spec.primary_action {
                    self::primary(button, !spec.action_enabled, cx)
                } else {
                    button.danger()
                }
            })
            .map(|button| match disabled_reason {
                Some(reason) => disable_with_reason(button, !spec.action_enabled, reason, cx),
                None => disable_action(button, !spec.action_enabled, cx),
            })
            .on_click(move |_, window, cx| {
                if on_confirm(window, cx) {
                    window.close_dialog(cx);
                    opener_on_action.focus(window, cx);
                }
            });
        let footer = if spec.action_visible {
            confirm_actions(safe, action, cx)
        } else {
            h_flex().justify_end().child(safe)
        };
        alert
            .width(dialog_width)
            .entrance(DialogEntrance::None)
            .keyboard(true)
            .on_ok(|_, _, _| false)
            .on_cancel(move |_, window, cx| on_escape(window, cx))
            .on_close(move |_, window, cx| opener_on_close.focus(window, cx))
            .when_some(header, |alert, heading| alert.title(heading))
            // The body explains; its actions stay in the footer. A long
            // explanation is one Tab stop that the keyboard scrolls.
            .scroll_text_body(
                "confirm-dialog-body",
                crate::i18n::t(crate::i18n::Key::ShellRegionExplanation, cx),
                None,
                body,
            )
            .footer(
                div()
                    .id(spec.footer_id)
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .on_key_down(cancel_on_secondary_dot)
                    .children(spec.footer_controls)
                    // Keep the recovery action reachable when the explanation scrolls.
                    .when(
                        !spec.recovery.is_empty() || spec.copy_details.is_some(),
                        |el| {
                            el.child(
                                h_flex()
                                    .flex_wrap()
                                    .gap(SPACE_2)
                                    .children(spec.recovery.into_iter().map(
                                        |((id, words), recover)| {
                                            Button::new(id)
                                                .label(words)
                                                .outline()
                                                .on_click(move |_, window, cx| recover(window, cx))
                                        },
                                    ))
                                    .children(spec.copy_details.map(|details| {
                                        Button::new("confirm-copy-details")
                                            .label(crate::i18n::t(
                                                crate::i18n::Key::CommonCopyDetails,
                                                cx,
                                            ))
                                            .outline()
                                            .on_click(move |_, _, cx| {
                                                cx.write_to_clipboard(
                                                    gpui::ClipboardItem::new_string(
                                                        details.to_string(),
                                                    ),
                                                );
                                            })
                                    })),
                            )
                        },
                    )
                    .child(footer),
            )
    });
}

/// Which audio track a meter shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    /// The microphone.
    Me,
    /// System audio.
    Others,
}

/// Segments in a level meter.
const METER_SEGMENTS: usize = 20;

/// The share of a level meter lit for `dbfs` (−60..0 dBFS over the meter).
pub fn meter_fraction(dbfs: f32) -> f32 {
    ((dbfs + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Visible segments and audible state for redraw coalescing.
pub(crate) fn meter_readout(dbfs: f32) -> (usize, bool) {
    let lit = (meter_fraction(dbfs) * METER_SEGMENTS as f32).round() as usize;
    (lit, dbfs >= -50.)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeterState {
    Recording,
    Paused,
    Retrying,
    NoAccess,
    Unknown,
    Disconnected,
}

/// A track's capture state and signal level. The name changes only on a
/// state change or when sound crosses the silence threshold.
pub(crate) fn level_meter(
    id: impl Into<ElementId>,
    track: Track,
    dbfs: f32,
    state: MeterState,
    cx: &App,
) -> Stateful<Div> {
    track_meter(id, track, dbfs, state, false, cx)
}

/// Recording controls show the track's measured level alongside its state.
pub(crate) fn recording_meter(
    id: impl Into<ElementId>,
    track: Track,
    dbfs: f32,
    state: MeterState,
    cx: &App,
) -> Stateful<Div> {
    track_meter(id, track, dbfs, state, true, cx)
}

/// A shared accessible meter for both sizes of recording controls.
/// The visual bars and text can differ, but both must report the same level.
pub(crate) struct TrackMeter {
    pub element: Stateful<Div>,
    pub label: &'static str,
    pub dbfs: f32,
    pub status: &'static str,
}

pub(crate) fn track_meter_base(
    id: impl Into<ElementId>,
    track: Track,
    dbfs: f32,
    state: MeterState,
    cx: &App,
) -> TrackMeter {
    use crate::i18n::{self, Key};
    let label = i18n::t(
        match track {
            Track::Me => Key::PeopleListMe,
            Track::Others => Key::MeterOthers,
        },
        cx,
    );
    let dbfs = if state == MeterState::Recording && dbfs.is_finite() {
        dbfs.clamp(-60., 0.)
    } else {
        -60.
    };
    let (_, has_sound) = meter_readout(dbfs);
    let activity = i18n::t(
        match state {
            MeterState::Recording => Key::MeterRecording,
            MeterState::Paused => Key::MeterPaused,
            MeterState::Retrying => Key::MeterRetrying,
            MeterState::NoAccess => Key::MeterNoAccess,
            MeterState::Unknown => Key::MeterUnknown,
            MeterState::Disconnected => Key::MeterDisconnected,
        },
        cx,
    );
    let sound = i18n::t(
        if has_sound {
            Key::MeterSound
        } else {
            Key::MeterSilent
        },
        cx,
    );
    let words = if state == MeterState::Recording {
        i18n::fmt(
            Key::MeterLevel,
            &[("track", label), ("state", activity), ("sound", sound)],
            cx,
        )
    } else {
        i18n::fmt(
            Key::MeterStatus,
            &[("track", label), ("state", activity)],
            cx,
        )
    };
    let element = div()
        .id(id)
        .role(Role::Meter)
        .aria_label(SharedString::from(words))
        .aria_numeric_value(f64::from(dbfs))
        .aria_min_numeric_value(-60.)
        .aria_max_numeric_value(0.);
    let status = if state == MeterState::Recording && !has_sound {
        sound
    } else {
        activity
    };
    TrackMeter {
        element,
        label,
        dbfs,
        status,
    }
}

fn track_meter(
    id: impl Into<ElementId>,
    track: Track,
    dbfs: f32,
    state: MeterState,
    show_level: bool,
    cx: &App,
) -> Stateful<Div> {
    use crate::i18n::{self, Key};
    let colours = brand(cx);
    let TrackMeter {
        element,
        label,
        dbfs,
        status,
    } = track_meter_base(id, track, dbfs, state, cx);
    let lit_colour = match track {
        Track::Me => colours.meter_me,
        Track::Others => colours.meter_others,
    };
    let segments = if show_level { 24 } else { METER_SEGMENTS };
    let lit = (meter_fraction(dbfs) * segments as f32).round() as usize;
    element
        .when(state == MeterState::Disconnected, |el| el.opacity(0.5))
        .flex()
        .items_center()
        .flex_wrap()
        .gap_x(SPACE_2)
        .gap_y(SPACE_1)
        .text_role(TextRole::Label)
        .child(div().min_w(rems(3.25)).flex_none().child(label))
        .child(
            div()
                .flex()
                .gap(SPACE_HALF)
                .flex_1()
                .flex_basis(if show_level { rems(3.) } else { rems(6.25) })
                .min_w_0()
                .children((0..segments).map(|segment| {
                    div()
                        .flex_1()
                        .h(SPACE_3)
                        .rounded_full()
                        .bg(if segment < lit {
                            lit_colour
                        } else {
                            colours.meter_track
                        })
                })),
        )
        .when(show_level, |meter| {
            meter.child(
                super::type_scale::tabular(div())
                    .min_w(rems(3.25))
                    .flex_none()
                    .text_right()
                    .text_role(TextRole::Mono)
                    .text_color(cx.theme().muted_foreground)
                    .child(if state == MeterState::Recording {
                        i18n::fmt(
                            Key::MeterDecibels,
                            &[(
                                "value",
                                &(dbfs.round() as i16).to_string().replace('-', "−"),
                            )],
                            cx,
                        )
                    } else {
                        "—".into()
                    }),
            )
        })
        .child(
            super::type_scale::tabular(div())
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .child(status),
        )
}

/// The visor's and tile's face, showing BroScribe's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// The app logo: eyes and `Bro_`.
    Logo,
    /// Eyes and a smile: ready to record.
    Ready,
    /// Eyes and an accent exclamation mark: recording is unavailable.
    CantRecord,
    /// Eyes and the recording dot: audio is being captured.
    Recording,
    /// Eyes and the recording dot: dictation is listening.
    Dictating,
    /// Eyes and a flat line.
    Paused,
    /// Eyes only: queued.
    Waiting,
    /// Eyes and `Bro_`: transcribing.
    Working,
    /// Eyes and `!` in the visor's accent: retrying, or not able to
    /// record yet.
    Attention,
    /// Eyes and `!` in the visor's red: a recording that could not be
    /// transcribed or saved.
    Failed,
    /// Eyes and a wide smile: saved.
    Saved,
    /// Closed eyes and a short flat line: disconnected / not recording.
    Sleep,
}

fn bro_wordmark(colours: &super::brand::Brand) -> StyledText {
    bro_wordmark_in(colours.bro_text, colours.bro_cursor)
}

fn bro_wordmark_in(text: Hsla, cursor: Hsla) -> StyledText {
    StyledText::new("Bro_").with_highlights([
        (
            0..3,
            HighlightStyle {
                color: Some(text),
                ..Default::default()
            },
        ),
        (
            3..4,
            HighlightStyle {
                color: Some(cursor),
                ..Default::default()
            },
        ),
    ])
}

/// `Bro_` at `size` in explicit inks, for a face drawn on a fixed ground
/// (the dictation popup in the notch is black in every theme).
pub(crate) fn bro_mark(size: Pixels, text: Hsla, cursor: Hsla) -> Div {
    super::type_scale::bro_art_text(div(), size).child(bro_wordmark_in(text, cursor))
}

fn bro_tile_shell(size: Pixels, cx: &App) -> Div {
    let colours = brand(cx);
    let u = f32::from(size) / 44.0;
    let shell = div()
        .flex_none()
        .size(size)
        .rounded(px(11. * u))
        .border(px((1.5 * u).max(1.)))
        .border_color(colours.bro_shell_rim)
        .flex()
        .flex_col()
        .items_center()
        .justify_center();
    if cx.theme().mode.is_dark() {
        shell.bg(colours.bro_shell)
    } else {
        shell.bg(linear_gradient(
            180.,
            linear_color_stop(colours.bro_shell, 0.),
            linear_color_stop(colours.bro_shell_end, 1.),
        ))
    }
}

/// The Bro face drawing in Light (Lavender) or Dark (Plum) at `size`.
///
/// Only `Face::Logo` below 24 px falls back to the waveform tile (D29);
/// status faces (e.g. 20 px badges/gallery samples) always draw the face.
pub fn bro_face(face: Face, size: Pixels, tiled: bool, cx: &App) -> Div {
    let u = f32::from(size) / 44.0;
    if face == Face::Logo && size < px(24.) {
        let waveform = div()
            .flex()
            .items_center()
            .justify_center()
            .debug_selector(|| "bro-waveform".into())
            .child(
                svg()
                    .path(assets::WAVEFORM)
                    .flex_none()
                    .size(if tiled { px(24. * u) } else { size })
                    .text_color(sidebar_icon_colour(true, cx)),
            );
        return if tiled {
            bro_tile_shell(size, cx).child(waveform)
        } else {
            div()
                .flex_none()
                .size(size)
                .flex()
                .items_center()
                .justify_center()
                .child(waveform)
        };
    }
    let colours = brand(cx);
    let eye_colour = if tiled {
        colours.bro_face
    } else {
        colours.visor_foreground
    };
    let closed_eyes = face == Face::Sleep;
    let sized = |el: Div, w: f32, h: f32| {
        let width = px(w);
        let height = px(h);
        el.w(width).h(height)
    };
    let eye = || {
        sized(
            div()
                .debug_selector(|| "bro-eye".into())
                .rounded_full()
                .bg(eye_colour),
            5. * u,
            if closed_eyes { 3. * u } else { 13. * u },
        )
    };
    let (gap_u, mouth) = match face {
        Face::Ready => {
            let (w, h) = (px(14. * u), px(6. * u));
            (
                6.0,
                svg()
                    .path(assets::VISOR_SMILE)
                    .flex_none()
                    .w(w)
                    .h(h)
                    .text_color(colours.bro_mouth)
                    .into_any_element(),
            )
        }
        Face::Saved => {
            let (w, h) = (px(17.6 * u), px(9.6 * u));
            (
                5.0,
                svg()
                    .path(assets::VISOR_SMILE_WIDE)
                    .flex_none()
                    .w(w)
                    .h(h)
                    .text_color(colours.bro_mouth)
                    .into_any_element(),
            )
        }
        Face::Recording | Face::Dictating => (
            5.0,
            div()
                .size(px(8. * u))
                .rounded_full()
                .bg(colours.visor_recording)
                .into_any_element(),
        ),
        Face::Paused => (
            7.0,
            sized(div().rounded_full().bg(colours.bro_mouth), 10. * u, 3. * u).into_any_element(),
        ),
        Face::Sleep => (
            8.0,
            sized(div().rounded_full().bg(colours.bro_mouth), 8. * u, 3. * u).into_any_element(),
        ),
        Face::Waiting => (5.0, sized(div(), 0., 8. * u).into_any_element()),
        Face::Logo | Face::Working => {
            let font_px = if face == Face::Logo {
                12.5 * u
            } else {
                11. * u
            };
            (
                3.5,
                super::type_scale::bro_art_text(div(), px(font_px))
                    .child(bro_wordmark(&colours))
                    .into_any_element(),
            )
        }
        Face::Attention | Face::CantRecord | Face::Failed => {
            let ink = if face == Face::Failed {
                colours.visor_recording
            } else {
                colours.bro_mouth
            };
            (
                3.0,
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px((1.5 * u).max(1.)))
                    .child(sized(div().rounded_full().bg(ink), 2.5 * u, 6.5 * u))
                    .child(div().size(px(3. * u)).rounded_full().bg(ink))
                    .into_any_element(),
            )
        }
    };
    let art = div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(gap_u * u))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6. * u))
                .child(eye())
                .child(eye()),
        )
        .child(div().flex().items_center().justify_center().child(mouth));
    if tiled {
        bro_tile_shell(size, cx).child(art)
    } else {
        let height = px(36. * u);
        div()
            .flex_none()
            .w(size)
            .h(height)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(art)
    }
}

/// The tiled BroScribe app logo (`Bro_`, falling back to the waveform below 24 px).
pub fn bro_logo(size: Pixels, cx: &App) -> Div {
    bro_face(Face::Logo, size, true, cx).debug_selector(|| "bro-logo".into())
}

/// The visor's face, 44 by 36 points at Standard: two eyes and the state's mouth.
pub fn visor_face(face: Face, cx: &App) -> Div {
    visor_face_sized(face, false, cx)
}

/// The compact floating pill's visor face, 30 by 25 points at Standard.
pub fn compact_visor_face(face: Face, cx: &App) -> Div {
    visor_face_sized(face, true, cx)
}

fn visor_face_sized(face: Face, compact: bool, cx: &App) -> Div {
    let colours = brand(cx);
    let closed_eyes = face == Face::Sleep;
    let s = |standard: f32, compact_val: f32| rems(if compact { compact_val } else { standard });
    let eye = || {
        div()
            .debug_selector(|| "visor-eye".into())
            .w(s(0.3125, 0.21875))
            .h(if closed_eyes {
                s(0.1875, 0.125)
            } else {
                s(0.8125, 0.5625)
            })
            .rounded_full()
            .bg(colours.visor_foreground)
    };
    let art_text = |el: Div| {
        if compact {
            super::type_scale::compact_visor_art_text(el)
        } else {
            super::type_scale::visor_art_text(el)
        }
    };
    let mouth = match face {
        Face::Recording | Face::Dictating => div()
            .size(s(0.5, 0.375))
            .rounded_full()
            .bg(colours.visor_recording)
            .into_any_element(),
        Face::Paused => div()
            .w(s(0.625, 0.4375))
            .h(s(0.1875, 0.125))
            .rounded_full()
            .bg(colours.bro_mouth)
            .into_any_element(),
        Face::Sleep => div()
            .w(s(0.5, 0.375))
            .h(s(0.1875, 0.125))
            .rounded_full()
            .bg(colours.bro_mouth)
            .into_any_element(),
        Face::Waiting => div().h(s(0.5, 0.375)).into_any_element(),
        Face::Logo | Face::Working => art_text(div())
            .debug_selector(|| "visor-mouth-glyph".into())
            .child(bro_wordmark(&colours))
            .into_any_element(),
        Face::Attention | Face::CantRecord | Face::Failed => art_text(div())
            .debug_selector(|| "visor-mouth-glyph".into())
            .text_color(if face == Face::Failed {
                colours.visor_recording
            } else {
                colours.bro_mouth
            })
            .child("!")
            .into_any_element(),
        Face::Saved => svg()
            .path(assets::VISOR_SMILE_WIDE)
            .w(s(1.1, 0.75))
            .h(s(0.6, 0.4125))
            .text_color(colours.bro_mouth)
            .into_any_element(),
        Face::Ready => svg()
            .path(assets::VISOR_SMILE)
            .w(s(0.875, 0.6))
            .h(s(0.375, 0.25))
            .text_color(colours.bro_mouth)
            .into_any_element(),
    };
    div()
        .flex_none()
        .w(s(2.75, 1.875))
        .h(s(2.25, 1.5625))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(s(0.25, 0.15625))
        .child(div().flex().gap(s(0.375, 0.25)).child(eye()).child(eye()))
        .child(
            div()
                .debug_selector(|| "visor-mouth".into())
                .h(s(0.625, 0.4375))
                .flex()
                .items_center()
                .child(mouth),
        )
}

/// The visor: the recording state panel, following the theme, where a
/// recording shows its state. The caller adds the words (its own named
/// nodes) as children beside the face; they read in `visor-foreground`.
pub fn visor(face: Face, cx: &App) -> Div {
    visor_shell(cx).child(visor_face(face, cx))
}

/// The visor ground, for layouts that need the face to wrap with its text.
pub(crate) fn visor_shell(cx: &App) -> Div {
    let colours = brand(cx);
    div()
        .flex()
        .items_center()
        .gap(SPACE_3)
        .px(SPACE_4)
        .py(SPACE_2)
        .min_h(rems(4.))
        .rounded(RADIUS_VISOR)
        .border_2()
        .border_color(colours.visor_rim)
        .bg(colours.visor)
        .text_color(colours.visor_foreground)
        .text_role(TextRole::Visor)
}

/// The design-system visor with its state in words, including the two
/// Today phases (DS-1). Use `None` for the phase's standard title.
pub fn visor_status(
    id: impl Into<ElementId>,
    face: Face,
    title: Option<SharedString>,
    description: Option<SharedString>,
    actions: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let title = title.unwrap_or_else(|| {
        use crate::i18n::{self, Key};
        let key = match face {
            Face::Logo => Key::SettingsAboutAppName,
            Face::Ready => Key::VisorReady,
            Face::CantRecord => Key::VisorCantRecord,
            Face::Recording => Key::RecordStatusRecording,
            Face::Dictating => Key::VisorDictating,
            Face::Paused => Key::RecordStatusPaused,
            Face::Waiting => Key::LibraryWaitingHeading,
            Face::Working => Key::RecordSavingTranscribing,
            Face::Attention => Key::ActivityBadgeAttention,
            Face::Failed => Key::VisorFailed,
            Face::Saved => Key::NotifySaveSaved,
            Face::Sleep => Key::TrayStatusNotRecording,
        };
        i18n::t(key, cx).into()
    });
    let label = description
        .as_ref()
        .map_or_else(|| title.clone(), |meta| format!("{title}. {meta}").into());
    let role = if matches!(face, Face::Failed | Face::CantRecord) {
        Role::Alert
    } else {
        Role::Status
    };
    let mut actions = actions.into_iter().peekable();
    visor_shell(cx)
        .flex_wrap()
        .child(
            div()
                .flex()
                .items_center()
                .gap(SPACE_3)
                .flex_basis(rems(10.))
                .flex_grow(1.)
                .flex_shrink(1.)
                .min_w_0()
                .max_w_full()
                .child(visor_face(face, cx))
                .child(
                    div()
                        .id(id)
                        .spoken(role, label)
                        .flex()
                        .flex_col()
                        .gap(SPACE_HALF)
                        .min_w_0()
                        .child(div().whitespace_normal().child(title))
                        .when_some(description, |text, description| {
                            text.child(
                                div()
                                    .text_role(TextRole::Caption)
                                    .text_color(brand(cx).visor_accent)
                                    .whitespace_normal()
                                    .child(description),
                            )
                        }),
                ),
        )
        .when(actions.peek().is_some(), |visor| {
            visor.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SPACE_2)
                    .max_w_full()
                    .children(actions),
            )
        })
}

/// The mascot drawing at `size` points (decorative: no node; the view's
/// heading says what the screen is).
pub fn mascot(path: &'static str, size: f32) -> impl IntoElement {
    div()
        .size(px(size))
        .flex_none()
        .debug_selector(move || path.into())
        .child(img(path).size_full())
}

#[cfg(test)]
type DeviceBounds = gpui::Bounds<gpui::ScaledPixels>;

/// GPUI splits a rounded fill into an interior and edge strips. Each
/// carries the original bounds and its own clip. Group them by box so
/// tests measure the extent actually painted, in device pixels.
#[cfg(test)]
pub(crate) fn painted_boxes(
    window: &Window,
    fill: gpui::Background,
) -> Vec<(DeviceBounds, DeviceBounds)> {
    let mut boxes: Vec<(DeviceBounds, DeviceBounds)> = Vec::new();
    for quad in window.painted_quads() {
        if quad.background != fill {
            continue;
        }
        let visible = quad.bounds.intersect(&quad.content_mask.bounds);
        if let Some((_, extent)) = boxes.iter_mut().find(|(bounds, _)| *bounds == quad.bounds) {
            *extent = extent.union(&visible);
        } else {
            boxes.push((quad.bounds, visible));
        }
    }
    boxes
}

#[cfg(test)]
pub(crate) fn painted_primary_actions(window: &mut Window, cx: &mut App) -> Vec<String> {
    window.draw(cx).clear(cx);
    let primary: gpui::Background = cx.theme().tokens.button_primary.into();
    let scale = window.scale_factor();
    let quads = window.painted_quads();
    gpui::base::test_support::snapshots(window)
        .iter()
        .filter(|node| node.role() == Some(Role::Button))
        .filter(|node| {
            let bounds = node.bounds().scale(scale);
            quads
                .iter()
                .any(|quad| quad.background == primary && quad.bounds == bounds)
        })
        .filter_map(|node| node.path().last().map(ToString::to_string))
        .collect()
}

#[cfg(test)]
pub(crate) mod dialog_gate {
    use super::*;
    use gpui::{Modifiers, VisualTestContext};

    pub fn draw(vcx: &mut VisualTestContext) {
        for _ in 0..2 {
            vcx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    pub fn click(vcx: &mut VisualTestContext, id: &str, role: Role) {
        draw(vcx);
        let center = vcx.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(role)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing {role:?} {id}"))
                .bounds()
                .center()
        });
        vcx.simulate_click(center, Modifiers::none());
        vcx.run_until_parked();
        draw(vcx);
    }

    pub struct Expected<'a> {
        pub title: &'a str,
        pub cancel_id: &'a str,
        pub action_id: &'a str,
        pub action: &'a str,
        pub lines: &'a [(&'a str, &'a str)],
        pub headings: &'a [&'a str],
    }

    /// Exercise both platforms' orders and the two cancelling shortcuts with
    /// the view's own opener. The same named buttons and lines must render in
    /// both layouts, and the first Tab must stay inside the modal.
    pub fn cancel_both_ways(
        vcx: &mut VisualTestContext,
        opener_id: &str,
        expected: Expected<'_>,
        mut open: impl FnMut(&mut VisualTestContext),
    ) {
        use broscribe_platform::fakes::FakeDialogButtonOrder;
        let opener_focused = |vcx: &mut VisualTestContext| {
            vcx.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == opener_id)
                            && node.focused() == Some(true)
                    })
            })
        };
        for (order, shortcut) in [
            (DialogButtonOrder::ActionFirst, "escape"),
            (DialogButtonOrder::CancelFirst, "secondary-."),
        ] {
            let _platform = FakeDialogButtonOrder::new(order);
            open(vcx);
            vcx.run_until_parked();
            draw(vcx);
            vcx.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let dialogs: Vec<_> = tree
                    .nodes
                    .iter()
                    .enumerate()
                    .filter(|(_, node)| node.role == "AlertDialog")
                    .collect();
                let [(dialog, node)] = dialogs.as_slice() else {
                    panic!("one alert dialog: {dialogs:?}");
                };
                assert_eq!(node.name, expected.title);
                let subtree = tree.subtree(*dialog);
                for (id, words) in expected.lines {
                    let line = tree.find(id);
                    assert!(subtree.contains(&line), "{id} belongs to the dialog");
                    assert_eq!(tree.read(line), ("Label", *words));
                    assert!(
                        node.description.contains(words),
                        "{id} is in the dialog description"
                    );
                }
                for heading in expected.headings {
                    assert!(
                        subtree
                            .iter()
                            .any(|&ix| tree.read(ix) == ("Heading", *heading)),
                        "missing {heading}"
                    );
                }
                let snapshots = gpui::base::test_support::snapshots(window);
                let button = |id: &str| {
                    snapshots
                        .iter()
                        .find(|node| {
                            node.role() == Some(Role::Button)
                                && node
                                    .path()
                                    .last()
                                    .is_some_and(|part| part.to_string() == id)
                        })
                        .unwrap_or_else(|| panic!("missing button {id}"))
                };
                let cancel = button(expected.cancel_id);
                let action = button(expected.action_id);
                assert_eq!(
                    tree.read(tree.find(expected.cancel_id)),
                    ("Button", "Cancel")
                );
                assert_eq!(
                    tree.read(tree.find(expected.action_id)),
                    ("Button", expected.action)
                );
                let bounds = action.bounds().scale(window.scale_factor());
                let danger: gpui::Background = cx.theme().tokens.button_danger.into();
                assert!(
                    window
                        .painted_quads()
                        .iter()
                        .any(|quad| { quad.bounds == bounds && quad.background == danger }),
                    "the confirming button has solid danger emphasis"
                );
                assert_eq!(cancel.focused(), Some(true));
                let (leading, trailing) = match order {
                    DialogButtonOrder::ActionFirst => (action, cancel),
                    DialogButtonOrder::CancelFirst => (cancel, action),
                };
                assert_eq!(
                    trailing.bounds().left() - leading.bounds().right(),
                    window.rem_size() * GROUP_GAP.0
                );
            });
            vcx.simulate_keystrokes("tab");
            vcx.run_until_parked();
            assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
            assert!(!opener_focused(vcx));
            vcx.simulate_keystrokes(shortcut);
            vcx.run_until_parked();
            draw(vcx);
            assert!(
                !vcx.update(|window, cx| window.has_active_dialog(cx)),
                "{shortcut} closes the dialog"
            );
            assert!(
                opener_focused(vcx),
                "{shortcut} restores focus to {opener_id}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, Context, Render, TestAppContext, Window};

    use super::*;

    /// Round 14, part 4 (K2): keyboard focus filled the meeting title, the
    /// combined Actions list and the shortcuts text region with violet, the
    /// selection treatment. `focus_halo` drew its ring as a box shadow, and
    /// GPUI paints a box shadow under the whole element: on one with no
    /// opaque fill of its own the shadow showed through as a fill. Every
    /// custom focus style comes from `focus_halo` (a source check holds
    /// it), so it may only tint the element's own border; the ring outside
    /// it is painted by `focus_ring`, and the Tab harness checks a focused
    /// region or heading shows that ring.
    #[test]
    fn focus_halo_never_fills() {
        let ring = gpui::hsla(0.75, 0.6, 0.55, 1.);
        let style = focus_halo(ring)(gpui::StyleRefinement::default());
        assert!(
            style.box_shadow.as_ref().is_none_or(Vec::is_empty),
            "a shadow fills an element with no fill of its own: {:?}",
            style.box_shadow
        );
        assert!(style.background.is_none(), "{:?}", style.background);
        assert_eq!(style.border_color, Some(ring));
    }

    /// A confirmation's body scrolls between its title and footer and holds
    /// only text; the recovery action sits in the fixed footer with Cancel
    /// and Delete. With many lines at both sizes in a short window, Tab
    /// reaches all three footer actions unclipped and, while the text
    /// overflows, the body itself as one region the keys scroll (round 14:
    /// before, the keyboard could not scroll it).
    #[gpui::test]
    fn confirm_dialog_body_tab_reveals_its_recovery_action(cx: &mut TestAppContext) {
        struct Opener(FocusHandle);
        impl Render for Opener {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    Button::new("confirm-opener")
                        .label("Delete")
                        .track_focus(&self.0),
                )
            }
        }
        let (opener, visual) = root_window(cx, 520., 420., |_, cx| {
            cx.new(|cx| Opener(cx.focus_handle()))
        });
        visual.update(|window, cx| {
            let focus = opener.read(cx).0.clone();
            confirm_dialog(
                focus,
                window,
                cx,
                |_| {
                    let mut spec = ConfirmSpec::new(
                        (
                            "confirm-probe-title".into(),
                            "Delete the synthetic meeting?".into(),
                        ),
                        "confirm-probe-body",
                        "confirm-probe-footer",
                        "confirm-probe-cancel",
                        ("confirm-probe-delete".into(), "Delete".into()),
                    );
                    spec.goes = (0..12)
                        .map(|i| {
                            (
                                ElementId::from(("confirm-probe-goes", i as usize)),
                                SharedString::from(format!("Synthetic file {i} on this computer")),
                            )
                        })
                        .collect();
                    spec.recovery.push((
                        ("confirm-probe-recover".into(), "Open the folder".into()),
                        std::rc::Rc::new(|_: &mut Window, _: &mut App| {}),
                    ));
                    Some(spec)
                },
                |_, _| true,
                |_, _| true,
            );
        });
        // The recovery action sits in the fixed footer with Cancel and
        // Delete, so the scrolling body holds only text.
        let mut overflowed = false;
        for size in [
            broscribe_core::config::ReadingSize::Standard,
            broscribe_core::config::ReadingSize::Largest,
        ] {
            use_text_size(visual, size);
            let context = format!("Confirmation at {size:?}");
            overflowed |=
                assert_text_region(visual, &context, "confirm-dialog-body", "Explanation");
            assert_tab_stops(visual, &context, &["Open the folder", "Cancel", "Delete"]);
        }
        assert!(overflowed, "the explanation overflows at Largest");
    }

    /// Round 16 (focus part 6): a confirmation was 440 pixels wide at every
    /// text size, so at Largest its text had half its room, a few words to
    /// a line. It is 27.5 rem wide, as the design's dialogs, and the window
    /// keeps it inside.
    #[gpui::test]
    fn r16_a_confirmation_keeps_its_room_at_largest(cx: &mut TestAppContext) {
        struct Opener(FocusHandle);
        impl Render for Opener {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    Button::new("confirm-opener")
                        .label("Delete")
                        .track_focus(&self.0),
                )
            }
        }
        let (opener, visual) = root_window(cx, 1440., 900., |_, cx| {
            cx.new(|cx| Opener(cx.focus_handle()))
        });
        let width = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| window.draw(cx).clear(cx));
            let cancel = visual
                .debug_bounds("confirm-width-cancel")
                .expect("Cancel is drawn");
            let delete = visual
                .debug_bounds("confirm-width-delete")
                .expect("Delete is drawn");
            // The footer's buttons end at the dialog's inner edge; the
            // dialog is centred, so twice the distance from the window's
            // centre to that edge is its inner width.
            let centre = visual.update(|window, _| window.viewport_size().width / 2.);
            (cancel.right().max(delete.right()) - centre) * 2.
        };
        let mut widths = Vec::new();
        for size in [
            broscribe_core::config::ReadingSize::Standard,
            broscribe_core::config::ReadingSize::Largest,
        ] {
            use_text_size(visual, size);
            visual.update(|window, cx| {
                let focus = opener.read(cx).0.clone();
                confirm_dialog(
                    focus,
                    window,
                    cx,
                    |_| {
                        Some(ConfirmSpec::new(
                            (
                                "confirm-width-title".into(),
                                "Delete the synthetic meeting?".into(),
                            ),
                            "confirm-width-body",
                            "confirm-width-footer",
                            "confirm-width-cancel",
                            ("confirm-width-delete".into(), "Delete".into()),
                        ))
                    },
                    |_, _| true,
                    |_, _| true,
                );
            });
            visual.run_until_parked();
            widths.push(width(visual));
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
        }
        assert!(
            widths[1] > widths[0] * 1.9,
            "the dialog grows with its text: {widths:?}"
        );
    }

    /// Round 15 (K7): the refused deletion said "Nothing was deleted" and,
    /// under it, "This can't be undone." A confirmation's consequences
    /// (what goes, changes and stays, and that it can't be undone) describe
    /// its action: they show while that action is offered or under way, and
    /// never once the dialog says the action was refused (a failure, with
    /// the action unavailable or gone), in its text or in what the alert
    /// says when it opens.
    #[gpui::test]
    fn r15_a_refused_confirmation_states_no_consequences(cx: &mut TestAppContext) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum State {
            Offered,
            UnderWay,
            Refused,
            RefusedWithoutAction,
        }
        struct Opener(FocusHandle);
        impl Render for Opener {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    Button::new("confirm-opener")
                        .label("Delete")
                        .track_focus(&self.0),
                )
            }
        }
        let state = std::rc::Rc::new(std::cell::Cell::new(State::Offered));
        let (opener, visual) = root_window(cx, 960., 720., |_, cx| {
            cx.new(|cx| Opener(cx.focus_handle()))
        });
        let shown = state.clone();
        visual.update(|window, cx| {
            let focus = opener.read(cx).0.clone();
            confirm_dialog(
                focus,
                window,
                cx,
                move |_| {
                    let mut spec = ConfirmSpec::new(
                        confirm_line("refusal-probe-title", "Delete the synthetic meeting?"),
                        "refusal-probe-body",
                        "refusal-probe-footer",
                        "refusal-probe-cancel",
                        confirm_line("refusal-probe-delete", "Delete meeting"),
                    );
                    spec.goes = vec![confirm_line("refusal-probe-goes", "Removes 1 recording.")];
                    spec.stays = vec![confirm_line("refusal-probe-stays", "The people stay.")];
                    match shown.get() {
                        State::Offered => {}
                        State::UnderWay => {
                            spec.action_enabled = false;
                            spec.status = Some((
                                confirm_line("refusal-probe-status", "Deleting the meeting…"),
                                StatusKind::Pending,
                            ));
                        }
                        State::Refused | State::RefusedWithoutAction => {
                            spec.title.1 = "Nothing was deleted".into();
                            spec.action_enabled = false;
                            spec.action_visible = shown.get() == State::Refused;
                            spec.status = Some((
                                confirm_line(
                                    "refusal-probe-status",
                                    "A synthetic record could not be read.",
                                ),
                                StatusKind::Failed,
                            ));
                        }
                    }
                    Some(spec)
                },
                |_, _| true,
                |_, _| true,
            );
        });
        for case in [
            State::Offered,
            State::UnderWay,
            State::Refused,
            State::RefusedWithoutAction,
        ] {
            state.set(case);
            visual.update(|window, _| window.refresh());
            dialog_gate::draw(visual);
            let (texts, description) = visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let alert = tree
                    .nodes
                    .iter()
                    .find(|node| node.role == "AlertDialog")
                    .expect("the confirmation is open");
                // What the dialog says: its lines and headings.
                let texts: Vec<String> = tree
                    .nodes
                    .iter()
                    .filter(|node| matches!(node.role.as_str(), "Label" | "Heading"))
                    .map(|node| node.name.clone())
                    .collect();
                (texts, alert.description.clone())
            });
            let offered = matches!(case, State::Offered | State::UnderWay);
            for consequence in [
                "This can't be undone.",
                "What goes",
                "Removes 1 recording.",
                "What stays",
            ] {
                assert_eq!(
                    texts.iter().any(|text| text == consequence),
                    offered,
                    "{case:?}: {consequence:?} shown: {texts:?}"
                );
            }
            assert_eq!(
                description.contains("This can't be undone."),
                offered,
                "{case:?}: the alert's description {description:?}"
            );
            assert_eq!(
                description.contains("Removes 1 recording."),
                offered,
                "{case:?}: the alert's description {description:?}"
            );
        }
    }

    /// A primary action is violet; disabled, it is muted (not a faded
    /// violet) and keeps the same full focus ring an enabled one has.
    #[gpui::test]
    fn a_disabled_primary_is_muted_and_keeps_its_focus_ring(cx: &mut TestAppContext) {
        struct Probe(FocusHandle, bool);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().p_8().child(
                    disable_action(
                        primary(Button::new("probe").label("Save"), self.1, cx)
                            .track_focus(&self.0),
                        self.1,
                        cx,
                    )
                    .debug_selector(|| "probe".into()),
                )
            }
        }
        cx.update(crate::ui::theme::init);
        let mut rings = Vec::new();
        for disabled in [false, true] {
            let (view, visual) = cx.add_window_view(|_, cx| Probe(cx.focus_handle(), disabled));
            // GPUI Kit shows a button's ring only after keyboard input.
            visual.simulate_keystrokes("tab");
            visual.update(|window, cx| {
                let focus = view.read(cx).0.clone();
                window.focus(&focus, cx);
                window.draw(cx).clear(cx);
            });
            let bounds = visual.debug_bounds("probe").unwrap();
            visual.update(|window, cx| {
                let theme = cx.theme();
                let scale = window.scale_factor();
                let quads = window.painted_quads();
                let fill = quads
                    .iter()
                    .find(|quad| quad.bounds == bounds.scale(scale))
                    .map(|quad| quad.background)
                    .unwrap();
                let expected: gpui::Background = if disabled {
                    theme.muted.into()
                } else {
                    theme.tokens.button_primary.into()
                };
                assert_eq!(fill, expected, "disabled: {disabled}");
                assert!(
                    !quads.iter().any(|quad| {
                        quad.background == theme.tokens.button_primary.opacity(0.15).into()
                    }),
                    "no pastel violet"
                );
                rings.push(
                    quads
                        .iter()
                        .filter(|quad| {
                            quad.bounds != bounds.scale(scale)
                                && quad.bounds.intersects(&bounds.scale(scale))
                                && quad.border_color.h == theme.ring.h
                        })
                        .map(|quad| (quad.border_color, quad.border_widths.top))
                        .collect::<Vec<_>>(),
                );
            });
        }
        assert!(!rings[0].is_empty());
        assert_eq!(rings[0], rings[1]);
    }

    /// Named by you is teal with a check, a suggestion dashed on no fill,
    /// an attention badge (Unresolved) on the warning-soft fill.
    #[gpui::test]
    fn badges_take_their_state_roles(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            let colours = brand(cx);
            let theme = cx.theme();
            let mut strong = badge(BadgeTone::Strong, "Named by you", cx);
            let style = strong.style();
            assert_eq!(style.background, Some(colours.success_soft.into()));
            assert_eq!(style.border_color, Some(colours.success_border));
            assert_eq!(style.text.color, Some(colours.success));
            let mut suggested = badge(BadgeTone::Suggested, "Suggested", cx);
            let style = suggested.style();
            assert_eq!(style.background, Some(gpui::transparent_black().into()));
            assert_eq!(style.border_color, Some(gpui::transparent_black()));
            assert_eq!(style.text.color, Some(theme.foreground));
            let mut unresolved = badge(BadgeTone::Attention, "Unresolved", cx);
            let style = unresolved.style();
            assert_eq!(style.background, Some(colours.warning_soft.into()));
            assert_eq!(style.text.color, Some(theme.warning));
            let mut count = count_badge(3, cx);
            let style = count.style();
            assert_eq!(style.background, Some(colours.badge.into()));
            assert_eq!(style.text.color, Some(colours.badge_foreground));
            assert_eq!(style.text.font_weight, Some(FontWeight::SEMIBOLD));
            assert_eq!(
                banner_colours(StatusKind::Failed, cx),
                (colours.danger_soft, colours.danger_border)
            );
            assert_eq!(
                banner_colours(StatusKind::Pending, cx),
                (theme.muted, theme.muted)
            );
        });
    }

    /// A selected row has a violet bar on its leading edge; what an AI
    /// wrote has a violet rule; the record dot is red on a secondary
    /// button, the label colour on a primary one, and muted when disabled.
    #[gpui::test]
    fn selection_ai_results_and_the_record_dot_use_their_roles(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .w(px(400.))
                    .child(
                        list_row("row", true, false, cx)
                            .debug_selector(|| "row".into())
                            .child("Selected"),
                    )
                    .child(as_ai_result(div().child("Summary"), cx))
                    .child(
                        div()
                            .debug_selector(|| "secondary".into())
                            .child(record_dot(false, false, cx)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "on-primary".into())
                            .child(record_dot(true, false, cx)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "disabled-secondary".into())
                            .child(record_dot(false, true, cx)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "disabled-primary".into())
                            .child(record_dot(true, true, cx)),
                    )
            }
        }
        cx.update(crate::ui::theme::init);
        let (_, visual) = cx.add_window_view(|_, _| Probe);
        visual.update(|window, cx| window.draw(cx).clear(cx));
        let row = visual.debug_bounds("row").unwrap();
        let rule = visual.debug_bounds("ai-rule").unwrap();
        let dots = [
            "secondary",
            "on-primary",
            "disabled-secondary",
            "disabled-primary",
        ]
        .map(|id| visual.debug_bounds(id).unwrap());
        visual.update(|window, cx| {
            let colours = brand(cx);
            let theme = cx.theme();
            let scale = window.scale_factor();
            let quads = window.painted_quads();
            assert!(quads.iter().any(|quad| {
                quad.background == colours.primary.into()
                    && quad.bounds.size.width == px(3.).scale(scale)
                    && quad.bounds.origin.x == row.origin.x.scale(scale)
            }));
            assert!(quads.iter().any(|quad| {
                quad.background == theme.list_active.into() && quad.bounds == row.scale(scale)
            }));
            assert!(quads.iter().any(|quad| {
                quad.bounds == rule.scale(scale) && quad.background == colours.ai_border.into()
            }));
            for (parent, colour) in dots.iter().zip([
                colours.recording,
                theme.primary_foreground,
                theme.muted_foreground,
                theme.muted_foreground,
            ]) {
                assert!(quads.iter().any(|quad| {
                    quad.bounds.intersects(&parent.scale(scale)) && quad.background == colour.into()
                }));
            }
        });
    }

    /// A known person is a disc in their hue with on-person initials, Me a
    /// slate disc, and anyone unconfirmed a dashed ring in foreground ink.
    #[gpui::test]
    fn discs_follow_who_they_stand_for(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            let colours = brand(cx);
            assert_eq!(
                disc_style(&Disc::Person(3), cx),
                (Some(colours.person_hue(3)), colours.on_person, false)
            );
            assert_eq!(
                disc_style(&Disc::Me, cx),
                (Some(colours.me), colours.on_person, false)
            );
            for unconfirmed in [Disc::Suggested, Disc::Voice(Some("A".into()))] {
                assert_eq!(
                    disc_style(&unconfirmed, cx),
                    (None, cx.theme().foreground, true)
                );
            }
            let mut me = broscribe_core::schema::Person::new(
                broscribe_core::PersonId::parse("p-a1a1a1").unwrap(),
                "Synthetic Me",
            );
            me.is_self = true;
            assert_eq!(Disc::for_person(Some(&me)), Disc::Me);
            me.is_self = false;
            me.hue = Some(5);
            assert_eq!(Disc::for_person(Some(&me)), Disc::Person(5));
            assert_eq!(Disc::for_person(None), Disc::Voice(None));
        });
    }
    use crate::ui::{a11y_name, spoken_log};

    /// A fact row in a container `width` rem wide.
    struct FactProbe {
        width: f32,
        value: &'static str,
    }

    impl Render for FactProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().w(rems(self.width)).child(fact_row(
                "probe-fact",
                "Library folder",
                self.value,
                cx,
            ))
        }
    }

    #[gpui::test]
    fn rows_fields_sections_and_empty_states_keep_their_layout_and_labels(cx: &mut TestAppContext) {
        const TITLE: &str =
            "A long synthetic meeting title that does not fit between the time and duration";
        struct Probe;
        impl gpui::Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack()
                    .w(rems(22.))
                    .child(
                        list_row("sample-row", true, true, cx)
                            .role(Role::ListItem)
                            .aria_label("Synthetic meeting")
                            .debug_selector(|| "entry".into())
                            .tooltip(title_tooltip(TITLE))
                            .child(row_leading(
                                rems(3.),
                                div().debug_selector(|| "leading".into()).child("12:00"),
                            ))
                            .child(row_body(TITLE, Some("Synthetic facts"), true, cx))
                            .child(row_trailing(
                                div()
                                    .w(rems(3.5))
                                    .debug_selector(|| "trailing".into())
                                    .child("1 min"),
                            )),
                    )
                    .child(
                        section(
                            "sample-section",
                            "Options",
                            false,
                            field(
                                "sample-label",
                                "Meeting language",
                                Some(("sample-help".into(), "Choose a language.".into())),
                                |label| {
                                    Button::new("sample-control")
                                        .label("Choose")
                                        .accessibility_label(label)
                                },
                                cx,
                            ),
                        )
                        .debug_selector(|| "section".into()),
                    )
                    .child(empty_state(
                        "sample-empty",
                        "No meetings yet",
                        super::super::text_line(
                            "sample-empty-body",
                            Role::Status,
                            "Record a meeting.",
                        ),
                        false,
                        Some(Button::new("empty-primary").label("Record")),
                        Some(Button::new("empty-secondary").label("Import")),
                        cx,
                    ))
            }
        }
        cx.update(crate::ui::theme::init);
        let clock = cx.executor().clone();
        let (_, v) = cx.add_window_view(|_, _| Probe);
        for rem in [16., 20.] {
            v.update(|window, cx| {
                window.set_rem_size(px(rem));
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("sample-control")),
                    ("Button", "Meeting language")
                );
                assert_eq!(
                    tree.read(tree.find("sample-help")),
                    ("Label", "Choose a language.")
                );
                assert_eq!(
                    tree.read(tree.find("sample-empty")),
                    ("Heading", "No meetings yet")
                );
                assert_eq!(
                    tree.read(tree.find("sample-empty-body")),
                    ("Status", "Record a meeting.")
                );
                assert_eq!(tree.read(tree.find("empty-primary")), ("Button", "Record"));
                assert_eq!(
                    tree.read(tree.find("empty-secondary")),
                    ("Button", "Import")
                );
                assert_eq!(
                    tree.nodes
                        .iter()
                        .filter(|node| node.role == "Button")
                        .count(),
                    3
                );
                let json: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                assert!(json["nodes"].as_object().unwrap().values().any(|node| {
                    node["aria"]["label"] == "Synthetic meeting" && node["aria"]["selected"] == true
                }));
            });
            let leading = v.debug_bounds("leading").unwrap();
            let trailing = v.debug_bounds("trailing").unwrap();
            let entry = v.debug_bounds("entry").unwrap();
            assert_eq!(leading.size.width, px(rem * 3.));
            assert_eq!(trailing.size.width, px(rem * 3.5));
            assert!(entry.size.height >= px(rem * 3.5));
            let section = v.debug_bounds("section").unwrap();
            assert_eq!(section.top() - entry.bottom(), px(rem * 2.));
        }
        let center = v.debug_bounds("entry").unwrap().center();
        v.simulate_mouse_move(center, None, gpui::Modifiers::none());
        v.run_until_parked();
        clock.advance_clock(Duration::from_secs(1));
        v.run_until_parked();
        v.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes.iter().any(|node| node.role == "Tooltip"),
                "{tree:?}"
            );
        });
    }

    #[gpui::test]
    fn visor_mouth_clears_the_eyes_even_at_double_text_size(cx: &mut TestAppContext) {
        struct FaceProbe(Face, f32, bool);
        impl Render for FaceProbe {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                window.set_rem_size(px(self.1));
                if self.2 {
                    visor_shell(cx).child(compact_visor_face(self.0, cx))
                } else {
                    visor(self.0, cx)
                }
            }
        }
        cx.update(gpui::init);
        for compact in [false, true] {
            for face in [Face::Working, Face::Attention, Face::Failed] {
                for rem in [16., 32.] {
                    let window = cx.add_window(|_, _| FaceProbe(face, rem, compact));
                    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
                    dialog_gate::draw(&mut visual);
                    let eye = visual.debug_bounds("visor-eye").unwrap();
                    let mouth = visual.debug_bounds("visor-mouth").unwrap();
                    let glyph = visual.debug_bounds("visor-mouth-glyph").unwrap();
                    assert!(
                        eye.bottom() < mouth.top(),
                        "{face:?} (compact={compact}) at {rem}"
                    );
                    assert!(
                        glyph.top() >= mouth.top() && glyph.bottom() <= mouth.bottom(),
                        "{face:?} (compact={compact}) at {rem}: {glyph:?} in {mouth:?}"
                    );
                }
            }
        }
    }

    #[gpui::test]
    fn bro_logo_falls_back_below_24px_while_status_faces_render_at_20px(cx: &mut TestAppContext) {
        const STATUS_SELECTORS: [&str; 8] = [
            "status-20-0",
            "status-20-1",
            "status-20-2",
            "status-20-3",
            "status-20-4",
            "status-20-5",
            "status-20-6",
            "status-20-7",
        ];
        struct SmallLogoProbe;
        impl Render for SmallLogoProbe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack().w(px(120.)).child(
                    div()
                        .debug_selector(|| "logo-23".into())
                        .child(bro_logo(px(23.), cx)),
                )
            }
        }
        struct FacesProbe;
        impl Render for FacesProbe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let faces = [
                    Face::Ready,
                    Face::Recording,
                    Face::Dictating,
                    Face::Paused,
                    Face::Working,
                    Face::Saved,
                    Face::Failed,
                    Face::Sleep,
                ];
                let mut root = stack()
                    .w(px(640.))
                    .child(
                        div()
                            .debug_selector(|| "logo-24".into())
                            .child(bro_logo(px(24.), cx)),
                    )
                    .child(
                        bro_face(Face::Recording, px(40.), false, cx)
                            .debug_selector(|| "untiled-40".into()),
                    )
                    .child(
                        bro_face(Face::Saved, px(30.), false, cx)
                            .debug_selector(|| "untiled-30".into()),
                    );
                for (i, face) in faces.into_iter().enumerate() {
                    let selector = STATUS_SELECTORS[i];
                    root = root.child(
                        bro_face(face, px(20.), true, cx).debug_selector(move || selector.into()),
                    );
                }
                root
            }
        }
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            gpui::component::Theme::change(gpui::component::ThemeMode::Light, None, cx);
        });
        for dark in [false, true] {
            cx.update(|cx| {
                let mode = if dark {
                    gpui::component::ThemeMode::Dark
                } else {
                    gpui::component::ThemeMode::Light
                };
                gpui::component::Theme::change(mode, None, cx);
            });
            let (_, small_visual) = cx.add_window_view(|_, _| SmallLogoProbe);
            dialog_gate::draw(small_visual);
            assert_eq!(
                small_visual.debug_bounds("logo-23").unwrap().size,
                gpui::size(px(23.), px(23.))
            );
            assert!(
                small_visual.debug_bounds("bro-waveform").is_some(),
                "23 px logo must fall back to the waveform"
            );
            assert!(
                small_visual.debug_bounds("bro-eye").is_none(),
                "23 px logo must not draw eyes"
            );

            let (_, faces_visual) = cx.add_window_view(|_, _| FacesProbe);
            dialog_gate::draw(faces_visual);
            assert_eq!(
                faces_visual.debug_bounds("logo-24").unwrap().size,
                gpui::size(px(24.), px(24.))
            );
            assert!(
                faces_visual.debug_bounds("bro-waveform").is_none(),
                "24 px logo and 20 px status faces must never fall back to the waveform"
            );
            assert!(
                faces_visual.debug_bounds("bro-eye").is_some(),
                "24 px logo and 20 px status faces must draw the face eyes"
            );
            let untiled_40 = faces_visual.debug_bounds("untiled-40").unwrap().size;
            assert_eq!(untiled_40.width, px(40.));
            assert!((f32::from(untiled_40.height) - (40. * 36. / 44.)).abs() < 0.25);
            let untiled_30 = faces_visual.debug_bounds("untiled-30").unwrap().size;
            assert_eq!(untiled_30.width, px(30.));
            assert!((f32::from(untiled_30.height) - (30. * 36. / 44.)).abs() < 0.25);
            for selector in STATUS_SELECTORS {
                let b = faces_visual.debug_bounds(selector).unwrap();
                assert_eq!(b.size, gpui::size(px(20.), px(20.)));
            }
        }
    }

    #[gpui::test]
    fn k03_every_state_badge_and_status_line_has_distinct_non_colour_cue(cx: &mut TestAppContext) {
        use gpui::AssetSource as _;
        use std::collections::BTreeSet;

        let kinds = [
            StatusKind::Info,
            StatusKind::Pending,
            StatusKind::Done,
            StatusKind::Attention,
            StatusKind::Failed,
            StatusKind::Paused,
        ];
        let paths: BTreeSet<&'static str> = kinds.iter().map(|k| k.glyph_path()).collect();
        assert_eq!(
            paths.len(),
            kinds.len(),
            "each StatusKind must have a distinct glyph"
        );
        for path in paths {
            assert!(
                assets::Assets.load(path).unwrap().is_some(),
                "missing glyph asset {path}"
            );
        }

        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack()
                    .w(rems(24.))
                    .child(status_line("k03-done", StatusKind::Done, "Saved", cx))
                    .child(status_line(
                        "k03-attn",
                        StatusKind::Attention,
                        "Needs review",
                        cx,
                    ))
                    .child(status_line("k03-fail", StatusKind::Failed, "Failed", cx))
                    .child(visor_status(
                        "k03-visor-rec",
                        Face::Recording,
                        None,
                        None,
                        [],
                        cx,
                    ))
                    .child(visor_status(
                        "k03-visor-fail",
                        Face::Failed,
                        None,
                        None,
                        [],
                        cx,
                    ))
                    .child(visor_status(
                        "k03-visor-sleep",
                        Face::Sleep,
                        None,
                        None,
                        [],
                        cx,
                    ))
                    .child(
                        state_badge("k03-badge-strong", BadgeTone::Strong, "Named by you", cx)
                            .debug_selector(|| "k03-badge-strong".into()),
                    )
                    .child(
                        state_badge(
                            "k03-badge-attention",
                            BadgeTone::Attention,
                            "Needs review badge",
                            cx,
                        )
                        .debug_selector(|| "k03-badge-attention".into()),
                    )
                    .child(
                        state_badge(
                            "k03-badge-unresolved",
                            BadgeTone::Unresolved,
                            "Unresolved speaker",
                            cx,
                        )
                        .debug_selector(|| "k03-badge-unresolved".into()),
                    )
            }
        }
        cx.update(crate::ui::theme::init);
        let (_, visual) = cx.add_window_view(|_, _| Probe);
        let tree: serde_json::Value = visual.update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            serde_json::from_str(
                &window
                    .debug_a11y_tree_json()
                    .expect("a11y tree built in tests"),
            )
            .unwrap()
        });
        let nodes = tree["nodes"].as_object().expect("a11y nodes map");
        for (name, role) in [
            ("Saved", "Status"),
            ("Needs review", "Status"),
            ("Failed", "Alert"),
            ("Recording", "Status"),
            ("Recording failed", "Alert"),
            ("Not recording", "Status"),
            ("Named by you", "Label"),
            ("Needs review badge", "Label"),
            ("Unresolved speaker", "Label"),
        ] {
            let field = if role == "Label" { "value" } else { "label" };
            assert!(
                nodes.values().any(|node| {
                    node["aria"][field].as_str() == Some(name)
                        && node["aria"]["role"].as_str() == Some(role)
                }),
                "missing non-colour K03 accessible node {name:?} ({role:?})"
            );
        }
        for (outer, inner) in [
            ("k03-badge-strong", "badge-glyph-strong"),
            ("k03-badge-attention", "badge-glyph-attention"),
            ("k03-badge-unresolved", "badge-dashed-edge"),
        ] {
            let outer_b = visual.debug_bounds(outer).expect(outer);
            let inner_b = visual.debug_bounds(inner).expect(inner);
            assert!(
                inner_b.left() >= outer_b.left()
                    && inner_b.right() <= outer_b.right()
                    && inner_b.top() >= outer_b.top()
                    && inner_b.bottom() <= outer_b.bottom()
                    && inner_b.size.width > px(0.)
                    && inner_b.size.height > px(0.),
                "expected {inner} {inner_b:?} rendered inside {outer} {outer_b:?}"
            );
        }
    }

    #[gpui::test]
    fn the_mascot_sizes_and_card_and_badge_surfaces_are_painted(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack()
                    .w(rems(24.))
                    .child(
                        card("card", cx)
                            .debug_selector(|| "card".into())
                            .child(super::super::heading("section-title", "Selected speaker")),
                    )
                    .child(
                        div().bg(cx.theme().list_active).child(
                            badge(BadgeTone::Strong, "Confirmed", cx)
                                .debug_selector(|| "strong-badge".into()),
                        ),
                    )
                    .child(mascot(assets::MASCOT_IDLE, EMPTY_MASCOT_SIZE))
                    .child(mascot(assets::TILE_HERO, ABOUT_TILE_SIZE))
            }
        }
        cx.update(crate::ui::theme::init);
        let (_, visual) = cx.add_window_view(|_, _| Probe);
        visual.update(|window, cx| {
            window.set_rem_size(px(16.));
            window.draw(cx).clear(cx);
        });
        let card_bounds = visual.debug_bounds("card").unwrap();
        let badge_bounds = visual.debug_bounds("strong-badge").unwrap();
        assert_eq!(
            visual.debug_bounds(assets::MASCOT_IDLE).unwrap().size,
            gpui::size(px(128.), px(128.))
        );
        assert_eq!(
            visual.debug_bounds(assets::TILE_HERO).unwrap().size,
            gpui::size(px(64.), px(64.))
        );
        visual.update(|window, cx| {
            let theme = cx.theme();
            let scale = window.scale_factor();
            let quads = window.painted_quads();
            assert!(
                quads
                    .iter()
                    .any(|quad| quad.bounds == card_bounds.scale(scale)
                        && quad.border_color == theme.border
                        && quad.corner_radii.top_left
                            == super::super::brand::RADIUS_CARD.scale(scale))
            );
            assert!(
                quads
                    .iter()
                    .any(|quad| quad.bounds == card_bounds.scale(scale)
                        && quad.background == brand(cx).card.into())
            );
            // Named by you is done teal (success-soft), not ink on paper.
            let colours = brand(cx);
            assert!(
                quads
                    .iter()
                    .any(|quad| quad.bounds == badge_bounds.scale(scale)
                        && quad.background == colours.success_soft.into())
            );
            assert!(
                quads
                    .iter()
                    .any(|quad| quad.bounds == badge_bounds.scale(scale)
                        && quad.border_color == colours.success_border)
            );
        });
    }

    #[test]
    fn review_rows_have_no_outer_bordered_frame() {
        let source = include_str!("../views/review/render/list.rs");
        let list = source
            .split_once("let list = div()")
            .unwrap()
            .1
            .split_once(".children(content)")
            .unwrap()
            .0;
        assert!(!list.contains(".border_"));
        assert!(include_str!("../views/review/render/row.rs").contains("kit::selected_row("));
    }

    /// SYS-40: one `Label` node named "label: value" (its parts write none),
    /// "None" for an empty value, and the label beside the value from 32 rem
    /// of width, above it below that.
    #[gpui::test]
    fn a_fact_row_is_one_label_node_and_stacks_below_32_rem(cx: &mut TestAppContext) {
        cx.update(gpui::init);
        let (row, named) = spoken_log::while_building(|| {
            cx.update(|cx| fact_row("probe-fact", "Library folder", "/ux/TEST-library", cx))
        });
        let expected = (
            "probe-fact".to_owned(),
            Role::Label,
            "Library folder: /ux/TEST-library".to_owned(),
        );
        assert_eq!(named, std::slice::from_ref(&expected));
        assert_eq!(a11y_name(&row), Some(expected));
        let (_, empty) = spoken_log::while_building(|| {
            cx.update(|cx| fact_row_mono("probe-empty", "Other names", "  ", cx))
        });
        assert_eq!(
            empty,
            [(
                "probe-empty".to_owned(),
                Role::Label,
                "Other names: None".to_owned()
            )]
        );

        let place = |width: f32, cx: &mut TestAppContext| {
            let window = cx.add_window(move |_, _| FactProbe {
                width,
                value: "/ux/TEST-library",
            });
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
            vcx.run_until_parked();
            (
                vcx.debug_bounds("probe-fact-label")
                    .expect("the label is drawn"),
                vcx.debug_bounds("probe-fact-value")
                    .expect("the value is drawn"),
            )
        };
        let rem = 16.;
        let (label, value) = place(40., cx);
        assert_eq!(label.size.width, px(FACT_LABEL_REMS * rem));
        assert_eq!(value.left(), label.right(), "beside: {label:?} {value:?}");
        assert_eq!(value.top(), label.top());
        let (label, value) = place(32., cx);
        assert_eq!(
            value.left(),
            label.right(),
            "32 rem fits: {label:?} {value:?}"
        );
        let (label, value) = place(31.5, cx);
        assert_eq!(value.left(), label.left(), "stacked: {label:?} {value:?}");
        assert!(value.top() >= label.bottom(), "{label:?} {value:?}");
        assert_eq!(value.size.width, px(31.5 * rem));
    }

    /// AccessKit counts places from 0; its Linux and Windows adapters add 1. The
    /// toolkit's `set_position` counts from 1.
    #[gpui::test]
    fn choices_are_placed_from_zero(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let group = |id: &'static str| {
                    (0..3usize).fold(ChoiceGroup::new(stack(), id, "Size"), |group, index| {
                        let id = (id, index);
                        group.option(radio_option(
                            id,
                            "Option",
                            index == 0,
                            true,
                            cx,
                            |_, _, _| {},
                        ))
                    })
                };
                stack()
                    .child(group("choices"))
                    .child(group("segments").segmented())
            }
        }
        cx.update(crate::ui::theme::init);
        let (_, visual) = cx.add_window_view(|_, _| Probe);
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        tree.assert_set("choices", 3, None);
        tree.assert_set("segments", 3, None);
    }

    #[gpui::test]
    fn radio_arrows_wrap_skip_disabled_and_focus_the_activated_option(cx: &mut TestAppContext) {
        struct Probe {
            selected: usize,
            changes: Vec<usize>,
            first: FocusHandle,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mut group = ChoiceGroup::new(stack(), "choice-probe", "Recording file");
                for (index, label) in ["Copy", "Move", "Keep in place"].into_iter().enumerate() {
                    let option = radio_option(
                        ("pick", index),
                        label,
                        self.selected == index,
                        index != 1,
                        cx,
                        move |this, _, cx| {
                            this.selected = index;
                            this.changes.push(index);
                            cx.notify();
                        },
                    );
                    group = group.option(if index == 0 {
                        option.track_focus(&self.first)
                    } else {
                        option
                    });
                }
                stack()
                    .child(group)
                    .child(Button::new("after-choice").label("After choice"))
            }
        }
        cx.update(crate::ui::theme::init);
        let (probe, visual) = cx.add_window_view(|_, cx| Probe {
            selected: 0,
            changes: Vec::new(),
            first: cx.focus_handle(),
        });
        let first = probe.read_with(visual, |probe, _| probe.first.clone());
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            first.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        let check = |visual: &mut gpui::VisualTestContext, selected, expected: &[usize]| {
            assert_eq!(
                probe.read_with(visual, |probe, _| probe.changes.clone()),
                expected
            );
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                let nodes = gpui::base::test_support::snapshots(window);
                assert_eq!(
                    nodes
                        .iter()
                        .filter(|node| node.role() == Some(Role::RadioButton)
                            && node.checked() == Some(true))
                        .count(),
                    1
                );
                let node = nodes
                    .iter()
                    .find(|node| node.label() == Some(selected))
                    .unwrap();
                assert_eq!(node.checked(), Some(true));
                assert_eq!(node.focused(), Some(true));
            });
        };
        visual.simulate_keystrokes("left");
        check(visual, "Keep in place", &[2]);
        visual.simulate_keystrokes("right");
        check(visual, "Copy", &[2, 0]);
        visual.update(|window, cx| window.focus_next(cx));
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            let nodes = gpui::base::test_support::snapshots(window);
            assert_eq!(
                nodes
                    .iter()
                    .find(|node| node.label() == Some("After choice"))
                    .unwrap()
                    .focused(),
                Some(true)
            );
        });
    }

    #[gpui::test]
    fn checkbox_activation_updates_the_checked_state(cx: &mut TestAppContext) {
        use crate::ui::kit::Checkbox;
        struct Probe(bool);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                Checkbox::new("keep-example")
                    .label("Keep as a meeting")
                    .checked(self.0)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.0 = *checked;
                        cx.notify();
                    }))
            }
        }
        cx.update(crate::ui::theme::init);
        let (_, visual) = cx.add_window_view(|_, _| Probe(false));
        let check = |visual: &mut gpui::VisualTestContext, checked| {
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                let nodes = gpui::base::test_support::snapshots(window);
                let checkbox = nodes
                    .iter()
                    .find(|node| {
                        node.role() == Some(Role::CheckBox)
                            && node.label() == Some("Keep as a meeting")
                    })
                    .unwrap();
                assert_eq!(checkbox.checked(), Some(checked));
                checkbox.bounds().center()
            })
        };
        let center = check(visual, false);
        visual.simulate_click(center, Default::default());
        check(visual, true);
    }

    #[test]
    fn the_meter_covers_sixty_decibels() {
        assert_eq!(meter_fraction(-90.0), 0.0);
        assert_eq!(meter_fraction(-60.0), 0.0);
        assert_eq!(meter_fraction(-30.0), 0.5);
        assert_eq!(meter_fraction(0.0), 1.0);
        assert_eq!(meter_fraction(6.0), 1.0);
    }

    #[test]
    fn only_a_failure_is_an_alert() {
        for kind in [
            StatusKind::Info,
            StatusKind::Pending,
            StatusKind::Done,
            StatusKind::Attention,
            StatusKind::Paused,
        ] {
            assert_eq!(kind.role(), Role::Status);
        }
        assert_eq!(StatusKind::Failed.role(), Role::Alert);
    }

    #[gpui::test]
    fn status_glyphs_live_roles_and_banner_fills_match_their_kind(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let kinds = [
                    StatusKind::Info,
                    StatusKind::Pending,
                    StatusKind::Done,
                    StatusKind::Attention,
                    StatusKind::Failed,
                    StatusKind::Paused,
                ];
                stack()
                    .children(kinds.into_iter().enumerate().map(|(index, kind)| {
                        status_line(("status", index), kind, format!("Synthetic {kind:?}"), cx)
                    }))
                    .child(status_line_role(
                        "interrupting",
                        StatusKind::Attention,
                        Role::Alert,
                        "Disk space is low",
                        cx,
                    ))
                    .child(banner(
                        "notice",
                        StatusKind::Attention,
                        Role::Status,
                        "Synthetic notice",
                        cx,
                    ))
                    .child(banner(
                        "tip",
                        StatusKind::Info,
                        Role::Note,
                        "Synthetic tip",
                        cx,
                    ))
            }
        }
        // Each state has its own shape, never only its colour: failed is a
        // circle with ×, attention a triangle with !, done a check, pending
        // a dashed circle.
        {
            use gpui::AssetSource as _;
            let kinds = [
                StatusKind::Info,
                StatusKind::Pending,
                StatusKind::Done,
                StatusKind::Attention,
                StatusKind::Failed,
                StatusKind::Paused,
            ];
            let drawings: Vec<_> = kinds
                .iter()
                .map(|kind| {
                    crate::ui::assets::Assets
                        .load(kind.glyph_path())
                        .unwrap()
                        .unwrap_or_else(|| panic!("{kind:?} has no glyph"))
                })
                .collect();
            for (a, first) in kinds.iter().zip(&drawings) {
                for (b, second) in kinds.iter().zip(&drawings) {
                    if a != b {
                        assert_ne!(first, second, "{a:?} and {b:?} draw the same glyph");
                    }
                }
            }
            assert_eq!(StatusKind::Attention.glyph_path(), assets::STATUS_ATTENTION);
            assert_eq!(StatusKind::Failed.glyph_path(), assets::STATUS_FAILED);
        }
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe);
        cx.update_window(window.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            for index in 0..6 {
                let id = format!("status-{index}");
                let kind = ["Info", "Pending", "Done", "Attention", "Failed", "Paused"][index];
                let role = if kind == "Failed" { "Alert" } else { "Status" };
                assert_eq!(
                    tree.read(tree.find(&id)),
                    (role, format!("Synthetic {kind}").as_str())
                );
            }
            assert_eq!(
                tree.read(tree.find("interrupting")),
                ("Alert", "Disk space is low")
            );
            assert_eq!(tree.read(tree.find("tip")), ("Note", "Synthetic tip"));
            // Banners sit on their state's soft fill with its edge, never
            // on the full-strength state colour.
            let quads = window.painted_quads();
            let theme = cx.theme();
            let colours = brand(cx);
            for (fill, edge) in [
                (colours.warning_soft, colours.warning_border),
                (colours.info_soft, colours.info_border),
            ] {
                assert!(quads.iter().any(|quad| quad.background == fill.into()));
                assert!(quads.iter().any(|quad| quad.border_color == edge));
            }
            assert!(!quads.iter().any(|quad| {
                quad.background == theme.warning.into() || quad.background == theme.danger.into()
            }));
        })
        .unwrap();
    }

    #[gpui::test]
    fn a_long_banner_wraps_beside_its_action_in_a_narrow_window_at_largest(
        cx: &mut TestAppContext,
    ) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(
                    banner("tip", StatusKind::Info, Role::Note, crate::ui::TRAY_TIP, cx).child(
                        crate::ui::kit::Button::new("tip-dismiss")
                            .label("Dismiss")
                            .ghost(),
                    ),
                )
            }
        }
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(gpui::px(480.), gpui::px(600.)));
        // No component Root maps Text size to the rem here: use the
        // Largest (200 %) rem directly.
        visual.update(|window, _| window.set_rem_size(gpui::px(32.)));
        dialog_gate::draw(&mut visual);
        visual.update(|window, _| {
            let width = window.viewport_size().width;
            let nodes = gpui::base::test_support::snapshots(window);
            let tip = nodes
                .iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == "tip")
                })
                .expect("the banner text was laid out")
                .bounds();
            let dismiss = nodes
                .iter()
                .find(|node| node.label() == Some("Dismiss"))
                .expect("the banner action was laid out")
                .bounds();
            assert!(tip.right() <= width, "{tip:?} in {width:?}");
            assert!(dismiss.right() <= width, "{dismiss:?} in {width:?}");
        });
    }

    #[gpui::test]
    fn retry_reloads_only_its_list_and_replaces_failure_with_pending(cx: &mut TestAppContext) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Load {
            Failed,
            Pending,
            Done,
        }

        struct Probe([Load; 2]);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack().children(["models", "microphones"].into_iter().enumerate().map(
                    |(index, id)| {
                        match self.0[index] {
                            Load::Failed => retry_line(
                                id,
                                format!("Couldn't load {id}."),
                                cx,
                                move |this, _, cx| {
                                    this.0[index] = Load::Pending;
                                    cx.notify();
                                },
                            )
                            .into_any_element(),
                            Load::Pending => status_line(
                                id,
                                StatusKind::Pending,
                                format!("Looking for {id}…"),
                                cx,
                            )
                            .into_any_element(),
                            Load::Done => {
                                status_line(id, StatusKind::Done, format!("Loaded {id}."), cx)
                                    .into_any_element()
                            }
                        }
                    },
                ))
            }
        }
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe([Load::Failed; 2]));
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        dialog_gate::click(vcx, "models-retry", Role::Button);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("models")),
                ("Status", "Looking for models…")
            );
            assert!(tree.all("models-retry").is_empty());
            assert_eq!(
                tree.read(tree.find("microphones")),
                ("Alert", "Couldn't load microphones.")
            );
        });
        window
            .update(vcx, |probe, _, cx| {
                assert_eq!(probe.0, [Load::Pending, Load::Failed]);
                probe.0[0] = Load::Done;
                cx.notify();
            })
            .unwrap();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("models")), ("Status", "Loaded models."));
            assert_eq!(
                tree.read(tree.find("microphones-retry")),
                ("Button", "Try again: Couldn't load microphones.")
            );
        });
    }

    #[gpui::test]
    fn action_groups_render_natural_widths_sizes_and_gap_tokens(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack()
                    .w_full()
                    .gap(GROUP_GAP)
                    .child(button("view-action", "Save", true, cx, |_, _, _| {}).primary())
                    .child(
                        h_flex()
                            .gap(CONTROL_GAP)
                            .child(button("row-first", "Edit", true, cx, |_, _, _| {}).small())
                            .child(
                                button("row-second", "Duplicate", true, cx, |_, _, _| {}).small(),
                            ),
                    )
            }
        }
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe);
        cx.update_window(window.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let nodes = gpui::base::test_support::snapshots(window);
            let bounds = |id: &str| {
                nodes
                    .iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap()
                    .bounds()
            };
            let view = bounds("view-action");
            let edit = bounds("row-first");
            let duplicate = bounds("row-second");
            assert_eq!(view.size.height, px(32.));
            assert_eq!(edit.size.height, px(24.));
            assert_eq!(duplicate.size.height, px(24.));
            assert!(view.size.width < window.viewport_size().width / 2.);
            assert!(duplicate.size.width > edit.size.width);
            assert_eq!(duplicate.left() - edit.right(), px(8.));
            assert_eq!(edit.top() - view.bottom(), px(12.));
        })
        .unwrap();
    }

    #[gpui::test]
    fn disabled_action_keeps_focus_and_its_reason_tooltip(cx: &mut TestAppContext) {
        const REASON: &str = "The recording is unavailable.";
        struct Probe(usize);
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                stack()
                    .child(
                        button("play", "Play", false, cx, |this, _, _| this.0 += 1)
                            .tooltip(REASON)
                            .tooltip_show_delay(Duration::from_millis(100)),
                    )
                    .child(super::super::text_line("play-reason", Role::Label, REASON))
                    .child(button("retry", "Try again", true, cx, |this, _, _| {
                        this.0 += 1
                    }))
            }
        }
        cx.update(crate::ui::theme::init);
        let clock = cx.executor().clone();
        let probe = cx.new(|_| Probe(0));
        let window =
            cx.add_window(|window, cx| gpui::component::Root::new(probe.clone(), window, cx));
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, _| window.activate_a11y_for_tests());
        dialog_gate::draw(vcx);
        vcx.update(|window, cx| window.focus_next(cx));
        dialog_gate::draw(vcx);
        let activate = |vcx: &mut gpui::VisualTestContext| {
            for key in ["enter", "space"] {
                let keystroke = vcx.update(|_, cx| {
                    gpui::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap()
                });
                vcx.simulate_event(gpui::KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                });
                vcx.simulate_event(gpui::KeyUpEvent { keystroke });
            }
        };
        let play = vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.nodes[tree.find("play")].description, REASON);
            let native: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let focus = native["gpui_focus"]
                .as_str()
                .unwrap_or_else(|| panic!("keyboard focus was not assigned: {native}"));
            assert_eq!(native["nodes"][focus]["aria"]["label"], "Play");
            let play = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == "play")
                })
                .expect("disabled button");
            assert_eq!(play.disabled(), Some(true));
            play.bounds().center()
        });
        activate(vcx);
        assert_eq!(probe.read_with(vcx, |probe, _| probe.0), 0);
        vcx.update(|window, cx| window.focus_next(cx));
        dialog_gate::draw(vcx);
        activate(vcx);
        assert_eq!(probe.read_with(vcx, |probe, _| probe.0), 2);
        vcx.simulate_mouse_move(play, None, gpui::Modifiers::none());
        vcx.run_until_parked();
        clock.advance_clock(Duration::from_millis(600));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("play-reason")), ("Label", REASON));
            assert!(
                tree.nodes.iter().any(|node| node.role == "Tooltip"),
                "{tree:?}"
            );
        });
    }

    #[gpui::test]
    fn determinate_progress_exposes_percent_and_range(cx: &mut TestAppContext) {
        struct Probe;
        impl gpui::Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                progress("model-progress", "Downloading the model", 0.42)
            }
        }

        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe);
        cx.update_window(window.into(), |_, window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
            let node = tree["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|node| node["aria"]["role"] == "ProgressIndicator")
                .expect("native progress node");
            assert_eq!(node["aria"]["label"], "Downloading the model");
            assert_eq!(node["aria"]["numeric_value"], 42.);
            assert_eq!(node["aria"]["min_numeric_value"], 0.);
            assert_eq!(node["aria"]["max_numeric_value"], 100.);
        })
        .unwrap();
    }

    #[gpui::test]
    fn a_pending_line_gets_a_separate_timer_after_two_seconds(cx: &mut TestAppContext) {
        struct Probe(bool);
        impl gpui::Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let kind = if self.0 {
                    StatusKind::Pending
                } else {
                    StatusKind::Done
                };
                status_line("waiting", kind, "Checking models…", cx)
            }
        }

        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe(true));
        let tree = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap()
        };
        assert!(tree(cx).all("pending-elapsed").is_empty());
        cx.executor().advance_clock(Duration::from_secs(1));
        assert!(tree(cx).all("pending-elapsed").is_empty());
        cx.executor().advance_clock(Duration::from_secs(1));
        let shown = tree(cx);
        let timers = shown.all("pending-elapsed");
        assert_eq!(timers.len(), 1);
        let timer = &shown.nodes[timers[0]];
        assert_eq!((&*timer.role, &*timer.name), ("Timer", "Waiting time"));
        // The spoken value is kept outside the live Status; another second
        // advances it without changing the Status words.
        let before = cx
            .update_window(window.into(), |_, window, cx| {
                super::super::spoken_log::while_building(|| window.draw(cx).clear(cx)).1
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(1));
        let after = cx
            .update_window(window.into(), |_, window, cx| {
                super::super::spoken_log::while_building(|| window.draw(cx).clear(cx)).1
            })
            .unwrap();
        assert!(
            after.iter().any(|(id, role, words)| id == "pending-elapsed"
                && *role == Role::Timer
                && words.contains('3')),
            "{before:?} {after:?}"
        );
        window
            .update(cx, |view, _, cx| {
                view.0 = false;
                cx.notify();
            })
            .unwrap();
        assert!(tree(cx).all("pending-elapsed").is_empty());
        window
            .update(cx, |view, _, cx| {
                view.0 = true;
                cx.notify();
            })
            .unwrap();
        assert!(tree(cx).all("pending-elapsed").is_empty());
    }

    #[gpui::test]
    fn pending_elapsed_uses_active_locale_and_spoken_seconds(cx: &mut TestAppContext) {
        struct Probe;
        impl gpui::Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                status_line("waiting", StatusKind::Pending, "Patienter…", cx)
            }
        }

        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::i18n::apply_locale(crate::i18n::Locale::FrFr, cx);
        });
        let window = cx.add_window(|_, _| Probe);
        let read_tree = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx)
            })
            .unwrap()
        };
        assert!(read_tree(cx).all("pending-elapsed").is_empty());
        cx.executor().advance_clock(Duration::from_secs(30));
        let tree = read_tree(cx);
        let timer = &tree.nodes[tree.find("pending-elapsed")];
        assert_eq!((&*timer.role, &*timer.name), ("Timer", "Temps d’attente"));
        assert_eq!(
            tree.read(tree.find("pending-help")),
            (
                "Label",
                crate::i18n::t_in(
                    crate::i18n::Locale::FrFr,
                    crate::i18n::Key::StatusPendingHelp
                ),
            )
        );
        let (_, spoken) = cx
            .update_window(window.into(), |_, window, cx| {
                super::super::spoken_log::while_building(|| window.draw(cx).clear(cx))
            })
            .unwrap();
        assert!(
            spoken
                .iter()
                .any(|(id, role, words)| id == "pending-elapsed"
                    && *role == Role::Timer
                    && words == "30 secondes"),
            "expected French spoken timer value in {spoken:?}"
        );
    }

    #[gpui::test]
    fn a_hidden_window_drops_the_wait_ticker_until_it_is_visible(cx: &mut TestAppContext) {
        struct Probe;
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }
        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|_, _| Probe);
        let clock = window
            .update(cx, |_, window, cx| cx.new(|cx| WaitClock::new(window, cx)))
            .unwrap();
        assert!(clock.read_with(cx, |clock, _| clock.ticker.is_some()));
        cx.simulate_window_visibility_change(window.into(), gpui::WindowVisibility::Hidden);
        cx.run_until_parked();
        assert!(clock.read_with(cx, |clock, _| clock.ticker.is_none()));
        cx.executor().advance_clock(Duration::from_secs(30));
        assert!(clock.read_with(cx, |clock, _| clock.ticker.is_none()));
        cx.simulate_window_visibility_change(window.into(), gpui::WindowVisibility::Visible);
        cx.run_until_parked();
        assert!(clock.read_with(cx, |clock, _| clock.ticker.is_some()));
    }

    #[gpui::test]
    fn a_long_confirmation_keeps_recovery_and_footer_actions_visible(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Probe;
        impl gpui::Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }

        cx.update(crate::ui::theme::init);
        let window = cx.add_window(|window, cx| {
            let probe = cx.new(|_| Probe);
            gpui::component::Root::new(probe, window, cx)
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(960.), px(640.)));
        visual.update(|window, cx| {
            window.set_rem_size(px(32.));
            confirm_dialog(
                cx.focus_handle(),
                window,
                cx,
                |_| {
                    let mut spec = ConfirmSpec::new(
                        confirm_line("long-title", "Delete synthetic meetings?"),
                        "long-body",
                        "long-footer",
                        "long-cancel",
                        confirm_line("long-confirm", "Delete"),
                    );
                    spec.goes = (0usize..40)
                        .map(|index| {
                            confirm_line(
                                ("synthetic-item", index),
                                format!("Synthetic meeting number {index}"),
                            )
                        })
                        .collect();
                    spec.recovery.push((
                        confirm_line("long-recovery", "Open meeting"),
                        std::rc::Rc::new(|_, _| {}),
                    ));
                    Some(spec)
                },
                |_, _| true,
                |_, _| true,
            );
        });
        dialog_gate::draw(&mut visual);
        assert!(assert_text_region(
            &mut visual,
            "long confirmation",
            "confirm-dialog-body",
            "Explanation"
        ));
        assert_tab_stops(
            &mut visual,
            "long confirmation",
            &["Cancel", "Delete", "Open meeting"],
        );
    }

    #[gpui::test]
    fn confirm_actions_orders_buttons_by_platform_and_keeps_right_alignment_and_ids(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeDialogButtonOrder;
        use gpui::base::TestSupportExt as _;
        use gpui::component::button::ButtonVariants as _;
        use gpui::{Context, Render, Window, size};

        struct RowHarness;
        impl Render for RowHarness {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let safe = Button::new("confirm-safe-id")
                    .label("Cancel")
                    .outline()
                    .debug_selector(|| "safe-btn".to_owned());
                let act = Button::new("confirm-act-id")
                    .label("Delete 3 recordings")
                    .danger()
                    .debug_selector(|| "act-btn".to_owned());
                div()
                    .id("row-wrap")
                    .test_support()
                    .w(px(400.))
                    .debug_selector(|| "row-wrap".to_owned())
                    .child(confirm_actions(safe, act, cx))
            }
        }

        cx.update(crate::ui::theme::init);
        let (_, cx) = cx.add_window_view(|_, _| RowHarness);
        cx.simulate_resize(size(px(440.), px(200.)));

        let measure = |cx: &mut gpui::VisualTestContext, order: DialogButtonOrder| {
            let _fake = FakeDialogButtonOrder::new(order);
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
            let wrap = cx.debug_bounds("row-wrap").expect("row-wrap painted");
            let safe = cx.debug_bounds("safe-btn").expect("safe-btn painted");
            let act = cx.debug_bounds("act-btn").expect("act-btn painted");
            let ids = cx.update(|window, _| {
                let mut buttons: Vec<_> = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .filter(|node| node.role() == Some(Role::Button))
                    .collect();
                buttons.sort_by_key(|node| (node.bounds().origin.y, node.bounds().origin.x));
                buttons
                    .into_iter()
                    .map(|node| node.path().last().expect("identified button").to_string())
                    .collect::<Vec<_>>()
            });
            (wrap, safe, act, ids)
        };

        let (wrap, safe, act, ids) = measure(cx, DialogButtonOrder::CancelFirst);
        assert!(
            safe.origin.x < act.origin.x,
            "CancelFirst must render safe before act: safe={safe:?} act={act:?}"
        );
        assert!(
            (act.right() - wrap.right()).abs() <= px(1.),
            "CancelFirst must be right-aligned: act={act:?} wrap={wrap:?}"
        );
        assert_eq!(ids, ["confirm-safe-id", "confirm-act-id"]);

        let (wrap, safe, act, ids) = measure(cx, DialogButtonOrder::ActionFirst);
        assert!(
            act.origin.x < safe.origin.x,
            "ActionFirst must render act before safe: act={act:?} safe={safe:?}"
        );
        assert!(
            (safe.right() - wrap.right()).abs() <= px(1.),
            "ActionFirst must be right-aligned: safe={safe:?} wrap={wrap:?}"
        );
        assert_eq!(ids, ["confirm-act-id", "confirm-safe-id"]);
    }
}
