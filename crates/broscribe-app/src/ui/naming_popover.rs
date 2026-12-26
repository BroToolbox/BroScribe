//! Shared presentation for naming a saved voice or a line during recording.
//! The surface retains the target, write fence, and identity history.

use gpui::{
    AnyElement, App, AppContext as _, ElementId, Entity, FocusHandle, IntoElement,
    ParentElement as _, Role, SharedString, Styled as _, Window, div,
};

use crate::state::AppState;
use crate::ui::kit::{self, KitPopover, StatusKind};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::views::person_picker::{PersonPicker, VoiceTarget};
use std::sync::Arc;

pub(crate) fn live_scope_in(locale: crate::i18n::Locale) -> &'static str {
    crate::i18n::t_in(locale, crate::i18n::Key::PanelScope)
}

pub(crate) fn picker(
    state: Entity<AppState>,
    label: String,
    voice: Option<Arc<VoiceTarget>>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<PersonPicker> {
    cx.new(|cx| {
        let mut picker = PersonPicker::new_unfocused(state, label, window, cx);
        picker.set_voice_rows(2);
        picker.set_voice_target(voice, cx);
        picker
    })
}

pub(crate) struct NamingPopover(KitPopover);

impl NamingPopover {
    pub(crate) fn open(
        opener: FocusHandle,
        picker: &Entity<PersonPicker>,
        on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let shell = KitPopover::new(opener, cx);
        shell.open_focused(picker.read(cx).search_focus(cx), on_dismiss, window, cx);
        Self(shell)
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.0.contains_focused(window, cx)
    }

    pub(crate) fn dismiss(&self, window: &mut Window, cx: &mut App) {
        self.0.dismiss(window, cx);
    }

    pub(crate) fn dismiss_to(&self, fallback: &FocusHandle, window: &mut Window, cx: &mut App) {
        self.0.dismiss_to(fallback, window, cx);
    }

    pub(crate) fn dismiss_detached(
        &self,
        fallback: &FocusHandle,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.dismiss_detached(fallback, window, cx);
    }

    pub(crate) fn render(
        &self,
        id: impl Into<ElementId>,
        trigger: impl IntoElement,
        voice: impl Into<SharedString>,
        content: impl IntoElement,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let voice = voice.into();
        self.0
            .render(
                id,
                trigger,
                voice,
                || content.into_any_element(),
                window,
                cx,
            )
            .into_any_element()
    }
}

pub(crate) fn scope_note(
    id: impl Into<ElementId>,
    words: impl Into<SharedString>,
) -> impl IntoElement {
    crate::ui::text_line(id, Role::Note, words).text_role(TextRole::Caption)
}

/// Keep the success wording from the write result and let the host supply its
/// checked Undo action while the matching decision is still at the top of history.
pub(crate) fn named_status(
    id: impl Into<ElementId>,
    words: impl Into<SharedString>,
    undo: impl IntoElement,
    cx: &App,
) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(kit::SPACE_2)
        .child(kit::status_line(id, StatusKind::Done, words, cx))
        .child(undo)
        .into_any_element()
}
