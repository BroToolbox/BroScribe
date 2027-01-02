//! ACC-24: every transient editor, popover, dialog and inline form closes on
//! Escape and returns focus to its opener.
//!
//! The test reads the app's shipping sources with `syn` and finds every place
//! that opens one: `Popover::new`, `window.open_dialog`,
//! `window.open_alert_dialog`, `kit::confirm_dialog`, text fields and menus.
//! [`SURFACES`] records each opener and its Escape behavior. A new call to a
//! tracked constructor fails the test until the registry accounts for it.

use std::collections::BTreeMap;

use syn::visit::{self, Visit};

use super::scroll_regions::test_only;

/// What opens the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Opener {
    /// gpui-component `Popover::new`.
    Popover,
    /// `window.open_dialog`.
    Dialog,
    /// `window.open_alert_dialog`.
    AlertDialog,
    /// `kit::confirm_dialog`: Cancel focused, Escape and ⌘. cancel.
    Confirm,
    /// A text field (`InputState::new`).
    Field,
    /// A kit menu (`kit::Menu`), including submenus and context menus:
    /// Escape closes it and returns to what opened it.
    Menu,
}

use Opener::{AlertDialog, Confirm, Dialog, Field, Menu, Popover};

/// Each field is either persistent, dismissed by the named parent, or
/// dismissed by an editor-specific handler. Dialogs and popovers use their
/// component's Escape behavior unless a view overrides it.
#[derive(Clone, Copy)]
enum Escape {
    Component,
    SharedConfirmation,
    In(&'static str),
    Persistent,
}

use Escape::{Component, In, Persistent, SharedConfirmation};

type Surface = (&'static str, &'static str, Opener, usize, Escape);

#[rustfmt::skip]
const SURFACES: &[Surface] = &[
    ("visual_session/chooser.rs", "new", Field, 1, In("Visual chooser")),
    ("menu.rs", "append_popup_entries", Menu, 1, Component),
    ("menu.rs", "show_shortcut_dialog", Dialog, 1, Component),
    ("ui.rs", "new", Field, 1, Persistent),
    ("ui.rs", "open_main_menu", Menu, 1, Component),
    ("views/search/screen.rs", "toggle_screen", Field, 1, In("Seen on screen")),
    ("views/search/screen.rs", "screen_request", Field, 1, In("Screen draft")),
    ("views/actions/mod.rs", "new", Field, 1, Persistent),
    ("views/actions/editor.rs", "begin", Field, 1, In("Action form")),
    ("views/actions/editor.rs", "confirm_delete", Confirm, 1, SharedConfirmation),
    ("views/actions/render.rs", "options", Menu, 1, Component),
    ("views/activity/actions.rs", "confirm_cleanup_dismissal_with_actions", Confirm, 1, SharedConfirmation),
    ("views/activity/actions.rs", "confirm_recording_discard", Confirm, 1, SharedConfirmation),
    // The kit date field's calendar: a kit popover (Escape returns to its
    // button; actions_date_filter_popover_tab_reveals_and_escape_returns).
    ("ui/kit/date_field.rs", "new", Popover, 1, Component),
    ("ui.rs", "sync_import_dialog", Dialog, 1, Component),
    ("ui/kit.rs", "confirm_dialog", AlertDialog, 1, Component),
    // The kit's menu hosts: a button's menu, a right click's and a view's
    // (round 16): Escape and Tab close the menu on its opener
    // (r16_meeting_more_menu_is_named_counted_and_separated,
    // r16_main_menu_is_named_counted_and_tab_closes_it).
    ("ui/kit/menu.rs", "opens_menu", Menu, 1, Component),
    ("ui/kit/menu.rs", "render", Menu, 2, Component),
    ("ui/kit/menu.rs", "show", Menu, 1, Component),
    ("ui/windows.rs", "quit_dialog", Confirm, 1, SharedConfirmation),
    ("views/delete_meeting.rs", "present", Confirm, 1, SharedConfirmation),
    // The dictation popup's language search: Esc closes the list and
    // returns focus to the popup (the_translate_chip_searches_languages_and_escape_closes_the_list_first).
    ("views/dictation/popup.rs", "new", Field, 1, In("Dictation popup language list")),
    ("views/generate.rs", "credit_instructions", Popover, 1, Component),
    ("views/generate.rs", "new", Field, 2, In("Run options")),
    ("views/generate.rs", "open_options", Dialog, 1, Component),
    ("views/generate.rs", "options_trigger", Popover, 1, Component),
    ("views/import_sheet.rs", "new", Field, 3, In("Import dialog and result Find")),
    ("views/settings/dictation.rs", "confirm_clear_recents", Confirm, 1, SharedConfirmation),
    ("views/settings/integrations.rs", "account_menu", Menu, 1, Component),
    ("views/settings/integrations.rs", "ensure_direct_inputs", Field, 1, Persistent),
    ("views/settings/integrations.rs", "open_catalog", Dialog, 1, Component),
    ("views/settings/integrations.rs", "open_confirmation", Confirm, 1, SharedConfirmation),
    ("views/settings/integrations.rs", "open_delegated", Dialog, 1, Component),
    ("views/settings/integrations.rs", "open_delegated", Field, 2, In("delegated calendar dialog")),
    ("views/settings/integrations.rs", "secret_input", Field, 1, Persistent),
    ("views/library/render.rs", "filters_button", Popover, 1, Component),
    ("views/library/render.rs", "import_run_row", Menu, 1, Component),
    ("views/library/render.rs", "import_split_button", Menu, 1, Component),
    ("views/library/mod.rs", "show_row_menu", Menu, 1, Component),
    ("views/library/mod.rs", "new_with_embedded", Field, 1, Persistent),
    ("views/meeting/document.rs", "new", Field, 1, In("Saved meeting notes")),
    ("views/meeting/mod.rs", "new", Field, 3, In("Add tag, Find in transcript and Replace with")),
    ("views/meeting/mod.rs", "new", Popover, 2, Component),
    ("views/meeting/document.rs", "confirm_pending_notes", Confirm, 1, SharedConfirmation),
    ("views/meeting/follow_up.rs", "present_follow_up", Dialog, 1, Component),
    ("views/meeting/questions.rs", "present_question", Dialog, 1, Component),
    ("views/meeting/questions.rs", "present_question", Field, 1, In("Interval question")),
    ("views/meeting/passages.rs", "present_passages", Dialog, 1, Component),
    ("views/meeting/passages.rs", "reread_menu", Menu, 1, Component),
    ("views/meeting/mod.rs", "present_export_from", Dialog, 1, Component),
    ("views/meeting/mod.rs", "start_rename_from", Field, 1, In("Rename meeting")),
    ("views/meeting/header.rs", "more_menu", Menu, 1, Component),
    ("views/meeting/recording_actions.rs", "confirm_stop_keeping", Confirm, 1, SharedConfirmation),
    ("views/meeting/recording_actions.rs", "show_delete_recording_confirmation", Confirm, 1, SharedConfirmation),
    ("views/meeting/recording_actions.rs", "confirm_transcription", Confirm, 1, SharedConfirmation),
    ("views/meeting/overview.rs", "action_controls", Menu, 1, Component),
    ("views/meeting/overview.rs", "action_controls", Popover, 1, Component),
    ("views/meeting/overview.rs", "overview_actions", Menu, 2, Component),
    ("ui/naming_popover.rs", "open", Popover, 1, Component),
    ("views/meeting/saved_transcript.rs", "bookmark_line", Dialog, 1, Component),
    ("views/meeting/saved_transcript.rs", "bookmark_line", Field, 1, In("Bookmark dialog")),
    ("views/meeting/saved_transcript.rs", "open_transcript_menu", Menu, 1, Component),
    ("views/meeting/saved_transcript.rs", "open_transcript_text_edit", Field, 1, In("Transcript text editor")),
    ("views/meeting/speakers.rs", "open_speaker_menu", Menu, 2, Component),
    ("views/meeting/speakers.rs", "toggle_speaker_details", Popover, 1, Component),
    ("views/panel/dock_view.rs", "person_actions", Menu, 1, Component),
    ("views/panel/view/render.rs", "track_problems", Popover, 1, Component),
    ("views/panel/view/render.rs", "open_more_menu", Menu, 1, Component),
    ("views/panel/view/render.rs", "show_window_help", Dialog, 1, Component),
    // The Live view's title for the next recording (P10-U1).
    ("views/panel/view/live.rs", "new", Field, 1, Persistent),
    ("views/panel/view.rs", "confirm_draft_close", Confirm, 1, SharedConfirmation),
    ("views/panel/view.rs", "new", Field, 2, Persistent),
    ("views/panel/view.rs", "show_transcript_menu", Menu, 1, Component),
    ("views/panel/view.rs", "present_discard", Confirm, 1, SharedConfirmation),
    ("views/panel/view.rs", "present_journal_resolution", Confirm, 1, SharedConfirmation),
    ("views/panel/view.rs", "present_partial_rescue", Confirm, 1, SharedConfirmation),
    ("views/panel/view.rs", "sync_titles", Field, 1, In("recording title editor")),
    ("views/people/mod.rs", "ask_forget_from", Confirm, 1, SharedConfirmation),
    ("views/people/mod.rs", "open_row_menu", Menu, 1, Component),
    ("views/people/mod.rs", "new", Popover, 1, Component),
    ("views/people/sections.rs", "directory_popover", Popover, 1, Component),
    ("views/people/own_voice.rs", "open_own_voice", Dialog, 1, Component),
    ("views/people/mod.rs", "new", Field, 1, In("directory popover")),
    ("views/people/mod.rs", "new", Field, 1, Persistent),
    ("views/people/editor.rs", "open_editor", Field, 6, In("person editor")),
    ("views/person_picker.rs", "new_unfocused", Field, 1, In("person picker")),
    ("views/settings/providers.rs", "confirm_provider_action", Confirm, 1, SharedConfirmation),
    ("views/settings/providers.rs", "masked_key_input", Field, 1, Persistent),
    ("views/settings/providers.rs", "open_http_form", Dialog, 1, Component),
    ("views/settings/providers.rs", "open_http_form", Field, 1, In("provider dialog")),
    ("views/settings/providers.rs", "open_other_model", Field, 1, In("Other model form")),
    ("views/settings/providers.rs", "show_terms", Confirm, 1, SharedConfirmation),
    ("views/today/mod.rs", "new", Popover, 1, Component),
    ("views/review/identity.rs", "confirm_merge", Confirm, 1, SharedConfirmation),
    ("views/review/mod.rs", "open_row_menu", Menu, 1, Component),
    ("views/review/short_reviews.rs", "confirm_short_dismissal", Confirm, 1, SharedConfirmation),
    ("views/settings/agents.rs", "ensure_tools_search", Field, 1, In("MCP tools picker")),
    ("views/settings/maintenance.rs", "confirm_maintenance", Confirm, 1, SharedConfirmation),
    ("views/settings/mod.rs", "confirm_enrollment_delete", Confirm, 1, SharedConfirmation),
    ("views/settings/mod.rs", "confirm_library", Confirm, 1, SharedConfirmation),
    ("views/settings/mod.rs", "confirm_model_removal", Confirm, 1, SharedConfirmation),
    ("views/settings/mod.rs", "new_embedded", Field, 4, Persistent),
    ("views/settings/mod.rs", "open_retention_confirm_dialog", Confirm, 1, SharedConfirmation),
    ("views/settings/mod.rs", "request_model", Confirm, 1, SharedConfirmation),
    // Escape downloads nothing (download_all_asks_once_for_every_unverified_licence).
    ("views/settings/mod.rs", "start_batch_download", Confirm, 1, SharedConfirmation),
    ("views/settings/mod.rs", "resolve_exit_draft", AlertDialog, 1, Component),
    ("views/settings/speaker_grouping.rs", "new", Field, 2, In("Custom speaker grouping")),
    ("views/settings/speaker_naming.rs", "new", Field, 3, In("Custom speaker naming")),
    ("views/settings/uninstall.rs", "open_uninstall", AlertDialog, 1, Component),
    ("views/setup/render/chrome.rs", "all_steps", Menu, 1, Component),
    ("views/setup/mod.rs", "new", Field, 3, In("Setup Assistant")),
    ("views/settings/templates.rs", "confirm_template_change", Confirm, 1, SharedConfirmation),
    ("views/settings/templates.rs", "mount_editor", Dialog, 1, Component),
    ("views/settings/templates.rs", "open_editor", Field, 4, In("template editor dialog")),
    ("views/settings/speech_models.rs", "confirm_orphan_removal", Confirm, 1, SharedConfirmation),
    ("views/settings/templates.rs", "request_editor_close", Confirm, 1, SharedConfirmation),
    ("views/settings/update.rs", "open_replacement", Confirm, 1, SharedConfirmation),
];

/// One opener found in the sources: file, enclosing function, kind.
pub(super) type Found = (String, String, Opener);

#[derive(Default)]
struct Openers {
    functions: Vec<String>,
    found: Vec<(String, Opener)>,
}

impl Openers {
    fn record(&mut self, opener: Opener) {
        let function = self.functions.last().cloned().unwrap_or_default();
        self.found.push((function, opener));
    }
}

impl<'ast> Visit<'ast> for Openers {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            visit::visit_item_impl(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            self.functions.push(item.sig.ident.to_string());
            visit::visit_item_fn(self, item);
            self.functions.pop();
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            self.functions.push(item.sig.ident.to_string());
            visit::visit_impl_item_fn(self, item);
            self.functions.pop();
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func {
            let names: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            let tail: Vec<&str> = names.iter().rev().take(2).map(String::as_str).collect();
            match tail.as_slice() {
                ["new", "Popover" | "KitPopover"] => self.record(Opener::Popover),
                ["new", "InputState" | "TextareaState"] => self.record(Opener::Field),
                ["open" | "open_below", "RowPopup"] | ["open", "Menu"] => self.record(Opener::Menu),
                ["confirm_dialog", ..] => self.record(Opener::Confirm),
                _ => {}
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        match call.method.to_string().as_str() {
            "open_dialog" => self.record(Opener::Dialog),
            "open_alert_dialog" => self.record(Opener::AlertDialog),
            "opens_menu" | "opens_context_menu" | "submenu" => {
                self.record(Opener::Menu);
            }
            _ => {}
        }
        visit::visit_expr_method_call(self, call);
    }
}

pub(super) fn found_openers(name: &str, file: &syn::File) -> impl Iterator<Item = Found> {
    let mut openers = Openers::default();
    openers.visit_file(file);
    openers
        .found
        .into_iter()
        .map(move |(function, opener)| (name.to_owned(), function, opener))
}

fn count(items: impl IntoIterator<Item = Found>) -> BTreeMap<Found, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(item).or_default() += 1;
    }
    counts
}

#[test]
fn every_transient_editor_closes_on_escape() {
    let found = count(super::tests::SOURCE_CHECKS.openers.iter().cloned());
    let listed = count(
        SURFACES
            .iter()
            .flat_map(|&(file, function, opener, n, escape)| {
                match (opener, escape) {
                    (Field, In(parent)) => assert!(!parent.is_empty()),
                    (Field, Persistent)
                    | (Confirm, SharedConfirmation)
                    | (Dialog | AlertDialog | Popover | Menu, Component) => {}
                    _ => panic!("Missing Escape behavior for {file}::{function}"),
                }
                std::iter::repeat_n((file.to_owned(), function.to_owned(), opener), n)
            }),
    );
    let mut missing = Vec::new();
    for (key, n) in &found {
        let have = listed.get(key).copied().unwrap_or(0);
        if have < *n {
            missing.push(format!(
                "    surface({:?}, {:?}, {:?}, …), // {} unlisted",
                key.0,
                key.1,
                key.2,
                n - have
            ));
        }
    }
    let stale: Vec<_> = listed
        .iter()
        .filter(|(key, n)| found.get(*key).copied().unwrap_or(0) < **n)
        .map(|(key, _)| format!("{key:?}"))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "every transient surface needs Escape and a test that proves it.\n\
         Unlisted openers:\n{}\nListed but not found:\n{}",
        missing.join("\n"),
        stale.join("\n")
    );
}

#[test]
fn an_opener_that_can_ship_is_found_even_when_its_cfg_mentions_test() {
    let file = syn::parse_file(
        r#"
        #[cfg(any(test, unix))]
        fn shipping() { window.open_dialog(cx, build); }
        #[cfg(feature = "latest")]
        fn feature() { window.open_dialog(cx, build); }
        #[cfg(all(test, unix))]
        fn fixture() { window.open_dialog(cx, build); }
        "#,
    )
    .unwrap();
    let mut openers = Openers::default();
    openers.visit_file(&file);
    assert_eq!(
        openers.found,
        [
            ("shipping".to_owned(), Dialog),
            ("feature".to_owned(), Dialog)
        ]
    );
}

/// Mounted checks shared by the Escape tests here and in the views.
pub(crate) mod check {
    use gpui::component::WindowExt as _;
    use gpui::{FocusHandle, VisualTestContext};

    /// A dialog is open; Escape closes it and focus is back on `opener`.
    pub(crate) fn escape_closes_dialog(vcx: &mut VisualTestContext, opener: &FocusHandle) {
        vcx.run_until_parked();
        assert!(
            vcx.update(|window, cx| window.has_active_dialog(cx)),
            "the dialog is open"
        );
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx), "Escape closed the dialog");
            assert!(opener.is_focused(window), "focus is back on the opener");
        });
    }

    /// The focused element's ID as the accessibility tree records it
    /// (`Name("tag")`, `NamedInteger("tag", 0)`), if it has one.
    pub(crate) fn focused_element(vcx: &mut VisualTestContext) -> Option<String> {
        vcx.update(|window, cx| {
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json()?).ok()?;
            let focus = tree["gpui_focus"].as_str()?;
            tree["nodes"][focus]["element_id"]
                .as_str()
                .map(str::to_owned)
        })
    }

    /// Simulate a native key press and release for controls that activate on release.
    pub(crate) fn press(visual: &mut gpui::VisualTestContext, key: &'static str) {
        let keystroke = gpui::Keystroke::parse(key).unwrap();
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
    }

    /// Whether an element with the ID `id` is drawn, by the accessibility
    /// tree (element IDs as the app writes them: `tag`, `tag-0`).
    pub(crate) fn drawn(vcx: &mut VisualTestContext, id: &str) -> bool {
        vcx.update(|window, cx| {
            !crate::ui::a11y_tree::draw_and_read(window, cx)
                .all(id)
                .is_empty()
        })
    }
}

/// A focusable opener for surfaces opened outside any view.
struct OpenerView {
    focus: gpui::FocusHandle,
}

impl gpui::Render for OpenerView {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use gpui::{InteractiveElement as _, ParentElement as _, Styled as _};
        gpui::div()
            .id("opener")
            .track_focus(&self.focus)
            .size_full()
            .child("Synthetic opener")
    }
}

/// The Keyboard shortcuts dialog closes on Escape and gives focus back.
#[gpui::test]
fn keyboard_shortcuts_dialog_closes_on_escape(cx: &mut gpui::TestAppContext) {
    use gpui::AppContext as _;
    cx.set_platform_info(gpui::PlatformInfo {
        os: gpui::OperatingSystem::Mac,
        target: gpui::PlatformTarget::Native,
    });
    cx.update(|cx| {
        super::theme::init(cx);
        cx.bind_keys(super::keymap::key_bindings_for(
            broscribe_platform::HostPlatform::MacOs,
            cx,
        ));
    });
    let opener = cx.update(|cx| cx.focus_handle());
    let (_, vcx) = cx.add_window_view({
        let opener = opener.clone();
        move |window, cx| {
            let view = cx.new(|_| OpenerView { focus: opener });
            gpui::component::Root::new(view, window, cx)
        }
    });
    vcx.update(|window, cx| {
        opener.focus(window, cx);
        crate::menu::show_shortcuts(window.window_handle(), cx);
    });
    vcx.run_until_parked();
    assert!(check::drawn(vcx, "shortcuts-title"));
    check::escape_closes_dialog(vcx, &opener);

    vcx.update(|window, cx| crate::menu::show_shortcuts(window.window_handle(), cx));
    vcx.run_until_parked();
    assert!(check::drawn(vcx, "shortcuts-title"));
    vcx.simulate_keystrokes("cmd-.");
    vcx.run_until_parked();
    vcx.update(|window, _| assert!(opener.is_focused(window)));
    assert!(!check::drawn(vcx, "shortcuts-title"));
}
