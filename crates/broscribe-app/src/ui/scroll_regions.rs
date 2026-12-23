//! Keyboard focus in scroll areas, by construction (docs/design.md,
//! "Keyboard focus in scroll areas").
//!
//! The test reads the app's shipping sources with `syn` and checks:
//!
//! 1. Nothing scrolls outside the kit: no bare `overflow_*_scroll`, toolkit
//!    scrollbar container or GPUI list outside `ui/kit/focus_scroll.rs`.
//! 2. No dialog puts content in the toolkit's own scrolling body; dialogs use
//!    `kit::DialogBody::scroll_body`.
//! 3. A native toolkit control that the kit does not wrap is a reveal target
//!    in the function that builds it.
//! 4. Every kit scroll area is listed in [`REGIONS`] with the Tab-through
//!    test that covers it, and that test names the region and runs the
//!    harness on it. A new scroll area fails here until it has a test.
//! 5. An area that holds only text is built as a text region (it becomes a
//!    named, keyboard-scrollable Tab stop while its text overflows) with the
//!    name its entry gives; one that a focusable owner scrolls with its keys
//!    names that owner.
//! 6. Every list's state comes from `kit::list_state`, which lays out rows
//!    past the viewport so the wheel reaches every row.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use syn::visit::{self, Visit};

/// How a region is covered.
#[derive(Clone, Copy)]
enum Cover {
    /// `kit::assert_tab_region` walks it at Standard and Largest.
    Tab(&'static str),
    /// Only text scrolls here: (test, accessible name). The area is a
    /// `text_region` (or `scroll_text_body`) with this name, and
    /// `kit::assert_text_region` proves it is one keyboard-scrollable Tab
    /// stop while its text overflows and none while it fits.
    TextOnly(&'static str, &'static str),
    /// A list whose focusable owner moves through it with its keys: (test,
    /// the owner's accessible name). `kit::assert_owned_region` proves no
    /// stop is inside and that the owner's keys reach both ends.
    Owned(&'static str, &'static str),
}

use Cover::{Owned, Tab, TextOnly};

/// (file, function that builds the area, region name the harness sees, test)
#[rustfmt::skip]
const REGIONS: &[(&str, &str, &str, Cover)] = &[
    ("menu.rs", "show_shortcut_dialog", "shortcuts-dialog-body", TextOnly("shortcuts_dialog_scrolls_only_text", "Keyboard shortcut list")),
    ("views/settings/update.rs", "main_card", "main-update-card", TextOnly("main_card_keyboard_reaches_controls_and_installation_status", "Updates")),
    ("ui.rs", "render", "startup-error", Tab("r13_launch_windows_tab_reveal_their_actions")),
    ("ui.rs", "render", "maintenance", Tab("r13_launch_windows_tab_reveal_their_actions")),
    ("ui.rs", "render", "already-running", Tab("r13_launch_windows_tab_reveal_their_actions")),
    ("ui.rs", "app_banners", "app-banners", TextOnly("r101_low_disk_banner_scrolls_by_keyboard_at_largest", "Notices")),
    ("ui/sidebar.rs", "render_sidebar", "sidebar", Tab("r13_banner_stack_and_sidebar_tab_reveal_their_controls")),
    ("ui/sidebar.rs", "render_settings_sidebar", "settings-sidebar-pages", Owned("main_window_settings_shell_and_guards", "Settings panes")),
    ("ui.rs", "sync_import_dialog", "import-dialog-body", Tab("r13_import_dialog_tab_reveals_the_form_through_both_scroll_areas")),
    ("ui/kit.rs", "confirm_dialog", "confirm-dialog-body", TextOnly("confirm_dialog_body_tab_reveals_its_recovery_action", "Explanation")),
    ("ui/naming_popover.rs", "open", "speaker-naming", Tab("r13_meeting_dialogs_and_popovers_tab_reveal_their_controls")),
    ("ui/kit/date_field.rs", "new", "actions-dates-popover-panel", Tab("actions_date_filter_popover_tab_reveals_and_escape_returns")),
    ("views/about.rs", "render", "about", Tab("integ15_about_tab_reveals_licences_and_diagnostics")),
    ("views/actions/render.rs", "pane", "actions-rows", Tab("actions_tab_reveals_virtual_row_controls")),
    ("views/actions/render.rs", "render", "actions-page", Tab("r13_empty_actions_page_tab_reveals_its_action")),
    ("views/activity/render.rs", "render_page", "activity-page", Tab("activity_page_scrolls_confirms_preserves_feedback_and_fences_late_focus")),
    ("views/dictation/mod.rs", "render", "dictation-page", Tab("dictation_tab_reveals_its_controls_and_fits_french_at_880")),
    ("views/dictation/popup.rs", "language_list", "dictation-popup-language-rows", Owned("arrows_move_through_the_list_and_enter_picks", "Search languages")),
    ("views/panel/view/live.rs", "render_live", "live-page", Tab("interim_pages_tab_reveal_controls_and_scroll_safely")),
    ("views/generate.rs", "credit_instructions", "credit-instructions-text", TextOnly("about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport", "Custom instructions")),
    ("views/generate.rs", "open_options", "generate-options-dialog-body", Tab("r13_run_options_dialog_tab_reveals_every_option")),
    ("views/generate.rs", "popover_form", "generate-options-popover-body", Tab("run_options_form_reveals_every_tab_stop")),
    ("views/import_sheet/render.rs", "paths_list", "import-paths-list", Tab("import_sheet_paths_list_tab_reveals_controls")),
    ("views/import_sheet/render.rs", "result", "import-text", TextOnly("import_page_uses_one_private_result_for_copy_all_exports_and_save", "Transcript")),
    ("views/import_sheet/render.rs", "render", "import-sheet-body", Tab("integ15_import_tab_reveals_form_controls")),
    ("views/import_sheet/render.rs", "submitted", "import-submitted-list", Owned("import_sheet_submitted_list_scrolls_many_runs", "Items to import")),
    ("views/library/render.rs", "filters_button", "library-filter-fields", Tab("r13_meetings_filter_popover_tab_reveals_every_field")),
    ("views/library/render.rs", "import_rows", "library-import-run-list", Tab("r13_meetings_tokens_and_imports_tab_reveal_their_controls")),
    ("views/library/render.rs", "meeting_list", "library-meetings-list", Owned("r13_meetings_empty_page_and_rows_keep_tab_focus_visible", "Meetings")),
    ("views/library/render.rs", "render", "library", Tab("r13_meetings_tokens_and_imports_tab_reveal_their_controls")),
    ("views/library/render.rs", "render", "library-empty-scroll", Tab("r13_meetings_empty_page_and_rows_keep_tab_focus_visible")),
    ("views/library/render.rs", "render", "library-filter-tokens", Tab("r13_meetings_tokens_and_imports_tab_reveal_their_controls")),
    ("views/library/render.rs", "waiting_section", "library-waiting-list", Tab("p3c_meetings_waiting_list_tab_reveals_controls")),
    ("views/meeting/follow_up.rs", "render", "follow-up-body", Tab("follow_up_opens_only_on_request_and_excludes_private_notes")),
    ("views/meeting/render.rs", "render", "notes-scroll", Tab("document_matrix_keeps_each_pane_reachable")),
    ("views/meeting/about.rs", "section_card", "enrichment-content", Tab("about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport")),
    ("views/meeting/mod.rs", "present_export_from", "export-dialog-body", Tab("r13_meeting_dialogs_and_popovers_tab_reveal_their_controls")),
    ("views/meeting/mod.rs", "new", "meeting-recording-retention-panel", Tab("recording_keep_menu_and_popover_round_trip_with_undo_and_retention")),
    ("views/meeting/mod.rs", "new", "more-recording-retention-panel", Tab("recording_keep_menu_and_popover_round_trip_with_undo_and_retention")),
    ("views/meeting/saved_transcript.rs", "line_naming_panel", "line-naming-content", Tab("r13_meeting_dialogs_and_popovers_tab_reveal_their_controls")),
    ("views/meeting/saved_transcript.rs", "line_draft_rows", "line-drafts", Tab("many_kept_lines_leave_the_transcript_its_room")),
    ("views/meeting/saved_transcript.rs", "transcript", "transcript-rows", Tab("r13_meeting_dialogs_and_popovers_tab_reveal_their_controls")),
    ("views/meeting/speakers.rs", "toggle_speaker_details", "speaker-details-popover", Tab("r13_meeting_dialogs_and_popovers_tab_reveal_their_controls")),
    ("views/meeting/templates.rs", "render", "templates-content", Tab("about_tab_reveals_controls_inside_a_summary_taller_than_the_viewport")),
    ("views/panel/view/render.rs", "show_window_help", "recording-about-body", TextOnly("recording_about_scrolls_and_escapes_to_more", "Recording controls help")),
    ("views/panel/view/render.rs", "render", "panel-header-scroll", Tab("integ15_details_tab_reveals_recording_controls")),
    ("views/panel/view/render.rs", "transcript_card", "panel-transcript-notices", TextOnly("r13_recording_panel_scroll_areas_tab_reveal_their_controls", "Transcript notices")),
    ("views/panel/view/render.rs", "transcript_card", "live-transcript-empty-scroll", TextOnly("r13_recording_panel_scroll_areas_tab_reveal_their_controls", "Live transcript status")),
    ("views/panel/view/render.rs", "render", "recording-panel-page", Tab("integ15_details_tab_reveals_recording_controls")),
    ("views/panel/view/render.rs", "render", "recording-panel", Tab("r13_recording_panel_scroll_areas_tab_reveal_their_controls")),
    ("views/panel/view/render.rs", "render", "panel-attention", Tab("r13_recording_panel_scroll_areas_tab_reveal_their_controls")),
    ("views/panel/view/render.rs", "render", "live-page-scroll", Tab("r13_recording_panel_scroll_areas_tab_reveal_their_controls")),
    ("views/panel/view/render.rs", "render", "live-transcript-rows", Owned("r13_recording_panel_scroll_areas_tab_reveal_their_controls", "Live transcript")),
    ("views/people/mod.rs", "new", "person-more-popover", Tab("r13_people_panes_and_popovers_tab_reveal_their_controls")),
    ("views/people/own_voice.rs", "render_own_voice", "own-voice-dialog-body", Tab("r13_own_voice_dialog_tab_reveals_every_voice")),
    ("views/people/own_voice.rs", "render_own_voice", "own-voice-dialog-scroll", Tab("r13_own_voice_dialog_tab_reveals_every_voice")),
    ("views/people/render.rs", "render_detail", "person-detail", Tab("r12_person_trailing_links_reveal_their_own_bounds")),
    ("views/people/render.rs", "render_detail", "person-detail", Tab("r13_people_panes_and_popovers_tab_reveal_their_controls")),
    ("views/people/sections.rs", "render_directory", "person-directory-content", Tab("r13_people_panes_and_popovers_tab_reveal_their_controls")),
    ("views/people/render.rs", "render", "people-empty", Tab("r13_people_panes_and_popovers_tab_reveal_their_controls")),
    ("views/people/render.rs", "render_list", "people-rows", Owned("r13_people_panes_and_popovers_tab_reveal_their_controls", "People")),
    ("views/person_picker.rs", "render", "person-picker-list", Owned("r13_meeting_dialogs_and_popovers_tab_reveal_their_controls", "Name for")),
    ("views/review/focus/render.rs", "render_focus", "identify-card", Tab("review_and_identify_tab_reveal_scroll_controls")),
    ("views/review/render/list.rs", "list_rows", "review-rows", Tab("r13_long_review_queue_tab_reveals_row_controls")),
    ("views/review/render.rs", "render", "review-scroll", Tab("review_and_identify_tab_reveal_scroll_controls")),
    ("views/search/render.rs", "render", "search-view", Tab("r13_search_results_keep_tab_focus_visible")),
    ("views/search/render.rs", "render", "search-rows", Owned("r13_search_results_keep_tab_focus_visible", "Search results")),
    ("views/settings/integrations.rs", "catalog_dialog", "calendar-chooser-scroll", Tab("r13_calendar_dialogs_tab_reveal_every_control")),
    ("views/settings/integrations.rs", "open_catalog", "calendar-chooser-dialog-body", Tab("r13_calendar_dialogs_tab_reveal_every_control")),
    ("views/settings/integrations.rs", "open_delegated", "calendar-delegated-body", Tab("r13_calendar_dialogs_tab_reveal_every_control")),
    ("views/settings/providers.rs", "open_http_form", "provider-setup-body", Tab("r13_provider_setup_dialog_tab_reveals_every_field")),
    ("views/settings/render.rs", "render_window_page", "settings-page-content", Tab("settings_tab_reveals_controls_in_every_pane_at_both_sizes")),
    ("views/settings/render_maintenance.rs", "maintenance_feedback", "settings-retention-result", TextOnly("r93_storage_two_result_receipt_reaches_start_and_both_rows_at_largest", "Retention result")),
    ("views/settings/templates.rs", "mount_editor", "template-editor-body", Tab("r13_template_editor_tab_reveals_every_control_and_leaves_the_instructions")),
    ("views/settings/uninstall.rs", "open_uninstall", "uninstall-body", Tab("r13_uninstall_dialog_and_pane_list_tab_reveal_their_controls")),
    ("views/settings/uninstall.rs", "open_uninstall", "uninstall-steps", TextOnly("r13_uninstall_dialog_and_pane_list_tab_reveal_their_controls", "Uninstall steps")),
    ("views/setup/render/chrome.rs", "render_footer", "setup-footer", Tab("integ15_setup_tab_reveals_the_current_steps_controls")),
    ("views/setup/render/chrome.rs", "render_nav", "setup-steps-list", Owned("r13_setup_steps_list_holds_no_tab_stop", "Setup steps")),
    ("views/setup/render/mod.rs", "render_body", "setup-step-body", Tab("integ15_setup_tab_reveals_the_current_steps_controls")),
    ("views/today/mod.rs", "new", "today-policy", Tab("calendar_policy_keyboard_only_writes_the_occurrence_and_reads_back_the_label")),
    ("views/today/render.rs", "render", "today-page", Tab("integ15_today_tab_reveals_recent_meetings")),
];

/// What builds a scroll area.
const CONSTRUCTORS: &[&str] = &[
    "scroll_y",
    "from_div",
    "virtual_list",
    "virtual_rows",
    "scroll_body",
];

/// Raw scrolling APIs that only `ui/kit/focus_scroll.rs` may call.
const RAW_METHODS: &[&str] = &[
    "overflow_scroll",
    "overflow_x_scroll",
    "overflow_y_scroll",
    "overflow_scrollbar",
    "overflow_x_scrollbar",
    "overflow_y_scrollbar",
    // The decoration methods also install their own keyboard scrolling.
    "scrollbar",
    "vertical_scrollbar",
    "horizontal_scrollbar",
];
const RAW_FUNCTIONS: &[&str] = &["list", "uniform_list", "v_virtual_list", "h_virtual_list"];

/// Native focusable components the kit does not wrap.
const NATIVE: &[&str] = &["NumberInput", "Slider", "Select"];

fn cfg_meta_is_test_only(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|items| items.iter().any(cfg_meta_is_test_only)),
        syn::Meta::List(list) if list.path.is_ident("any") => list
            .parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .is_ok_and(|items| !items.is_empty() && items.iter().all(cfg_meta_is_test_only)),
        _ => false,
    }
}

/// Whether `attrs` hold a `#[cfg(…)]` that only holds under `test`.
pub(super) fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| cfg_meta_is_test_only(&meta))
    })
}

#[derive(Default)]
struct Scan {
    functions: Vec<String>,
    /// Kit scroll areas: (function, constructor).
    areas: Vec<(String, String)>,
    /// Raw scrolling calls: (function, call).
    raw: Vec<(String, String)>,
    /// `gpui` imports of a raw list.
    raw_imports: Vec<String>,
    /// Dialog builders that add children to the toolkit body.
    dialog_children: Vec<String>,
    /// Native components per function, and whether the function wraps
    /// anything in `focus_target`.
    natives: BTreeMap<String, (Vec<String>, bool)>,
    /// Functions that build a kit popover (each one a scroll area).
    popovers: Vec<String>,
    /// Functions that build a text region.
    functions_with_text_regions: Vec<String>,
    /// Functions that build a toolkit popover, and those that wrap
    /// popover content in a kit layer.
    toolkit_popovers: Vec<String>,
    layers: Vec<String>,
    /// Functions that make a list state themselves.
    list_states: Vec<String>,
}

impl Scan {
    fn function(&self) -> String {
        self.functions.last().cloned().unwrap_or_default()
    }

    /// A builder handed the dialog follows the same rule as the closure.
    fn check_dialog_params(&mut self, sig: &syn::Signature, block: &syn::Block) {
        for input in &sig.inputs {
            if let syn::FnArg::Typed(arg) = input
                && let syn::Type::Path(ty) = &*arg.ty
                && ty.path.segments.last().is_some_and(|last| {
                    matches!(last.ident.to_string().as_str(), "Dialog" | "AlertDialog")
                })
                && let syn::Pat::Ident(name) = &*arg.pat
            {
                let mut children = DialogChildren {
                    dialog: &name.ident.to_string(),
                    found: false,
                };
                children.visit_block(block);
                if children.found {
                    self.dialog_children.push(sig.ident.to_string());
                }
            }
        }
    }
}

/// The identifier a method-call chain starts from (`dialog` in
/// `dialog.title(..).child(..)`).
fn chain_root(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::MethodCall(call) => chain_root(&call.receiver),
        syn::Expr::Path(path) => path.path.get_ident().map(ToString::to_string),
        syn::Expr::Paren(inner) => chain_root(&inner.expr),
        _ => None,
    }
}

/// Finds `.child(..)`/`.children(..)` on `dialog` anywhere in a closure.
struct DialogChildren<'a> {
    dialog: &'a str,
    found: bool,
}

impl<'ast> Visit<'ast> for DialogChildren<'_> {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();
        if matches!(method.as_str(), "child" | "children")
            && chain_root(&call.receiver).as_deref() == Some(self.dialog)
        {
            self.found = true;
        }
        visit::visit_expr_method_call(self, call);
    }
}

impl<'ast> Visit<'ast> for Scan {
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
            self.check_dialog_params(&item.sig, &item.block);
            self.functions.push(item.sig.ident.to_string());
            visit::visit_item_fn(self, item);
            self.functions.pop();
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            self.check_dialog_params(&item.sig, &item.block);
            self.functions.push(item.sig.ident.to_string());
            visit::visit_impl_item_fn(self, item);
            self.functions.pop();
        }
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        fn leaves(tree: &syn::UseTree, path: &mut Vec<String>, found: &mut Vec<String>) {
            match tree {
                syn::UseTree::Path(next) => {
                    path.push(next.ident.to_string());
                    leaves(&next.tree, path, found);
                    path.pop();
                }
                syn::UseTree::Name(name) => {
                    let name = name.ident.to_string();
                    if path.first().is_some_and(|root| root == "gpui")
                        && RAW_FUNCTIONS.contains(&name.as_str())
                    {
                        found.push(format!("{}::{name}", path.join("::")));
                    }
                }
                syn::UseTree::Rename(rename) => {
                    let name = rename.ident.to_string();
                    if path.first().is_some_and(|root| root == "gpui")
                        && RAW_FUNCTIONS.contains(&name.as_str())
                    {
                        found.push(format!("{}::{name}", path.join("::")));
                    }
                }
                syn::UseTree::Group(group) => {
                    for tree in &group.items {
                        leaves(tree, path, found);
                    }
                }
                syn::UseTree::Glob(_) => {}
            }
        }
        if !test_only(&item.attrs) {
            leaves(&item.tree, &mut Vec::new(), &mut self.raw_imports);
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
            let last = names.last().map(String::as_str).unwrap_or_default();
            if CONSTRUCTORS.contains(&last) {
                self.areas.push((self.function(), last.to_owned()));
            }
            if RAW_FUNCTIONS.contains(&last) && names.first().is_some_and(|root| root == "gpui") {
                self.raw.push((self.function(), names.join("::")));
            }
            if names.iter().rev().take(2).eq(["new", "KitPopover"].iter()) {
                self.popovers.push(self.function());
            }
            if names.iter().rev().take(2).eq(["new", "Popover"].iter()) {
                self.toolkit_popovers.push(self.function());
            }
            if names.iter().rev().take(2).eq(["new", "ListState"].iter()) {
                self.list_states.push(self.function());
            }
            if matches!(last, "layered" | "popover_layer") {
                self.layers.push(self.function());
            }
            if last == "focus_target" {
                self.natives.entry(self.function()).or_default().1 = true;
            }
            if last == "new"
                && let Some(kind) = names.iter().rev().nth(1)
                && NATIVE.contains(&kind.as_str())
            {
                self.natives
                    .entry(self.function())
                    .or_default()
                    .0
                    .push(kind.clone());
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();
        if RAW_METHODS.contains(&method.as_str()) {
            self.raw.push((self.function(), format!(".{method}()")));
        }
        if matches!(method.as_str(), "scroll_body" | "scroll_text_body") {
            self.areas.push((self.function(), method.clone()));
        }
        if matches!(method.as_str(), "text_region" | "scroll_text_body") {
            self.functions_with_text_regions.push(self.function());
        }
        if matches!(method.as_str(), "open_dialog" | "open_alert_dialog")
            && let Some(syn::Expr::Closure(closure)) = call.args.iter().nth(1)
            && let Some(syn::Pat::Ident(dialog)) = closure.inputs.first()
        {
            let mut children = DialogChildren {
                dialog: &dialog.ident.to_string(),
                found: false,
            };
            children.visit_expr(&closure.body);
            if children.found {
                self.dialog_children.push(self.function());
            }
        }
        visit::visit_expr_method_call(self, call);
    }
}

/// The app's sources relative to `src/`.
pub(super) fn all_sources() -> &'static [(String, String)] {
    static ALL: OnceLock<Vec<(String, String)>> = OnceLock::new();
    ALL.get_or_init(|| {
        fn collect(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    found.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect(&src, &mut files);
        files.sort();
        files
            .into_iter()
            .map(|path| {
                let name = path
                    .strip_prefix(&src)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                (name, std::fs::read_to_string(&path).unwrap())
            })
            .collect()
    })
}

/// Shipping sources: test-only files left out; test items are skipped by
/// the visitor.
pub(super) fn shipping() -> &'static [(String, String)] {
    static SHIPPING: OnceLock<Vec<(String, String)>> = OnceLock::new();
    SHIPPING.get_or_init(|| {
        all_sources()
            .iter()
            .filter(|(name, _)| {
                !name.ends_with("_tests.rs")
                    && !name.ends_with("/tests.rs")
                    && name != "test_support.rs"
                    && name != "ui/scroll_regions.rs"
                    && name != "ui/tab_stop_rules.rs"
                    && name != "ui/transient_editors.rs"
                    && name != "ui/kit/focus_harness.rs"
                    && name != "ui/kit/redesign_tests.rs"
            })
            .cloned()
            .collect()
    })
}

fn scans() -> &'static [(String, Scan)] {
    static SCANS: OnceLock<Vec<(String, Scan)>> = OnceLock::new();
    SCANS.get_or_init(|| {
        shipping()
            .iter()
            .map(|(name, source)| {
                let file = syn::parse_file(source).unwrap_or_else(|e| panic!("{name}: {e}"));
                let mut scan = Scan::default();
                scan.visit_file(&file);
                (name.clone(), scan)
            })
            .collect()
    })
}

/// The text of `fn name`'s body in `source`, skipping braces in literals.
fn fn_body<'a>(source: &'a str, name: &str) -> Option<&'a str> {
    let start = source.find(&format!("fn {name}("))?;
    let bytes = source.as_bytes();
    let open = start + source[start..].find('{')?;
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'\'' if i + 2 < bytes.len() && bytes[i + 2] == b'\'' => i += 2,
            b'\'' if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' => {
                i += 3;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&source[open..=i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[test]
fn nothing_scrolls_outside_the_kit() {
    let mut findings = Vec::new();
    for (name, scan) in scans() {
        if name == "ui/kit/focus_scroll.rs" {
            continue;
        }
        for (function, call) in &scan.raw {
            findings.push(format!("{name}::{function}: {call}"));
        }
        for import in &scan.raw_imports {
            findings.push(format!("{name}: use {import}"));
        }
    }
    assert!(
        findings.is_empty(),
        "scroll only through kit::scroll_y, kit::virtual_list, kit::virtual_rows or \
         kit::DialogBody::scroll_body, which reveal the focused control:\n{}",
        findings.join("\n")
    );
}

#[test]
fn dialogs_scroll_their_body_in_the_kit() {
    let mut findings = Vec::new();
    for (name, scan) in scans() {
        for function in &scan.dialog_children {
            findings.push(format!("{name}::{function}"));
        }
    }
    assert!(
        findings.is_empty(),
        "these dialogs add children to the toolkit's own scrolling body, which does not \
         reveal the focused control; use kit::DialogBody::scroll_body:\n{}",
        findings.join("\n")
    );
}

#[test]
fn native_focusable_components_are_reveal_targets() {
    let mut findings = Vec::new();
    for (name, scan) in scans() {
        if name.starts_with("ui/kit") {
            continue;
        }
        for (function, (natives, wrapped)) in &scan.natives {
            if !natives.is_empty() && !wrapped {
                findings.push(format!("{name}::{function}: {}", natives.join(", ")));
            }
        }
    }
    assert!(
        findings.is_empty(),
        "wrap these in kit::focus_target so scroll areas reveal them:\n{}",
        findings.join("\n")
    );
}

#[test]
fn every_scroll_area_has_a_tab_through_test() {
    // Kit internals build areas for dialogs and popovers; their call sites
    // (`scroll_body`, `KitPopover::new`) are the regions. A kit menu's
    // commands are not Tab stops: its keys move through them and bring
    // them into view (kit_menu_keys_reveal_the_commands_a_long_menu_scrolls_to).
    let mut found: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (name, scan) in scans() {
        if matches!(
            name.as_str(),
            "ui/kit/focus_scroll.rs" | "ui/kit/layers.rs" | "ui/kit/menu.rs"
        ) {
            continue;
        }
        for (function, _) in &scan.areas {
            *found.entry((name.clone(), function.clone())).or_default() += 1;
        }
        for function in &scan.popovers {
            *found.entry((name.clone(), function.clone())).or_default() += 1;
        }
    }
    let mut listed: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (file, function, _, _) in REGIONS {
        *listed
            .entry(((*file).to_owned(), (*function).to_owned()))
            .or_default() += 1;
    }
    let missing: Vec<_> = found
        .iter()
        .filter(|(key, n)| listed.get(*key) != Some(*n))
        .map(|((file, function), n)| format!("{file}::{function}: {n} scroll area(s)"))
        .collect();
    let stale: Vec<_> = listed
        .iter()
        .filter(|(key, n)| found.get(*key) != Some(*n))
        .map(|((file, function), n)| format!("{file}::{function}: {n} listed"))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "every kit scroll area needs a REGIONS entry naming its Tab-through test.\n\
         Unlisted:\n{}\nListed but not found:\n{}",
        missing.join("\n"),
        stale.join("\n")
    );

    let sources = all_sources();
    for (file, function, region, cover) in REGIONS {
        let (test, harness, name) = match cover {
            Tab(test) => (*test, "assert_tab_region", None),
            TextOnly(test, name) => (*test, "assert_text_region", Some(*name)),
            Owned(test, owner) => (*test, "assert_owned_region", Some(*owner)),
        };
        let body = sources
            .iter()
            .find_map(|(_, source)| fn_body(source, test))
            .unwrap_or_else(|| panic!("{file}::{function}: test {test} not found"));
        assert!(
            body.contains(&format!("\"{region}\"")) && body.contains(harness),
            "{file}::{function}: {test} must pass {region:?} to kit::{harness}"
        );
        if let Some(name) = name {
            assert!(
                body.contains(&format!("\"{name}\"")),
                "{file}::{function}: {test} must name {name:?} for {region:?}"
            );
        }
    }
}

/// Rule 5: a text-only area is a text region with its entry's name, and
/// every text region is listed as text-only.
#[test]
fn text_only_areas_are_named_keyboard_scrollable_regions() {
    let sources = shipping();
    let source_of = |file: &str| {
        sources
            .iter()
            .find(|(name, _)| name == file)
            .map(|(_, source)| source.as_str())
            .unwrap_or_else(|| panic!("{file} not found"))
    };
    let mut findings = Vec::new();
    let mut named = std::collections::BTreeSet::new();
    for (file, function, region, cover) in REGIONS {
        let TextOnly(_, name) = cover else {
            continue;
        };
        named.insert((*file, *function));
        // A file can hold several functions of that name (one `render` per
        // view); one of them builds it.
        let source = source_of(file);
        let builds = source
            .match_indices(&format!("fn {function}("))
            .filter_map(|(at, _)| fn_body(&source[at..], function))
            .any(|body| {
                (body.contains("text_region(") || body.contains("scroll_text_body("))
                    && body_names_text_region(body, name)
            });
        if !builds {
            findings.push(format!(
                "{file}::{function}: text-only {region:?} must be built as a text region named {name:?}"
            ));
        }
    }
    for (file, scan) in scans() {
        // The kit builds dialog text bodies for their call sites.
        if matches!(file.as_str(), "ui/kit/focus_scroll.rs" | "ui/kit/layers.rs") {
            continue;
        }
        for function in &scan.functions_with_text_regions {
            if !named.contains(&(file.as_str(), function.as_str())) {
                findings.push(format!(
                    "{file}::{function}: a text region needs a TextOnly entry in REGIONS"
                ));
            }
        }
    }
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

/// Rule 6: a GPUI list counts a row it has not measured as empty and
/// measures only what it lays out. A list state made with no overdraw ended
/// its scroll range at the rows measured on its first frame, so the wheel
/// stopped there (the review queue past its first screen).
#[test]
fn list_states_lay_out_past_their_viewport() {
    let mut findings = Vec::new();
    for (name, scan) in scans() {
        if name == "ui/kit/focus_scroll.rs" {
            continue;
        }
        for function in &scan.list_states {
            findings.push(format!("{name}::{function}"));
        }
    }
    assert!(
        findings.is_empty(),
        "make list states with kit::list_state, which lays out rows past the \
         viewport so the wheel reaches every row:\n{}",
        findings.join("\n")
    );
}

/// A popover drawn by a kit virtual list item stays in that list's Tab
/// order only when its content is a kit layer (`kit::layered` or
/// `kit::popover_layer`; kit popovers do it themselves).
#[test]
fn toolkit_popover_content_is_a_kit_layer() {
    let mut findings = Vec::new();
    for (name, scan) in scans() {
        for function in &scan.toolkit_popovers {
            if !scan.layers.contains(function) {
                findings.push(format!("{name}::{function}"));
            }
        }
    }
    assert!(
        findings.is_empty(),
        "wrap these popovers' content in kit::layered or kit::popover_layer:\n{}",
        findings.join("\n")
    );
}

fn body_names_text_region(body: &str, name: &str) -> bool {
    if body.contains(&format!("\"{name}\"")) {
        return true;
    }
    let is_ident_char = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    crate::i18n::ALL_ENTRIES.iter().any(|entry| {
        if entry.locale != crate::i18n::Locale::EnUs
            || entry.variant != "plain"
            || entry.text != name
        {
            return false;
        }
        let needle = entry.path;
        body.match_indices(needle).any(|(idx, _)| {
            !body[..idx].chars().next_back().is_some_and(is_ident_char)
                && !body[idx + needle.len()..]
                    .chars()
                    .next()
                    .is_some_and(is_ident_char)
        })
    })
}

#[test]
fn text_region_matcher_accepts_literal_and_localized_key() {
    let literal_body = "scroll_text_body(\"app-banners\", \"Notices\", cx)";
    let key_body = "scroll_text_body(\"app-banners\", i18n::t(Key::ShellRegionNotices, cx), cx)";
    let wrong_key_body = "scroll_text_body(\"app-banners\", i18n::t(Key::CommonCancel, cx), cx)";
    let prefix_collision =
        "scroll_text_body(\"app-banners\", i18n::t(OtherKey::ShellRegionNotices, cx), cx)";
    let suffix_collision =
        "scroll_text_body(\"app-banners\", i18n::t(Key::ShellRegionNoticesExtra, cx), cx)";

    assert!(body_names_text_region(literal_body, "Notices"));
    assert!(body_names_text_region(key_body, "Notices"));
    assert!(!body_names_text_region(wrong_key_body, "Notices"));
    assert!(!body_names_text_region(prefix_collision, "Notices"));
    assert!(!body_names_text_region(suffix_collision, "Notices"));
}

#[test]
fn test_only_parses_cfg_predicates() {
    let is_test = |attr: &str| {
        let src = format!("{attr}\nfn item() {{}}");
        let file = syn::parse_file(&src).expect("parse cfg attr");
        let syn::Item::Fn(func) = &file.items[0] else {
            unreachable!();
        };
        test_only(&func.attrs)
    };

    assert!(is_test("#[cfg(test)]"));
    assert!(is_test("#[cfg(all(test, unix))]"));
    assert!(is_test("#[cfg(any(all(test, unix), all(test, windows)))]"));

    assert!(!is_test("#[cfg(any(test, debug_assertions))]"));
    assert!(!is_test("#[cfg(not(test))]"));
    assert!(!is_test("#[cfg(feature = \"test_helpers\")]"));
    assert!(!is_test("#[cfg(all(not(test), unix))]"));
}
