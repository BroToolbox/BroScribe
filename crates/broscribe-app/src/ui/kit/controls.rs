//! Native controls that reveal their own bounds inside the kit's scroll areas.

use gpui::base::{Disableable, FocusableExt, Selectable};
use gpui::component::button::{Button as NativeButton, ButtonVariant, ButtonVariants};
use gpui::component::checkbox::Checkbox as NativeCheckbox;
use gpui::component::input::{
    Input as NativeInput, InputState, Textarea as NativeTextarea, TextareaState,
};
use gpui::component::switch::Switch as NativeSwitch;
use gpui::component::{RoleOverride, Sizable, Size, text::Text};
use gpui::{
    AnyElement, App, ClickEvent, DefiniteLength, ElementId, Entity, FocusHandle,
    InteractiveElement, Interactivity, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, StyleRefinement, Styled, Window,
};
#[cfg(test)]
use std::time::Duration;

use super::focus_scroll::{FocusScroll, focus_target};
use super::{CONTROL_MD, SPACE_1};

/// Keep each component's native behavior and builder API. On conversion to
/// an element, mark the control itself as the focus-reveal target.
pub struct Control<T>(pub(super) T);

pub type Button = Control<NativeButton>;

pub type Checkbox = Control<NativeCheckbox>;
pub type Switch = Control<NativeSwitch>;
pub type Input = Control<NativeInput>;
pub type Textarea = Control<NativeTextarea>;

impl<T: IntoElement> IntoElement for Control<T> {
    type Element = FocusScroll;

    fn into_element(self) -> FocusScroll {
        focus_target(self.0)
    }
}

impl<T: Styled> Styled for Control<T> {
    fn style(&mut self) -> &mut StyleRefinement {
        self.0.style()
    }
}

impl<T: InteractiveElement> InteractiveElement for Control<T> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.0.interactivity()
    }
}

impl<T: InteractiveElement> StatefulInteractiveElement for Control<T> {}

impl<T: ParentElement> ParentElement for Control<T> {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.0.extend(children);
    }
}

impl<T: Sizable> Sizable for Control<T> {
    fn with_size(self, size: impl Into<Size>) -> Self {
        Self(self.0.with_size(size))
    }

    fn prepare_for_toolbar(self) -> Self {
        Self(self.0.prepare_for_toolbar())
    }
}

impl<T: Disableable> Disableable for Control<T> {
    fn disabled(self, disabled: bool) -> Self {
        Self(self.0.disabled(disabled))
    }
}

impl<T: Selectable> Selectable for Control<T> {
    fn selected(self, selected: bool) -> Self {
        Self(self.0.selected(selected))
    }

    fn is_selected(&self) -> bool {
        self.0.is_selected()
    }

    fn secondary_selected(self, selected: bool) -> Self {
        Self(self.0.secondary_selected(selected))
    }

    fn open(self, open: bool) -> Self {
        Self(self.0.open(open))
    }

    fn is_open(&self) -> bool {
        self.0.is_open()
    }
}

impl<T: FocusableExt> FocusableExt for Control<T> {
    fn focus_ring(self, enabled: bool) -> Self {
        Self(self.0.focus_ring(enabled))
    }

    fn is_focus_ring_enabled(&self) -> bool {
        self.0.is_focus_ring_enabled()
    }
}

impl ButtonVariants for Button {
    fn with_variant(self, variant: ButtonVariant) -> Self {
        Self(self.0.with_variant(variant))
    }
}

// Forward the component-specific builders that BroScribe uses. Styling and
// common widget behavior are shared through the traits above.
macro_rules! builders {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(pub(crate) fn $name(self, $($arg: $ty),*) -> Self {
            Self(self.0.$name($($arg),*))
        })*
    };
}

impl Button {
    #[cfg(test)]
    pub(crate) fn tooltip_show_delay(self, delay: Duration) -> Self {
        Self(self.0.tooltip_show_delay(delay))
    }

    pub(crate) fn new(id: impl Into<ElementId>) -> Self {
        Self(NativeButton::new(id))
    }

    /// The library's fixed header uses a native split-button API.
    pub(crate) fn into_native(self) -> NativeButton {
        self.0
    }

    builders! {
        label(label: impl Into<SharedString>);
        accessibility_label(label: impl Into<SharedString>);
        icon(icon: impl Into<gpui::component::Icon>);
        tooltip(tooltip: impl Into<SharedString>);
        tooltip_with_action(tooltip: impl Into<SharedString>, action: &dyn gpui::Action, context: Option<&str>);
        dropdown_caret(show: bool);
        role(role: impl Into<RoleOverride>);
        outline();
        track_focus(focus: &FocusHandle);
        tab_stop(stop: bool);
        tab_index(index: isize);
        toggled(toggled: bool);
        on_click(handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static);
    }
}

impl Checkbox {
    pub(crate) fn new(id: impl Into<ElementId>) -> Self {
        Self(NativeCheckbox::new(id))
    }

    builders! {
        label(label: impl Into<Text>);
        accessibility_label(label: impl Into<SharedString>);
        checked(checked: bool);
        indeterminate(indeterminate: bool);
        tooltip(tooltip: impl Into<SharedString>);
        on_click(handler: impl Fn(&bool, &mut Window, &mut App) + 'static);
        on_change(handler: impl Fn(&bool, &mut Window, &mut App) + 'static);
    }
}

impl Switch {
    pub(crate) fn new(id: impl Into<ElementId>) -> Self {
        Self(NativeSwitch::new(id))
    }

    builders! {
        label(label: impl Into<Text>);
        accessibility_label(label: impl Into<SharedString>);
        checked(checked: bool);
        on_click(handler: impl Fn(&bool, &mut Window, &mut App) + 'static);
        on_change(handler: impl Fn(&bool, &mut Window, &mut App) + 'static);
    }
}

impl Input {
    pub(crate) fn new(state: &Entity<InputState>) -> Self {
        // Let the line and its padding scale together, with a minimum
        // height that keeps flex layouts from squeezing the editor.
        Self(NativeInput::new(state).min_h(CONTROL_MD).py(SPACE_1))
    }

    builders! {
        aria_label(label: impl Into<SharedString>);
        prefix(prefix: impl IntoElement);
        suffix(suffix: impl IntoElement);
        cleanable(cleanable: bool);
        readonly(readonly: bool);
        disabled(disabled: bool);
    }
}

impl Textarea {
    pub(crate) fn new(state: &Entity<TextareaState>) -> Self {
        Self(NativeTextarea::new(state))
    }

    builders! {
        h(height: impl Into<DefiniteLength>);
        aria_label(label: impl Into<SharedString>);
        disabled(disabled: bool);
    }
}
