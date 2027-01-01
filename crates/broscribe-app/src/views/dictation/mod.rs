//! The Dictation tab (`Route::Dictation`): whether dictation is ready and
//! with which shortcuts, Try it, the way to its settings, and Recent.

mod draft;
pub(crate) mod permissions;
pub mod popup;
mod retry;
mod spelling;
mod temporary;

use std::time::Duration;

use broscribe_core::dictation::{DictationDeliveryRecord, DictationEntry, DictationId};
use broscribe_platform::{DesktopShortcuts, HotkeyKind, SettingsPane, SystemSettingsOpener};
use broscribe_platform_native::NativePlatform;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, IconName, IconNamed as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, px, rems,
};

use crate::dictation::shortcuts::{self, Shortcut};
use crate::dictation::{
    DictationController, INTERNAL_TARGET, Notice, Origin, Phase, RecentIssue, RecentsFailure,
    TEST_TARGET, TemporaryText,
};
use crate::i18n::{self, Key, Locale};
use crate::state::{AppEvent, AppState, Route, SettingsPage};
use crate::ui::kit::{self, ActionStyle, ActionVariant, Button, Face, StatusKind};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, heading, text_line};

/// How long Copy and Copy original say "Copied".
const COPIED_FOR: Duration = Duration::from_millis(1500);

/// The keycap used for shortcuts across the app's dictation surfaces.
pub(crate) fn keycap(key: SharedString, cx: &App) -> gpui::Div {
    div()
        .flex_none()
        .px(px(6.))
        .rounded(px(4.))
        .border_1()
        .border_color(cx.theme().input)
        .text_role(TextRole::Mono)
        .font_family(cx.theme().mono_font_family.clone())
        .text_color(cx.theme().foreground)
        .whitespace_nowrap()
        .child(key)
}

pub(crate) fn shortcut_name(shortcut: Shortcut) -> Key {
    match shortcut {
        Shortcut::Hold => Key::DictationShortcutHold,
        Shortcut::Toggle => Key::DictationShortcutToggle,
        Shortcut::Ai => Key::DictationShortcutAi,
    }
}

/// Windows and Linux have no floating popup. Show the same mic state on
/// the tab and beside the test button, including the measured startup time.
pub(crate) fn live_status(
    session: &crate::dictation::Session,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let locale = i18n::locale(cx);
    let (kind, key) = match session.phase {
        Phase::Arming => (StatusKind::Pending, popup::input_key(session)),
        Phase::Listening => (StatusKind::Info, popup::input_key(session)),
        Phase::Writing => (StatusKind::Pending, popup::writing_key(session)),
        Phase::Done(done) => (StatusKind::Done, popup::done_key(done)),
        Phase::Failed(failure) => (StatusKind::Attention, popup::failure_key(failure)),
    };
    let label = i18n::t_in(locale, key);
    let words = match (session.phase, session.first_signal_ms) {
        (Phase::Listening, Some(ms)) => i18n::fmt_in(
            locale,
            Key::DictationInputTiming,
            &[("status", label), ("ms", &ms.to_string())],
        ),
        _ => label.to_owned(),
    };
    kit::status_line("dictation-live-state", kind, words, cx)
}

/// A desktop assignment supersedes the preferred key in both views.
pub(crate) fn desktop_key(
    shortcuts: &DesktopShortcuts,
    shortcut: Shortcut,
    locale: Locale,
) -> SharedString {
    let kind = match shortcut {
        Shortcut::Hold => HotkeyKind::Hold,
        Shortcut::Toggle => HotkeyKind::Toggle,
        Shortcut::Ai => HotkeyKind::AiToggle,
    };
    let key = match shortcuts {
        DesktopShortcuts::Active(bindings) => match bindings.iter().find(|b| b.0 == kind) {
            Some((_, Some(label))) => return label.clone().into(),
            Some((_, None)) => Key::DictationDesktopAssigned,
            None => Key::DictationDesktopUnassigned,
        },
        DesktopShortcuts::Pending => Key::DictationDesktopPending,
        DesktopShortcuts::Unavailable => Key::DictationDesktopUnassigned,
    };
    i18n::t_in(locale, key).into()
}

/// The words before each active shortcut, as in "hold Fn or press ⌥ Space".
fn shortcut_lead(shortcut: Shortcut, first: bool) -> Key {
    match (shortcut, first) {
        (Shortcut::Hold, _) => Key::DictationLeadHold,
        (Shortcut::Toggle, true) => Key::DictationLeadPress,
        (Shortcut::Toggle, false) => Key::DictationLeadOrPress,
        (Shortcut::Ai, _) => Key::DictationLeadAi,
    }
}

pub(crate) fn notice_key(notice: Notice) -> Key {
    match notice {
        Notice::Agent => Key::DictationNoticeAgent,
        Notice::InputMonitoring => Key::DictationNoticeInputMonitoring,
        Notice::Accessibility => Key::DictationNoticeAccessibility,
        Notice::Microphone => Key::DictationNoticeMicrophone,
        Notice::ShortcutsUnavailable => Key::DictationNoticeShortcutsUnavailable,
        Notice::ShortcutInterrupted => Key::DictationShortcutInterrupted,
        Notice::ShortcutTaken(_) => Key::DictationNoticeShortcutTaken,
    }
}

fn notice_pane(notice: Notice, settings: &dyn SystemSettingsOpener) -> Option<(SettingsPane, Key)> {
    let pane = match notice {
        Notice::InputMonitoring => (
            SettingsPane::InputMonitoring,
            Key::DictationOpenInputMonitoring,
        ),
        Notice::Accessibility => (SettingsPane::Accessibility, Key::DictationOpenAccessibility),
        Notice::Microphone => (SettingsPane::Microphone, Key::DictationOpenMicrophone),
        _ => return None,
    };
    settings.supports(pane.0).then_some(pane)
}

pub(crate) fn notice_text(notice: Notice, locale: Locale) -> String {
    match notice {
        Notice::ShortcutTaken(shortcut) => i18n::fmt_in(
            locale,
            Key::DictationNoticeShortcutTaken,
            &[("shortcut", i18n::t_in(locale, shortcut_name(shortcut)))],
        ),
        other => i18n::t_in(locale, notice_key(other)).to_owned(),
    }
}

#[derive(Default)]
pub(crate) struct NoticeRows {
    pub rows: Vec<gpui::AnyElement>,
    pub needs_permission: bool,
}

pub(crate) fn notice_rows<V: 'static>(
    line_id: &'static str,
    open_id: &'static str,
    controller: &Entity<DictationController>,
    locale: Locale,
    cx: &Context<V>,
) -> NoticeRows {
    let ctl = controller.read(cx);
    let mut needs_permission = false;
    let rows = ctl
        .notices(cx)
        .into_iter()
        .enumerate()
        .map(|(index, notice)| {
            let line = kit::status_line(
                (line_id, index),
                StatusKind::Attention,
                notice_text(notice, locale),
                cx,
            );
            let open = notice_pane(notice, ctl.system_settings()).map(|(pane, label)| {
                let uses_bar = matches!(
                    pane,
                    SettingsPane::InputMonitoring | SettingsPane::Accessibility
                );
                needs_permission |= uses_bar;
                let controller = controller.clone();
                kit::design_button(
                    (open_id, index),
                    i18n::t_in(locale, label),
                    ActionStyle {
                        variant: ActionVariant::Outline,
                        disabled_reason: (uses_bar && ctl.is_active())
                            .then(|| i18n::t_in(locale, Key::DictationTryBusy).into()),
                        ..ActionStyle::default()
                    },
                    cx,
                    move |_, _, cx| {
                        controller.update(cx, |ctl, cx| ctl.open_permission(pane, cx));
                    },
                )
            });
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .child(
                    div()
                        .flex_grow(1.)
                        .flex_basis(rems(14.))
                        .min_w_0()
                        .child(line),
                )
                .children(open)
                .into_any_element()
        })
        .collect();
    NoticeRows {
        rows,
        needs_permission,
    }
}

/// A language tag's primary subtag in capitals (`pt-BR` → `PT`).
pub(crate) fn short_code(tag: &str) -> String {
    tag.split('-').next().unwrap_or(tag).to_uppercase()
}

/// Only locally defined codes may become UI copy. Older files may have no code.
fn copy_key(reason: &str) -> Key {
    match reason {
        "copy_only" => Key::DictationCopyOnly,
        "target_changed" => Key::DictationCopyTargetChanged,
        "target_unknown" => Key::DictationCopyTargetUnknown,
        "internal_target" => Key::DictationCopyInternalTarget,
        "permission_missing" => Key::DictationCopyPermissionMissing,
        "elevated_target" => Key::DictationCopyElevatedTarget,
        "paste_unavailable" => Key::DictationCopyPasteUnavailable,
        "unsupported" => Key::DictationCopyUnsupported,
        _ => Key::DictationPopupCopied,
    }
}

fn warning_key(warning: broscribe_core::dictation::RewriteWarning) -> Key {
    use broscribe_core::dictation::RewriteWarning;
    match warning {
        RewriteWarning::Numbers => Key::DictationReviewNumbers,
        RewriteWarning::Negation => Key::DictationReviewNegation,
        RewriteWarning::Answer => Key::DictationReviewAnswer,
        RewriteWarning::Instruction => Key::DictationReviewInstruction,
    }
}

pub struct DictationView {
    state: Entity<AppState>,
    focus: FocusHandle,
    temporary: Option<TemporaryText>,
    draft: Option<draft::Draft>,
    spellings: Option<spelling::Panel>,
    retry: Option<retry::Retry>,
    recent_issue: Option<Key>,
    library: Option<std::path::PathBuf>,
    copied: Option<(DictationId, bool)>,
    copied_serial: u64,
    /// Keep a cleaned or rewritten source folded until the user asks for it.
    expanded_original: Option<DictationId>,
    /// The route visit last seen, so each arrival at the tab refreshes once.
    visit: Option<u64>,
    /// Whether the tab was the route at the last look.
    on_tab: bool,
    _subscriptions: Vec<Subscription>,
}

impl DictationView {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = vec![cx.observe(&state, |this: &mut Self, state, cx| {
            if this.library != state.read(cx).config().library {
                this.library.clone_from(&state.read(cx).config().library);
                this.spellings = None;
                this.forget_temporary(cx.entity_id(), cx);
                this.draft = None;
                this.retry = None;
                this.recent_issue = None;
                cx.notify();
            }
            // Coming back to the tab reads Recent and permissions again.
            let (route, visit) = {
                let state = state.read(cx);
                (state.route().clone(), state.route_visit())
            };
            if route == Route::Dictation && Some(visit) != this.visit {
                this.visit = Some(visit);
                this.arrived(cx);
            }
            let on_tab = route == Route::Dictation;
            let was_on_tab = this.on_tab;
            if was_on_tab && !on_tab {
                this.spellings = None;
                this.expanded_original = None;
                this.draft = None;
                this.cancel_retry(cx);
                this.recent_issue = None;
                // Leaving the tab stops a Recent clip it started.
                if let Some(controller) = this.controller(cx) {
                    controller.update(cx, |ctl, cx| ctl.stop_recent(cx));
                }
            }
            this.on_tab = on_tab;
            this.drop_stale_actions(cx);
            if on_tab || was_on_tab {
                cx.notify();
            }
        })];
        if let Some(controller) = state.read(cx).dictation().cloned() {
            subscriptions.push(
                cx.subscribe(&controller, |this, _, text: &TemporaryText, cx| {
                    if text.owner == cx.entity_id() {
                        this.temporary = Some(text.clone());
                        cx.notify();
                    }
                }),
            );
            let owner = cx.entity_id();
            subscriptions.push(cx.on_release(move |this, cx| this.forget_temporary(owner, cx)));
            subscriptions.push(cx.observe(&controller, |this, _, cx| {
                this.drop_stale_actions(cx);
                if this.on_tab {
                    cx.notify();
                }
            }));
        }
        Self {
            library: state.read(cx).config().library.clone(),
            state,
            focus: cx.focus_handle(),
            temporary: None,
            draft: None,
            spellings: None,
            retry: None,
            recent_issue: None,
            copied: None,
            copied_serial: 0,
            expanded_original: None,
            visit: None,
            on_tab: false,
            _subscriptions: subscriptions,
        }
    }

    fn controller(&self, cx: &App) -> Option<Entity<DictationController>> {
        self.state.read(cx).dictation().cloned()
    }

    fn arrived(&mut self, cx: &mut Context<Self>) {
        self.on_tab = true;
        // Loading the model ahead helps only if a shortcut can start a
        // dictation; Try it loads it on its own.
        let warm = shortcuts::any_enabled(&self.state.read(cx).config().dictation);
        if let Some(controller) = self.controller(cx) {
            controller.update(cx, |ctl, cx| {
                ctl.refresh_permissions(cx);
                ctl.refresh_recents(cx);
                if warm {
                    ctl.warm_up(cx);
                }
            });
        }
    }

    /// Esc cancels a dictation started here (Try it works with every
    /// shortcut off, when no global Escape is registered).
    fn key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "escape" || event.keystroke.modifiers.modified() {
            return;
        }
        let Some(controller) = self.controller(cx) else {
            return;
        };
        if controller
            .read(cx)
            .session()
            .is_some_and(|s| s.can_cancel())
        {
            controller.update(cx, |ctl, cx| ctl.escape(cx));
            cx.stop_propagation();
        } else if self.draft.is_some() {
            self.cancel_draft(cx);
            self.focus.focus(window, cx);
            cx.stop_propagation();
        } else if self.cancel_retry(cx) {
            cx.stop_propagation();
        }
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |_, cx| {
            cx.emit(AppEvent::OpenSettings(Some(SettingsPage::Dictation)));
        });
    }

    fn copy(&mut self, entry: &DictationEntry, original: bool, cx: &mut Context<Self>) {
        let text = if original {
            entry.original_text.clone().unwrap_or_default()
        } else {
            entry.text.clone()
        };
        self.copy_text(entry.id.clone(), text, original, cx);
    }

    fn copy_text(&mut self, id: DictationId, text: String, original: bool, cx: &mut Context<Self>) {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        self.copied = Some((id, original));
        self.copied_serial += 1;
        let serial = self.copied_serial;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_serial == serial {
                    this.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn status_card(
        &self,
        needs_permission: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let locale = i18n::locale(cx);
        let controller = self.controller(cx);
        let config = self.state.read(cx).config().dictation.clone();
        let any = shortcuts::any_enabled(&config);
        let desktop = controller
            .as_ref()
            .and_then(|ctl| ctl.read(cx).desktop_shortcuts());
        let stop_id = controller
            .as_ref()
            .and_then(|ctl| ctl.read(cx).desktop_stop_id());
        let (host, session) = match &controller {
            Some(ctl) => {
                let ctl = ctl.read(cx);
                (
                    ctl.host(),
                    ctl.session().map(|s| (s.phase, s.origin, s.is_active())),
                )
            }
            None => (NativePlatform::host_platform(), None),
        };
        let live = controller
            .as_ref()
            .and_then(|ctl| ctl.read(cx).session())
            .map(|s| live_status(s, cx));
        let unavailable = matches!(&desktop, Some(DesktopShortcuts::Unavailable))
            || matches!(&desktop, Some(DesktopShortcuts::Active(keys)) if keys.is_empty());
        let face = match session {
            Some((Phase::Arming | Phase::Listening, ..)) => Face::Dictating,
            Some((Phase::Writing, ..)) => Face::Working,
            Some((Phase::Done(_), ..)) => Face::Saved,
            Some((Phase::Failed(_), ..)) => Face::Attention,
            None if !any => Face::Sleep,
            None if needs_permission || unavailable => Face::Attention,
            None if desktop == Some(DesktopShortcuts::Pending) => Face::Working,
            None => Face::Ready,
        };
        let heading_key = if !any {
            Key::DictationOffHeading
        } else if desktop == Some(DesktopShortcuts::Pending) {
            Key::DictationDesktopPending
        } else if unavailable {
            Key::DictationDesktopUnavailable
        } else if needs_permission {
            Key::DictationPermissionHeading
        } else {
            Key::DictationReadyHeading
        };
        let mut keys = div()
            .id("dictation-shortcuts")
            .debug_selector(|| "dictation-shortcuts".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(kit::SPACE_3)
            .gap_y(kit::SPACE_1)
            .text_role(TextRole::Caption)
            .text_color(cx.theme().muted_foreground);
        let mut first = true;
        for shortcut in Shortcut::ALL.into_iter().filter(|s| s.enabled(&config)) {
            let (lead, key) = if let Some(desktop) = &desktop {
                (
                    shortcut_name(shortcut),
                    desktop_key(desktop, shortcut, locale),
                )
            } else {
                (
                    shortcut_lead(shortcut, first),
                    shortcuts::display(&shortcut.binding(&config, host), host).into(),
                )
            };
            let lead = i18n::t_in(locale, lead);
            first = false;
            keys = keys.child(
                div()
                    .id(("dictation-shortcut", shortcut as usize))
                    .spoken(Role::Label, format!("{lead} {key}"))
                    .flex()
                    .items_center()
                    .gap(kit::SPACE_1)
                    .whitespace_nowrap()
                    .child(lead)
                    .child(keycap(key, cx)),
            );
        }
        if !any {
            keys = keys.child(
                text_line(
                    "dictation-no-shortcuts",
                    Role::Label,
                    i18n::t_in(locale, Key::DictationNoShortcuts),
                )
                .whitespace_normal(),
            );
        }
        let busy = session.is_some_and(|(_, origin, active)| active && origin != Origin::Test);
        let testing = session.is_some_and(|(phase, origin, _)| {
            origin == Origin::Test && matches!(phase, Phase::Arming | Phase::Listening)
        });
        let writing = session.is_some_and(|(phase, _, _)| phase == Phase::Writing);
        let try_label = if stop_id.is_some() {
            Key::DictationStop
        } else if testing {
            Key::DictationTryFinish
        } else {
            Key::DictationTry
        };
        let try_button = kit::design_button(
            "dictation-try",
            i18n::t_in(locale, try_label),
            ActionStyle {
                variant: ActionVariant::Outline,
                disabled_reason: ((busy && stop_id.is_none()) || writing || controller.is_none())
                    .then(|| i18n::t_in(locale, Key::DictationTryBusy).into()),
                ..ActionStyle::default()
            },
            cx,
            move |this, window, cx| {
                if let Some(controller) = this.controller(cx) {
                    // Keep the keyboard here so Esc reaches the test.
                    this.focus.focus(window, cx);
                    controller.update(cx, |ctl, cx| ctl.try_or_stop(stop_id, cx));
                }
            },
        );
        let settings_button = kit::design_button(
            "dictation-configure",
            i18n::t_in(locale, Key::DictationConfigure),
            ActionStyle {
                variant: ActionVariant::Ghost,
                before: Some(crate::ui::icons::SETTINGS),
                ..ActionStyle::default()
            },
            cx,
            |this, _, cx| this.open_settings(cx),
        );
        kit::as_card(div(), cx)
            .id("dictation-status")
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_3)
            .px(kit::SPACE_4)
            .py(kit::SPACE_3)
            .child(
                kit::bro_face(face, px(40.), true, cx).debug_selector(|| "dictation-face".into()),
            )
            .child(
                kit::stack()
                    .flex_grow(1.)
                    .flex_basis(rems(14.))
                    .min_w_0()
                    .gap(kit::SPACE_1)
                    .child(
                        heading("dictation-status-heading", i18n::t_in(locale, heading_key))
                            .text_role(TextRole::Label)
                            .whitespace_normal(),
                    )
                    .child(keys)
                    .children(live),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(try_button)
                    .child(settings_button),
            )
    }

    fn notices(&self, cx: &mut Context<Self>) -> NoticeRows {
        let locale = i18n::locale(cx);
        let mut out = self
            .controller(cx)
            .map(|controller| {
                notice_rows(
                    "dictation-notice",
                    "dictation-notice-open",
                    &controller,
                    locale,
                    cx,
                )
            })
            .unwrap_or_default();
        let config = &self.state.read(cx).config().dictation;
        if !shortcuts::any_enabled(config) {
            out.rows.insert(
                0,
                kit::status_line(
                    "dictation-off-notice",
                    StatusKind::Attention,
                    i18n::t_in(locale, Key::DictationOffNotice),
                    cx,
                )
                .into_any_element(),
            );
        }
        out
    }

    fn delivery_note(
        &self,
        index: usize,
        entry: &DictationEntry,
        muted: gpui::Hsla,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let locale = i18n::locale(cx);
        let key = match &entry.outcome {
            DictationDeliveryRecord::Copied { reason } => {
                copy_key(reason.as_deref().unwrap_or_default())
            }
            DictationDeliveryRecord::SavedOnly { reason } => match reason.as_deref() {
                Some(broscribe_core::dictation::DICTATION_TARGET_BLOCKED) => {
                    if entry.target_app.as_deref() == Some(TEST_TARGET) {
                        Key::DictationNoEditor
                    } else {
                        Key::DictationTargetBlocked
                    }
                }
                Some("secure_field") => Key::DictationProtected,
                Some("delivery_failed") => Key::DictationDeliveryFailed,
                Some("shortcut_interrupted") => Key::DictationShortcutSaved,
                _ => return None,
            },
            DictationDeliveryRecord::Pasted => return None,
        };
        let mut line = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(
                text_line(
                    ("dictation-recent-outcome", index),
                    Role::Label,
                    i18n::t_in(locale, key),
                )
                .text_role(TextRole::Caption)
                .text_color(muted)
                .whitespace_normal(),
            );
        if key == Key::DictationCopyPermissionMissing
            && let Some(controller) = self.controller(cx)
            && !controller.read(cx).is_active()
            && controller
                .read(cx)
                .notices(cx)
                .contains(&Notice::Accessibility)
            && let Some((pane, label)) =
                notice_pane(Notice::Accessibility, controller.read(cx).system_settings())
        {
            line = line.child(kit::text_action(
                ("dictation-recent-permission", index),
                i18n::t_in(locale, label),
                cx,
                move |_, _, cx| controller.update(cx, |ctl, cx| ctl.open_permission(pane, cx)),
            ));
        }
        Some(line)
    }

    fn recent_row(
        &self,
        index: usize,
        entry: &DictationEntry,
        fresh: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let locale = i18n::locale(cx);
        let muted = kit::row_metadata_colour(fresh, cx);
        let copied = self
            .copied
            .as_ref()
            .filter(|(id, _)| *id == entry.id)
            .map(|(_, o)| *o);
        let time = crate::ui::format::local_time_in(locale, &entry.created_at);
        let app: SharedString = match (entry.target_app.as_deref(), &entry.outcome) {
            (Some(TEST_TARGET), DictationDeliveryRecord::SavedOnly { .. }) => {
                i18n::t_in(locale, Key::DictationRecentThisTest).into()
            }
            (Some(INTERNAL_TARGET | "broscribe-app.exe"), _) => crate::menu::TITLE.into(),
            (Some(app), _) => app.to_owned().into(),
            (None, _) => SharedString::default(),
        };
        let original = entry
            .original_text
            .as_ref()
            .filter(|text| !text.is_empty() && **text != entry.text);
        let meta = kit::stack()
            .w(rems(4.5))
            .flex_none()
            .gap_0()
            .child(
                text_line(("dictation-recent-time", index), Role::Label, time)
                    .text_role(TextRole::Mono)
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(muted),
            )
            .when(!app.is_empty(), |meta| {
                meta.child(
                    text_line(("dictation-recent-app", index), Role::Label, app)
                        .text_role(TextRole::Caption)
                        .text_color(muted)
                        .truncate(),
                )
            })
            .when_some(entry.target_language.as_deref(), |el, target| {
                el.child(
                    div()
                        .id(("dictation-recent-target", index))
                        .spoken(
                            Role::Label,
                            i18n::fmt_in(
                                locale,
                                Key::DictationRecentTranslatedInto,
                                &[(
                                    "language",
                                    &crate::ui::format::language_name_in(locale, target),
                                )],
                            ),
                        )
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .text_role(TextRole::Mono)
                        .text_color(muted)
                        .child(
                            gpui::svg()
                                .path(IconName::ArrowRight.path())
                                .size(px(11.))
                                .text_color(muted),
                        )
                        .child(short_code(target)),
                )
            });
        let original = original.map(|original| {
            // Translations already show their source inline.
            let translated = entry.target_language.is_some();
            let expanded = translated || self.expanded_original.as_ref() == Some(&entry.id);
            let toggle = (!translated).then(|| {
                let id = entry.id.clone();
                let label = if expanded {
                    Key::DictationHideOriginal
                } else {
                    Key::DictationShowOriginal
                };
                kit::text_action(
                    ("dictation-recent-toggle-original", index),
                    i18n::t_in(locale, label),
                    cx,
                    move |this, _, cx| {
                        this.expanded_original = (!expanded).then(|| id.clone());
                        cx.notify();
                    },
                )
            });
            let source = entry
                .source_language
                .as_deref()
                .map(short_code)
                .unwrap_or_default();
            let label = if copied == Some(true) {
                Key::DictationCopied
            } else {
                Key::DictationCopyOriginal
            };
            let id = entry.id.clone();
            div()
                .mt(kit::SPACE_1)
                .pl(kit::SPACE_3)
                .border_l_2()
                .border_color(cx.theme().border)
                .flex()
                .flex_wrap()
                .items_baseline()
                .gap(kit::SPACE_2)
                .children(toggle)
                .when(translated && !source.is_empty(), |row| {
                    row.child(
                        text_line(("dictation-recent-source", index), Role::Label, source)
                            .flex_none()
                            .text_role(TextRole::Mono)
                            .text_color(muted),
                    )
                })
                .when(expanded, |row| {
                    row.child(
                        text_line(
                            ("dictation-recent-original", index),
                            Role::Label,
                            original.clone(),
                        )
                        .flex_grow(1.)
                        .flex_basis(rems(10.))
                        .min_w_0()
                        .whitespace_normal()
                        .text_role(TextRole::Caption)
                        .text_color(muted),
                    )
                })
                .child(kit::text_action(
                    ("dictation-recent-copy-original", index),
                    i18n::t_in(locale, label),
                    cx,
                    move |this, _, cx| {
                        let entry = this.entry(&id, cx);
                        if let Some(entry) = entry {
                            this.copy(&entry, true, cx);
                        }
                    },
                ))
        });
        let copy = Button::new(("dictation-recent-copy", index))
            .ghost()
            .small()
            .icon(if copied == Some(false) {
                IconName::Check
            } else {
                IconName::Copy
            })
            .accessibility_label(i18n::t_in(
                locale,
                if copied == Some(false) {
                    Key::DictationCopied
                } else {
                    Key::DictationCopy
                },
            ))
            .tooltip(i18n::t_in(locale, Key::DictationCopy))
            .on_click(cx.listener({
                let id = entry.id.clone();
                move |this, _, _, cx| {
                    if let Some(entry) = this.entry(&id, cx) {
                        this.copy(&entry, false, cx);
                    }
                }
            }));
        let remove = Button::new(("dictation-recent-remove", index))
            .ghost()
            .small()
            .icon(crate::ui::icons::DISMISS)
            .accessibility_label(i18n::t_in(locale, Key::DictationRemove))
            .tooltip(i18n::t_in(locale, Key::DictationRemove))
            .on_click(cx.listener({
                let id = entry.id.clone();
                move |this, _, window, cx| {
                    this.focus.focus(window, cx);
                    if this
                        .retry
                        .as_ref()
                        .is_some_and(|retry| retry.input.id == id)
                    {
                        this.cancel_retry(cx);
                    }
                    if let Some(controller) = this.controller(cx) {
                        controller.update(cx, |ctl, cx| ctl.remove_recent(id.clone(), cx));
                    }
                }
            }));
        let playing = self
            .controller(cx)
            .is_some_and(|ctl| ctl.read(cx).playing() == Some(&entry.id));
        let play = entry.audio_file.is_some().then(|| {
            let id = entry.id.clone();
            let (icon, key) = if playing {
                (crate::ui::icons::STOP, Key::DictationStop)
            } else {
                (crate::ui::icons::PLAY, Key::DictationPlay)
            };
            Button::new(("dictation-recent-play", index))
                .ghost()
                .small()
                .icon(icon)
                .accessibility_label(i18n::t_in(locale, key))
                .tooltip(i18n::t_in(locale, key))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let Some(controller) = this.controller(cx) else {
                        return;
                    };
                    if playing {
                        controller.update(cx, |ctl, cx| ctl.stop_recent(cx));
                    } else if let Some(entry) = this.entry(&id, cx) {
                        controller.update(cx, |ctl, cx| ctl.play_recent(&entry, cx));
                    }
                }))
        });
        div()
            .id(("dictation-recent", index))
            .role(Role::ListItem)
            .flex()
            .flex_wrap()
            .items_start()
            .gap(kit::SPACE_3)
            .py(kit::SPACE_2)
            .px(kit::SPACE_1)
            .border_b_1()
            .border_color(cx.theme().border)
            .when(fresh, |el| el.bg(crate::ui::brand::brand(cx).selected))
            .child(meta)
            .child(
                kit::stack()
                    .flex_grow(1.)
                    .flex_basis(rems(12.))
                    .min_w_0()
                    .gap_0()
                    .children(self.saved_label(index, entry, cx))
                    .child(
                        text_line(
                            ("dictation-recent-text", index),
                            Role::Label,
                            entry.text.clone(),
                        )
                        .whitespace_normal()
                        .text_role(TextRole::Body),
                    )
                    .children(self.delivery_note(index, entry, muted, cx))
                    .children(self.recovery_note(index, entry, cx))
                    .children(original),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap(px(2.))
                    .children(play)
                    .children(self.draft_button(index, entry, cx))
                    .child(copy)
                    .child(remove),
            )
            .children(self.draft_row(index, entry, cx))
            .children(self.retry_row(index, entry, cx))
            .into_any_element()
    }

    fn entry(&self, id: &DictationId, cx: &App) -> Option<DictationEntry> {
        let controller = self.controller(cx)?;
        let controller = controller.read(cx);
        controller
            .recents()?
            .iter()
            .find(|entry| entry.id == *id)
            .cloned()
    }

    fn recents(&self, cx: &mut Context<Self>) -> gpui::Div {
        let locale = i18n::locale(cx);
        let max = self.state.read(cx).config().dictation.history_max;
        let (entries, revision, failure, fresh, issue) = match self.controller(cx) {
            Some(ctl) => {
                let ctl = ctl.read(cx);
                (
                    ctl.recents().map(<[DictationEntry]>::to_vec),
                    ctl.recents_revision(),
                    ctl.recents_failure(),
                    ctl.fresh().cloned(),
                    ctl.recent_issue(),
                )
            }
            None => (None, 0, None, None, None),
        };
        // Unread is not empty: no count and no "nothing dictated yet".
        let read = entries.is_some();
        let entries = entries.unwrap_or_default();
        let count = read.then(|| {
            i18n::fmt_in(
                locale,
                Key::DictationRecentCount,
                &[("n", &entries.len().to_string()), ("max", &max.to_string())],
            )
        });
        let header = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap(kit::SPACE_2)
            .pb(kit::SPACE_2)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(heading(
                "dictation-recent-heading",
                i18n::t_in(locale, Key::DictationRecentHeading),
            ))
            .children(count.map(|count| {
                text_line("dictation-recent-count", Role::Label, count)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
            }))
            .child(div().flex_1())
            .child(kit::text_action(
                "dictation-change-limit",
                i18n::t_in(locale, Key::DictationChangeLimit),
                cx,
                |this, _, cx| this.open_settings(cx),
            ));
        let mut section = kit::stack().items_stretch().gap_0().child(header);
        if let Some(issue) = issue {
            let key = match issue {
                RecentIssue::Play => Key::DictationPlayFailed,
                RecentIssue::Remove => Key::DictationRemoveFailed,
            };
            section = section.child(div().pt(kit::SPACE_2).child(kit::status_line(
                "dictation-recent-issue",
                StatusKind::Failed,
                i18n::t_in(locale, key),
                cx,
            )));
        }
        let line = match failure {
            // Reading again cannot help; clearing it in Settings does.
            Some(RecentsFailure::Damaged) => Some(
                kit::stack()
                    .items_start()
                    .gap(kit::SPACE_2)
                    .child(kit::status_line(
                        "dictation-recent-failed",
                        StatusKind::Failed,
                        i18n::t_in(locale, Key::DictationRecentDamaged),
                        cx,
                    ))
                    .child(kit::text_action(
                        "dictation-recent-clear",
                        i18n::t_in(locale, Key::DictationRecentOpenClear),
                        cx,
                        |this, _, cx| this.open_settings(cx),
                    )),
            ),
            Some(RecentsFailure::Unavailable) => Some(kit::retry_line(
                "dictation-recent-failed",
                i18n::t_in(locale, Key::DictationRecentFailed),
                cx,
                |this, _, cx| {
                    if let Some(controller) = this.controller(cx) {
                        controller.update(cx, |ctl, cx| ctl.refresh_recents(cx));
                    }
                },
            )),
            None => None,
        };
        section = section.children(line.map(|line| div().pt(kit::SPACE_2).child(line)));
        if entries.is_empty() {
            return section.when(read, |section| {
                section.child(
                    text_line(
                        "dictation-recent-empty",
                        Role::Label,
                        i18n::t_in(locale, Key::DictationRecentEmpty),
                    )
                    .py(kit::SPACE_4)
                    .whitespace_normal()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                )
            });
        }
        let rows: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let fresh = fresh.as_ref() == Some(&entry.id);
                self.recent_row(index, entry, fresh, cx)
            })
            .collect();
        section.child(
            kit::stack()
                // A new row at the same index must never inherit an old press.
                .id(("dictation-recent-list", revision))
                .role(Role::List)
                .gap_0()
                .children(rows),
        )
    }
}

impl Focusable for DictationView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DictationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.visit.is_none() {
            self.visit = Some(self.state.read(cx).route_visit());
            self.arrived(cx);
        }
        self.drop_stale_actions(cx);
        // Keep failures visible even when the triggering row is several
        // screens down. Never move focus on an asynchronous completion.
        let issue = self.recent_issue.map(|key| {
            kit::status_line(
                "dictation-retry-issue",
                StatusKind::Failed,
                i18n::t(key, cx),
                cx,
            )
            .mx(kit::SPACE_4)
            .mt(kit::SPACE_2)
            .flex_none()
            .child(kit::text_action(
                "dictation-retry-dismiss",
                i18n::t(Key::CommonDismiss, cx),
                cx,
                |this, window, cx| {
                    this.focus.focus(window, cx);
                    this.recent_issue = None;
                    cx.notify();
                },
            ))
        });
        let notices = self.notices(cx);
        let body = kit::stack()
            .w_full()
            .max_w(rems(42.5))
            .mx_auto()
            .items_stretch()
            .gap(kit::SPACE_6)
            .p(kit::SPACE_6)
            .child(self.status_card(notices.needs_permission, cx))
            .children(notices.rows)
            .child(self.temporary_card(cx))
            .child(self.spellings_panel(cx))
            .child(self.recents(cx));
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .children(issue)
            .child(
                kit::scroll_y("dictation-page")
                    .debug_selector(|| "dictation-page".into())
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests;
