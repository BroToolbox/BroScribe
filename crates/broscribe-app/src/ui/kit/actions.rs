//! Design-system buttons and text actions.

use crate::ui::kit::Button;
use gpui::assets::IconName;
use gpui::component::ActiveTheme as _;
use gpui::component::button::{ButtonCustomVariant, ButtonVariants as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement, Role,
    SharedString, Styled, Window, div,
};

use super::layout::*;
use super::{brand, disable_with_reason, on_button_press, primary};
use crate::ui::icons::icon;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

/// The six design-system action styles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionVariant {
    Primary,
    #[default]
    Outline,
    Ghost,
    Link,
    Danger,
    Visor,
    VisorPrimary,
}

/// The compact, default and large design-system button heights.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionSize {
    Small,
    #[default]
    Medium,
    Large,
}

/// Presentation and availability for a design-system button.
#[derive(Clone, Default)]
pub struct ActionStyle {
    pub variant: ActionVariant,
    pub size: ActionSize,
    pub before: Option<IconName>,
    pub after: Option<IconName>,
    pub disabled_reason: Option<SharedString>,
}

/// The design system's push button, growing with wrapped labels and exposing
/// the reason an unavailable action cannot run.
pub fn design_button<V: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    style: ActionStyle,
    cx: &Context<V>,
    on_press: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    let label = label.into();
    let button = on_button_press(
        Button::new(id).accessibility_label(label.clone()),
        cx,
        on_press,
    )
    .when_some(style.disabled_reason.clone(), |button, reason| {
        disable_with_reason(button, true, reason, cx)
    });
    apply_action_style(button, label, style, cx)
}

/// The underlined text action (DS-4). It has button semantics because it
/// acts in the app rather than navigating to an external address.
pub fn text_action<V: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &Context<V>,
    on_press: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    design_button(
        id,
        label,
        ActionStyle {
            variant: ActionVariant::Link,
            ..ActionStyle::default()
        },
        cx,
        on_press,
    )
}

// The button component supplies activation, focus, disabled behavior and
// accessible descriptions. Its ordinary label ellipsizes, so use a wrapping
// child and set the accessibility name explicitly.
fn apply_action_style(button: Button, label: SharedString, style: ActionStyle, cx: &App) -> Button {
    let ActionStyle {
        variant,
        size,
        before,
        after,
        disabled_reason,
    } = style;
    let theme = cx.theme();
    let colours = brand(cx);
    let button = match variant {
        ActionVariant::Primary => primary(button, disabled_reason.is_some(), cx),
        ActionVariant::Outline => button.ghost().outline().border_color(theme.input),
        ActionVariant::Ghost => button.ghost(),
        ActionVariant::Link => button.link().role(Role::Button),
        ActionVariant::Danger => super::confirm_danger_style(button),
        ActionVariant::VisorPrimary => button
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(colours.visor_foreground)
                    .foreground(colours.visor)
                    .hover(colours.visor_accent)
                    .active(colours.visor_accent),
            )
            // The toolkit's custom variant tints the resting fill. An
            // inverse visor control needs the full fill to keep its contrast.
            .when(disabled_reason.is_none(), |button| {
                button.bg(colours.visor_foreground)
            }),
        ActionVariant::Visor => button
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(colours.visor)
                    .foreground(colours.visor_foreground)
                    .hover(colours.visor)
                    .active(colours.visor),
            )
            .outline()
            .border_color(colours.visor_accent),
    };
    let (height, padding, role) = match size {
        ActionSize::Small => (CONTROL_SM, SPACE_2, TextRole::Caption),
        ActionSize::Medium => (CONTROL_MD, SPACE_3, TextRole::Label),
        ActionSize::Large => (CONTROL_LG, SPACE_6, TextRole::Subheading),
    };
    let link = variant == ActionVariant::Link;
    let visor = matches!(variant, ActionVariant::Visor | ActionVariant::VisorPrimary);
    let height = if link { CONTROL_SM } else { height };
    Styled::rounded(button, RADIUS_CONTROL)
        .min_w_0()
        .max_w_full()
        .h_auto()
        .min_h(height)
        .when(visor, |button| {
            Styled::rounded_full(button)
                .focus_visible(crate::ui::kit::focus_halo(colours.visor_accent))
                .when(disabled_reason.is_some(), |button| {
                    button.bg(colours.visor).text_color(colours.visor_accent)
                })
        })
        .px(if link {
            SPACE_HALF
        } else if visor {
            SPACE_3
        } else {
            padding
        })
        .py(SPACE_1)
        .when_some(before, |button, name| {
            button.child(icon(name).flex_none().size(SPACE_4))
        })
        .child(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_role(role)
                .font_weight(FontWeight::MEDIUM)
                .when(link, |label| label.underline())
                .child(label),
        )
        .children(after.map(|name| icon(name).flex_none().size(SPACE_3).into_any_element()))
}
